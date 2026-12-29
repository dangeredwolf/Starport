//! FTP, with TLS unless the caller explicitly asks for none.

mod bulk;
mod client;
mod listing;

use std::{
    collections::HashMap,
    io,
    pin::Pin,
    sync::{
        Arc, Mutex as StdMutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    sync::Mutex,
};

use crate::{
    BulkRemote, Capabilities, Connector, Entry, EntryKind, Error, ErrorKind, Interaction, Metadata,
    Purpose, Remote, RemotePath, RemoteReader, RemoteWriter, Result, Secret,
    error::deadline,
    password,
    remote::{only_changes_case, replace_with_backup},
    route::Route,
    tls,
};
use client::{Direction, FtpClient, FtpError, Response, TransferStream, build_cmd};
use starport_text::{text, text_later};

const CONNECT: Duration = Duration::from_secs(15);
const STEP: Duration = Duration::from_secs(20);
const PING: Duration = Duration::from_secs(5);
/// Recycled connections older than this are discarded rather than reused blindly.
const RECYCLED_FRESH: Duration = Duration::from_secs(10);
/// Upper bound on bytes drained from `NLST` when probing TLS session resumption.
const RESUMPTION_PROBE_DRAIN: usize = 64 * 1024;
const PASSWORD_TRIES: usize = 3;
const IMPLICIT_PORT: u16 = 990;
/// Listings come in one piece, so this has room for about a million files.
const LONGEST_LISTING: usize = 128 << 20;
/// Entries take more memory than the shortest lines that describe them.
const MOST_LINES: usize = 2 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Security {
    /// Connect in the clear, then switch to TLS before logging in. The usual choice.
    #[default]
    Explicit,
    /// TLS from the first byte, usually on port 990.
    Implicit,
    /// Everything, including the password, is readable by anyone on the network. Never chosen
    /// automatically: a server without TLS is an error under the other two.
    None,
}

#[derive(Debug, Clone)]
pub struct FtpTarget {
    pub host: String,
    pub port: Option<u16>,
    pub user: Option<String>,
    pub security: Security,
}

impl FtpTarget {
    fn port(&self) -> u16 {
        self.port.unwrap_or(if self.security == Security::Implicit { IMPLICIT_PORT } else { 21 })
    }

    /// Adds what to try to an `error` from before the server said anything. Only port 990 tells
    /// that the kind of TLS may be to blame. On others, servers are more likely to just be down.
    fn suggest_other_tls(&self, mut error: Error, is_connected: bool) -> Error {
        if self.port() != IMPLICIT_PORT {
            return error;
        }
        let problem = &error.message;
        error.message = match (self.security, is_connected) {
            (Security::Implicit, false) => text!(
                "{problem}. Most servers use explicit TLS, so try that unless this one requires \
                 implicit TLS"
            ),
            (Security::Implicit, true) => return error,
            // Both sides wait for the other to start.
            (Security::Explicit | Security::None, true) => {
                text!("{problem}. Port 990 is usually for implicit TLS, so try that instead")
            }
            (Security::Explicit | Security::None, false) => return error,
        };
        error
    }
}

pub struct FtpConnector(Arc<Server>);

struct Server {
    target: FtpTarget,
    route: Route,
    interaction: Arc<dyn Interaction>,
    tls: rustls::ClientConfig,
    verifier: Arc<tls::Verifier>,
    /// Server-wide TLS key-exchange group hint shared across control connections.
    kx_hint: Arc<StdMutex<Option<rustls::NamedGroup>>>,
    password: Mutex<Password>,
    /// Server-wide features and home directory discovered by the first connection.
    features: OnceLock<ServerFeatures>,
    /// Whether it refuses data connections that do not resume the TLS session of the control connection,
    /// once we know.
    wants_resumption: OnceLock<bool>,
    /// Serializes probing `wants_resumption` so concurrent lanes don't all probe at once.
    resumption_probe: Mutex<()>,
    /// Bumped on `suspect()` / `disconnect()` so stale connections are never recycled.
    generation: AtomicU64,
    /// Healthy idle connections handed off between `Session` and `FtpBulk`, stored without a
    /// strong reference back to `Server` so dropping the last session releases all sockets.
    recycled: StdMutex<Vec<RecycledFtp>>,
}

struct RecycledFtp {
    ftp: FtpClient,
    generation: u64,
    home: Result<RemotePath>,
    strayed: bool,
    has_facts: bool,
    has_mdtm: bool,
    has_size: bool,
    since: Instant,
}

impl RecycledFtp {
    fn into_remote(self, server: Arc<Server>) -> FtpRemote {
        FtpRemote {
            server,
            ftp: self.ftp,
            generation: self.generation,
            home: self.home,
            strayed: self.strayed,
            has_facts: self.has_facts,
            has_mdtm: self.has_mdtm,
            has_size: self.has_size,
        }
    }
}

#[derive(Clone)]
struct ServerFeatures {
    pure_ftpd: bool,
    extended_passive: bool,
    utf8_opts: bool,
    mlst_opts: Option<String>,
    has_facts: bool,
    has_mdtm: bool,
    has_size: bool,
    home: Result<RemotePath>,
}

#[derive(Clone, Default)]
struct Password {
    value: Option<Secret>,
    /// It has let us in before, so a refusal now is about something else.
    proven: bool,
    /// The server asked for a password (`331`) rather than accepting `USER` alone.
    needs_password: bool,
}

impl FtpConnector {
    pub fn new(target: FtpTarget, interaction: Arc<dyn Interaction>) -> Result<Self> {
        Self::through(Route::default(), target, interaction)
    }

    pub fn through(
        route: Route,
        target: FtpTarget,
        interaction: Arc<dyn Interaction>,
    ) -> Result<Self> {
        let (tls, verifier) = tls::config()?;
        Ok(Self(Arc::new(Server {
            target,
            route,
            interaction,
            tls,
            verifier,
            kx_hint: Arc::default(),
            password: Mutex::default(),
            features: OnceLock::new(),
            wants_resumption: OnceLock::new(),
            resumption_probe: Mutex::default(),
            generation: AtomicU64::new(0),
            recycled: StdMutex::default(),
        })))
    }
}

impl Server {
    fn user(&self) -> &str {
        self.target.user.as_deref().unwrap_or("anonymous")
    }

    fn recycle(&self, remote: FtpRemote) {
        if remote.generation == self.generation.load(Ordering::Acquire) && remote.ftp.is_usable() {
            let FtpRemote {
                server: _,
                ftp,
                generation,
                home,
                strayed,
                has_facts,
                has_mdtm,
                has_size,
            } = remote;
            self.recycled.lock().unwrap().push(RecycledFtp {
                ftp,
                generation,
                home,
                strayed,
                has_facts,
                has_mdtm,
                has_size,
                since: Instant::now(),
            });
        }
    }

    fn take_recycled(self: &Arc<Self>) -> Option<FtpRemote> {
        let generation = self.generation.load(Ordering::Acquire);
        let mut pool = self.recycled.lock().unwrap();
        while let Some(recycled) = pool.pop() {
            if recycled.generation == generation
                && recycled.since.elapsed() < RECYCLED_FRESH
                && recycled.ftp.is_usable()
            {
                return Some(recycled.into_remote(self.clone()));
            }
        }
        None
    }

    fn has_recycled(&self) -> bool {
        let generation = self.generation.load(Ordering::Acquire);
        let pool = self.recycled.lock().unwrap();
        pool.iter().any(|recycled| {
            recycled.generation == generation
                && recycled.since.elapsed() < RECYCLED_FRESH
                && recycled.ftp.is_usable()
        })
    }

    fn take_all_recycled(self: &Arc<Self>) -> Vec<FtpRemote> {
        let generation = self.generation.load(Ordering::Acquire);
        let drained = std::mem::take(&mut *self.recycled.lock().unwrap());
        drained
            .into_iter()
            .filter_map(|recycled| {
                (recycled.generation == generation
                    && recycled.since.elapsed() < RECYCLED_FRESH
                    && recycled.ftp.is_usable())
                .then(|| recycled.into_remote(self.clone()))
            })
            .collect()
    }

    fn invalidate(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.recycled.lock().unwrap().clear();
    }

    async fn greet(&self) -> Result<FtpClient> {
        let host = self.target.host.as_str();
        loop {
            // New for each attempt. The data connections use it as well, so they can resume the
            // TLS session of this control connection.
            let tls = tls::with_own_sessions(&self.tls, self.kx_hint.clone());
            let dialer = self.route.prepare(&*self.interaction).await?;
            // Set once connecting to the host has started.
            let has_dialed = AtomicBool::new(false);
            let mut is_connected = false;
            let mut is_greeted = false;
            let result = deadline(CONNECT, &text!("connecting to {host}"), async {
                has_dialed.store(true, Ordering::Relaxed);
                let stream = dialer.connect(host, self.target.port()).await?;
                is_connected = true;
                Ok(match self.target.security {
                    Security::None => FtpClient::connect_plain(stream, CONNECT).await,
                    Security::Implicit => {
                        FtpClient::connect_implicit_tls(stream, tls, host, CONNECT).await
                    }
                    Security::Explicit => match FtpClient::connect_plain(stream, CONNECT).await {
                        Ok(ftp) => {
                            is_greeted = true;
                            ftp.upgrade_tls(tls, host).await
                        }
                        Err(error) => Err(error),
                    },
                })
            })
            .await;
            let error = match result {
                Ok(Ok(mut ftp)) => {
                    ftp.set_dialer(dialer, host);
                    return Ok(ftp);
                }
                Ok(Err(error)) => error,
                Err(error) if is_greeted || !has_dialed.into_inner() => return Err(error),
                Err(error) => return Err(self.target.suggest_other_tls(error, is_connected)),
            };
            if let FtpError::SecureError(ref io_error) = error
                && let Some(refusal) = tls::Refusal::behind(io_error)
            {
                self.verifier.ask(refusal.clone(), host, &*self.interaction).await?;
                continue;
            }
            return Err(match (&error, self.target.security) {
                (FtpError::UnexpectedResponse(response), Security::Explicit)
                    if response.code >= 500 =>
                {
                    Error::new(
                        ErrorKind::Unsupported,
                        text!(
                            "{host} doesn't support encryption ({response}). To connect anyway, choose \
                             unencrypted FTP; your password and files will be readable by others \
                             on the network",
                            response = text(response)
                        ),
                    )
                }
                (FtpError::SecureError(reason), Security::Implicit) if is_not_tls(reason) => {
                    Error::new(
                        ErrorKind::Unsupported,
                        text!(
                            "{host} doesn't support implicit TLS on this port. Try explicit TLS \
                             instead, which most servers use"
                        ),
                    )
                }
                (FtpError::ConnectionError(_) | FtpError::BadResponse, _) if !is_greeted => {
                    self.target.suggest_other_tls(translate(host, error), true)
                }
                (FtpError::SecureError(reason), _) => Error::new(
                    ErrorKind::Unsupported,
                    text!("couldn't set up encryption with {host}: {reason}"),
                ),
                _ => translate(host, error),
            });
        }
    }

    async fn login(&self, password: &mut Password) -> Result<FtpClient> {
        let mut retry = false;
        for _ in 0..PASSWORD_TRIES {
            // Ask before connecting. Servers hang up on clients that dawdle at the login.
            let value = match (&password.value, &self.target.user) {
                (Some(value), _) => value.clone(),
                (None, None) => Secret::new("anonymous@".to_owned()),
                (None, Some(user)) => {
                    let (host, port) = (&self.target.host, self.target.port());
                    password::ask(&*self.interaction, user, host, port, retry).await?
                }
            };
            // Kept before trying it, so that a failure to connect does not mean asking again.
            password.value = Some(value.clone());
            let mut ftp = self.greet().await?;
            let pipeline_pass = password.proven && password.needs_password;
            let answer = deadline(STEP, text_later!("logging in"), async {
                Ok(ftp.login(self.user(), value.as_str(), pipeline_pass).await)
            })
            .await?;
            match answer {
                Ok(needed_pass) => {
                    password.proven = true;
                    password.needs_password = needed_pass;
                    self.interaction.accepted();
                    return Ok(ftp);
                }
                Err(FtpError::UnexpectedResponse(response))
                    if matches!(response.code, 530 | 430) =>
                {
                    if password.proven {
                        // Typically "too many connections from this address".
                        return Err(Error::new(
                            ErrorKind::Server,
                            text!(
                                "{host} refused another connection: {response}",
                                host = self.target.host,
                                response = text(&response)
                            ),
                        ));
                    }
                    password.value = None;
                    if self.target.user.is_none() {
                        break;
                    }
                    retry = true;
                }
                Err(error) => return Err(translate(&self.target.host, error)),
            }
        }
        Err(Error::new(
            ErrorKind::AuthenticationFailed,
            text!(
                "{host} didn't accept the password for {user}",
                host = self.target.host,
                user = self.user()
            ),
        ))
    }
}

impl Server {
    async fn open(self: &Arc<Self>) -> Result<FtpRemote> {
        if let Some(remote) = self.take_recycled() {
            return Ok(remote);
        }
        self.open_fresh().await
    }

    async fn open_fresh(self: &Arc<Self>) -> Result<FtpRemote> {
        let generation = self.generation.load(Ordering::Acquire);
        // Keep the lock through the first successful login to serialize password prompts.
        let mut password = self.password.lock().await;
        let ftp = if password.proven {
            // Once authenticated, opening more lanes never prompts for a password.
            let mut known = password.clone();
            drop(password);
            self.login(&mut known).await?
        } else {
            let ftp = self.login(&mut password).await?;
            drop(password);
            ftp
        };
        FtpRemote::prepare(ftp, self.clone(), generation).await
    }
}

#[async_trait]
impl Connector for FtpConnector {
    async fn open(&self, _: Purpose) -> Result<Box<dyn Remote>> {
        Ok(Box::new(self.0.open().await?))
    }

    async fn open_bulk(&self) -> Result<Option<Arc<dyn BulkRemote>>> {
        Ok(Some(Arc::new(bulk::FtpBulk::open(self.0.clone()).await?)))
    }

    fn has_bulk(&self) -> bool {
        true
    }

    fn shares_idle(&self) -> bool {
        true
    }

    fn suspect(&self) {
        self.0.invalidate();
        self.0.route.suspect();
    }

    async fn disconnect(&self) {
        self.0.invalidate();
        self.0.route.release().await;
    }
}

struct FtpRemote {
    server: Arc<Server>,
    ftp: FtpClient,
    generation: u64,
    /// Where the session started, or why the server would not say. Asked before anything else, as
    /// listing a folder moves the session there.
    home: Result<RemotePath>,
    /// The session may be in some other folder than `home`.
    strayed: bool,
    /// Listings in a defined format, instead of whatever `LIST` prints.
    has_facts: bool,
    has_mdtm: bool,
    has_size: bool,
}

impl FtpRemote {
    async fn prepare(mut ftp: FtpClient, server: Arc<Server>, generation: u64) -> Result<Self> {
        let host = &server.target.host;
        deadline(STEP, text_later!("setting up the session"), async {
            if let Some(known) = server.features.get() {
                ftp.pure_ftpd &= known.pure_ftpd;
                ftp.set_extended_passive(known.extended_passive);
                ftp.configure_known(known.utf8_opts, known.mlst_opts.as_deref())
                    .await
                    .map_err(|e| translate(host, e))?;
                return Ok(Self {
                    server: server.clone(),
                    ftp,
                    generation,
                    home: known.home.clone(),
                    strayed: false,
                    has_facts: known.has_facts,
                    has_mdtm: known.has_mdtm,
                    has_size: known.has_size,
                });
            }
            let features: HashMap<String, Option<String>> = match ftp.feat().await {
                Ok(features) => features,
                Err(FtpError::UnexpectedResponse(_)) => HashMap::new(),
                Err(error) => return Err(translate(host, error)),
            };
            let has = |name: &str| features.contains_key(name);
            let mut utf8_opts = false;
            if has("UTF8") {
                // Some servers have it always on and refuse the command.
                match ftp.opts("UTF8", Some("ON")).await {
                    Ok(()) => utf8_opts = true,
                    Err(FtpError::UnexpectedResponse(_)) => {}
                    Err(error) => return Err(translate(host, error)),
                }
            }
            let offered = features.get("MLST").and_then(Option::as_deref).unwrap_or_default();
            // An explicit TLS greeting is unauthenticated. Also require the
            // Pure-FTPd extensions on the logged-in control connection.
            let pure_ftpd = has("PRET") && has("ESTA") && has("ESTP") && offered.contains("sizd*;");
            ftp.pure_ftpd &= pure_ftpd;
            let mut mlst_opts = None;
            if let Some(facts) = listing::with_permissions(offered) {
                match ftp.opts("MLST", Some(&facts)).await {
                    Ok(()) => mlst_opts = Some(facts),
                    Err(FtpError::UnexpectedResponse(_)) => {}
                    Err(error) => return Err(translate(host, error)),
                }
            }
            let extended_passive = has("EPSV");
            ftp.set_extended_passive(extended_passive);
            let home = ftp.binary_and_home().await.map_err(|e| translate(host, e))?;
            let home = match home.map_err(|e| translate(text!("home"), e)) {
                Ok(path) => Ok(RemotePath::new(path)),
                Err(error) if error.is_transient() => return Err(error),
                // Everything but relative paths works without.
                Err(error) => Err(error),
            };
            let (has_facts, has_mdtm, has_size) = (has("MLST"), has("MDTM"), has("SIZE"));
            let _ = server.features.set(ServerFeatures {
                pure_ftpd,
                extended_passive,
                utf8_opts,
                mlst_opts,
                has_facts,
                has_mdtm,
                has_size,
                home: home.clone(),
            });
            Ok(Self {
                server: server.clone(),
                ftp,
                generation,
                home,
                strayed: false,
                has_facts,
                has_mdtm,
                has_size,
            })
        })
        .await
    }

    /// Makes sure that the server will take the next data connection. For some, that takes a new control
    /// connection every now and then. To find out by a failed upload would be too late, as the server has
    /// emptied the file by then.
    async fn freshen(&mut self) -> Result<()> {
        if !self.ftp.needs_freshen() || self.server.wants_resumption.get() == Some(&false) {
            return Ok(());
        }
        if self.server.wants_resumption.get().is_none() {
            let server = self.server.clone();
            let _probe = server.resumption_probe.lock().await;
            if server.wants_resumption.get().is_none()
                && let Ok(Some(answer)) = tokio::time::timeout(STEP, self.wants_resumption()).await
            {
                let _ = server.wants_resumption.set(answer);
            }
        }
        if self.server.wants_resumption.get() == Some(&false) && self.ftp.is_usable() {
            return Ok(());
        }
        *self = self.server.open_fresh().await?;
        Ok(())
    }

    /// Tries it with a listing, draining small replies cleanly so the connection stays reusable if
    /// resumption is not required. `None` if that did not settle it.
    async fn wants_resumption(&mut self) -> Option<bool> {
        let result = match self.ftp.open_data(b"NLST", Direction::Download, None).await {
            Ok(mut stream) => {
                let mut scratch = [0u8; 4096];
                let mut total = 0;
                loop {
                    match stream.read(&mut scratch).await {
                        Ok(0) => break stream.finish().await,
                        Ok(n) => {
                            total += n;
                            if total > RESUMPTION_PROBE_DRAIN {
                                // Data arrived cleanly; skip draining huge listings.
                                return Some(false);
                            }
                        }
                        Err(_) => break stream.finish().await,
                    }
                }
            }
            Err(error) => Err(error),
        };
        match result {
            Ok(()) => Some(false),
            Err(FtpError::UnexpectedResponse(response)) => {
                matches!(response.code, 425 | 522).then_some(true)
            }
            Err(FtpError::SecureError(_)) => Some(true),
            Err(_) => None,
        }
    }

    /// How to name `path` to the server, wherever the session is by now.
    pub(super) fn argument(&self, path: &RemotePath) -> Result<Vec<u8>> {
        match (&self.home, path.as_bytes()) {
            (_, [b'/', ..]) | (Err(_), _) => argument(path),
            (Ok(home), b".") => argument(home),
            (Ok(home), relative) => argument(&home.join(relative)),
        }
    }

    async fn enter(&mut self, dir: &RemotePath) -> Result<Result<(), FtpError>> {
        let dir = self.argument(dir)?;
        self.strayed = true;
        Ok(self.ftp.cwd(&dir).await)
    }

    /// Runs a listing command in `dir` and returns its lines.
    ///
    /// Changes directory rather than passing the path, because servers disagree on how `LIST`
    /// treats spaces and wildcards in it.
    async fn list_lines(&mut self, dir: &RemotePath, command: &[u8]) -> Result<Vec<Vec<u8>>> {
        let fail = |e| translate(dir, e);
        self.freshen().await?;
        let argument = self.argument(dir)?;
        self.strayed = true;
        let passive = match deadline(STEP, text_later!("opening a folder"), async {
            Ok(self.ftp.enter_for_listing(&argument).await)
        })
        .await?
        {
            Ok(reply) => reply,
            Err(error) => return Err(self.refusal(dir, error).await),
        };
        let mut stream = deadline(STEP, text_later!("listing a folder"), async {
            self.ftp.open_data(command, Direction::Download, passive).await.map_err(fail)
        })
        .await?;
        let mut data = Vec::new();
        let mut lines = 0;
        loop {
            // A deadline for each read, so that slow listings are fine but silence is not.
            let read = deadline(STEP, text_later!("listing a folder"), async {
                stream.read_buf(&mut data).await.map_err(|e| lost(dir, e))
            })
            .await?;
            if read == 0 {
                break;
            }
            lines += data[data.len() - read..].iter().filter(|b| **b == b'\n').count();
            if data.len() > LONGEST_LISTING || lines > MOST_LINES {
                // The rest is still on its way, so the connection is of no more use.
                return Err(lost(dir, io::Error::other(text!("the answer never ends"))));
            }
        }
        deadline(STEP, text_later!("listing a folder"), async {
            stream.finish().await.map_err(fail)
        })
        .await?;
        Ok(data
            .split(|b| *b == b'\n')
            .map(|line| line.strip_suffix(b"\r").unwrap_or(line).to_vec())
            .filter(|line| !line.is_empty())
            .collect())
    }
}

/// Everything sent to the server is one line, so a line break in a name would start a new command.
fn argument(path: &RemotePath) -> Result<Vec<u8>> {
    if path.as_bytes().iter().any(|b| matches!(b, b'\r' | b'\n' | 0)) {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            text!("FTP cannot handle line breaks in names: {path}", path = format!("{path:?}")),
        ));
    }
    Ok(path.as_bytes().to_vec())
}

