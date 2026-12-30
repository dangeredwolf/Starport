//! From a server to this computer.

use std::{
    path::{Path, PathBuf},
    sync::{Mutex, atomic::Ordering::Relaxed},
};

use futures_util::{TryStreamExt, stream};
use tokio::sync::{Semaphore, mpsc};

use super::{
    Existing, Problem, Problems,
    bulk::{LOCAL_DISK_CONCURRENCY, SMALL_MEM_BUDGET_KIB, budget_kib, follow, retry_bulk, work},
    copy_ledger::is_same_version,
    find::{DownloadJob, ThisComputer, find_remote},
    journal::Done,
    names::candidates,
    place::{is_copy_of, is_still_here, make_local_dir, version_here},
    tally::{Ledger, Share, Tally},
};
use starport_text::text;

use crate::{
    EntryKind, Error, ErrorKind, Metadata, Progress, RemotePath, Result, Session, Trail,
    remote::DirectDownload,
    transfer::{download_known, download_to, remove_part, retry, save_small_file},
};

/// Like [`download`](crate::download), which this only adds a tally to, and a limit: with one, files
/// that have more bytes than that are left alone.
pub async fn download_file(
    session: &Session,
    remote: &RemotePath,
    local: &Path,
    limit: Option<u64>,
    tally: &Tally,
) -> Result<Metadata> {
    tally.reset();
    tally.expect(0);
    let share = Share::new(tally, remote, 0);
    let progress = |progress: Progress| {
        share.update(progress);
        tally.counted.store(true, Relaxed);
    };
    let (_, metadata) =
        download_to(session, remote, local, Existing::Replace, limit, progress).await?;
    share.finish();
    Ok(metadata)
}

/// Downloads a file, or a folder with everything in it, to `local`. Returns where it was saved,
/// which `Existing::KeepBoth` may have changed.
pub async fn download_tree(
    session: &Session,
    remote: &RemotePath,
    local: &Path,
    existing: Existing,
    ledger: &Ledger<PathBuf>,
) -> Result<(PathBuf, Vec<Problem>)> {
    save(session, remote, None, local, existing, ledger).await
}

/// Like [`download_tree`], for an entry selected from a listing. On S3 the kind
/// distinguishes an object from a folder of the same name.
pub async fn download_entry(
    session: &Session,
    remote: &RemotePath,
    kind: EntryKind,
    local: &Path,
    existing: Existing,
    ledger: &Ledger<PathBuf>,
) -> Result<(PathBuf, Vec<Problem>)> {
    save(session, remote, Some(kind), local, existing, ledger).await
}

/// Afterwards, the metadata of `job` is that of the version that was saved, as far as that is known.
async fn download_one(
    session: &Session,
    job: &mut DownloadJob<PathBuf>,
    existing: Existing,
    trail: Option<&Trail>,
    share: &Share<'_>,
) -> Result<PathBuf> {
    let progress = |p| share.update(p);
    let direct = session
        .download_direct(
            &job.source,
            Some(EntryKind::File),
            &job.destination,
            existing,
            false,
            trail,
            &progress,
        )
        .await;
    match direct {
        Ok(DirectDownload::Saved(saved)) => Ok(saved),
        Ok(DirectDownload::Directory(_) | DirectDownload::Fallback) => {
            let (saved, found) = download_known(
                session,
                &job.source,
                &job.destination,
                existing,
                None,
                job.known.take(),
                None,
                false,
                trail,
                progress,
            )
            .await?;
            // Otherwise the listing stays, as that is what the next one is compared to. Other answers
            // can be more or less precise about times.
            let is_same = is_same_version(&job.metadata.fingerprint(), &found.fingerprint());
            if is_same == Some(false) {
                job.metadata = found;
            }
            Ok(saved)
        }
        Err(error) => Err(error),
    }
}

async fn was_emptied(done: &Done<PathBuf>) -> bool {
    let had_contents = done.stored.as_ref().and_then(|stored| stored.size).is_some_and(|s| s > 0);
    had_contents && version_here(&done.destination).await.is_some_and(|now| now.size == Some(0))
}

fn changed_on_both(path: &RemotePath) -> Error {
    let message =
        text!("{path} was changed on the server and on this computer since it was downloaded");
    Error::new(ErrorKind::RemoteChanged, message)
}

