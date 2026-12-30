//! Deleting, without ever following a link.

use std::{
    collections::{HashSet, VecDeque},
    sync::{Mutex, atomic::Ordering::Relaxed},
};

use futures_util::{StreamExt, TryStreamExt, stream, stream::FuturesUnordered};
use tokio::sync::mpsc;

use super::{
    IS_NEW, Problem, Problems,
    bulk::{BULK_DIR_LIST_CONCURRENCY, BULK_MKDIR_CONCURRENCY, work},
    moving::Moved,
    names::identity,
    stops_everything,
    tally::Tally,
};
use crate::{
    Entry, EntryKind, Error, ErrorKind, RemotePath, Result, Session,
    transfer::{Patience, retry},
};

/// Deletes a file, or a folder with everything in it. Links are deleted, never followed.
///
/// There is no way back from this, so ask first.
pub async fn remove_tree(
    session: &Session,
    path: &RemotePath,
    tally: &Tally,
) -> Result<Vec<Problem>> {
    remove(session, path, None, tally, None).await
}

/// Like [`remove_tree`], for an entry selected from a listing. On S3 the kind
/// distinguishes an object from a folder of the same name.
pub async fn remove_entry(
    session: &Session,
    path: &RemotePath,
    kind: EntryKind,
    tally: &Tally,
) -> Result<Vec<Problem>> {
    remove(session, path, Some(kind), tally, None).await
}

