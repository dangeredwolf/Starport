//! How far along an operation is, and which files it is done with.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    hash::Hash,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
};

use super::{
    Problem,
    journal::{Done, Journal, Log, Note, NoteKind, Place, Trail},
    names::FolderNames,
};
use crate::{Fingerprint, Progress, RemotePath};

/// How far along something is. While `counted` is false the totals are still growing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Totals {
    pub files: u64,
    pub files_done: u64,
    pub bytes: u64,
    pub bytes_done: u64,
    pub counted: bool,
}

/// Kept up to date by the operation it is given to, and cheap to read from anywhere.
#[derive(Debug, Default)]
pub struct Tally {
    files: AtomicU64,
    pub(super) files_done: AtomicU64,
    bytes: AtomicU64,
    bytes_done: AtomicU64,
    pub(super) counted: AtomicBool,
    last: AtomicU64,
    /// The files that are on their way, by when they were begun.
    current: Mutex<BTreeMap<u64, Arc<Current>>>,
    pub(super) problems: Arc<Mutex<Vec<Problem>>>,
}

/// A file that is on its way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileProgress {
    pub path: String,
    pub size: u64,
    pub done: u64,
}

#[derive(Debug)]
struct Current {
    path: String,
    size: AtomicU64,
    done: AtomicU64,
}

impl Tally {
    /// Goes on from where something was when it was last seen, until it is counted again.
    pub fn resume_from(&self, totals: &Totals) {
        self.files.store(totals.files, Relaxed);
        self.files_done.store(totals.files_done, Relaxed);
        self.bytes.store(totals.bytes, Relaxed);
        self.bytes_done.store(totals.bytes_done, Relaxed);
        self.counted.store(totals.counted, Relaxed);
    }

    /// The files that are on their way right now.
    pub fn current(&self) -> Vec<FileProgress> {
        let current = self.current.lock().unwrap();
        let progress = |file: &Arc<Current>| FileProgress {
            path: file.path.clone(),
            size: file.size.load(Relaxed),
            done: file.done.load(Relaxed),
        };
        current.values().map(progress).collect()
    }

    /// What did not work out so far.
    pub fn problems(&self) -> Vec<Problem> {
        self.problems.lock().unwrap().clone()
    }

    pub fn totals(&self) -> Totals {
        Totals {
            files: self.files.load(Relaxed),
            files_done: self.files_done.load(Relaxed),
            bytes: self.bytes.load(Relaxed),
            bytes_done: self.bytes_done.load(Relaxed),
            counted: self.counted.load(Relaxed),
        }
    }

    pub(super) fn reset(&self) {
        for counter in [&self.files, &self.files_done, &self.bytes, &self.bytes_done] {
            counter.store(0, Relaxed);
        }
        self.counted.store(false, Relaxed);
    }

    pub(super) fn expect(&self, bytes: u64) {
        self.files.fetch_add(1, Relaxed);
        self.bytes.fetch_add(bytes, Relaxed);
    }
}

/// One file's part of a tally. Totals follow it both ways: a resumed upload steps back a little,
/// and a file may turn out larger than its listing said.
pub(super) struct Share<'a> {
    tally: &'a Tally,
    number: u64,
    file: Arc<Current>,
}

impl Drop for Share<'_> {
    fn drop(&mut self) {
        self.tally.current.lock().unwrap().remove(&self.number);
    }
}

impl<'a> Share<'a> {
    pub(super) fn new(tally: &'a Tally, path: impl std::fmt::Display, size: u64) -> Self {
        let file = Arc::new(Current { path: path.to_string(), size: size.into(), done: 0.into() });
        let number = tally.last.fetch_add(1, Relaxed);
        tally.current.lock().unwrap().insert(number, file.clone());
        Self { tally, number, file }
    }

    pub(super) fn update(&self, progress: Progress) {
        let shift = |total: &AtomicU64, mine: &AtomicU64, now: u64| {
            total.fetch_add(now.wrapping_sub(mine.swap(now, Relaxed)), Relaxed);
        };
        let size = progress.total.unwrap_or(0).max(progress.transferred);
        shift(&self.tally.bytes, &self.file.size, size);
        shift(&self.tally.bytes_done, &self.file.done, progress.transferred);
    }

    pub(super) fn finish(&self) {
        let size = self.file.size.load(Relaxed);
        self.update(Progress { transferred: size, total: Some(size) });
        self.tally.files_done.fetch_add(1, Relaxed);
    }
}

/// What one transfer has done so far. Pass the same ledger again to try again, and only what is
/// missing is sent. `D` is the kind of path on the receiving side.
#[derive(Debug)]
pub struct Ledger<D> {
    pub tally: Tally,
    root: Mutex<Option<D>>,
    /// Where each file ended up, by the path that it came from. Where it was meant to go does not
    /// identify it, as that depends on what else is in the folder.
    finished: Mutex<HashMap<Vec<u8>, Done<D>>>,
    /// What things are called in each folder on this computer. Trying again must not mix them up, even
    /// if the server lists them in another order or some are gone.
    pub(super) names: Mutex<HashMap<D, FolderNames>>,
    pub(super) begun: Begun<D>,
    pub(super) log: Arc<Log>,
}

