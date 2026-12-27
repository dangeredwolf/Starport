//! Against an NFS server in this process, which keeps its files in memory.

mod common;

use std::{
    fs,
    num::NonZeroUsize,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use bytes::{Buf, BufMut, Bytes};
use common::*;
use nfs3_server::{
    memfs::{MemFs, MemFsConfig},
    tcp::{Builder, NFSTcp},
    vfs::{
        DirEntryPlus, FileHandleU64, NextResult, NfsFileSystem, NfsReadFileSystem,
        ReadDirPlusIterator, VFSCapabilities,
    },
};
use nfs3_types::{
    mount::{self, MOUNT_PROGRAM, dirpath, export_node, exports, mountres3},
    nfs3::{
        NFS_PROGRAM, createverf3, fattr3, filename3, ftype3, nfspath3, nfsstat3, nfstime3, sattr3,
        specdata3, stable_how,
    },
    rpc::{
        RPC_VERSION_2, RecordBuf, accept_stat_data, accepted_reply, call_body, msg_body,
        opaque_auth, reply_body, rpc_msg,
    },
    xdr_codec::{Encoder, List, Opaque, Pack, Unpack, Void},
};
use starport_core::{
    Connector, EntryKind, ErrorKind, Existing, Expect, Onto, Progress, RemotePath, Secret, Session,
    download, download_tree,
    nfs::{NfsConnector, NfsTarget},
    remove_tree, upload, upload_tree, vault,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

/// Returns its port. Everything is at `/`, except for `share`.
async fn serve(share: &str, files: &[(&str, &[u8])]) -> u16 {
    let mut config = MemFsConfig::default();
    for (path, content) in files {
        config.add_file(path, content.to_vec());
    }
    serve_files(MemFs::new(config).unwrap(), share).await
}

async fn serve_files(files: impl NfsFileSystem + 'static, share: &str) -> u16 {
    let listener = Builder::new()
        .filesystem(files)
        .export_name(share)
        .max_rpc_record_size(NonZeroUsize::new(4 * 1024 * 1024).unwrap())
        .bind((std::net::Ipv4Addr::LOCALHOST, 0).into())
        .await
        .unwrap();
    let port = listener.get_listen_port();
    tokio::spawn(async move { listener.handle_forever().await });
    port
}

fn session(port: u16) -> Session {
    let target = NfsTarget { host: "127.0.0.1".into(), port: Some(port), ..Default::default() };
    Session::new(NfsConnector::new(target), 4)
}

#[tokio::test]
async fn the_only_share_is_home() {
    let session = session(serve("srv/data", &[("/hello.txt", b"hello")]).await);
    let home = session.home().await.unwrap();
    assert_eq!(home, "/srv/data".into());
    let names = |entries: Vec<starport_core::Entry>| -> Vec<_> {
        entries.into_iter().map(|e| String::from_utf8(e.name).unwrap()).collect()
    };
    assert_eq!(names(session.list(&home).await.unwrap()), ["hello.txt"]);
    assert_eq!(names(session.list(&".".into()).await.unwrap()), ["hello.txt"]);
    assert_eq!(session.resolve(&"hello.txt".into()).await.unwrap(), home.join("hello.txt"));
    session.make_dir(&"new".into()).await.unwrap();
    session.remove_dir(&home.join("new")).await.unwrap();
    let space = session.space(&home).await.unwrap().unwrap();
    assert!(space.total >= space.available, "{space:?}");
    // These cannot be seen on the server, but have to be there.
    assert_eq!(session.space(&"/srv".into()).await.unwrap(), None);
    assert_eq!(names(session.list(&"/".into()).await.unwrap()), ["srv"]);
    assert_eq!(names(session.list(&"/srv".into()).await.unwrap()), ["data"]);
    assert_eq!(session.stat(&"/srv".into()).await.unwrap().kind, EntryKind::Directory);
    assert_eq!(session.stat(&"/srv/data/hello.txt".into()).await.unwrap().size, Some(5));
    for path in ["/srv/other", "/etc", "/srv/data/missing", "/srv/data/missing/file"] {
        let error = session.stat(&path.into()).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::NotFound, "{error}");
    }
    let unsupported = |error: starport_core::Error| {
        assert_eq!(error.kind, ErrorKind::Unsupported, "{error}");
    };
    unsupported(session.remove_dir(&home).await.unwrap_err());
    unsupported(session.rename(&home, &"/srv/other".into(), false).await.unwrap_err());
    unsupported(remove_tree(&session, &"/srv".into(), &Default::default()).await.unwrap_err());
    assert_eq!(session.stat(&home.join("hello.txt")).await.unwrap().size, Some(5));
}

#[tokio::test]
async fn transfers_files_of_all_sizes() {
    let session = session(serve("/", &[]).await);
    let local = tempfile::tempdir().unwrap();
    for size in [0, 1, 65_535, 65_536, 65_537, 262_144, 1_000_001, 20_000_000] {
        let data = noise(size);
        let (source, copy) = (local.path().join("source"), local.path().join("copy"));
        fs::write(&source, &data).unwrap();
        let file = RemotePath::from("/").join(format!("{size}"));
        let last = Mutex::new(0);
        let note = |progress: Progress| *last.lock().unwrap() = progress.transferred;
        let stored = upload(&session, &source, &file, Expect::Absent, note).await.unwrap();
        assert_eq!(stored.size, Some(size as u64));
        assert_eq!(*last.lock().unwrap(), size as u64);
        download(&session, &file, &copy, |_| {}).await.unwrap();
        assert!(fs::read(&copy).unwrap() == data, "corrupt at {size}");
    }
}

#[tokio::test]
async fn transfers_continue_when_the_connection_drops() {
    let proxy = Proxy::start(serve("/", &[]).await, Link::default()).await;
    let session = session(proxy.port);
    let local = tempfile::tempdir().unwrap();
    let source = local.path().join("source");
    let data = noise(60_000_003);
    fs::write(&source, &data).unwrap();
    let interruptions = Interruptions::new(&proxy, &session);
    let interrupt = |progress| interruptions.note(progress);
    interruptions.plan(15_000_000, 40_000_000);
    upload(&session, &source, &"/file".into(), Expect::Absent, interrupt).await.unwrap();
    assert!(interruptions.are_over());
    interruptions.plan(15_000_000, 40_000_000);
    let copy = local.path().join("copy");
    download(&session, &"/file".into(), &copy, interrupt).await.unwrap();
    assert!(interruptions.are_over());
    assert!(fs::read(&copy).unwrap() == data, "corrupt after resuming");
}

#[tokio::test]
async fn many_small_files_do_not_wait_for_each_other() {
    let link = Link { delay: Duration::from_millis(25), ..Default::default() };
    let proxy = Proxy::start(serve("/", &[]).await, link).await;
    let session = session(proxy.port);
    let local = tempfile::tempdir().unwrap();
    let tree = local.path().join("tree");
    for folder in 0..5 {
        let folder = tree.join(format!("{folder}"));
        fs::create_dir_all(&folder).unwrap();
        for file in 0..100 {
            fs::write(folder.join(format!("{file}")), noise(file * 10)).unwrap();
        }
    }
    let started = std::time::Instant::now();
    upload_tree(&session, &tree, &"/".into(), Existing::Fail, &Default::default()).await.unwrap();
    let back = local.path().join("back");
    download_tree(&session, &"/tree".into(), &back, Existing::Fail, &Default::default())
        .await
        .unwrap();
    for folder in 0..5 {
        for file in 0..100 {
            let path = format!("{folder}/{file}");
            assert_eq!(fs::read(back.join(&path)).unwrap(), noise(file * 10), "{path}");
        }
    }
    // One after the other, this is 1000 files at three round trips of 50 ms each.
    let took = started.elapsed();
    assert!(took < Duration::from_secs(15), "took {took:?}");
    remove_tree(&session, &"/tree".into(), &Default::default()).await.unwrap();
    assert!(session.list(&"/".into()).await.unwrap().is_empty());
}

/// Which is what trying again relies on to leave alone what others have added.
#[tokio::test]
async fn small_files_only_replace_what_they_may() {
    let port = serve("/", &[("/theirs", b"theirs")]).await;
    let target = NfsTarget { host: "127.0.0.1".into(), port: Some(port), ..Default::default() };
    let bulk = NfsConnector::new(target).open_bulk().await.unwrap().unwrap();
    let (theirs, new) = ("/theirs".into(), "/new".into());
    assert!(!bulk.write_small(&theirs, b"ours", Onto::Nothing).await.unwrap());
    assert_eq!(bulk.read_small(&theirs, None).await.unwrap(), b"theirs");
    assert!(bulk.write_small(&new, b"ours", Onto::Nothing).await.unwrap());
    assert_eq!(bulk.read_small(&new, None).await.unwrap(), b"ours");
    assert!(!bulk.write_small(&new, b"again", Onto::Nothing).await.unwrap());
    assert!(bulk.write_small(&new, b"again", Onto::FreshFolder).await.unwrap());
    assert_eq!(bulk.read_small(&new, None).await.unwrap(), b"again");
}

#[tokio::test]
async fn says_what_is_wrong() {
    // Something else, that says something else.
    let other = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = other.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = other.accept().await {
            let _ = tokio::io::AsyncWriteExt::write_all(&mut stream, b"SSH-2.0-other\r\n").await;
        }
    });
    let error = session(port).connect().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::ConnectionLost, "{error}");

    let target = NfsTarget {
        host: "127.0.0.1".into(),
        port: Some(serve("/", &[]).await),
        user: Some("alice".into()),
        ..Default::default()
    };
    let error = Session::new(NfsConnector::new(target), 4).connect().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidInput, "{error}");
    assert!(error.message.contains("id alice"), "{error}");
}