/// Versions are only of use to whoever comes back later.
async fn finished(job: &DownloadJob<PathBuf>, saved: PathBuf, is_kept: bool) -> Done<PathBuf> {
    let stored = match is_kept {
        true => version_here(&saved).await,
        false => None,
    };
    Done { destination: saved, source: is_kept.then(|| job.metadata.fingerprint()), stored }
}

/// What an earlier try, of which not everything was written down, has done with a single file. Returns
/// where it is, if it is here. Fails if there is something else now than what the user wanted to replace.
async fn look_for_file(
    source: &Metadata,
    local: &Path,
    existing: Existing,
    ledger: &Ledger<PathBuf>,
) -> Result<Option<PathBuf>> {
    let name = local.file_name().unwrap_or_default().to_string_lossy();
    for name in candidates(name.as_bytes(), existing, false) {
        let candidate = match name == local.file_name().unwrap_or_default().as_encoded_bytes() {
            true => local.to_owned(),
            false => local.with_file_name(String::from_utf8_lossy(&name).as_ref()),
        };
        if is_copy_of(&candidate, source).await {
            return Ok(Some(candidate));
        }
        if tokio::fs::symlink_metadata(&candidate).await.is_err() {
            break;
        }
    }
    if existing == Existing::Replace
        && ledger.log.replaces() != Some(version_here(local).await)
        && tokio::fs::symlink_metadata(local).await.is_ok()
    {
        return Err(Error::new(
            ErrorKind::AlreadyExists,
            text!("{path} was changed in the meantime", path = local.display()),
        ));
    }
    Ok(None)
}

