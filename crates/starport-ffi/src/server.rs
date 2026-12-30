//! Where servers are.

use crate::{RemotePath, Result, SshSetup};

pub use starport_client::{Jump, Scheme};

#[uniffi::remote(Enum)]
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

/// Where a server is and where to start on it. Never contains secrets.
#[derive(Debug, Clone, uniffi::Record)]
pub struct ServerAddress {
    pub scheme: Scheme,
    /// For SFTP this may be an alias from the SSH configuration.
    pub host: String,
    pub port: Option<u16>,
    /// Without one, SFTP uses what the SSH configuration says, and FTP and WebDAV log in anonymously.
    /// For S3 this is the access key. Without that, only what is public can be seen. SMB takes those
    /// who do not give one for guests. For NFS it is the number of a user, or of a user and a group as
    /// in `1000:100`. Without one, that is whoever runs this on a Mac or on Linux, and nobody in
    /// particular elsewhere.
    pub user: String,
    /// For S3, and only if it cannot be found out from the server.
    pub region: Option<String>,
    /// Empty for the home folder, which for S3 is the list of buckets, and for SMB that of shares.
    /// For NFS it is where the shares are. For WebDAV it is the path in the address of the server.
    pub folder: String,
    /// For SFTP, to log in with this key only: the path of a file, or with keys of the app's own, the
    /// `id` of one.
    pub ssh_key: Option<String>,
    /// The SSH servers to go through, in this order. If there are none, that is up to the SSH configuration.
    #[uniffi(default = [])]
    pub jumps: Vec<Jump>,
}

/// An SSH server that is on the way to another. Never contains secrets.
#[uniffi::remote(Record)]
pub struct Jump {
    /// The identity of a saved server. The rest is empty then, as it is to be found there.
    pub server: Option<String>,
    pub host: String,
    pub port: Option<u16>,
    pub user: String,
    pub ssh_key: Option<String>,
}

/// A saved server, as far as it matters for whether others can be reached through it.
#[derive(Debug, Clone, uniffi::Record)]
pub struct KnownServer {
    pub id: String,
    /// What the user calls it.
    pub title: String,
    pub address: ServerAddress,
    /// The user has to confirm that it is them before anything connects to it.
    pub requires_presence: bool,
}

impl From<KnownServer> for starport_client::KnownServer {
    fn from(server: KnownServer) -> Self {
        let KnownServer { id, title, address, requires_presence } = server;
        Self { id, title, address: address.into(), requires_presence }
    }
}

pub(crate) fn known_servers(servers: Vec<KnownServer>) -> Vec<starport_client::KnownServer> {
    servers.into_iter().map(Into::into).collect()
}

impl From<ServerAddress> for starport_client::Address {
    fn from(address: ServerAddress) -> Self {
        let ServerAddress { scheme, host, port, user, region, folder, ssh_key, jumps } = address;
        Self { scheme, host, port, user, region, folder, ssh_key, jumps }
    }
}

impl From<&ServerAddress> for starport_client::Address {
    fn from(address: &ServerAddress) -> Self {
        address.clone().into()
    }
}

impl From<starport_client::Address> for ServerAddress {
    fn from(address: starport_client::Address) -> Self {
        let starport_client::Address { scheme, host, port, user, region, folder, ssh_key, jumps } =
            address;
        Self { scheme, host, port, user, region, folder, ssh_key, jumps }
    }
}

#[uniffi::export]
impl ServerAddress {
    /// What `parse_address` reads.
    pub fn text(&self) -> String {
        starport_client::Address::from(self).text()
    }

    /// The address of something else on the same server.
    pub fn text_for(&self, path: RemotePath) -> String {
        starport_client::Address::from(self).text_for(&path.into())
    }

    /// Whether both lead to the same place, wherever they start there.
    pub fn is_same_connection(&self, other: ServerAddress) -> bool {
        starport_client::Address::from(self).is_same_connection(&other.into())
    }

