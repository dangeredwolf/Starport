//! From this computer to a server.

use std::{
    collections::{HashMap, VecDeque},
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{Mutex, atomic::Ordering::Relaxed},
};

use futures_util::{StreamExt, TryStreamExt, future::BoxFuture, stream, stream::FuturesUnordered};
use starport_text::text;
use tokio::sync::{OnceCell, Semaphore, mpsc, watch};

use super::{
    Existing, Problem, Problems, SAME_NAME,
    bulk::{
        BULK_MKDIR_CONCURRENCY, LOCAL_DISK_CONCURRENCY, SMALL_MEM_BUDGET_KIB, budget_kib, work,
    },
    copy_ledger::is_same_version,
    every_name_is_taken,
    find::{Found, find_local_stream},
    journal::{Done, agreed, not_agreed, path_bytes},
    names::{candidates, remote_name},
    place::{
        is_still_there, make_remote_dir, replaceable, reserve_remote_dir, store,
        store_small_pinned, tells_case_apart, version_here,
    },
    tally::{Ledger, Share, Tally, local_version},
};
use crate::{
    DirPin, EntryKind, Error, ErrorKind, Expect, Fingerprint, Metadata, Progress, RemotePath,
    Result, Session,
    transfer::{upload, upload_known},
};

struct UploadJob {
    /// What the ledger knows it by: where it is in the folder that is being sent.
    key: Vec<u8>,
    source: PathBuf,
    destination: RemotePath,
    size: u64,
    fresh_dir: bool,
    /// Present when this file's parent folder was freshly queued on a FIFO bulk channel so the
    /// file's `OPEN` can pipeline right behind the parent's `MKDIR` in the same round trip.
    dir_pin: Option<(DirPin, watch::Receiver<Option<bool>>)>,
}

/// Reads a file that had `size` bytes when it was found. `None` if it has a different size by now, or
/// changes meanwhile, as then this may be neither the old version nor the new one.
pub(super) fn read_whole(path: &Path, size: u64) -> io::Result<Option<(Vec<u8>, Fingerprint)>> {
    let file = std::fs::File::open(path)?;
    let before = local_version(&file.metadata()?);
    if before.size != Some(size) {
        return Ok(None);
    }
    let mut data = Vec::with_capacity(size as usize + 1);
    // One byte more is enough to know that it has grown.
    file.take(size + 1).read_to_end(&mut data)?;
    // By path, because many editors replace the file rather than rewrite it.
    let is_same = data.len() as u64 == size && local_version(&std::fs::metadata(path)?) == before;
    Ok(is_same.then_some((data, before)))
}

/// Like [`upload`], with a tally for tracking progress.
pub async fn upload_file(
    session: &Session,
    local: &Path,
    remote: &RemotePath,
    expect: Expect,
    tally: &Tally,
) -> Result<Metadata> {
    tally.reset();
    let size = tokio::fs::metadata(local)
        .await
        .map_err(|e| Error::local(text!("cannot read {local}", local = local.display()), e))?
        .len();
    tally.expect(size);
    tally.counted.store(true, Relaxed);
    let share = Share::new(tally, local.display(), size);
    let metadata = upload(session, local, remote, expect, |p| share.update(p)).await?;
    share.finish();
    Ok(metadata)
}

/// Stores a file next to `remote` under the next free name, or as `remote` if that is free.
pub async fn upload_copy(
    session: &Session,
    local: &Path,
    remote: &RemotePath,
    tally: &Tally,
) -> Result<(RemotePath, Metadata)> {
    let name = remote.file_name().unwrap_or_default();
    for name in candidates(name, Existing::KeepBoth, false) {
        let target = remote.sibling(&name);
        match upload_file(session, local, &target, Expect::Absent, tally).await {
            Err(error) if error.kind == ErrorKind::AlreadyExists => {}
            result => return Ok((target, result?)),
        }
    }
    Err(every_name_is_taken())
}

fn changed_since(path: &Path) -> Error {
    let path = path.display();
    Error::new(ErrorKind::LocalChanged, text!("{path} was changed after it had been uploaded"))
}

