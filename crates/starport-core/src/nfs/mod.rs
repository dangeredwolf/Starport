//! NFS versions 3 and 4, without mounting anything.
//!
//! Version 3 is used where there is a choice. Whichever it is makes no difference to anybody else: what
//! can be done with files is in [`Files`], and what differs is behind it, with everything about version 4
//! in [`v4`].
//!
//! There is no login: the server decides by the address that we call from, and believes the user
//! number that we send along. Nothing is encrypted either. That is how NFS has always been, and why it
//! is for networks where everybody is trusted.

mod bulk;
mod data;
mod files;
mod rpc;
mod shares;
mod v4;

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering::Relaxed},
};

use async_trait::async_trait;
use nfs3_types::rpc::{auth_unix, opaque_auth};

use crate::{
    BulkRemote, Capabilities, Connector, Entry, Error, ErrorKind, Metadata, Onto, Purpose, Remote,
    RemotePath, RemoteReader, RemoteWriter, Result, Space,
};
use bulk::NfsBulk;
use data::{Reader, Writer};
use shares::Shares;
use starport_text::text;

#[derive(Debug, Clone, Default)]
pub struct NfsTarget {
    pub host: String,
    /// Usually 2049.
    pub port: Option<u16>,
    /// Of the service that opens shares, if the server cannot be asked for it. That does not work
    /// through a tunnel, for example. Version 4 does without that service.
    pub mount_port: Option<u16>,
    /// Who to act as: a user number, or one of a user and one of a group as in `1000:100`. Without
    /// it, whoever runs this on a computer, and nobody in particular on other devices.
    pub user: Option<String>,
}

/// Who we say we are. Servers go by numbers, which do not have to mean the same user there.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Identity {
    uid: u32,
    gid: u32,
    groups: Vec<u32>,
}

/// What servers take for somebody without any rights of their own.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
const NOBODY: u32 = 65534;

impl Identity {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn own() -> Self {
        use rustix::process::{Gid, getegid, geteuid, getgroups};
        let mut groups: Vec<_> =
            getgroups().unwrap_or_default().into_iter().map(Gid::as_raw).collect();
        // There is no room for more.
        groups.truncate(16);
        Self { uid: geteuid().as_raw(), gid: getegid().as_raw(), groups }
    }

    /// Each app is a user of its own on a phone, and Windows does not have such numbers.
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    fn own() -> Self {
        Self { uid: NOBODY, gid: NOBODY, groups: vec![] }
    }

    fn parse(user: Option<&str>) -> Result<Self> {
        let own = Self::own();
        let Some(user) = user.map(str::trim).filter(|user| !user.is_empty()) else {
            return Ok(own);
        };
        let numbers = || {
            let (uid, gid) = match user.split_once(':') {
                Some((uid, gid)) => (uid.parse().ok()?, Some(gid.parse().ok()?)),
                None => (user.parse().ok()?, None),
            };
            Some((uid, gid))
        };
        match numbers() {
            Some((uid, None)) if uid == own.uid => Ok(own),
            // Linux gives each user a group with the same number.
            Some((uid, gid)) => Ok(Self { uid, gid: gid.unwrap_or(uid), groups: vec![] }),
            None => Err(Error::new(
                ErrorKind::InvalidInput,
                text!(
                    "NFS knows users by their number on the server, such as 1000, or 1000:100 with \
                     a group. “{user}” is not one. On the server, “id {user}” shows it"
                ),
            )),
        }
    }

    fn credential(&self) -> nfs3_types::xdr_codec::Result<opaque_auth<'static>> {
        let Self { uid, gid, groups } = self;
        opaque_auth::auth_unix(&auth_unix::new(0, b"starport", *uid, *gid, groups.clone())?)
    }
}

pub struct NfsConnector(Arc<Server>);

struct Server {
    target: NfsTarget,
    known: Mutex<Option<Known>>,
    /// Whether version 3 was all there. If a part of it is missing later, then only for the moment, and
    /// paths may be others in version 4.
    has_three: AtomicBool,
    finding: tokio::sync::Mutex<()>,
}