fn text(response: &Response) -> String {
    let body = String::from_utf8_lossy(&response.body);
    let body = body.trim();
    let code = response.code.to_string();
    body.strip_prefix(&code).unwrap_or(body).trim_start_matches(['-', ' ']).to_owned()
}

fn lost(path: impl std::fmt::Display, error: io::Error) -> Error {
    Error::lost(text!("{path}: the connection was lost ({error})"))
}

/// Whether the server said something else where TLS should have started, such as an FTP greeting.
fn is_not_tls(error: &io::Error) -> bool {
    let error = error.get_ref().and_then(|error| error.downcast_ref());
    matches!(error, Some(rustls::Error::InvalidMessage(rustls::InvalidMessage::InvalidContentType)))
}

fn translate(path: impl std::fmt::Display, error: FtpError) -> Error {
    let response = match error {
        FtpError::UnexpectedResponse(response) => response,
        FtpError::ConnectionError(error) if error.kind() == io::ErrorKind::TimedOut => {
            return Error::new(ErrorKind::TimedOut, text!("{path}: the server stopped responding"));
        }
        FtpError::ConnectionError(error) => return lost(path, error),
        FtpError::NoRoute(error) => return error.context(path),
        // Neither leaves the control connection in a state we can reason about.
        FtpError::SecureError(_) | FtpError::BadResponse => {
            return Error::lost(text!("{path}: the connection failed ({error})"));
        }
    };
    let message = text(&response);
    let says = |words: &[&str]| {
        let message = message.to_lowercase();
        words.iter().any(|word| message.contains(word))
    };
    // 550 covers nearly every refusal, so the wording is all there is to go by.
    let kind = match response.code {
        421 | 425 | 426 => ErrorKind::ConnectionLost,
        500 | 502 | 504 => ErrorKind::Unsupported,
        _ if says(&["no such", "not found", "doesn't exist", "does not exist", "cannot find"]) => {
            ErrorKind::NotFound
        }
        _ if says(&["exists"]) => ErrorKind::AlreadyExists,
        _ if says(&["not empty"]) => ErrorKind::NotEmpty,
        _ if says(&["permission", "denied", "not allowed", "not permitted"]) => {
            ErrorKind::PermissionDenied
        }
        _ => ErrorKind::Server,
    };
    Error::new(kind, format!("{path}: {message}"))
}

