//! From one server to another.

use std::{
    collections::HashSet,
    sync::{Mutex, atomic::Ordering::Relaxed},
    time::SystemTime,
};

use async_trait::async_trait;
use futures_util::{TryStreamExt, stream};
use starport_text::text;
use tokio::sync::{OnceCell, Semaphore, mpsc};

use super::{
    Existing, Problem, Problems,
    bulk::{SMALL_MEM_BUDGET_KIB, budget_kib, follow, retry_bulk, work},
    copy_ledger::{Copied, CopyLedger, is_settled},
    every_name_is_taken,
    find::{Destination, DownloadJob, find_remote},
    journal::{agreed, not_agreed},
    names::{candidates, folded},
    place::{
        make_remote_dir, remove_probe, replaceable, store, store_small_pinned, tells_case_apart,
    },
    stops_everything,
    tally::Share,
};
use crate::{
    BulkRemote, EntryKind, Error, ErrorKind, Expect, Fingerprint, Metadata, Progress, RemotePath,
    Result, Session,
    remote::temporary_name,
    transfer::{copy, retry},
};

/// Something on a server that is to be copied or moved to another one.
#[derive(Clone, Copy)]
pub struct Origin<'a> {
    pub session: &'a Session,
    pub path: &'a RemotePath,
    /// As listed. On S3 this distinguishes an object from a folder of the same name.
    pub kind: EntryKind,
}

/// Copies a file, or a folder with everything in it, into `folder` on another server. The data passes
/// through this computer, but is not kept there. Returns the path of the copy, which
/// `Existing::KeepBoth` may have changed.
pub async fn copy_entry(
    origin: Origin<'_>,
    to: &Session,
    folder: &RemotePath,
    existing: Existing,
    ledger: &CopyLedger,
) -> Result<(RemotePath, Vec<Problem>)> {
    copy_as(origin, to, folder, name_of(origin.path)?, existing, ledger).await
}

pub(super) fn name_of(path: &RemotePath) -> Result<&[u8]> {
    path.file_name().ok_or_else(|| {
        Error::new(ErrorKind::InvalidInput, text!("{path} cannot be copied as a whole"))
    })
}