impl NfsConnector {
    pub fn new(target: NfsTarget) -> Self {
        Self(Arc::new(Server {
            target,
            known: Mutex::default(),
            has_three: AtomicBool::new(false),
            finding: tokio::sync::Mutex::default(),
        }))
    }
}

/// What we found out about a server, in the version that we speak with it.
#[derive(Clone)]
enum Known {
    Three(Arc<Shares>),
    Four(Arc<v4::Client>),
}

impl Server {
    async fn known(&self) -> Result<Known> {
        let _finding = self.finding.lock().await;
        if let Some(known) = &*self.known.lock().unwrap() {
            return Ok(known.clone());
        }
        let known = self.find().await?;
        *self.known.lock().unwrap() = Some(known.clone());
        Ok(known)
    }

    async fn find(&self) -> Result<Known> {
        let host = self.target.host.as_str();
        let identity = Identity::parse(self.target.user.as_deref())?;
        let (address, channel) = shares::reach(&self.target, &identity).await?;
        let three = Shares::find(&self.target, identity.clone(), (address, channel)).await;
        match &three {
            Ok(shares) if shares.can_open() || self.has_three.load(Relaxed) => {
                self.has_three.store(true, Relaxed);
                return Ok(Known::Three(Arc::new(three?)));
            }
            Err(error) if error.kind == ErrorKind::TimedOut || self.has_three.load(Relaxed) => {
                return Err(error.clone());
            }
            Err(error) => tracing::debug!(%error, "no version 3"),
            Ok(_) => tracing::debug!("version 3 cannot open shares"),
        }
        let four = match v4::find(host, address, identity).await {
            Ok(client) => return Ok(Known::Four(client)),
            Err(error) => error,
        };
        tracing::debug!(error = %four, "no version 4");
        match three {
            // It says what is missing once a share is opened.
            Ok(shares) => Ok(Known::Three(Arc::new(shares))),
            Err(three) if three.kind != ErrorKind::Unsupported => Err(three),
            Err(_) if four.kind != ErrorKind::Unsupported => Err(four),
            Err(_) => Err(Error::new(
                ErrorKind::Unsupported,
                text!(
                    "{host} offers neither version 3 nor version 4 of NFS: {error}",
                    error = four
                ),
            )),
        }
    }

    /// `None` is for bulk transfers.
    async fn files(&self, purpose: Option<Purpose>) -> Result<Files> {
        let files = match self.known().await? {
            Known::Three(shares) => {
                let channel = shares.channel().await;
                channel.map(|channel| Files::Three(files::Files::new(shares, channel)))
            }
            Known::Four(client) => v4::Files::open(&client, purpose).await.map(Files::Four),
        };
        if let Err(error) = &files {
            self.forget();
            // Something else may be there now.
            if !error.is_transient() {
                *self.known.lock().unwrap() = None;
            }
        }
        files
    }

    /// Starts over with everything that we know about the server. In version 4, files may be open whose
    /// transfers go on once there is a connection again, so what it knows about us is not given up.
    fn forget(&self) {
        let mut known = self.known.lock().unwrap();
        match &*known {
            Some(Known::Three(shares)) => {
                // Some connections may still go by it.
                shares.forget_all();
                *known = None;
            }
            Some(Known::Four(client)) => client.forget(),
            None => {}
        }
    }
}

/// One connection's view of the files, in either version.
enum Files {
    Three(files::Files),
    Four(v4::Files),
}

macro_rules! either {
    ($self:ident, $files:ident => $call:expr) => {
        match $self {
            Files::Three($files) => $call,
            Files::Four($files) => $call,
        }
    };
}

impl Files {
    fn is_open(&self) -> bool {
        either!(self, files => files.is_open())
    }

    async fn ping(&self) -> Result<()> {
        either!(self, files => files.ping().await)
    }

