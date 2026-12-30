//! Finding everything in a folder, while what was found already is being copied.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    hash::{BuildHasher, BuildHasherDefault, DefaultHasher},
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use futures_util::{StreamExt, stream::FuturesUnordered};
use starport_text::text;
use tokio::sync::mpsc;

use super::{
    LEADS_BACK, LINK_TO_FOLDER, NOT_A_FILE, Problem, Problems, SAME_NAME,
    bulk::{BULK_DIR_LIST_CONCURRENCY, follow},
    names::{FolderNames, folded, identity, remote_names},
    place::merge_local_dir,
    skipped,
    tally::Tally,
};
use crate::{
    BulkRemote, Entry, EntryKind, Error, Fingerprint, Metadata, RemotePath, Result, Session,
    transfer::{Patience, retry},
};

/// How many of the folders that a folder is in may look exactly like it. Going on would copy the same
/// files over and over, and with several links back, more of them each time. One or two can be a
/// coincidence, such as folders that were unpacked with the same times.
pub(super) const LOOKALIKES: usize = 2;

pub(super) struct DownloadJob<D> {
    pub(super) source: RemotePath,
    pub(super) destination: D,
    pub(super) metadata: Metadata,
    pub(super) known: Option<Metadata>,
    pub(super) fresh_dir: bool,
    /// The version of the link itself, if it is one. The metadata is that of the file it leads to.
    pub(super) link: Option<Fingerprint>,
}

#[async_trait]
pub(super) trait Destination: Sync {
    type Path: Clone + Send + Sync;

    /// What to call something in `folder`, which has the names that are in `taken` already. `None` if
    /// that is one of them as far as some servers are concerned.
    fn place(
        &self,
        folder: &Self::Path,
        name: &[u8],
        is_folder: bool,
        taken: &mut HashSet<String>,
    ) -> Option<Self::Path>;

    /// The same if `folder` can have both.
    async fn place_apart(&self, folder: &Self::Path, name: &[u8]) -> Option<Self::Path>;

    /// Merges with what is there. Also returns whether it is new.
    async fn make_dir(&self, path: &Self::Path) -> Result<(Self::Path, bool)>;
}

pub(super) struct ThisComputer<'a> {
    /// From the ledger, to be the same when trying again.
    pub(super) names: &'a Mutex<HashMap<PathBuf, FolderNames>>,
}

#[async_trait]
impl Destination for ThisComputer<'_> {
    type Path = PathBuf;

    fn place(
        &self,
        folder: &PathBuf,
        name: &[u8],
        is_folder: bool,
        _: &mut HashSet<String>,
    ) -> Option<PathBuf> {
        let mut names = self.names.lock().unwrap();
        if !names.contains_key(folder) {
            names.insert(folder.clone(), FolderNames::default());
        }
        let name = names.get_mut(folder)?.get(folder, name, is_folder)?;
        Some(folder.join(name))
    }

    async fn place_apart(&self, _: &PathBuf, _: &[u8]) -> Option<PathBuf> {
        None
    }

    async fn make_dir(&self, path: &PathBuf) -> Result<(PathBuf, bool)> {
        merge_local_dir(path)
    }
}

