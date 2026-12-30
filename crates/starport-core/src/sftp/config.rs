//! Works out how to reach a host the way `ssh` would, by asking `ssh`.
//!
//! `ssh -G` prints the configuration that applies to a host, with every `Include`, `Match` and
//! wildcard already evaluated. Reimplementing that would only add ways to disagree with it.

use std::{
    borrow::Cow,
    env,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use futures_util::future::BoxFuture;
use starport_text::{text, text_later};

use super::{
    gateway::Gateway,
    keys::KeyRing,
    proxy::{Names, PASSWORD_VARIABLE, ProxyCommand},
};
use crate::{Error, ErrorKind, JumpHost, Result, error::deadline, route::Way};

/// Servers that lead to servers that lead to servers. More than this can only be a mistake.
const MOST_JUMPS: usize = 10;

/// Where every `ssh` looks if no key is configured.
const USUAL_KEYS: [&str; 3] = ["~/.ssh/id_ed25519", "~/.ssh/id_ecdsa", "~/.ssh/id_rsa"];
/// Where newer ones look as well: OpenSSH 10.6 for the first, and later ones for the second.
const USUAL_POST_QUANTUM_KEYS: [&str; 2] = ["~/.ssh/id_mldsa44_ed25519", "~/.ssh/id_mldsa87_p384"];

/// What the user asked for. Anything left out comes from their SSH configuration.
#[derive(Debug, Clone, Default)]
pub struct SshTarget {
    /// A host name, address, or `Host` alias.
    pub host: String,
    pub user: Option<String>,
    pub port: Option<u16>,
    /// Log in with this key only, whatever else there is: the path of its file, or with `own`, the
    /// [`id`](super::HeldKey::id) of one of its keys.
    pub key: Option<String>,
    /// Read this instead of `~/.ssh/config`.
    pub config_file: Option<PathBuf>,
    /// Go by this alone, and leave everything in `~/.ssh` and `ssh` itself out of it.
    pub own: Option<OwnFiles>,
    /// The servers to go through, in this order. If there are none, the SSH configuration has a say in it.
    pub jumps: Vec<SshTarget>,
}

impl SshTarget {
    /// The same one, reached through these. They go by the same files.
    pub(crate) fn behind(mut self, jumps: Vec<SshTarget>) -> Self {
        self.jumps = jumps;
        self
    }

    /// What `ssh -J` takes: `user@host:port`, with commas in between if there are several.
    ///
    /// There is no place for a password in there. What looks like `user:password@host` is an error, which does
    /// not repeat it.
    pub fn parse_jumps(text: &str) -> Result<Vec<Self>> {
        let jumps = Self::parse_configured_jumps(text)?;
        let has_password = |jump: &Self| {
            let user = jump.user.as_deref().unwrap_or_default();
            user.contains(':') || user.to_ascii_lowercase().contains("%3a")
        };
        if jumps.iter().any(has_password) {
            return Err(invalid_jump(HIDDEN));
        }
        Ok(jumps)
    }

    /// Those from the SSH configuration, where a colon can only be part of the name, as some gateways want it.
    fn parse_configured_jumps(text: &str) -> Result<Vec<Self>> {
        // A password may have commas in it as well, so any part could be a piece of one.
        let is_harmless = !text.contains(':') && !text.to_ascii_lowercase().contains("%3a");
        let parse = |jump: &str| {
            let jump = jump.trim();
            Self::parse_jump(jump, if is_harmless { jump } else { HIDDEN })
        };
        text.split(',').map(parse).collect()
    }

    /// `shown` stands for it in errors.
    fn parse_jump(text: &str, shown: &str) -> Result<Self> {
        let invalid = || invalid_jump(shown);
        let rest = text.strip_prefix("ssh://").map_or(text, |rest| rest.trim_end_matches('/'));
        let (user, address) = match rest.rsplit_once('@') {
            Some((user, address)) => (Some(user.to_owned()), address),
            None => (None, rest),
        };
        let (host, port) = match address.strip_prefix('[') {
            Some(rest) => {
                let (host, rest) = rest.split_once(']').ok_or_else(invalid)?;
                match rest {
                    "" => (host, None),
                    _ => (host, Some(rest.strip_prefix(':').ok_or_else(invalid)?)),
                }
            }
            None => match address.split_once(':') {
                // An IPv6 address.
                Some((_, rest)) if rest.contains(':') => (address, None),
                Some((host, port)) => (host, Some(port)),
                None => (address, None),
            },
        };
        let port = match port {
            Some(port) => Some(port.parse().ok().filter(|p| *p != 0).ok_or_else(invalid)?),
            None => None,
        };
        let is_name = |name: &str| {
            !name.is_empty()
                && !name.starts_with('-')
                && !name.contains(|c: char| c.is_control() || c.is_whitespace())
        };
        let is_host = is_name(host) && !host.contains(['/', '@', '[', ']']);
        if !is_host || !user.as_deref().is_none_or(is_name) {
            return Err(invalid());
        }
        Ok(Self { host: host.to_owned(), user, port, ..Self::default() })
    }

    /// As in [`parse_jumps`](Self::parse_jumps), if `ssh` would take it. It makes a command out of this, where a
    /// `%` stands for something else.
    fn as_jump(&self) -> Option<String> {
        let is_plain = |name: &str| {
            is_plain(name) && !name.contains(|c: char| c.is_whitespace() || ",/@%".contains(c))
        };
        let user = self.user.as_deref();
        if self.host.is_empty() || !is_plain(&self.host) || !user.is_none_or(is_plain) {
            return None;
        }
        let mut jump = user.map(|user| format!("{user}@")).unwrap_or_default();
        jump.push_str(&bracketed(&self.host));
        if let Some(port) = self.port {
            jump.push_str(&format!(":{port}"));
        }
        Some(jump)
    }

    /// The options that lead `ssh` through the servers on the way. There is none to tell it which key is for
    /// which of them, but the last one can be left to another `ssh`.
    fn jump_options(&self, program: &str) -> Option<Vec<String>> {
        let Some((last, before)) = self.jumps.split_last() else { return Some(vec![]) };
        if before.iter().any(|jump| jump.key.is_some()) {
            return None;
        }
        let list = |jumps: &[Self]| -> Option<String> {
            Some(jumps.iter().map(Self::as_jump).collect::<Option<Vec<_>>>()?.join(","))
        };
        if last.key.is_none() {
            return Some(vec!["-J".into(), list(&self.jumps)?]);
        }
        // `ssh` replaces what comes after a `%`, except for another one.
        let literal = |text: &str| text.replace('%', "%%");
        let mut command = vec![literal(program)];
        if let Some(file) = &self.config_file {
            command.extend(["-F".into(), literal(&file.to_string_lossy())]);
        }
        if !before.is_empty() {
            command.extend(["-J".into(), list(before)?]);
        }
        command.extend(last.key_options()?);
        command.extend(["-W".into(), "[%h]:%p".into()]);
        // Checks the names. The brackets and the port are only understood in a link.
        command.push(format!("ssh://{}", last.as_jump()?));
        let words = command.iter().map(|word| shell_word(word)).collect::<Option<Vec<_>>>()?;
        Some(vec!["-o".into(), format!("ProxyCommand={}", words.join(" "))])
    }

    fn key_options(&self) -> Option<Vec<String>> {
        let Some(key) = &self.key else { return Some(vec![]) };
        let home = env::home_dir().map(|home| home.to_string_lossy().into_owned());
        let key = private(expand_home(key, &home.unwrap_or_default()));
        let key = key.to_string_lossy();
        // There is no way to say that these are part of the name.
        if key.contains('%') || key.contains("${") {
            return None;
        }
        Some(vec!["-i".into(), key.into_owned(), "-o".into(), "IdentitiesOnly=yes".into()])
    }

    /// The program and its arguments for a shell on that server, to be run in a terminal. Whatever is needed
    /// to log in and is not in here, `ssh` asks for there.
    ///
    /// `None` if there is no `ssh`, or if it would not take this. Some of it may come from a link that
    /// somebody has clicked, and terminals differ in how well they keep arguments apart. So names that could
    /// mean something to a shell are left out, which `ssh` does not permit either.
    pub fn shell_command(&self) -> Option<Vec<String>> {
        let user = self.user.as_deref();
        if self.own.is_some()
            || self.host.is_empty()
            || self.host.contains(char::is_whitespace)
            || !is_plain(&self.host)
            || !user.is_none_or(is_plain)
        {
            return None;
        }
        let program = program()?.to_string_lossy().into_owned();
        let jumps = self.jump_options(&program)?;
        let mut command = vec![program];
        if let Some(file) = &self.config_file {
            command.extend(["-F".into(), file.to_string_lossy().into_owned()]);
        }
        if let Some(port) = self.port {
            command.extend(["-p".into(), port.to_string()]);
        }
        if let Some(user) = user {
            command.extend(["-l".into(), user.to_owned()]);
        }
        command.extend(self.key_options()?);
        command.extend(jumps);
        // Without `--` before it, as some terminals take that for their own. It cannot start with a dash.
        command.push(self.host.clone());
        Some(command)
    }
}

/// Takes the place of what may have a password in it.
const HIDDEN: &str = "…";

fn invalid_jump(text: &str) -> Error {
    Error::new(ErrorKind::InvalidInput, text!("“{text}” is not a valid jump host"))
}

/// Means nothing special to a shell or a terminal.
fn is_plain(name: &str) -> bool {
    !name.starts_with('-')
        && !name.ends_with('\\')
        && !name.contains(" -")
        && !name.contains(|c: char| c.is_control() || "'`\"$;&<>|(){}".contains(c))
}

/// For the shell that `ssh` runs its commands in, which is whichever the user has. Some of them look for files that
/// match what is in brackets. `None` if there is no way to say this that all of them agree on.
#[cfg(not(windows))]
fn shell_word(word: &str) -> Option<Cow<'_, str>> {
    let is_plain = |c: char| c.is_ascii_alphanumeric() || "/-_.:@+=,%".contains(c);
    if word.is_empty() || word.contains(|c: char| c.is_control() || r"'\".contains(c)) {
        return None;
    }
    Some(if word.chars().all(is_plain) { word.into() } else { format!("'{word}'").into() })
}