    async fn home(&self) -> Result<RemotePath> {
        match self {
            Self::Three(files) => Ok(files.home()),
            Self::Four(files) => files.home().await,
        }
    }

    async fn list(
        &self,
        dir: &RemotePath,
        on_batch: &mut (dyn FnMut(Vec<Entry>) + Send),
    ) -> Result<()> {
        either!(self, files => files.list(dir, on_batch).await)
    }

    async fn stat(&self, path: &RemotePath, follow: bool) -> Result<Metadata> {
        either!(self, files => files.stat(path, follow).await)
    }

    async fn resolve(&self, path: &RemotePath) -> Result<RemotePath> {
        either!(self, files => files.resolve(path).await)
    }

    async fn space(&self, folder: &RemotePath) -> Result<Option<Space>> {
        either!(self, files => files.space(folder).await)
    }

    async fn make_dir(&self, path: &RemotePath) -> Result<()> {
        either!(self, files => files.make_dir(path).await)
    }

    async fn symlink(&self, path: &RemotePath, target: &[u8]) -> Result<()> {
        either!(self, files => files.symlink(path, target).await)
    }

    async fn remove_file(&self, path: &RemotePath) -> Result<()> {
        either!(self, files => files.remove_file(path).await)
    }

    async fn remove_dir(&self, path: &RemotePath) -> Result<()> {
        either!(self, files => files.remove_dir(path).await)
    }

    async fn check_removable(&self, path: &RemotePath) -> Result<()> {
        either!(self, files => files.check_removable(path).await)
    }

    /// The same for one of the folders in one that passed [`check_removable`](Self::check_removable).
    async fn check_not_shared(&self, path: &RemotePath) -> Result<()> {
        match self {
            // It knew about all shares further down.
            Self::Three(_) => Ok(()),
            Self::Four(files) => files.check_not_shared(path).await,
        }
    }

    async fn rename(&self, from: &RemotePath, to: &RemotePath, replace: bool) -> Result<()> {
        either!(self, files => files.rename(from, to, replace).await)
    }

    async fn set_mode(&self, path: &RemotePath, mode: u32) -> Result<()> {
        either!(self, files => files.set_mode(path, mode).await)
    }

    async fn check_same_owner(&self, path: &RemotePath, other: &RemotePath) -> Result<()> {
        match self {
            // It only has numbers, which are in the metadata.
            Self::Three(_) => Ok(()),
            Self::Four(files) => files.check_same_owner(path, other).await,
        }
    }

    async fn set_owner(&self, path: &RemotePath, owner: (u32, u32)) -> Result<()> {
        either!(self, files => files.set_owner(path, owner).await)
    }

    async fn read(&self, path: &RemotePath, offset: u64) -> Result<Reader> {
        either!(self, files => files.read(path, offset).await)
    }

    async fn write(&self, path: &RemotePath, offset: u64) -> Result<Writer> {
        either!(self, files => files.write(path, offset).await)
    }

    async fn read_small(&self, path: &RemotePath, limit: u64) -> Result<Vec<u8>> {
        either!(self, files => files.read_small(path, limit).await)
    }

    async fn write_small(&self, path: &RemotePath, data: &[u8], onto: Onto) -> Result<bool> {
        either!(self, files => files.write_small(path, data, onto).await)
    }
}

#[async_trait]
impl Connector for NfsConnector {
    fn supports_symlinks(&self) -> bool {
        true
    }

    async fn open(&self, purpose: Purpose) -> Result<Box<dyn Remote>> {
        Ok(Box::new(NfsRemote(self.0.files(Some(purpose)).await?)))
    }

    fn has_bulk(&self) -> bool {
        true
    }

    async fn open_bulk(&self) -> Result<Option<Arc<dyn BulkRemote>>> {
        Ok(Some(Arc::new(NfsBulk::open(self.0.clone()).await?)))
    }

    fn suspect(&self) {
        self.0.forget();
    }

    async fn disconnect(&self) {
        let known = self.0.known.lock().unwrap().clone();
        if let Some(Known::Four(client)) = known {
            client.part().await;
        }
    }
}