/// Finds everything in `remote`, and makes the folders for it. The one for `remote` itself is there
/// already, which `root` says along with whether it is new.
#[allow(clippy::too_many_arguments)]
pub(super) async fn find_remote<T: Destination>(
    session: &Session,
    bulk: Option<&dyn BulkRemote>,
    remote: RemotePath,
    target: &T,
    root: (T::Path, bool),
    tally: &Tally,
    problems: &Problems,
    jobs: mpsc::UnboundedSender<DownloadJob<T::Path>>,
) -> Result<()> {
    let dir_concurrency = if bulk.is_some() { BULK_DIR_LIST_CONCURRENCY } else { 2 };
    let symlink_concurrency = if bulk.is_some() { 32 } else { 2 };
    let is_object_storage = match bulk {
        Some(bulk) => bulk.is_object_storage(&remote),
        None => retry(session, || session.is_object_storage()).await?,
    };
    let hides_links = bulk.map_or(!is_object_storage, BulkRemote::hides_links);

    // Each comes with what the folders that it is in look like.
    let mut pending_dirs = VecDeque::from([(remote, root.0, Some(root.1), Arc::from([]))]);
    let mut active_dirs = FuturesUnordered::new();
    let mut pending_links: VecDeque<(RemotePath, T::Path, Fingerprint, bool)> = VecDeque::new();
    let mut active_links = FuturesUnordered::new();

    let jobs_ref = &jobs;
    let list_one = |dir: RemotePath, local: T::Path, made: Option<bool>, above: Arc<[u64]>| async move {
        // The one that was asked for may be a link. Without a bulk worker, there is nothing to gain:
        // such servers either say it in the listing, or not at all.
        if made.is_none()
            && hides_links
            && let Some(bulk) = bulk
        {
            match problems.tolerate(&dir, retry(session, || bulk.stat(&dir)).await)? {
                Some(found) if found.kind == EntryKind::Symlink => {
                    problems.skipped(&dir, LINK_TO_FOLDER);
                    return Ok((Vec::new(), Vec::new(), above));
                }
                Some(_) => {}
                None => return Ok((Vec::new(), Vec::new(), above)),
            }
        }
        let (local, fresh_dir) = match made {
            Some(fresh_dir) => (local, fresh_dir),
            None => match problems.tolerate(&dir, target.make_dir(&local).await)? {
                Some(made) => made,
                None => return Ok((Vec::new(), Vec::new(), above)),
            },
        };
        // What the folder looks like, in whichever order its files are listed.
        let mut looks = 0u64;
        let mut seen: HashSet<(Vec<u8>, bool)> = HashSet::new();
        let mut taken: HashSet<String> = HashSet::new();
        // Only for object storage, where a name can come up twice.
        let mut placed: HashSet<Vec<u8>> = HashSet::new();
        let mut subdirs: Vec<(RemotePath, T::Path)> = Vec::new();
        let mut symlinks: Vec<(RemotePath, T::Path, Fingerprint, bool)> = Vec::new();
        let mut clashes: Vec<Entry> = Vec::new();
        let mut patience = Patience::new(session);
        loop {
            let mut handle = |entry: Entry, destination: T::Path| {
                let source = dir.join(&entry.name);
                let metadata = entry.metadata;
                match metadata.kind {
                    EntryKind::Symlink => {
                        symlinks.push((source, destination, metadata.fingerprint(), fresh_dir));
                    }
                    EntryKind::Directory => {
                        subdirs.push((source, destination));
                    }
                    // Reading a pipe or a device may never end. Servers that do not say what
                    // something is get the benefit of the doubt.
                    EntryKind::Other if metadata.mode.is_some() => {
                        problems.skipped(&source, NOT_A_FILE);
                    }
                    _ => {
                        let size = metadata.size.unwrap_or(0);
                        tally.expect(size);
                        let _ = jobs_ref.send(DownloadJob {
                            source,
                            destination,
                            known: Some(metadata.clone()),
                            metadata,
                            fresh_dir,
                            link: None,
                        });
                    }
                }
            };
            let mut handle_batch = |batch: Vec<Entry>| {
                for entry in batch {
                    if !seen.insert(identity(&entry, is_object_storage)) {
                        continue;
                    }
                    if hides_links {
                        looks = looks.wrapping_add(look_of(&entry));
                    }
                    let is_folder = entry.metadata.kind == EntryKind::Directory;
                    match target.place(&local, &entry.name, is_folder, &mut taken) {
                        Some(destination) => {
                            if is_object_storage {
                                placed.insert(entry.name.clone());
                            }
                            handle(entry, destination);
                        }
                        None => clashes.push(entry),
                    }
                }
            };
            let result = match bulk {
                Some(bulk) => bulk.list_stream(&dir, &mut handle_batch).await,
                None => session.list_stream(&dir, &mut handle_batch).await,
            };
            match result {
                Ok(()) => {
                    for entry in std::mem::take(&mut clashes) {
                        // Telling case apart does not help if the names are the very same.
                        if is_object_storage && placed.contains(&entry.name) {
                            problems.skipped(dir.join(&entry.name), SAME_NAME);
                            continue;
                        }
                        match target.place_apart(&local, &entry.name).await {
                            Some(destination) => {
                                placed.insert(entry.name.clone());
                                handle(entry, destination);
                            }
                            None => problems.skipped(dir.join(&entry.name), SAME_NAME),
                        }
                    }
                    break;
                }
                Err(error) => {
                    session.note(&error);
                    if let Err(error) = patience.after(error, 0).await {
                        problems.tolerate(&dir, Err::<(), _>(error))?;
                        break;
                    }
                }
            }
        }
        if !hides_links || subdirs.is_empty() {
            return Ok((subdirs, symlinks, above));
        }
        if above.iter().filter(|other| **other == looks).count() >= LOOKALIKES {
            problems.skipped(&dir, LEADS_BACK);
            subdirs.clear();
        }
        let above = above.iter().copied().chain([looks]).collect();
        Ok::<_, Error>((subdirs, symlinks, above))
    };

    let follow_one = |(source, destination, link, fresh_dir): (
        RemotePath,
        T::Path,
        Fingerprint,
        bool,
    )| async move {
        match problems.tolerate(&source, follow(session, bulk, &source).await)? {
            // Following these could go round in circles, or far outside the folder.
            Some(target) if target.kind == EntryKind::Directory => {
                problems.skipped(&source, LINK_TO_FOLDER);
            }
            Some(target) => {
                let size = target.size.unwrap_or(0);
                tally.expect(size);
                let _ = jobs_ref.send(DownloadJob {
                    source,
                    destination,
                    known: Some(target.clone()),
                    metadata: target,
                    fresh_dir,
                    link: Some(link),
                });
            }
            None => {}
        }
        Ok::<(), Error>(())
    };

    loop {
        while active_dirs.len() < dir_concurrency
            && let Some((dir, local, made, above)) = pending_dirs.pop_front()
        {
            active_dirs.push(list_one(dir, local, made, above));
        }
        while active_links.len() < symlink_concurrency
            && let Some(link) = pending_links.pop_front()
        {
            active_links.push(follow_one(link));
        }
        if active_dirs.is_empty() && active_links.is_empty() {
            break;
        }
        tokio::select! {
            Some(res) = active_dirs.next(), if !active_dirs.is_empty() => {
                let (subdirs, symlinks, above) = res?;
                let subdirs = subdirs.into_iter();
                pending_dirs.extend(subdirs.map(|(dir, local)| (dir, local, None, above.clone())));
                pending_links.extend(symlinks);
            }
            Some(res) = active_links.next(), if !active_links.is_empty() => {
                res?;
            }
        }
    }
    Ok(())
}

