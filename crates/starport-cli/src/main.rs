//! Drives starport-core from a terminal. A test bench for the core, not a product.

mod sync;

use std::{
    io::{IsTerminal, Write},
    path::PathBuf,
    process::ExitCode,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use async_trait::async_trait;
use clap::{Parser, Subcommand};
use percent_encoding::percent_decode_str;
use starport_core::{
    CopyLedger, Entry, EntryKind, Error, ErrorKind, Existing, Forward, ForwardKind, HashAlgorithm,
    Interaction, JumpHost, Ledger, Origin, Problem, RemotePath, Result, Route, Secret,
    SecretRequest, Session, Site, Tally, TrustDecision, TrustQuestion, Tunnel, TunnelStatus,
    copy_entry, download_tree,
    ftp::{FtpConnector, FtpTarget, Security},
    hash_file, local_name, move_entry,
    nfs::{NfsConnector, NfsTarget},
    remove_tree,
    s3::{S3Connector, S3Target},
    sftp::{SftpConnector, SshTarget},
    smb::{SmbConnector, SmbTarget},
    upload_tree, vault,
    webdav::{WebdavConnector, WebdavTarget},
};

#[derive(Parser)]
#[command(name = "starport", version, about = "Command-line client for Starport's core")]
struct Arguments {
    #[command(flatten)]
    options: Options,
    #[command(subcommand)]
    command: Command,
}

#[derive(clap::Args, Default)]
struct Options {
    /// Read this SSH configuration instead of ~/.ssh/config
    #[arg(short = 'F', long, global = true)]
    ssh_config: Option<PathBuf>,
    /// Log in to the SSH server with the key in this file only. Servers on the way there use what the SSH
    /// configuration says
    #[arg(short = 'i', long, global = true)]
    ssh_key: Option<String>,
    /// Go through these SSH servers, like `user@host:port`, with commas in between if there are several
    #[arg(short = 'J', long, global = true, value_name = "SERVERS")]
    jump: Option<String>,
    /// Region of an S3 server that does not say which one it expects
    #[arg(long, global = true)]
    region: Option<String>,
    /// Port of the service that opens the shares of an NFS server, if it cannot be asked for it
    #[arg(long, global = true)]
    mount_port: Option<u16>,
}

/// Locations look like `sftp://user@host:port/path`. The scheme may also be `ftp` (requires TLS),
/// `ftps` (TLS from the start) or `ftp+insecure`. Paths are absolute; `/~/` starts at home.
///
/// For S3 they look like `s3://access-key@host:port/bucket/path`, or `s3+insecure` without TLS.
/// For SMB they look like `smb://user@host/share/path`, or `smb+insecure` without encryption.
///
/// For WebDAV it is `davs`, or `dav+insecure` without TLS, and the path is that of the web address.
///
/// For NFS they look like `nfs://uid:gid@host:port/path`, all of which but the host may be left out.
///
/// What is in the Cryptomator vault in `path` is in `path/decrypted.cryptomator`.
///
/// Passwords are asked for, unless STARPORT_PASSWORD has one that the server accepts. They cannot be part of a
/// location. To copy between two servers, STARPORT_PASSWORD is not used, as it is not known whose it is.
#[derive(Subcommand)]
enum Command {
    /// Connect, and report how it went
    Check { location: String },
    /// List a folder
    Ls { location: String },
    /// Download a file or folder
    Get {
        location: String,
        local: Option<PathBuf>,
        /// Replace files, and merge folders, that already exist
        #[arg(long)]
        replace: bool,
    },
    /// Upload a file or folder into a folder
    Put {
        local: PathBuf,
        location: String,
        /// Replace files, and merge folders, that already exist
        #[arg(long)]
        replace: bool,
    },
    /// Copy a file or folder from one server into a folder on another
    Cp {
        location: String,
        folder: String,
        /// Replace files, and merge folders, that already exist
        #[arg(long)]
        replace: bool,
        /// Delete the original once everything has arrived
        #[arg(long)]
        r#move: bool,
    },
    /// Bring two folders in line, at least one of which is on a server
    ///
    /// Unless told otherwise, changes go both ways: whatever was added, changed, or deleted on either side
    /// since the last time also is on the other. The first time, nothing is deleted.
    ///
    /// Shows what is going to happen, and asks before anything does. Links are left alone, and
    /// permissions stay as they are.
    Sync(sync::Arguments),
    /// Create a folder
    Mkdir { location: String },
    /// Create a folder with a Cryptomator vault in it
    MakeVault { location: String },
    /// Create a symbolic link at LOCATION. TARGET is an absolute or link-relative server path
    Symlink { target: String, location: String },
    /// Print a link to a file on S3 that works without logging in
    Link {
        location: String,
        /// For how long, up to 7 days
        #[arg(long, default_value_t = 1)]
        hours: u64,
    },
    /// Print the hash of a file. The server calculates it if it can, otherwise the file is downloaded
    /// without keeping it
    Hash {
        location: String,
        #[arg(short, long, value_enum, default_value_t = Algorithm::Sha256)]
        algorithm: Algorithm,
    },
    /// Delete a file, or a folder with everything in it
    Rm { location: String },
    /// Rename within a server
    Mv { location: String, new_path: String },
    /// Open ports that lead through an SSH server, until this is interrupted
    ///
    /// Without a BIND address, only this computer can connect, or for -R the server itself. A PORT of 0 is any
    /// that is free.
    #[command(group = clap::ArgGroup::new("ports").required(true).multiple(true))]
    Tunnel {
        /// An SSH server, like `user@host:port`, or an alias from the SSH configuration
        server: String,
        /// A port on this computer that leads to a host the server can reach
        #[arg(short = 'L', long, group = "ports", value_name = "[BIND:]PORT:HOST:HOSTPORT")]
        local: Vec<String>,
        /// A port on the server that leads to a host this computer can reach
        #[arg(short = 'R', long, group = "ports", value_name = "[BIND:]PORT:HOST:HOSTPORT")]
        remote: Vec<String>,
        /// A port on this computer that is a SOCKS5 proxy
        #[arg(short = 'D', long, group = "ports", value_name = "[BIND:]PORT")]
        dynamic: Vec<String>,
        /// Allow a BIND address that lets other computers connect
        #[arg(long)]
        expose: bool,
    },
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum Algorithm {
    Md5,
    Sha1,
    Sha256,
    Sha512,
    Blake3,
}

impl From<Algorithm> for HashAlgorithm {
    fn from(algorithm: Algorithm) -> Self {
        match algorithm {
            Algorithm::Md5 => Self::Md5,
            Algorithm::Sha1 => Self::Sha1,
            Algorithm::Sha256 => Self::Sha256,
            Algorithm::Sha512 => Self::Sha512,
            Algorithm::Blake3 => Self::Blake3,
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_env("STARPORT_LOG"))
        .with_writer(std::io::stderr)
        .init();
    let arguments = Arguments::parse();
    let result = match arguments.command {
        // For this one, it is the usual way to end.
        Command::Tunnel { .. } => run(arguments).await,
        _ => tokio::select! {
            result = run(arguments) => result,
            _ = tokio::signal::ctrl_c() => Err(cancelled()),
        },
    };
    if result.is_err() {
        clean_up().await;
    }
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("starport: {}", visible(error));
            ExitCode::FAILURE
        }
    }
}

/// What was stopped removes its temporary files from the server in the background, which would end with this.
/// Not for long, and not if the user is in a hurry.
async fn clean_up() {
    let metrics = tokio::runtime::Handle::current().metrics();
    let done = async {
        while metrics.num_alive_tasks() > 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::select! {
        _ = tokio::time::timeout(Duration::from_secs(3), done) => {}
        _ = tokio::signal::ctrl_c() => {}
    }
}

async fn run(arguments: Arguments) -> Result<()> {
    let transfers = matches!(
        arguments.command,
        Command::Get { .. } | Command::Put { .. } | Command::Cp { .. } | Command::Sync(_)
    );
    // Neither server should get to see the password of the other.
    let is_password_for_all = match &arguments.command {
        Command::Cp { location, folder, .. } => {
            parse_location(location)?.is_same_server(&parse_location(folder)?)
        }
        Command::Sync(arguments) => arguments.is_one_server()?,
        _ => true,
    };
    let options = arguments.options;
    let parse = |location: &str| parse(location, &options, transfers, is_password_for_all);
    let open = async |location: &str| {
        let (session, path) = parse(location)?;
        let path = match path {
            Some(path) => path,
            // Other servers know by themselves what "." means.
            None if location.starts_with("dav") => session.home().await?,
            None => RemotePath::new("."),
        };
        Ok::<_, Error>((session, path))
    };
    match arguments.command {
        Command::Check { location } => {
            let (session, _) = parse(&location)?;
            let started = Instant::now();
            session.connect().await?;
            let home = session.home().await?;
            println!("connected in {:.2?}, home is {home}", started.elapsed());
        }
        Command::Ls { location } => {
            let (session, path) = open(&location).await?;
            let mut entries = session.list(&path).await?;
            entries.sort_by(|a, b| a.name.cmp(&b.name));
            entries.iter().for_each(print);
        }
        Command::Get { location, local, replace } => {
            let (session, path) = open(&location).await?;
            let local = match (local, path.file_name()) {
                (Some(local), _) => local,
                (None, Some(name)) => local_name(name).into(),
                (None, None) => return Err(invalid("name a file or folder to download")),
            };
            let ledger = Ledger::default();
            let transfer = download_tree(&session, &path, &local, existing(replace), &ledger);
            let (saved, problems) = metered(&ledger.tally, transfer).await?;
            println!("saved {}", saved.display());
            report(&problems)?;
        }
        Command::Put { local, location, replace } => {
            let (session, folder) = open(&location).await?;
            let ledger = Ledger::default();
            let transfer = upload_tree(&session, &local, &folder, existing(replace), &ledger);
            let (stored, problems) = metered(&ledger.tally, transfer).await?;
            println!("stored {stored}");
            report(&problems)?;
        }
        Command::Cp { location, folder, replace, r#move } => {
            let (from, path) = open(&location).await?;
            let (to, folder) = open(&folder).await?;
            let kind = from.stat(&path).await?.kind;
            let origin = Origin { session: &from, path: &path, kind };
            let ledger = CopyLedger::default();
            let existing = existing(replace);
            let transfer = async {
                match r#move {
                    true => move_entry(origin, &to, &folder, existing, &ledger).await,
                    false => copy_entry(origin, &to, &folder, existing, &ledger).await,
                }
            };
            let (stored, problems) = metered(ledger.tally(), transfer).await?;
            println!("stored {stored}");
            report(&problems)?;
        }
        Command::Sync(arguments) => {
            let site = async |place: &str| match sync::is_remote(place) {
                true => open(place).await.map(|(session, path)| Site::There(session, path)),
                false => sync::local(place).map(Site::Here),
            };
            let sites = [site(&arguments.first).await?, site(&arguments.second).await?];
            sync::run(arguments, sites, options.jump.as_deref()).await?;
        }
        Command::Mkdir { location } => {
            let (session, path) = open(&location).await?;
            session.make_dir(&path).await?;
        }
        Command::MakeVault { location } => {
            let (session, path) = parse(&location)?;
            let path = path.ok_or_else(|| invalid("name the folder to create"))?;
            let password = ask("Password for the new vault: ".into()).await;
            let again = ask("The same again: ".into()).await;
            let (Some(password), Some(again)) = (password, again) else {
                return Err(invalid("a vault needs a password"));
            };
            if password.as_str() != again.as_str() {
                return Err(invalid("these are not the same"));
            }
            session.create_vault(&path, password).await?;
            println!("created, with its contents in {}", vault::contents_of(&path));
        }
        Command::Symlink { target, location } => {
            let (session, path) = parse(&location)?;
            let path = path.ok_or_else(|| invalid("name the symbolic link to create"))?;
            session.symlink(&path, target.as_bytes()).await?;
        }
        Command::Link { location, hours } => {
            let (session, path) = open(&location).await?;
            let lifetime = Duration::from_secs(hours.saturating_mul(60 * 60));
            println!("{}", session.link(&path, lifetime).await?);
        }
        Command::Hash { location, algorithm } => {
            let (session, path) = open(&location).await?;
            let hash = hash_file(&session, &path, algorithm.into(), |_| {}).await?;
            println!("{}", hash.hex);
        }
        Command::Rm { location } => {
            let (session, path) = parse(&location)?;
            let Some(path) = path.filter(can_be_deleted) else {
                return Err(invalid("name a file or folder to delete"));
            };
            let tally = Tally::default();
            report(&metered(&tally, remove_tree(&session, &path, &tally)).await?)?;
        }
        Command::Mv { location, new_path } => {
            let (session, path) = open(&location).await?;
            session.rename(&path, &RemotePath::new(new_path), false).await?;
        }
        Command::Tunnel { server, local, remote, dynamic, expose } => {
            let kinds = [
                (ForwardKind::Local, local),
                (ForwardKind::Remote, remote),
                (ForwardKind::Dynamic, dynamic),
            ];
            let mut forwards = Vec::new();
            for (kind, rules) in kinds {
                for rule in rules {
                    forwards.push(Forward { is_exposed: expose, ..parse_forward(kind, &rule)? });
                }
            }
            tunnel(options.server(&server)?, forwards).await?;
        }
    }
    Ok(())
}

impl Options {
    /// The servers to go through. None of them get to use the key, as in `ssh`.
    fn jumps(&self) -> Result<Vec<SshTarget>> {
        let mut jumps = match &self.jump {
            Some(jumps) => SshTarget::parse_jumps(jumps)
                .map_err(|_| invalid("-J takes servers like user@host:port, without passwords"))?,
            None => vec![],
        };
        jumps.iter_mut().for_each(|jump| jump.config_file.clone_from(&self.ssh_config));
        Ok(jumps)
    }

    fn server(&self, text: &str) -> Result<SshTarget> {
        let mut servers = SshTarget::parse_jumps(text).map_err(|_| {
            invalid("the SSH server should look like user@host:port, with no password")
        })?;
        let (Some(server), true) = (servers.pop(), servers.is_empty()) else {
            return Err(invalid("name one SSH server, and those on the way there with -J"));
        };
        let (key, config_file) = (self.ssh_key.clone(), self.ssh_config.clone());
        Ok(SshTarget { key, config_file, jumps: self.jumps()?, ..server })
    }
}

/// The way `ssh` has it: `[BIND:]PORT:HOST:HOSTPORT`, or without what follows the port for a proxy.
fn parse_forward(kind: ForwardKind, rule: &str) -> Result<Forward> {
    if kind == ForwardKind::Dynamic {
        return Forward::parse(kind, rule, "");
    }
    // Colons in brackets are part of an address.
    let mut depth = 0;
    let colons = rule.char_indices().filter(|(_, letter)| {
        depth += i32::from(*letter == '[') - i32::from(*letter == ']');
        *letter == ':' && depth == 0
    });
    let colons: Vec<_> = colons.map(|(index, _)| index).collect();
    match colons[..] {
        [middle, _] | [_, middle, _] => Forward::parse(kind, &rule[..middle], &rule[middle + 1..]),
        _ => Err(invalid(format!("{rule} should look like 5433:database.internal:5432"))),
    }
}

/// Goes on until somebody presses Ctrl+C, or something goes wrong.
async fn tunnel(server: SshTarget, forwards: Vec<Forward>) -> Result<()> {
    if forwards.iter().any(|forward| forward.is_open_to_others() && !forward.is_exposed) {
        return Err(invalid("other computers could connect there. Use --expose to allow that"));
    }
    let name = server.host.clone();
    let tunnel = Tunnel::start(server, forwards.clone(), Arc::new(Terminal::default())).await?;
    let mut states = tunnel.watch();
    let mut interrupted = std::pin::pin!(tokio::signal::ctrl_c());
    let mut shown = None;
    let mut problem = None;
    loop {
        let state = states.borrow_and_update().clone();
        match state.status {
            TunnelStatus::Connected if shown.as_ref() != Some(&state.ports) => {
                for (forward, port) in forwards.iter().zip(&state.ports) {
                    let from = match (forward.kind, forward.listen_host.as_str()) {
                        (ForwardKind::Remote, "") => format!("{name}, port {port}"),
                        (_, "") => format!("127.0.0.1:{port}"),
                        (_, host) => starport_core::join_port(host, *port),
                    };
                    match forward.kind {
                        ForwardKind::Dynamic => println!("SOCKS5 proxy on {from}"),
                        _ => println!("{from} leads to {}", forward.destination_text()),
                    }
                }
                shown = Some(state.ports);
            }
            TunnelStatus::Connected if problem.is_some() => eprintln!("connected again"),
            // It would go on trying, but whoever started it is still there.
            TunnelStatus::Waiting(error) if shown.is_none() => return Err(error),
            TunnelStatus::Waiting(ref error) if problem.is_none() => {
                eprintln!("{error}. Trying again");
            }
            TunnelStatus::Failed(error) => return Err(error),
            TunnelStatus::Stopped => return Ok(()),
            _ => {}
        }
        problem = match state.status {
            TunnelStatus::Waiting(error) => Some(error),
            TunnelStatus::Connected => {
                if let Some(error) = state.problem {
                    eprintln!("{error}");
                }
                None
            }
            _ => problem,
        };
        tokio::select! {
            changed = states.changed() => if changed.is_err() {
                return Ok(());
            },
            _ = &mut interrupted => {
                // Or else the server would keep its ports open until it notices.
                tunnel.stop().await;
                return if shown.is_some() { Ok(()) } else { Err(cancelled()) };
            }
        }
    }
}

fn cancelled() -> Error {
    Error::new(ErrorKind::Cancelled, "cancelled")
}

/// Not everything on the server, which is where `sftp://host/` leads, nor the home folder.
fn can_be_deleted(path: &RemotePath) -> bool {
    path.file_name().is_some()
}

/// Keep untrusted names and prompts on one line, without terminal control sequences.
fn visible(value: impl std::fmt::Display) -> String {
    let mut line = String::new();
    for c in value.to_string().chars() {
        if c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') {
            line.extend(c.escape_default());
        } else {
            line.push(c);
        }
    }
    line
}