struct NfsRemote(Files);

#[async_trait]
impl Remote for NfsRemote {
    fn capabilities(&self) -> Capabilities {
        // The writer knows exactly what has arrived.
        Capabilities::default()
    }

    async fn ping(&mut self) -> Result<()> {
        self.0.ping().await
    }

    async fn home(&mut self) -> Result<RemotePath> {
        self.0.home().await
    }

    async fn list(&mut self, dir: &RemotePath) -> Result<Vec<Entry>> {
        let mut entries = vec![];
        self.0.list(dir, &mut |mut batch| entries.append(&mut batch)).await?;
        Ok(entries)
    }

    async fn list_stream(
        &mut self,
        dir: &RemotePath,
        on_batch: &mut (dyn FnMut(Vec<Entry>) + Send),
    ) -> Result<()> {
        self.0.list(dir, on_batch).await
    }

    async fn stat(&mut self, path: &RemotePath) -> Result<Metadata> {
        self.0.stat(path, false).await
    }

    async fn follow(&mut self, path: &RemotePath) -> Result<Metadata> {
        self.0.stat(path, true).await
    }

    async fn resolve(&mut self, path: &RemotePath) -> Result<RemotePath> {
        self.0.resolve(path).await
    }

    async fn space(&mut self, folder: &RemotePath) -> Result<Option<Space>> {
        self.0.space(folder).await
    }

    async fn make_dir(&mut self, path: &RemotePath) -> Result<()> {
        self.0.make_dir(path).await
    }

    async fn symlink(&mut self, path: &RemotePath, target: &[u8]) -> Result<()> {
        self.0.symlink(path, target).await
    }

    async fn remove_file(&mut self, path: &RemotePath) -> Result<()> {
        self.0.remove_file(path).await
    }

    async fn remove_dir(&mut self, path: &RemotePath) -> Result<()> {
        self.0.remove_dir(path).await
    }

    async fn check_removable(&mut self, path: &RemotePath) -> Result<()> {
        self.0.check_removable(path).await
    }

    async fn rename(&mut self, from: &RemotePath, to: &RemotePath, replace: bool) -> Result<()> {
        self.0.rename(from, to, replace).await
    }

    async fn set_mode(&mut self, path: &RemotePath, mode: u32) -> Result<()> {
        self.0.set_mode(path, mode).await
    }

    async fn set_owner(&mut self, path: &RemotePath, owner: (u32, u32)) -> Result<()> {
        self.0.set_owner(path, owner).await
    }

    async fn check_same_owner(&mut self, path: &RemotePath, other: &RemotePath) -> Result<()> {
        self.0.check_same_owner(path, other).await
    }

    async fn read(&mut self, path: &RemotePath, offset: u64) -> Result<Box<dyn RemoteReader>> {
        Ok(Box::new(self.0.read(path, offset).await?))
    }

    async fn write(&mut self, path: &RemotePath, offset: u64) -> Result<Box<dyn RemoteWriter>> {
        Ok(Box::new(self.0.write(path, offset).await?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn users_are_numbers() {
        let own = Identity::own();
        assert_eq!(Identity::parse(None).unwrap(), own);
        assert_eq!(Identity::parse(Some(" ")).unwrap(), own);
        assert_eq!(Identity::parse(Some(&own.uid.to_string())).unwrap(), own);
        let parse = |text: &str| Identity::parse(Some(text)).map(|who| (who.uid, who.gid));
        assert_eq!(parse("4711").unwrap(), (4711, 4711));
        assert_eq!(parse("4711:100").unwrap(), (4711, 100));
        for wrong in ["alice", "1000:", ":1", "-1", "1:2:3", "99999999999"] {
            assert_eq!(parse(wrong).unwrap_err().kind, ErrorKind::InvalidInput, "{wrong}");
        }
        Identity { groups: (0..16).collect(), ..own }.credential().unwrap();
    }
}