/// With `only`, everything else stays, and so do the folders that it is in.
pub(super) async fn remove(
    session: &Session,
    path: &RemotePath,
    selected: Option<EntryKind>,
    tally: &Tally,
    only: Option<&Moved<'_>>,
) -> Result<Vec<Problem>> {
    tally.reset();
    let (kind, is_object_storage) = session.removal_kind(path, selected).await?;
    if kind != EntryKind::Directory {
        tally.expect(0);
        tally.counted.store(true, Relaxed);
        if let Some(only) = only {
            only.check(session, None, path, false).await?;
        }
        session.remove_file(path).await?;
        tally.files_done.fetch_add(1, Relaxed);
        return Ok(vec![]);
    }
    let bulk = session.open_bulk().await?;
    let bulk = bulk.as_deref();
    let concurrency = bulk.as_ref().map_or(session.transfers_at_once(), |b| b.concurrency());
    let dir_concurrency = if bulk.is_some() { BULK_DIR_LIST_CONCURRENCY } else { 2 };

    let problems = &Problems::default();
    let (file_tx, file_rx) = mpsc::unbounded_channel::<RemotePath>();
    let folders_by_depth: Mutex<Vec<Vec<RemotePath>>> = Mutex::new(vec![vec![path.clone()]]);

    let find = async {
        // Taken in so dropping at the end closes the receiver for the delete workers.
        let file_tx = file_tx;
        let file_tx_ref = &file_tx;
        let mut pending: VecDeque<(RemotePath, usize, bool)> =
            VecDeque::from([(path.clone(), 0, true)]);
        let mut active = FuturesUnordered::new();

        let list_one = |folder: RemotePath, depth: usize, is_root: bool| async move {
            let mut seen: HashSet<(Vec<u8>, bool)> = HashSet::new();
            let mut subdirs: Vec<RemotePath> = Vec::new();
            let mut patience = Patience::new(session);
            loop {
                let mut handle_batch = |batch: Vec<Entry>| {
                    for entry in batch {
                        if !seen.insert(identity(&entry, is_object_storage)) {
                            continue;
                        }
                        let child = folder.join(&entry.name);
                        if entry.metadata.kind == EntryKind::Directory {
                            match only.is_none_or(|only| only.has_folder(&child)) {
                                true => subdirs.push(child),
                                false => problems.skipped(&child, IS_NEW),
                            }
                        } else if let Some(Err(error)) =
                            only.map(|only| only.check_original(&child, &entry.metadata))
                        {
                            problems.add(&child, error);
                        } else {
                            tally.expect(0);
                            let _ = file_tx_ref.send(child);
                        }
                    }
                };
                let result = match bulk {
                    Some(bulk) => bulk.list_stream(&folder, &mut handle_batch).await,
                    None => session.list_stream(&folder, &mut handle_batch).await,
                };
                if let Err(error) = result {
                    match patience.after(error, 0).await {
                        Ok(()) => continue,
                        Err(error) if is_root => return Err(error),
                        Err(error) => {
                            problems.tolerate(&folder, Err::<(), _>(error))?;
                        }
                    }
                }
                break;
            }

            // Even a partial listing can report a symlink as a directory. Never descend
            // without a no-follow stat on filesystems that support links.
            if is_object_storage || subdirs.is_empty() {
                return Ok::<_, Error>((depth, subdirs));
            }
            let stat_concurrency =
                if bulk.is_some() { BULK_MKDIR_CONCURRENCY } else { dir_concurrency };
            let mut checked = stream::iter(subdirs)
                .map(|child| async move {
                    let meta = match bulk {
                        Some(bulk) => {
                            retry(session, || async {
                                let meta = bulk.stat(&child).await?;
                                if meta.kind == EntryKind::Directory {
                                    bulk.check_removable(&child).await?;
                                }
                                Ok(meta)
                            })
                            .await
                        }
                        None => retry(session, || session.stat(&child)).await,
                    };
                    (child, meta)
                })
                .buffer_unordered(stat_concurrency);
            let mut verified = Vec::new();
            while let Some((child, meta)) = checked.next().await {
                match meta {
                    Ok(meta) if meta.kind == EntryKind::Directory => verified.push(child),
                    Ok(_) if only.is_some() => problems.skipped(&child, IS_NEW),
                    Ok(_) => {
                        tally.expect(0);
                        let _ = file_tx_ref.send(child);
                    }
                    Err(error) if error.kind == ErrorKind::NotFound => {}
                    Err(error) => {
                        problems.tolerate(&child, Err::<(), _>(error))?;
                    }
                }
            }
            Ok((depth, verified))
        };

        loop {
            while active.len() < dir_concurrency
                && let Some((folder, depth, is_root)) = pending.pop_front()
            {
                active.push(list_one(folder, depth, is_root));
            }
            let Some(res) = active.next().await else { break };
            let (depth, subdirs) = res?;
            if !subdirs.is_empty() {
                let next_depth = depth + 1;
                {
                    let mut by_depth = folders_by_depth.lock().unwrap();
                    if by_depth.len() <= next_depth {
                        by_depth.resize_with(next_depth + 1, Vec::new);
                    }
                    by_depth[next_depth].extend(subdirs.iter().cloned());
                }
                for sub in subdirs {
                    pending.push_back((sub, next_depth, false));
                }
            }
        }
        tally.counted.store(true, Relaxed);
        Ok::<(), Error>(())
    };

    let delete_file = |file: RemotePath| async move {
        let mut patience = Patience::new(session);
        let mut retried = false;
        let result = loop {
            if let Some(only) = only {
                // An earlier try may have worked without us hearing of it, and what is there now is
                // somebody else's. So then the listing does not count any more.
                let checked = only.check(session, bulk, &file, !retried).await;
                if matches!(&checked, Err(error) if error.kind == ErrorKind::NotFound) {
                    if retried {
                        break Ok(());
                    }
                    // Somebody else was faster.
                    return Ok(());
                }
                if problems.tolerate(&file, checked)?.is_none() {
                    return Ok(());
                }
            }
            let removed = match bulk {
                Some(bulk) => bulk.remove_file(&file).await,
                None => session.remove_quietly(&file).await,
            };
            match removed {
                Err(error) if error.kind == ErrorKind::NotFound && retried => break Ok(()),
                Err(error) if error.is_transient() => {
                    patience.after(error, 0).await?;
                    retried = true;
                }
                result => break result,
            }
        };
        if problems.tolerate(&file, result)?.is_some() {
            tally.files_done.fetch_add(1, Relaxed);
        }
        Ok(())
    };

    tokio::try_join!(find, work(concurrency, file_rx, delete_file))?;

    let levels = std::mem::take(&mut *folders_by_depth.lock().unwrap());
    // The folders that cannot be empty, because something in them is still there.
    let not_emptied: Mutex<HashSet<String>> = Mutex::default();
    for problem in problems.0.lock().unwrap().iter() {
        let parent = RemotePath::from(problem.path.as_str()).parent().to_string();
        not_emptied.lock().unwrap().extend([problem.path.clone(), parent]);
    }
    let not_emptied = &not_emptied;
    let rmdir_concurrency = if bulk.is_some() { BULK_MKDIR_CONCURRENCY } else { 1 };
    for level in levels.into_iter().rev() {
        stream::iter(level.into_iter().map(Ok::<_, Error>))
            .try_for_each_concurrent(rmdir_concurrency, |folder| async move {
                let stays = || {
                    not_emptied.lock().unwrap().insert(folder.parent().to_string());
                };
                if let Some(moved) = only
                    && problems.tolerate(&folder, moved.check_folder(&folder).await)?.is_none()
                {
                    stays();
                    return Ok(());
                }
                let result = match bulk {
                    Some(bulk) => retry(session, || bulk.remove_dir(&folder)).await,
                    None => session.remove_dir(&folder).await,
                };
                let is_explained = not_emptied.lock().unwrap().contains(&folder.to_string());
                match result {
                    Ok(()) => return Ok(()),
                    // Either somebody was faster, or we did not hear that it had worked.
                    Err(error) if error.kind == ErrorKind::NotFound => return Ok(()),
                    // A folder that couldn't be emptied is not a problem of its own.
                    Err(error) if is_explained && !stops_everything(&error) => {}
                    Err(error) => {
                        problems.tolerate(&folder, Err::<(), _>(error))?;
                    }
                }
                stays();
                Ok(())
            })
            .await?;
    }
    Ok(problems.take(session))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Metadata;

    #[tokio::test]
    async fn remove_entry_distinguishes_same_named_s3_object_and_folder() {
        use std::{collections::BTreeSet, sync::Arc};

        use async_trait::async_trait;

        use crate::{Capabilities, Connector, Entry, Purpose, Remote, RemoteReader, RemoteWriter};

        #[derive(Clone)]
        struct FakeS3(Arc<Mutex<BTreeSet<String>>>);

        impl FakeS3 {
            fn key(path: &RemotePath) -> String {
                let text = path.to_string();
                text.strip_prefix("/bucket/").unwrap_or("").to_owned()
            }
        }

        #[async_trait]
        impl Connector for FakeS3 {
            async fn open(&self, _: Purpose) -> Result<Box<dyn Remote>> {
                Ok(Box::new(self.clone()))
            }
        }

        stub_remote!(FakeS3 {
            fn capabilities(&self) -> Capabilities {
                Capabilities { is_object_storage: true, ..Default::default() }
            }
            async fn home(&mut self) -> Result<RemotePath> {
                Ok("/".into())
            }
            async fn list(&mut self, dir: &RemotePath) -> Result<Vec<Entry>> {
                let prefix = match Self::key(dir) {
                    key if key.is_empty() => String::new(),
                    key => format!("{key}/"),
                };
                let keys = self.0.lock().unwrap();
                let mut dirs = BTreeSet::new();
                let mut entries = Vec::new();
                for key in keys.iter() {
                    let Some(rest) = key.strip_prefix(&prefix) else { continue };
                    if rest.is_empty() {
                        continue;
                    }
                    if let Some((folder, _)) = rest.split_once('/') {
                        if dirs.insert(folder.to_owned()) {
                            entries.push(Entry {
                                name: folder.as_bytes().to_vec(),
                                metadata: Metadata::new(EntryKind::Directory),
                            });
                        }
                    } else {
                        entries.push(Entry {
                            name: rest.as_bytes().to_vec(),
                            metadata: Metadata::new(EntryKind::File),
                        });
                    }
                }
                Ok(entries)
            }
            async fn stat(&mut self, path: &RemotePath) -> Result<Metadata> {
                let key = Self::key(path);
                let keys = self.0.lock().unwrap();
                // Matches S3Remote::stat: exact object takes precedence over same-named prefix.
                if keys.contains(&key) {
                    return Ok(Metadata::new(EntryKind::File));
                }
                let prefix = format!("{key}/");
                if keys.iter().any(|k| k.starts_with(&prefix)) {
                    return Ok(Metadata::new(EntryKind::Directory));
                }
                Err(Error::new(ErrorKind::NotFound, "not found"))
            }
            async fn remove_file(&mut self, path: &RemotePath) -> Result<()> {
                self.0.lock().unwrap().remove(&Self::key(path));
                Ok(())
            }
            async fn remove_dir(&mut self, path: &RemotePath) -> Result<()> {
                let prefix = format!("{}/", Self::key(path));
                let mut keys = self.0.lock().unwrap();
                if keys.iter().any(|k| k.starts_with(&prefix) && k != &prefix) {
                    return Err(Error::new(ErrorKind::Server, "not empty"));
                }
                keys.remove(&prefix);
                Ok(())
            }
            async fn read(&mut self, _: &RemotePath, _: u64) -> Result<Box<dyn RemoteReader>> {
                unreachable!()
            }
        });

        let keys = Arc::new(Mutex::new(BTreeSet::from([
            "reports".to_owned(),
            "reports/".to_owned(),
            "reports/summary.txt".to_owned(),
            "reports/sub/detail.txt".to_owned(),
        ])));
        let session = Session::new(FakeS3(keys.clone()), 2);

        // Deleting the folder must leave the same-named object intact.
        let problems = remove_entry(
            &session,
            &"/bucket/reports".into(),
            EntryKind::Directory,
            &Tally::default(),
        )
        .await
        .unwrap();
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(*keys.lock().unwrap(), BTreeSet::from(["reports".to_owned()]));

        // Deleting the object must leave a same-named folder intact.
        keys.lock().unwrap().insert("reports/summary.txt".to_owned());
        let problems =
            remove_entry(&session, &"/bucket/reports".into(), EntryKind::File, &Tally::default())
                .await
                .unwrap();
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(*keys.lock().unwrap(), BTreeSet::from(["reports/summary.txt".to_owned()]));
    }

    #[tokio::test]
    async fn remove_tree_does_not_descend_into_directory_symlink_misreported_by_listing() {
        check_misreported_link(false).await;
    }

    #[tokio::test]
    async fn partial_listing_never_permits_descent_through_a_link() {
        check_misreported_link(true).await;
    }

    async fn check_misreported_link(partial: bool) {
        use std::sync::Arc;

        use async_trait::async_trait;

        use crate::{
            BulkRemote, Capabilities, Connector, Entry, Onto, Purpose, Remote, RemoteReader,
            RemoteWriter,
        };

        #[derive(Default)]
        struct State {
            listed: Vec<String>,
            removed_files: Vec<String>,
            removed_dirs: Vec<String>,
            sibling_alive: bool,
        }

        #[derive(Clone)]
        struct FakeSamba(Arc<Mutex<State>>, bool);

        impl FakeSamba {
            fn new(partial: bool) -> (Self, Arc<Mutex<State>>) {
                let state =
                    Arc::new(Mutex::new(State { sibling_alive: true, ..Default::default() }));
                (Self(state.clone(), partial), state)
            }
        }

        #[async_trait]
        impl Connector for FakeSamba {
            async fn open(&self, _: Purpose) -> Result<Box<dyn Remote>> {
                Ok(Box::new(self.clone()))
            }

            async fn open_bulk(&self) -> Result<Option<Arc<dyn BulkRemote>>> {
                Ok(Some(Arc::new(self.clone())))
            }
        }

        stub_remote!(FakeSamba {
            fn capabilities(&self) -> Capabilities {
                Capabilities::default()
            }
            async fn home(&mut self) -> Result<RemotePath> {
                Ok("/".into())
            }
            async fn list(&mut self, dir: &RemotePath) -> Result<Vec<Entry>> {
                let mut entries = Vec::new();
                <Self as BulkRemote>::list_stream(self, dir, &mut |b| entries.extend(b)).await?;
                Ok(entries)
            }
            async fn stat(&mut self, path: &RemotePath) -> Result<Metadata> {
                <Self as BulkRemote>::stat(self, path).await
            }
            async fn remove_file(&mut self, path: &RemotePath) -> Result<()> {
                <Self as BulkRemote>::remove_file(self, path).await
            }
            async fn remove_dir(&mut self, path: &RemotePath) -> Result<()> {
                <Self as BulkRemote>::remove_dir(self, path).await
            }
            async fn read(&mut self, _: &RemotePath, _: u64) -> Result<Box<dyn RemoteReader>> {
                unreachable!()
            }
        });

        #[async_trait]
        impl BulkRemote for FakeSamba {
            fn concurrency(&self) -> usize {
                4
            }
            fn small_file_limit(&self) -> u64 {
                64 * 1024
            }
            async fn list_stream(
                &self,
                dir: &RemotePath,
                on_batch: &mut (dyn FnMut(Vec<Entry>) + Send),
            ) -> Result<()> {
                let path = dir.to_string();
                self.0.lock().unwrap().listed.push(path.clone());
                match path.as_str() {
                    "/share" => {
                        on_batch(vec![Entry {
                            name: b"test".to_vec(),
                            metadata: Metadata::new(EntryKind::Directory),
                        }]);
                        Ok(())
                    }
                    "/share/test" => {
                        // Samba lists a directory symlink as a Directory with is_link() == false.
                        on_batch(vec![Entry {
                            name: b"shortcut".to_vec(),
                            metadata: Metadata::new(EntryKind::Directory),
                        }]);
                        if self.1 {
                            return Err(Error::new(ErrorKind::PermissionDenied, "partial listing"));
                        }
                        Ok(())
                    }
                    "/share/test/shortcut" | "/share/safe" => {
                        on_batch(vec![Entry {
                            name: b"keep".to_vec(),
                            metadata: Metadata::new(EntryKind::File),
                        }]);
                        Ok(())
                    }
                    _ => Ok(()),
                }
            }
            async fn stat(&self, path: &RemotePath) -> Result<Metadata> {
                match path.to_string().as_str() {
                    "/share" | "/share/test" | "/share/safe" => {
                        Ok(Metadata::new(EntryKind::Directory))
                    }
                    // No-follow stat reveals the reparse point / symlink.
                    "/share/test/shortcut" => Ok(Metadata::new(EntryKind::Symlink)),
                    "/share/safe/keep" | "/share/test/shortcut/keep" => {
                        Ok(Metadata::new(EntryKind::File))
                    }
                    _ => Err(Error::new(ErrorKind::NotFound, "not found")),
                }
            }
            async fn follow(&self, path: &RemotePath) -> Result<Metadata> {
                self.stat(path).await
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
            async fn remove_file(&self, path: &RemotePath) -> Result<()> {
                let text = path.to_string();
                let mut state = self.0.lock().unwrap();
                if text.ends_with("/keep") {
                    state.sibling_alive = false;
                }
                state.removed_files.push(text);
                Ok(())
            }
            async fn remove_dir(&self, path: &RemotePath) -> Result<()> {
                let text = path.to_string();
                if text == "/share/test/shortcut" {
                    return Err(Error::new(ErrorKind::InvalidInput, "is not a folder"));
                }
                self.0.lock().unwrap().removed_dirs.push(text);
                Ok(())
            }
        }

        let (remote, state) = FakeSamba::new(partial);
        let session = Session::new(remote, 2);
        if partial {
            let problems =
                remove_tree(&session, &"/share".into(), &Tally::default()).await.unwrap();
            assert!(problems.iter().any(|p| p.error.kind == ErrorKind::PermissionDenied));
            assert_eq!(problems.len(), 1, "{problems:?}");
            assert_eq!(problems[0].path, "/share/test");
            let state = state.lock().unwrap();
            assert!(state.sibling_alive, "removed through link: {:?}", state.removed_files);
            assert_eq!(state.listed, ["/share", "/share/test"]);
            // Only the link itself goes.
            assert_eq!(state.removed_files, ["/share/test/shortcut"]);
            return;
        }
        let problems =
            remove_tree(&session, &"/share/test".into(), &Tally::default()).await.unwrap();
        assert!(problems.is_empty(), "{problems:?}");
        let state = state.lock().unwrap();
        assert!(state.sibling_alive, "sibling file was deleted through symlink");
        assert_eq!(state.listed, ["/share/test"]);
        assert_eq!(state.removed_files, ["/share/test/shortcut"]);
        assert_eq!(state.removed_dirs, ["/share/test"]);
    }

    /// `/top` has `/top/a/inner/file`, which cannot be deleted, and the empty `/top/b`, for which
    /// deleting fails with `error`.
    async fn remove_with_failing_sibling(error: ErrorKind) -> Result<Vec<Problem>> {
        use async_trait::async_trait;

        use crate::{Connector, Purpose, Remote, RemoteReader, RemoteWriter, fake::Fake};

        #[derive(Clone)]
        struct Stubborn(Fake, ErrorKind);

        #[async_trait]
        impl Connector for Stubborn {
            async fn open(&self, _: Purpose) -> Result<Box<dyn Remote>> {
                Ok(Box::new(self.clone()))
            }
        }

        stub_remote!(Stubborn {
            fn capabilities(&self) -> crate::Capabilities {
                self.0.capabilities()
            }
            async fn home(&mut self) -> Result<RemotePath> {
                self.0.home().await
            }
            async fn list(&mut self, dir: &RemotePath) -> Result<Vec<Entry>> {
                self.0.list(dir).await
            }
            async fn stat(&mut self, path: &RemotePath) -> Result<Metadata> {
                self.0.stat(path).await
            }
            async fn remove_file(&mut self, path: &RemotePath) -> Result<()> {
                Err(Error::new(ErrorKind::PermissionDenied, path.to_string()))
            }
            async fn remove_dir(&mut self, path: &RemotePath) -> Result<()> {
                match path.to_string() == "/top/b" {
                    true => Err(Error::new(self.1, "stays")),
                    // Not every server says why.
                    false => self.0.remove_dir(path).await.map_err(|error| {
                        Error::new(ErrorKind::Server, error.message)
                    }),
                }
            }
            async fn read(&mut self, _: &RemotePath, _: u64) -> Result<Box<dyn RemoteReader>> {
                unreachable!()
            }
        });

        let fake = Fake::new(|_, _| Ok(()));
        {
            let mut state = fake.state.lock().unwrap();
            state.folders.extend(["/top", "/top/a", "/top/a/inner", "/top/b"].map(String::from));
            state.put("/top/a/inner/file", "locked", 1000);
        }
        let session = Session::new(Stubborn(fake, error), 2);
        remove_tree(&session, &"/top".into(), &Tally::default()).await
    }

    #[tokio::test]
    async fn a_failed_deletion_does_not_hide_what_goes_wrong_elsewhere() {
        let problems = remove_with_failing_sibling(ErrorKind::PermissionDenied).await.unwrap();
        let paths: Vec<_> = problems.iter().map(|problem| problem.path.as_str()).collect();
        // But nothing about the folders that these are in.
        assert_eq!(paths, ["/top/a/inner/file", "/top/b"]);
    }

    #[tokio::test]
    async fn a_failed_deletion_does_not_hide_what_stops_everything() {
        let error = remove_with_failing_sibling(ErrorKind::Untrusted).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Untrusted);
    }
}