#[async_trait]
impl Remote for FtpRemote {
    fn capabilities(&self) -> Capabilities {
        // One ordered stream, so whatever arrived is a prefix.
        Capabilities::default()
    }

    fn recycle(self: Box<Self>) {
        self.server.clone().recycle(*self);
    }

    async fn ping(&mut self) -> Result<()> {
        deadline(PING, text_later!("checking the connection"), async {
            self.ftp.noop().await.map_err(|e| translate(text!("server"), e))
        })
        .await
    }

    async fn home(&mut self) -> Result<RemotePath> {
        self.home.clone()
    }

    async fn list(&mut self, dir: &RemotePath) -> Result<Vec<Entry>> {
        if self.has_facts {
            let lines = self.list_lines(dir, b"MLSD").await?;
            return Ok(lines.iter().filter_map(|line| listing::parse_facts(line)).collect());
        }
        let parse = |lines: &[Vec<u8>]| -> Vec<Entry> {
            lines.iter().filter_map(|line| listing::parse_list(line)).collect()
        };
        // `-a` shows hidden files, but some servers take it for a file name. Not all of them say that
        // there is no such file. The others list at least the folder itself.
        match self.list_lines(dir, b"LIST -a").await {
            Ok(lines) => {
                let entries = parse(&lines);
                if lines.len() > 1 || !entries.is_empty() {
                    return Ok(entries);
                }
                match self.list_lines(dir, b"LIST").await {
                    // Some refuse to list an empty folder.
                    Err(error) if !error.is_transient() => Ok(entries),
                    lines => Ok(parse(&lines?)),
                }
            }
            Err(error) if !error.is_transient() => Ok(parse(&self.list_lines(dir, b"LIST").await?)),
            Err(error) => Err(error),
        }
    }

