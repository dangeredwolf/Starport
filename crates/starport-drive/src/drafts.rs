//! Files that were written to, until the server has them.
//!
//! Apps write in pieces, in any order, and take their time. Servers mostly want a file as a whole. So
//! everything goes to a file on this computer first, and is uploaded once nobody has written to it for a
//! moment. Unlike a real network drive, this means that an app is done before the server has the file. What
//! couldn't be uploaded stays here until it can be, also when Starport quits.

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

use serde::{Deserialize, Serialize};
use starport_core::{Error, ErrorKind, Fingerprint, Metadata, RemotePath, Result, Tally};
use starport_text::text;
use tokio::{sync::watch, time::Instant};

#[cfg(windows)]
use std::io::{Read, Seek, Write};

use crate::lock;

/// How long to wait before a file is uploaded.
#[derive(Debug, Clone, Copy)]
pub struct Pace {
    /// After it was closed. Apps like to rename files at that point, or go on with them.
    pub closed: Duration,
    /// After it was created with nothing in it, which may be all there is to it.
    pub empty: Duration,
    /// After the last piece, if nothing tells whether it was closed.
    pub open: Duration,
    /// After the first failure. Doubles with each one.
    pub retry: Duration,
    /// How long to keep a file once the server has it. Apps that write to it again do not have to wait
    /// for it to be downloaded then.
    pub keep: Duration,
}

impl Default for Pace {
    fn default() -> Self {
        Self {
            closed: Duration::from_secs(1),
            empty: Duration::from_secs(4),
            open: Duration::from_secs(30),
            retry: Duration::from_secs(5),
            keep: Duration::from_secs(60),
        }
    }
}

const LONGEST_PAUSE: Duration = Duration::from_secs(120);

pub struct Draft {
    pub id: u64,
    /// Without an extension.
    file: PathBuf,
    state: Mutex<State>,
    /// Counts what makes an upload that is going on pointless.
    version: watch::Sender<u64>,
    /// Held while it is being uploaded.
    pub sending: tokio::sync::Mutex<()>,
}

pub struct State {
    pub path: RemotePath,
    /// The version on the server that this replaces. `None` if there should not be one.
    pub base: Option<Fingerprint>,
    /// As wanted by whoever created it.
    pub mode: Option<u32>,
    /// An empty file of ours on the server that others may still be able to read.
    pub exposed: Option<Metadata>,
    pub size: u64,
    pub modified: SystemTime,
    /// Tells apart those who create a file at the same time.
    pub verifier: Option<[u8; 8]>,
    /// Whether the server lacks something that is in here.
    pub is_dirty: bool,
    is_closed: bool,
    /// Recovery would upload this file. Invalidate the record before changing any bytes.
    ready_on_disk: bool,
    touched: Instant,
    /// The file was deleted, or this is not needed any more.
    pub is_gone: bool,
    pub phase: Phase,
    failures: u32,
}

#[derive(Clone)]
pub enum Phase {
    Resting,
    Sending(Arc<Tally>),
    /// It will be tried again by itself.
    Waiting(Instant, Error),
    /// It will not.
    Refused(Error),
    /// Interrupted saves can be exported or discarded, but never retried as complete.
    Incomplete(Error),
}

/// A draft at the time when its upload began.
pub struct Outgoing {
    pub path: RemotePath,
    pub base: Option<Fingerprint>,
    pub mode: Option<u32>,
    pub tally: Arc<Tally>,
}

/// What is written down next to a file, once it is complete.
#[derive(Serialize, Deserialize)]
struct Record {
    path: Vec<u8>,
    base: Option<String>,
    mode: Option<u32>,
    #[serde(default)]
    incomplete: bool,
    size: Option<u64>,
}

impl Draft {
    pub fn create(storage: &Path, path: RemotePath, base: Option<Fingerprint>) -> io::Result<Self> {
        let id = rand::random::<u64>() >> 1;
        let draft = Self::new(id, storage, path, base);
        fs::File::create_new(draft.content())?;
        Ok(draft)
    }