fn invalid(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidInput, message)
}

#[derive(Debug, PartialEq, Eq)]
struct ParsedLocation {
    scheme: String,
    host: String,
    port: Option<u16>,
    user: Option<String>,
    /// `None` when the URL omitted a path (for example `davs://host`).
    path: Option<RemotePath>,
}

impl ParsedLocation {
    /// Whether both lead to the same account in the same way. If in doubt, they do not.
    fn is_same_server(&self, other: &Self) -> bool {
        self.scheme == other.scheme
            && self.host.eq_ignore_ascii_case(&other.host)
            && (self.port, &self.user) == (other.port, &other.user)
    }
}

/// Whether what comes before the `@` is more than a name. For NFS, it may be `uid:gid`.
fn has_password(scheme: &str, user: &str) -> bool {
    let user = percent_decode_str(user).decode_utf8_lossy();
    let is_number = |text: &str| text.parse::<u32>().is_ok();
    match user.split_once(':') {
        Some((uid, gid)) => scheme != "nfs" || !is_number(uid) || !is_number(gid),
        None => false,
    }
}

/// Errors do not repeat any of it, as there may be a password in there, even if in the wrong place.
fn parse_location(location: &str) -> Result<ParsedLocation> {
    let (scheme, rest) = location
        .split_once("://")
        .ok_or_else(|| invalid("expected something like sftp://host/path"))?;
    let is_webdav = matches!(scheme, "davs" | "dav+insecure");
    if is_webdav && rest.contains(['?', '#']) {
        return Err(invalid("encode # as %23 and ? as %3F in WebDAV locations"));
    }
    let (authority, raw_path) = match rest.split_once('/') {
        Some((authority, path)) => (authority, Some(path)),
        None => (rest, None),
    };
    let (user, host) = match authority.rsplit_once('@') {
        Some((user, _)) if has_password(scheme, user) => {
            return Err(invalid(match scheme {
                "nfs" => "NFS takes numbers like uid:gid before the @, and no password",
                _ => {
                    "a location cannot have a password in it. Leave it out to be asked for it, or set \
                     STARPORT_PASSWORD"
                }
            }));
        }
        Some((user, host)) => {
            let user = if is_webdav || scheme == "nfs" {
                percent_decode_str(user).decode_utf8_lossy().into_owned()
            } else {
                user.to_owned()
            };
            (Some(user), host)
        }
        None => (None, authority),
    };
    let (host, port) = match host.strip_prefix('[').and_then(|h| h.split_once(']')) {
        Some((v6, port)) => (v6, port.strip_prefix(':')),
        None => host.split_once(':').map_or((host, None), |(host, port)| (host, Some(port))),
    };
    let port = port
        .map(|port| port.parse().map_err(|_| invalid("what follows the host is not a port number")))
        .transpose()?;
    let path = raw_path.map(|path| {
        if is_webdav {
            RemotePath::new(percent_decode_str(&format!("/{path}")).collect::<Vec<_>>())
        } else {
            match path {
                "~" => RemotePath::new(""),
                _ if path.starts_with("~/") => RemotePath::new(path[1..].trim_start_matches('/')),
                _ => RemotePath::new(format!("/{path}")),
            }
        }
    });
    Ok(ParsedLocation { scheme: scheme.to_owned(), host: host.to_owned(), port, user, path })
}

