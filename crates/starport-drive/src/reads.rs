//! Reading files piece by piece, the way apps do, from servers that would rather send all of it.
//!
//! Whoever reads one piece mostly goes on with the next. So the file keeps arriving for a while after the
//! last piece that was asked for, and stops when nobody comes for more. The system remembers what it
//! was given, so all that is kept here is what it is about to ask for.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed},
    },
    time::{Duration, SystemTime},
};

use starport_client::{Client, FileItem, detach};
use starport_core::{Error, ErrorKind, Metadata, RemotePath, Result};
use starport_text::text;
use tokio::{
    sync::{Notify, watch},
    time::Instant,
};

use crate::lock;

/// What is kept and handed out at once.
const BLOCK: u64 = 128 * 1024;
/// Everything that is kept, of all files together.
const LIMIT: usize = 128 * 1024 * 1024;
/// How far to go on after the first piece. Many apps only look at the beginning of a file. Doubles
/// for as long as they keep coming back.
const FIRST_LEAD: u64 = 512 * 1024;
const LONGEST_LEAD: u64 = 16 * 1024 * 1024;
/// It is faster to wait for what is on its way than to start anew closer to it.
const REACH: u64 = 2 * 1024 * 1024;
/// How long to keep a connection for somebody who may be back.
const LINGER: Duration = Duration::from_secs(3);
/// For each file, as some apps read from both ends.
const STREAMS: usize = 2;
const TRIES: u32 = 4;

/// Tells one version of a file from another, as far as a listing can.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Version {
    pub size: u64,
    pub modified: Option<SystemTime>,
}

impl Version {
    /// Whether `metadata` is about the same version. Listings may leave out the seconds.
    pub fn is(&self, metadata: &Metadata) -> bool {
        metadata.size.is_none_or(|size| size == self.size)
            && is_same_time(self.modified, metadata.modified)
    }

    pub fn is_listed(&self, item: &FileItem) -> bool {
        item.size.is_none_or(|size| size == self.size) && is_same_time(self.modified, item.modified)
    }
}

/// Some listings leave out the seconds, or all but the day once a file is old, or are in the server's own
/// time. The size will have to do then.
pub fn is_same_time(a: Option<SystemTime>, b: Option<SystemTime>) -> bool {
    let (Some(a), Some(b)) = (a, b) else { return true };
    let seconds = |time: SystemTime| {
        time.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_secs()
    };
    let (a, b) = (seconds(a), seconds(b));
    a == b || ((a % 60 == 0 || b % 60 == 0) && a.abs_diff(b) < 26 * 60 * 60)
}

pub struct Reads {
    client: Arc<Client>,
    files: Mutex<HashMap<RemotePath, Arc<File>>>,
    kept: Arc<AtomicUsize>,
    clock: Arc<AtomicU64>,
}

/// One version of one file.
struct File {
    path: RemotePath,
    version: Version,
    state: Mutex<State>,
    /// Something has arrived, or never will.
    news: watch::Sender<u64>,
    kept: Arc<AtomicUsize>,
    clock: Arc<AtomicU64>,
}

#[derive(Default)]
struct State {
    blocks: HashMap<u64, Block>,
    streams: Vec<Arc<Stream>>,
    /// Why the last one ended, unless something has arrived since.
    failure: Option<Error>,
}

struct Block {
    data: Arc<Vec<u8>>,
    used: u64,
}

struct Stream {
    /// The block that arrives next.
    next: AtomicU64,
    /// How far somebody is waiting for it, in bytes.
    needed: AtomicU64,
    /// How far to go in case they want more.
    wanted: AtomicU64,
    lead: AtomicU64,
    wake: Notify,
    is_stopped: std::sync::atomic::AtomicBool,
}

impl Drop for File {
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(|poisoned| poisoned.into_inner());
        let bytes: usize = state.blocks.values().map(|block| block.data.len()).sum();
        self.kept.fetch_sub(bytes, Relaxed);
    }
}

impl Reads {
    pub fn new(client: Arc<Client>) -> Self {
        Self { client, files: Mutex::default(), kept: Arc::default(), clock: Arc::default() }
    }

    /// Reads up to `count` bytes. There may be fewer if the rest is not here by the `deadline`, and none
    /// at the end of the file. `Ok(None)` if there is nothing yet.
    pub async fn read(
        &self,
        path: &RemotePath,
        version: Version,
        offset: u64,
        count: u64,
        deadline: Instant,
    ) -> Result<Option<Vec<u8>>> {
        let end = offset.saturating_add(count).min(version.size);
        if offset >= end {
            return Ok(Some(Vec::new()));
        }
        let file = self.file(path, version);
        let mut news = file.news.subscribe();
        let mut result = Vec::with_capacity((end - offset) as usize);
        let mut has_asked = false;
        loop {
            news.borrow_and_update();
            let missing = file.copy(offset, end, &mut result);
            if missing.is_none() {
                file.follow(offset, end);
                break;
            }
            if let Some(error) = file.failure(has_asked) {
                if result.is_empty() {
                    return Err(error);
                }
                break;
            }
            file.ask(&self.client, offset + result.len() as u64, end);
            has_asked = true;
            if tokio::time::timeout_at(deadline, news.changed()).await.is_err() {
                file.copy(offset, end, &mut result);
                break;
            }
        }
        self.tidy();
        Ok((!result.is_empty()).then_some(result))
    }