    fn new(id: u64, storage: &Path, path: RemotePath, base: Option<Fingerprint>) -> Self {
        let state = State {
            path,
            base,
            mode: None,
            exposed: None,
            size: 0,
            modified: whole_seconds(SystemTime::now()),
            verifier: None,
            is_dirty: false,
            is_closed: false,
            ready_on_disk: false,
            touched: Instant::now(),
            is_gone: false,
            phase: Phase::Resting,
            failures: 0,
        };
        Self {
            id,
            file: storage.join(format!("{id:016x}")),
            state: Mutex::new(state),
            version: watch::Sender::new(0),
            sending: tokio::sync::Mutex::default(),
        }
    }

    /// Those that were complete, but did not get to the server. Anything else is of no use to anybody.
    pub fn restore(storage: &Path) -> io::Result<Vec<Self>> {
        let mut drafts = Vec::new();
        for entry in fs::read_dir(storage)? {
            let content = entry?.path();
            match content.extension().and_then(|extension| extension.to_str()) {
                Some("data") => {}
                Some("part" | "starport-part") => {
                    fs::remove_file(content)?;
                    continue;
                }
                _ => continue,
            }
            match Self::load(storage, &content) {
                Ok(draft) => drafts.push(draft),
                Err(error) if error.kind() == io::ErrorKind::NotFound => fs::remove_file(content)?,
                // It may still contain somebody's work.
                Err(error) => {
                    tracing::warn!(%error, file = %content.display(), "cannot be restored")
                }
            }
        }
        Ok(drafts)
    }

    fn load(storage: &Path, content: &Path) -> io::Result<Self> {
        let invalid = |message: String| io::Error::new(io::ErrorKind::InvalidData, message);
        let record: Record = serde_json::from_slice(&fs::read(content.with_extension("json"))?)?;
        let id = content.file_stem().and_then(|stem| stem.to_str());
        let id = id.and_then(|id| u64::from_str_radix(id, 16).ok());
        let id = id.ok_or_else(|| invalid("not a name that was given by us".into()))?;
        let base = record.base.map(|base| base.parse()).transpose();
        let base = base.map_err(|error: Error| invalid(error.message))?;
        let draft = Self::new(id, storage, RemotePath::new(record.path), base);
        let metadata = fs::metadata(content)?;
        let mut state = draft.state();
        state.size = metadata.len();
        state.modified = whole_seconds(metadata.modified()?);
        state.mode = record.mode;
        state.is_dirty = true;
        state.is_closed = true;
        if record.incomplete || record.size.is_some_and(|size| size != metadata.len()) {
            state.phase = Phase::Incomplete(Error::new(
                ErrorKind::LocalIo,
                text!("saving this file was interrupted"),
            ));
        } else {
            state.ready_on_disk = true;
        }
        drop(state);
        Ok(draft)
    }

