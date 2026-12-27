//! A server that only exists here. It has everything that Windows does not: links, any name at all, and
//! upper and lower case that matter.

use std::{
    collections::{BTreeMap, HashSet},
    io,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard},
    task::{Context, Poll},
    time::{Duration, SystemTime},
};

use async_trait::async_trait;
use starport_core::{
    Capabilities, Connector, Entry, EntryKind, Error, ErrorKind, Metadata, Purpose, Remote,
    RemotePath, RemoteReader, RemoteWriter, Result, Space,
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

#[derive(Clone)]
enum Node {
    File(Vec<u8>, SystemTime),
    Folder,
    Link(RemotePath),
}

#[derive(Default)]
struct Files {
    all: BTreeMap<RemotePath, Node>,
    /// What nobody may change.
    guarded: HashSet<RemotePath>,
    changes: u64,
    delay: Duration,
    space: Option<Space>,
    /// What somebody else creates as soon as we create a file.
    rival: Option<(RemotePath, Vec<u8>)>,
}

#[derive(Clone, Default)]
pub struct Server(Arc<Mutex<Files>>);

fn failure<T>(kind: ErrorKind) -> Result<T> {
    Err(Error::new(kind, format!("{kind:?}")))
}

impl Files {
    /// Follows links in all of it but the last part.
    fn real(&self, path: &RemotePath) -> RemotePath {
        let mut at = RemotePath::from("/");
        let names = path.as_bytes().split(|byte| *byte == b'/').filter(|name| !name.is_empty());
        for name in names {
            at = self.end(&at).join(name);
        }
        at
    }

    fn end(&self, path: &RemotePath) -> RemotePath {
        match self.all.get(path) {
            Some(Node::Link(target)) => self.real(target),
            _ => path.clone(),
        }
    }

    /// Follows all links.
    fn target(&self, path: &RemotePath) -> RemotePath {
        self.end(&self.real(path))
    }

    fn is_folder(&self, path: &RemotePath) -> bool {
        path.as_bytes() == b"/" || matches!(self.all.get(path), Some(Node::Folder))
    }

    fn check(&self, path: &RemotePath) -> Result<()> {
        if self.guarded.contains(path) { failure(ErrorKind::PermissionDenied) } else { Ok(()) }
    }

    /// Every version has its own time, as seconds are all that most servers know.
    fn now(&mut self) -> SystemTime {
        self.changes += 1;
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + self.changes)
    }

    fn describe(&self, path: &RemotePath) -> Result<Metadata> {
        if self.is_folder(path) {
            return Ok(Metadata::new(EntryKind::Directory));
        }
        match self.all.get(path) {
            Some(Node::File(content, modified)) => Ok(Metadata {
                size: Some(content.len() as u64),
                modified: Some(*modified),
                ..Metadata::new(EntryKind::File)
            }),
            Some(_) => Ok(Metadata { size: Some(9), ..Metadata::new(EntryKind::Symlink) }),
            None => failure(ErrorKind::NotFound),
        }
    }
}

impl Server {
    fn files(&self) -> MutexGuard<'_, Files> {
        self.0.lock().unwrap()
    }

    pub fn add(&self, path: impl Into<RemotePath>, content: impl AsRef<[u8]>) {
        let mut files = self.files();
        let now = files.now();
        files.all.insert(path.into(), Node::File(content.as_ref().to_vec(), now));
    }

    pub fn add_folder(&self, path: impl Into<RemotePath>) {
        self.files().all.insert(path.into(), Node::Folder);
    }

    pub fn add_link(&self, path: impl Into<RemotePath>, target: impl Into<RemotePath>) {
        self.files().all.insert(path.into(), Node::Link(target.into()));
    }

    pub fn guard(&self, path: impl Into<RemotePath>) {
        self.files().guarded.insert(path.into());
    }

    /// Somebody else creates this file at the same time as we create our next one.
    #[allow(dead_code)]
    pub fn appears_with_next_file(&self, path: impl Into<RemotePath>, content: impl AsRef<[u8]>) {
        self.files().rival = Some((path.into(), content.as_ref().to_vec()));
    }

    /// From now on, everything takes this long.
    pub fn slow_down(&self, delay: Duration) {
        self.files().delay = delay;
    }

    pub fn set_space(&self, total: u64, available: u64) {
        self.files().space = Some(Space { total, available });
    }

    pub fn content(&self, path: &str) -> Option<Vec<u8>> {
        match self.files().all.get(&path.into()) {
            Some(Node::File(content, _)) => Some(content.clone()),
            _ => None,
        }
    }

    pub fn has(&self, path: &str) -> bool {
        self.files().all.contains_key(&path.into())
    }

    /// Everything that is there, but not what is only there for a moment.
    pub fn names(&self) -> Vec<String> {
        let files = self.files();
        let names = files
            .all
            .keys()
            .filter(|path| !starport_core::is_temporary_name(path.file_name().unwrap_or_default()));
        names.map(ToString::to_string).collect()
    }

    async fn wait(&self) {
        let delay = self.files().delay;
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
    }
}

#[async_trait]
impl Connector for Server {
    async fn open(&self, _: Purpose) -> Result<Box<dyn Remote>> {
        Ok(Box::new(self.clone()))
    }
}

