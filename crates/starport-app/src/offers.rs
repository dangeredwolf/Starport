//! Files on servers, as other apps see them while they are dragged out of a window.
//!
//! On a Mac, one can promise a file and is told where to put it once it is dropped. Linux has no
//! such thing that works everywhere: file managers want files that exist, and look at them as soon
//! as the pointer enters their window. So we make them exist, in a folder that is really a small
//! program (FUSE). Names and sizes are known from the listing. Only when somebody reads from a file
//! is it downloaded, as a transfer like any other.

use std::{
    collections::HashSet,
    ffi::{OsStr, OsString},
    fs, io,
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, FileExt, MetadataExt},
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
    time::{Duration, SystemTime},
};

use fuser::{
    BackgroundSession, Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags,
    Generation, INodeNo, LockOwner, MountOption, OpenFlags, ReplyAttr, ReplyData, ReplyDirectory,
    ReplyEmpty, ReplyEntry, ReplyOpen, Request,
};
use starport_core::{EntryKind, Error, ErrorKind, RemotePath, Result};
use tokio::sync::OnceCell;

use starport_client::detach;
use starport_drive::Watcher;
use starport_text::text;

use crate::{App, Connection, FileItem, WeakApp, lock};

/// How long the system may remember what we said.
const TTL: Duration = Duration::from_secs(60);
/// What was read is probably not needed again, but some apps open a file several times.
const KEEP: Duration = Duration::from_secs(20);

/// The folder with everything that was ever offered. Gone once this is dropped.
pub struct Offers {
    tree: Arc<Tree>,
    folder: PathBuf,
    /// Never `None`, except while being dropped.
    mount: Option<BackgroundSession>,
    _watcher: Option<Watcher>,
}

impl Drop for Offers {
    fn drop(&mut self) {
        self.mount = None;
        let _ = fs::remove_dir(self.folder.join("files"));
        let _ = fs::remove_dir(&self.folder);
        let _ = fs::remove_dir_all(&self.tree.content);
    }
}

struct Tree {
    app: WeakApp,
    /// Where downloads are put to be read from.
    content: PathBuf,
    owner: (u32, u32),
    /// The number of a node is one more than its index.
    nodes: Mutex<Vec<Arc<Node>>>,
}

struct Node {
    number: u64,
    parent: u64,
    name: OsString,
    source: Option<Source>,
    /// By name, once it is known what is in a folder.
    children: OnceCell<Vec<Arc<Node>>>,
    readers: AtomicUsize,
    content: tokio::sync::Mutex<Option<Arc<fs::File>>>,
}

/// What a node stands for. Only the root and the folder around each offer stand for nothing.
struct Source {
    offer: Arc<Offer>,
    path: RemotePath,
    item: FileItem,
    /// Filled on first access when a dragged item is a symlink, so it gets its target's kind and
    /// size without blocking drag start.
    resolved: OnceCell<Option<FileItem>>,
}

impl Source {
    fn new(offer: Arc<Offer>, path: RemotePath, item: FileItem) -> Self {
        Self { offer, path, item, resolved: OnceCell::new() }
    }

    async fn resolve(&self) -> Result<Option<FileItem>> {
        if self.item.kind != EntryKind::Symlink {
            return Ok(Some(self.item.clone()));
        }
        self.resolved
            .get_or_try_init(|| async {
                let client = self.offer.connection.client();
                let target = client.note(client.session().follow(&self.path).await)?;
                if !matches!(target.kind, EntryKind::File | EntryKind::Directory) {
                    return Ok(None);
                }
                let mut item = self.item.clone();
                item.kind = target.kind;
                item.size = target.size;
                item.modified = target.modified;
                Ok(Some(item))
            })
            .await
            .cloned()
    }
}

enum Resolved {
    /// A virtual folder of ours (the root or the wrapper around one drag).
    Virtual,
    Item(FileItem),
    /// A link to something we cannot offer, such as a pipe or device.
    Skip,
}

struct Offer {
    connection: Arc<Connection>,
    /// Starts with the first file that is read.
    transfer: Mutex<Option<u64>>,
}

