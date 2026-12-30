use std::path::PathBuf;

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode, percent_encode};
use serde::{Deserialize, Serialize};
use starport_core::{
    Error, ErrorKind, Interaction, JumpHost, RemotePath, Result, Route, Session,
    ftp::{FtpConnector, FtpTarget, Security},
    nfs::{NfsConnector, NfsTarget},
    s3::{S3Connector, S3Target},
    sftp::{OwnFiles, SftpConnector, SshTarget},
    smb::{SmbConnector, SmbTarget},
    webdav::{WebdavConnector, WebdavTarget},
};
use starport_text::text;
use std::sync::Arc;

use crate::auth::Hop;

/// How to talk to a server, including whether others on the network can read along.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Scheme {
    Sftp,
    /// Connects in the clear, then insists on TLS before logging in.
    FtpTls,
    /// TLS from the first byte.
    FtpImplicitTls,
    /// Readable by anyone on the network.
    FtpUnencrypted,
    /// Amazon S3, or anything that works like it.
    S3,
    /// Files are readable by anyone on the network, but the secret key is not.
    S3Unencrypted,
    /// Windows file sharing, with the encryption of SMB 3.
    Smb,
    /// For older servers, and for guests. Files are readable by anyone on the network, but the
    /// password is not.
    SmbUnencrypted,
    /// Readable by anyone on the network. There is no other kind of it.
    Nfs,
    Webdav,
    /// Readable by anyone on the network.
    WebdavUnencrypted,
}

impl Scheme {
    pub fn default_port(self) -> u16 {
        match self {
            Self::Sftp => 22,
            Self::FtpTls | Self::FtpUnencrypted => 21,
            Self::FtpImplicitTls => 990,
            Self::S3 | Self::Webdav => 443,
            Self::S3Unencrypted | Self::WebdavUnencrypted => 80,
            Self::Smb | Self::SmbUnencrypted => 445,
            Self::Nfs => 2049,
        }
    }

    pub fn is_s3(self) -> bool {
        matches!(self, Self::S3 | Self::S3Unencrypted)
    }

    pub fn is_smb(self) -> bool {
        matches!(self, Self::Smb | Self::SmbUnencrypted)
    }

    pub fn is_webdav(self) -> bool {
        matches!(self, Self::Webdav | Self::WebdavUnencrypted)
    }

    /// The folders at the top are buckets or shares. They are managed elsewhere, and there are no
    /// files next to them. There is no home folder either, so everything starts there.
    pub fn has_top_list(self) -> bool {
        self.is_s3() || self.is_smb()
    }

    /// Files have Unix permissions that can be changed. Whether a particular server agrees is another
    /// matter.
    pub fn has_permissions(self) -> bool {
        !self.is_s3() && !self.is_smb() && !self.is_webdav()
    }

    /// Whether SSH servers can be on the way there. NFS needs several ports, and servers often insist on where
    /// connections come from.
    pub fn can_jump(self) -> bool {
        self != Self::Nfs
    }

    /// Others on the network can read along.
    pub fn is_risky(self) -> bool {
        matches!(
            self,
            Self::FtpUnencrypted
                | Self::S3Unencrypted
                | Self::SmbUnencrypted
                | Self::Nfs
                | Self::WebdavUnencrypted
        )
    }

    /// Others on the network may even learn the password. For S3 it is never sent.
    pub fn reveals_password(self) -> bool {
        self.is_risky() && !self.is_s3()
    }

    /// In addresses. They cannot say that there is no encryption where there could be, so nobody ends up
    /// without it by following one.
    fn in_addresses(self) -> &'static str {
        match self {
            Self::Sftp => "sftp",
            Self::FtpTls | Self::FtpUnencrypted => "ftp",
            Self::FtpImplicitTls => "ftps",
            Self::S3 | Self::S3Unencrypted => "s3",
            Self::Smb | Self::SmbUnencrypted => "smb",
            Self::Nfs => "nfs",
            Self::Webdav => "davs",
            Self::WebdavUnencrypted => "dav",
        }
    }
}

/// Where a server is and where to start on it. Never contains secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Address {
    pub scheme: Scheme,
    /// For SFTP this may be an alias from the SSH configuration.
    pub host: String,
    pub port: Option<u16>,
    /// For S3, the access key. For SMB it may be `DOMAIN\\user`. For NFS, the number of a user, or of a
    /// user and a group as in `1000:100`. Empty for whatever the server or the SSH configuration has
    /// in mind.
    pub user: String,
    /// Only for S3, and rarely needed there. Addresses do not contain it.
    pub region: Option<String>,
    /// Empty for the home folder, which for S3 is the list of buckets, and for SMB that of shares.
    /// For NFS it is where the shares are. For WebDAV it is the path in the address of the server,
    /// which may have nothing but web pages elsewhere.
    pub folder: String,
    /// Only for SFTP: the one key to log in with, instead of whatever SSH would use. This is the path of
    /// a file, or where the app has keys of its own, the identity of one. Addresses do not contain it.
    pub ssh_key: Option<String>,
    /// The SSH servers to go through, in this order. If there are none, that is up to the SSH configuration.
    /// Addresses do not contain them either, as whoever wrote one has no say in that.
    pub jumps: Vec<Jump>,
}

/// An SSH server that is on the way to another. Never contains secrets.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Jump {
    /// The identity of a saved server. The rest is empty then, as it is to be found there.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    /// This may be an alias from the SSH configuration.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub host: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub user: String,
    /// As in [`Address::ssh_key`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssh_key: Option<String>,
}

/// A saved server, as far as it matters for whether others can be reached through it.
#[derive(Debug, Clone)]
pub struct KnownServer {
    pub id: String,
    /// What the user calls it.
    pub title: String,
    pub address: Address,
    /// The user has to confirm that it is them before anything connects to it, see
    /// [`Address::needs_presence`].
    pub requires_presence: bool,
}