async fn save(
    session: &Session,
    remote: &RemotePath,
    selected: Option<EntryKind>,
    local: &Path,
    existing: Existing,
    ledger: &Ledger<PathBuf>,
) -> Result<(PathBuf, Vec<Problem>)> {
    let tally = &ledger.tally;
    tally.reset();
    let is_kept = ledger.log.is_kept();
    let is_again = ledger.begin();
    let share = Share::new(tally, remote, 0);
    let progress = |p: Progress| {
        if !tally.counted.swap(true, Relaxed) {
            tally.expect(0);
        }
        share.update(p);
    };
    let trail = ledger.trail(remote.as_bytes(), is_again);
    let trail = trail.as_ref();
    if is_again && selected != Some(EntryKind::Directory) && ledger.root().is_none() {
        let source = retry(session, || session.follow_for_download(remote, selected)).await?;
        let found = match source.kind {
            EntryKind::Directory => None,
            _ => look_for_file(&source, local, existing, ledger).await.inspect_err(|_| {
                // Whatever the user decides, it starts over.
                if let Some(trail) = trail {
                    remove_part(local, trail);
                }
            })?,
        };
        if let Some(saved) = found {
            tally.expect(source.size.unwrap_or(0));
            tally.counted.store(true, Relaxed);
            if let Some(trail) = trail {
                remove_part(local, trail);
            }
            share.update(Progress { transferred: source.size.unwrap_or(0), total: source.size });
            share.finish();
            return Ok((saved, vec![]));
        }
    } else if is_kept && existing == Existing::Replace && selected != Some(EntryKind::Directory) {
        ledger.log.will_replace(version_here(local).await);
    }
    if !is_again {
        // Or the next try would not look for what this one has saved.
        ledger.log.written().await;
    }
    let (is_dir, probed_bulk) = match session
        .download_direct(remote, selected, local, existing, true, trail, &progress)
        .await?
    {
        DirectDownload::Saved(saved) => {
            if !tally.counted.swap(true, Relaxed) {
                tally.expect(0);
            }
            share.finish();
            return Ok((saved, vec![]));
        }
        DirectDownload::Directory(bulk) => (true, bulk),
        DirectDownload::Fallback => (false, None),
    };
    if !is_dir {
        let source = retry(session, || session.follow_for_download(remote, selected)).await?;
        if source.kind != EntryKind::Directory {
            let size = source.size.unwrap_or(0);
            tally.expect(size);
            tally.counted.store(true, Relaxed);
            drop(share);
            let share = Share::new(tally, remote, size);
            let progress = |p| share.update(p);
            let known = Some(source);
            let (saved, _) = download_known(
                session, remote, local, existing, None, known, None, true, trail, progress,
            )
            .await?;
            share.finish();
            return Ok((saved, vec![]));
        }
    }
    drop(share);

    let (root, root_fresh) = match ledger.root() {
        Some(root) => make_local_dir(&root, Existing::Replace, false)?,
        None => make_local_dir(local, existing, is_again)?,
    };
    ledger.set_root(&root);
    ledger.log.written().await;
    if is_again {
        ledger.recall_names(remote);
    }

    let bulk = match probed_bulk {
        Some(bulk) => Some(bulk),
        None => session.open_bulk().await?,
    };
    let small_limit = bulk.as_ref().map_or(0, |b| b.small_file_limit());
    let concurrency = bulk.as_ref().map_or(session.transfers_at_once(), |b| b.concurrency());
    let disk_io = Semaphore::new(LOCAL_DISK_CONCURRENCY);
    let mem_budget = Semaphore::new(SMALL_MEM_BUDGET_KIB);
    let deferred: Mutex<Vec<(DownloadJob<PathBuf>, Existing)>> = Mutex::default();

    let problems = &Problems::of(tally);
    let (sender, receiver) = mpsc::unbounded_channel();
    let find = async {
        find_remote(
            session,
            bulk.as_deref(),
            remote.clone(),
            &ThisComputer { names: &ledger.names },
            (root.clone(), root_fresh),
            tally,
            problems,
            sender,
        )
        .await?;
        tally.counted.store(true, Relaxed);
        Ok(())
    };
    let copy = |mut job: DownloadJob<PathBuf>| {
        let bulk = bulk.as_deref();
        let (disk_io, mem_budget, deferred) = (&disk_io, &mem_budget, &deferred);
        async move {
            let size = job.metadata.size.unwrap_or(0);
            let share = Share::new(tally, &job.source, size);
            let mut existing = existing;
            match ledger.finished(job.source.as_bytes()) {
                Some(done) => {
                    match problems.tolerate(&job.source, is_still_here(&done.destination).await)? {
                        // New files are not flushed to the disk, so all that is left of it after a power
                        // cut may be its name.
                        Some(true) if was_emptied(&done).await => {
                            job.destination = done.destination;
                            existing = Existing::Replace;
                        }
                        Some(true) => {
                            let now = job.metadata.fingerprint();
                            let is_other = |then| is_same_version(&then, &now) == Some(false);
                            if !done.source.is_some_and(is_other) {
                                share.finish();
                                return Ok(());
                            }
                            // There is a new one, which can only take the place of what we saved.
                            if version_here(&done.destination).await != done.stored {
                                problems.add(&job.source, changed_on_both(&job.source));
                                return Ok(());
                            }
                            job.destination = done.destination;
                            existing = Existing::Replace;
                        }
                        Some(false) => {}
                        None => return Ok(()),
                    }
                }
                None if is_again && is_copy_of(&job.destination, &job.metadata).await => {
                    if let Some(trail) = ledger.trail(job.source.as_bytes(), is_again) {
                        remove_part(&job.destination, &trail);
                    }
                    let done = finished(&job, job.destination.clone(), is_kept).await;
                    ledger.finish(job.source.as_bytes(), &job.destination, done, &share);
                    return Ok(());
                }
                None => {}
            }
            let mut saved_via_bulk = None;
            if let Some(bulk) = bulk
                && job.metadata.size.is_some_and(|s| s <= small_limit)
                && job.metadata.kind != EntryKind::Symlink
            {
                let _mem = mem_budget.acquire_many(budget_kib(size)).await.expect("never closed");
                let data = retry_bulk(session, &tally.files_done, || {
                    super::bulk::read_exact_small(bulk, &job.source, size)
                })
                .await;
                match data {
                    Ok(data) => {
                        let len = data.len() as u64;
                        share.update(Progress { transferred: len, total: Some(len) });
                        let _disk = disk_io.acquire().await.expect("never closed");
                        let dest = job.destination.clone();
                        let modified = job.metadata.modified;
                        let fresh_dir = job.fresh_dir;
                        let result = tokio::task::spawn_blocking(move || {
                            save_small_file(&dest, &data, modified, existing, fresh_dir)
                        })
                        .await
                        .map_err(|e| Error::new(ErrorKind::LocalIo, e.to_string()))
                        .and_then(|res| res);
                        saved_via_bulk = problems.tolerate(&job.source, result)?;
                        if saved_via_bulk.is_none() {
                            return Ok(());
                        }
                    }
                    Err(error)
                        if matches!(error.kind, ErrorKind::TooLarge | ErrorKind::RemoteChanged) =>
                    {
                        // The file grew past the bulk budget; stream it instead with fresh
                        // metadata, which is also what the ledger is to remember.
                        let now = follow(session, Some(bulk), &job.source).await;
                        let Some(now) = problems.tolerate(&job.source, now)? else {
                            return Ok(());
                        };
                        share.update(Progress { transferred: 0, total: now.size });
                        job.known = Some(now.clone());
                        job.metadata = now;
                    }
                    Err(error) => {
                        problems.tolerate(&job.source, Err::<(), _>(error))?;
                        return Ok(());
                    }
                }
            }
            let saved = if let Some(saved) = saved_via_bulk {
                saved
            } else {
                let crowded = match bulk {
                    Some(bulk) => bulk.is_crowded().await,
                    None => false,
                };
                if crowded {
                    deferred.lock().unwrap().push((job, existing));
                    return Ok(());
                }
                let trail = ledger.trail(job.source.as_bytes(), is_again);
                let result =
                    download_one(session, &mut job, existing, trail.as_ref(), &share).await;
                match problems.tolerate(&job.source, result)? {
                    Some(saved) => saved,
                    None => return Ok(()),
                }
            };
            let done = finished(&job, saved, is_kept).await;
            ledger.finish(job.source.as_bytes(), &job.destination, done, &share);
            Ok(())
        }
    };
    tokio::try_join!(find, work(concurrency, receiver, copy))?;
    drop(bulk);
    let deferred = deferred.into_inner().unwrap();
    if !deferred.is_empty() {
        stream::iter(deferred.into_iter().map(Ok::<_, Error>))
            .try_for_each_concurrent(
                session.transfers_at_once(),
                |(mut job, existing)| async move {
                    let size = job.metadata.size.unwrap_or(0);
                    let share = Share::new(tally, &job.source, size);
                    let trail = ledger.trail(job.source.as_bytes(), is_again);
                    let result =
                        download_one(session, &mut job, existing, trail.as_ref(), &share).await;
                    if let Some(saved) = problems.tolerate(&job.source, result)? {
                        let done = finished(&job, saved, is_kept).await;
                        ledger.finish(job.source.as_bytes(), &job.destination, done, &share);
                    }
                    Ok(())
                },
            )
            .await?;
    }
    Ok((root, problems.take(session)))
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize},
    };

    use super::{
        super::{copy::tests::Replaced, journal::tests::Memory},
        *,
    };
    use crate::{Remote, fake::Fake};

    #[tokio::test]
    async fn a_cold_file_download_needs_only_one_login() {
        use crate::{Connector, Purpose, Remote};

        struct Once(Fake, AtomicBool);

        #[async_trait::async_trait]
        impl Connector for Once {
            async fn open(&self, purpose: Purpose) -> Result<Box<dyn Remote>> {
                assert!(!self.1.swap(true, Relaxed), "second login");
                self.0.open(purpose).await
            }
        }

        let fake = Fake::new(|_, _| Ok(()));
        fake.state.lock().unwrap().put("/file", "hello", 100);
        let session = Session::new(Once(fake, AtomicBool::new(false)), 1);
        let local = tempfile::tempdir().unwrap();
        let dest = local.path().join("copy");
        download_tree(&session, &"/file".into(), &dest, Existing::Fail, &Ledger::default())
            .await
            .unwrap();
        assert_eq!(std::fs::read(dest).unwrap(), b"hello");
    }

    #[tokio::test]
    async fn a_cold_folder_download_keeps_the_connection_that_looked_it_up() {
        use crate::{Connector, Purpose, Remote};

        struct Counted(Fake, std::sync::Arc<std::sync::atomic::AtomicUsize>);

        #[async_trait::async_trait]
        impl Connector for Counted {
            async fn open(&self, purpose: Purpose) -> Result<Box<dyn Remote>> {
                self.1.fetch_add(1, Relaxed);
                self.0.open(purpose).await
            }
        }

        let fake = Fake::new(|_, _| Ok(()));
        {
            let mut state = fake.state.lock().unwrap();
            state.folders.insert("/folder".into());
            state.put("/folder/file", "hello", 100);
        }
        let logins = std::sync::Arc::default();
        let session = Session::new(Counted(fake, std::sync::Arc::clone(&logins)), 1);
        let local = tempfile::tempdir().unwrap();
        let dest = local.path().join("copy");
        download_tree(&session, &"/folder".into(), &dest, Existing::Fail, &Ledger::default())
            .await
            .unwrap();
        assert_eq!(std::fs::read(dest.join("file")).unwrap(), b"hello");
        assert_eq!(logins.load(Relaxed), 2, "one to list, one to transfer");
    }

    #[tokio::test]
    async fn download_tree_streams_files_that_outgrow_bulk_read_budget() {
        use async_trait::async_trait;

        use crate::{BulkRemote, Connector, Entry, Onto, Purpose, Remote};

        #[derive(Clone)]
        struct GrowingFileRemote(Fake);

        #[async_trait]
        impl Connector for GrowingFileRemote {
            async fn open(&self, purpose: Purpose) -> Result<Box<dyn Remote>> {
                self.0.open(purpose).await
            }

            async fn open_bulk(&self) -> Result<Option<Arc<dyn BulkRemote>>> {
                Ok(Some(Arc::new(self.clone())))
            }
        }

        #[async_trait]
        impl BulkRemote for GrowingFileRemote {
            fn concurrency(&self) -> usize {
                4
            }
            fn small_file_limit(&self) -> u64 {
                64 * 1024
            }
            async fn list_stream(
                &self,
                _: &RemotePath,
                on_batch: &mut (dyn FnMut(Vec<Entry>) + Send),
            ) -> Result<()> {
                // Listed as 4 KiB, well under `small_file_limit`.
                on_batch(vec![Entry {
                    name: b"grown.bin".to_vec(),
                    metadata: Metadata { size: Some(4096), ..Metadata::new(EntryKind::File) },
                }]);
                Ok(())
            }
            async fn stat(&self, path: &RemotePath) -> Result<Metadata> {
                self.0.clone().stat(path).await
            }
            async fn follow(&self, path: &RemotePath) -> Result<Metadata> {
                self.stat(path).await
            }
            async fn read_small(&self, path: &RemotePath, _: Option<u64>) -> Result<Vec<u8>> {
                // By open time, the file has grown far past the bulk budget.
                Err(Error::new(ErrorKind::TooLarge, format!("{path} exceeds bulk budget")))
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

        let payload = "Z".repeat(1024 * 1024);
        let streamed = Arc::new(AtomicBool::new(false));
        let has_streamed = streamed.clone();
        let fake = Fake::new(move |_, step| {
            has_streamed.fetch_or(step == "read /share/dir/grown.bin", Relaxed);
            Ok(())
        });
        {
            let mut state = fake.state.lock().unwrap();
            state.folders.insert("/share/dir".into());
            state.put("/share/dir/grown.bin", &payload, 1000);
        }
        let session = Session::new(GrowingFileRemote(fake), 2);
        let local = tempfile::tempdir().unwrap();
        let dest = local.path().join("copy");
        let (_, problems) = download_tree(
            &session,
            &"/share/dir".into(),
            &dest,
            Existing::Fail,
            &Ledger::default(),
        )
        .await
        .unwrap();
        assert!(problems.is_empty(), "{problems:?}");
        assert!(streamed.load(Relaxed), "expected oversized file to fall back to streaming");
        assert_eq!(std::fs::read(dest.join("grown.bin")).unwrap(), payload.as_bytes());
    }

    /// On this computer, `README` and `readme` may be the same.
    #[tokio::test]
    async fn trying_again_does_not_mix_up_names_that_differ_only_in_case() {
        for existing in [Existing::Replace, Existing::KeepBoth, Existing::Fail] {
            let is_locked = Arc::new(AtomicBool::new(true));
            let locked = is_locked.clone();
            let fake = Fake::new(move |_, step| {
                match step == "read /dir/readme" && locked.load(Relaxed) {
                    true => Err(Error::new(ErrorKind::PermissionDenied, "locked")),
                    false => Ok(()),
                }
            });
            {
                let mut state = fake.state.lock().unwrap();
                state.folders.insert("/dir".into());
                state.put("/dir/README", "upper", 1000);
                state.put("/dir/readme", "lower", 1000);
            }
            let session = Session::new(fake.clone(), 2);
            let local = tempfile::tempdir().unwrap();
            let dest = local.path().join("copy");
            let ledger = Ledger::default();
            let dir = "/dir".into();
            let run = || download_tree(&session, &dir, &dest, existing, &ledger);
            assert_eq!(run().await.unwrap().1.len(), 1);

            is_locked.store(false, Relaxed);
            fake.state.lock().unwrap().is_reversed = true;
            let (_, problems) = run().await.unwrap();
            assert!(problems.is_empty(), "{problems:?}");
            let read = |name| std::fs::read_to_string(dest.join(name)).unwrap();
            assert_eq!((read("README"), read("readme 2")), ("upper".into(), "lower".into()));
            assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 2, "{existing:?}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn merging_does_not_leave_the_folder_by_a_link() {
        let fake = Fake::new(|_, _| Ok(()));
        {
            let mut state = fake.state.lock().unwrap();
            state.folders.extend(["/dir".into(), "/dir/inner".into()]);
            state.put("/dir/inner/file", "new", 1000);
            state.put("/dir/other", "other", 1000);
        }
        let local = tempfile::tempdir().unwrap();
        let (dest, outside) = (local.path().join("copy"), local.path().join("outside"));
        std::fs::create_dir(&dest).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("file"), "precious").unwrap();
        std::os::unix::fs::symlink(&outside, dest.join("inner")).unwrap();
        let session = Session::new(fake, 2);
        let merge = async |to: &Path| {
            let ledger = Ledger::default();
            let dir = "/dir".into();
            download_tree(&session, &dir, to, Existing::Replace, &ledger).await.unwrap().1
        };
        let problems = merge(&dest).await;
        assert_eq!(std::fs::read_to_string(outside.join("file")).unwrap(), "precious");
        assert_eq!(std::fs::read_to_string(dest.join("other")).unwrap(), "other");
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].path, "/dir/inner");

        // Unlike the one that was asked for.
        let link = local.path().join("link");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert!(merge(&link).await.is_empty());
        assert_eq!(std::fs::read_to_string(outside.join("inner/file")).unwrap(), "new");
    }

    /// Downloads `/dir`, which has `a`, two times. By the time that is read, it is not what was listed.
    async fn download_replaced(session: &Session, fake: &Fake, reads: &AtomicUsize) {
        {
            let mut state = fake.state.lock().unwrap();
            state.folders.insert("/dir".into());
            state.put("/dir/a", "old", 1000);
        }
        let local = tempfile::tempdir().unwrap();
        let dest = local.path().join("copy");
        let ledger = Ledger::kept(Arc::<Memory>::default(), 1, local.path(), []);
        for _ in 0..2 {
            let (_, problems) =
                download_tree(session, &"/dir".into(), &dest, Existing::Fail, &ledger)
                    .await
                    .unwrap();
            assert!(problems.is_empty(), "{problems:?}");
            assert_eq!(std::fs::read(dest.join("a")).unwrap(), b"newer");
            let found = fake.clone().stat(&"/dir/a".into()).await.unwrap();
            let done = ledger.finished(b"/dir/a").unwrap();
            assert_eq!(done.source, Some(found.fingerprint()));
            let totals = ledger.tally.totals();
            assert_eq!((totals.bytes, totals.bytes_done), (5, 5));
        }
        assert_eq!(reads.load(Relaxed), 1, "it was there already");
    }

    #[tokio::test]
    async fn a_small_file_that_was_replaced_is_remembered_as_what_it_is_now() {
        let reads = Arc::new(AtomicUsize::new(0));
        let count = reads.clone();
        let fake = Fake::new(move |_, step| {
            count.fetch_add(usize::from(step == "read /dir/a"), Relaxed);
            Ok(())
        });
        let session = Session::new(Replaced(fake.clone()), 2);
        download_replaced(&session, &fake, &reads).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_file_that_was_replaced_between_tries_is_remembered_as_what_it_is_now() {
        let reads = Arc::new(AtomicUsize::new(0));
        let count = reads.clone();
        let mut is_first = true;
        let fake = Fake::new(move |files, step| {
            if step == "read /dir/a" {
                if std::mem::take(&mut is_first) {
                    files.put("/dir/a", "newer", 500);
                    return Err(Error::lost("cut off"));
                }
                count.fetch_add(1, Relaxed);
            }
            Ok(())
        });
        let session = Session::new(fake.clone(), 2);
        download_replaced(&session, &fake, &reads).await;
    }
}