#[tokio::test]
async fn stale_cached_parents_are_revalidated_before_mutations() {
    let port = serve("/", &[]).await;
    let a = session(port);
    let b = session(port);

    // Populate session A's folder cache for `/a` and `/a/sub`.
    b.make_dir(&"/a".into()).await.unwrap();
    b.make_dir(&"/a/child".into()).await.unwrap();
    b.make_dir(&"/a/sub".into()).await.unwrap();
    b.make_dir(&"/a/sub/child".into()).await.unwrap();
    a.list(&"/a".into()).await.unwrap();
    a.list(&"/a/sub".into()).await.unwrap();

    // Session B renames `/a` to `/archived` and recreates `/a` with fresh directories.
    b.rename(&"/a".into(), &"/archived".into(), false).await.unwrap();
    b.make_dir(&"/a".into()).await.unwrap();
    b.make_dir(&"/a/child".into()).await.unwrap();
    b.make_dir(&"/a/sub".into()).await.unwrap();
    b.make_dir(&"/a/sub/child".into()).await.unwrap();

    // Well within the 3-second cache TTL, session A deletes `/a/child` and `/a/sub/child`.
    a.remove_dir(&"/a/child".into()).await.unwrap();
    a.remove_dir(&"/a/sub/child".into()).await.unwrap();

    // The archived entries must survive while the new `/a` children are removed.
    assert_eq!(b.stat(&"/archived/child".into()).await.unwrap().kind, EntryKind::Directory);
    assert_eq!(b.stat(&"/archived/sub/child".into()).await.unwrap().kind, EntryKind::Directory);
    assert_eq!(b.stat(&"/a/child".into()).await.unwrap_err().kind, ErrorKind::NotFound);
    assert_eq!(b.stat(&"/a/sub/child".into()).await.unwrap_err().kind, ErrorKind::NotFound);
}

const INNER_BIT: u64 = 1 << 63;
const LINK_ABSOLUTE: u64 = 1 << 62;
const LINK_TO_INNER: u64 = (1 << 62) | 1;
const INNER_MOUNT_LOOKUP: &str = "__inner_root__";

#[derive(Clone)]
struct NestedFs(Arc<NestedState>);