fn parse(
    location: &str,
    options: &Options,
    transfers: bool,
    is_password_for_all: bool,
) -> Result<(Session, Option<RemotePath>)> {
    let ParsedLocation { scheme, host, port, user, path } = parse_location(location)?;
    let terminal =
        Arc::new(Terminal { ignores_environment: !is_password_for_all, ..Terminal::default() });
    let jumps = options.jumps()?;
    let route = || Route::through(jumps.clone());
    let ftp = |security| {
        let target = FtpTarget { host: host.clone(), port, user: user.clone(), security };
        Ok::<_, Error>(Session::batch(FtpConnector::through(route(), target, terminal.clone())?, 4))
    };
    let s3 = |encrypted| {
        let (host, access_key) = (host.clone(), user.clone());
        let region = options.region.clone();
        let target = S3Target { host, port, access_key, region, encrypted };
        Ok::<_, Error>(Session::new(S3Connector::through(route(), target, terminal.clone())?, 8))
    };
    let smb = |encrypted| {
        let target = SmbTarget { host: host.clone(), port, user: user.clone(), encrypted };
        Session::new(SmbConnector::through(route(), target, terminal.clone()), 4)
    };
    let webdav = |encrypted| {
        let (host, user) = (host.clone(), user.clone());
        let folder = path.as_ref().map_or_else(String::new, ToString::to_string);
        let target = WebdavTarget { host, port, user, folder, encrypted };
        Ok::<_, Error>(Session::new(
            WebdavConnector::through(route(), target, terminal.clone())?,
            6,
        ))
    };
    let session = match scheme.as_str() {
        "sftp" => {
            let (host, user) = (host.clone(), user.clone());
            let (key, config_file) = (options.ssh_key.clone(), options.ssh_config.clone());
            let jumps = jumps.clone();
            let target = SshTarget { host, user, port, key, config_file, own: None, jumps };
            let connector = match transfers {
                true => SftpConnector::new(target, terminal.clone()),
                false => SftpConnector::for_browsing(target, terminal.clone()),
            };
            Session::new(connector, 2)
        }
        "ftp" => ftp(Security::Explicit)?,
        "ftps" => ftp(Security::Implicit)?,
        "ftp+insecure" => ftp(Security::None)?,
        "s3" => s3(true)?,
        "s3+insecure" => s3(false)?,
        "smb" => smb(true),
        "smb+insecure" => smb(false),
        "davs" => webdav(true)?,
        "dav+insecure" => webdav(false)?,
        "nfs" if !jumps.is_empty() => {
            return Err(Error::new(ErrorKind::Unsupported, "NFS cannot go through SSH servers"));
        }
        "nfs" => {
            let mount_port = options.mount_port;
            let (host, user) = (host.clone(), user.clone());
            Session::new(NfsConnector::new(NfsTarget { host, port, mount_port, user }), 4)
        }
        _ => {
            return Err(invalid(
                "the location does not start with a supported protocol, like sftp:// or davs://",
            ));
        }
    };
    if let Some(path) = &path {
        session.head_for(path);
    }
    session.ask_through(terminal);
    Ok((session, path))
}