/// Here, no shell gets to see it. But it goes through a terminal first, and not all of those get quotes inside of an
/// argument right.
#[cfg(windows)]
fn shell_word(word: &str) -> Option<Cow<'_, str>> {
    let is_plain = |c: char| c.is_alphanumeric() || r"/-_.:@+=,%[]\".contains(c);
    (!word.is_empty() && word.chars().all(is_plain)).then(|| word.into())
}

fn bracketed(host: &str) -> Cow<'_, str> {
    if host.contains(':') { format!("[{host}]").into() } else { host.into() }
}

/// What an app brings along where there is no `~/.ssh`, as on phones.
#[derive(Debug, Clone)]
pub struct OwnFiles {
    /// In the format of OpenSSH. Made once there is something to remember.
    pub known_hosts: PathBuf,
    pub keys: KeyRing,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Agent {
    None,
    /// On Windows, the name of a pipe.
    Socket(PathBuf),
    /// Whichever is running, if any. Windows has places where they are always found.
    #[cfg(windows)]
    Running,
}

/// The one key to use, if the user has picked one.
#[derive(Debug, Clone, PartialEq)]
pub enum ChosenKey {
    File(PathBuf),
    /// By its stable identity.
    Held(String),
}

/// Two that are equal lead to the same server in the same way, with the same means to log in.
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub way: Way,
    pub hostname: String,
    pub port: u16,
    pub user: String,
    /// Takes the place of all others, including those that only the agent has.
    pub chosen_key: Option<ChosenKey>,
    pub identity_files: Vec<PathBuf>,
    /// Offered after those in files.
    pub held_keys: KeyRing,
    pub identities_only: bool,
    pub agent: Agent,
    /// The first is where new hosts are recorded.
    pub user_known_hosts: Vec<PathBuf>,
    pub global_known_hosts: Vec<PathBuf>,
    pub hash_known_hosts: bool,
    /// Hosts that are not known yet are refused instead of asking about them.
    pub refuses_unknown_hosts: bool,
    /// Whether to also record the other keys of hosts that are known, as they announce them.
    pub update_host_keys: bool,
    pub host_key_alias: Option<String>,
}