    async fn stat(&mut self, path: &RemotePath) -> Result<Metadata> {
        let Some(name) = path.file_name() else {
            // The root has no parent to be listed in.
            self.enter(path).await?.map_err(|e| translate(path, e))?;
            return Ok(Metadata::new(EntryKind::Directory));
        };
        if self.has_facts {
            match self.ftp.mlst(&self.argument(path)?).await {
                Ok(line) => {
                    if let Some(entry) = listing::parse_facts(&line) {
                        return Ok(entry.metadata);
                    }
                }
                // Pure-FTPd reports the same failure for a missing file and
                // other errors. Confirm absence with a fresh parent listing,
                // without opening another TLS connection just for that listing.
                Err(FtpError::UnexpectedResponse(response))
                    if response.code == 550 && self.ftp.pure_ftpd =>
                {
                    let parent = path.parent();
                    self.strayed = true;
                    match self.ftp.pure_status(&self.argument(&parent)?).await {
                        Ok(status) if listing::confirms_absence(&status.body, name) => {
                            return Err(Error::not_found(path));
                        }
                        Ok(_) | Err(FtpError::UnexpectedResponse(_)) => {}
                        Err(error) => return Err(translate(path, error)),
                    }
                }
                Err(FtpError::UnexpectedResponse(_)) => {}
                Err(error) => return Err(translate(path, error)),
            }
        }
        let entries = self.list(&path.parent()).await?;
        let mut metadata = entries
            .into_iter()
            .find(|entry| entry.name == name)
            .map(|entry| entry.metadata)
            .ok_or_else(|| Error::not_found(path))?;
        // `LIST` rounds times to the minute, and drops the hour as files get older.
        if metadata.kind == EntryKind::File && self.has_mdtm {
            match self.ftp.mdtm(&self.argument(path)?).await {
                Ok(response) => {
                    if let Some(modified) = listing::parse_time(text(&response).trim()) {
                        metadata.listed = metadata.modified.replace(modified);
                        metadata.modified_rounded = false;
                    }
                }
                Err(FtpError::UnexpectedResponse(_)) => {}
                Err(error) => return Err(translate(path, error)),
            }
        }
        Ok(metadata)
    }