struct NestedState {
    outer: MemFs,
    inner: MemFs,
    links_dir: FileHandleU64,
    removed_to_inner: AtomicBool,
    created_link: std::sync::OnceLock<Vec<u8>>,
}

impl NestedFs {
    async fn new() -> Self {
        let mut outer_cfg = MemFsConfig::default();
        outer_cfg.add_dir("/inner");
        outer_cfg.add_dir("/links");
        outer_cfg.add_dir("/folder");
        outer_cfg.add_file("/folder/file", b"linked\n".to_vec());
        let outer = MemFs::new(outer_cfg).unwrap();

        let mut inner_cfg = MemFsConfig::default();
        inner_cfg.add_file("/inside", b"inner\n".to_vec());
        let inner = MemFs::new(inner_cfg).unwrap();

        let links_dir = outer.lookup(&outer.root_dir(), &b"links"[..].into()).await.unwrap();
        Self(Arc::new(NestedState {
            outer,
            inner,
            links_dir,
            removed_to_inner: AtomicBool::new(false),
            created_link: Default::default(),
        }))
    }

    fn is_inner(id: &FileHandleU64) -> bool {
        id.as_u64() & INNER_BIT != 0
    }

    fn tag_inner(id: FileHandleU64) -> FileHandleU64 {
        FileHandleU64::new(id.as_u64() | INNER_BIT)
    }

    fn untag_inner(id: &FileHandleU64) -> FileHandleU64 {
        FileHandleU64::new(id.as_u64() & !INNER_BIT)
    }

    fn link_attr(id: u64, target_len: u64) -> fattr3 {
        let now = nfstime3 { seconds: 1_700_000_000, nseconds: 0 };
        fattr3 {
            type_: ftype3::NF3LNK,
            mode: 0o777,
            nlink: 1,
            uid: 1000,
            gid: 1000,
            size: target_len,
            used: target_len,
            rdev: specdata3::default(),
            fsid: 0,
            fileid: id,
            atime: now,
            mtime: now,
            ctime: now,
        }
    }
}

struct VecDirPlusIter {
    entries: std::vec::IntoIter<DirEntryPlus<FileHandleU64>>,
}

impl ReadDirPlusIterator<FileHandleU64> for VecDirPlusIter {
    async fn next(&mut self) -> NextResult<DirEntryPlus<FileHandleU64>> {
        match self.entries.next() {
            Some(entry) => NextResult::Ok(entry),
            None => NextResult::Eof,
        }
    }
}

impl NfsReadFileSystem for NestedFs {
    type Handle = FileHandleU64;

    fn root_dir(&self) -> Self::Handle {
        self.0.outer.root_dir()
    }

    async fn lookup(
        &self,
        dirid: &Self::Handle,
        filename: &filename3<'_>,
    ) -> Result<Self::Handle, nfsstat3> {
        if *dirid == self.0.outer.root_dir() && filename.as_ref() == INNER_MOUNT_LOOKUP.as_bytes() {
            return Ok(NestedFs::tag_inner(self.0.inner.root_dir()));
        }
        if *dirid == self.0.links_dir {
            if filename.as_ref() == b"absolute" {
                return Ok(FileHandleU64::new(LINK_ABSOLUTE));
            }
            if filename.as_ref() == b"to_inner" && !self.0.removed_to_inner.load(Ordering::Relaxed)
            {
                return Ok(FileHandleU64::new(LINK_TO_INNER));
            }
        }
        if NestedFs::is_inner(dirid) {
            let id = self.0.inner.lookup(&NestedFs::untag_inner(dirid), filename).await?;
            Ok(NestedFs::tag_inner(id))
        } else {
            self.0.outer.lookup(dirid, filename).await
        }
    }

    async fn getattr(&self, id: &Self::Handle) -> Result<fattr3, nfsstat3> {
        if id.as_u64() == LINK_ABSOLUTE {
            return Ok(NestedFs::link_attr(LINK_ABSOLUTE, b"/srv/data/folder".len() as u64));
        }
        if id.as_u64() == LINK_TO_INNER {
            return Ok(NestedFs::link_attr(LINK_TO_INNER, b"/srv/data/inner".len() as u64));
        }
        if NestedFs::is_inner(id) {
            self.0.inner.getattr(&NestedFs::untag_inner(id)).await
        } else {
            self.0.outer.getattr(id).await
        }
    }

    async fn read(
        &self,
        id: &Self::Handle,
        offset: u64,
        count: u32,
    ) -> Result<(Bytes, bool), nfsstat3> {
        if NestedFs::is_inner(id) {
            self.0.inner.read(&NestedFs::untag_inner(id), offset, count).await
        } else {
            self.0.outer.read(id, offset, count).await
        }
    }

    async fn readdirplus(
        &self,
        dirid: &Self::Handle,
        cookie: u64,
    ) -> Result<impl ReadDirPlusIterator<Self::Handle>, nfsstat3> {
        let mut entries = Vec::new();
        if NestedFs::is_inner(dirid) {
            let untagged = NestedFs::untag_inner(dirid);
            let mut iter = self.0.inner.readdirplus(&untagged, cookie).await?;
            loop {
                match iter.next().await {
                    NextResult::Ok(mut entry) => {
                        entry.name_handle = entry.name_handle.map(NestedFs::tag_inner);
                        entries.push(entry);
                    }
                    NextResult::Eof => break,
                    NextResult::Err(err) => return Err(err),
                }
            }
        } else {
            let mut iter = self.0.outer.readdirplus(dirid, cookie).await?;
            loop {
                match iter.next().await {
                    NextResult::Ok(entry) => entries.push(entry),
                    NextResult::Eof => break,
                    NextResult::Err(err) => return Err(err),
                }
            }
            if *dirid == self.0.links_dir && cookie == 0 {
                entries.push(DirEntryPlus {
                    fileid: LINK_ABSOLUTE,
                    name: filename3(Opaque::borrowed(b"absolute")),
                    cookie: 9001,
                    name_attributes: Some(NestedFs::link_attr(
                        LINK_ABSOLUTE,
                        b"/srv/data/folder".len() as u64,
                    )),
                    name_handle: Some(FileHandleU64::new(LINK_ABSOLUTE)),
                });
                if !self.0.removed_to_inner.load(Ordering::Relaxed) {
                    entries.push(DirEntryPlus {
                        fileid: LINK_TO_INNER,
                        name: filename3(Opaque::borrowed(b"to_inner")),
                        cookie: 9002,
                        name_attributes: Some(NestedFs::link_attr(
                            LINK_TO_INNER,
                            b"/srv/data/inner".len() as u64,
                        )),
                        name_handle: Some(FileHandleU64::new(LINK_TO_INNER)),
                    });
                }
            }
        }
        Ok(VecDirPlusIter { entries: entries.into_iter() })
    }