impl Settings {
    pub fn known_hosts(&self) -> Vec<PathBuf> {
        [self.user_known_hosts.as_slice(), &self.global_known_hosts].concat()
    }
}

pub async fn resolve(target: &SshTarget) -> Result<Settings> {
    resolve_from(target, vec![]).await
}

/// The last of these, which is reached through the others.
pub async fn gateway(jumps: &[SshTarget]) -> Result<Arc<Gateway>> {
    gateway_from(jumps, vec![]).await
}

/// Who somebody is on which server.
type Place = (String, String, u16);

/// `after` is what comes after it on the way, starting with where the user wants to go. Each may lead to more
/// of them, as each has its own part in the SSH configuration.
fn resolve_from(target: &SshTarget, mut after: Vec<Place>) -> BoxFuture<'_, Result<Settings>> {
    Box::pin(async move {
        let mut found = match &target.own {
            Some(own) => Found { settings: own_settings(target, own)?, proxy: Proxy::None },
            None => {
                let agent = env::var_os("SSH_AUTH_SOCK").map(Into::into);
                parse(target, &ssh_g(target).await?, env::home_dir().as_deref(), agent)?
            }
        };
        let Settings { hostname, port, user, .. } = &found.settings;
        let place = (user.clone(), hostname.to_lowercase(), *port);
        if after.contains(&place) {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                text!("the jump hosts go in a circle: {host} comes up twice", host = target.host),
            ));
        }
        if after.len() > MOST_JUMPS {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                text!("there are too many jump hosts"),
            ));
        }
        after.push(place);
        let configured;
        let jumps = match found.proxy {
            _ if !target.jumps.is_empty() => &target.jumps,
            Proxy::None => return Ok(found.settings),
            Proxy::Command(command) => {
                found.settings.way = Way::Command(ProxyCommand::new(&target.host, command));
                return Ok(found.settings);
            }
            Proxy::Jump(jumps) => {
                configured = SshTarget::parse_configured_jumps(&jumps)?;
                &configured
            }
        };
        let inherit = |jump: &SshTarget| SshTarget {
            config_file: jump.config_file.clone().or_else(|| target.config_file.clone()),
            own: jump.own.clone().or_else(|| target.own.clone()),
            ..jump.clone()
        };
        let jumps: Vec<SshTarget> = jumps.iter().map(inherit).collect();
        found.settings.way = Way::Through(gateway_from(&jumps, after).await?);
        Ok(found.settings)
    })
}