fn print(entry: &Entry) {
    let metadata = &entry.metadata;
    let kind = match metadata.kind {
        EntryKind::File => '-',
        EntryKind::Directory => 'd',
        EntryKind::Symlink => 'l',
        EntryKind::Other => '?',
    };
    let mode = metadata.mode.map_or("----".into(), |mode| format!("{mode:04o}"));
    let size = metadata.size.map_or("-".into(), |size| size.to_string());
    let age = metadata
        .modified
        .and_then(|time| SystemTime::now().duration_since(time).ok())
        .map_or("-".into(), |age| match age.as_secs() {
            s if s < 3600 => format!("{}m", s / 60),
            s if s < 86400 => format!("{}h", s / 3600),
            s => format!("{}d", s / 86400),
        });
    println!("{kind}{mode} {size:>14} {age:>7}  {}", visible(String::from_utf8_lossy(&entry.name)));
}

fn existing(replace: bool) -> Existing {
    if replace { Existing::Replace } else { Existing::Fail }
}

fn report(problems: &[Problem]) -> Result<()> {
    for problem in problems {
        eprintln!("{}", visible(&problem.error));
    }
    match problems.len() {
        0 => Ok(()),
        count => Err(Error::new(ErrorKind::Server, format!("{count} items were left out"))),
    }
}