    pub fn state(&self) -> std::sync::MutexGuard<'_, State> {
        lock(&self.state)
    }

    pub fn path(&self) -> RemotePath {
        self.state().path.clone()
    }

    pub fn content(&self) -> PathBuf {
        self.file.with_extension("data")
    }

    /// From now on, this survives when Starport quits, unless the server has all of it already.
    pub fn save(&self) -> Result<()> {
        let mut state = self.state();
        if state.is_gone {
            return Ok(());
        }
        if !state.is_dirty {
            self.remove_record();
            state.ready_on_disk = false;
            return Ok(());
        }
        // A new file can be recovered even before close, but an unfinished
        // replacement must not overwrite a good copy on the server.
        let incomplete = matches!(state.phase, Phase::Incomplete(_))
            || (state.base.is_some() && !state.is_closed);
        self.store(&state, incomplete).map_err(|error| {
            Error::new(ErrorKind::LocalIo, text!("cannot save a file: {error}"))
        })?;
        state.ready_on_disk = !incomplete;
        Ok(())
    }

    fn store(&self, state: &State, incomplete: bool) -> io::Result<()> {
        use std::io::Write;
        let record = Record {
            path: state.path.as_bytes().into(),
            base: state.base.map(|base| base.to_string()),
            mode: state.mode,
            incomplete,
            size: Some(state.size),
        };
        // Persist the data before publishing its recovery record. In the other
        // direction, invalidate a complete record before modifying any bytes.
        let content = fs::OpenOptions::new().write(true).open(self.content())?;
        content.sync_all()?;
        let part = self.file.with_extension("part");
        let mut next = fs::File::create(&part)?;
        next.write_all(&serde_json::to_vec(&record)?)?;
        next.sync_all()?;
        drop(next);
        fs::rename(&part, self.file.with_extension("json"))?;
        #[cfg(unix)]
        fs::File::open(self.file.parent().unwrap())?.sync_all()?;
        Ok(())
    }

    /// The server should not get it, so there is nothing to go on with after quitting.
    pub fn unsave(&self) {
        let mut state = self.state();
        self.remove_record();
        state.ready_on_disk = false;
    }

    fn remove_record(&self) {
        let _ = fs::remove_file(self.file.with_extension("json"));
    }

    pub fn remove(&self) {
        self.remove_unless(|_| false);
    }

    /// The same, but nobody can write to it between finding out and removing it. Returns whether it is gone.
    pub fn remove_unless(&self, is_needed: impl FnOnce(&State) -> bool) -> bool {
        let mut state = self.state();
        if is_needed(&state) {
            return false;
        }
        state.is_gone = true;
        drop(state);
        self.interrupt();
        for extension in ["json", "data"] {
            let _ = fs::remove_file(self.file.with_extension(extension));
        }
        true
    }

    /// `None` if this is gone, and whoever wants it has to look for it again. The same goes for the others.
    pub fn read(&self, offset: u64, count: u64) -> io::Result<Option<Vec<u8>>> {
        let state = self.state();
        if state.is_gone {
            return Ok(None);
        }
        let count = count.min(state.size.saturating_sub(offset)) as usize;
        let file = fs::File::open(self.content())?;
        drop(state);
        let mut data = vec![0; count];
        read_at(&file, &mut data, offset)?;
        Ok(Some(data))
    }

    pub fn write(&self, offset: u64, data: &[u8]) -> io::Result<Option<()>> {
        self.edit(|file, size| {
            write_at(file, data, offset)?;
            Ok(size.max(offset + data.len() as u64))
        })
    }

    pub fn resize(&self, size: u64) -> io::Result<Option<()>> {
        self.edit(|file, _| file.set_len(size).map(|()| size))
    }

    /// `edit` gets to know the size, and returns the new one.
    fn edit(&self, edit: impl FnOnce(&fs::File, u64) -> io::Result<u64>) -> io::Result<Option<()>> {
        let mut state = self.state();
        if state.is_gone {
            return Ok(None);
        }
        if state.ready_on_disk {
            self.store(&state, true)?;
            state.ready_on_disk = false;
        }
        self.interrupt();
        let file = fs::OpenOptions::new().write(true).open(self.content())?;
        state.size = edit(&file, state.size)?;
        state.written();
        Ok(Some(()))
    }

    fn interrupt(&self) {
        self.version.send_modify(|version| *version += 1);
    }

    /// Waits until it is not being uploaded any more. It will not be for as long as the result is there.
    pub async fn stop(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.interrupt();
        self.sending.lock().await
    }

    /// Starts an upload of what is there now. Also returns what tells when that is pointless.
    pub fn begin(&self, pace: &Pace) -> Option<(Outgoing, watch::Receiver<u64>)> {
        if self.due(pace)? > Instant::now() {
            return None;
        }
        let mut state = self.state();
        let tally = Arc::<Tally>::default();
        state.phase = Phase::Sending(tally.clone());
        let outgoing =
            Outgoing { path: state.path.clone(), base: state.base, mode: state.mode, tally };
        Some((outgoing, self.version.subscribe()))
    }

    /// An upload has come to nothing, but not because it failed.
    pub fn rest(&self) {
        self.state().phase = Phase::Resting;
    }

    /// Whether it is only here for somebody who might want to write to it again.
    pub fn is_spare(&self, pace: &Pace) -> bool {
        let state = self.state();
        !state.is_dirty && state.base.is_some() && state.touched.elapsed() > pace.keep
    }

    /// When it should be uploaded. `None` if not before something else happens.
    pub fn due(&self, pace: &Pace) -> Option<Instant> {
        let state = self.state();
        if !state.is_dirty || state.is_gone {
            return None;
        }
        let quiet = match state.phase {
            Phase::Sending(_) | Phase::Refused(_) | Phase::Incomplete(_) => return None,
            Phase::Waiting(until, _) => return Some(until),
            Phase::Resting if state.is_closed => pace.closed,
            Phase::Resting if state.size == 0 => pace.empty,
            Phase::Resting => pace.open,
        };
        Some(state.touched + quiet)
    }

    /// Try again now if that was going to happen anyway, or even if it was not.
    pub fn hurry(&self, even_refused: bool) {
        let mut state = self.state();
        let is_refused = matches!(state.phase, Phase::Refused(_));
        if matches!(state.phase, Phase::Waiting(..)) || is_refused && even_refused {
            state.phase = Phase::Waiting(Instant::now(), Error::new(ErrorKind::Cancelled, ""));
        }
    }

    pub fn failed(&self, error: Error, pace: &Pace) {
        let mut state = self.state();
        state.phase = if error.is_transient() {
            let pause = pace.retry.saturating_mul(1 << state.failures.min(6)).min(LONGEST_PAUSE);
            state.failures += 1;
            Phase::Waiting(Instant::now() + pause, error)
        } else {
            Phase::Refused(error)
        };
    }
}