    async fn readlink(&self, id: &Self::Handle) -> Result<nfspath3<'_>, nfsstat3> {
        match id.as_u64() {
            LINK_ABSOLUTE => Ok(nfspath3(Opaque::borrowed(b"/srv/data/folder"))),
            LINK_TO_INNER => Ok(nfspath3(Opaque::borrowed(b"/srv/data/inner"))),
            _ => Err(nfsstat3::NFS3ERR_INVAL),
        }
    }
}

impl NfsFileSystem for NestedFs {
    fn capabilities(&self) -> VFSCapabilities {
        VFSCapabilities::ReadWrite
    }

    async fn setattr(&self, id: &Self::Handle, setattr: sattr3) -> Result<fattr3, nfsstat3> {
        if NestedFs::is_inner(id) {
            self.0.inner.setattr(&NestedFs::untag_inner(id), setattr).await
        } else {
            self.0.outer.setattr(id, setattr).await
        }
    }

    async fn write(
        &self,
        id: &Self::Handle,
        offset: u64,
        data: Bytes,
        stable: stable_how,
    ) -> Result<(fattr3, stable_how), nfsstat3> {
        if NestedFs::is_inner(id) {
            self.0.inner.write(&NestedFs::untag_inner(id), offset, data, stable).await
        } else {
            self.0.outer.write(id, offset, data, stable).await
        }
    }

    async fn create(
        &self,
        dirid: &Self::Handle,
        filename: &filename3<'_>,
        attr: sattr3,
    ) -> Result<(Self::Handle, fattr3), nfsstat3> {
        if NestedFs::is_inner(dirid) {
            let (id, attr) =
                self.0.inner.create(&NestedFs::untag_inner(dirid), filename, attr).await?;
            Ok((NestedFs::tag_inner(id), attr))
        } else {
            self.0.outer.create(dirid, filename, attr).await
        }
    }

    async fn create_exclusive(
        &self,
        dirid: &Self::Handle,
        filename: &filename3<'_>,
        createverf: createverf3,
    ) -> Result<Self::Handle, nfsstat3> {
        if NestedFs::is_inner(dirid) {
            let id = self
                .0
                .inner
                .create_exclusive(&NestedFs::untag_inner(dirid), filename, createverf)
                .await?;
            Ok(NestedFs::tag_inner(id))
        } else {
            self.0.outer.create_exclusive(dirid, filename, createverf).await
        }
    }

    async fn mkdir(
        &self,
        dirid: &Self::Handle,
        dirname: &filename3<'_>,
        attr: sattr3,
    ) -> Result<(Self::Handle, fattr3), nfsstat3> {
        if NestedFs::is_inner(dirid) {
            let (id, attr) =
                self.0.inner.mkdir(&NestedFs::untag_inner(dirid), dirname, attr).await?;
            Ok((NestedFs::tag_inner(id), attr))
        } else {
            self.0.outer.mkdir(dirid, dirname, attr).await
        }
    }

    async fn remove(&self, dirid: &Self::Handle, filename: &filename3<'_>) -> Result<(), nfsstat3> {
        if *dirid == self.0.links_dir && filename.as_ref() == b"to_inner" {
            self.0.removed_to_inner.store(true, Ordering::Relaxed);
            return Ok(());
        }
        if NestedFs::is_inner(dirid) {
            self.0.inner.remove(&NestedFs::untag_inner(dirid), filename).await
        } else {
            self.0.outer.remove(dirid, filename).await
        }
    }

    async fn rename<'a>(
        &self,
        from_dirid: &Self::Handle,
        from_filename: &filename3<'a>,
        to_dirid: &Self::Handle,
        to_filename: &filename3<'a>,
    ) -> Result<(), nfsstat3> {
        match (NestedFs::is_inner(from_dirid), NestedFs::is_inner(to_dirid)) {
            (true, true) => {
                self.0
                    .inner
                    .rename(
                        &NestedFs::untag_inner(from_dirid),
                        from_filename,
                        &NestedFs::untag_inner(to_dirid),
                        to_filename,
                    )
                    .await
            }
            (false, false) => {
                self.0.outer.rename(from_dirid, from_filename, to_dirid, to_filename).await
            }
            _ => Err(nfsstat3::NFS3ERR_XDEV),
        }
    }

    async fn symlink<'a>(
        &self,
        dir: &Self::Handle,
        name: &filename3<'a>,
        target: &nfspath3<'a>,
        _: &sattr3,
    ) -> Result<(Self::Handle, fattr3), nfsstat3> {
        if *dir != self.0.links_dir || name.as_ref() != b"new" {
            return Err(nfsstat3::NFS3ERR_NOTSUPP);
        }
        self.0.created_link.set(target.as_ref().to_vec()).map_err(|_| nfsstat3::NFS3ERR_EXIST)?;
        let id = LINK_TO_INNER + 1;
        Ok((FileHandleU64::new(id), Self::link_attr(id, target.as_ref().len() as u64)))
    }

    async fn commit(&self, id: &Self::Handle, offset: u64, count: u32) -> Result<(), nfsstat3> {
        if NestedFs::is_inner(id) {
            self.0.inner.commit(&NestedFs::untag_inner(id), offset, count).await
        } else {
            self.0.outer.commit(id, offset, count).await
        }
    }
}