impl App {
    /// Paths by which other apps can read files on a server, for as long as we are running.
    pub fn offer(
        &self,
        files: Vec<(RemotePath, FileItem)>,
        connection: &Arc<Connection>,
    ) -> io::Result<Vec<PathBuf>> {
        let mut offers = lock(&self.0.offers);
        let offers = match &mut *offers {
            Some(offers) => offers,
            None => offers.insert(Offers::mount(self.downgrade())?),
        };
        Ok(offers.add(files, connection))
    }

    /// Before quitting. What is still being copied by other apps fails.
    pub fn withdraw_offers(&self) {
        let offers = lock(&self.0.offers).take();
        drop(offers);
    }
}

impl Offers {
    fn mount(app: WeakApp) -> io::Result<Self> {
        let gone = || io::Error::other(text!("the app is gone"));
        let own = app.get().ok_or_else(gone)?.0.folder.clone();
        // Not for other users to see, and usually gone after logging out.
        let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
        let base = match runtime.filter(|folder| is_ours_alone(folder)) {
            Some(runtime) => runtime.join("starport"),
            // Never a folder for everyone, such as `/tmp`, where others could have made it first.
            None => own.join("Offered"),
        };
        let mut private = fs::DirBuilder::new();
        private.recursive(true).mode(0o700);
        private.create(&base)?;
        for folder in leftovers(&base) {
            let files = folder.join("files");
            let _ = std::process::Command::new("fusermount3").arg("-uz").arg(&files).output();
            // Fails if there is anything in it, as then we were wrong about it.
            let _ = fs::remove_dir(files);
            let _ = fs::remove_dir(folder);
        }
        let folder = base.join(std::process::id().to_string());
        // Downloads can be large, and the folder above is usually kept in memory.
        let content = own.join("Dragged");
        for folder in leftovers(&content) {
            let _ = fs::remove_dir_all(folder);
        }
        let content = content.join(std::process::id().to_string());
        let files = folder.join("files");
        private.create(&files)?;
        private.create(&content)?;
        let owner = fs::metadata(&folder).map(|metadata| (metadata.uid(), metadata.gid()))?;

        let root = Node::new(1, 1, "", None);
        let tree = Arc::new(Tree { app, content, owner, nodes: Mutex::new(vec![Arc::new(root)]) });
        let mut config = Config::default();
        config.mount_options = vec![
            MountOption::RO,
            MountOption::NoDev,
            MountOption::NoSuid,
            MountOption::NoExec,
            MountOption::FSName("starport".into()),
        ];
        let mount = fuser::spawn_mount(Mounted(tree.clone()), &files, &config)?;
        let watcher = Watcher::new(&files);
        Ok(Self { tree, folder, mount: Some(mount), _watcher: watcher })
    }

    fn add(
        &self,
        files: Vec<(RemotePath, FileItem)>,
        connection: &Arc<Connection>,
    ) -> Vec<PathBuf> {
        let offer = Arc::new(Offer { connection: connection.clone(), transfer: Mutex::default() });
        let around = self.tree.insert(1, |number| number.to_string().into(), None);
        let mut taken = HashSet::new();
        let children: Vec<_> = files
            .into_iter()
            .filter(|(_, item)| item.kind != EntryKind::Other)
            .map(|(path, item)| {
                let name = unique_name(&item, &mut taken);
                let source = Source::new(offer.clone(), path, item);
                self.tree.insert(around.number, |_| name, Some(source))
            })
            .collect();
        let folder = self.folder.join("files").join(&around.name);
        let paths = children.iter().map(|child| folder.join(&child.name)).collect();
        let _ = around.children.set(children);
        paths
    }
}

/// A selection can span several folders. Only the offered name changes, never
/// the path used to read the original. S3 can also have duplicate names within a folder.
fn unique_name(item: &FileItem, taken: &mut HashSet<OsString>) -> OsString {
    let raw = &item.raw_name;
    let dot = raw.iter().rposition(|b| *b == b'.').filter(|at| *at > 0 && !item.is_folder());
    let (stem, extension) = raw.split_at(dot.unwrap_or(raw.len()));
    let mut name = OsStr::from_bytes(raw).to_owned();
    let mut number = 1;
    while !taken.insert(name.clone()) {
        number += 1;
        let suffix = format!(" {number}");
        // Keep the component within the Linux filename limit.
        let room = 255 - suffix.len();
        let extension = &extension[..extension.len().min(room)];
        name = OsStr::from_bytes(&stem[..stem.len().min(room - extension.len())]).to_owned();
        name.push(suffix);
        name.push(OsStr::from_bytes(extension));
    }
    name
}