async fn gateway_from(jumps: &[SshTarget], after: Vec<Place>) -> Result<Arc<Gateway>> {
    let (last, before) = jumps.split_last().expect("there are some");
    let last = last.clone().behind(before.to_vec());
    let settings = resolve_from(&last, after).await?;
    let SshTarget { host, user, port, .. } = last;
    Ok(Gateway::shared(JumpHost { host, user, port }, settings))
}

fn own_settings(target: &SshTarget, own: &OwnFiles) -> Result<Settings> {
    let Some(user) = target.user.clone() else {
        // Nobody has a login name on a phone that could be meant.
        return Err(Error::new(
            ErrorKind::InvalidInput,
            text!("a user name is needed to log in to {host}", host = target.host),
        ));
    };
    Ok(Settings {
        way: Way::Direct,
        hostname: target.host.clone(),
        port: target.port.unwrap_or(22),
        user,
        chosen_key: target.key.clone().map(ChosenKey::Held),
        identity_files: vec![],
        held_keys: own.keys.clone(),
        identities_only: true,
        agent: Agent::None,
        user_known_hosts: vec![own.known_hosts.clone()],
        global_known_hosts: vec![],
        hash_known_hosts: false,
        refuses_unknown_hosts: false,
        update_host_keys: true,
        host_key_alias: None,
    })
}

#[cfg(not(windows))]
fn program() -> Option<PathBuf> {
    Some("ssh".into())
}

/// The one that belongs to Windows. Another that comes first in the `PATH` is likely the one from
/// Git, whose idea of what files are called is of no use outside of it.
#[cfg(windows)]
fn program() -> Option<PathBuf> {
    let places =
        [("SystemRoot", r"System32\OpenSSH\ssh.exe"), ("ProgramFiles", r"OpenSSH\ssh.exe")];
    places
        .into_iter()
        .filter_map(|(folder, name)| Some(PathBuf::from(env::var_os(folder)?).join(name)))
        .find(|program| program.is_file())
}

fn ssh_g_command(program: PathBuf, target: &SshTarget) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(program);
    // Or else a console flashes up.
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    // It runs what `Match exec` says.
    command.env_remove(PASSWORD_VARIABLE);
    command.arg("-G");
    if let Some(file) = &target.config_file {
        command.arg("-F").arg(file);
    }
    if let Some(user) = &target.user {
        command.arg("-l").arg(user);
    }
    if let Some(port) = target.port {
        command.arg("-p").arg(port.to_string());
    }
    if !target.jumps.is_empty() {
        command.args(["-o", "ProxyJump=none"]);
    }
    // `--` so that a host starting with a dash cannot become an option.
    command.arg("--").arg(&target.host);
    command.stdin(Stdio::null()).kill_on_drop(true);
    command
}