    fn file(&self, path: &RemotePath, version: Version) -> Arc<File> {
        let mut files = lock(&self.files);
        if let Some(file) = files.get(path) {
            if file.version == version {
                return file.clone();
            }
            file.stop();
        }
        let file = Arc::new(File {
            path: path.clone(),
            version,
            state: Mutex::default(),
            news: watch::Sender::new(0),
            kept: self.kept.clone(),
            clock: self.clock.clone(),
        });
        files.insert(path.clone(), file.clone());
        file
    }

    /// Something else is there now, or nothing.
    pub fn forget(&self, path: &RemotePath) {
        lock(&self.files).retain(|other, file| {
            let is_kept = !other.is_inside(path);
            if !is_kept {
                file.stop();
            }
            is_kept
        });
    }

    /// Lets go of what was used the longest time ago, if it is too much.
    fn tidy(&self) {
        if self.kept.load(Relaxed) <= LIMIT {
            return;
        }
        let mut files = lock(&self.files);
        let mut ages: Vec<_> = files
            .values()
            .flat_map(|file| {
                let state = lock(&file.state);
                state
                    .blocks
                    .values()
                    .map(|block| (block.used, block.data.len()))
                    .collect::<Vec<_>>()
            })
            .collect();
        ages.sort_unstable();
        let mut excess = self.kept.load(Relaxed).saturating_sub(LIMIT / 4 * 3);
        let oldest = ages.iter().find(|(_, length)| {
            excess = excess.saturating_sub(*length);
            excess == 0
        });
        let Some((oldest, _)) = oldest.copied() else { return };
        files.retain(|_, file| {
            let mut state = lock(&file.state);
            state.blocks.retain(|_, block| {
                let is_kept = block.used > oldest;
                if !is_kept {
                    self.kept.fetch_sub(block.data.len(), Relaxed);
                }
                is_kept
            });
            !state.blocks.is_empty() || !state.streams.is_empty()
        });
    }
}

impl File {
    fn now(&self) -> u64 {
        self.clock.fetch_add(1, Relaxed)
    }

    /// Adds what is here, from where `result` ends. Returns from where on something is missing.
    fn copy(&self, offset: u64, end: u64, result: &mut Vec<u8>) -> Option<u64> {
        let mut state = lock(&self.state);
        loop {
            let at = offset + result.len() as u64;
            if at >= end {
                return None;
            }
            let Some(block) = state.blocks.get_mut(&(at / BLOCK)) else { return Some(at) };
            block.used = self.now();
            let start = (at % BLOCK) as usize;
            let stop = block.data.len().min(start + (end - at) as usize);
            result.extend_from_slice(&block.data[start..stop]);
        }
    }

    /// Whoever has not asked yet starts anew.
    fn failure(&self, has_asked: bool) -> Option<Error> {
        let mut state = lock(&self.state);
        if !has_asked {
            state.failure = None;
        }
        state.failure.clone()
    }

    /// Somebody has got everything they wanted, and will probably want what comes next.
    fn follow(&self, offset: u64, end: u64) {
        let state = lock(&self.state);
        let behind = |stream: &&Arc<Stream>| offset / BLOCK < stream.next.load(Relaxed);
        let closest =
            state.streams.iter().filter(behind).min_by_key(|stream| stream.next.load(Relaxed));
        if let Some(stream) = closest {
            stream.want(end, self.version.size);
        }
    }