async fn read_rpc_record(
    stream: &mut TcpStream,
) -> std::io::Result<nfs3_types::xdr_codec::Decoder> {
    let mut record = RecordBuf::new(4 * 1024 * 1024);
    while !record.is_complete() {
        let mut marker = [0u8; 4];
        stream.read_exact(&mut marker).await?;
        record.start_fragment(marker)?;
        while let Some(mut space) = record.buf_mut() {
            if stream.read_buf(&mut space).await? == 0 {
                return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof));
            }
        }
    }
    Ok(record.into_decoder())
}

async fn write_rpc_reply<T: Pack>(stream: &mut TcpStream, xid: u32, payload: &T) {
    let reply = rpc_msg {
        xid,
        body: msg_body::REPLY(reply_body::MSG_ACCEPTED(accepted_reply {
            verf: opaque_auth::default(),
            reply_data: accept_stat_data::SUCCESS,
        })),
    };
    let mut encoder = Encoder::new(reply.packed_size() + payload.packed_size());
    reply.pack(&mut encoder).unwrap();
    payload.pack(&mut encoder).unwrap();
    let mut encoded = encoder.finish_record().unwrap();
    while encoded.has_remaining() {
        stream.write_buf(&mut encoded).await.unwrap();
    }
}

async fn mount_on_nfs(nfs_port: u16, path: &str) -> mountres3<'static> {
    let mut stream = TcpStream::connect(("127.0.0.1", nfs_port)).await.unwrap();
    let call = rpc_msg {
        xid: 1,
        body: msg_body::CALL(call_body {
            rpcvers: RPC_VERSION_2,
            prog: mount::PROGRAM,
            vers: mount::VERSION,
            proc: MOUNT_PROGRAM::MOUNTPROC3_MNT as u32,
            cred: opaque_auth::default(),
            verf: opaque_auth::default(),
        }),
    };
    let arg = dirpath::from_slice(path.as_bytes()).unwrap();
    let mut encoder = Encoder::new(call.packed_size() + arg.packed_size());
    call.pack(&mut encoder).unwrap();
    arg.pack(&mut encoder).unwrap();
    let mut encoded = encoder.finish_record().unwrap();
    while encoded.has_remaining() {
        stream.write_buf(&mut encoded).await.unwrap();
    }
    let mut decoder = read_rpc_record(&mut stream).await.unwrap();
    let _xid = u32::unpack(&mut decoder).unwrap();
    let _body = msg_body::unpack(&mut decoder).unwrap();
    mountres3::unpack(&mut decoder).unwrap()
}

/// Serves `/srv/data` and nested `/srv/data/inner` on `(nfs_port, mount_port)`.
async fn serve_nested() -> (u16, u16, NestedFs) {
    let fs = NestedFs::new().await;
    let nfs_port = serve_files(fs.clone(), "srv/data").await;

    let mount_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mount_port = mount_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = mount_listener.accept().await {
            tokio::spawn(async move {
                while let Ok(mut decoder) = read_rpc_record(&mut stream).await {
                    let msg = rpc_msg::unpack(&mut decoder).unwrap();
                    let msg_body::CALL(call) = msg.body else { break };
                    match MOUNT_PROGRAM::try_from(call.proc) {
                        Ok(MOUNT_PROGRAM::MOUNTPROC3_NULL) => {
                            write_rpc_reply(&mut stream, msg.xid, &Void).await;
                        }
                        Ok(MOUNT_PROGRAM::MOUNTPROC3_EXPORT) => {
                            let list: exports<'_, '_> = List(vec![
                                export_node {
                                    ex_dir: dirpath::from_slice(b"/srv/data").unwrap(),
                                    ex_groups: List::default(),
                                },
                                export_node {
                                    ex_dir: dirpath::from_slice(b"/srv/data/inner").unwrap(),
                                    ex_groups: List::default(),
                                },
                            ]);
                            write_rpc_reply(&mut stream, msg.xid, &list).await;
                        }
                        Ok(MOUNT_PROGRAM::MOUNTPROC3_MNT) => {
                            let path = dirpath::unpack(&mut decoder).unwrap();
                            let target = match path.0.as_ref() {
                                b"/srv/data" => "/srv/data".to_owned(),
                                b"/srv/data/inner" => format!("/srv/data/{INNER_MOUNT_LOOKUP}"),
                                other => String::from_utf8_lossy(other).into_owned(),
                            };
                            let res = mount_on_nfs(nfs_port, &target).await;
                            write_rpc_reply(&mut stream, msg.xid, &res).await;
                        }
                        _ => break,
                    }
                }
            });
        }
    });

    (nfs_port, mount_port, fs)
}

fn nested_session(nfs_port: u16, mount_port: u16) -> Session {
    let target = NfsTarget {
        host: "127.0.0.1".into(),
        port: Some(nfs_port),
        mount_port: Some(mount_port),
        user: None,
    };
    Session::new(NfsConnector::new(target), 4)
}

#[tokio::test]
async fn symlink_sends_the_target_as_written_and_respects_exports() {
    let (nfs_port, mount_port, fs) = serve_nested().await;
    let session = nested_session(nfs_port, mount_port);
    assert!(session.supports_symlinks());
    let link = RemotePath::from("/srv/data/links/new");
    session.symlink(&link, b"../missing/").await.unwrap();
    assert_eq!(fs.0.created_link.get().unwrap(), b"../missing/");
    assert_eq!(session.symlink(&link, b"other").await.unwrap_err().kind, ErrorKind::AlreadyExists);
    for path in ["/srv/data/links/other", "/srv/data/inner"] {
        assert_eq!(
            session.symlink(&path.into(), b"x").await.unwrap_err().kind,
            ErrorKind::Unsupported
        );
    }
}