/// Whether nobody else can put anything into a folder, or replace what we put there.
fn is_ours_alone(folder: &Path) -> bool {
    let user = rustix::process::geteuid().as_raw();
    // A link could be made to lead somewhere else later, so it does not count as a folder.
    folder.is_absolute()
        && fs::symlink_metadata(folder).is_ok_and(|metadata| {
            metadata.is_dir() && metadata.uid() == user && metadata.mode() & 0o022 == 0
        })
}

/// Folders are named after the process that made them. These are from when one crashed.
fn leftovers(base: &Path) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(base).into_iter().flatten().flatten().map(|entry| entry.path()).filter(|path| {
        let process = path.file_name().and_then(OsStr::to_str).and_then(|name| name.parse().ok());
        process.is_some_and(|process: u32| !Path::new("/proc").join(process.to_string()).exists())
    })
}

impl Node {
    fn new(number: u64, parent: u64, name: impl Into<OsString>, source: Option<Source>) -> Self {
        Self {
            number,
            parent,
            name: name.into(),
            source,
            children: OnceCell::new(),
            readers: AtomicUsize::new(0),
            content: tokio::sync::Mutex::default(),
        }
    }

    fn known(&self) -> Option<Resolved> {
        let Some(source) = &self.source else { return Some(Resolved::Virtual) };
        if source.item.kind != EntryKind::Symlink {
            return Some(Resolved::Item(source.item.clone()));
        }
        source.resolved.get().map(|item| match item {
            Some(item) => Resolved::Item(item.clone()),
            None => Resolved::Skip,
        })
    }

    async fn resolve(&self) -> Result<Resolved> {
        let Some(source) = &self.source else { return Ok(Resolved::Virtual) };
        Ok(match source.resolve().await? {
            Some(item) => Resolved::Item(item),
            None => Resolved::Skip,
        })
    }
}

impl Tree {
    fn node(&self, number: INodeNo) -> Option<Arc<Node>> {
        let index = usize::try_from(number.0.checked_sub(1)?).ok()?;
        lock(&self.nodes).get(index).cloned()
    }

    fn insert(
        &self,
        parent: u64,
        name: impl FnOnce(u64) -> OsString,
        source: Option<Source>,
    ) -> Arc<Node> {
        let mut nodes = lock(&self.nodes);
        let number = nodes.len() as u64 + 1;
        let node = Arc::new(Node::new(number, parent, name(number), source));
        nodes.push(node.clone());
        node
    }