/// Uploads a file, or a folder with everything in it, into `folder`. Returns its path there,
/// which `Existing::KeepBoth` may have changed.
pub async fn upload_tree(
    session: &Session,
    local: &Path,
    folder: &RemotePath,
    existing: Existing,
    ledger: &Ledger<RemotePath>,
) -> Result<(RemotePath, Vec<Problem>)> {
    let tally = &ledger.tally;
    tally.reset();
    let cannot_read = |e| Error::local(text!("cannot read {local}", local = local.display()), e);
    let source = tokio::fs::metadata(local).await.map_err(cannot_read)?;
    let name = local.file_name().ok_or_else(|| {
        Error::new(ErrorKind::InvalidInput, text!("{local} has no name", local = local.display()))
    })?;
    let name = remote_name(name.as_encoded_bytes());

    session.enter(folder).await?;
    let is_kept = ledger.log.is_kept();
    let is_again = ledger.begin();
    if !source.is_dir() {
        if !source.is_file() {
            return Err(Error::new(
                ErrorKind::Unsupported,
                text!("{local} is not a regular file", local = local.display()),
            ));
        }
        tally.expect(source.len());
        tally.counted.store(true, Relaxed);
        let share = Share::new(tally, local.display(), source.len());
        // The last one that was tried, and it may have worked.
        let tried = ledger.root().filter(|_| is_kept);
        let tried_name = tried.as_ref().and_then(RemotePath::file_name);
        let is_again = is_again && tried.is_some();
        let expect = agreed(session, &folder.join(&name), existing, is_again, &ledger.log).await?;
        let mut result = Err(every_name_is_taken());
        for name in candidates(&name, existing, false)
            .skip_while(|name| tried_name.is_some_and(|tried| tried != &name[..]))
        {
            let target = folder.join(&name);
            let is_again = tried.as_ref() == Some(&target);
            if is_kept {
                ledger.set_root(&target);
                ledger.log.written().await;
            }
            let trail = ledger.trail(b"", is_again);
            let trail = trail.as_ref();
            let progress = |p| share.update(p);
            result = match session.upload_direct(local, &target, expect, trail, &progress).await {
                Ok(true) => Ok(target),
                Ok(false) => upload_known(session, local, &target, expect, trail, progress)
                    .await
                    .map(|_| target),
                Err(error) => Err(error),
            }
            .map_err(|error| not_agreed(error, existing, is_again));
            if !matches!(&result, Err(error) if error.kind == ErrorKind::AlreadyExists) {
                break;
            }
            // Until the user has agreed to replace what is there now.
            if !(is_again && existing == Existing::Replace) {
                ledger.unset_root();
            }
        }
        let target = result?;
        share.finish();
        return Ok((target, vec![]));
    }

    let bulk = session.open_bulk().await?;
    let small_limit = bulk.as_ref().map_or(0, |b| b.small_file_limit());
    let concurrency = bulk.as_ref().map_or(session.transfers_at_once(), |b| b.concurrency());
    let disk_io = Semaphore::new(LOCAL_DISK_CONCURRENCY);
    let mem_budget = Semaphore::new(SMALL_MEM_BUDGET_KIB);
    let deferred: Mutex<Vec<(UploadJob, Expect)>> = Mutex::default();

    let is_object_storage = bulk.as_deref().is_some_and(|bulk| bulk.is_object_storage(folder));
    // Some servers say that they have made a folder even if it was there before. So nothing counts as
    // new once somebody had the time to add files.
    let is_again = is_again || ledger.root().is_some();
    let (root, root_fresh) = match ledger.root() {
        // Usually it is still there.
        Some(root) => {
            let name = root.file_name().unwrap_or_default();
            reserve_remote_dir(
                session,
                bulk.as_deref(),
                folder,
                name,
                Existing::Replace,
                &ledger.begun,
            )
            .await?
        }
        None => {
            reserve_remote_dir(session, bulk.as_deref(), folder, &name, existing, &ledger.begun)
                .await?
        }
    };
    ledger.set_root(&root);
    ledger.log.written().await;

    let problems = &Problems::of(tally);
    let (found_tx, mut found_rx) = mpsc::unbounded_channel();
    let scan_local = {
        let (local, root) = (local.to_owned(), root.clone());
        tokio::task::spawn_blocking(move || find_local_stream(&local, root, found_tx))
    };

    let (sender, receiver) = mpsc::unbounded_channel();
    let prepare = async {
        // Taken in, so that the workers stop once the last job is handed out.
        let sender = sender;
        let bulk_ref = bulk.as_deref();
        let mkdir_concurrency = if bulk_ref.is_some() { BULK_MKDIR_CONCURRENCY } else { 2 };
        let allow_pipeline = root_fresh && !is_again;

        type DirWait = (DirPin, watch::Receiver<Option<bool>>);
        type ReadyDir = (PathBuf, RemotePath, Option<DirWait>);
        type ActiveMkdir<'a> = BoxFuture<'a, Result<(PathBuf, Option<bool>)>>;

        enum DirState {
            Ready(bool),
            Pipelined(DirPin, watch::Receiver<Option<bool>>),
            Failed,
        }

        let mut created: HashMap<PathBuf, DirState> = HashMap::new();
        created.insert(PathBuf::new(), DirState::Ready(root_fresh));
        let mut waiting_files: HashMap<PathBuf, Vec<(PathBuf, RemotePath, u64)>> = HashMap::new();
        let mut waiting_dirs: HashMap<PathBuf, Vec<(PathBuf, RemotePath)>> = HashMap::new();
        let mut ready_dirs: VecDeque<ReadyDir> = VecDeque::new();
        let mut active_mkdirs: FuturesUnordered<ActiveMkdir<'_>> = FuturesUnordered::new();
        let mut scan_done = false;
        let can_have_both = OnceCell::new();
        // On object storage, folders exist through their files; only empty folders need markers.
        let mut unpopulated_dirs: HashMap<PathBuf, RemotePath> = HashMap::new();
        if is_object_storage && root_fresh {
            unpopulated_dirs.insert(PathBuf::new(), root.clone());
        }

        let make_one = |(rel, destination): (PathBuf, RemotePath)| -> ActiveMkdir<'_> {
            Box::pin(async move {
                let parent = destination.parent();
                let name = destination.file_name().unwrap_or_default();
                let made = make_remote_dir(
                    session,
                    bulk_ref,
                    &parent,
                    name,
                    Existing::Replace,
                    &ledger.begun,
                )
                .await;
                let fresh = problems.tolerate(&destination, made)?.map(|(_, fresh)| fresh);
                Ok((rel, fresh))
            })
        };

        let enqueue_file =
            |path: PathBuf,
             destination: RemotePath,
             size: u64,
             fresh_dir: bool,
             dir_pin: Option<(DirPin, watch::Receiver<Option<bool>>)>| {
                let fresh_dir = fresh_dir && !is_again;
                let _ = sender.send(UploadJob {
                    key: path_bytes(&path),
                    source: local.join(path),
                    destination,
                    size,
                    fresh_dir,
                    dir_pin,
                });
            };

        let mark_failed_subtree =
            |dir: PathBuf,
             created: &mut HashMap<PathBuf, DirState>,
             waiting_files: &mut HashMap<PathBuf, Vec<(PathBuf, RemotePath, u64)>>,
             waiting_dirs: &mut HashMap<PathBuf, Vec<(PathBuf, RemotePath)>>| {
                let mut stack = vec![dir];
                while let Some(bad) = stack.pop() {
                    created.insert(bad.clone(), DirState::Failed);
                    waiting_files.remove(&bad);
                    if let Some(children) = waiting_dirs.remove(&bad) {
                        stack.extend(children.into_iter().map(|(path, _)| path));
                    }
                }
            };

        loop {
            while active_mkdirs.len() < mkdir_concurrency
                && let Some((rel, destination, parent_pin)) = ready_dirs.pop_front()
            {
                let queued = if allow_pipeline {
                    let parent_tok = parent_pin.as_ref().map(|(pin, _)| pin);
                    bulk_ref.and_then(|b| b.queue_make_dir(&destination, parent_tok))
                } else {
                    None
                };
                if let Some(pending) = queued {
                    let (ready_tx, ready_rx) = watch::channel(None);
                    let pin = pending.pin;
                    let done = pending.done;
                    created.insert(rel.clone(), DirState::Pipelined(pin.clone(), ready_rx.clone()));
                    // Immediately release waiting files and child folders so they pipeline right
                    // behind this `mkdir` on the same FIFO channel in the same RTT.
                    if let Some(files) = waiting_files.remove(&rel) {
                        for (path, dest, size) in files {
                            enqueue_file(
                                path,
                                dest,
                                size,
                                true,
                                Some((pin.clone(), ready_rx.clone())),
                            );
                        }
                    }
                    if let Some(children) = waiting_dirs.remove(&rel) {
                        for (child_rel, child_dest) in children {
                            ready_dirs.push_back((
                                child_rel,
                                child_dest,
                                Some((pin.clone(), ready_rx.clone())),
                            ));
                        }
                    }
                    let parent_ready = parent_pin.map(|(_, rx)| rx);
                    active_mkdirs.push(Box::pin(async move {
                        let first = done.await;
                        let outcome = match first {
                            Ok(()) => Ok((destination.clone(), true)),
                            Err(err) => {
                                if let Some(mut parent_rx) = parent_ready {
                                    let parent_ok = parent_rx
                                        .wait_for(Option::is_some)
                                        .await
                                        .ok()
                                        .and_then(|v| *v)
                                        .unwrap_or(false);
                                    if !parent_ok {
                                        let _ = ready_tx.send(Some(false));
                                        return Ok((rel, None));
                                    }
                                }
                                if err.is_transient()
                                    || matches!(
                                        err.kind,
                                        ErrorKind::AlreadyExists | ErrorKind::NotFound
                                    )
                                {
                                    let parent = destination.parent();
                                    let name = destination.file_name().unwrap_or_default();
                                    make_remote_dir(
                                        session,
                                        bulk_ref,
                                        &parent,
                                        name,
                                        Existing::Replace,
                                        &ledger.begun,
                                    )
                                    .await
                                } else {
                                    Err(err)
                                }
                            }
                        };
                        let fresh =
                            problems.tolerate(&destination, outcome)?.map(|(_, fresh)| fresh);
                        let _ = ready_tx.send(Some(fresh.is_some()));
                        Ok((rel, fresh))
                    }));
                } else {
                    active_mkdirs.push(make_one((rel, destination)));
                }
            }
            if scan_done && active_mkdirs.is_empty() && ready_dirs.is_empty() {
                break;
            }
            tokio::select! {
                item = found_rx.recv(), if !scan_done => {
                    let Some(item) = item else {
                        scan_done = true;
                        tally.counted.store(true, Relaxed);
                        if is_object_storage {
                            for (path, destination) in unpopulated_dirs.drain() {
                                ready_dirs.push_back((path, destination, None));
                            }
                        }
                        continue;
                    };
                    match item {
                        Found::Problem(problem) => {
                            problems.0.lock().unwrap().push(problem);
                        }
                        // Some servers take both names to be the same, and one would end up in the
                        // place of the other.
                        Found::Folder { path, clashes: true, .. }
                        | Found::File { path, clashes: true, .. }
                            if !*can_have_both
                                .get_or_init(|| async {
                                    is_object_storage || tells_case_apart(session, &root).await
                                })
                                .await =>
                        {
                            problems.skipped(local.join(&path).display(), SAME_NAME);
                            // So that nothing in it is sent either. A file has no use for this.
                            created.insert(path, DirState::Failed);
                        }
                        Found::Folder { path, destination, .. } => {
                            let parent = path.parent().unwrap_or(Path::new("")).to_path_buf();
                            if is_object_storage {
                                unpopulated_dirs.remove(&parent);
                                created.insert(path.clone(), DirState::Ready(root_fresh));
                                unpopulated_dirs.insert(path, destination);
                            } else {
                                match created.get(&parent) {
                                    Some(DirState::Ready(_)) => {
                                        ready_dirs.push_back((path, destination, None));
                                    }
                                    Some(DirState::Pipelined(pin, ready)) => {
                                        ready_dirs.push_back((
                                            path,
                                            destination,
                                            Some((pin.clone(), ready.clone())),
                                        ));
                                    }
                                    Some(DirState::Failed) => {
                                        created.insert(path, DirState::Failed);
                                    }
                                    None => {
                                        waiting_dirs
                                            .entry(parent)
                                            .or_default()
                                            .push((path, destination));
                                    }
                                }
                            }
                        }
                        Found::File { path, destination, size, .. } => {
                            tally.expect(size);
                            let parent = path.parent().unwrap_or(Path::new("")).to_path_buf();
                            if is_object_storage {
                                unpopulated_dirs.remove(&parent);
                            }
                            match created.get(&parent) {
                                Some(DirState::Ready(fresh)) => {
                                    enqueue_file(path, destination, size, *fresh, None);
                                }
                                Some(DirState::Pipelined(pin, ready)) => {
                                    enqueue_file(
                                        path,
                                        destination,
                                        size,
                                        true,
                                        Some((pin.clone(), ready.clone())),
                                    );
                                }
                                Some(DirState::Failed) => {}
                                None => {
                                    waiting_files
                                        .entry(parent)
                                        .or_default()
                                        .push((path, destination, size));
                                }
                            }
                        }
                    }
                }
                Some(res) = active_mkdirs.next(), if !active_mkdirs.is_empty() => {
                    let (dir, fresh) = res?;
                    match fresh {
                        Some(fresh) => {
                            created.insert(dir.clone(), DirState::Ready(fresh));
                            if let Some(files) = waiting_files.remove(&dir) {
                                for (path, destination, size) in files {
                                    enqueue_file(path, destination, size, fresh, None);
                                }
                            }
                            if let Some(children) = waiting_dirs.remove(&dir) {
                                ready_dirs.extend(
                                    children.into_iter().map(|(p, d)| (p, d, None)),
                                );
                            }
                        }
                        None => {
                            mark_failed_subtree(
                                dir,
                                &mut created,
                                &mut waiting_files,
                                &mut waiting_dirs,
                            );
                        }
                    }
                }
            }
        }
        scan_local
            .await
            .map_err(|e| Error::new(ErrorKind::LocalIo, e.to_string()))?
            .map_err(cannot_read)?;
        Ok(())
    };
    // One at a time, for files that are not small.
    let stream_one = |(job, expect): (UploadJob, Expect)| async move {
        let share = Share::new(tally, job.source.display(), job.size);
        let share = &share;
        let source = &job.source;
        let trail = ledger.trail(&job.key, is_again);
        let trail = trail.as_ref();
        let version = match is_kept {
            true => version_here(source).await,
            false => None,
        };
        let send = |target: RemotePath, expect| async move {
            let progress = |p| share.update(p);
            if session.upload_direct(source, &target, expect, trail, &progress).await? {
                return Ok(Metadata::new(EntryKind::File));
            }
            upload_known(session, source, &target, expect, trail, progress).await
        };
        let result = store(&job.destination, existing, expect, send).await;
        if let Some((destination, stored)) = problems.tolerate(source.display(), result)? {
            let stored = stored.size.is_some().then(|| stored.fingerprint());
            let done = Done { destination, source: version, stored };
            ledger.finish(&job.key, &job.destination, done, share);
        }
        Ok(())
    };
    let copy = |mut job: UploadJob| {
        let bulk = bulk.as_deref();
        let (disk_io, mem_budget) = (&disk_io, &mem_budget);
        let (deferred, stream_one) = (&deferred, &stream_one);
        async move {
            let share = Share::new(tally, job.source.display(), job.size);
            let mut expect = replaceable(existing);
            if let Some(done) = ledger.finished(&job.key) {
                let is_there = is_still_there(session, bulk, &done.destination).await;
                match problems.tolerate(job.source.display(), is_there)? {
                    Some(true) => {
                        let now = version_here(&job.source).await;
                        let is_other =
                            |(then, now): (_, _)| is_same_version(&then, &now) == Some(false);
                        if !done.source.zip(now).is_some_and(is_other) {
                            share.finish();
                            return Ok(());
                        }
                        // There is a new one, which can only take the place of what we stored.
                        let Some(stored) = done.stored else {
                            problems.add(job.source.display(), changed_since(&job.source));
                            return Ok(());
                        };
                        job.destination = done.destination;
                        expect = Expect::Unchanged(stored);
                    }
                    Some(false) => {}
                    None => return Ok(()),
                }
            }
            let mut version = None;
            let mut uploaded_via_bulk = false;
            if let Some(bulk) = bulk
                && job.size <= small_limit
                && !matches!(expect, Expect::Unchanged(_))
            {
                let _mem =
                    mem_budget.acquire_many(budget_kib(job.size)).await.expect("never closed");
                let disk = disk_io.acquire().await.expect("never closed");
                let src = job.source.clone();
                let read_res = tokio::task::spawn_blocking(move || read_whole(&src, job.size))
                    .await
                    .map_err(|e| Error::new(ErrorKind::LocalIo, e.to_string()))
                    .and_then(|res| {
                        res.map_err(|e| {
                            Error::local(
                                text!("cannot read {source}", source = job.source.display()),
                                e,
                            )
                        })
                    });
                drop(disk);
                match read_res {
                    // It takes more care, and perhaps more memory than was set aside.
                    Ok(None) => {}
                    Ok(Some((data, read))) => {
                        version = is_kept.then_some(read);
                        let len = data.len() as u64;
                        let dir_pin = job.dir_pin.clone();
                        let write_res = store_small_pinned(
                            session,
                            bulk,
                            &job.destination,
                            &data,
                            existing,
                            job.fresh_dir,
                            dir_pin,
                            &ledger.begun,
                            &tally.files_done,
                        )
                        .await;
                        match write_res {
                            Ok(None) => {
                                // Only mark as uploaded if the parent folder actually succeeded
                                // (a permanently failed pipelined parent returns `Ok(None)` without
                                // recording a duplicate child error).
                                let parent_ok = match job.dir_pin.as_ref() {
                                    Some((_, rx)) => rx.borrow().unwrap_or(true),
                                    None => true,
                                };
                                if !parent_ok {
                                    return Ok(());
                                }
                                share.update(Progress { transferred: len, total: Some(len) });
                                uploaded_via_bulk = true;
                            }
                            // Complex replacement (e.g. symlink or read-only dir), or
                            // something is in the way: fall back.
                            Ok(Some(only)) => expect = only,
                            Err(error) => {
                                if problems
                                    .tolerate(job.source.display(), Err::<(), _>(error))?
                                    .is_none()
                                {
                                    return Ok(());
                                }
                            }
                        }
                    }
                    Err(error) => {
                        if problems.tolerate(job.source.display(), Err::<(), _>(error))?.is_none() {
                            return Ok(());
                        }
                    }
                }
            }
            if !uploaded_via_bulk {
                // Streaming uploads open their own session lease, so wait for any pipelined
                // parent `mkdir` to finish before starting.
                if let Some((_, mut ready)) = job.dir_pin.take() {
                    let parent_ok = ready
                        .wait_for(Option::is_some)
                        .await
                        .ok()
                        .and_then(|v| *v)
                        .unwrap_or(false);
                    if !parent_ok {
                        return Ok(());
                    }
                }
                let crowded = match bulk {
                    Some(bulk) => bulk.is_crowded().await,
                    None => false,
                };
                if crowded {
                    deferred.lock().unwrap().push((job, expect));
                    return Ok(());
                }
                return stream_one((job, expect)).await;
            }
            let destination = job.destination.clone();
            let done = Done { destination, source: version, stored: None };
            ledger.finish(&job.key, &job.destination, done, &share);
            Ok(())
        }
    };
    tokio::try_join!(prepare, work(concurrency, receiver, copy))?;
    drop(bulk);
    stream::iter(deferred.into_inner().unwrap().into_iter().map(Ok::<_, Error>))
        .try_for_each_concurrent(session.transfers_at_once(), stream_one)
        .await?;
    Ok((root, problems.take(session)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_files_that_changed_are_not_read_into_memory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        std::fs::write(&path, "four").unwrap();
        assert_eq!(read_whole(&path, 4).unwrap().unwrap().0, b"four");
        // It has grown or shrunk since it was found.
        for size in [0, 3, 5] {
            assert_eq!(read_whole(&path, size).unwrap(), None);
        }
        std::fs::write(&path, "").unwrap();
        assert_eq!(read_whole(&path, 0).unwrap().unwrap().0, b"");
        assert!(read_whole(&dir.path().join("missing"), 4).is_err());
    }
}