pub(super) fn look_of(entry: &Entry) -> u64 {
    let Metadata { kind, size, modified, revision, .. } = &entry.metadata;
    let is_folder = *kind == EntryKind::Directory;
    BuildHasherDefault::<DefaultHasher>::default().hash_one((
        &entry.name,
        is_folder,
        size,
        modified,
        revision,
    ))
}

/// Paths are relative to where the search started, except for where things go on the server. What
/// `clashes` has the name of something before it as far as some servers are concerned.
pub(super) enum Found {
    Folder { path: PathBuf, destination: RemotePath, clashes: bool },
    File { path: PathBuf, destination: RemotePath, size: u64, clashes: bool },
    Problem(Problem),
}

/// What Finder and Explorer leave in folders is of no use to anyone else.
const LITTER: &[&str] =
    if cfg!(windows) { &["desktop.ini", "Thumbs.db", ".DS_Store"] } else { &[".DS_Store"] };

/// Finds everything in `root`, which goes to `remote`.
pub(super) fn find_local_stream(
    root: &Path,
    remote: RemotePath,
    sender: mpsc::UnboundedSender<Found>,
) -> io::Result<()> {
    let mut folders = VecDeque::from([(PathBuf::new(), remote)]);
    while let Some((folder, remote)) = folders.pop_front() {
        let problem = |path: &Path, error: Error| {
            Found::Problem(Problem { path: path.display().to_string(), error })
        };
        let entries = match std::fs::read_dir(root.join(&folder)) {
            Ok(entries) => entries,
            Err(error) if folder.as_os_str().is_empty() => return Err(error),
            Err(error) => {
                let _ = sender
                    .send(problem(&root.join(&folder), Error::local(text!("cannot open"), error)));
                continue;
            }
        };
        // One that cannot be read is no reason to give up on the others.
        let mut found = Vec::new();
        for entry in entries {
            match entry {
                Ok(entry) => found.push(entry),
                Err(error) => {
                    let error = Error::local(text!("cannot read"), error);
                    let _ = sender.send(problem(&root.join(&folder), error));
                    break;
                }
            }
        }
        found.retain(|entry| {
            !LITTER.iter().any(|name| entry.file_name().eq_ignore_ascii_case(name))
        });
        found.sort_by_key(std::fs::DirEntry::file_name);
        let mut entries = Vec::with_capacity(found.len());
        for entry in found {
            match entry.file_type() {
                Ok(kind) => entries.push((entry.file_name(), kind, entry.path())),
                Err(error) => {
                    let error = Error::local(text!("cannot read"), error);
                    let _ = sender.send(problem(&entry.path(), error));
                }
            }
        }
        let names: Vec<_> = entries
            .iter()
            .map(|(name, kind, _)| (name.as_encoded_bytes(), kind.is_dir()))
            .collect();
        let mut taken = HashSet::new();
        for ((name, kind, full), remote_name) in entries.iter().zip(remote_names(&names)) {
            let path = folder.join(name);
            let destination = remote.join(&remote_name);
            let mut clashes = || !taken.insert(folded(&String::from_utf8_lossy(&remote_name)));
            let is_link = kind.is_symlink();
            let item = match std::fs::metadata(full) {
                Err(error) => problem(full, Error::local(text!("cannot read"), error)),
                Ok(target) if target.is_dir() && is_link => problem(full, skipped(LINK_TO_FOLDER)),
                Ok(target) if target.is_dir() => {
                    folders.push_back((path.clone(), destination.clone()));
                    Found::Folder { path, destination, clashes: clashes() }
                }
                Ok(target) if target.is_file() => {
                    Found::File { path, destination, size: target.len(), clashes: clashes() }
                }
                Ok(_) => problem(full, skipped(NOT_A_FILE)),
            };
            if sender.send(item).is_err() {
                return Ok(());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ErrorKind, Onto, fake::Fake};

    /// Every folder has a file, a folder called `inner`, and `up`, which is a link to the top.
    struct Samba {
        /// Older ones do not even tell when asked about the link itself.
        tells: bool,
        listed: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl BulkRemote for Samba {
        fn concurrency(&self) -> usize {
            4
        }
        fn small_file_limit(&self) -> u64 {
            0
        }
        fn hides_links(&self) -> bool {
            true
        }
        async fn list_stream(
            &self,
            dir: &RemotePath,
            on_batch: &mut (dyn FnMut(Vec<Entry>) + Send),
        ) -> Result<()> {
            let dir = dir.to_string();
            self.listed.lock().unwrap().push(dir.clone());
            assert!(dir.len() < 100, "went in circles: {dir}");
            let entry =
                |name: &str, kind| Entry { name: name.into(), metadata: Metadata::new(kind) };
            let is_inner = dir.ends_with("/inner");
            on_batch(vec![entry(if is_inner { "deep" } else { "file" }, EntryKind::File)]);
            if !is_inner {
                on_batch(vec![entry("inner", EntryKind::Directory)]);
                on_batch(vec![entry("up", EntryKind::Directory)]);
            }
            Ok(())
        }
        async fn stat(&self, path: &RemotePath) -> Result<Metadata> {
            let is_link = self.tells && path.file_name() == Some(b"up");
            Ok(Metadata::new(if is_link { EntryKind::Symlink } else { EntryKind::Directory }))
        }
        async fn follow(&self, _: &RemotePath) -> Result<Metadata> {
            unreachable!()
        }
        async fn read_small(&self, _: &RemotePath, _: Option<u64>) -> Result<Vec<u8>> {
            unreachable!()
        }
        async fn make_dir(&self, _: &RemotePath) -> Result<()> {
            unreachable!()
        }
        async fn write_small(&self, _: &RemotePath, _: &[u8], _: Onto) -> Result<bool> {
            unreachable!()
        }
        async fn remove_file(&self, _: &RemotePath) -> Result<()> {
            unreachable!()
        }
        async fn remove_dir(&self, _: &RemotePath) -> Result<()> {
            unreachable!()
        }
    }

    /// Returns the folders that were listed, the files that were found, and the problems.
    async fn find(tells: bool, top: &str) -> (Vec<String>, Vec<String>, Vec<Problem>) {
        let samba = Samba { tells, listed: Mutex::default() };
        let session = Session::new(Fake::new(|_, _| Ok(())), 2);
        let local = tempfile::tempdir().unwrap();
        let root = (local.path().to_owned(), true);
        let (tally, problems) = (Tally::default(), Problems::default());
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let bulk = Some(&samba as &dyn BulkRemote);
        let names = Mutex::default();
        let target = ThisComputer { names: &names };
        find_remote(&session, bulk, top.into(), &target, root, &tally, &problems, sender)
            .await
            .unwrap();
        let files = std::iter::from_fn(|| receiver.try_recv().ok());
        let files = files.map(|job| job.source.to_string()).collect();
        assert_eq!(local.path().join("up").exists(), !tells);
        (samba.listed.into_inner().unwrap(), files, problems.take_unnoted())
    }

    #[tokio::test]
    async fn links_that_are_listed_as_folders_are_not_followed() {
        // The one that was asked for is.
        for top in ["/share/top", "/share/up"] {
            let (listed, files, problems) = find(true, top).await;
            assert_eq!(listed, [top.to_owned(), format!("{top}/inner")]);
            assert_eq!(files, [format!("{top}/file"), format!("{top}/inner/deep")]);
            assert_eq!(problems.len(), 1, "{problems:?}");
            assert_eq!(problems[0].path, format!("{top}/up"));
            assert_eq!(problems[0].error.kind, ErrorKind::Unsupported);
        }
    }

    #[tokio::test]
    async fn links_that_nobody_tells_us_about_do_not_go_on_forever() {
        let (_, files, problems) = find(false, "/share/top").await;
        assert!(files.contains(&"/share/top/inner/deep".into()), "{files:?}");
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].path, "/share/top/up/up");
    }
}