impl Jump {
    /// A saved server.
    pub fn saved(id: impl Into<String>) -> Self {
        Self { server: Some(id.into()), ..Self::default() }
    }

    /// What somebody has typed: `user@host:port`, with commas in between if there are several.
    pub fn parse(text: &str) -> Result<Vec<Self>> {
        let jumps = SshTarget::parse_jumps(text)?.into_iter();
        Ok(jumps
            .map(|SshTarget { host, port, user, .. }| Self {
                host,
                port,
                user: user.unwrap_or_default(),
                ..Self::default()
            })
            .collect())
    }

    /// What [`parse`](Self::parse) reads. Saved servers have nothing to say here.
    pub fn text(jumps: &[Self]) -> String {
        let entered = jumps.iter().filter(|jump| jump.server.is_none());
        entered.map(ToString::to_string).collect::<Vec<_>>().join(", ")
    }

    fn name(&self) -> JumpHost {
        let user = Some(self.user.clone()).filter(|user| !user.is_empty());
        JumpHost { host: self.host.clone(), user, port: self.port }
    }

    fn target(&self, ssh: &SshSetup) -> SshTarget {
        let JumpHost { host, user, port } = self.name();
        SshTarget {
            host,
            user,
            port,
            key: self.ssh_key.clone().filter(|key| !key.is_empty()),
            config_file: ssh.config_file.clone(),
            own: ssh.own.clone(),
            jumps: vec![],
        }
    }
}

impl std::fmt::Display for Jump {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if !self.user.is_empty() {
            write!(f, "{}@", self.user)?;
        }
        match self.host.contains(':') {
            true => write!(f, "[{}]", self.host)?,
            false => f.write_str(&self.host)?,
        }
        self.port.map_or(Ok(()), |port| write!(f, ":{port}"))
    }
}

/// With what the user calls them.
fn routed(
    jumps: &[Jump],
    known: &[KnownServer],
    after: &mut Vec<String>,
) -> Result<Vec<(String, Jump)>> {
    let mut route = Vec::new();
    for (index, jump) in jumps.iter().enumerate() {
        let Some(id) = &jump.server else {
            route.push((jump.host.clone(), jump.clone()));
            continue;
        };
        let invalid = |message| Error::new(ErrorKind::InvalidInput, message);
        // Not all systems write these the same way.
        let server = known.iter().find(|server| server.id.eq_ignore_ascii_case(id));
        let server = server.filter(|server| server.address.scheme == Scheme::Sftp);
        let Some(KnownServer { title, address, .. }) = server else {
            return Err(invalid(text!(
                "the SSH server that leads there is no longer in your list of servers. Choose another way \
                 to connect in the settings of this server"
            )));
        };
        // Each is reached through the one before it, so the way there only matters for the first.
        if index == 0 {
            if after.iter().any(|other| other.eq_ignore_ascii_case(id)) {
                return Err(invalid(text!(
                    "the jump hosts go in a circle: {title} comes up twice"
                )));
            }
            after.push(id.clone());
            route.extend(routed(&address.jumps, known, after)?);
        }
        let Address { host, port, user, ssh_key, .. } = address.clone();
        route.push((title.clone(), Jump { server: None, host, port, user, ssh_key }));
    }
    Ok(route)
}

/// Whether one of the saved servers on the way requires it. Goes by who they are, so that it does not matter how
/// each of them is reached.
fn passes_guarded(jumps: &[Jump], known: &[KnownServer], after: &mut Vec<String>) -> bool {
    jumps.iter().enumerate().any(|(index, jump)| {
        let Some(id) = &jump.server else { return false };
        let Some(server) = known.iter().find(|server| server.id.eq_ignore_ascii_case(id)) else {
            return false;
        };
        if server.requires_presence {
            return true;
        }
        // The way there only matters for the first, see `routed`.
        let is_new = !after.iter().any(|other| other.eq_ignore_ascii_case(id));
        after.push(id.clone());
        index == 0 && is_new && passes_guarded(&server.address.jumps, known, after)
    })
}

/// A server and the way there, without what makes no difference to whose files are on it.
struct Place {
    way: Vec<(String, u16, String)>,
    host: String,
    port: u16,
    user: String,
    is_ssh: bool,
}

impl Place {
    /// `hops` are [routed](Address::routed).
    fn new(scheme: Scheme, host: &str, port: Option<u16>, user: &str, hops: &[Jump]) -> Self {
        let way = hops.iter().map(|jump| {
            let port = jump.port.unwrap_or_else(|| Scheme::Sftp.default_port());
            (jump.host.to_ascii_lowercase(), port, jump.user.clone())
        });
        Self {
            way: way.collect(),
            host: host.to_ascii_lowercase(),
            port: port.unwrap_or_else(|| scheme.default_port()),
            user: user.into(),
            is_ssh: scheme == Scheme::Sftp,
        }
    }

    fn of(address: &Address) -> Self {
        let Address { scheme, host, port, user, jumps, .. } = address;
        Self::new(*scheme, host, *port, user, jumps)
    }

    fn may_be(&self, other: &Self) -> bool {
        // SSH has an idea of its own who that is if nobody says so.
        let is_open =
            self.is_ssh && other.is_ssh && (self.user.is_empty() || other.user.is_empty());
        self.host == other.host
            && self.port == other.port
            && self.way == other.way
            && (self.user == other.user || is_open)
    }
}

pub fn route(jumps: &[Jump], known: &[KnownServer]) -> Result<Vec<String>> {
    Ok(routed(jumps, known, &mut vec![])?.into_iter().map(|(title, _)| title).collect())
}