#[tokio::test]
async fn symlink_to_nested_export_cannot_be_removed_and_final_symlink_is_not_followed() {
    let (nfs_port, mount_port, _) = serve_nested().await;
    let session = nested_session(nfs_port, mount_port);

    let symlinked_export = RemotePath::from("/srv/data/links/absolute/../inner");
    let error = remove_tree(&session, &symlinked_export, &Default::default()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unsupported, "{error}");

    // `inside` inside the nested export must survive untouched.
    assert_eq!(session.stat(&"/srv/data/inner/inside".into()).await.unwrap().size, Some(6));

    // Direct mutations targeting the resolved nested export must also be rejected.
    let error = session.remove_dir(&symlinked_export).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unsupported, "{error}");
    let error =
        session.rename(&symlinked_export, &"/srv/data/moved".into(), false).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unsupported, "{error}");

    // Removing a symlink that points to the nested export removes only the symlink itself.
    session.remove_file(&"/srv/data/links/to_inner".into()).await.unwrap();
    assert_eq!(
        session.stat(&"/srv/data/links/to_inner".into()).await.unwrap_err().kind,
        ErrorKind::NotFound
    );
    assert_eq!(session.stat(&"/srv/data/inner/inside".into()).await.unwrap().size, Some(6));
}

#[tokio::test]
async fn listing_outer_export_does_not_divert_nested_export_writes() {
    let (nfs_port, mount_port, fs) = serve_nested().await;
    let session = nested_session(nfs_port, mount_port);

    // Listing `/srv/data` returns the outer filesystem's handle for `inner` via READDIRPLUS.
    session.list(&"/srv/data".into()).await.unwrap();

    // Immediately create a directory and bulk-upload a folder into `/srv/data/inner`.
    session.make_dir(&"/srv/data/inner/created".into()).await.unwrap();
    let local = tempfile::tempdir().unwrap();
    let batch = local.path().join("batch");
    fs::create_dir(&batch).unwrap();
    fs::write(batch.join("note.txt"), b"hello inner").unwrap();
    let (_, problems) = upload_tree(
        &session,
        &batch,
        &"/srv/data/inner".into(),
        Existing::Fail,
        &Default::default(),
    )
    .await
    .unwrap();
    assert!(problems.is_empty(), "{problems:?}");

    // A fresh session browsing `/srv/data/inner` must see everything that was created.
    let fresh = nested_session(nfs_port, mount_port);
    let mut names: Vec<_> = fresh
        .list(&"/srv/data/inner".into())
        .await
        .unwrap()
        .into_iter()
        .map(|entry| String::from_utf8(entry.name).unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["batch", "created", "inside"]);
    assert_eq!(fresh.stat(&"/srv/data/inner/batch/note.txt".into()).await.unwrap().size, Some(11));

    // The underlying mountpoint directory in the outer filesystem must remain empty.
    let outer_inner =
        fs.0.outer.lookup(&fs.0.outer.root_dir(), &b"inner"[..].into()).await.unwrap();
    let mut iter = fs.0.outer.readdirplus(&outer_inner, 0).await.unwrap();
    assert!(matches!(iter.next().await, NextResult::Eof));
}

/// What a made-up server does differently from one that only keeps its files in memory.
trait Twist: Send + Sync + 'static {
    /// Right after a name was looked up.
    fn looked_up(&self, _files: &MemFs, _name: &[u8]) -> impl Future<Output = ()> + Send {
        async {}
    }

    /// Right after a folder was opened for listing it.
    fn listed(&self, _files: &MemFs, _folder: FileHandleU64) -> impl Future<Output = ()> + Send {
        async {}
    }

    fn attributes(&self, _id: FileHandleU64, known: fattr3) -> fattr3 {
        known
    }

    /// Instead of what is in the file.
    fn read(&self, _id: FileHandleU64, _offset: u64, _count: u32) -> Option<(Bytes, bool)> {
        None
    }
}

struct Twisted<T> {
    files: MemFs,
    twist: Arc<T>,
}

impl<T: Twist> NfsReadFileSystem for Twisted<T> {
    type Handle = FileHandleU64;

    fn root_dir(&self) -> Self::Handle {
        self.files.root_dir()
    }

    async fn lookup(
        &self,
        dirid: &Self::Handle,
        filename: &filename3<'_>,
    ) -> Result<Self::Handle, nfsstat3> {
        let result = self.files.lookup(dirid, filename).await;
        self.twist.looked_up(&self.files, filename.as_ref()).await;
        result
    }

    async fn getattr(&self, id: &Self::Handle) -> Result<fattr3, nfsstat3> {
        Ok(self.twist.attributes(*id, self.files.getattr(id).await?))
    }

    async fn read(
        &self,
        id: &Self::Handle,
        offset: u64,
        count: u32,
    ) -> Result<(Bytes, bool), nfsstat3> {
        match self.twist.read(*id, offset, count) {
            Some(answer) => Ok(answer),
            None => self.files.read(id, offset, count).await,
        }
    }

    async fn readdirplus(
        &self,
        dirid: &Self::Handle,
        cookie: u64,
    ) -> Result<impl ReadDirPlusIterator<Self::Handle>, nfsstat3> {
        let entries = self.files.readdirplus(dirid, cookie).await?;
        self.twist.listed(&self.files, *dirid).await;
        Ok(entries)
    }

    async fn readlink(&self, id: &Self::Handle) -> Result<nfspath3<'_>, nfsstat3> {
        self.files.readlink(id).await
    }
}

impl<T: Twist> NfsFileSystem for Twisted<T> {
    fn capabilities(&self) -> VFSCapabilities {
        VFSCapabilities::ReadWrite
    }

    async fn setattr(&self, id: &Self::Handle, setattr: sattr3) -> Result<fattr3, nfsstat3> {
        self.files.setattr(id, setattr).await
    }

    async fn write(
        &self,
        id: &Self::Handle,
        offset: u64,
        data: Bytes,
        stable: stable_how,
    ) -> Result<(fattr3, stable_how), nfsstat3> {
        self.files.write(id, offset, data, stable).await
    }

    async fn create(
        &self,
        dirid: &Self::Handle,
        filename: &filename3<'_>,
        attr: sattr3,
    ) -> Result<(Self::Handle, fattr3), nfsstat3> {
        self.files.create(dirid, filename, attr).await
    }