    fn attributes(&self, node: &Node, item: Option<&FileItem>) -> FileAttr {
        let is_folder = item.is_none_or(FileItem::is_folder);
        let size = item.filter(|_| !is_folder).and_then(|item| item.size).unwrap_or(0);
        let modified = item.and_then(|item| item.modified).unwrap_or(SystemTime::UNIX_EPOCH);
        FileAttr {
            ino: INodeNo(node.number),
            size,
            blocks: size.div_ceil(512),
            atime: modified,
            mtime: modified,
            ctime: modified,
            crtime: modified,
            kind: if is_folder { FileType::Directory } else { FileType::RegularFile },
            // Copies get these as well, so they are what new files have, and not what is true here.
            perm: if is_folder { 0o755 } else { 0o644 },
            nlink: 1,
            uid: self.owner.0,
            gid: self.owner.1,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    async fn children(&self, node: &Node) -> Result<Vec<Arc<Node>>> {
        let children = node.children.get_or_try_init(|| async {
            // Folders of ours have been filled already, except for the root.
            let Some(source) = &node.source else { return Ok(Vec::new()) };
            let connection = &source.offer.connection;
            let items = connection.clone().contents(source.path.clone(), false).await?;
            let mut children = Vec::new();
            let mut taken = HashSet::new();
            for item in items.iter() {
                let path = source.path.join(&item.raw_name);
                let mut item = item.clone();
                if item.kind == EntryKind::Symlink {
                    let client = connection.client();
                    match client.note(client.session().follow(&path).await) {
                        // It may lead back here, and then there would be no end to it.
                        Ok(target) if target.kind == EntryKind::File => {
                            item.kind = target.kind;
                            item.size = target.size;
                            item.modified = target.modified;
                        }
                        // What is in the folder is remembered, so nothing may be missing by accident.
                        Err(error) if error.is_transient() => return Err(error),
                        _ => continue,
                    }
                }
                if item.kind == EntryKind::Other {
                    continue;
                }
                let name = unique_name(&item, &mut taken);
                let source = Source::new(source.offer.clone(), path, item);
                children.push(self.insert(node.number, |_| name, Some(source)));
            }
            Ok::<_, Error>(children)
        });
        if node.number == 1 {
            let nodes = lock(&self.nodes);
            return Ok(nodes.iter().skip(1).filter(|other| other.parent == 1).cloned().collect());
        }
        children.await.cloned()
    }

    /// The content of a file, which is downloaded if it is not here.
    async fn content(&self, node: &Node) -> Result<Arc<fs::File>> {
        let mut content = node.content.lock().await;
        if let Some(content) = &*content {
            return Ok(content.clone());
        }
        let gone = || Error::new(ErrorKind::NotFound, text!("no longer offered"));
        let source = node.source.as_ref().ok_or_else(gone)?;
        let item = source.resolve().await?.ok_or_else(gone)?;
        if item.is_folder() {
            return Err(Error::new(ErrorKind::InvalidInput, text!("is a folder")));
        }
        let app = self.app.get().ok_or_else(gone)?;
        let target = self.content.join(node.number.to_string());
        let download = app.download_offered(
            &source.offer.transfer,
            &source.offer.connection,
            source.path.clone(),
            &item,
            target.clone(),
        );
        download.end().await?;
        let cannot_read = |error| Error::new(ErrorKind::LocalIo, text!("cannot read: {error}"));
        let file = Arc::new(fs::File::open(&target).map_err(cannot_read)?);
        // Takes up space for as long as it is open, and not a moment longer, whatever happens.
        let _ = fs::remove_file(&target);
        *content = Some(file.clone());
        Ok(file)
    }
}

/// Answers the system. Nothing may block here, as there is only one thread for all requests.
struct Mounted(Arc<Tree>);

fn reason(error: &Error) -> Errno {
    match error.kind {
        ErrorKind::NotFound => Errno::ENOENT,
        ErrorKind::PermissionDenied => Errno::EACCES,
        ErrorKind::Cancelled => Errno::ECANCELED,
        _ => Errno::EIO,
    }
}

impl Filesystem for Mounted {
    fn lookup(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let Some(node) = self.0.node(parent) else { return reply.error(Errno::ENOENT) };
        let (tree, name) = (self.0.clone(), name.to_owned());
        detach(async move {
            match tree.children(&node).await {
                Ok(children) => match children.iter().find(|child| child.name == name) {
                    Some(child) => match child.resolve().await {
                        Ok(Resolved::Virtual) => {
                            reply.entry(&TTL, &tree.attributes(child, None), Generation(0))
                        }
                        Ok(Resolved::Item(item)) => {
                            reply.entry(&TTL, &tree.attributes(child, Some(&item)), Generation(0))
                        }
                        Ok(Resolved::Skip) => reply.error(Errno::ENOENT),
                        Err(error) => reply.error(reason(&error)),
                    },
                    None => reply.error(Errno::ENOENT),
                },
                Err(error) => reply.error(reason(&error)),
            }
        });
    }

    fn getattr(&self, _: &Request, number: INodeNo, _: Option<FileHandle>, reply: ReplyAttr) {
        let Some(node) = self.0.node(number) else { return reply.error(Errno::ENOENT) };
        if let Some(known) = node.known() {
            return match known {
                Resolved::Virtual => reply.attr(&TTL, &self.0.attributes(&node, None)),
                Resolved::Item(item) => reply.attr(&TTL, &self.0.attributes(&node, Some(&item))),
                Resolved::Skip => reply.error(Errno::ENOENT),
            };
        }
        let tree = self.0.clone();
        detach(async move {
            match node.resolve().await {
                Ok(Resolved::Virtual) => reply.attr(&TTL, &tree.attributes(&node, None)),
                Ok(Resolved::Item(item)) => reply.attr(&TTL, &tree.attributes(&node, Some(&item))),
                Ok(Resolved::Skip) => reply.error(Errno::ENOENT),
                Err(error) => reply.error(reason(&error)),
            }
        });
    }

    fn readdir(
        &self,
        _: &Request,
        number: INodeNo,
        _: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let Some(node) = self.0.node(number) else { return reply.error(Errno::ENOENT) };
        let tree = self.0.clone();
        detach(async move {
            let children = match tree.children(&node).await {
                Ok(children) => children,
                Err(error) => return reply.error(reason(&error)),
            };
            let own = [(node.number, OsStr::new(".")), (node.parent, OsStr::new(".."))]
                .map(|(number, name)| (number, FileType::Directory, name));
            let mut others = Vec::with_capacity(children.len());
            for child in &children {
                let kind = match child.resolve().await {
                    Ok(Resolved::Virtual) => FileType::Directory,
                    Ok(Resolved::Item(item)) if item.is_folder() => FileType::Directory,
                    Ok(Resolved::Item(_)) => FileType::RegularFile,
                    Err(error) if error.is_transient() => return reply.error(reason(&error)),
                    Ok(Resolved::Skip) | Err(_) => continue,
                };
                others.push((child.number, kind, child.name.as_os_str()));
            }
            for (at, (number, kind, name)) in
                own.into_iter().chain(others).enumerate().skip(offset as usize)
            {
                if reply.add(INodeNo(number), at as u64 + 1, kind, name) {
                    break;
                }
            }
            reply.ok();
        });
    }

    fn open(&self, _: &Request, number: INodeNo, _: OpenFlags, _: bool, reply: ReplyOpen) {
        let Some(node) = self.0.node(number) else { return reply.error(Errno::ENOENT) };
        node.readers.fetch_add(1, SeqCst);
        // The size may be unknown or have changed, so the system must not rely on what we said.
        reply.opened(FileHandle(0), FopenFlags::FOPEN_DIRECT_IO);
    }

    fn read(
        &self,
        _: &Request,
        number: INodeNo,
        _: FileHandle,
        offset: u64,
        size: u32,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let Some(node) = self.0.node(number) else { return reply.error(Errno::ENOENT) };
        let tree = self.0.clone();
        detach(async move {
            let file = match tree.content(&node).await {
                Ok(file) => file,
                Err(error) => {
                    tracing::debug!(%error, "cannot provide a dragged file");
                    return reply.error(reason(&error));
                }
            };
            let read = tokio::task::spawn_blocking(move || {
                let mut data = vec![0; size as usize];
                let mut filled = 0;
                while filled < data.len() {
                    match file.read_at(&mut data[filled..], offset + filled as u64)? {
                        0 => break,
                        read => filled += read,
                    }
                }
                data.truncate(filled);
                io::Result::Ok(data)
            });
            match read.await {
                Ok(Ok(data)) => reply.data(&data),
                _ => reply.error(Errno::EIO),
            }
        });
    }

    fn release(
        &self,
        _: &Request,
        number: INodeNo,
        _: FileHandle,
        _: OpenFlags,
        _: Option<LockOwner>,
        _: bool,
        reply: ReplyEmpty,
    ) {
        reply.ok();
        let Some(node) = self.0.node(number) else { return };
        if node.readers.fetch_sub(1, SeqCst) == 1 {
            detach(async move {
                tokio::time::sleep(KEEP).await;
                let mut content = node.content.lock().await;
                if node.readers.load(SeqCst) == 0 {
                    *content = None;
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;

    #[test]
    fn trusts_only_folders_of_our_own() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("runtime");
        assert!(!is_ours_alone(&folder), "does not exist");
        fs::create_dir(&folder).unwrap();
        for (mode, expected) in [(0o700, true), (0o755, true), (0o770, false), (0o1777, false)] {
            fs::set_permissions(&folder, fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(is_ours_alone(&folder), expected, "{mode:o}");
        }
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).unwrap();
        let link = root.path().join("link");
        symlink(&folder, &link).unwrap();
        assert!(!is_ours_alone(&link));
        assert!(!is_ours_alone(Path::new("")));
        assert!(!is_ours_alone(Path::new("/tmp")));
        // Belongs to root, or to nobody in a container, and only its owner can write to it.
        if !rustix::process::geteuid().is_root() {
            assert!(!is_ours_alone(Path::new("/usr")));
        }
    }
}