    /// Sees to it that what is at `from` arrives.
    fn ask(self: &Arc<Self>, client: &Arc<Client>, from: u64, end: u64) {
        let mut state = lock(&self.state);
        let block = from / BLOCK;
        let on_its_way = state.streams.iter().find(|stream| {
            let next = stream.next.load(Relaxed);
            next <= block && (block - next) * BLOCK <= REACH
        });
        if let Some(stream) = on_its_way {
            stream.needed.fetch_max(end, Relaxed);
            stream.want(end, self.version.size);
            return;
        }
        if state.streams.len() >= STREAMS {
            // If somebody is waiting for each of them, this is asked again as soon as something arrives.
            let is_free = |stream: &Arc<Stream>| {
                stream.next.load(Relaxed) * BLOCK >= stream.needed.load(Relaxed)
            };
            let Some(free) = state.streams.iter().position(is_free) else { return };
            state.streams.remove(free).stop();
        }
        let stream = Arc::new(Stream {
            next: AtomicU64::new(block),
            needed: AtomicU64::new(end),
            wanted: AtomicU64::new((end + FIRST_LEAD).min(self.version.size)),
            lead: AtomicU64::new(FIRST_LEAD),
            wake: Notify::new(),
            is_stopped: false.into(),
        });
        state.streams.push(stream.clone());
        let (file, client) = (self.clone(), client.clone());
        detach(async move {
            let result = client.note(file.receive(&client, &stream).await);
            let mut state = lock(&file.state);
            state.streams.retain(|other| !Arc::ptr_eq(other, &stream));
            if let Err(error) = result
                && !stream.is_stopped.load(Relaxed)
            {
                state.failure = Some(error);
            }
            drop(state);
            file.news.send_modify(|news| *news += 1);
        });
    }

    async fn receive(&self, client: &Client, stream: &Stream) -> Result<()> {
        let mut failures = 0;
        loop {
            let before = stream.next.load(Relaxed);
            let Err(error) = self.receive_once(client, stream).await else { return Ok(()) };
            failures = if stream.next.load(Relaxed) > before { 1 } else { failures + 1 };
            if !error.is_transient() || failures >= TRIES || stream.is_stopped.load(Relaxed) {
                return Err(error);
            }
            tracing::debug!(%error, path = %self.path, "reading was interrupted");
            tokio::time::sleep(Duration::from_millis(250 << failures)).await;
        }
    }

    async fn receive_once(&self, client: &Client, stream: &Stream) -> Result<()> {
        let session = client.session().for_drive();
        let start = stream.next.load(Relaxed) * BLOCK;
        let (metadata, mut source) = session.stream(&self.path, start).await?;
        if !self.version.is(&metadata) {
            source.abandon().await;
            return Err(self.changed());
        }
        loop {
            let block = stream.next.load(Relaxed);
            let start = block * BLOCK;
            if start >= self.version.size {
                return source.finish().await;
            }
            // Others may have got there by themselves.
            let is_known = lock(&self.state).blocks.contains_key(&block);
            if is_known || !stream.is_wanted(start).await {
                source.abandon().await;
                return Ok(());
            }
            let mut data = vec![0; BLOCK.min(self.version.size - start) as usize];
            let mut filled = 0;
            while filled < data.len() {
                match source.read(&mut data[filled..]).await? {
                    // It was longer when we looked.
                    0 => return Err(self.changed()),
                    read => filled += read,
                }
            }
            let mut state = lock(&self.state);
            self.kept.fetch_add(data.len(), Relaxed);
            let block = Block { data: Arc::new(data), used: self.now() };
            if let Some(old) = state.blocks.insert(start / BLOCK, block) {
                self.kept.fetch_sub(old.data.len(), Relaxed);
            }
            state.failure = None;
            stream.next.fetch_add(1, Relaxed);
            drop(state);
            self.news.send_modify(|news| *news += 1);
        }
    }

    fn changed(&self) -> Error {
        let message = text!("{path} was changed on the server in the meantime", path = self.path);
        Error::new(ErrorKind::RemoteChanged, message)
    }

    fn stop(&self) {
        lock(&self.state).streams.iter().for_each(|stream| stream.stop());
    }
}

impl Stream {
    /// Goes on for a while after `end`, and for longer each time.
    fn want(&self, end: u64, size: u64) {
        let lead = self.lead.load(Relaxed);
        // Several pieces are asked for at once, so this is not about each of them.
        if end + lead / 2 > self.wanted.load(Relaxed) {
            let lead = (lead * 2).min(LONGEST_LEAD);
            self.lead.store(lead, Relaxed);
            self.wanted.fetch_max((end + lead).min(size), Relaxed);
            self.wake.notify_one();
        }
    }

    /// Waits for a while if it is not.
    async fn is_wanted(&self, position: u64) -> bool {
        let until = Instant::now() + LINGER;
        loop {
            if self.is_stopped.load(Relaxed) {
                return false;
            }
            if position < self.wanted.load(Relaxed) {
                return true;
            }
            if tokio::time::timeout_at(until, self.wake.notified()).await.is_err() {
                return false;
            }
        }
    }

    fn stop(&self) {
        self.is_stopped.store(true, Relaxed);
        self.wake.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_may_be_rounded() {
        let at = |seconds| Some(SystemTime::UNIX_EPOCH + Duration::from_millis(seconds));
        assert!(is_same_time(at(90_000), at(90_500)), "within a second");
        assert!(is_same_time(at(60_000), at(119_000)), "a listing without seconds");
        assert!(!is_same_time(at(61_000), at(119_000)));
        assert!(!is_same_time(at(60_000), at(1_000_000_000)));
        assert!(is_same_time(None, at(1)));
    }
}
