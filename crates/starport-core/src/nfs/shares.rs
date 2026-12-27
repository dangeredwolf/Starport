//! What a server shares and how to get at it.
//!
//! Before anything can be done with files, version 3 of NFS needs up to three other services: one that
//! knows on which ports the others are, one that lists the shares ("exports") and one that opens them.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    net::SocketAddr,
    sync::Mutex,
    time::Duration,
};

use nfs3_types::{
    mount::{self, MOUNT_PROGRAM, dirpath, exports, mountres3, mountstat3},
    nfs3::{self as nfs, nfs_fh3},
    portmap::{self, PMAP_PROG, mapping},
    rpc::auth_flavor,
    xdr_codec::Void,
};
use starport_text::{text, text_later};
use tokio::time::Instant;

use super::{Identity, NfsTarget, rpc::Channel};
use crate::{Entry, EntryKind, Error, ErrorKind, Metadata, RemotePath, Result, error::deadline};

const NFS_PORT: u16 = 2049;
const CONNECT: Duration = Duration::from_secs(15);
/// Often blocked by firewalls, in which case nobody answers.
const LOOKUP: Duration = Duration::from_secs(8);
/// How long to rely on a folder still being the same one. The kernels of others do so for longer.
const FRESH: Duration = Duration::from_secs(3);
const MOST_FOLDERS: usize = 20_000;
/// Large enough to not notice how many there are, small enough to see progress on a slow link.
pub(super) const LARGEST_CHUNK: u32 = 256 * 1024;

/// A share that has been opened.
#[derive(Debug, Clone)]
pub(super) struct Root {
    pub handle: nfs_fh3,
    pub largest_read: u32,
    pub largest_write: u32,
}

struct Share {
    /// The way the server writes it.
    name: Vec<u8>,
    root: Option<Root>,
}

/// Everything we found out about a server. Its folders are those of the server itself: a share of
/// `/srv/data` is in there as `/srv/data`. What leads there cannot be seen, so we make it up.
pub(super) struct Shares {
    host: String,
    identity: Identity,
    nfs: SocketAddr,
    mount: Option<SocketAddr>,
    known: Mutex<BTreeMap<RemotePath, Share>>,
    /// Whether the server told us about its shares, so that others are unlikely to exist.
    has_list: bool,
    /// Whether the service that opens shares is there.
    can_open: bool,
    /// Where folders are. Links are resolved in these.
    folders: Mutex<HashMap<RemotePath, (nfs_fh3, Instant)>>,
    opening: tokio::sync::Mutex<()>,
}

impl Shares {
    /// Fails with `Unsupported` if the server does not have version 3.
    pub async fn find(
        target: &NfsTarget,
        identity: Identity,
        (nfs, channel): (SocketAddr, Channel),
    ) -> Result<Self> {
        let host = target.host.as_str();
        channel.check(nfs::PROGRAM, nfs::VERSION).await.map_err(|error| match error.kind {
            ErrorKind::Unsupported => error,
            _ => error.context(host),
        })?;
        let on_port = |port: u16| {
            let mut address = nfs;
            address.set_port(port);
            address
        };
        let mount = if let Some(port) = target.mount_port {
            Some(port)
        } else if channel.check(mount::PROGRAM, mount::VERSION).await.is_ok() {
            // Everything on one port, as servers outside of a kernel tend to have it.
            Some(nfs.port())
        } else {
            let port = deadline(LOOKUP, text_later!("looking up a port"), async {
                let ports = connect_to(host, on_port(portmap::PMAP_PORT), &identity).await?;
                registered_port(&ports, mount::PROGRAM, mount::VERSION).await
            });
            port.await.unwrap_or_else(|error| {
                tracing::debug!(%error, "cannot look up the mount service");
                None
            })
        };
        let mut shares = Self {
            host: host.into(),
            identity,
            nfs,
            mount: mount.map(on_port),
            known: Mutex::default(),
            has_list: false,
            can_open: mount.is_some(),
            folders: Mutex::default(),
            opening: tokio::sync::Mutex::default(),
        };
        match shares.list().await {
            Ok(names) => {
                shares.has_list = true;
                let mut known = shares.known.lock().unwrap();
                for name in names {
                    known.insert(place(&name), Share { name, root: None });
                }
            }
            // Those can still be opened by name.
            Err(error) => {
                tracing::debug!(%error, "the server does not list its shares");
                shares.can_open &= !error.is_transient();
            }
        }
        Ok(shares)
    }

