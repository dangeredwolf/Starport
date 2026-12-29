//! Adding up how large files and folders are, with everything in them.

use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
};

use starport_core::{Entry, EntryKind, ErrorKind, RemotePath, Result, Visit};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::{Client, cancelled, detach, explore::explore, lock};

/// Something to measure, as it was listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Measured {
    pub path: RemotePath,
    pub kind: EntryKind,
    pub size: Option<u64>,
}

/// What was added up so far.
#[derive(Debug, Clone, Default)]
pub struct Measurement {
    /// Goes up with each change.
    pub revision: u64,
    /// What is in the files, which is not the same as the space they take up on the disk of the server.
    pub bytes: u64,
    /// Everything that is not a folder. Links count, but not what they lead to.
    pub files: u64,
    /// Without the one that is measured, if it is only one.
    pub folders: u64,
    /// How many files the server does not tell the size of. They are not in `bytes`.
    pub unknown: u64,
    /// How many folders the server did not let us look into.
    pub missed: u64,
    /// Whether that was for lack of permission, at least for some. Sudo mode may help then.
    pub was_denied: bool,
    pub is_running: bool,
    /// Why it ended early.
    pub error: Option<starport_core::Error>,
}

impl Measurement {
    fn add(&mut self, kind: EntryKind, size: Option<u64>) {
        match kind {
            EntryKind::Directory => self.folders += 1,
            // Its size is that of the path it leads to.
            EntryKind::Symlink => self.files += 1,
            EntryKind::File | EntryKind::Other => {
                self.files += 1;
                match size {
                    Some(size) => self.bytes = self.bytes.saturating_add(size),
                    None if kind == EntryKind::File => self.unknown += 1,
                    None => {}
                }
            }
        }
    }
}

/// Starts by itself, and ends when it is dropped. Changes that are made in the meantime may or may not
/// be in there.
pub struct Measure {
    shared: Arc<Shared>,
    stop: CancellationToken,
}

struct Shared {
    /// Ahead of what is published. The revision is that of the last one that was.
    sum: Mutex<Measurement>,
    state: watch::Sender<Measurement>,
}

impl Shared {
    fn visited(&self, visit: Visit, asked_for: &HashSet<RemotePath>) {
        let mut sum = lock(&self.sum);
        match visit {
            Visit::Listed(_, entries) => {
                for Entry { metadata, .. } in entries {
                    sum.add(metadata.kind, metadata.size);
                }
            }
            // It was deleted in the meantime.
            Visit::Missed(folder, error)
                if error.kind == ErrorKind::NotFound && !asked_for.contains(&folder) => {}
            Visit::Missed(_, error) => {
                sum.missed += 1;
                sum.was_denied |= error.kind == ErrorKind::PermissionDenied;
            }
            // What is there is elsewhere as well, or made up.
            Visit::Unseen(_) => {}
        }
    }

    fn publish(&self) {
        let mut sum = lock(&self.sum);
        sum.revision += 1;
        self.state.send_replace(sum.clone());
    }
}

/// Without what is inside of something else in there, which would count twice. A search finds both.
fn separate(items: Vec<Measured>) -> Vec<Measured> {
    let is_folder = |item: &&Measured| item.kind == EntryKind::Directory;
    let folders: HashSet<_> =
        items.iter().filter(is_folder).map(|item| item.path.clone()).collect();
    let is_apart = |item: &Measured| {
        let above = item.path.ancestry();
        !above.iter().any(|folder| *folder != item.path && folders.contains(folder))
    };
    items.into_iter().filter(is_apart).collect()
}

/// What is known from the start, and the folders to look into for the rest.
fn begin(items: Vec<Measured>) -> (Measurement, Vec<RemotePath>) {
    // Before leaving any out. A folder counts if something in it was selected along with it.
    let is_single_folder = matches!(&items[..], [item] if item.kind == EntryKind::Directory);
    let items = separate(items);
    let mut sum = Measurement::default();
    // Nobody would say that it contains itself.
    if !is_single_folder {
        items.iter().for_each(|item| sum.add(item.kind, item.size));
    }
    let folders = items.into_iter().filter(|item| item.kind == EntryKind::Directory);
    (sum, folders.map(|item| item.path).collect())
}

impl Measure {
    pub(crate) fn new(client: &Arc<Client>, items: Vec<Measured>) -> Self {
        let (mut sum, folders) = begin(items);
        sum.is_running = !folders.is_empty();
        let shared =
            Arc::new(Shared { state: watch::Sender::new(sum.clone()), sum: Mutex::new(sum) });
        let measure = Self { shared, stop: CancellationToken::new() };
        if !folders.is_empty() {
            let (shared, client) = (measure.shared.clone(), client.clone());
            let stop = measure.stop.clone();
            detach(async move {
                let asked_for: HashSet<_> = folders.iter().cloned().collect();
                let visit = |visit| shared.visited(visit, &asked_for);
                let result =
                    explore(&client, folders, |_| true, &stop, visit, || shared.publish()).await;
                {
                    let mut sum = lock(&shared.sum);
                    sum.is_running = false;
                    // It goes through without an error, but not everywhere.
                    sum.error = result.err().or_else(|| stop.is_cancelled().then(cancelled));
                }
                shared.publish();
            });
        }
        measure
    }

    pub fn state(&self) -> Measurement {
        self.shared.state.borrow().clone()
    }

    /// The state once it is not the one with this `revision` any more. Waits for as long as it takes.
    pub fn changed(&self, revision: u64) -> impl Future<Output = Result<Measurement>> + use<> {
        let mut state = self.shared.state.subscribe();
        async move {
            let state = state.wait_for(|state| state.revision != revision).await;
            state.map(|state| state.clone()).map_err(|_| cancelled())
        }
    }

    /// Nobody is interested any more. The same as dropping it, for languages where that may take a while.
    pub fn end(&self) {
        self.stop.cancel();
    }
}

impl Drop for Measure {
    fn drop(&mut self) {
        self.end();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(path: &str, kind: EntryKind, size: Option<u64>) -> Measured {
        Measured { path: path.into(), kind, size }
    }

    #[test]
    fn nothing_counts_twice() {
        let items = vec![
            item("/a/b/c", EntryKind::File, Some(1)),
            item("/a", EntryKind::Directory, None),
            item("/ab", EntryKind::File, Some(2)),
            // S3 can have both.
            item("/a", EntryKind::File, Some(3)),
        ];
        let expected = items[1..].to_vec();
        assert_eq!(separate(items), expected);
    }

    #[test]
    fn only_a_single_folder_does_not_count_itself() {
        let folder = item("/a", EntryKind::Directory, None);
        for (inside, expected) in [
            (vec![], 0),
            (vec![item("/a/b", EntryKind::Directory, None)], 1),
            (vec![item("/a/c", EntryKind::File, Some(1))], 1),
        ] {
            let (sum, folders) = begin([vec![folder.clone()], inside].concat());
            // What is inside is counted once it is found there.
            assert_eq!((sum.folders, sum.files, sum.bytes), (expected, 0, 0));
            assert_eq!(folders, ["/a".into()]);
        }
    }

    #[test]
    fn adds_up_what_is_known() {
        let mut sum = Measurement::default();
        for (kind, size) in [
            (EntryKind::File, Some(5)),
            (EntryKind::File, None),
            (EntryKind::Symlink, Some(7)),
            (EntryKind::Directory, Some(4096)),
            (EntryKind::Other, None),
        ] {
            sum.add(kind, size);
        }
        assert_eq!((sum.bytes, sum.files, sum.folders, sum.unknown), (5, 4, 1, 1));
    }
}