    async fn create_exclusive(
        &self,
        dirid: &Self::Handle,
        filename: &filename3<'_>,
        createverf: createverf3,
    ) -> Result<Self::Handle, nfsstat3> {
        self.files.create_exclusive(dirid, filename, createverf).await
    }

    async fn mkdir(
        &self,
        dirid: &Self::Handle,
        dirname: &filename3<'_>,
        attr: sattr3,
    ) -> Result<(Self::Handle, fattr3), nfsstat3> {
        self.files.mkdir(dirid, dirname, attr).await
    }

    async fn remove(&self, dirid: &Self::Handle, filename: &filename3<'_>) -> Result<(), nfsstat3> {
        self.files.remove(dirid, filename).await
    }

    async fn rename<'a>(
        &self,
        from_dirid: &Self::Handle,
        from_filename: &filename3<'a>,
        to_dirid: &Self::Handle,
        to_filename: &filename3<'a>,
    ) -> Result<(), nfsstat3> {
        self.files.rename(from_dirid, from_filename, to_dirid, to_filename).await
    }

    async fn symlink<'a>(
        &self,
        dirid: &Self::Handle,
        linkname: &filename3<'a>,
        symlink: &nfspath3<'a>,
        attr: &sattr3,
    ) -> Result<(Self::Handle, fattr3), nfsstat3> {
        self.files.symlink(dirid, linkname, symlink, attr).await
    }

    async fn commit(&self, id: &Self::Handle, offset: u64, count: u32) -> Result<(), nfsstat3> {
        self.files.commit(id, offset, count).await
    }
}

/// Another client atomically replaces `from`, right after somebody has looked for `to`.
#[derive(Default)]
struct ReplacedOnLookup {
    is_done: AtomicBool,
}

impl Twist for ReplacedOnLookup {
    async fn looked_up(&self, files: &MemFs, name: &[u8]) {
        if name != b"to" || self.is_done.swap(true, Ordering::SeqCst) {
            return;
        }
        let root = files.root_dir();
        let saved = &b".concurrent-save"[..];
        let (new, _) = files.create(&root, &saved.into(), sattr3::default()).await.unwrap();
        let text = Bytes::from_static(b"new version");
        files.write(&new, 0, text, stable_how::FILE_SYNC).await.unwrap();
        files.rename(&root, &saved.into(), &root, &b"from"[..].into()).await.unwrap();
    }
}

/// Proxies TCP RPC records and records every NFSv3 procedure number sent by the client.
async fn start_rpc_recorder(upstream_port: u16) -> (u16, Arc<Mutex<Vec<u32>>>) {
    let procs = Arc::new(Mutex::new(Vec::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = procs.clone();
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let seen = seen.clone();
            tokio::spawn(async move {
                let upstream = TcpStream::connect(("127.0.0.1", upstream_port)).await.unwrap();
                let (mut c_read, mut c_write) = client.into_split();
                let (mut u_read, mut u_write) = upstream.into_split();
                let up = tokio::spawn(async move {
                    let mut raw = Vec::new();
                    loop {
                        raw.clear();
                        let mut record = RecordBuf::new(4 * 1024 * 1024);
                        while !record.is_complete() {
                            let mut marker = [0u8; 4];
                            if c_read.read_exact(&mut marker).await.is_err() {
                                return;
                            }
                            raw.extend_from_slice(&marker);
                            record.start_fragment(marker).unwrap();
                            let len = u32::from_be_bytes(marker) & 0x7fff_ffff;
                            let start = raw.len();
                            raw.resize(start + len as usize, 0);
                            if c_read.read_exact(&mut raw[start..]).await.is_err() {
                                return;
                            }
                            let mut payload = &raw[start..];
                            while let Some(mut space) = record.buf_mut() {
                                let take = space.remaining_mut().min(payload.len());
                                bytes::BufMut::put_slice(&mut space, &payload[..take]);
                                payload = &payload[take..];
                            }
                        }
                        let mut decoder = record.into_decoder();
                        if let Ok(msg) = rpc_msg::unpack(&mut decoder)
                            && let msg_body::CALL(call) = msg.body
                            && call.prog == nfs3_types::nfs3::PROGRAM
                        {
                            seen.lock().unwrap().push(call.proc);
                        }
                        if u_write.write_all(&raw).await.is_err() {
                            return;
                        }
                    }
                });
                let down = tokio::spawn(async move {
                    let _ = tokio::io::copy(&mut u_read, &mut c_write).await;
                });
                let _ = tokio::join!(up, down);
            });
        }
    });
    (port, procs)
}

#[tokio::test]
async fn ordinary_rename_does_not_link_remove_and_preserves_concurrent_replacement() {
    let mut config = MemFsConfig::default();
    config.add_file("/from", b"old version".to_vec());
    config.add_file("/taken", b"keep me".to_vec());
    let files = MemFs::new(config).unwrap();
    let nfs_port =
        serve_files(Twisted { files, twist: Arc::<ReplacedOnLookup>::default() }, "/").await;

    let (proxy_port, procs) = start_rpc_recorder(nfs_port).await;
    let session = session(proxy_port);

    // Ordinary non-replacing rename must stay on checked RENAME, never LINK+REMOVE.
    session.rename(&"/from".into(), &"/to".into(), false).await.unwrap();
    {
        let recorded = procs.lock().unwrap();
        assert!(!recorded.contains(&(NFS_PROGRAM::NFSPROC3_LINK as u32)), "{recorded:?}");
        assert!(recorded.contains(&(NFS_PROGRAM::NFSPROC3_RENAME as u32)), "{recorded:?}");
    }

    // The concurrent replacement saved to `/from` must survive at `/to`.
    let local = tempfile::tempdir().unwrap();
    let copy = local.path().join("copy");
    download(&session, &"/to".into(), &copy, |_| {}).await.unwrap();
    assert_eq!(fs::read(&copy).unwrap(), b"new version");

    // Non-replacing rename into an existing target still fails with AlreadyExists.
    let error = session.rename(&"/to".into(), &"/taken".into(), false).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::AlreadyExists, "{error}");

    // Publishing a Starport upload temporary with Expect::Absent still attempts LINK.
    procs.lock().unwrap().clear();
    let source = local.path().join("upload");
    fs::write(&source, b"uploaded").unwrap();
    upload(&session, &source, &"/published".into(), Expect::Absent, |_| {}).await.unwrap();
    let recorded = procs.lock().unwrap();
    assert!(recorded.contains(&(NFS_PROGRAM::NFSPROC3_LINK as u32)), "{recorded:?}");
}

