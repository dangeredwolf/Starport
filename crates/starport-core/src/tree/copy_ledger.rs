//! Which version of each file was copied between servers, and whether it is still the same.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::{Duration, SystemTime},
};

use serde_json::{Value, json};

use super::{
    bulk::follow,
    journal::{Journal, Log, Note, NoteKind, from_text, to_text, version_from, version_text},
    tally::{Begun, Share, Tally, Totals},
};
use crate::{BulkRemote, ErrorKind, Expect, Fingerprint, RemotePath, Result, Session};

/// Tracks progress when copying or moving between servers. As with a [`Ledger`](crate::Ledger),
/// reuse the same ledger on retry to finish the remaining work.
#[derive(Debug, Default)]
pub struct CopyLedger {
    tally: Tally,
    root: Mutex<Option<RemotePath>>,
    /// All files that were copied, by where they came from. Only these may be deleted there.
    files: Mutex<HashMap<RemotePath, Copied>>,
    /// The folders that were made for the copy, or were there already.
    folders: Mutex<HashSet<RemotePath>>,
    pub(super) begun: Begun<RemotePath>,
    is_complete: AtomicBool,
    pub(super) log: Arc<Log>,
}

/// Which version of a file was copied, and what became of it.
#[derive(Debug, Clone)]
pub(super) struct Copied {
    /// From before anything was read, so if the file is still the same, then so is what was read.
    pub(super) source: Fingerprint,
    /// Whether `source` and `link` would be different after any later change.
    pub(super) is_settled: bool,
    /// The version of the link itself, if it is one. `source` is what it led to then.
    pub(super) link: Option<Fingerprint>,
    pub(super) destination: RemotePath,
    pub(super) stored: Fingerprint,
}

/// No file is this version, so with it only a file that has the right contents already is accepted.
pub(super) const NO_VERSION: Fingerprint =
    Fingerprint { size: None, modified: None, modified_rounded: false, revision: Some(0) };

/// Whether two descriptions are of the same version of a file. `None` if they do not say.
pub(super) fn is_same_version(a: &Fingerprint, b: &Fingerprint) -> Option<bool> {
    if a.size.zip(b.size).is_some_and(|(a, b)| a != b) {
        return Some(false);
    }
    // First, as S3 is more precise about times in listings than elsewhere.
    if let Some((a, b)) = a.revision.zip(b.revision) {
        return Some(a == b);
    }
    let (a_time, b_time) = a.modified.zip(b.modified)?;
    (a.modified_rounded == b.modified_rounded).then_some(a_time == b_time)
}

/// Whether any change after `now` shows. Times are often in whole seconds, so a file that was only just
/// changed can change again without a trace.
pub(super) fn is_settled(version: &Fingerprint, now: SystemTime) -> bool {
    let margin = match version.modified_rounded {
        // Minutes, and in the time zone of the server.
        true => Duration::from_secs(48 * 3600),
        false => Duration::from_secs(2),
    };
    let is_old = |time| now.duration_since(time).is_ok_and(|age| age > margin);
    version.revision.is_some() || version.modified.is_some_and(is_old)
}

impl Copied {
    fn to_bytes(&self) -> Vec<u8> {
        json!([
            to_text(self.destination.as_bytes()),
            version_text(Some(&self.source)),
            version_text(Some(&self.stored)),
            version_text(self.link.as_ref()),
            self.is_settled,
        ])
        .to_string()
        .into_bytes()
    }

    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let value: Value = serde_json::from_slice(bytes).ok()?;
        Some(Self {
            destination: RemotePath::new(from_text(&value[0])?),
            source: version_from(&value[1])?,
            stored: version_from(&value[2])?,
            link: match &value[3] {
                Value::Null => None,
                link => Some(version_from(link)?),
            },
            is_settled: value[4].as_bool()?,
        })
    }

    /// What copying the file once more may replace. `None` if there is no need to, because neither the
    /// original, which is `now` and perhaps a `link`, nor the copy has changed.
    pub(super) async fn recheck(
        &self,
        now: &Fingerprint,
        link: Option<&Fingerprint>,
        to: &Session,
        bulk: Option<&dyn BulkRemote>,
    ) -> Result<Option<Expect>> {
        let stored = match follow(to, bulk, &self.destination).await {
            Ok(found) => found.fingerprint(),
            Err(error) if error.kind == ErrorKind::NotFound => return Ok(Some(Expect::Absent)),
            Err(error) => return Err(error),
        };
        if is_same_version(&self.stored, &stored) != Some(true) {
            // Somebody else's work, unless it is what we would write anyway.
            return Ok(Some(Expect::Unchanged(NO_VERSION)));
        }
        let is_same_link = match (&self.link, link) {
            (None, None) => true,
            (Some(then), Some(now)) => is_same_version(then, now) == Some(true),
            _ => false,
        };
        let is_current =
            self.is_settled && is_same_link && is_same_version(&self.source, now) == Some(true);
        Ok((!is_current).then_some(Expect::Unchanged(stored)))
    }
}