    async fn follow(&mut self, path: &RemotePath) -> Result<Metadata> {
        let metadata = self.stat(path).await?;
        if metadata.kind != EntryKind::Symlink {
            return Ok(metadata);
        }
        // FTP does not say where links lead; only folders can be entered.
        let kind = match self.enter(path).await? {
            Ok(()) => EntryKind::Directory,
            Err(error) => {
                let error = translate(path, error);
                if error.is_transient() {
                    return Err(error);
                }
                EntryKind::File
            }
        };
        Ok(Metadata { kind, size: None, ..metadata })
    }

    async fn resolve(&mut self, path: &RemotePath) -> Result<RemotePath> {
        Ok(path.clone())
    }

    async fn make_dir(&mut self, path: &RemotePath) -> Result<()> {
        let arg = self.argument(path)?;
        let Err(error) = self.ftp.mkd(&arg).await else {
            return Ok(());
        };
        let error = translate(path, error);
        // vsftpd, for one, does not give a reason.
        match error.kind == ErrorKind::Server && self.stat(path).await.is_ok() {
            true => Err(Error::already_exists(path)),
            false => Err(error),
        }
    }

    async fn remove_file(&mut self, path: &RemotePath) -> Result<()> {
        let arg = self.argument(path)?;
        match self.ftp.dele(&arg).await {
            Ok(()) => Ok(()),
            Err(error) => Err(self.refusal(path, error).await),
        }
    }