/// Files that were written to under their real name, but not finished as far as we know. What is there
/// may be ours.
#[derive(Debug)]
pub(super) struct Begun<D> {
    paths: Mutex<HashSet<D>>,
    /// Nobody knows which of them were, so it may be any.
    pub(super) is_uncertain: AtomicBool,
}

impl<D> Default for Begun<D> {
    fn default() -> Self {
        Self { paths: Mutex::default(), is_uncertain: AtomicBool::new(false) }
    }
}

impl<D: Hash + Eq> Begun<D> {
    /// Returns whether it was begun before.
    pub(super) fn insert(&self, path: D) -> bool {
        !self.paths.lock().unwrap().insert(path) || self.is_uncertain.load(Relaxed)
    }

    pub(super) fn remove(&self, path: &D) {
        self.paths.lock().unwrap().remove(path);
    }
}

impl<D> Default for Ledger<D> {
    fn default() -> Self {
        Self {
            tally: Tally::default(),
            root: Mutex::default(),
            finished: Mutex::default(),
            names: Mutex::default(),
            begun: Begun::default(),
            log: Arc::default(),
        }
    }
}

#[allow(private_bounds)]
impl<D: Place + Hash + Eq + Clone> Ledger<D> {
    /// One that goes on after the app has ended. `notes` is what an earlier one with the same `seed` has
    /// written down. Paths on this computer are relative to `base`, as far as possible.
    pub fn kept(
        journal: Arc<dyn Journal>,
        seed: u64,
        base: &Path,
        notes: impl IntoIterator<Item = Note>,
    ) -> Self {
        let mut log = Log::new(journal, seed, base);
        let ledger = Self::default();
        for note in notes {
            let Some(value) = note.value.as_ref().filter(|_| !log.restore(&note)) else { continue };
            match note.kind {
                NoteKind::Root => {
                    *ledger.root.lock().unwrap() = Some(D::from_bytes(value.clone(), base));
                }
                NoteKind::File => {
                    if let Some(done) = Done::from_bytes(value, base) {
                        ledger.finished.lock().unwrap().insert(note.key, done);
                    }
                }
                _ => {}
            }
        }
        Self { log: Arc::new(log), ..ledger }
    }

    /// Returns whether this is not the first time, see [`Log::begin`].
    pub(super) fn begin(&self) -> bool {
        let is_again = self.log.begin();
        self.begun.is_uncertain.store(is_again, Relaxed);
        is_again
    }

    pub(super) fn root(&self) -> Option<D> {
        self.root.lock().unwrap().clone()
    }

    pub(super) fn set_root(&self, root: &D) {
        let before = self.root.lock().unwrap().replace(root.clone());
        if before.as_ref() != Some(root) {
            self.log.note(NoteKind::Root, b"", || Some(root.to_bytes(&self.log.base)));
        }
    }

    /// The name was taken after all, so what is there is not ours.
    pub(super) fn unset_root(&self) {
        if self.root.lock().unwrap().take().is_some() {
            self.log.note(NoteKind::Root, b"", || None);
        }
    }

    pub(super) fn finish(&self, source: &[u8], meant: &D, done: Done<D>, share: &Share<'_>) {
        self.log.note(NoteKind::File, source, || Some(done.to_bytes(&self.log.base)));
        self.finished.lock().unwrap().insert(source.to_vec(), done);
        self.begun.remove(meant);
        share.finish();
    }

    /// Where the file at `source` was stored by an earlier try. It may be gone since.
    pub(super) fn finished(&self, source: &[u8]) -> Option<Done<D>> {
        self.finished.lock().unwrap().get(source).cloned()
    }

    /// Where the files are that are done, sorted by where they came from. Up to `most` of them, without
    /// the first `skip`.
    pub fn finished_files(&self, skip: usize, most: usize) -> Vec<Vec<u8>> {
        let mut sources: Vec<_> = self.finished.lock().unwrap().keys().cloned().collect();
        sources.sort_unstable();
        sources.into_iter().skip(skip).take(most).collect()
    }

    pub(super) fn trail(&self, source: &[u8], is_again: bool) -> Option<Trail> {
        self.log.trail(source, is_again)
    }
}

impl Ledger<PathBuf> {
    /// What things are called was decided before, and they must not be mixed up now. `top` is where
    /// everything comes from.
    pub(super) fn recall_names(&self, top: &RemotePath) {
        let finished = self.finished.lock().unwrap();
        let mut names = self.names.lock().unwrap();
        for (source, done) in &*finished {
            let mut source = RemotePath::new(source.clone());
            let mut local = done.destination.as_path();
            let mut is_folder = false;
            // Along with the folders that it is in.
            while source != *top
                && let (Some(folder), Some(name)) = (local.parent(), local.file_name())
                && let Some(original) = source.file_name()
            {
                let known = names.entry(folder.into()).or_default();
                if !known.recall(original, is_folder, &name.to_string_lossy()) {
                    break;
                }
                (source, local, is_folder) = (source.parent(), folder, true);
            }
        }
    }
}

/// How a version of a file on this computer is described.
pub(super) fn local_version(metadata: &std::fs::Metadata) -> Fingerprint {
    Fingerprint {
        size: Some(metadata.len()),
        modified: metadata.modified().ok(),
        modified_rounded: false,
        revision: None,
    }
}
