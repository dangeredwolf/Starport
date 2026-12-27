//! A server that only exists in memory, for tests of what happens when things go wrong at just the
//! wrong moment.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::{Duration, SystemTime},
};

use async_trait::async_trait;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::{
    Capabilities, Connector, Entry, EntryKind, Error, ErrorKind, Metadata, Purpose, Remote,
    RemotePath, RemoteReader, RemoteWriter, Result, remote::replace_with_backup,
};

#[derive(Clone)]
pub struct File {
    pub contents: Vec<u8>,
    pub modified: SystemTime,
}

#[derive(Default)]
pub struct Files {
    pub files: BTreeMap<String, File>,
    pub folders: BTreeSet<String>,
    /// Lists everything the other way round.
    pub is_reversed: bool,
    /// The connection is lost once the next file that is read gets this far.
    pub cut: Option<usize>,
}

impl Files {
    /// Long ago, so that later changes show.
    pub fn put(&mut self, path: &str, contents: &str, age: u64) {
        let modified = SystemTime::now() - Duration::from_secs(age);
        self.files.insert(path.into(), File { contents: contents.into(), modified });
    }

    pub fn text(&self, path: &str) -> Option<String> {
        Some(String::from_utf8(self.files.get(path)?.contents.clone()).unwrap())
    }

    fn stat(&self, path: &str) -> Result<Metadata> {
        if self.folders.contains(path) {
            return Ok(Metadata::new(EntryKind::Directory));
        }
        let file = self.files.get(path).ok_or_else(|| Error::new(ErrorKind::NotFound, path))?;
        Ok(Metadata {
            size: Some(file.contents.len() as u64),
            modified: Some(file.modified),
            mode: Some(0o644),
            ..Metadata::new(EntryKind::File)
        })
    }

    fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        if self.files.contains_key(to) {
            return Err(Error::new(ErrorKind::AlreadyExists, to));
        }
        let file = self.files.remove(from).ok_or_else(|| Error::new(ErrorKind::NotFound, from))?;
        self.files.insert(to.into(), file);
        Ok(())
    }
}

/// Gets to see each step after it was done, such as `remove /a`, and can make it fail.
type Meddle = dyn FnMut(&mut Files, &str) -> Result<()> + Send;

/// Cannot replace a file in one step.
#[derive(Clone)]
pub struct Fake {
    pub state: Arc<Mutex<Files>>,
    meddle: Arc<Mutex<Meddle>>,
}

impl Fake {
    pub fn new(meddle: impl FnMut(&mut Files, &str) -> Result<()> + Send + 'static) -> Self {
        Self { state: Arc::default(), meddle: Arc::new(Mutex::new(meddle)) }
    }

    fn step<T>(&self, name: &str, act: impl FnOnce(&mut Files) -> Result<T>) -> Result<T> {
        let mut state = self.state.lock().unwrap();
        let done = act(&mut state)?;
        (self.meddle.lock().unwrap())(&mut state, name)?;
        Ok(done)
    }
}

#[async_trait]
impl Connector for Fake {
    async fn open(&self, _: Purpose) -> Result<Box<dyn Remote>> {
        Ok(Box::new(self.clone()))
    }
}