/// Like [`copy_entry`], but `name` is what the copy is called.
pub(super) async fn copy_as(
    origin: Origin<'_>,
    to: &Session,
    folder: &RemotePath,
    name: &[u8],
    existing: Existing,
    ledger: &CopyLedger,
) -> Result<(RemotePath, Vec<Problem>)> {
    let Origin { session: from, path, kind } = origin;
    let started = SystemTime::now();
    let tally = ledger.tally();
    tally.reset();
    let own_name = name_of(path)?;
    from.enter(path).await?;
    to.enter(folder).await?;
    // From before looking at what it leads to.
    let link = match kind {
        EntryKind::Symlink => Some(retry(from, || from.stat(path)).await?),
        _ => None,
    };
    let link = link.filter(|found| found.kind == kind).map(|found| found.fingerprint());
    let source = match kind {
        EntryKind::Directory => Metadata::new(kind),
        _ => retry(from, || from.follow(path)).await?,
    };
    let is_folder = source.kind == EntryKind::Directory;
    let was_begun = ledger.begin();
    if ledger.root().is_none() {
        let replaced = (existing == Existing::Replace).then(|| folder.join(name));
        check_places(origin, to, folder, own_name, replaced, is_folder).await?;
    }
    if !is_folder {
        if source.kind == EntryKind::Other && source.mode.is_some() {
            return Err(Error::new(ErrorKind::Unsupported, text!("{path} is not a regular file")));
        }
        return copy_single(
            origin, source, link, to, folder, name, existing, ledger, started, was_begun,
        )
        .await;
    }

    let bulk = match from.open_bulk().await? {
        Some(reader) => to.open_bulk().await?.map(|writer| (reader, writer)),
        None => None,
    };
    let bulk_from = bulk.as_ref().map(|(from, _)| &**from);
    let bulk_to = bulk.as_ref().map(|(_, to)| &**to);
    let small_limit =
        bulk.as_ref().map_or(0, |(from, to)| from.small_file_limit().min(to.small_file_limit()));
    let at_once = from.transfers_at_once().min(to.transfers_at_once());
    let concurrency =
        bulk.as_ref().map_or(at_once, |(from, to)| from.concurrency().min(to.concurrency()));
    let mem_budget = Semaphore::new(SMALL_MEM_BUDGET_KIB);
    let deferred: Mutex<Vec<(DownloadJob<RemotePath>, Expect)>> = Mutex::default();

    // Some servers say that they have made a folder even if it was there before. So nothing counts as
    // new once somebody had the time to add files.
    let is_again = was_begun || ledger.root().is_some();
    let (root, root_fresh) = match ledger.root() {
        // Usually it is still there.
        Some(root) => {
            let name = root.file_name().unwrap_or_default();
            make_remote_dir(to, bulk_to, folder, name, Existing::Replace, &ledger.begun).await?
        }
        None => make_remote_dir(to, bulk_to, folder, name, existing, &ledger.begun).await?,
    };
    ledger.set_root(&root);
    ledger.log.written().await;

    let problems = &Problems::of(tally);
    let target =
        AnotherServer { session: to, bulk: bulk_to, tells_case_apart: OnceCell::new(), ledger };
    let (sender, receiver) = mpsc::unbounded_channel();
    let find = async {
        let root = (root.clone(), root_fresh);
        find_remote(from, bulk_from, path.clone(), &target, root, tally, problems, sender).await?;
        tally.counted.store(true, Relaxed);
        Ok(())
    };
    let finish = |job: &DownloadJob<RemotePath>,
                  destination: RemotePath,
                  stored: Metadata,
                  share: &Share<'_>| {
        let source = job.metadata.fingerprint();
        let copied = Copied {
            source,
            is_settled: is_settled(&source, started)
                && job.link.is_none_or(|link| is_settled(&link, started)),
            link: job.link,
            destination,
            stored: stored.fingerprint(),
        };
        ledger.finish(&job.source, copied, share);
    };
    let finish = &finish;
    // One at a time through both servers, for files that are not small.
    let stream_one = |(mut job, expect): (DownloadJob<RemotePath>, Expect)| async move {
        let share = Share::new(tally, &job.source, job.metadata.size.unwrap_or(0));
        let known = job.known.take();
        let (source, share, known) = (&job.source, &share, &known);
        let trail = ledger.log.trail(source.as_bytes(), is_again);
        let trail = trail.as_ref();
        let send = |target: RemotePath, expect| async move {
            let progress = |p| share.update(p);
            copy(from, source, known.clone(), None, to, &target, expect, trail, progress).await
        };
        let copied = store(&job.destination, existing, expect, send).await;
        if let Some((destination, stored)) = problems.tolerate(source, copied)? {
            finish(&job, destination, stored, share);
        }
        Ok(())
    };
    let copy_one = |mut job: DownloadJob<RemotePath>| {
        let (mem_budget, deferred, stream_one) = (&mem_budget, &deferred, &stream_one);
        async move {
            let size = job.metadata.size;
            let share = Share::new(tally, &job.source, size.unwrap_or(0));
            job.fresh_dir &= !is_again;
            let mut expect = replaceable(existing);
            let before = ledger.file(&job.source);
            let is_new = before.is_none();
            if let Some(before) = before {
                // Its own name may have been taken.
                job.destination = before.destination.clone();
                let now = job.metadata.fingerprint();
                match problems.tolerate(
                    &job.source,
                    before.recheck(&now, job.link.as_ref(), to, bulk_to).await,
                )? {
                    Some(Some(only)) => expect = only,
                    Some(None) => {
                        share.finish();
                        return Ok(());
                    }
                    None => return Ok(()),
                }
            }
            if is_new
                && let (Some(reader), Some(writer)) = (bulk_from, bulk_to)
                && let Some(small) = size.filter(|size| *size <= small_limit)
                && job.metadata.kind != EntryKind::Symlink
            {
                let _mem = mem_budget.acquire_many(budget_kib(small)).await.expect("never closed");
                let data = retry_bulk(from, &tally.files_done, || {
                    super::bulk::read_exact_small(reader, &job.source, small)
                })
                .await;
                match data {
                    Ok(data) => {
                        let written = store_small_pinned(
                            to,
                            writer,
                            &job.destination,
                            &data,
                            existing,
                            job.fresh_dir,
                            None,
                            &ledger.begun,
                            &tally.files_done,
                        )
                        .await;
                        match problems.tolerate(&job.source, written)? {
                            Some(None) => {
                                let len = data.len() as u64;
                                share.update(Progress { transferred: len, total: Some(len) });
                                let stored = follow(to, bulk_to, &job.destination).await;
                                if let Some(stored) = problems.tolerate(&job.source, stored)? {
                                    finish(&job, job.destination.clone(), stored, &share);
                                }
                                return Ok(());
                            }
                            // What is there takes more care, such as a link.
                            Some(Some(only)) => expect = only,
                            None => return Ok(()),
                        }
                    }
                    Err(error)
                        if matches!(error.kind, ErrorKind::TooLarge | ErrorKind::RemoteChanged) =>
                    {
                        // It is not what it was when the folder was listed, so what counts from here
                        // on is what it is now.
                        let now = follow(from, bulk_from, &job.source).await;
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
            let crowded = match (bulk_from, bulk_to) {
                (Some(from), Some(to)) => from.is_crowded().await || to.is_crowded().await,
                _ => false,
            };
            if crowded {
                deferred.lock().unwrap().push((job, expect));
                return Ok(());
            }
            stream_one((job, expect)).await
        }
    };
    tokio::try_join!(find, work(concurrency, receiver, copy_one))?;
    drop(bulk);
    stream::iter(deferred.into_inner().unwrap().into_iter().map(Ok::<_, Error>))
        .try_for_each_concurrent(at_once, stream_one)
        .await?;
    Ok((root, problems.take_unnoted()))
}

#[allow(clippy::too_many_arguments)]
async fn copy_single(
    origin: Origin<'_>,
    source: Metadata,
    link: Option<Fingerprint>,
    to: &Session,
    folder: &RemotePath,
    name: &[u8],
    existing: Existing,
    ledger: &CopyLedger,
    started: SystemTime,
    is_again: bool,
) -> Result<(RemotePath, Vec<Problem>)> {
    let tally = ledger.tally();
    let size = source.size.unwrap_or(0);
    tally.expect(size);
    tally.counted.store(true, Relaxed);
    let share = Share::new(tally, origin.path, size);
    let version = source.fingerprint();
    // A link is not as large as what it leads to.
    let known = (origin.kind != EntryKind::Symlink).then_some(source);
    let finish = |destination: RemotePath, stored: Metadata| {
        let copied = Copied {
            source: version,
            is_settled: is_settled(&version, started)
                && link.is_none_or(|link| is_settled(&link, started)),
            link,
            destination,
            stored: stored.fingerprint(),
        };
        ledger.finish(origin.path, copied, &share);
    };
    if let Some(before) = ledger.file(origin.path) {
        let target = before.destination.clone();
        match before.recheck(&version, link.as_ref(), to, None).await? {
            Some(expect) => {
                let progress = |p| share.update(p);
                let trail = ledger.log.trail(origin.path.as_bytes(), true);
                let trail = trail.as_ref();
                let stored = copy(
                    origin.session,
                    origin.path,
                    known,
                    None,
                    to,
                    &target,
                    expect,
                    trail,
                    progress,
                )
                .await?;
                finish(target.clone(), stored);
            }
            None => share.finish(),
        }
        return Ok((target, vec![]));
    }
    let is_kept = ledger.log.is_kept();
    // The last one that was tried, and it may have worked.
    let tried = ledger.root().filter(|_| is_kept);
    let tried_name = tried.as_ref().and_then(RemotePath::file_name);
    let is_again = is_again && tried.is_some();
    let expect = agreed(to, &folder.join(name), existing, is_again, &ledger.log).await?;
    let mut result = Err(every_name_is_taken());
    for name in candidates(name, existing, false)
        .skip_while(|name| tried_name.is_some_and(|tried| tried != &name[..]))
    {
        let target = folder.join(&name);
        let is_again = tried.as_ref() == Some(&target);
        if is_kept {
            ledger.set_root(&target);
            ledger.log.written().await;
        }
        let trail = ledger.log.trail(origin.path.as_bytes(), is_again);
        let trail = trail.as_ref();
        let progress = |p| share.update(p);
        let known = known.clone();
        result =
            copy(origin.session, origin.path, known, None, to, &target, expect, trail, progress)
                .await
                .map(|stored| (target, stored))
                .map_err(|error| not_agreed(error, existing, is_again));
        if !matches!(&result, Err(error) if error.kind == ErrorKind::AlreadyExists) {
            break;
        }
        // Until the user has agreed to replace what is there now.
        if !(is_again && existing == Existing::Replace) {
            ledger.unset_root();
        }
    }
    let (target, stored) = result?;
    finish(target.clone(), stored);
    ledger.set_root(&target);
    Ok((target, vec![]))
}

/// Two connections may lead to the same server, by different protocols perhaps. Replacing a file with
/// itself would destroy it, and copying a folder into itself would never end. `name` is that of the
/// original, and `replaced` is what the copy may take the place of.
async fn check_places(
    origin: Origin<'_>,
    to: &Session,
    folder: &RemotePath,
    name: &[u8],
    replaced: Option<RemotePath>,
    is_folder: bool,
) -> Result<()> {
    let Origin { session: from, path, .. } = origin;
    let mut suspects = Vec::new();
    if let Some(target) = replaced {
        match retry(to, || to.stat(&target)).await {
            Ok(_) => {
                suspects.push((path.parent(), true));
                if is_folder {
                    // Merging into an ancestor can overwrite the source during the walk.
                    for ancestor in path.parent().ancestry() {
                        if ancestor.file_name() == Some(name) {
                            suspects.push((ancestor.parent(), true));
                        }
                    }
                }
            }
            Err(error) if error.kind == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    if is_folder {
        // The same place may have another path there, or lead there by a link, so go by what is below.
        let is_plain = |found: Result<bool>| found.map(|is_object_storage| !is_object_storage);
        let may_have_aliases =
            is_plain(from.is_object_storage().await)? && is_plain(to.is_object_storage().await)?;
        let mut paths = vec![folder.clone()];
        if may_have_aliases {
            // Nobody has to tell us, and it is only one more path to go by.
            paths.extend(retry(to, || to.resolve(folder)).await.ok());
        }
        for path_there in paths {
            let parts: Vec<_> = path_there.as_bytes().split(|b| *b == b'/').collect();
            for at in 0..=parts.len() {
                let is_named = at > 0 && parts[at - 1] == name;
                let below = &parts[at..];
                if !(is_named || may_have_aliases) || below.contains(&&b""[..]) {
                    continue;
                }
                let suspect = below.iter().fold(path.clone(), |path, name| path.join(name));
                if !suspects.iter().any(|(known, _)| *known == suspect) {
                    suspects.push((suspect, is_named));
                }
            }
        }
    }
    if suspects.is_empty() || !is_one_of(to, folder, from, &suspects).await? {
        return Ok(());
    }
    let reason = match is_folder {
        true => text!(
            "{path}: both servers have the same files, and this would copy the folder into itself"
        ),
        false => text!(
            "{path}: both servers have the same files, and this would copy the file onto itself"
        ),
    };
    Err(Error::new(ErrorKind::InvalidInput, reason))
}

/// Finds out whether `folder` on one server is any of `suspects` on the other, by whether an empty folder
/// that is made in it for a moment shows up there. The others are only guesses, and need not even be
/// possible.
async fn is_one_of(
    to: &Session,
    folder: &RemotePath,
    from: &Session,
    suspects: &[(RemotePath, bool)],
) -> Result<bool> {
    let name = temporary_name(&"starport".into(), "probe");
    let probe = folder.join(&name);
    let (to, from) = (to.clone(), from.clone());
    let places: Vec<_> =
        suspects.iter().map(|(suspect, is_likely)| (suspect.join(&name), *is_likely)).collect();
    // On its own, so that it is cleaned up even if nobody wants to know any more.
    let look = tokio::spawn(async move {
        to.make_dir(&probe).await?;
        let mut result = Ok(false);
        for (place, is_likely) in places {
            result = match retry(&from, || from.stat(&place)).await {
                Ok(_) => Ok(true),
                Err(error) if error.kind == ErrorKind::NotFound => continue,
                Err(error) if !is_likely && !stops_everything(&error) => continue,
                Err(error) => Err(error),
            };
            break;
        }
        remove_probe(&to, &probe).await;
        result
    });
    look.await
        .map_err(|error| Error::new(ErrorKind::Server, text!("internal error: {error}")))?
        .map_err(|error| error.context(text!("couldn't check whether both servers are the same")))
}

struct AnotherServer<'a> {
    session: &'a Session,
    bulk: Option<&'a dyn BulkRemote>,
    tells_case_apart: OnceCell<bool>,
    ledger: &'a CopyLedger,
}

impl AnotherServer<'_> {
    async fn tells_case_apart(&self, folder: &RemotePath) -> bool {
        let look = || tells_case_apart(self.session, folder);
        *self.tells_case_apart.get_or_init(look).await
    }
}

#[async_trait]
impl Destination for AnotherServer<'_> {
    type Path = RemotePath;

    fn place(
        &self,
        folder: &RemotePath,
        name: &[u8],
        _: bool,
        taken: &mut HashSet<String>,
    ) -> Option<RemotePath> {
        taken.insert(folded(&String::from_utf8_lossy(name))).then(|| folder.join(name))
    }

    async fn place_apart(&self, folder: &RemotePath, name: &[u8]) -> Option<RemotePath> {
        self.tells_case_apart(folder).await.then(|| folder.join(name))
    }

    async fn make_dir(&self, path: &RemotePath) -> Result<(RemotePath, bool)> {
        let name = path.file_name().unwrap_or_default();
        let made = make_remote_dir(
            self.session,
            self.bulk,
            &path.parent(),
            name,
            Existing::Replace,
            &self.ledger.begun,
        )
        .await
        .inspect_err(|error| self.session.note(error))?;
        self.ledger.add_folder(path);
        Ok(made)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::{Connector, Entry, Onto, Purpose, Remote, fake::Fake, tree::move_entry};

    /// Somebody replaces every small file just before it is read, but after it was listed.
    #[derive(Clone)]
    pub(in crate::tree) struct Replaced(pub(in crate::tree) Fake);

    #[async_trait]
    impl Connector for Replaced {
        async fn open(&self, purpose: Purpose) -> Result<Box<dyn Remote>> {
            self.0.open(purpose).await
        }

        async fn open_bulk(&self) -> Result<Option<Arc<dyn BulkRemote>>> {
            Ok(Some(Arc::new(self.clone())))
        }
    }

    #[async_trait]
    impl BulkRemote for Replaced {
        fn concurrency(&self) -> usize {
            4
        }
        fn small_file_limit(&self) -> u64 {
            1024
        }
        async fn list_stream(
            &self,
            dir: &RemotePath,
            on_batch: &mut (dyn FnMut(Vec<Entry>) + Send),
        ) -> Result<()> {
            on_batch(self.0.clone().list(dir).await?);
            Ok(())
        }
        async fn stat(&self, path: &RemotePath) -> Result<Metadata> {
            self.0.clone().stat(path).await
        }
        async fn follow(&self, path: &RemotePath) -> Result<Metadata> {
            self.stat(path).await
        }
        async fn read_small(&self, path: &RemotePath, _: Option<u64>) -> Result<Vec<u8>> {
            self.0.state.lock().unwrap().put(&path.to_string(), "newer", 500);
            Err(Error::new(ErrorKind::RemoteChanged, path.to_string()))
        }
        async fn make_dir(&self, path: &RemotePath) -> Result<()> {
            self.0.clone().make_dir(path).await
        }
        async fn write_small(&self, _: &RemotePath, _: &[u8], _: Onto) -> Result<bool> {
            unreachable!()
        }
        async fn remove_file(&self, path: &RemotePath) -> Result<()> {
            self.0.clone().remove_file(path).await
        }
        async fn remove_dir(&self, path: &RemotePath) -> Result<()> {
            self.0.clone().remove_dir(path).await
        }
    }

    #[tokio::test]
    async fn moving_a_file_that_was_replaced_since_the_listing_leaves_nothing_behind() {
        let (from, to) = (Fake::new(|_, _| Ok(())), Fake::new(|_, _| Ok(())));
        from.state.lock().unwrap().folders.insert("/from".into());
        from.state.lock().unwrap().put("/from/a", "old", 1000);
        let origin = Origin {
            session: &Session::new(Replaced(from.clone()), 2),
            path: &"/from".into(),
            kind: EntryKind::Directory,
        };
        let there = Session::new(Replaced(to.clone()), 2);
        let ledger = CopyLedger::default();
        let (_, problems) =
            move_entry(origin, &there, &"/".into(), Existing::Fail, &ledger).await.unwrap();
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(to.state.lock().unwrap().text("/from/a").as_deref(), Some("newer"));
        assert_eq!(from.state.lock().unwrap().text("/from/a"), None);
        let totals = ledger.totals();
        assert_eq!((totals.bytes, totals.bytes_done), (5, 5));
    }
}