    async fn remove_dir(&mut self, path: &RemotePath) -> Result<()> {
        self.go_home().await?;
        let arg = self.argument(path)?;
        match self.ftp.rmd(&arg).await {
            Ok(()) => Ok(()),
            Err(error) => {
                let error = self.refusal(path, error).await;
                if error.kind == ErrorKind::Server
                    && self.list(path).await.is_ok_and(|entries| {
                        entries.iter().any(|e| !matches!(e.name.as_slice(), b"" | b"." | b".."))
                    })
                {
                    return Err(Error::not_empty(path));
                }
                Err(error)
            }
        }
    }

    async fn rename(&mut self, from: &RemotePath, to: &RemotePath, replace: bool) -> Result<()> {
        if replace {
            return match self.replace_at_once(from, to).await? {
                true => Ok(()),
                false => replace_with_backup(self, from, to).await,
            };
        }
        // Most servers replace silently, so whether that is wanted has to be checked first.
        if !only_changes_case(self, from, to).await? {
            match self.stat(to).await {
                Ok(_) => return Err(Error::already_exists(to)),
                Err(error) if error.kind == ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        let (from_arg, to_arg) = (self.argument(from)?, self.argument(to)?);
        self.ftp.rename(&from_arg, &to_arg).await.map_err(|error| translate(from, error))
    }

    async fn replace_at_once(&mut self, from: &RemotePath, to: &RemotePath) -> Result<bool> {
        let (from_arg, to_arg) = (self.argument(from)?, self.argument(to)?);
        let Err(error) = self.ftp.rename(&from_arg, &to_arg).await else { return Ok(true) };
        let error = translate(from, error);
        match !error.is_transient() && self.stat(to).await.is_ok() {
            true => Ok(false),
            false => Err(error),
        }
    }

    async fn set_mode(&mut self, path: &RemotePath, mode: u32) -> Result<()> {
        let arg = self.argument(path)?;
        let prefix = format!("CHMOD {mode:o} ");
        let mut command = Vec::with_capacity(prefix.len() + arg.len());
        command.extend_from_slice(prefix.as_bytes());
        command.extend_from_slice(&arg);
        self.ftp.site(&command).await.map_err(|e| translate(path, e))
    }

    async fn set_owner(&mut self, path: &RemotePath, _: (u32, u32)) -> Result<()> {
        Err(Error::new(ErrorKind::Unsupported, text!("{path}: FTP cannot change owners")))
    }

    async fn read(&mut self, path: &RemotePath, offset: u64) -> Result<Box<dyn RemoteReader>> {
        self.freshen().await?;
        self.start_at(offset).await?;
        let cmd = build_cmd(b"RETR", &self.argument(path)?);
        match self.ftp.open_data(&cmd, Direction::Download, None).await {
            Ok(stream) => Ok(Box::new(Transfer { stream, path: path.clone() })),
            Err(error) => Err(self.refusal(path, error).await),
        }
    }

    async fn write(&mut self, path: &RemotePath, offset: u64) -> Result<Box<dyn RemoteWriter>> {
        self.freshen().await?;
        self.start_at(offset).await?;
        let cmd = build_cmd(b"STOR", &self.argument(path)?);
        let stream = self
            .ftp
            .open_data(&cmd, Direction::Upload, None)
            .await
            .map_err(|e| translate(path, e))?;
        Ok(Box::new(Transfer { stream, path: path.clone() }))
    }

    async fn write_new_small(
        &mut self,
        path: &RemotePath,
        data: &[u8],
        direct_sent: &AtomicU64,
    ) -> Result<Option<Metadata>> {
        if self.exists(path, false).await? {
            return Ok(None);
        }
        self.freshen().await?;
        let arg = self.argument(path)?;
        let cmd = build_cmd(b"STOR", &arg);
        let mut stream = self
            .ftp
            .open_data(&cmd, Direction::Upload, None)
            .await
            .map_err(|e| translate(path, e))?;
        direct_sent.store(data.len().max(1) as u64, Ordering::Relaxed);
        let write_res = async {
            if !data.is_empty() {
                stream.write_all(data).await.map_err(|e| lost(path, e))?;
            }
            stream.finish().await.map_err(|e| translate(path, e))
        }
        .await;
        if let Err(error) = write_res {
            if !error.is_transient() && self.ftp.is_usable() {
                let _ = self.ftp.dele(&arg).await;
            }
            return Err(error);
        }
        self.stat(path).await.map(Some)
    }
}

impl FtpRemote {
    /// Checks whether anything exists at `path`, preferring single-RTT control-channel probes when
    /// the server's semantics are known.
    ///
    /// When `fresh_parent` is `false`, `vsftpd` falls back to `stat` (`LIST -a`) so pre-existing
    /// dangling symlinks in existing folders are detected instead of being followed by `STOR`.
    pub(super) async fn exists(&mut self, path: &RemotePath, fresh_parent: bool) -> Result<bool> {
        let arg = self.argument(path)?;
        if self.has_facts && self.ftp.pure_ftpd {
            match self.ftp.mlst(&arg).await {
                Ok(_) => return Ok(true),
                // Pure-FTPd's `MLST` uses `lstat()`: `550` means either absent or an unsearchable
                // parent (in which case `STOR` also fails without overwriting anything).
                Err(FtpError::UnexpectedResponse(response)) if response.code == 550 => {
                    return Ok(false);
                }
                Err(FtpError::UnexpectedResponse(_)) => {}
                Err(error) => return Err(translate(path, error)),
            }
        } else if fresh_parent
            && self.ftp.vsftpd
            && self.has_size
            && (self.home.is_ok() || path.as_bytes().starts_with(b"/"))
        {
            match self.ftp.vsftpd_exists(&arg).await {
                Ok(Some((exists, strayed))) => {
                    self.strayed |= strayed;
                    return Ok(exists);
                }
                Ok(None) => {}
                Err(error) => return Err(translate(path, error)),
            }
        } else if self.has_size && !self.has_facts {
            match self.ftp.size(&arg).await {
                Ok(_) => return Ok(true),
                Err(FtpError::UnexpectedResponse(_)) => {}
                Err(error) => return Err(translate(path, error)),
            }
        }
        match self.stat(path).await {
            Ok(_) => Ok(true),
            Err(error) if error.kind == ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub(super) async fn read_small(
        &mut self,
        path: &RemotePath,
        expected_size: Option<u64>,
        limit: u64,
    ) -> Result<Vec<u8>> {
        if expected_size.is_some_and(|size| size > limit) {
            return Err(Error::new(
                ErrorKind::TooLarge,
                text!("{path} is larger than {limit} bytes"),
            ));
        }
        self.freshen().await?;
        let cmd = build_cmd(b"RETR", &self.argument(path)?);
        let read_buffer = expected_size
            .and_then(|s| usize::try_from(s).ok())
            .unwrap_or(64 * 1024)
            .saturating_add(4096)
            .clamp(16 * 1024, tls::READ_BUFFER);
        let mut stream = match deadline(STEP, text_later!("opening the file"), async {
            Ok(self.ftp.open_data_with_buffer(&cmd, Direction::Download, None, read_buffer).await)
        })
        .await?
        {
            Ok(stream) => stream,
            Err(error) => return Err(self.refusal(path, error).await),
        };
        let capacity = expected_size.unwrap_or(16 * 1024).min(limit) as usize;
        // Reserve 1 extra byte so the trailing EOF read does not reallocate an exact-fit buffer.
        let mut data = Vec::with_capacity(capacity.saturating_add(1));
        loop {
            let read = deadline(STEP, text_later!("downloading"), async {
                stream.read_buf(&mut data).await.map_err(|e| lost(path, e))
            })
            .await?;
            if read == 0 {
                break;
            }
            if data.len() as u64 > limit {
                return Err(Error::new(
                    ErrorKind::TooLarge,
                    text!("{path} is larger than {limit} bytes"),
                ));
            }
        }
        deadline(STEP, text_later!("finishing the download"), async {
            stream.finish().await.map_err(|e| translate(path, e))
        })
        .await?;
        if let Some(expected) = expected_size
            && (data.len() as u64) < expected
        {
            return Err(Error::new(
                ErrorKind::RemoteChanged,
                text!("{path} was changed in the meantime"),
            ));
        }
        Ok(data)
    }

    pub(super) async fn write_small_direct(
        &mut self,
        path: &RemotePath,
        data: &[u8],
    ) -> Result<()> {
        self.freshen().await?;
        let arg = self.argument(path)?;
        let cmd = build_cmd(b"STOR", &arg);
        let mut stream = deadline(STEP, text_later!("opening the file"), async {
            self.ftp.open_data(&cmd, Direction::Upload, None).await.map_err(|e| translate(path, e))
        })
        .await?;
        let write_res = deadline(STEP, text_later!("uploading"), async {
            if !data.is_empty() {
                stream.write_all(data).await.map_err(|e| lost(path, e))?;
            }
            stream.finish().await.map_err(|e| translate(path, e))
        })
        .await;
        if let Err(ref error) = write_res
            && !error.is_transient()
            && self.ftp.is_usable()
        {
            let _ = self.ftp.dele(&arg).await;
        }
        write_res
    }

    /// Explains why the server refused to do something with an existing `path`. Servers word "no
    /// such file" in endless ways, so if the text does not settle it, the parent folder does.
    async fn refusal(&mut self, path: &RemotePath, error: FtpError) -> Error {
        let error = translate(path, error);
        if error.kind == ErrorKind::Server
            && path.file_name().is_some()
            && let Err(found) = self.stat(path).await
            && found.kind == ErrorKind::NotFound
        {
            return found;
        }
        error
    }

    /// Some servers refuse to delete the folder that the session is in, and that is often the one it
    /// has just listed. Not done after each listing, as it takes a round trip.
    async fn go_home(&mut self) -> Result<()> {
        if self.strayed
            && let Ok(home) = self.home.clone()
        {
            match self.enter(&home).await? {
                Ok(()) => self.strayed = false,
                // It may not matter to this server.
                Err(FtpError::UnexpectedResponse(_)) => {}
                Err(error) => return Err(translate(home, error)),
            }
        }
        Ok(())
    }

    async fn start_at(&mut self, offset: u64) -> Result<()> {
        self.ftp.resume_transfer(offset).await.map_err(|e| translate(text!("transfer"), e))
    }
}

struct Transfer {
    stream: TransferStream,
    path: RemotePath,
}

#[async_trait]
impl RemoteReader for Transfer {
    async fn finish(self: Box<Self>) -> Result<()> {
        self.stream.finish().await.map_err(|e| translate(&self.path, e))
    }

    fn explain(&self, error: io::Error) -> Error {
        lost(&self.path, error)
    }
}

#[async_trait]
impl RemoteWriter for Transfer {
    async fn finish(self: Box<Self>) -> Result<()> {
        self.stream.finish().await.map_err(|e| translate(&self.path, e))
    }

    fn explain(&self, error: io::Error) -> Error {
        lost(&self.path, error)
    }
}

impl AsyncRead for Transfer {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for Transfer {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggests_the_other_tls_only_where_it_may_help() {
        let suggest = |security, port, is_connected| {
            let target = FtpTarget { host: "localhost".into(), port, user: None, security };
            let error = Error::new(ErrorKind::TimedOut, "no answer");
            let error = target.suggest_other_tls(error, is_connected);
            assert_eq!(error.kind, ErrorKind::TimedOut);
            error.message
        };
        assert!(suggest(Security::Implicit, None, false).contains("try that unless"));
        assert!(suggest(Security::Explicit, Some(990), true).contains("Port 990"));
        assert!(suggest(Security::None, Some(990), true).contains("Port 990"));
        for (security, port, is_connected) in [
            (Security::Implicit, None, true),
            (Security::Implicit, Some(2121), false),
            (Security::Explicit, None, true),
            (Security::Explicit, Some(990), false),
        ] {
            assert_eq!(suggest(security, port, is_connected), "no answer");
        }
    }

    #[tokio::test]
    async fn recycled_connections_do_not_keep_server_alive() {
        use tokio::{io::AsyncWriteExt, net::TcpListener};

        use crate::{Secret, SecretRequest, TrustDecision, TrustQuestion};

        struct Silent;

        #[async_trait]
        impl Interaction for Silent {
            async fn secret(&self, _: SecretRequest) -> Option<Secret> {
                None
            }
            async fn trust(&self, _: TrustQuestion) -> TrustDecision {
                TrustDecision::Reject
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket.write_all(b"220 ready\r\n").await.unwrap();
            let mut buf = [0u8; 64];
            let _ = socket.read(&mut buf).await;
        });

        let connector = FtpConnector::new(
            FtpTarget {
                host: "127.0.0.1".into(),
                port: Some(addr.port()),
                user: None,
                security: Security::None,
            },
            Arc::new(Silent),
        )
        .unwrap();
        let weak = Arc::downgrade(&connector.0);
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let ftp = FtpClient::connect_plain(crate::route::Socket::Tcp(tcp), CONNECT).await.unwrap();
        let remote = FtpRemote {
            server: connector.0.clone(),
            ftp,
            generation: 0,
            home: Ok(RemotePath::from("/")),
            strayed: false,
            has_facts: false,
            has_mdtm: false,
            has_size: false,
        };
        connector.0.recycle(remote);
        assert_eq!(connector.0.recycled.lock().unwrap().len(), 1);
        drop(connector);
        assert!(weak.upgrade().is_none(), "Server must drop without a strong-reference cycle");
        server_task.await.unwrap();
    }
}
