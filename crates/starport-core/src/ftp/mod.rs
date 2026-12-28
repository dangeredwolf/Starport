//! FTP, with TLS unless the caller explicitly asks for none.

mod client;
mod listing;

use std::{
    collections::HashMap,
    io,
    pin::Pin,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use async_trait::async_trait;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf},
    sync::Mutex,
};

use crate::{
    Capabilities, Connector, Entry, EntryKind, Error, ErrorKind, Interaction, Metadata, Purpose,
    Remote, RemotePath, RemoteReader, RemoteWriter, Result, Secret,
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
    password: Mutex<Password>,
    /// Whether it refuses data connections that do not resume the TLS session of the control connection,
    /// once we know.
    wants_resumption: OnceLock<bool>,
}

#[derive(Clone, Default)]
struct Password {
    value: Option<Secret>,
    /// It has let us in before, so a refusal now is about something else.
    proven: bool,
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
            password: Mutex::default(),
            wants_resumption: OnceLock::new(),
        })))
    }
}

impl Server {
    fn user(&self) -> &str {
        self.target.user.as_deref().unwrap_or("anonymous")
    }

    async fn greet(&self) -> Result<FtpClient> {
        let host = self.target.host.as_str();
        loop {
            // New for each attempt. The data connections use it as well, so they can resume the
            // TLS session of this control connection.
            let tls = tls::with_own_sessions(&self.tls);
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
            let answer = deadline(STEP, text_later!("logging in"), async {
                Ok(ftp.login(self.user(), value.as_str()).await)
            })
            .await?;
            match answer {
                Ok(()) => {
                    password.proven = true;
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
        FtpRemote::prepare(ftp, self.clone()).await
    }
}

#[async_trait]
impl Connector for FtpConnector {
    async fn open(&self, _: Purpose) -> Result<Box<dyn Remote>> {
        Ok(Box::new(self.0.open().await?))
    }

    fn suspect(&self) {
        self.0.route.suspect();
    }

    async fn disconnect(&self) {
        self.0.route.release().await;
    }
}

struct FtpRemote {
    server: Arc<Server>,
    ftp: FtpClient,
    /// Where the session started, or why the server would not say. Asked before anything else, as
    /// listing a folder moves the session there.
    home: Result<RemotePath>,
    /// The session may be in some other folder than `home`.
    strayed: bool,
    /// Listings in a defined format, instead of whatever `LIST` prints.
    has_facts: bool,
    has_mdtm: bool,
}

impl FtpRemote {
    async fn prepare(mut ftp: FtpClient, server: Arc<Server>) -> Result<Self> {
        let host = &server.target.host;
        deadline(STEP, text_later!("setting up the session"), async {
            let features: HashMap<String, Option<String>> = match ftp.feat().await {
                Ok(features) => features,
                Err(FtpError::UnexpectedResponse(_)) => HashMap::new(),
                Err(error) => return Err(translate(host, error)),
            };
            let has = |name: &str| features.contains_key(name);
            if has("UTF8") {
                // Some servers have it always on and refuse the command.
                match ftp.opts("UTF8", Some("ON")).await {
                    Ok(()) | Err(FtpError::UnexpectedResponse(_)) => {}
                    Err(error) => return Err(translate(host, error)),
                }
            }
            let offered = features.get("MLST").and_then(Option::as_deref).unwrap_or_default();
            // An explicit TLS greeting is unauthenticated. Also require the
            // Pure-FTPd extensions on the logged-in control connection.
            ftp.pure_ftpd &=
                has("PRET") && has("ESTA") && has("ESTP") && offered.contains("sizd*;");
            if let Some(facts) = listing::with_permissions(offered) {
                match ftp.opts("MLST", Some(&facts)).await {
                    Ok(()) | Err(FtpError::UnexpectedResponse(_)) => {}
                    Err(error) => return Err(translate(host, error)),
                }
            }
            ftp.set_extended_passive(has("EPSV"));
            let home = ftp.binary_and_home().await.map_err(|e| translate(host, e))?;
            let home = match home.map_err(|e| translate(text!("home"), e)) {
                Ok(path) => Ok(RemotePath::new(path)),
                Err(error) if error.is_transient() => return Err(error),
                // Everything but relative paths works without.
                Err(error) => Err(error),
            };
            let (has_facts, has_mdtm) = (has("MLST"), has("MDTM"));
            Ok(Self { server: server.clone(), home, strayed: false, has_facts, has_mdtm, ftp })
        })
        .await
    }

    /// Makes sure that the server will take the next data connection. For some, that takes a new control
    /// connection every now and then. To find out by a failed upload would be too late, as the server has
    /// emptied the file by then.
    async fn freshen(&mut self) -> Result<()> {
        if self.ftp.can_resume() || self.server.wants_resumption.get() == Some(&false) {
            return Ok(());
        }
        if self.server.wants_resumption.get().is_none()
            && let Ok(Some(answer)) = tokio::time::timeout(STEP, self.wants_resumption()).await
        {
            let _ = self.server.wants_resumption.set(answer);
        }
        *self = self.server.open().await?;
        Ok(())
    }

    /// Tries it with a listing, after which this connection may not be good for anything else. `None` if
    /// that did not settle it.
    async fn wants_resumption(&mut self) -> Option<bool> {
        let result = match self.ftp.open_data(b"NLST", Direction::Download, None).await {
            Ok(mut stream) => match stream.read_u8().await {
                Ok(_) => return Some(false),
                Err(_) => stream.finish().await,
            },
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
    fn argument(&self, path: &RemotePath) -> Result<Vec<u8>> {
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
}

impl FtpRemote {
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
}