    /// If not, version 4 may do better, which does not need that service.
    pub fn can_open(&self) -> bool {
        self.can_open
    }

    pub async fn channel(&self) -> Result<Channel> {
        connect_to(&self.host, self.nfs, &self.identity).await
    }

    async fn mount_channel(&self) -> Result<Channel> {
        let host = &self.host;
        let Some(address) = self.mount else {
            return Err(Error::new(
                ErrorKind::Unsupported,
                text!(
                    "{host} does not say how to open its shares with version 3 of NFS, and does \
                     not let us in with version 4. A firewall may block port {port}",
                    port = portmap::PMAP_PORT
                ),
            ));
        };
        connect_to(host, address, &self.identity).await
    }

    async fn list(&self) -> Result<Vec<Vec<u8>>> {
        let channel = self.mount_channel().await?;
        let list: exports = channel.ask_mount(MOUNT_PROGRAM::MOUNTPROC3_EXPORT, &Void).await?;
        Ok(list.into_inner().into_iter().map(|share| share.ex_dir.0.to_vec()).collect())
    }

    /// Where to start: the folder with all of the shares in it, or the only one.
    pub fn home(&self) -> RemotePath {
        let known = self.known.lock().unwrap();
        let mut shares = known.keys();
        let Some(first) = shares.next() else { return "/".into() };
        let mut above = first.ancestry();
        for share in shares {
            above.retain(|folder| share.is_inside(folder));
        }
        above.pop().unwrap_or_else(|| "/".into())
    }

    /// The share that `path` is in. With shares in shares, that is the innermost.
    pub fn share_of(&self, path: &RemotePath) -> Option<RemotePath> {
        let known = self.known.lock().unwrap();
        path.ancestry().into_iter().rev().find(|folder| known.contains_key(folder))
    }

    pub fn is_share(&self, path: &RemotePath) -> bool {
        self.known.lock().unwrap().contains_key(path)
    }

    /// Whether there are shares further down.
    pub fn leads_to_shares(&self, path: &RemotePath) -> bool {
        let known = self.known.lock().unwrap();
        known.keys().any(|share| share != path && share.is_inside(path))
    }

    /// What is in a folder that only leads to shares.
    pub fn made_up_folder(&self, path: &RemotePath) -> Result<Vec<Entry>> {
        let known = self.known.lock().unwrap();
        let names: BTreeSet<_> = known.keys().filter_map(|share| share.name_below(path)).collect();
        if names.is_empty() {
            return Err(Error::new(
                ErrorKind::NotFound,
                text!(
                    "{host} does not list any shares. If you know the path of one, enter that as the \
                     folder",
                    host = self.host
                ),
            ));
        }
        let folder = |name: &[u8]| Entry {
            name: name.into(),
            metadata: Metadata::new(EntryKind::Directory),
        };
        Ok(names.into_iter().map(folder).collect())
    }

    /// Makes sure that whatever share `path` may be in is known. Servers do not have to list all.
    pub async fn reveal(&self, path: &RemotePath) -> Result<()> {
        if self.share_of(path).is_some() || self.leads_to_shares(path) {
            return Ok(());
        }
        let mut refusal = None;
        for folder in path.ancestry().into_iter().rev() {
            match self.open_share(&folder, folder.as_bytes()).await {
                Ok(root) => {
                    let share = Share { name: folder.as_bytes().into(), root: Some(root) };
                    self.known.lock().unwrap().insert(folder.clone(), share);
                    self.forget_folder(&folder);
                    return Ok(());
                }
                Err(error) if error.is_transient() => return Err(error),
                Err(error) if error.kind == ErrorKind::NotFound => {}
                // Linux says so about everything that it does not share.
                Err(error) if error.kind == ErrorKind::PermissionDenied && self.has_list => {}
                Err(error) => {
                    refusal.get_or_insert(error);
                }
            }
        }
        match refusal {
            Some(refusal) => Err(refusal),
            None if path.file_name().is_none() => Ok(()),
            None => Err(Error::new(
                ErrorKind::NotFound,
                text!("{path}: {host} does not share such a folder", host = self.host),
            )),
        }
    }