impl State {
    pub fn written(&mut self) {
        // The same for everything that is written at once. Each time this changes, the system throws away
        // what it knows about the content.
        if self.is_closed || !self.is_dirty {
            self.modified = whole_seconds(SystemTime::now());
        }
        self.is_dirty = true;
        self.is_closed = false;
        self.touched = Instant::now();
        if let Phase::Refused(_) | Phase::Waiting(..) | Phase::Incomplete(_) = self.phase {
            self.phase = Phase::Resting;
        }
    }

    /// The app has closed it, or wants to be sure that nothing gets lost.
    pub fn close(&mut self) {
        self.is_closed = true;
        self.touched = Instant::now();
    }

    pub fn sent(&mut self, base: Fingerprint, is_all: bool) {
        self.base = Some(base);
        self.is_dirty = !is_all;
        self.failures = 0;
        self.phase = Phase::Resting;
        self.touched = Instant::now();
    }
}

#[cfg(unix)]
fn read_at(file: &fs::File, data: &mut [u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, data, offset)
}

#[cfg(unix)]
fn write_at(file: &fs::File, data: &[u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, data, offset)
}

/// Nobody else uses the same `file`, so it does not matter that this moves where it is at.
#[cfg(windows)]
fn read_at(mut file: &fs::File, data: &mut [u8], offset: u64) -> io::Result<()> {
    file.seek(io::SeekFrom::Start(offset))?;
    file.read_exact(data)
}

#[cfg(windows)]
fn write_at(mut file: &fs::File, data: &[u8], offset: u64) -> io::Result<()> {
    file.seek(io::SeekFrom::Start(offset))?;
    file.write_all(data)
}