    /// Whether `saved` is what somebody means who follows this. Addresses do not have to say who the
    /// user is.
    pub fn means(&self, saved: ServerAddress) -> bool {
        starport_client::Address::from(self).means(&saved.into())
    }

    /// What a form for a server should say after somebody has put `text` where the host goes, if that
    /// is a whole address. This is what it said before.
    pub fn pasted(&self, text: String) -> Option<ServerAddress> {
        starport_client::Address::from(self).pasted(&text).map(Into::into)
    }

    /// The program and its arguments for a shell on this server, to be run in one of the `terminals`. `None`
    /// if there is no such thing. Fails if there is no way to the server.
    pub fn shell_command(
        &self,
        known: Vec<KnownServer>,
        ssh: SshSetup,
    ) -> Result<Option<Vec<String>>> {
        let address = starport_client::Address::from(self).routed(&known_servers(known))?;
        Ok(address.shell_command(ssh.into()))
    }

    /// The servers on the way there, with their details instead of the identities of saved ones.
    pub fn routed_jumps(&self, known: Vec<KnownServer>) -> Result<Vec<Jump>> {
        Ok(starport_client::Address::from(self).routed(&known_servers(known))?.jumps)
    }

    /// Whether the user has to confirm that it is them before anything connects to this. That is also so if a
    /// saved server on the way requires it, or if this is one of those under another name.
    pub fn needs_presence(&self, known: Vec<KnownServer>) -> bool {
        starport_client::Address::from(self).needs_presence(&known_servers(known))
    }

    /// What the user calls the servers on the way there, in this order.
    pub fn route(&self, known: Vec<KnownServer>) -> Result<Vec<String>> {
        Ok(starport_client::Address::from(self).route(&known_servers(known))?)
    }

    /// Whether there is enough here to connect with.
    pub fn is_complete(&self) -> bool {
        starport_client::Address::from(self).is_complete()
    }
}

/// From something like `sftp://user@example.com:2222/var/www`. For S3 it is either like that, or
/// `s3://bucket/folder`. Those of web servers are taken for S3 as well. What Windows calls
/// `\\server\share` is an address too. A password in it is ignored.
#[uniffi::export]
pub fn parse_address(text: String) -> Option<ServerAddress> {
    starport_client::Address::parse(&text).map(Into::into)
}

#[uniffi::export]
pub fn default_port(scheme: Scheme) -> u16 {
    scheme.default_port()
}

/// Whether servers of this kind can be reached through SSH servers.
#[uniffi::export]
pub fn can_jump(scheme: Scheme) -> bool {
    scheme.can_jump()
}

/// What a form offers for the way to a server, or for the SSH server of a tunnel.
#[derive(uniffi::Object)]
pub struct JumpChoices(starport_client::JumpChoices);

#[uniffi::export]
impl JumpChoices {
    /// `id` is the server that is to be reached, if that is a saved one, and `through` what it goes through until
    /// now. Without `is_optional`, there has to be some server.
    #[uniffi::constructor]
    pub fn new(
        id: Option<String>,
        through: Vec<Jump>,
        known: Vec<KnownServer>,
        is_optional: bool,
    ) -> Self {
        let known = known_servers(known);
        Self(starport_client::JumpChoices::new(id.as_deref(), &through, &known, is_optional))
    }

    /// The last one is for servers that are not in the list, which have to be typed like `user@host:port`, with
    /// commas in between if there are several.
    pub fn titles(&self) -> Vec<String> {
        self.0.choices.iter().map(|choice| choice.title.clone()).collect()
    }

    /// Which of the `titles` it is until now.
    pub fn selected(&self) -> u32 {
        self.0.selected as u32
    }

    /// What has been typed before.
    pub fn typed(&self) -> String {
        self.0.typed.clone()
    }

    /// What the user has decided on.
    pub fn through(&self, selected: u32, typed: String) -> Result<Vec<Jump>> {
        Ok(self.0.through(selected as usize, &typed)?)
    }
}