/// Shows progress while `work` runs, and the speed at the end.
async fn metered<T>(tally: &Tally, work: impl Future<Output = Result<T>>) -> Result<T> {
    let started = Instant::now();
    let visible = std::io::stderr().is_terminal();
    let show = async {
        loop {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let now = tally.totals();
            let more = if now.counted { "" } else { "+" };
            eprint!(
                "\r{}/{}{more} files, {}/{}{more} KiB ",
                now.files_done,
                now.files,
                now.bytes_done / 1024,
                now.bytes / 1024
            );
            let _ = std::io::stderr().flush();
        }
    };
    let result = tokio::select! {
        result = work => result,
        () = show, if visible => unreachable!(),
    };
    let (totals, elapsed) = (tally.totals(), started.elapsed());
    let rate = totals.bytes_done as f64 / elapsed.as_secs_f64() / 1_048_576.0;
    if visible {
        eprintln!();
    }
    eprintln!("{} files in {elapsed:.2?} ({rate:.1} MiB/s)", totals.files_done);
    result
}

async fn ask(prompt: String) -> Option<Secret> {
    let answer = tokio::task::spawn_blocking(move || rpassword::prompt_password(prompt));
    answer.await.ok()?.ok().map(Secret::new)
}

#[derive(Default)]
struct Terminal {
    /// If this is not about the server itself, but about one on the way there.
    jump_host: Option<String>,
    /// If there is another server that the password in `STARPORT_PASSWORD` may be for.
    ignores_environment: bool,
}