/// Empty when this system has no `ssh`.
async fn ssh_g(target: &SshTarget) -> Result<String> {
    let Some(program) = program() else { return Ok(String::new()) };
    let mut command = ssh_g_command(program, target);
    deadline(Duration::from_secs(10), text_later!("reading the SSH configuration"), async {
        let output = match command.output().await {
            Ok(output) => output,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(String::new()),
            Err(error) => return Err(Error::local(text!("cannot run ssh"), error)),
        };
        if !output.status.success() {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                text!(
                    "ssh rejected the configuration for {host}: {reason}",
                    host = target.host,
                    reason = String::from_utf8_lossy(&output.stderr).trim()
                ),
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    })
    .await
}

struct Found {
    settings: Settings,
    proxy: Proxy,
}

/// What the configuration has to say about the way there.
#[derive(Debug, PartialEq)]
enum Proxy {
    None,
    /// As given to `-J`.
    Jump(String),
    /// For a shell.
    Command(String),
}

fn parse(
    target: &SshTarget,
    output: &str,
    home: Option<&Path>,
    environment_agent: Option<PathBuf>,
) -> Result<Found> {
    let options: Vec<(&str, &str)> =
        output.lines().filter_map(|line| line.split_once(' ')).collect();
    let get = |name: &str| options.iter().find(|(key, _)| *key == name).map(|(_, value)| *value);
    let set = |name: &str| get(name).filter(|value| !value.eq_ignore_ascii_case("none"));

    let local_user = env::var(if cfg!(windows) { "USERNAME" } else { "USER" }).unwrap_or_default();
    let hostname = get("hostname").unwrap_or(&target.host).to_owned();
    let port = get("port").and_then(|p| p.parse().ok()).or(target.port).unwrap_or(22);
    let user = get("user")
        .map(str::to_owned)
        .or_else(|| target.user.clone())
        .unwrap_or_else(|| local_user.clone());

    let names = Names { given: &target.host, host: &hostname, port, user: &user };
    let proxy = match (set("proxyjump"), set("proxycommand")) {
        // Not that of the configuration then.
        _ if !target.jumps.is_empty() => Proxy::None,
        (Some(jumps), _) => Proxy::Jump(names.fill_in(jumps)?),
        (None, Some(command)) => {
            // Both are about handing over a connection that is open already.
            if command == "-" || get("proxyusefdpass") == Some("yes") {
                return Err(Error::new(
                    ErrorKind::Unsupported,
                    text!(
                        "your SSH configuration reaches {host} through a proxy in a way that Starport \
                         does not support ({command})",
                        host = target.host
                    ),
                ));
            }
            Proxy::Command(names.fill_in(command)?)
        }
        (None, None) => Proxy::None,
    };

    let home = home.map(|h| h.to_string_lossy().into_owned()).unwrap_or_default();
    let expand = |value: &str| {
        let value = expand_home(value, &home);
        #[cfg(windows)]
        let value = value.replace(
            "__PROGRAMDATA__",
            &env::var("ProgramData").unwrap_or_else(|_| r"C:\ProgramData".to_owned()),
        );
        let mut path = String::new();
        let mut chars = value.chars();
        while let Some(c) = chars.next() {
            if c != '%' {
                path.push(c);
                continue;
            }
            match chars.next() {
                Some('d') => path.push_str(&home),
                Some('h') => path.push_str(&hostname),
                Some('n') => path.push_str(&target.host),
                Some('p') => path.push_str(&port.to_string()),
                Some('r') => path.push_str(&user),
                Some('u') => path.push_str(&local_user),
                Some('%') | None => path.push('%'),
                Some(other) => path.extend(['%', other]),
            }
        }
        PathBuf::from(path)
    };
    let list = |name: &str, default: &[&str]| -> Vec<PathBuf> {
        match get(name) {
            Some("none") => vec![],
            Some(value) => split(value).iter().map(|path| expand(path)).collect(),
            None => default.iter().map(|path| expand(path)).collect(),
        }
    };

    let mut identity_files: Vec<PathBuf> = options
        .iter()
        .filter(|(key, value)| *key == "identityfile" && *value != "none")
        .map(|(_, value)| expand(value))
        .collect();
    let usual = USUAL_KEYS.map(expand);
    if output.is_empty() {
        identity_files = usual.to_vec();
    }
    // An `ssh` from before these existed does not list them, and those of macOS and Windows are often
    // older than the one that made the key. If any key is configured, `ssh` lists only such keys.
    if usual.iter().all(|key| identity_files.contains(key)) {
        for key in USUAL_POST_QUANTUM_KEYS.map(expand) {
            if !identity_files.contains(&key) {
                identity_files.push(key);
            }
        }
    }

    let agent = match get("identityagent") {
        Some("none") => Agent::None,
        None | Some("SSH_AUTH_SOCK") => match environment_agent {
            Some(socket) => Agent::Socket(socket),
            #[cfg(windows)]
            None => Agent::Running,
            #[cfg(not(windows))]
            None => Agent::None,
        },
        Some(value) => match value.strip_prefix('$') {
            Some(name) => env::var_os(name).map_or(Agent::None, |p| Agent::Socket(p.into())),
            None => Agent::Socket(expand(value)),
        },
    };

    let settings = Settings {
        way: Way::Direct,
        // Not a pattern as in the configuration, so a `%` is just that.
        chosen_key: target
            .key
            .as_deref()
            .map(|key| ChosenKey::File(private(expand_home(key, &home)))),
        identity_files,
        held_keys: KeyRing::default(),
        identities_only: get("identitiesonly") == Some("yes"),
        agent,
        user_known_hosts: list("userknownhostsfile", &["~/.ssh/known_hosts"]),
        global_known_hosts: list("globalknownhostsfile", &["/etc/ssh/ssh_known_hosts"]),
        hash_known_hosts: get("hashknownhosts") == Some("yes"),
        refuses_unknown_hosts: matches!(get("stricthostkeychecking"), Some("true" | "yes")),
        // There is nobody to answer if it says `ask`.
        update_host_keys: match get("updatehostkeys") {
            Some(value) => matches!(value, "true" | "yes"),
            None => output.is_empty(),
        },
        host_key_alias: set("hostkeyalias").map(str::to_owned),
        hostname,
        port,
        user,
    };
    Ok(Found { settings, proxy })
}

fn expand_home(value: &str, home: &str) -> String {
    let in_home = value.strip_prefix("~/");
    #[cfg(windows)]
    let in_home = in_home.or_else(|| value.strip_prefix(r"~\"));
    match in_home {
        Some(rest) => format!("{home}/{rest}"),
        None => value.to_owned(),
    }
}

/// The two halves of a key are easily mixed up when choosing one. The public half alone is good for
/// something only if the agent has the other.
fn private(path: String) -> PathBuf {
    match path.strip_suffix(".pub").map(Path::new) {
        Some(private) if private.is_file() => private.to_owned(),
        _ => path.into(),
    }
}

/// `ssh` does not quote what it prints, and on Windows the names of users, and so of their
/// folders, often have spaces in them. So this goes by what paths start with.
fn split(paths: &str) -> Vec<String> {
    let is_start = |word: &str| {
        word.starts_with(['~', '%', '/', '\\'])
            || word.starts_with("__PROGRAMDATA__")
            || matches!(word.as_bytes(), [drive, b':', ..] if drive.is_ascii_alphabetic())
    };
    let mut found: Vec<String> = Vec::new();
    for word in paths.split_ascii_whitespace() {
        match found.last_mut() {
            Some(path) if !is_start(word) => {
                path.push(' ');
                path.push_str(word);
            }
            _ => found.push(word.to_owned()),
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_hosts_paths_with_spaces() {
        assert_eq!(
            split("/Users/A B/known hosts ~/.ssh/other"),
            ["/Users/A B/known hosts", "~/.ssh/other"]
        );
    }

    #[cfg(windows)]
    #[test]
    fn reads_what_ssh_says_on_windows() {
        let target = SshTarget { host: "web".into(), ..Default::default() };
        let output = r"user me
globalknownhostsfile __PROGRAMDATA__\ssh/ssh_known_hosts __PROGRAMDATA__\ssh/ssh_known_hosts2
userknownhostsfile C:\Users\Jo Ann/.ssh/known_hosts C:\Users\Jo Ann/.ssh/known_hosts2
identityfile ~\.ssh\work key
";
        let home = Path::new(r"C:\Users\Jo Ann");
        let settings = parse(&target, output, Some(home), None).unwrap().settings;
        assert_eq!(
            settings.user_known_hosts,
            [home.join(".ssh/known_hosts"), home.join(".ssh/known_hosts2")]
        );
        let shared = PathBuf::from(env::var("ProgramData").unwrap());
        assert_eq!(settings.global_known_hosts[0], shared.join("ssh/ssh_known_hosts"));
        assert_eq!(settings.identity_files, [home.join(".ssh/work key")]);
        assert_eq!(settings.agent, Agent::Running);
    }

    fn found(output: &str) -> Result<Found> {
        let target = SshTarget { host: "web".into(), ..Default::default() };
        parse(&target, output, Some(Path::new("/home/me")), Some("/tmp/agent".into()))
    }

    fn parsed(output: &str) -> Result<Settings> {
        found(output).map(|found| found.settings)
    }

    #[test]
    fn post_quantum_keys_are_found_whatever_the_age_of_ssh() {
        let ssh = |name: &str| Path::new("/home/me/.ssh").join(name);
        let post_quantum = [ssh("id_mldsa44_ed25519"), ssh("id_mldsa87_p384")];
        let old = "identityfile ~/.ssh/id_rsa\nidentityfile ~/.ssh/id_ecdsa\n\
                   identityfile ~/.ssh/id_ecdsa_sk\nidentityfile ~/.ssh/id_ed25519\n";
        assert_eq!(parsed(old).unwrap().identity_files[4..], post_quantum);
        // OpenSSH 10.6 has the first itself.
        let new = format!("{old}identityfile ~/.ssh/id_mldsa44_ed25519\n");
        assert_eq!(parsed(&new).unwrap().identity_files[4..], post_quantum);
        // No `ssh` at all.
        assert_eq!(parsed("").unwrap().identity_files[3..], post_quantum);
        // Configured keys replace the usual ones.
        let configured = parsed("identityfile ~/.ssh/id_ed25519\n").unwrap();
        assert_eq!(configured.identity_files, [ssh("id_ed25519")]);
    }

    #[test]
    fn host_keys_are_updated_only_if_ssh_would() {
        for (output, updates) in [
            ("", true),
            ("updatehostkeys true\n", true),
            ("updatehostkeys false\n", false),
            ("updatehostkeys ask\n", false),
            ("user me\n", false),
        ] {
            assert_eq!(parsed(output).unwrap().update_host_keys, updates, "{output}");
        }
    }

    #[test]
    fn reads_resolved_configuration() {
        let settings = parsed(
            "user deploy\nhostname web1.example.com\nport 2222\nidentitiesonly yes\n\
             identityfile ~/.ssh/work key\nidentityfile %d/.ssh/%r@%h\nidentityagent SSH_AUTH_SOCK\n\
             userknownhostsfile ~/.ssh/known_hosts ~/.ssh/known_hosts2\nproxyjump none\n",
        )
        .unwrap();
        assert_eq!(settings.user, "deploy");
        assert_eq!((settings.hostname.as_str(), settings.port), ("web1.example.com", 2222));
        assert_eq!(
            settings.identity_files,
            [
                PathBuf::from("/home/me/.ssh/work key"),
                "/home/me/.ssh/deploy@web1.example.com".into()
            ]
        );
        assert!(settings.identities_only);
        assert_eq!(settings.agent, Agent::Socket("/tmp/agent".into()));
        assert_eq!(settings.user_known_hosts.len(), 2);
    }

    #[test]
    fn a_chosen_key_is_a_plain_path() {
        let chosen = |key: &str| {
            let target =
                SshTarget { host: "web".into(), key: Some(key.into()), ..Default::default() };
            let output = "hostname web\nidentityfile ~/.ssh/other\n";
            parse(&target, output, Some(Path::new("/home/me")), None).unwrap().settings.chosen_key
        };
        assert_eq!(chosen("~/.ssh/100%h"), Some(ChosenKey::File("/home/me/.ssh/100%h".into())));
        assert_eq!(chosen("/keys/work key"), Some(ChosenKey::File("/keys/work key".into())));

        let folder = tempfile::tempdir().unwrap();
        let private = folder.path().join("key");
        let public = folder.path().join("key.pub");
        let public = public.to_str().unwrap();
        assert_eq!(chosen(public), Some(ChosenKey::File(public.into())), "for the agent");
        std::fs::write(&private, "").unwrap();
        assert_eq!(chosen(public), Some(ChosenKey::File(private)));
    }

    #[cfg(not(windows))]
    #[test]
    fn makes_commands_for_terminals() {
        let target = |host: &str, user: Option<&str>| SshTarget {
            host: host.into(),
            user: user.map(Into::into),
            ..Default::default()
        };
        assert_eq!(target("web", None).shell_command().unwrap(), ["ssh", "web"]);
        let all = SshTarget {
            port: Some(2222),
            key: Some("/keys/work key".into()),
            ..target("::1", Some(r"CORP\me"))
        };
        assert_eq!(
            all.shell_command().unwrap(),
            [
                "ssh",
                "-p",
                "2222",
                "-l",
                r"CORP\me",
                "-i",
                "/keys/work key",
                "-o",
                "IdentitiesOnly=yes",
                "::1"
            ]
        );
        let at_home = SshTarget { key: Some("~/.ssh/work".into()), ..target("web", None) };
        assert!(!at_home.shell_command().unwrap().iter().any(|part| part.contains('~')));

        for host in ["", "-oProxyCommand=x", "a b", "a;b", "$(x)", "a'b", "a\nb"] {
            assert_eq!(target(host, None).shell_command(), None, "{host}");
        }
        for user in ["-x", "me\" -oProxyCommand=x", "me -oProxyCommand=x", "a\nb", "`x`", r"a\"] {
            assert_eq!(target("web", Some(user)).shell_command(), None, "{user}");
        }
        let odd = SshTarget { key: Some("/keys/100%h".into()), ..target("web", None) };
        assert_eq!(odd.shell_command(), None);
    }

    #[test]
    fn falls_back_without_ssh() {
        let settings = parsed("").unwrap();
        assert_eq!((settings.hostname.as_str(), settings.port), ("web", 22));
        assert_eq!(settings.identity_files[0], PathBuf::from("/home/me/.ssh/id_ed25519"));
    }

    #[test]
    fn finds_the_way() {
        let proxy = |output: &str| found(output).unwrap().proxy;
        assert_eq!(proxy("hostname 10.0.0.1\nproxyjump none\nproxycommand none\n"), Proxy::None);
        let jump = "hostname 10.0.0.1\nuser me\nproxyjump %r@bastion:2200,b2\n";
        assert_eq!(proxy(jump), Proxy::Jump("me@bastion:2200,b2".into()));
        let command = "hostname 10.0.0.1\nport 22\nproxycommand nc %h %p\nproxyusefdpass no\n";
        assert_eq!(proxy(command), Proxy::Command("nc 10.0.0.1 22".into()));

        for odd in ["proxycommand -\n", "proxycommand nc %h\nproxyusefdpass yes\n"] {
            assert_eq!(found(odd).err().unwrap().kind, ErrorKind::Unsupported);
        }
        // What the user says goes.
        let target = SshTarget { host: "web".into(), ..Default::default() };
        let target = target.behind(SshTarget::parse_jumps("other").unwrap());
        assert_eq!(parse(&target, command, None, None).unwrap().proxy, Proxy::None);
    }

    #[test]
    fn reads_jump_hosts() {
        let read = |text: &str| -> Vec<(String, Option<String>, Option<u16>)> {
            let jumps = SshTarget::parse_jumps(text).unwrap();
            jumps.into_iter().map(|jump| (jump.host, jump.user, jump.port)).collect()
        };
        let jump = |host: &str, user: Option<&str>, port| (host.into(), user.map(Into::into), port);
        assert_eq!(read("bastion"), [jump("bastion", None, None)]);
        assert_eq!(
            read("me@b1:2200, ssh://x@b2:22,[::1]:22,::1,a@corp@b3"),
            [
                jump("b1", Some("me"), Some(2200)),
                jump("b2", Some("x"), Some(22)),
                jump("::1", None, Some(22)),
                jump("::1", None, None),
                jump("b3", Some("a@corp"), None),
            ]
        );
        for wrong in
            ["", "a,", "@b", "-oX", "-x@b", "b:0", "b:x", "b:70000", "[::1", "[::1]x", "a b"]
        {
            assert!(SshTarget::parse_jumps(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn jumps_have_no_place_for_a_password() {
        for wrong in [
            "me:hunter2@b",
            "ssh://me:hunter2@b:22",
            "me%3Ahunter2@b",
            "me@corp:hunter2@b",
            ":hunter2@b",
            "a,me:hunter2@b",
            "me:hunter2",
            "me:x,hunter2 y@b",
            "me:hunter2@b:x",
        ] {
            let error = SshTarget::parse_jumps(wrong).unwrap_err();
            assert_eq!(error.kind, ErrorKind::InvalidInput, "{wrong}");
            assert!(!format!("{error} {error:?}").contains("hunter2"), "{error:?}");
        }
        let error = SshTarget::parse_jumps("a,-oX").unwrap_err();
        assert!(error.message.contains("-oX"), "nothing to hide: {error}");
        // Some gateways want to know where to go next.
        let configured = SshTarget::parse_configured_jumps("me:web@gateway").unwrap();
        assert_eq!(configured[0].user.as_deref(), Some("me:web"));
    }

    #[test]
    fn ssh_does_not_get_the_password() {
        let command = ssh_g_command("ssh".into(), &SshTarget::default());
        let mut changes = command.as_std().get_envs();
        assert!(changes.any(|(name, value)| name == PASSWORD_VARIABLE && value.is_none()));
    }

    #[cfg(not(windows))]
    #[test]
    fn terminals_go_the_same_way() {
        let behind = |jumps: &str| {
            let target = SshTarget { host: "web".into(), ..Default::default() };
            target.behind(SshTarget::parse_jumps(jumps).unwrap())
        };
        assert_eq!(
            behind("me@b1:2200,[::1]:22").shell_command().unwrap(),
            ["ssh", "-J", "me@b1:2200,[::1]:22", "web"]
        );
        let mut keyed = behind("b1,me@b2:2200");
        keyed.jumps[1].key = Some("/keys/work".into());
        let proxy = "ProxyCommand=ssh -J b1 -i /keys/work -o IdentitiesOnly=yes -W '[%h]:%p' \
                     ssh://me@b2:2200";
        assert_eq!(keyed.shell_command().unwrap(), ["ssh", "-o", proxy, "web"]);
        // What cannot be said is not left out.
        for key in ["/keys/it's", "/keys/a\nb", r"/keys/a\b", "/keys/100%h"] {
            keyed.jumps[1].key = Some(key.into());
            assert_eq!(keyed.shell_command(), None, "{key}");
        }
        keyed.jumps[1].key = None;
        keyed.jumps[0].key = Some("/keys/work".into());
        assert_eq!(keyed.shell_command(), None);
        for host in ["$(x)", "a;b", "a'b", "a%h"] {
            assert_eq!(behind(host).shell_command(), None, "{host}");
        }
    }

    /// What `ssh` makes of a `ProxyCommand` before a shell gets to see it.
    #[cfg(not(windows))]
    fn words_in_shell(target: &SshTarget, shell: &str) -> Vec<String> {
        let command = target.shell_command().unwrap();
        let proxy = command.iter().find_map(|part| part.strip_prefix("ProxyCommand=")).unwrap();
        let names = Names { given: "web", host: "web", port: 22, user: "me" };
        let line = names.fill_in(proxy).unwrap();
        let line = format!(r"printf '%s\n' {line}");
        let output = std::process::Command::new(shell).args(["-c", &line]).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().lines().map(str::to_owned).collect()
    }

    #[cfg(not(windows))]
    #[test]
    fn shells_leave_the_words_of_a_proxy_command_alone() {
        let mut target = SshTarget { host: "web".into(), ..Default::default() }
            .behind(SshTarget::parse_jumps("b1,x@b2:22,b3").unwrap());
        target.config_file = Some("/a folder/100%h; $(x)/config".into());
        target.jumps[2].key = Some("/keys/work & play*".into());
        let shells = ["/bin/sh", "/bin/bash", "/bin/zsh", "/usr/bin/zsh", "/usr/bin/fish"];
        for shell in shells.into_iter().filter(|shell| Path::new(shell).exists()) {
            assert_eq!(
                words_in_shell(&target, shell),
                [
                    "ssh",
                    "-F",
                    "/a folder/100%h; $(x)/config",
                    "-J",
                    "b1,x@b2:22",
                    "-i",
                    "/keys/work & play*",
                    "-o",
                    "IdentitiesOnly=yes",
                    "-W",
                    "[web]:22",
                    "ssh://b3"
                ],
                "{shell}"
            );
        }
    }

    #[tokio::test]
    async fn never_goes_in_circles() {
        let own = OwnFiles { known_hosts: "/nowhere".into(), keys: KeyRing::default() };
        let target = |jumps: &str| SshTarget {
            own: Some(own.clone()),
            jumps: SshTarget::parse_jumps(jumps).unwrap(),
            ..SshTarget::parse_jump("me@web", "").unwrap()
        };
        assert!(resolve(&target("me@a,me@b,you@a")).await.is_ok());
        for circle in ["me@a,me@WEB:22", "me@a,me@b,me@a"] {
            let error = resolve(&target(circle)).await.err().unwrap();
            assert_eq!(error.kind, ErrorKind::InvalidInput, "{circle}");
        }
        let many: Vec<String> = (0..20).map(|n| format!("me@h{n}")).collect();
        assert!(resolve(&target(&many.join(","))).await.is_err());

        let (one, other) = (resolve(&target("me@a")).await, resolve(&target("me@a")).await);
        assert_eq!(one.unwrap().way, other.unwrap().way, "shares the connection");
    }
}