impl CopyLedger {
    /// One that goes on after the app has ended, see [`Ledger::kept`](crate::Ledger::kept).
    pub fn kept(
        journal: Arc<dyn Journal>,
        seed: u64,
        notes: impl IntoIterator<Item = Note>,
    ) -> Self {
        let mut log = Log::new(journal, seed, Path::new(""));
        let ledger = Self::default();
        for note in notes {
            let Some(value) = note.value.as_ref().filter(|_| !log.restore(&note)) else { continue };
            match note.kind {
                NoteKind::Root => {
                    *ledger.root.lock().unwrap() = Some(RemotePath::new(value.clone()));
                }
                NoteKind::File => {
                    if let Some(copied) = Copied::from_bytes(value) {
                        ledger.files.lock().unwrap().insert(RemotePath::new(note.key), copied);
                    }
                }
                NoteKind::Folder => {
                    ledger.folders.lock().unwrap().insert(RemotePath::new(note.key));
                }
                NoteKind::Copied => ledger.is_complete.store(true, Relaxed),
                _ => {}
            }
        }
        Self { log: Arc::new(log), ..ledger }
    }

    /// Where the files came from that are done, sorted. Up to `most` of them, without the first `skip`.
    pub fn finished_files(&self, skip: usize, most: usize) -> Vec<Vec<u8>> {
        let files = self.files.lock().unwrap();
        let mut sources: Vec<_> = files.keys().map(|path| path.as_bytes().to_vec()).collect();
        sources.sort_unstable();
        sources.into_iter().skip(skip).take(most).collect()
    }

    /// Whether everything was copied, so that all that is left is to delete the original.
    pub fn is_complete(&self) -> bool {
        self.is_complete.load(Relaxed) && self.root().is_some()
    }

    pub(super) fn set_complete(&self, is_complete: bool) {
        self.is_complete.store(is_complete, Relaxed);
        self.log.note(NoteKind::Copied, b"", || is_complete.then(Vec::new));
    }

    /// Returns whether this is not the first time, see [`Log::begin`].
    pub(super) fn begin(&self) -> bool {
        let is_again = self.log.begin();
        self.begun.is_uncertain.store(is_again, Relaxed);
        is_again
    }

    pub(super) fn set_root(&self, root: &RemotePath) {
        let before = self.root.lock().unwrap().replace(root.clone());
        if before.as_ref() != Some(root) {
            self.log.note(NoteKind::Root, b"", || Some(root.as_bytes().to_vec()));
        }
    }

    /// The name was taken after all, so what is there is not ours.
    pub(super) fn unset_root(&self) {
        if self.root.lock().unwrap().take().is_some() {
            self.log.note(NoteKind::Root, b"", || None);
        }
    }

    pub(super) fn has_folder(&self, folder: &RemotePath) -> bool {
        self.folders.lock().unwrap().contains(folder)
    }

    pub(super) fn add_folder(&self, folder: &RemotePath) {
        if self.folders.lock().unwrap().insert(folder.clone()) {
            self.log.note(NoteKind::Folder, folder.as_bytes(), || Some(Vec::new()));
        }
    }

    pub fn totals(&self) -> Totals {
        self.tally.totals()
    }

    pub fn tally(&self) -> &Tally {
        &self.tally
    }

    pub(super) fn root(&self) -> Option<RemotePath> {
        self.root.lock().unwrap().clone()
    }

    pub(super) fn finish(&self, source: &RemotePath, copied: Copied, share: &Share<'_>) {
        self.log.note(NoteKind::File, source.as_bytes(), || Some(copied.to_bytes()));
        self.begun.remove(&copied.destination);
        self.files.lock().unwrap().insert(source.clone(), copied);
        share.finish();
    }

    pub(super) fn file(&self, source: &RemotePath) -> Option<Copied> {
        self.files.lock().unwrap().get(source).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_only_the_same_if_the_server_says_so() {
        let now = SystemTime::now();
        let at = |ago| Some(now - Duration::from_secs(ago));
        let version = |size, modified, modified_rounded, revision| Fingerprint {
            size,
            modified,
            modified_rounded,
            revision,
        };
        let plain = version(Some(1), at(10), false, None);
        for (other, expected) in [
            (plain, Some(true)),
            (version(Some(2), at(10), false, None), Some(false)),
            (version(Some(1), at(9), false, None), Some(false)),
            (version(Some(1), at(10), true, None), None),
            (version(Some(1), None, false, None), None),
        ] {
            assert_eq!(is_same_version(&plain, &other), expected, "{other}");
        }
        // Listings of S3 have milliseconds, and nothing else does.
        let tagged = version(Some(1), at(10), false, Some(7));
        assert_eq!(
            is_same_version(&tagged, &Fingerprint { modified: at(9), ..tagged }),
            Some(true)
        );
        let other = Fingerprint { revision: Some(8), ..tagged };
        assert_eq!(is_same_version(&tagged, &other), Some(false));
        assert_eq!(is_same_version(&tagged, &NO_VERSION), Some(false));

        assert!(is_settled(&plain, now));
        assert!(!is_settled(&version(Some(1), at(1), false, None), now));
        assert!(!is_settled(&version(Some(1), at(3600), true, None), now));
        assert!(!is_settled(&version(Some(1), None, false, None), now));
        assert!(is_settled(&version(None, None, false, Some(7)), now));
    }
}