/// The same as for [`Address::routed`], for who asks questions.
pub(crate) fn hops(jumps: &[Jump], known: &[KnownServer]) -> Result<Vec<Hop>> {
    let route = routed(jumps, known, &mut vec![])?.into_iter();
    Ok(route.map(|(title, jump)| Hop { title, host: jump.name() }).collect())
}

/// The saved servers that others can be reached through, by identity. `id` is the server that is to be reached,
/// if that is a saved one as well. It cannot be on the way to itself.
fn jump_candidates(id: Option<&str>, known: &[KnownServer]) -> Vec<String> {
    let candidates = known.iter().filter(|server| {
        let mut after: Vec<String> = id.iter().map(|id| (*id).to_owned()).collect();
        server.address.scheme == Scheme::Sftp
            && routed(&[Jump::saved(&server.id)], known, &mut after).is_ok()
    });
    candidates.map(|server| server.id.clone()).collect()
}

/// What a form offers for the way to a server, or for the SSH server of a tunnel.
#[derive(Debug, Clone)]
pub struct JumpChoices {
    /// The last one is for servers that are not in the list. What it leads through has to be typed, which
    /// [`Jump::parse`] reads.
    pub choices: Vec<JumpChoice>,
    pub selected: usize,
    /// What has been typed before.
    pub typed: String,
}

#[derive(Debug, Clone)]
pub struct JumpChoice {
    pub title: String,
    pub through: Vec<Jump>,
}

impl JumpChoices {
    /// `id` is the server that is to be reached, if that is a saved one, and `through` what it goes through until
    /// now. Without `is_optional`, there has to be some server.
    pub fn new(
        id: Option<&str>,
        through: &[Jump],
        known: &[KnownServer],
        is_optional: bool,
    ) -> Self {
        let mut choices = Vec::new();
        if is_optional {
            choices.push(JumpChoice { title: text!("Direct Connection"), through: vec![] });
        }
        for id in jump_candidates(id, known) {
            let server = known.iter().find(|server| server.id == id).expect("one of them");
            choices
                .push(JumpChoice { title: server.title.clone(), through: vec![Jump::saved(id)] });
        }
        let is_it = |choice: &JumpChoice| match (&choice.through[..], through) {
            ([Jump { server: Some(one), .. }], [Jump { server: Some(other), .. }]) => {
                one.eq_ignore_ascii_case(other)
            }
            (one, other) => one == other,
        };
        let mut selected = choices.iter().position(is_it);
        let is_typed = through.iter().all(|jump| jump.server.is_none() && jump.ssh_key.is_none());
        if selected.is_none() && !is_typed {
            // Not something to choose here, but it must not get lost either.
            let title = route(through, known).map(|titles| titles.join(" → "));
            let title = title.unwrap_or_else(|_| text!("Unavailable Server"));
            selected = Some(choices.len());
            choices.push(JumpChoice { title, through: through.into() });
        }
        let typed = if selected.is_none() { Jump::text(through) } else { String::new() };
        let selected = match selected {
            Some(selected) => selected,
            // A new tunnel, which probably goes to one of those in the list.
            None if through.is_empty() => 0,
            None => choices.len(),
        };
        choices.push(JumpChoice { title: text!("Other SSH Server…"), through: vec![] });
        Self { choices, selected, typed }
    }

    /// What the user has decided on.
    pub fn through(&self, selected: usize, typed: &str) -> Result<Vec<Jump>> {
        match self.choices.get(selected) {
            Some(choice) if selected + 1 < self.choices.len() => Ok(choice.through.clone()),
            _ => Jump::parse(typed),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SshSetup {
    /// Used instead of `~/.ssh/config`.
    pub config_file: Option<PathBuf>,
    /// Where there is no `ssh`.
    pub own: Option<OwnFiles>,
}

const IN_NAMES: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');
const IN_PATHS: &AsciiSet = &IN_NAMES
    .remove(b'/')
    .remove(b'!')
    .remove(b'$')
    .remove(b'&')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')')
    .remove(b'*')
    .remove(b'+')
    .remove(b',')
    .remove(b';')
    .remove(b'=')
    .remove(b':')
    .remove(b'@');

fn is_number(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|digit| digit.is_ascii_digit())
}

fn decode(text: &str) -> String {
    percent_decode(text.as_bytes()).decode_utf8_lossy().into_owned()
}

impl Address {
    pub const AMAZON: &str = "s3.amazonaws.com";