impl Terminal {
    /// What to answer without asking anybody. `password` is what the environment has.
    fn known_answer(&self, request: &SecretRequest, password: Option<String>) -> Option<Secret> {
        let is_for_server = self.jump_host.is_none()
            && matches!(request, SecretRequest::Password { retry: false, .. });
        let password = password.filter(|_| is_for_server)?;
        if self.ignores_environment {
            eprintln!("STARPORT_PASSWORD is not used to copy between two servers");
            return None;
        }
        Some(Secret::new(password))
    }
}

#[async_trait]
impl Interaction for Terminal {
    fn for_jump(&self, names: &[JumpHost]) -> Option<Arc<dyn Interaction>> {
        Some(Arc::new(Self {
            jump_host: Some(names.first()?.host.clone()),
            ignores_environment: self.ignores_environment,
        }))
    }

    async fn secret(&self, request: SecretRequest) -> Option<Secret> {
        let known = self.known_answer(&request, std::env::var("STARPORT_PASSWORD").ok());
        if known.is_some() {
            return known;
        }
        if let Some(host) = &self.jump_host {
            eprintln!("The jump host {host} asks:");
        }
        let prompt = match request {
            SecretRequest::Password { user, host, attempts, retry, .. } => {
                for attempt in attempts {
                    eprintln!("  {}", visible(attempt));
                }
                let again = if retry { "That was not accepted. " } else { "" };
                format!("{again}Password for {user}@{host}: ")
            }
            SecretRequest::KeyPassphrase { path, retry, .. } => {
                let again = if retry { "Wrong passphrase. " } else { "" };
                format!("{again}Passphrase for {}: ", path.display())
            }
            SecretRequest::Challenge { host, instructions, prompt, .. } => {
                eprintln!("Challenge from {}:", visible(host));
                if !instructions.is_empty() {
                    eprintln!("{}", visible(instructions));
                }
                prompt
            }
            SecretRequest::Vault { folder, retry, .. } => {
                let again = if retry { "Wrong password. " } else { "" };
                format!("{again}Password for the vault in {folder}: ")
            }
        };
        ask(visible(prompt)).await
    }

    async fn trust(&self, question: TrustQuestion) -> TrustDecision {
        if let Some(host) = &self.jump_host {
            eprintln!("This is about the jump host {host}:");
        }
        match question {
            TrustQuestion::UnknownHost { host, algorithm, fingerprint, known_algorithms } => {
                eprintln!("{host} is not known yet. Its {algorithm} key is {fingerprint}");
                if !known_algorithms.is_empty() {
                    eprintln!("It was previously known by {}", known_algorithms.join(", "));
                }
            }
            TrustQuestion::Certificate { host, fingerprint, problem } => {
                eprintln!("The certificate of {host} is not trusted: {problem}\n  {fingerprint}");
            }
            TrustQuestion::Command { host, command_line } => {
                eprintln!(
                    "To connect to {host}, your SSH configuration runs this:\n  {command_line}"
                );
                eprint!("Run it? [y]es, [N]o: ");
                return match answer().await.as_str() {
                    "y" | "yes" => TrustDecision::Once,
                    _ => TrustDecision::Reject,
                };
            }
        }
        eprint!("Trust it? [y]es, [o]nce, [N]o: ");
        match answer().await.as_str() {
            "y" | "yes" => TrustDecision::Always,
            "o" | "once" => TrustDecision::Once,
            _ => TrustDecision::Reject,
        }
    }
}