#[async_trait]
impl Remote for Fake {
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
        let state = self.state.lock().unwrap();
        let paths = state.files.keys().chain(&state.folders);
        let mut entries: Vec<_> = paths
            .filter(|path| path.as_str() != "/" && RemotePath::from(path.as_str()).parent() == *dir)
            .map(|path| Entry {
                name: RemotePath::from(path.as_str()).file_name().unwrap().to_vec(),
                metadata: state.stat(path).unwrap(),
            })
            .collect();
        if state.is_reversed {
            entries.reverse();
        }
        Ok(entries)
    }
    async fn stat(&mut self, path: &RemotePath) -> Result<Metadata> {
        self.state.lock().unwrap().stat(&path.to_string())
    }
    async fn resolve(&mut self, path: &RemotePath) -> Result<RemotePath> {
        Ok(path.clone())
    }
    async fn make_dir(&mut self, path: &RemotePath) -> Result<()> {
        self.state.lock().unwrap().folders.insert(path.to_string());
        Ok(())
    }
    async fn remove_file(&mut self, path: &RemotePath) -> Result<()> {
        let path = path.to_string();
        self.step(&format!("remove {path}"), |state| match state.files.remove(&path) {
            Some(_) => Ok(()),
            None => Err(Error::new(ErrorKind::NotFound, path)),
        })
    }
    async fn remove_dir(&mut self, path: &RemotePath) -> Result<()> {
        let inside = format!("{path}/");
        let mut state = self.state.lock().unwrap();
        if state.files.keys().chain(&state.folders).any(|other| other.starts_with(&inside)) {
            return Err(Error::new(ErrorKind::NotEmpty, inside));
        }
        state.folders.remove(&path.to_string());
        Ok(())
    }
    async fn rename(&mut self, from: &RemotePath, to: &RemotePath, replace: bool) -> Result<()> {
        if replace && self.stat(to).await.is_ok() {
            return replace_with_backup(self, from, to).await;
        }
        let (from, to) = (from.to_string(), to.to_string());
        self.step(&format!("rename {from} {to}"), |state| state.rename(&from, &to))
    }
    async fn replace_at_once(&mut self, from: &RemotePath, to: &RemotePath) -> Result<bool> {
        match self.stat(to).await.is_ok() {
            true => Ok(false),
            false => self.rename(from, to, false).await.map(|()| true),
        }
    }
    async fn set_mode(&mut self, _: &RemotePath, _: u32) -> Result<()> {
        Ok(())
    }
    async fn set_owner(&mut self, _: &RemotePath, _: (u32, u32)) -> Result<()> {
        Ok(())
    }
    async fn check_same_owner(&mut self, path: &RemotePath, other: &RemotePath) -> Result<()> {
        self.step(&format!("compare owners {path} {other}"), |_| Ok(()))
    }
    async fn read(&mut self, path: &RemotePath, offset: u64) -> Result<Box<dyn RemoteReader>> {
        let path = path.to_string();
        let (contents, cut) = self.step(&format!("read {path}"), |state| {
            let file = state.files.get(&path);
            let file = file.ok_or_else(|| Error::new(ErrorKind::NotFound, &*path))?;
            Ok((file.contents.clone(), state.cut.take()))
        })?;
        let data = contents[offset as usize..cut.unwrap_or(contents.len())].into();
        let is_cut = cut.is_some();
        Ok(Box::new(Stream { fake: self.clone(), path, data, is_cut, has_waited: false }))
    }
    async fn write(&mut self, path: &RemotePath, offset: u64) -> Result<Box<dyn RemoteWriter>> {
        let (path, now) = (path.to_string(), SystemTime::now());
        let mut state = self.state.lock().unwrap();
        let file = File { contents: vec![], modified: now };
        state.files.entry(path.clone()).or_insert(file).contents.truncate(offset as usize);
        let fake = self.clone();
        Ok(Box::new(Stream { fake, path, data: vec![], is_cut: false, has_waited: false }))
    }
}

struct Stream {
    fake: Fake,
    path: String,
    data: Vec<u8>,
    is_cut: bool,
    has_waited: bool,
}

#[async_trait]
impl RemoteReader for Stream {
    async fn finish(self: Box<Self>) -> Result<()> {
        Ok(())
    }
    fn explain(&self, error: io::Error) -> Error {
        Error::lost(error.to_string())
    }
}

#[async_trait]
impl RemoteWriter for Stream {
    async fn finish(self: Box<Self>) -> Result<()> {
        Ok(())
    }
    fn explain(&self, error: io::Error) -> Error {
        Error::lost(error.to_string())
    }
}

impl AsyncRead for Stream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.is_cut && self.data.is_empty() {
            // Lets what has arrived get to the disk first.
            if !std::mem::replace(&mut self.has_waited, true) {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            return Poll::Ready(Err(io::ErrorKind::ConnectionReset.into()));
        }
        let length = self.data.len().min(buf.remaining());
        buf.put_slice(&self.data.drain(..length).collect::<Vec<_>>());
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let mut state = self.fake.state.lock().unwrap();
        if let Some(file) = state.files.get_mut(&self.path) {
            file.contents.extend_from_slice(data);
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