    /// From something like `sftp://user@example.com:2222/var/www`. For S3 it is either like that, or
    /// `s3://bucket/folder`. Those of web servers are taken for S3 as well. What Windows calls
    /// `\\server\share` is an address too.
    ///
    /// Everything stays the way it was written: servers may tell `a/../b` from `b`, and SSH takes `Work`
    /// and `work` for different aliases. That is why this is not left to a parser for the web.
    ///
    /// A password in it is ignored: addresses end up in histories and logs, so it should not have been
    /// there.
    pub fn parse(text: &str) -> Option<Self> {
        if let Some(place) = text.trim().strip_prefix(r"\\") {
            return Self::parse_windows(place);
        }
        let (name, rest) = text.trim().split_once("://")?;
        let name = name.to_ascii_lowercase();
        let scheme = match name.as_str() {
            "sftp" | "ssh" => Scheme::Sftp,
            "ftp" => Scheme::FtpTls,
            "ftps" => Scheme::FtpImplicitTls,
            "s3" | "https" => Scheme::S3,
            "http" => Scheme::S3Unencrypted,
            "smb" | "cifs" => Scheme::Smb,
            "nfs" => Scheme::Nfs,
            "davs" | "dav" | "webdavs" | "webdav" => Scheme::Webdav,
            _ => return None,
        };
        let rest = &rest[..rest.find(['?', '#']).unwrap_or(rest.len())];
        let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        let (user, place) = authority.rsplit_once('@').unwrap_or(("", authority));
        let user = match user.split_once(':') {
            // There are no passwords in NFS, but groups.
            Some((_, group)) if scheme == Scheme::Nfs && is_number(group) => user,
            Some((user, _)) => user,
            None => user,
        };
        let user = decode(user);
        let (host, port) = match place.strip_prefix('[') {
            // IPv6 addresses come in brackets, which are not part of the address.
            Some(rest) => {
                let (host, rest) = rest.split_once(']')?;
                if !host.contains(':') {
                    return None;
                }
                match rest {
                    "" => (host, ""),
                    rest => (host, rest.strip_prefix(':')?),
                }
            }
            None => place.split_once(':').unwrap_or((place, "")),
        };
        let port = match port {
            "" => None,
            port if is_number(port) => Some(port.parse().ok().filter(|port| *port != 0)?),
            _ => return None,
        };
        let mut folder = match path.strip_prefix("/~") {
            // On the web, this is how the folders of users are called.
            Some(home) if !scheme.is_webdav() => decode(home).trim_start_matches('/').to_owned(),
            _ if path == "/" => String::new(),
            _ => decode(path),
        };
        let mut host = decode(host);
        if scheme.has_top_list() {
            folder = folder.trim_start_matches('/').into();
        }
        if scheme.is_s3() {
            // Amazon's own tools leave out the server.
            if name == "s3"
                && user.is_empty()
                && port.is_none()
                && !host.is_empty()
                && !host.contains(['.', ':'])
                && host != "localhost"
            {
                let bucket = std::mem::replace(&mut host, Self::AMAZON.into());
                folder = if folder.is_empty() { bucket } else { format!("{bucket}/{folder}") };
            }
        }
        let address =
            Self { scheme, host, port, user, region: None, folder, ssh_key: None, jumps: vec![] };
        address.is_complete().then_some(address)
    }

    /// What follows the `\\` in `\\server\share\folder`. Nothing in there is encoded.
    fn parse_windows(place: &str) -> Option<Self> {
        let (host, folder) = place.split_once('\\').unwrap_or((place, ""));
        // `\\?\` and `\\.\` lead to devices of this computer, and `\\server@SSL` to a web server.
        if host == "." || host.contains(['?', '@', ':']) {
            return None;
        }
        let address = Self {
            scheme: Scheme::Smb,
            host: host.into(),
            port: None,
            user: String::new(),
            region: None,
            folder: folder.trim_matches('\\').replace('\\', "/"),
            ssh_key: None,
            jumps: vec![],
        };
        address.is_complete().then_some(address)
    }

    /// What a form for a server should say after somebody has put `text` where the host goes, if that is
    /// a whole address. This is what it said before.
    pub fn pasted(&self, text: &str) -> Option<Self> {
        let mut pasted = Self::parse(text)?;
        let text = text.trim();
        let is_web = text.get(..4).is_some_and(|name| name.eq_ignore_ascii_case("http"));
        let (is_s3, is_webdav) = (self.scheme.is_s3(), self.scheme.is_webdav());
        if is_web && is_webdav {
            // This is how these servers give their own address.
            let is_encrypted = pasted.scheme == Scheme::S3;
            pasted = Self::parse(&format!("davs{}", &text[text.find("://")?..]))?;
            if !is_encrypted {
                pasted.scheme = Scheme::WebdavUnencrypted;
            }
        } else if is_web && !is_s3 {
            // Endpoints are often given as web addresses, but not every web address is one.
            return None;
        }
        if (is_s3 && pasted.scheme.is_s3()) || (is_webdav && pasted.scheme.is_webdav()) {
            // Those addresses are only about where, so this may have been filled in before.
            if pasted.user.is_empty() {
                pasted.user.clone_from(&self.user);
            }
            if pasted.folder.is_empty() {
                pasted.folder.clone_from(&self.folder);
            }
            pasted.region.clone_from(&self.region);
        }
        if self.scheme == Scheme::Sftp && pasted.scheme == Scheme::Sftp {
            pasted.ssh_key.clone_from(&self.ssh_key);
        }
        if pasted.scheme.can_jump() {
            pasted.jumps.clone_from(&self.jumps);
        }
        Some(pasted)
    }

    /// Whether there is enough here to connect with.
    pub fn is_complete(&self) -> bool {
        // SSH takes what starts with a dash for an option.
        !self.host.is_empty()
            && !self.host.starts_with('-')
            && !self.host.contains(|letter: char| {
                matches!(letter, '/' | '\\') || letter.is_whitespace() || letter.is_control()
            })
            && self.port != Some(0)
    }

    /// What [`parse`](Self::parse) reads, for the folder where this starts.
    pub fn text(&self) -> String {
        let folder = self.folder.as_str();
        let path = match folder {
            "" => Vec::new(),
            _ if folder.starts_with('/') => folder.into(),
            _ if self.scheme.has_top_list() || self.scheme.is_webdav() => {
                format!("/{folder}").into_bytes()
            }
            _ => return format!("{}/~/{}", self.server_text(), encode_path(folder.as_bytes())),
        };
        self.server_text() + &encode_path(&path)
    }

    /// Like [`text`](Self::text), for something else on the same server.
    pub fn text_for(&self, path: &RemotePath) -> String {
        let path = path.as_bytes();
        match path.first() {
            Some(b'/') => self.server_text() + &encode_path(path),
            _ if path == b"." => self.server_text(),
            _ => format!("{}/~/{}", self.server_text(), encode_path(path)),
        }
    }