async fn answer() -> String {
    // A thread of its own: nobody waits for that one if somebody presses Ctrl+C instead.
    let (reply, answer) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = reply.send(std::io::stdin().read_line(&mut line).map(|_| line));
    });
    answer.await.ok().and_then(Result::ok).unwrap_or_default().trim().to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_something_with_a_name_can_be_deleted() {
        for (location, expected) in [
            ("sftp://host/", false),
            ("sftp://host//", false),
            ("sftp://host/~", false),
            ("sftp://host/~/", false),
            ("sftp://host/.", false),
            ("sftp://host/folder/..", false),
            ("sftp://host/folder/", true),
            ("sftp://host/~/file", true),
        ] {
            let path = parse_location(location).unwrap().path.unwrap();
            assert_eq!(can_be_deleted(&path), expected, "{location}");
        }
    }

    #[test]
    fn passwords_are_no_part_of_a_location() {
        for location in [
            "sftp://me:hunter2@host/",
            "sftp://me:hunter2@host:port/",
            "sftp://me:hunter2/x@host/",
            "sftp://:hunter2@host/",
            "sftp://me@corp:hunter2@host/",
            "sftp://me%3Ahunter2@host/",
            "ftp://me:hunter2@host",
            "s3://key:hunter2@host/bucket",
            "smb+insecure://me:hunter2@host/share",
            "davs://me:hunter2@host/",
            "davs://me%3ahunter2@host/",
            "davs://me:hunter2#x@host/",
            "nfs://me:hunter2@host/",
            "nfs://1000:hunter2@host/",
            "nfs://1000%3Ahunter2@host/",
            "nfs://1000:100:hunter2@host/",
            "hunter2://me@host/",
            "me:hunter2@host",
        ] {
            let parsed = parse(location, &Options::default(), false, true);
            let error = parsed.err().expect(location);
            assert_eq!(error.kind, ErrorKind::InvalidInput, "{location}");
            assert!(!format!("{error} {error:?}").contains("hunter2"), "{error:?}");
        }
        assert!(parse_location("sftp://me@host/a:b@c").is_ok(), "that is a path");
    }

    #[tokio::test]
    async fn passwords_are_no_part_of_other_servers() {
        for arguments in [
            &["starport", "ls", "-J", "one,me:hunter2@two", "sftp://host/"][..],
            &["starport", "ls", "-J", "me:hunter2", "sftp://host/"],
            &["starport", "tunnel", "-D", "0", "me:hunter2@host"],
            &["starport", "tunnel", "-D", "0", "-J", "me:hunter2@one", "host"],
            &["starport", "cp", "sftp://host/file", "s3://key:hunter2@host/bucket"],
        ] {
            let error = run(Arguments::parse_from(arguments)).await.unwrap_err();
            assert_eq!(error.kind, ErrorKind::InvalidInput, "{arguments:?}");
            assert!(!format!("{error} {error:?}").contains("hunter2"), "{error:?}");
        }
    }

    #[test]
    fn only_the_same_server_shares_a_password() {
        let is_same = |one: &str, other: &str| {
            parse_location(one).unwrap().is_same_server(&parse_location(other).unwrap())
        };
        assert!(is_same("sftp://me@host/a", "sftp://me@HOST/b"));
        for other in [
            "sftp://me@other/a",
            "sftp://you@host/a",
            "sftp://host/a",
            "sftp://me@host:2222/a",
            "ftp://me@host/a",
            "ftp+insecure://me@host/a",
        ] {
            assert!(!is_same("sftp://me@host/a", other), "{other}");
        }
    }

    #[test]
    fn the_environment_only_answers_for_a_single_server() {
        let request = |retry| SecretRequest::Password {
            user: "me".into(),
            host: "host".into(),
            port: 22,
            attempts: vec![],
            retry,
        };
        let answer = |terminal: &Terminal, retry| {
            let answer = terminal.known_answer(&request(retry), Some("hunter2".into()));
            answer.map(|password| password.as_str().to_owned())
        };
        let usual = Terminal::default();
        assert_eq!(answer(&usual, false).as_deref(), Some("hunter2"));
        assert_eq!(answer(&usual, true), None);
        assert!(usual.known_answer(&request(false), None).is_none());
        let copying = Terminal { ignores_environment: true, ..Terminal::default() };
        assert_eq!(answer(&copying, false), None);
        let jump = Terminal { jump_host: Some("jump".into()), ..Terminal::default() };
        assert_eq!(answer(&jump, false), None);
    }

    #[test]
    fn terminal_output_keeps_names_on_one_line() {
        assert_eq!(visible("é\n\x1b[2J"), r"é\n\u{1b}[2J");
    }

    #[test]
    fn webdav_paths_keep_tildes_and_decode_once() {
        for url in ["davs://nas/home/#recycle", "dav+insecure://nas/home/What?.txt"] {
            assert!(parse_location(url).is_err());
        }
        let encoded = parse_location("davs://nas/home/%23recycle/What%3F.txt").unwrap();
        assert_eq!(encoded.path, Some("/home/#recycle/What?.txt".into()));
        let tilde = parse_location("davs://host/~alice/files").unwrap();
        assert_eq!(tilde.path, Some("/~alice/files".into()));

        let encoded = parse_location("davs://host/%7Ealice/a%20b").unwrap();
        assert_eq!(encoded.path, Some("/~alice/a b".into()));

        let double_percent = parse_location("dav+insecure://a%40b@host:8080/%2520/c%20d").unwrap();
        assert_eq!(double_percent.user.as_deref(), Some("a@b"));
        assert_eq!(double_percent.port, Some(8080));
        assert_eq!(double_percent.path, Some("/%20/c d".into()));

        let host_only = parse_location("davs://host").unwrap();
        assert_eq!(host_only.path, None);

        let root = parse_location("davs://host/").unwrap();
        assert_eq!(root.path, Some("/".into()));
    }

    #[test]
    fn non_webdav_paths_preserve_home_tilde_spelling() {
        assert_eq!(
            parse_location("sftp://host/~backup/x").unwrap().path,
            Some("/~backup/x".into())
        );
        assert_eq!(parse_location("sftp://host/~/files").unwrap().path, Some("files".into()));
        assert_eq!(parse_location("sftp://host").unwrap().path, None);
    }

    #[tokio::test]
    async fn symlink_requires_a_name_and_a_supported_provider() {
        for (location, kind) in [
            ("sftp://host", ErrorKind::InvalidInput),
            ("sftp://host/dir/..", ErrorKind::InvalidInput),
            ("ftp://host/link", ErrorKind::Unsupported),
            ("davs://host/link", ErrorKind::Unsupported),
        ] {
            let arguments = Arguments::parse_from(["starport", "symlink", "../file", location]);
            assert_eq!(run(arguments).await.unwrap_err().kind, kind);
        }
    }

    #[tokio::test]
    async fn rm_rejects_omitted_target() {
        for location in ["davs://host", "dav+insecure://host", "sftp://host", "sftp://host/~"] {
            let arguments = Arguments {
                options: Options::default(),
                command: Command::Rm { location: location.into() },
            };
            let error = run(arguments).await.unwrap_err();
            assert_eq!(error.kind, ErrorKind::InvalidInput, "{location}: {error}");
        }
    }

    #[test]
    fn forwards_are_written_like_for_ssh() {
        let forward = |kind, rule: &str| {
            let forward = parse_forward(kind, rule).map_err(|error| error.kind)?;
            Ok((forward.listen_text(), forward.destination_text()))
        };
        for (rule, listen, destination) in [
            ("5433:db.internal:5432", "5433", "db.internal:5432"),
            ("0:db:5432", "", "db:5432"),
            ("0.0.0.0:80:[fe80::1]:8080", "0.0.0.0:80", "[fe80::1]:8080"),
            ("[::1]:80:db:81", "[::1]:80", "db:81"),
        ] {
            let expected = Ok((listen.to_owned(), destination.to_owned()));
            assert_eq!(forward(ForwardKind::Local, rule), expected, "{rule}");
        }
        assert_eq!(forward(ForwardKind::Dynamic, "1080"), Ok(("1080".into(), "".into())));
        for rule in ["", "80", "80:db", "a:db:80", "80:db:99999", "1:2:3:4:5"] {
            assert_eq!(forward(ForwardKind::Local, rule), Err(ErrorKind::InvalidInput), "{rule}");
        }
    }

    #[test]
    fn jump_hosts_are_written_like_for_ssh() {
        let arguments = ["starport", "ls", "-J", "me@one:2222,two", "-i", "key", "sftp://three/"];
        let options = Arguments::parse_from(arguments).options;
        let server = options.server("you@three:23").unwrap();
        assert_eq!((server.user.as_deref(), server.port), (Some("you"), Some(23)));
        assert_eq!(server.key.as_deref(), Some("key"));
        let [one, two] = &server.jumps[..] else { panic!("{:?}", server.jumps) };
        assert_eq!(
            (one.user.as_deref(), one.host.as_str(), one.port),
            (Some("me"), "one", Some(2222))
        );
        assert_eq!((two.host.as_str(), &two.key), ("two", &None));
        assert!(options.server("one,two").is_err());
    }

    #[tokio::test]
    async fn other_computers_are_only_let_in_on_request() {
        let arguments = ["starport", "tunnel", "-D", "0.0.0.0:0", "nowhere.invalid"];
        let error = run(Arguments::parse_from(arguments)).await.unwrap_err();
        assert!(error.message.contains("--expose"), "{error}");
        assert!(Arguments::try_parse_from(["starport", "tunnel", "nowhere.invalid"]).is_err());
    }

    #[test]
    fn nfs_user_accepts_literal_and_percent_encoded_forms() {
        for location in [
            "nfs://1000:100@nas/srv/data",
            "nfs://1000%3A100@nas/srv/data",
            "nfs://1000%3a100@nas/srv/data",
        ] {
            let parsed = parse_location(location).unwrap();
            assert_eq!(parsed.scheme, "nfs", "{location}");
            assert_eq!(parsed.user.as_deref(), Some("1000:100"), "{location}");
            assert_eq!(parsed.host, "nas", "{location}");
            assert_eq!(parsed.path, Some(RemotePath::from("/srv/data")), "{location}");
        }

        let no_path = parse_location("nfs://1000%3A100@nas").unwrap();
        assert_eq!(no_path.user.as_deref(), Some("1000:100"));
        assert_eq!(no_path.host, "nas");
        assert_eq!(no_path.path, None);

        // Decoded only once, not repeatedly.
        let double_encoded = parse_location("nfs://1000%253A100@nas").unwrap();
        assert_eq!(double_encoded.user.as_deref(), Some("1000%3A100"));

        let uid_only = parse_location("nfs://1000@nas:20049/").unwrap();
        assert_eq!(uid_only.user.as_deref(), Some("1000"));
        assert_eq!(uid_only.port, Some(20049));

        let no_user = parse_location("nfs://nas/srv/data").unwrap();
        assert_eq!(no_user.user, None);
    }

    #[tokio::test]
    async fn nfs_parsed_session_accepts_literal_and_encoded_uid_gid() {
        // Bind and immediately close an ephemeral port so connect fails fast after Identity::parse.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        for location in [
            format!("nfs://1000:100@127.0.0.1:{port}/srv/data"),
            format!("nfs://1000%3A100@127.0.0.1:{port}/srv/data"),
        ] {
            let (session, path) = parse(&location, &Options::default(), false, true).unwrap();
            assert_eq!(path, Some(RemotePath::from("/srv/data")));
            let error = session.connect().await.unwrap_err();
            assert_eq!(error.kind, ErrorKind::Unreachable, "{location}: {error}");
        }

        let location = format!("nfs://1000%253A100@127.0.0.1:{port}/srv/data");
        let (session, _) = parse(&location, &Options::default(), false, true).unwrap();
        let error = session.connect().await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidInput, "{error}");
    }
}