    pub async fn root(&self, share: &RemotePath) -> Result<Root> {
        let find = || {
            let known = self.known.lock().unwrap();
            known.get(share).map(|share| (share.name.clone(), share.root.clone()))
        };
        if let Some((_, Some(root))) = find() {
            return Ok(root);
        }
        // Several may need it at the same time.
        let _opening = self.opening.lock().await;
        let (name, root) = find().unwrap_or_else(|| (share.as_bytes().into(), None));
        if let Some(root) = root {
            return Ok(root);
        }
        let root = self.open_share(share, &name).await?;
        self.known.lock().unwrap().insert(share.clone(), Share { name, root: Some(root.clone()) });
        Ok(root)
    }

    async fn open_share(&self, path: &RemotePath, name: &[u8]) -> Result<Root> {
        let channel = self.mount_channel().await?;
        let name = dirpath::from_slice(name)
            .map_err(|_| Error::new(ErrorKind::InvalidInput, text!("{path}: too long")))?;
        let answer: mountres3 = channel.ask_mount(MOUNT_PROGRAM::MOUNTPROC3_MNT, &name).await?;
        let share = match answer {
            mountres3::Ok(share) => share,
            mountres3::Err(status) => return Err(self.refusal(path, status, &channel)),
        };
        let plain = [auth_flavor::AUTH_NULL as u32, auth_flavor::AUTH_UNIX as u32];
        if !share.auth_flavors.is_empty()
            && !share.auth_flavors.iter().any(|flavor| plain.contains(flavor))
        {
            return Err(Error::new(
                ErrorKind::Unsupported,
                text!("{path} needs a Kerberos login, which Starport does not yet support"),
            ));
        }
        let handle = nfs_fh3 { data: share.fhandle.0 };
        let limit = |limit: u32| limit.clamp(4096, LARGEST_CHUNK);
        let (largest_read, largest_write) =
            match self.channel().await?.ask(&nfs::FSINFO3args { fsroot: handle.clone() }).await {
                Ok(info) => (limit(info.rtmax), limit(info.wtmax)),
                Err(super::rpc::Refusal::Failed(error)) => return Err(error),
                // Every server can do that much.
                Err(super::rpc::Refusal::Status(_)) => (32 * 1024, 32 * 1024),
            };
        Ok(Root { handle, largest_read, largest_write })
    }

    fn refusal(&self, path: &RemotePath, status: mountstat3, channel: &Channel) -> Error {
        let host = &self.host;
        let (kind, reason) = match status {
            mountstat3::MNT3ERR_NOENT | mountstat3::MNT3ERR_NOTDIR => {
                (ErrorKind::NotFound, text!("{host} does not share such a folder"))
            }
            mountstat3::MNT3ERR_PERM | mountstat3::MNT3ERR_ACCES => {
                (ErrorKind::PermissionDenied, not_shared(host, channel.is_reserved))
            }
            status => (ErrorKind::Server, text!("{host} cannot open this share ({status})")),
        };
        Error::new(kind, format!("{path}: {reason}"))
    }

    pub fn folder(&self, path: &RemotePath) -> Option<nfs_fh3> {
        if self.is_share(path) {
            return None;
        }
        let folders = self.folders.lock().unwrap();
        folders.get(path).filter(|(_, since)| since.elapsed() < FRESH).map(|(at, _)| at.clone())
    }

    pub fn note_folder(&self, path: RemotePath, handle: nfs_fh3) {
        if self.is_share(&path) {
            return;
        }
        let mut folders = self.folders.lock().unwrap();
        if folders.len() >= MOST_FOLDERS {
            folders.clear();
        }
        folders.insert(path, (handle, Instant::now()));
    }

    /// Something else may be there now.
    pub fn forget_folder(&self, path: &RemotePath) {
        self.folders.lock().unwrap().retain(|folder, _| !folder.is_inside(path));
    }

    /// The server may have been restarted, and know none of what it told us.
    pub fn forget_all(&self) {
        self.folders.lock().unwrap().clear();
        self.known.lock().unwrap().values_mut().for_each(|share| share.root = None);
    }
}

/// Some servers leave out the slash at the beginning, or have one at the end.
fn place(name: &[u8]) -> RemotePath {
    RemotePath::new([b"/", name].concat()).normalized()
}

/// Why a server may refuse a device. `is_reserved` is about the port that we call from.
pub(super) fn not_shared(host: &str, is_reserved: bool) -> String {
    match is_reserved {
        true => text!(
            "{host} does not share this with your device. Check that the share allows its address"
        ),
        // This system reserves such ports for administrators.
        false => text!(
            "{host} does not share this with your device. Check that the share allows its address, \
             and that it accepts connections from ports above 1023 (“insecure” in the exports of a \
             Linux server)"
        ),
    }
}