    /// Tells a folder apart from any other, whether or not the server is saved. For addresses that are
    /// [routed](Self::routed).
    pub fn folder_identity(&self, path: &RemotePath) -> String {
        let mut name = format!("{:?} {}", self.scheme, self.text_for(path));
        for jump in &self.jumps {
            // The same address may be another computer in there.
            name += &format!(" through {jump}");
        }
        name
    }

    fn server_text(&self) -> String {
        let encode = |text: &str| percent_encode(text.as_bytes(), IN_NAMES).to_string();
        let user = match self.user.as_str() {
            "" => String::new(),
            user => encode(user) + "@",
        };
        let host = match self.host.contains(':') {
            true => format!("[{}]", self.host.replace('%', "%25")),
            false => encode(&self.host),
        };
        // Otherwise it would be read as the name of a bucket.
        let looks_like_a_bucket = self.scheme.is_s3()
            && self.user.is_empty()
            && !self.host.contains(['.', ':'])
            && self.host != "localhost";
        let port = self.port.or(looks_like_a_bucket.then(|| self.scheme.default_port()));
        let port = port.map(|port| format!(":{port}")).unwrap_or_default();
        format!("{}://{user}{host}{port}", self.scheme.in_addresses())
    }

    /// Everything that decides which server this leads to, and as whom. Not the folder.
    pub fn identity(&self) -> (Scheme, String, Option<u16>, &str, Option<&str>, Option<&str>) {
        let region = self.region.as_deref().filter(|region| !region.is_empty());
        let key = self.chosen_key();
        let (host, port) = match self.scheme {
            // Aliases are taken literally, and may stand for another port.
            Scheme::Sftp => (self.host.clone(), self.port),
            scheme => (
                self.host.to_ascii_lowercase(),
                Some(self.port.unwrap_or_else(|| scheme.default_port())),
            ),
        };
        (self.scheme, host, port, &self.user, region, key)
    }

    fn chosen_key(&self) -> Option<&str> {
        self.ssh_key.as_deref().filter(|key| self.scheme == Scheme::Sftp && !key.is_empty())
    }

    /// Whether both lead to the same place, wherever they start there.
    pub fn is_same_connection(&self, other: &Self) -> bool {
        self.identity() == other.identity() && self.jumps == other.jumps
    }

    /// The same, with the details of all saved servers on the way instead of what they are called. This is what
    /// it takes to connect.
    pub fn routed(&self, known: &[KnownServer]) -> Result<Self> {
        let route = routed(&self.jumps, known, &mut vec![])?;
        let jumps = route.into_iter().map(|(_, jump)| jump).collect();
        Ok(Self { jumps, ..self.clone() })
    }

    /// Whether the user has to confirm that it is them before anything connects to this, or to anything through it.
    /// That is so if it is a saved server that requires it, or if there is one on the way.
    ///
    /// It makes no difference if the same server was entered once more, as its password would still be known.
    pub fn needs_presence(&self, known: &[KnownServer]) -> bool {
        if !known.iter().any(|server| server.requires_presence) {
            return false;
        }
        if passes_guarded(&self.jumps, known, &mut vec![]) {
            return true;
        }
        // If there is no way to it, nothing connects anyway.
        let Ok(address) = self.routed(known) else { return false };
        let hops = &address.jumps;
        let mut places = vec![Place::of(&address)];
        places.extend(hops.iter().enumerate().map(|(index, hop)| {
            Place::new(Scheme::Sftp, &hop.host, hop.port, &hop.user, &hops[..index])
        }));
        let guarded = known.iter().filter(|server| server.requires_presence);
        guarded
            .filter_map(|server| server.address.routed(known).ok())
            .map(|address| Place::of(&address))
            .any(|guarded| places.iter().any(|place| place.may_be(&guarded)))
    }

    /// What the user calls the servers on the way there, in this order.
    pub fn route(&self, known: &[KnownServer]) -> Result<Vec<String>> {
        route(&self.jumps, known)
    }

    /// Those on the way there, which must be [`routed`](Self::routed).
    fn jump_targets(&self, ssh: &SshSetup) -> Result<Vec<SshTarget>> {
        if !self.jumps.is_empty() && !self.scheme.can_jump() {
            return Err(Error::new(
                ErrorKind::Unsupported,
                text!("NFS servers cannot be reached through SSH servers"),
            ));
        }
        if self.jumps.iter().any(|jump| jump.server.is_some() || jump.host.is_empty()) {
            // Never as if they were not there.
            return Err(Error::new(
                ErrorKind::InvalidInput,
                text!("the way to the server is unknown"),
            ));
        }
        Ok(self.jumps.iter().map(|jump| jump.target(ssh)).collect())
    }

    /// Whether `saved` is what somebody means who follows this. Addresses do not have to say who the user
    /// is, and never mention the region or a key.
    pub fn means(&self, saved: &Self) -> bool {
        let (scheme, host, port, user, ..) = self.identity();
        let (saved_scheme, saved_host, saved_port, saved_user, ..) = saved.identity();
        (scheme, host, port) == (saved_scheme, saved_host, saved_port)
            && (user.is_empty() || user == saved_user)
    }

    pub(crate) fn ssh_target(&self, ssh: SshSetup) -> Result<SshTarget> {
        let jumps = self.jump_targets(&ssh)?;
        let SshSetup { config_file, own } = ssh;
        Ok(SshTarget {
            host: self.host.clone(),
            user: Some(self.user.clone()).filter(|user| !user.is_empty()),
            port: self.port,
            key: self.chosen_key().map(str::to_owned),
            config_file,
            own,
            jumps,
        })
    }

    /// The program and its arguments for a shell on this server, to be run in one of the
    /// [`terminals`](crate::terminals). `None` if there is no such thing.
    pub fn shell_command(&self, ssh: SshSetup) -> Option<Vec<String>> {
        (self.scheme == Scheme::Sftp).then(|| self.ssh_target(ssh).ok()?.shell_command())?
    }