#[async_trait]
impl Remote for Server {
    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }

    async fn ping(&mut self) -> Result<()> {
        Ok(())
    }

    async fn home(&mut self) -> Result<RemotePath> {
        Ok("/".into())
    }

    async fn list(&mut self, dir: &RemotePath) -> Result<Vec<Entry>> {
        self.wait().await;
        let files = self.files();
        let dir = files.target(dir);
        if !files.is_folder(&dir) {
            return failure(ErrorKind::NotFound);
        }
        let inside = files.all.keys().filter(|path| path.parent() == dir);
        inside
            .map(|path| {
                let name = path.file_name().unwrap().to_vec();
                Ok(Entry { name, metadata: files.describe(path)? })
            })
            .collect()
    }

    async fn stat(&mut self, path: &RemotePath) -> Result<Metadata> {
        self.wait().await;
        let files = self.files();
        files.describe(&files.real(path))
    }

    async fn resolve(&mut self, path: &RemotePath) -> Result<RemotePath> {
        let files = self.files();
        Ok(files.target(path))
    }

    async fn space(&mut self, _: &RemotePath) -> Result<Option<Space>> {
        self.wait().await;
        Ok(self.files().space)
    }

    async fn make_dir(&mut self, path: &RemotePath) -> Result<()> {
        self.wait().await;
        let mut files = self.files();
        let path = files.real(path);
        files.check(&path)?;
        if files.all.contains_key(&path) {
            return failure(ErrorKind::AlreadyExists);
        }
        files.all.insert(path, Node::Folder);
        Ok(())
    }

    async fn remove_file(&mut self, path: &RemotePath) -> Result<()> {
        self.wait().await;
        let mut files = self.files();
        let path = files.real(path);
        files.check(&path)?;
        if files.is_folder(&path) {
            return failure(ErrorKind::Server);
        }
        files.all.remove(&path).map(drop).map_or_else(|| failure(ErrorKind::NotFound), Ok)
    }

    async fn remove_dir(&mut self, path: &RemotePath) -> Result<()> {
        self.wait().await;
        let mut files = self.files();
        let path = files.real(path);
        files.check(&path)?;
        if !files.is_folder(&path) {
            return failure(ErrorKind::Server);
        }
        if files.all.keys().any(|other| other.parent() == path) {
            return failure(ErrorKind::NotEmpty);
        }
        files.all.remove(&path);
        Ok(())
    }

    async fn rename(&mut self, from: &RemotePath, to: &RemotePath, replace: bool) -> Result<()> {
        self.wait().await;
        let mut files = self.files();
        let (from, to) = (files.real(from), files.real(to));
        files.check(&from)?;
        if !files.all.contains_key(&from) {
            return failure(ErrorKind::NotFound);
        }
        if !replace && files.all.contains_key(&to) {
            return failure(ErrorKind::AlreadyExists);
        }
        let moved: Vec<_> = files.all.extract_if(.., |path, _| path.is_inside(&from)).collect();
        let moved = moved.into_iter().map(|(path, node)| (path.rebased(&from, &to).unwrap(), node));
        files.all.extend(moved.collect::<Vec<_>>());
        Ok(())
    }

    async fn set_mode(&mut self, _: &RemotePath, _: u32) -> Result<()> {
        failure(ErrorKind::Unsupported)
    }

    async fn set_owner(&mut self, _: &RemotePath, _: (u32, u32)) -> Result<()> {
        failure(ErrorKind::Unsupported)
    }

    async fn read(&mut self, path: &RemotePath, offset: u64) -> Result<Box<dyn RemoteReader>> {
        self.wait().await;
        let files = self.files();
        match files.all.get(&files.target(path)) {
            Some(Node::File(content, _)) => {
                let start = (offset as usize).min(content.len());
                Ok(Box::new(Reader(io::Cursor::new(content[start..].to_vec()))))
            }
            _ => failure(ErrorKind::NotFound),
        }
    }

    async fn write(&mut self, path: &RemotePath, offset: u64) -> Result<Box<dyn RemoteWriter>> {
        self.wait().await;
        let mut files = self.files();
        let path = files.target(path);
        files.check(&path)?;
        if let Some((rival, content)) = files.rival.take() {
            let now = files.now();
            files.all.insert(rival, Node::File(content, now));
        }
        let now = files.now();
        let node = files.all.entry(path.clone()).or_insert_with(|| Node::File(vec![], now));
        let Node::File(content, modified) = node else { return failure(ErrorKind::Server) };
        content.truncate(offset as usize);
        *modified = now;
        Ok(Box::new(Writer { server: self.clone(), path }))
    }
}

struct Reader(io::Cursor<Vec<u8>>);

impl AsyncRead for Reader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(context, buffer)
    }
}

#[async_trait]
impl RemoteReader for Reader {
    async fn finish(self: Box<Self>) -> Result<()> {
        Ok(())
    }

    fn explain(&self, error: io::Error) -> Error {
        Error::new(ErrorKind::Server, error.to_string())
    }
}

struct Writer {
    server: Server,
    path: RemotePath,
}

impl AsyncWrite for Writer {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        if let Some(Node::File(content, _)) = self.server.files().all.get_mut(&self.path) {
            content.extend_from_slice(data);
        }
        Poll::Ready(Ok(data.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[async_trait]
impl RemoteWriter for Writer {
    async fn finish(self: Box<Self>) -> Result<()> {
        Ok(())
    }

    fn explain(&self, error: io::Error) -> Error {
        Error::new(ErrorKind::Server, error.to_string())
    }
}
