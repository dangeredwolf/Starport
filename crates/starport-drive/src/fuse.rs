//! What Linux asks about a drive, by way of FUSE.
//!
//! Only administrators may mount NFS there, which is what Macs get. But everybody may mount a file system
//! that is a program of their own. Unlike NFS, the system waits for as long as it takes, and says when
//! files are opened and closed.

use std::{
    ffi::OsStr,
    os::unix::ffi::OsStrExt,
    sync::Arc,
    time::{Duration, SystemTime},
};

use fuser::{
    Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo, InitFlags,
    KernelConfig, LockOwner, Mode, OpenAccMode, OpenFlags, Owner, RenameFlags, ReplyAttr,
    ReplyCreate, ReplyData, ReplyDirectory, ReplyDirectoryPlus, ReplyEmpty, ReplyEntry, ReplyOpen,
    ReplyStatfs, ReplyWrite, Request, SecurityContext, SetAttr, TimeOrNow, WriteFlags,
};
use starport_client::detach;
use starport_core::Space;
use tokio::time::Instant;

use crate::{
    lock,
    nodes::{Kind, NodeId, ROOT},
    steps::{DEADLINE, PATIENCE},
    volume::{Answer, Attributes, Changes, Creation, Entry, Status, Volume},
};

/// How long the system may rely on what we said. It asks often, but we know most of it.
const TTL: Duration = Duration::from_secs(1);
/// How long to wait before asking again for what did not work out.
const PAUSE: Duration = Duration::from_millis(250);
/// How much is written at once.
const CHUNK: u32 = 1024 * 1024;
/// How many questions there may be that nobody is waiting for, such as for what comes next in a file.
const AHEAD: u16 = 64;

/// For whoever opens a file to change it.
const WRITER: FileHandle = FileHandle(1);
const READER: FileHandle = FileHandle(0);

/// The drive as the system sees it.
pub struct Mounted {
    pub files: Arc<Files>,
    /// Called once it is not there any more, whoever put it away.
    pub on_end: Box<dyn Fn() + Send + Sync>,
}

pub struct Files {
    volume: Arc<Volume>,
}

impl Files {
    pub fn new(volume: Arc<Volume>) -> Arc<Self> {
        Arc::new(Self { volume })
    }

    /// Asks until there is an answer. The connection may have to come back for that, or a file to arrive.
    async fn ask<T, W: Future<Output = Answer<T>>>(&self, question: impl Fn() -> W) -> Answer<T> {
        let work = async {
            loop {
                let started = Instant::now();
                match DEADLINE.scope(started + PATIENCE, question()).await {
                    Err(Status::Later) => tokio::time::sleep_until(started + PAUSE).await,
                    answer => return answer,
                }
            }
        };
        self.volume.closing.run_until_cancelled(work).await.unwrap_or(Err(Status::Io))
    }

    async fn attributes(&self, id: NodeId) -> Answer<FileAttr> {
        let attributes = self.ask(|| self.volume.attributes(id)).await?;
        Ok(self.describe(&attributes))
    }

    async fn created(&self, result: Answer<NodeId>, reply: ReplyEntry) {
        let result = match result {
            Ok(id) => self.attributes(id).await,
            Err(status) => Err(status),
        };
        match result {
            Ok(attributes) => reply.entry(&TTL, &attributes, NEVER_REUSED),
            Err(status) => reply.error(reason(status)),
        }
    }