struct Growing {
    /// Replaces `/dir/grew_before_open` with `big_payload` right after `/dir` is listed, once.
    replace_after_list: AtomicBool,
    folder: FileHandleU64,
    big_payload: Vec<u8>,
    /// `/grew_during_read` claims to have 10 bytes, but reading it gives 1 MiB.
    streaming_handle: FileHandleU64,
    streaming_payload: Vec<u8>,
    reads_on_big: AtomicUsize,
    max_streaming_end: AtomicUsize,
}

impl Twist for Growing {
    async fn listed(&self, files: &MemFs, folder: FileHandleU64) {
        if folder == self.folder && self.replace_after_list.swap(false, Ordering::SeqCst) {
            let file = files.lookup(&folder, &b"grew_before_open"[..].into()).await.unwrap();
            let content = Bytes::from(self.big_payload.clone());
            files.write(&file, 0, content, stable_how::FILE_SYNC).await.unwrap();
        }
    }

    fn attributes(&self, id: FileHandleU64, known: fattr3) -> fattr3 {
        match id == self.streaming_handle {
            true => fattr3 { size: 10, used: 10, ..known },
            false => known,
        }
    }

    fn read(&self, id: FileHandleU64, offset: u64, count: u32) -> Option<(Bytes, bool)> {
        if id != self.streaming_handle {
            self.reads_on_big.fetch_add(1, Ordering::SeqCst);
            return None;
        }
        let start = (offset as usize).min(self.streaming_payload.len());
        let end = (start + count as usize).min(self.streaming_payload.len());
        self.max_streaming_end.fetch_max(end, Ordering::SeqCst);
        let is_end = end >= self.streaming_payload.len();
        Some((Bytes::copy_from_slice(&self.streaming_payload[start..end]), is_end))
    }
}

#[tokio::test]
async fn small_file_download_is_bounded_and_falls_back_to_streaming() {
    let big_payload = noise(400_000);
    let streaming_payload = noise(1_048_576);
    let mut config = MemFsConfig::default();
    config.add_dir("/dir");
    config.add_file("/dir/grew_before_open", b"tiny file!".to_vec());
    config.add_file("/grew_during_read", b"tiny file!".to_vec());
    let files = MemFs::new(config).unwrap();
    let find = async |name: &[u8]| files.lookup(&files.root_dir(), &name.into()).await.unwrap();
    let (folder, streaming_handle) = (find(b"dir").await, find(b"grew_during_read").await);
    let growing = Arc::new(Growing {
        folder,
        replace_after_list: AtomicBool::new(true),
        big_payload: big_payload.clone(),
        streaming_handle,
        streaming_payload,
        reads_on_big: AtomicUsize::new(0),
        max_streaming_end: AtomicUsize::new(0),
    });
    let port = serve_files(Twisted { files, twist: growing.clone() }, "/").await;

    // 1. Download tree: `/dir/grew_before_open` is listed as 10 bytes, then replaced with 400 KiB
    // before opening. `read_small` rejects it as RemoteChanged, and `download_tree` streams the
    // complete new file without truncation.
    let local = tempfile::tempdir().unwrap();
    let dest = local.path().join("out");
    let (_, problems) =
        download_tree(&session(port), &"/dir".into(), &dest, Existing::Fail, &Default::default())
            .await
            .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert!(fs::read(dest.join("grew_before_open")).unwrap() == big_payload);

    // 2. Direct `BulkRemote::read_small` checks opened size before issuing any READ RPCs.
    let connector = NfsConnector::new(NfsTarget {
        host: "127.0.0.1".into(),
        port: Some(port),
        ..Default::default()
    });
    let bulk = connector.open_bulk().await.unwrap().unwrap();
    growing.reads_on_big.store(0, Ordering::SeqCst);
    let error = bulk.read_small(&"/dir/grew_before_open".into(), Some(10)).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::RemoteChanged, "{error}");
    assert_eq!(growing.reads_on_big.load(Ordering::SeqCst), 0);

    // 3. File that reports small size at open but grows past the bulk limit during transfer is
    // capped instead of buffering the entire 1 MiB file into RAM.
    let error = bulk.read_small(&"/grew_during_read".into(), Some(10)).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::RemoteChanged, "{error}");
    let max_end = growing.max_streaming_end.load(Ordering::SeqCst);
    assert!(
        max_end > bulk.small_file_limit() as usize && max_end < 1_048_576,
        "expected bounded read, got {max_end}"
    );
}

#[tokio::test]
async fn vaults_work() {
    let port = serve("/", &[("/other", b"")]).await;
    let session = session(port);
    let folder = RemotePath::from("/vault");
    session.create_vault(&folder, Secret::new("wonderland".into())).await.unwrap();
    let top = vault::contents_of(&folder);
    let (dir, source, data) = local(3_000_000);
    for path in [top.join("file"), top.join("n".repeat(200))] {
        upload(&session, &source, &path, Expect::Absent, |_| {}).await.unwrap();
        let copy = dir.path().join("copy");
        download(&session, &path, &copy, |_| {}).await.unwrap();
        assert!(fs::read(copy).unwrap() == data);
    }
    session.make_dir(&top.join("folder")).await.unwrap();
    session.rename(&top.join("file"), &top.join("folder/file"), false).await.unwrap();
    session.rename(&top.join("folder"), &top.join("moved"), false).await.unwrap();
    let entries = session.list(&top.join("moved")).await.unwrap();
    assert_eq!((entries.len(), entries[0].metadata.size), (1, Some(3_000_000)));
    let problems = remove_tree(&session, &folder, &Default::default()).await.unwrap();
    assert!(problems.is_empty(), "{problems:?}");
}