    /// Does not contact the server until it is asked for something.
    pub fn session(&self, ssh: SshSetup, interaction: Arc<dyn Interaction>) -> Result<Session> {
        let session = self.connect_through(ssh, interaction.clone())?;
        session.ask_through(interaction);
        Ok(session)
    }

    fn connect_through(&self, ssh: SshSetup, interaction: Arc<dyn Interaction>) -> Result<Session> {
        let _runtime = crate::enter();
        let (host, port) = (self.host.clone(), self.port);
        let user = Some(self.user.clone()).filter(|user| !user.is_empty());
        let route = Route::through(self.jump_targets(&ssh)?);
        let security = match self.scheme {
            Scheme::Sftp => {
                return Ok(Session::new(SftpConnector::new(self.ssh_target(ssh)?, interaction), 4));
            }
            Scheme::S3 | Scheme::S3Unencrypted => {
                let encrypted = self.scheme == Scheme::S3;
                let region = self.region.clone().filter(|region| !region.is_empty());
                let target = S3Target { host, port, access_key: user, region, encrypted };
                // Made for it, and more is the only way to be fast with many small files.
                let session = Session::new(S3Connector::through(route, target, interaction)?, 8);
                session.head_for(&self.folder.as_str().into());
                return Ok(session);
            }
            Scheme::Smb | Scheme::SmbUnencrypted => {
                let encrypted = self.scheme == Scheme::Smb;
                let target = SmbTarget { host, port, user, encrypted };
                return Ok(Session::new(SmbConnector::through(route, target, interaction), 4));
            }
            Scheme::Nfs => {
                let target = NfsTarget { host, port, mount_port: None, user };
                return Ok(Session::new(NfsConnector::new(target), 4));
            }
            Scheme::Webdav | Scheme::WebdavUnencrypted => {
                let encrypted = self.scheme == Scheme::Webdav;
                let target =
                    WebdavTarget { host, port, user, folder: self.folder.clone(), encrypted };
                // As many as browsers use, which is what these servers are made for.
                return Ok(Session::new(WebdavConnector::through(route, target, interaction)?, 6));
            }
            Scheme::FtpTls => Security::Explicit,
            Scheme::FtpImplicitTls => Security::Implicit,
            Scheme::FtpUnencrypted => Security::None,
        };
        let target = FtpTarget { host, port, user, security };
        let connector = FtpConnector::through(route, target, interaction)?;
        // Each of these is a login of its own, and shared hosts allow few.
        Ok(Session::new(connector, 2))
    }
}

fn encode_path(path: &[u8]) -> String {
    let encoded = percent_encode(path, IN_PATHS).to_string();
    match encoded.strip_prefix("/~") {
        // Not the home folder, but something that is called like it.
        Some(rest) => format!("/%7E{rest}"),
        None => encoded,
    }
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use super::*;

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Case {
        text: String,
        scheme: Option<Scheme>,
        #[serde(default)]
        host: String,
        port: Option<u16>,
        #[serde(default)]
        user: String,
        #[serde(default)]
        folder: String,
        /// How it is written, if that is not how it was read.
        written: Option<String>,
    }

    #[test]
    fn reads_and_writes_addresses() {
        let cases = include_str!("../../../tests/addresses.json");
        for case in serde_json::from_str::<Vec<Case>>(cases).unwrap() {
            let read = Address::parse(&case.text);
            let expected = case.scheme.map(|scheme| Address {
                scheme,
                host: case.host,
                port: case.port,
                user: case.user,
                region: None,
                folder: case.folder,
                ssh_key: None,
                jumps: vec![],
            });
            assert_eq!(read, expected, "{}", case.text);
            if let Some(address) = read {
                assert_eq!(address.text(), case.written.unwrap_or(case.text));
                let mut again = Address::parse(&address.text()).unwrap();
                if address.scheme.is_risky() && address.scheme != Scheme::Nfs {
                    assert!(!again.scheme.is_risky(), "addresses do not lead there");
                    again.scheme = address.scheme;
                }
                assert!(again.is_same_connection(&address) && again.folder == address.folder);
            }
        }
    }

    #[test]
    fn forgets_passwords_in_addresses() {
        let address = Address::parse("sftp://me:hunter2@example.com/").unwrap();
        assert!(!format!("{address:?}{}", address.text()).contains("hunter2"));
        assert_eq!(Address::parse("nfs://1000:hunter2@example.com/").unwrap().user, "1000");
    }

    #[cfg(not(windows))]
    #[test]
    fn only_ssh_servers_have_a_shell() {
        let command = |text: &str| Address::parse(text).unwrap().shell_command(SshSetup::default());
        assert_eq!(
            command("sftp://me@example.com:2222/var/www").unwrap(),
            ["ssh", "-p", "2222", "-l", "me", "example.com"]
        );
        assert_eq!(command("sftp://me%22%20-oProxyCommand=x%20%22@example.com"), None);
        assert_eq!(command("ftp://me@example.com"), None);
    }

    #[test]
    fn addresses_of_files_keep_their_bytes() {
        let server = Address::parse("sftp://me@example.com/start").unwrap();
        let text = |path: &[u8]| server.text_for(&RemotePath::new(path));
        assert_eq!(text(b"/caf\xe9/a b"), "sftp://me@example.com/caf%E9/a%20b");
        assert_eq!(text(b"/~odd"), "sftp://me@example.com/%7Eodd");
        assert_eq!(text(b"."), "sftp://me@example.com");
        assert_eq!(text(b"/"), "sftp://me@example.com/");
    }

    #[test]
    fn takes_whole_addresses_in_forms() {
        let sftp = Address::parse("sftp://me@h/x").unwrap();
        assert_eq!(sftp.pasted("https://example.com/page"), None, "that is just a web address");
        assert_eq!(sftp.pasted("example.com"), None);
        assert_eq!(sftp.pasted("ftp://other/").unwrap().user, "");
        let region = Some("eu".into());
        let s3 = Address { region, ..Address::parse("s3://KEY@old.example.com/bucket").unwrap() };
        let pasted = s3.pasted(" https://store.example.com").unwrap();
        assert_eq!(pasted, Address { host: "store.example.com".into(), ..s3.clone() });
        assert_eq!(s3.pasted("s3://b/c").unwrap().folder, "b/c");
        assert_eq!(s3.pasted("sftp://h").unwrap().region, None);
        let smb = sftp.pasted(r"\\nas\files\a b").unwrap();
        assert_eq!((smb.scheme, &smb.host[..], &smb.folder[..]), (Scheme::Smb, "nas", "files/a b"));
        let with_key = Address { ssh_key: Some("~/.ssh/work".into()), ..sftp };
        assert_eq!(with_key.pasted("sftp://other").unwrap().ssh_key, with_key.ssh_key);
        assert_eq!(with_key.pasted("ftp://other").unwrap().ssh_key, None);
    }

    #[test]
    fn takes_web_addresses_for_webdav_only_where_that_is_meant() {
        let webdav = Address::parse("davs://me@old.example.com/files").unwrap();
        let pasted = webdav.pasted(" HTTPS://cloud.example.com/remote.php/dav/files/me/ ").unwrap();
        assert_eq!(pasted.scheme, Scheme::Webdav);
        assert_eq!(pasted.host, "cloud.example.com");
        assert_eq!(
            (pasted.user.as_str(), pasted.folder.as_str()),
            ("me", "/remote.php/dav/files/me/")
        );
        let pasted = webdav.pasted("http://you@nas:5005/~you").unwrap();
        assert_eq!(pasted.scheme, Scheme::WebdavUnencrypted);
        assert_eq!((pasted.port, pasted.folder.as_str()), (Some(5005), "/~you"));
        assert_eq!(pasted.user, "you");
        assert_eq!(webdav.pasted("https://new.example.com").unwrap().folder, "/files");
        assert_eq!(webdav.pasted("sftp://h").unwrap().user, "");
        assert_eq!(Address::parse("https://cloud.example.com").unwrap().scheme, Scheme::S3);

        let relative = Address { folder: "files".into(), ..webdav };
        assert_eq!(relative.text(), "davs://me@old.example.com/files");
    }

    #[test]
    fn knows_the_same_server_again() {
        let same = |a: &str, b: &str| {
            let (a, b) = (Address::parse(a).unwrap(), Address::parse(b).unwrap());
            a.is_same_connection(&b)
        };
        assert!(same("ftp://h/a", "ftp://H:21/b"));
        assert!(same("https://store.example.com:443/x", "https://store.example.com/x"));
        assert!(!same("ftp://h", "ftps://h:21"), "not without the same protection");
        assert!(same("davs://h/a", "webdavs://H:443/b"));
        assert!(!same("ftp://a@h", "ftp://b@h"));
        // The configuration may have another port in mind, and tells upper from lower case.
        assert!(!same("sftp://h", "sftp://h:22"));
        assert!(!same("sftp://Work", "sftp://work"));

        let saved = Address::parse("sftp://me@h").unwrap();
        assert!(Address::parse("sftp://h/x").unwrap().means(&saved));
        assert!(!Address::parse("sftp://you@h").unwrap().means(&saved));
        let with_region = Address { region: Some("eu".into()), ..saved.clone() };
        assert!(!with_region.is_same_connection(&saved));
        assert!(
            Address { region: Some(String::new()), ..saved.clone() }.is_same_connection(&saved)
        );

        // Servers may let another key in as somebody else.
        let with_key = Address { ssh_key: Some("~/.ssh/work".into()), ..saved.clone() };
        assert!(!with_key.is_same_connection(&saved));
        assert!(saved.means(&with_key), "addresses do not say so");
        assert!(
            Address { ssh_key: Some(String::new()), ..saved.clone() }.is_same_connection(&saved)
        );
    }

    fn known(id: &str, text: &str, jumps: Vec<Jump>) -> KnownServer {
        let address = Address { jumps, ..Address::parse(text).unwrap() };
        let title = id.to_uppercase();
        KnownServer { id: id.into(), title, address, requires_presence: false }
    }

    #[test]
    fn saved_servers_lead_to_others() {
        let servers = [
            known("a", "sftp://me@a.example.com:2200", vec![]),
            known("b", "sftp://b.internal", vec![Jump::saved("A")]),
            known("c", "smb://nas.internal/files", vec![Jump::saved("b")]),
        ];
        let nas = &servers[2].address;
        assert_eq!(nas.route(&servers).unwrap(), ["A", "B"]);
        let jumps = nas.routed(&servers).unwrap().jumps;
        assert_eq!(Jump::text(&jumps), "me@a.example.com:2200, b.internal");
        assert_eq!(Jump::parse(&Jump::text(&jumps)).unwrap(), jumps);

        // Only the first one goes its own way.
        let explicit = Jump::parse("gate").unwrap().into_iter().chain([Jump::saved("b")]).collect();
        let direct = Address { jumps: explicit, ..nas.clone() };
        assert_eq!(direct.route(&servers).unwrap(), ["gate", "B"]);

        assert_eq!(jump_candidates(Some("a"), &servers), [""; 0], "b goes through a");
        assert_eq!(jump_candidates(Some("b"), &servers), ["a"]);
        assert_eq!(jump_candidates(None, &servers), ["a", "b"]);
    }

    #[test]
    fn offers_ways_to_get_there() {
        let servers = [known("a", "sftp://a", vec![]), known("b", "sftp://b", vec![])];
        let titles = |choices: &JumpChoices| {
            choices.choices.iter().map(|choice| choice.title.clone()).collect::<Vec<_>>()
        };
        let offer = |through: &[Jump]| JumpChoices::new(Some("b"), through, &servers, true);
        let direct = offer(&[]);
        assert_eq!(titles(&direct), ["Direct Connection", "A", "Other SSH Server…"]);
        assert_eq!(direct.selected, 0);
        assert!(direct.through(0, "ignored").unwrap().is_empty());
        assert_eq!(direct.through(1, "").unwrap(), [Jump::saved("a")]);
        assert!(direct.through(2, "").is_err(), "something has to be there");
        assert_eq!(offer(&[Jump::saved("A")]).selected, 1);

        let typed = Jump::parse("me@gate:23, bastion").unwrap();
        let other = offer(&typed);
        assert_eq!((other.selected, other.typed.as_str()), (2, "me@gate:23, bastion"));
        assert_eq!(other.through(2, &other.typed).unwrap(), typed);

        // From another computer, or from before the server was removed.
        for (through, title) in [
            (vec![Jump::saved("gone")], "Unavailable Server"),
            (vec![typed[0].clone(), Jump::saved("a")], "gate → A"),
        ] {
            let kept = offer(&through);
            assert_eq!(titles(&kept)[kept.selected], title);
            assert_eq!(kept.through(kept.selected, "").unwrap(), through);
        }

        let tunnel = JumpChoices::new(None, &[], &servers, false);
        assert_eq!((titles(&tunnel).len(), tunnel.selected), (3, 0));
    }

    #[test]
    fn never_connects_as_if_there_was_nothing_on_the_way() {
        let circle = [
            known("a", "sftp://a", vec![Jump::saved("b")]),
            known("b", "sftp://b", vec![Jump::saved("a")]),
        ];
        let error = circle[0].address.routed(&circle).unwrap_err();
        assert!(error.message.contains("circle"), "{error}");
        assert!(circle[0].address.routed(&circle[..1]).is_err(), "one of them is gone");

        for text in ["sftp://a", "ftp://a", "s3://u@a", "smb://a", "davs://a", "nfs://a"] {
            let address = known("", text, vec![Jump::saved("b")]).address;
            assert!(address.ssh_target(SshSetup::default()).is_err(), "{text}");
            assert_eq!(address.shell_command(SshSetup::default()), None, "{text}");
        }
        let nfs =
            Address { jumps: Jump::parse("b").unwrap(), ..Address::parse("nfs://a").unwrap() };
        assert_eq!(
            nfs.jump_targets(&SshSetup::default()).unwrap_err().kind,
            ErrorKind::Unsupported
        );
    }

    #[test]
    fn guarded_servers_are_recognized_whatever_they_are_called() {
        let guarded = |server: KnownServer| KnownServer { requires_presence: true, ..server };
        let gate = known("gate", "sftp://me@gate", vec![]);
        let inner = known("inner", "sftp://me@inner", vec![Jump::saved("gate")]);
        let servers = [
            guarded(gate.clone()),
            inner.clone(),
            guarded(known("deep", "smb://me@files", vec![Jump::saved("inner")])),
            guarded(known("keys", "s3://key@s3.example.com", vec![])),
        ];
        let needs =
            |text: &str, jumps: Vec<Jump>| known("", text, jumps).address.needs_presence(&servers);
        for text in
            ["sftp://me@gate/srv", "sftp://me@GATE:22", "sftp://gate", "s3://key@s3.example.com/b"]
        {
            assert!(needs(text, vec![]), "{text}");
        }
        for text in [
            "sftp://you@gate",
            "sftp://me@gate:23",
            "s3://other@s3.example.com",
            "s3://s3.example.com",
        ] {
            assert!(!needs(text, vec![]), "{text}");
        }

        // What is behind one of them cannot be reached without it.
        for jumps in [
            vec![Jump::saved("GATE")],
            vec![Jump::saved("inner")],
            Jump::parse("me@gate").unwrap(),
            Jump::parse("me@gate, x").unwrap(),
            [Jump::parse("x").unwrap(), vec![Jump::saved("gate")]].concat(),
        ] {
            assert!(needs("sftp://me@another", jumps.clone()), "{jumps:?}");
        }
        // In another network, the same name is another server.
        assert!(!needs("sftp://me@gate", Jump::parse("x").unwrap()));
        assert!(!needs("smb://me@files", vec![]));
        let open = [gate, inner];
        assert!(!known("", "sftp://me@gate", vec![]).address.needs_presence(&open));
    }

    #[test]
    fn addresses_have_no_say_in_the_way() {
        for text in ["sftp://a?jump=b", "sftp://a#ProxyJump=b", "sftp://a,b@c", "sftp://x@a/-J b"] {
            assert!(Address::parse(text).is_none_or(|address| address.jumps.is_empty()), "{text}");
        }
        let form = known("", "sftp://a", vec![Jump::saved("b")]).address;
        assert_eq!(form.pasted("sftp://c").unwrap().jumps, form.jumps, "what the user chose stays");
        assert!(form.pasted("nfs://c").unwrap().jumps.is_empty());
        assert!(!form.is_same_connection(&Address::parse("sftp://a").unwrap()));
    }

    #[test]
    fn jumps_are_saved_without_what_is_empty() {
        let jumps = vec![Jump::saved("1"), Jump { host: "b".into(), ..Default::default() }];
        let text = serde_json::to_string(&jumps).unwrap();
        assert_eq!(text, r#"[{"server":"1"},{"host":"b"}]"#);
        assert_eq!(serde_json::from_str::<Vec<Jump>>(&text).unwrap(), jumps);
    }
}