pub fn whole_seconds(time: SystemTime) -> SystemTime {
    let since = time.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
    SystemTime::UNIX_EPOCH + Duration::from_secs(since.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_complete_files_survive() {
        let dir = tempfile::tempdir().unwrap();
        let base: Fingerprint = "3@1000000000".parse().unwrap();
        let done = Draft::create(dir.path(), RemotePath::new(b"/caf\xe9"), Some(base)).unwrap();
        done.write(0, b"hello").unwrap();
        done.state().close();
        done.save().unwrap();
        let half = Draft::create(dir.path(), "/half".into(), None).unwrap();
        half.write(0, b"hel").unwrap();

        let restored = Draft::restore(dir.path()).unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].path(), RemotePath::new(b"/caf\xe9"));
        assert_eq!(restored[0].state().base, Some(base));
        assert_eq!(restored[0].read(1, 100).unwrap().unwrap(), b"ello");
        assert!(restored[0].due(&Pace::default()).is_some());
        assert!(!half.content().exists());
        restored[0].remove();
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn interrupted_rewrites_and_truncated_files_are_held_for_recovery() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["/edited", "/truncated"] {
            let draft =
                Draft::create(dir.path(), name.into(), Some("3@1000000000".parse().unwrap()))
                    .unwrap();
            draft.write(0, b"hello").unwrap();
            draft.state().close();
            draft.save().unwrap();
            if name == "/edited" {
                // The length need not change during a second save.
                draft.write(0, b"HE").unwrap();
            } else {
                fs::write(draft.content(), b"h").unwrap();
            }
        }
        let restored = Draft::restore(dir.path()).unwrap();
        assert_eq!(restored.len(), 2);
        for draft in restored {
            draft.hurry(true);
            assert_eq!(draft.due(&Pace::default()), None);
            assert!(matches!(draft.state().phase, Phase::Incomplete(_)));
            draft.save().unwrap();
        }
        for draft in Draft::restore(dir.path()).unwrap() {
            assert!(matches!(draft.state().phase, Phase::Incomplete(_)));
        }
    }

    #[tokio::test]
    async fn is_only_let_go_of_if_nobody_has_written_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let draft = Draft::create(dir.path(), "/a".into(), None).unwrap();
        let record = draft.content().with_extension("json");
        draft.write(0, b"x").unwrap().unwrap();
        draft.save().unwrap();
        assert!(!draft.remove_unless(|state| state.is_dirty));
        assert!(draft.content().exists() && record.exists());

        draft.state().sent("1@1000000000".parse().unwrap(), true);
        draft.save().unwrap();
        assert!(!record.exists(), "the server has it");
        draft.write(1, b"y").unwrap().unwrap();
        draft.save().unwrap();
        assert!(record.exists(), "but not that");

        draft.state().is_dirty = false;
        assert!(draft.remove_unless(|state| state.is_dirty));
        assert_eq!(draft.write(0, b"z").unwrap(), None);
        assert_eq!(draft.resize(0).unwrap(), None);
        assert_eq!(draft.read(0, 1).unwrap(), None);
        draft.save().unwrap();
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn waits_until_nobody_writes() {
        let dir = tempfile::tempdir().unwrap();
        let pace = Pace::default();
        let draft = Draft::create(dir.path(), "/a".into(), None).unwrap();
        assert_eq!(draft.due(&pace), None, "nothing was written");
        draft.write(3, b"x").unwrap();
        assert_eq!(draft.read(0, 9).unwrap().unwrap(), b"\0\0\0x");
        let open = draft.due(&pace).unwrap();
        draft.state().close();
        assert!(draft.due(&pace).unwrap() < open);
        draft.failed(Error::new(ErrorKind::PermissionDenied, "no"), &pace);
        assert_eq!(draft.due(&pace), None, "that would not help");
        draft.resize(1).unwrap();
        assert!(draft.due(&pace).is_some(), "but this is something else");
        draft.failed(Error::new(ErrorKind::ConnectionLost, "oh"), &pace);
        assert!(draft.due(&pace).unwrap() > Instant::now());
        draft.hurry(false);
        assert!(draft.due(&pace).unwrap() <= Instant::now());
    }
}