/// Connects to the server, wherever it is, and also returns where that was.
pub(super) async fn reach(
    target: &NfsTarget,
    identity: &Identity,
) -> Result<(SocketAddr, Channel)> {
    let host = target.host.as_str();
    match connect(host, target.port.unwrap_or(NFS_PORT), identity).await {
        // It is nearly always there, but does not have to be.
        Err(error) if error.kind == ErrorKind::Unreachable && target.port.is_none() => {
            let port = async {
                let (_, ports) = connect(host, portmap::PMAP_PORT, identity).await?;
                match registered_port(&ports, nfs::PROGRAM, nfs::VERSION).await? {
                    None => registered_port(&ports, nfs::PROGRAM, 4).await,
                    port => Ok(port),
                }
            };
            match port.await {
                Ok(Some(port)) if port != NFS_PORT => connect(host, port, identity).await,
                _ => Err(error),
            }
        }
        result => result,
    }
}

pub(super) async fn connect_to(
    host: &str,
    address: SocketAddr,
    identity: &Identity,
) -> Result<Channel> {
    deadline(CONNECT, &text!("connecting to {host}"), async {
        Channel::open(address, identity).await.map_err(|e| crate::tcp::unreachable(host, e))
    })
    .await
}

/// Also returns which of the host's addresses it was.
async fn connect(host: &str, port: u16, identity: &Identity) -> Result<(SocketAddr, Channel)> {
    deadline(
        CONNECT,
        &text!("connecting to {host}"),
        crate::tcp::connect_with(host, port, |address| Channel::open(address, identity)),
    )
    .await
}

/// `None` if there is no such service.
async fn registered_port(ports: &Channel, program: u32, version: u32) -> Result<Option<u16>> {
    let question = mapping { prog: program, vers: version, prot: portmap::IPPROTO_TCP, port: 0 };
    let service = (portmap::PROGRAM, portmap::VERSION, PMAP_PROG::PMAPPROC_GETPORT as u32);
    let (port, _) = ports.call::<_, u32>(service, &question, LOOKUP).await?;
    Ok(u16::try_from(port).ok().filter(|port| *port != 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shares(names: &[&str]) -> Shares {
        let share = |name: &&str| {
            (place(name.as_bytes()), Share { name: name.as_bytes().into(), root: None })
        };
        let nowhere = SocketAddr::from(([127, 0, 0, 1], 1));
        Shares {
            host: "nas".into(),
            identity: Identity::parse(Some("1")).unwrap(),
            nfs: nowhere,
            mount: None,
            known: Mutex::new(names.iter().map(share).collect()),
            has_list: true,
            can_open: true,
            folders: Mutex::default(),
            opening: tokio::sync::Mutex::default(),
        }
    }

    #[test]
    fn starts_where_the_shares_are() {
        let home = |names: &[&str]| shares(names).home().to_string();
        assert_eq!(home(&[]), "/");
        assert_eq!(home(&["/"]), "/");
        assert_eq!(home(&["/srv/data/"]), "/srv/data");
        assert_eq!(home(&["/volume1/photo", "/volume1/music"]), "/volume1");
        assert_eq!(home(&["/volume1/photo", "/volume2/music"]), "/");
        assert_eq!(home(&["/srv", "/srv/data"]), "/srv");
        assert_eq!(home(&["data"]), "/data");
    }

    #[test]
    fn makes_up_what_leads_to_shares() {
        let shares = shares(&["/srv/a", "/srv/b/c", "/srv/b/c/d", "/home"]);
        let names = |path: &str| -> Vec<String> {
            let entries = shares.made_up_folder(&path.into()).unwrap();
            entries.iter().map(|entry| String::from_utf8_lossy(&entry.name).into()).collect()
        };
        assert_eq!(names("/"), ["home", "srv"]);
        assert_eq!(names("/srv"), ["a", "b"]);
        assert_eq!(names("/srv/b"), ["c"]);
        assert_eq!(shares.share_of(&"/srv/b/c/d/e".into()), Some("/srv/b/c/d".into()));
        assert_eq!(shares.share_of(&"/srv/b/c/x".into()), Some("/srv/b/c".into()));
        assert_eq!(shares.share_of(&"/srv/ab".into()), None);
        assert!(shares.leads_to_shares(&"/srv/b/c".into()));
        assert!(!shares.leads_to_shares(&"/srv/a".into()));
    }
}