    fn describe(&self, attributes: &Attributes) -> FileAttr {
        let (seconds, nanos) = attributes.time();
        let time = SystemTime::UNIX_EPOCH + Duration::new(seconds, nanos);
        let (uid, gid) = self.volume.options.owner;
        FileAttr {
            ino: number(attributes.id),
            size: attributes.size,
            blocks: attributes.size.div_ceil(512),
            atime: time,
            mtime: time,
            ctime: time,
            crtime: time,
            kind: kind(attributes.kind),
            perm: attributes.mode as u16,
            nlink: if attributes.kind == Kind::Folder {
                2
            } else if self.volume.is_detached(attributes.id) {
                0
            } else {
                1
            },
            uid,
            gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    async fn find(&self, folder: NodeId, name: &[u8]) -> Answer<FileAttr> {
        let id = self.ask(|| self.volume.lookup(folder, name)).await?;
        self.attributes(id).await
    }

    /// The parts of a listing from `after` on. Numbers of files are above those of `.` and `..`.
    async fn list(&self, folder: NodeId, after: u64) -> Answer<(Vec<(NodeId, &str)>, Vec<Entry>)> {
        let first = if after <= 2 { 0 } else { after };
        let entries = self.ask(|| self.volume.entries(folder, first)).await?;
        let above = lock(&self.volume.state).nodes.parent(folder).unwrap_or(folder);
        let own = [(folder, "."), (above, "..")];
        Ok((own.into_iter().skip(after.min(2) as usize).collect(), entries))
    }

    async fn read(&self, id: NodeId, mut offset: u64, count: u32) -> Answer<Vec<u8>> {
        let end = offset.saturating_add(count.into());
        let mut result = Vec::new();
        // Less than what was asked for would mean that this is all there is.
        while offset < end {
            let (data, is_end) = self.ask(|| self.volume.read(id, offset, end - offset)).await?;
            offset += data.len() as u64;
            if result.is_empty() {
                result = data;
            } else {
                result.extend_from_slice(&data);
            }
            if is_end {
                break;
            }
        }
        Ok(result)
    }

    async fn write(&self, id: NodeId, offset: u64, data: &[u8]) -> Answer<()> {
        if offset.checked_add(data.len() as u64).is_none_or(|end| end > i64::MAX as u64) {
            return Err(Status::TooLarge);
        }
        self.ask(|| self.volume.write(id, offset, data, false)).await
    }

    async fn create(
        &self,
        folder: NodeId,
        name: &[u8],
        mode: u32,
        flags: OpenFlags,
    ) -> Answer<FileAttr> {
        let how = Creation::New(Changes { mode: Some(mode), ..Changes::default() });
        let id = match self.ask(|| self.volume.create(folder, name, how)).await {
            // The system thought that there was none. It is fine with this one, unless told otherwise.
            Err(Status::Exists) if flags.0 & EXCLUSIVE == 0 => {
                let id = self.ask(|| self.volume.lookup(folder, name)).await?;
                if flags.0 & TRUNCATE != 0 {
                    let changes = Changes { size: Some(0), ..Changes::default() };
                    self.ask(|| self.volume.change(id, changes)).await?;
                }
                id
            }
            result => result?,
        };
        self.volume.opened(id);
        let result = self.attributes(id).await;
        if result.is_err() && self.volume.closed(id) {
            self.discard(id).await;
        }
        result
    }

    async fn rename(
        &self,
        from: (NodeId, &[u8]),
        to: (NodeId, &[u8]),
        flags: RenameFlags,
    ) -> Answer<()> {
        if flags.contains(RenameFlags::RENAME_NOREPLACE) {
            match self.ask(|| self.volume.lookup(to.0, to.1)).await {
                Ok(_) => return Err(Status::Exists),
                Err(Status::NotFound) => {}
                Err(status) => return Err(status),
            }
        }
        if !(flags - RenameFlags::RENAME_NOREPLACE).is_empty() {
            return Err(Status::Invalid);
        }
        self.ask(|| self.volume.rename(from, to)).await
    }

    async fn discard(&self, id: NodeId) {
        if let Err(status) = self.ask(|| self.volume.discard_detached(id)).await {
            tracing::warn!(?status, "a deleted file stays on the server by another name");
        }
    }

    /// Deletes what was only there for those who had it open, once they cannot use it any more.
    pub async fn tidy(&self) {
        for id in self.volume.take_detached() {
            self.discard(id).await;
        }
    }
}

// The same on everything that Linux runs on.
const EXCLUSIVE: i32 = 0o200;
const TRUNCATE: i32 = 0o1000;

/// The system insists on 1 for the top folder.
fn number(id: NodeId) -> INodeNo {
    INodeNo(if id == ROOT { 1 } else { id })
}

fn node(number: INodeNo) -> NodeId {
    if number.0 == 1 { ROOT } else { number.0 }
}

fn kind(kind: Kind) -> FileType {
    match kind {
        Kind::File => FileType::RegularFile,
        Kind::Folder => FileType::Directory,
        Kind::Link => FileType::Symlink,
    }
}

fn reason(status: Status) -> Errno {
    match status {
        Status::NotFound => Errno::ENOENT,
        Status::Io => Errno::EIO,
        Status::Refused => Errno::EACCES,
        Status::Exists => Errno::EEXIST,
        Status::NotAFolder => Errno::ENOTDIR,
        Status::IsAFolder => Errno::EISDIR,
        Status::Invalid | Status::TooSmall => Errno::EINVAL,
        Status::TooLarge => Errno::EFBIG,
        Status::Full => Errno::ENOSPC,
        Status::NotEmpty => Errno::ENOTEMPTY,
        Status::Stale => Errno::ESTALE,
        Status::Unsupported => Errno::EOPNOTSUPP,
        Status::Later => Errno::EAGAIN,
        Status::Elsewhere => Errno::EXDEV,
    }
}

fn time(time: TimeOrNow) -> SystemTime {
    match time {
        TimeOrNow::SpecificTime(time) => time,
        TimeOrNow::Now => SystemTime::now(),
    }
}

const NEVER_REUSED: Generation = Generation(0);

/// Nothing may take long here, as the system asks everything in the same thread.
impl Filesystem for Mounted {
    fn init(&mut self, _: &Request, config: &mut KernelConfig) -> std::io::Result<()> {
        for wanted in [
            // Files may be different the next time that somebody looks.
            InitFlags::FUSE_AUTO_INVAL_DATA,
            // A listing says everything about what is in it.
            InitFlags::FUSE_DO_READDIRPLUS,
            InitFlags::FUSE_READDIRPLUS_AUTO,
            InitFlags::FUSE_PARALLEL_DIROPS,
        ] {
            // Older systems do without.
            let _ = config.add_capabilities(wanted);
        }
        let _ = config.set_max_write(CHUNK);
        let _ = config.set_max_readahead(CHUNK);
        let _ = config.set_max_background(AHEAD);
        Ok(())
    }

    fn destroy(&self) {
        (self.on_end)();
    }

    fn lookup(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let (files, name) = (self.files.clone(), name.to_owned());
        detach(async move {
            match files.find(node(parent), name.as_bytes()).await {
                Ok(found) => reply.entry(&TTL, &found, NEVER_REUSED),
                Err(status) => reply.error(reason(status)),
            }
        });
    }

    fn getattr(&self, _: &Request, number: INodeNo, _: Option<FileHandle>, reply: ReplyAttr) {
        let files = self.files.clone();
        detach(async move {
            match files.attributes(node(number)).await {
                Ok(attributes) => reply.attr(&TTL, &attributes),
                Err(status) => reply.error(reason(status)),
            }
        });
    }

    fn setattr(
        &self,
        _: &Request,
        number: INodeNo,
        wanted: SetAttr,
        _: Option<FileHandle>,
        _: bool,
        reply: ReplyAttr,
    ) {
        let (files, id) = (self.files.clone(), node(number));
        // Everything belongs to whoever uses the drive.
        let changes = Changes {
            mode: wanted.mode.map(|mode| mode.bits().into()),
            size: wanted.size,
            modified: wanted.mtime.map(time),
        };
        detach(async move {
            let result = match files.ask(|| files.volume.change(id, changes)).await {
                Ok(()) => files.attributes(id).await,
                Err(status) => Err(status),
            };
            match result {
                Ok(attributes) => reply.attr(&TTL, &attributes),
                Err(status) => reply.error(reason(status)),
            }
        });
    }

    fn readlink(&self, _: &Request, number: INodeNo, reply: ReplyData) {
        let files = self.files.clone();
        detach(async move {
            match files.ask(|| files.volume.target(node(number))).await {
                Ok(target) => reply.data(&target),
                Err(status) => reply.error(reason(status)),
            }
        });
    }

    fn symlink(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        target: &std::path::Path,
        _: Owner,
        _: &[SecurityContext<'_>],
        reply: ReplyEntry,
    ) {
        let (files, name, target) = (self.files.clone(), name.to_owned(), target.to_owned());
        detach(async move {
            let make = || {
                files.volume.symlink(node(parent), name.as_bytes(), target.as_os_str().as_bytes())
            };
            files.created(files.ask(make).await, reply).await;
        });
    }

    fn mkdir(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: Mode,
        _: Mode,
        _: Owner,
        _: &[SecurityContext<'_>],
        reply: ReplyEntry,
    ) {
        let (files, name, mode) = (self.files.clone(), name.to_owned(), mode.bits().into());
        detach(async move {
            let make = || files.volume.make_folder(node(parent), name.as_bytes(), Some(mode));
            files.created(files.ask(make).await, reply).await;
        });
    }

    fn mknod(
        &self,
        _: &Request,
        _: INodeNo,
        _: &OsStr,
        _: FileType,
        _: Mode,
        _: Mode,
        _: u32,
        _: Owner,
        _: &[SecurityContext<'_>],
        reply: ReplyEntry,
    ) {
        reply.error(Errno::EPERM);
    }

    fn unlink(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let (files, name) = (self.files.clone(), name.to_owned());
        detach(async move {
            let remove = || files.volume.remove(node(parent), name.as_bytes(), false);
            done(files.ask(remove).await, reply);
        });
    }

    fn rmdir(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let (files, name) = (self.files.clone(), name.to_owned());
        detach(async move {
            let remove = || files.volume.remove(node(parent), name.as_bytes(), true);
            done(files.ask(remove).await, reply);
        });
    }

    fn rename(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        new_parent: INodeNo,
        new_name: &OsStr,
        flags: RenameFlags,
        _: Option<Owner>,
        reply: ReplyEmpty,
    ) {
        let (files, from, to) = (self.files.clone(), name.to_owned(), new_name.to_owned());
        detach(async move {
            let (from, to) = ((node(parent), from.as_bytes()), (node(new_parent), to.as_bytes()));
            done(files.rename(from, to, flags).await, reply);
        });
    }

    fn open(&self, _: &Request, number: INodeNo, flags: OpenFlags, _: bool, reply: ReplyOpen) {
        // Before anybody can delete it.
        self.files.volume.opened(node(number));
        let is_reader = flags.acc_mode() == OpenAccMode::O_RDONLY;
        reply.opened(if is_reader { READER } else { WRITER }, FopenFlags::empty());
    }

    fn create(
        &self,
        _: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: Mode,
        _: Mode,
        flags: OpenFlags,
        _: bool,
        _: Owner,
        _: &[SecurityContext<'_>],
        reply: ReplyCreate,
    ) {
        let (files, name) = (self.files.clone(), name.to_owned());
        detach(async move {
            let mode = mode.bits().into();
            match files.create(node(parent), name.as_bytes(), mode, flags).await {
                Ok(attributes) => {
                    reply.created(&TTL, &attributes, NEVER_REUSED, WRITER, FopenFlags::empty());
                }
                Err(status) => reply.error(reason(status)),
            }
        });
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
        let files = self.files.clone();
        detach(async move {
            match files.read(node(number), offset, size).await {
                Ok(data) => reply.data(&data),
                Err(status) => reply.error(reason(status)),
            }
        });
    }

    fn write(
        &self,
        _: &Request,
        number: INodeNo,
        _: FileHandle,
        offset: u64,
        data: &[u8],
        _: WriteFlags,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let (files, data) = (self.files.clone(), data.to_owned());
        detach(async move {
            match files.write(node(number), offset, &data).await {
                Ok(()) => reply.written(data.len() as u32),
                Err(status) => reply.error(reason(status)),
            }
        });
    }

    /// Somebody has closed it, although others may still have it open.
    fn flush(
        &self,
        _: &Request,
        number: INodeNo,
        handle: FileHandle,
        _: LockOwner,
        reply: ReplyEmpty,
    ) {
        if handle != WRITER {
            // Whoever is writing to it is not done because of that.
            return reply.ok();
        }
        let files = self.files.clone();
        detach(async move { done(files.volume.commit(node(number)).await, reply) });
    }

    fn fsync(&self, _: &Request, number: INodeNo, _: FileHandle, _: bool, reply: ReplyEmpty) {
        let files = self.files.clone();
        detach(async move { done(files.volume.commit(node(number)).await, reply) });
    }

    /// Nobody uses it any more by way of this handle.
    fn release(
        &self,
        _: &Request,
        number: INodeNo,
        handle: FileHandle,
        _: OpenFlags,
        _: Option<LockOwner>,
        _: bool,
        reply: ReplyEmpty,
    ) {
        reply.ok();
        let (files, id) = (self.files.clone(), node(number));
        let is_detached = files.volume.closed(id);
        if !is_detached && handle != WRITER {
            return;
        }
        detach(async move {
            let result = match is_detached {
                true => files.ask(|| files.volume.discard_detached(id)).await,
                // Apps that have a file in their memory can change it after closing it.
                false => files.volume.commit(id).await,
            };
            if let Err(status) = result
                && status != Status::Stale
            {
                tracing::warn!(?status, "cannot finish what was done to a file");
            }
        });
    }

    fn readdir(
        &self,
        _: &Request,
        folder: INodeNo,
        _: FileHandle,
        after: u64,
        mut reply: ReplyDirectory,
    ) {
        let files = self.files.clone();
        detach(async move {
            let (own, entries) = match files.list(node(folder), after).await {
                Ok(listing) => listing,
                Err(status) => return reply.error(reason(status)),
            };
            for (id, name) in own {
                let place = name.len() as u64;
                if reply.add(number(id), place, FileType::Directory, name) {
                    return reply.ok();
                }
            }
            for entry in entries {
                if reply.add(number(entry.id), entry.id, kind(entry.kind), name(&entry)) {
                    break;
                }
            }
            reply.ok();
        });
    }

    fn readdirplus(
        &self,
        _: &Request,
        folder: INodeNo,
        _: FileHandle,
        after: u64,
        mut reply: ReplyDirectoryPlus,
    ) {
        let files = self.files.clone();
        detach(async move {
            let (own, entries) = match files.list(node(folder), after).await {
                Ok(listing) => listing,
                Err(status) => return reply.error(reason(status)),
            };
            for (id, name) in own {
                let place = name.len() as u64;
                if reply.add_without_attr(number(id), place, FileType::Directory, name) {
                    return reply.ok();
                }
            }
            for entry in entries {
                let is_full = match &entry.attributes {
                    Some(attributes) => reply.add(
                        entry.id,
                        name(&entry),
                        &TTL,
                        &files.describe(attributes),
                        NEVER_REUSED,
                    ),
                    None => {
                        let kind = kind(entry.kind);
                        reply.add_without_attr(number(entry.id), entry.id, kind, name(&entry))
                    }
                };
                if is_full {
                    break;
                }
            }
            reply.ok();
        });
    }

    fn fsyncdir(&self, _: &Request, _: INodeNo, _: FileHandle, _: bool, reply: ReplyEmpty) {
        reply.ok();
    }

    fn statfs(&self, _: &Request, _: INodeNo, reply: ReplyStatfs) {
        const BLOCK: u32 = 4096;
        let files = self.files.clone();
        detach(async move {
            let Space { total, available } = files.volume.space().await;
            let (total, free) = (total / u64::from(BLOCK), available / u64::from(BLOCK));
            reply.statfs(total, free, free, 1 << 32, 1 << 31, BLOCK, 255, BLOCK);
        });
    }
}

fn name(entry: &Entry) -> &OsStr {
    OsStr::from_bytes(&entry.name)
}

fn done(result: Answer<()>, reply: ReplyEmpty) {
    match result {
        Ok(()) => reply.ok(),
        Err(status) => reply.error(reason(status)),
    }
}
