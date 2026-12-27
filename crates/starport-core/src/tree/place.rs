//! Putting files and folders where they belong, without replacing what should stay.

use std::{
    io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
};

use starport_text::text;

use super::{
    Existing, LINK_TO_FOLDER,
    bulk::{follow, retry_bulk},
    copy_ledger::NO_VERSION,
    every_name_is_taken,
    names::candidates,
    skipped,
    tally::{Begun, local_version},
};
use crate::{
    BulkRemote, EntryKind, Error, ErrorKind, Expect, Fingerprint, Metadata, Onto, RemotePath,
    Result, Session, remote::temporary_name, transfer::retry,
};

fn local_candidates(
    path: &Path,
    existing: Existing,
    folder: bool,
) -> Result<impl Iterator<Item = PathBuf>> {
    let name = path.file_name().ok_or_else(|| {
        Error::new(
            ErrorKind::InvalidInput,
            text!("{path} is not a file name", path = path.display()),
        )
    })?;
    let names: Vec<_> =
        candidates(name.to_string_lossy().as_bytes(), existing, folder).skip(1).collect();
    let others =
        names.into_iter().map(|name| path.with_file_name(String::from_utf8_lossy(&name).as_ref()));
    Ok(std::iter::once(path.to_owned()).chain(others))
}

fn local_exists(path: &Path) -> Error {
    Error::new(ErrorKind::AlreadyExists, text!("{path} already exists", path = path.display()))
}

/// Gives a finished file its real name and returns that.
pub(crate) fn place(from: &Path, to: &Path, existing: Existing) -> Result<PathBuf> {
    let failed = |error| Error::local(text!("cannot save {to}", to = to.display()), error);
    if existing == Existing::Replace {
        std::fs::rename(from, to).map_err(failed)?;
        return Ok(to.to_owned());
    }
    for target in local_candidates(to, existing, false)? {
        // Unlike a rename, a hard link refuses to replace what is there.
        let placed = match std::fs::hard_link(from, &target) {
            Ok(()) => std::fs::remove_file(from),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            // Not every volume has hard links.
            Err(_) if target.symlink_metadata().is_ok() => continue,
            Err(_) => std::fs::rename(from, &target),
        };
        placed.map_err(failed)?;
        return Ok(target);
    }
    Err(local_exists(to))
}

/// Creates a local directory, also returning whether it was newly created (`true`) rather than
/// merged into an existing directory (`false`). If `is_again`, an earlier try may have made it without
/// anybody noticing.
pub(super) fn make_local_dir(
    path: &Path,
    existing: Existing,
    is_again: bool,
) -> Result<(PathBuf, bool)> {
    for target in local_candidates(path, existing, true)? {
        match std::fs::create_dir(&target) {
            Ok(()) => return Ok((target, true)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                // Nothing is lost if it is somebody else's after all, as long as it is empty.
                let may_be_ours = is_again
                    && target.symlink_metadata().is_ok_and(|found| found.is_dir())
                    && std::fs::read_dir(&target).is_ok_and(|mut entries| entries.next().is_none());
                if may_be_ours || (existing == Existing::Replace && target.is_dir()) {
                    return Ok((target, false));
                }
            }
            Err(error) => {
                return Err(Error::local(
                    text!("cannot create {target}", target = target.display()),
                    error,
                ));
            }
        }
    }
    Err(local_exists(path))
}

/// Merges with the folder at `path`, or makes one. Not with what a link there leads to, as that can be
/// anywhere.
pub(super) fn merge_local_dir(path: &Path) -> Result<(PathBuf, bool)> {
    let made = make_local_dir(path, Existing::Replace, false)?;
    if made.0.symlink_metadata().is_ok_and(|found| found.is_dir()) {
        return Ok(made);
    }
    Err(skipped(LINK_TO_FOLDER))
}

/// Creates a remote directory, also returning whether it was newly created (`true`) rather than
/// merged into an existing folder (`false`).
pub(super) async fn make_remote_dir(
    session: &Session,
    bulk: Option<&dyn BulkRemote>,
    folder: &RemotePath,
    name: &[u8],
    existing: Existing,
    begun: &Begun<RemotePath>,
) -> Result<(RemotePath, bool)> {
    create_remote_dir(session, bulk, folder, name, existing, false, begun).await
}

/// Like [`make_remote_dir`], using [`BulkRemote::reserve_dir`] so object stores can defer writing
/// an empty folder marker until the folder turns out to be empty.
pub(super) async fn reserve_remote_dir(
    session: &Session,
    bulk: Option<&dyn BulkRemote>,
    folder: &RemotePath,
    name: &[u8],
    existing: Existing,
    begun: &Begun<RemotePath>,
) -> Result<(RemotePath, bool)> {
    create_remote_dir(session, bulk, folder, name, existing, true, begun).await
}

async fn create_remote_dir(
    session: &Session,
    bulk: Option<&dyn BulkRemote>,
    folder: &RemotePath,
    name: &[u8],
    existing: Existing,
    reserve: bool,
    begun: &Begun<RemotePath>,
) -> Result<(RemotePath, bool)> {
    let mut result = Err(every_name_is_taken());
    for name in candidates(name, existing, true) {
        let target = folder.join(&name);
        // If an earlier try was cut off here, the folder may be there without us having heard of it.
        let was_begun = begun.insert(target.clone());
        let attempts = AtomicU64::new(u64::from(was_begun));
        let make = || {
            attempts.fetch_add(1, Relaxed);
            let target = &target;
            async move {
                match bulk {
                    Some(bulk) if reserve => bulk.reserve_dir(target).await,
                    Some(bulk) => bulk.make_dir(target).await,
                    None => session.make_dir(target).await,
                }
            }
        };
        result = match retry(session, make).await {
            Err(error) if error.kind == ErrorKind::AlreadyExists => {
                let is_folder = follow(session, bulk, &target).await?.kind == EntryKind::Directory;
                // Nothing is lost if it is somebody else's after all, as long as it is empty.
                let may_be_ours = is_folder
                    && attempts.load(Relaxed) > 1
                    && retry(session, || session.list(&target)).await?.is_empty();
                let merge = existing == Existing::Replace && is_folder;
                if merge || may_be_ours { Ok((target.clone(), false)) } else { Err(error) }
            }
            Ok(()) => Ok((target.clone(), true)),
            Err(error) => Err(error),
        };
        if !matches!(&result, Err(error) if error.is_transient()) {
            begun.remove(&target);
        }
        if !matches!(&result, Err(error) if error.kind == ErrorKind::AlreadyExists) {
            break;
        }
    }
    result
}

/// The version of the file at `path`, if there is one.
pub(super) async fn version_here(path: &Path) -> Option<Fingerprint> {
    let found = tokio::fs::metadata(path).await.ok()?;
    found.is_file().then(|| local_version(&found))
}

/// Whether the file at `path` is what comes of downloading `source`, as its size and date say. An
/// earlier try may have put it there without anybody noticing. Not every volume is precise about dates.
pub(super) async fn is_copy_of(path: &Path, source: &Metadata) -> bool {
    let (Some(size), Some(modified), false) =
        (source.size, source.modified, source.modified_rounded)
    else {
        return false;
    };
    let is_plain = tokio::fs::symlink_metadata(path).await.is_ok_and(|found| found.is_file());
    let Some(found) = version_here(path).await.filter(|_| is_plain) else { return false };
    let is_close = |time: std::time::SystemTime| {
        let apart = time.duration_since(modified).unwrap_or_else(|error| error.duration());
        apart < std::time::Duration::from_secs(2)
    };
    found.size == Some(size) && found.modified.is_some_and(is_close)
}

/// Whether a file that was saved by an earlier try is still there. If somebody changed it since, that is
/// theirs to keep.
pub(super) async fn is_still_here(path: &Path) -> Result<bool> {
    match tokio::fs::metadata(path).await {
        Ok(found) => Ok(!found.is_dir()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => {
            Err(Error::local(text!("cannot read {local}", local = path.display()), error))
        }
    }
}

/// The same for a file on a server.
pub(super) async fn is_still_there(
    session: &Session,
    bulk: Option<&dyn BulkRemote>,
    path: &RemotePath,
) -> Result<bool> {
    match follow(session, bulk, path).await {
        Ok(found) => Ok(found.kind != EntryKind::Directory),
        Err(error) if error.kind == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// What a file in a folder that is sent may replace. It makes no difference if the folder is new, as
/// others can add files to it at any time.
pub(super) fn replaceable(existing: Existing) -> Expect {
    match existing {
        Existing::Replace => Expect::Anything,
        Existing::Fail | Existing::KeepBoth => Expect::Absent,
    }
}

/// Whether the server can have names in `folder`, which exists, that differ only in case. In doubt it
/// cannot.
pub(super) async fn tells_case_apart(session: &Session, folder: &RemotePath) -> bool {
    let is_missing = async |path: &RemotePath| {
        let found = retry(session, || session.stat(path)).await;
        matches!(found, Err(error) if error.kind == ErrorKind::NotFound)
    };
    let mut above = folder.clone();
    let mut below = Vec::new();
    while let Some(name) = above.file_name().map(<[u8]>::to_vec) {
        let swapped = swap_case(&name);
        above = above.parent();
        if swapped != name {
            let path = below.iter().rev().fold(above.join(swapped), |path, name| path.join(name));
            if is_missing(&path).await {
                return true;
            }
            // Either it is the same folder, or another one that really is called that.
            break;
        }
        below.push(name);
    }
    // The names that are there do not tell, so it takes one that nobody else has.
    let name = temporary_name(&"starport".into(), "probe");
    let probe = folder.join(&name);
    if session.make_dir(&probe).await.is_err() {
        return false;
    }
    let tells = is_missing(&folder.join(swap_case(&name))).await;
    remove_probe(session, &probe).await;
    tells
}

/// Removes an empty folder that was only made to find something out.
pub(super) async fn remove_probe(session: &Session, probe: &RemotePath) {
    if let Err(error) = retry(session, || session.remove_dir(probe)).await
        && error.kind != ErrorKind::NotFound
    {
        tracing::warn!(%probe, %error, "left a temporary folder behind");
    }
}

fn swap_case(name: &[u8]) -> Vec<u8> {
    name.iter().map(|b| if b.is_ascii_alphabetic() { b ^ 0x20 } else { *b }).collect()
}

/// Stores a file from a folder at `target` with `send`. If `expect` is that there is none and there is,
/// then `existing` says what to do. Also returns where it ended up.
pub(super) async fn store<F: Future<Output = Result<Metadata>>>(
    target: &RemotePath,
    existing: Existing,
    expect: Expect,
    send: impl Fn(RemotePath, Expect) -> F,
) -> Result<(RemotePath, Metadata)> {
    if expect != Expect::Absent {
        return Ok((target.clone(), send(target.clone(), expect).await?));
    }
    let mut taken = None;
    for name in candidates(target.file_name().unwrap_or_default(), existing, false) {
        let target = target.sibling(&name);
        // An interrupted try may have stored it without us hearing of it, so the very same contents are
        // fine.
        for expect in [Expect::Absent, Expect::Unchanged(NO_VERSION)] {
            match send(target.clone(), expect).await {
                Ok(stored) => return Ok((target, stored)),
                Err(error) if error.kind == ErrorKind::AlreadyExists => {
                    taken.get_or_insert(error);
                }
                Err(error)
                    if error.kind == ErrorKind::RemoteChanged && expect != Expect::Absent => {}
                Err(error) => return Err(error),
            }
        }
    }
    Err(taken.unwrap_or_else(every_name_is_taken))
}

/// Sends a small file from a folder in one go. If that is not possible, returns what [`store`] is to
/// expect instead.
///
/// With a `dir_pin`, the first attempt is pinned to the FIFO channel of a pipelined parent `mkdir`
/// (`pin` + `ready`). If it fails while the parent `mkdir` is still settling, waits for the parent
/// `mkdir` to finish (or permanently fail) before retrying unpinned.
#[allow(clippy::too_many_arguments)]
pub(super) async fn store_small_pinned(
    session: &Session,
    bulk: &dyn BulkRemote,
    target: &RemotePath,
    data: &[u8],
    existing: Existing,
    fresh_dir: bool,
    dir_pin: Option<(crate::DirPin, tokio::sync::watch::Receiver<Option<bool>>)>,
    begun: &Begun<RemotePath>,
    progress: &AtomicU64,
) -> Result<Option<Expect>> {
    let expect = replaceable(existing);
    let onto = match expect {
        Expect::Absent => Onto::Nothing,
        _ if fresh_dir => Onto::FreshFolder,
        _ => Onto::Anything,
    };
    let was_begun = begun.insert(target.clone());
    let may_be_ours = AtomicBool::new(was_begun);
    let is_stored = if let Some((pin, mut ready)) = dir_pin {
        match bulk.write_small_pinned(target, data, onto, Some(&pin)).await {
            Ok(stored) => stored,
            Err(error) => {
                may_be_ours.store(true, Relaxed);
                // Wait for the pipelined parent `mkdir` to settle before deciding whether to
                // retry (parent succeeded) or quietly drop this file (parent already failed).
                let parent_ok =
                    ready.wait_for(Option::is_some).await.ok().and_then(|v| *v).unwrap_or(false);
                if !parent_ok {
                    begun.remove(target);
                    return Ok(None);
                }
                if error.is_transient() || error.kind == ErrorKind::NotFound {
                    retry_bulk(session, progress, || async {
                        let result = bulk.write_small(target, data, onto).await;
                        if result.is_err() {
                            may_be_ours.store(true, Relaxed);
                        }
                        result
                    })
                    .await?
                } else {
                    return Err(error);
                }
            }
        }
    } else {
        retry_bulk(session, progress, || async {
            let result = bulk.write_small(target, data, onto).await;
            if result.is_err() {
                may_be_ours.store(true, Relaxed);
            }
            result
        })
        .await?
    };
    if is_stored {
        return Ok(None);
    }
    if expect != Expect::Absent {
        return Ok(Some(expect));
    }
    if may_be_ours.load(Relaxed)
        && let Some((version, is_all)) = find_beginning(session, bulk, target, data).await?
    {
        // It had arrived, and there was only no time to hear of it. Sending it again would first empty
        // it, and yet another interruption might leave it like that.
        if is_all {
            return Ok(None);
        }
        // There can be many of these, so not each on its own. In place, as nothing is lost by that, and
        // another interruption would leave temporary files behind.
        let is_replaced =
            retry_bulk(session, progress, || bulk.write_small(target, data, Onto::FreshFolder))
                .await?;
        return Ok((!is_replaced).then_some(Expect::Unchanged(version)));
    }
    begun.remove(target);
    Ok(Some(expect))
}

/// Which version of `path` is there, if that is what is left of an interrupted try to write `data`, and
/// whether that is all of it. In doubt it is not.
async fn find_beginning(
    session: &Session,
    bulk: &dyn BulkRemote,
    path: &RemotePath,
    data: &[u8],
) -> Result<Option<(Fingerprint, bool)>> {
    let look = || async {
        let found = bulk.stat(path).await?;
        let is_larger = found.size.is_some_and(|size| size > data.len() as u64);
        if matches!(found.kind, EntryKind::Directory | EntryKind::Symlink) || is_larger {
            return Ok(None);
        }
        let stored = bulk.read_small(path, found.size).await?;
        Ok(data.starts_with(&stored).then(|| (found.fingerprint(), stored.len() == data.len())))
    };
    match retry(session, look).await {
        Err(error) if !error.is_transient() => Ok(None),
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finished_files_get_their_name_without_replacing_anything() {
        let dir = tempfile::tempdir().unwrap();
        let (part, target) = (dir.path().join("part"), dir.path().join("a.txt"));
        for expected in ["a.txt", "a 2.txt", "a 3.txt"] {
            std::fs::write(&part, expected).unwrap();
            let placed = place(&part, &target, Existing::KeepBoth).unwrap();
            assert_eq!(placed, dir.path().join(expected));
            assert!(!part.exists());
        }
        std::fs::write(&part, "new").unwrap();
        let error = place(&part, &target, Existing::Fail).unwrap_err();
        assert_eq!(error.kind, ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "a.txt");
        place(&part, &target, Existing::Replace).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");
    }

    #[tokio::test]
    async fn a_folder_whose_name_differs_only_in_case_does_not_count_against_the_server() {
        use async_trait::async_trait;

        use crate::{Capabilities, Connector, Entry, Purpose, Remote, fake::Fake};
        use crate::{RemoteReader, RemoteWriter};

        /// Whether it tells case apart.
        #[derive(Clone)]
        struct Server(Fake, bool);

        impl Server {
            fn inner(&self, path: &RemotePath) -> RemotePath {
                match self.1 {
                    true => path.clone(),
                    false => path.to_string().to_lowercase().as_str().into(),
                }
            }
        }

        #[async_trait]
        impl Connector for Server {
            async fn open(&self, _: Purpose) -> Result<Box<dyn Remote>> {
                Ok(Box::new(self.clone()))
            }
        }

        #[async_trait]
        impl Remote for Server {
            fn capabilities(&self) -> Capabilities {
                self.0.capabilities()
            }
            async fn ping(&mut self) -> Result<()> {
                Ok(())
            }
            async fn home(&mut self) -> Result<RemotePath> {
                self.0.home().await
            }
            async fn list(&mut self, dir: &RemotePath) -> Result<Vec<Entry>> {
                self.0.list(&self.inner(dir)).await
            }
            async fn stat(&mut self, path: &RemotePath) -> Result<Metadata> {
                self.0.stat(&self.inner(path)).await
            }
            async fn resolve(&mut self, path: &RemotePath) -> Result<RemotePath> {
                Ok(path.clone())
            }
            async fn make_dir(&mut self, path: &RemotePath) -> Result<()> {
                self.0.make_dir(&self.inner(path)).await
            }
            async fn remove_file(&mut self, _: &RemotePath) -> Result<()> {
                unreachable!()
            }
            async fn remove_dir(&mut self, path: &RemotePath) -> Result<()> {
                self.0.remove_dir(&self.inner(path)).await
            }
            async fn rename(&mut self, _: &RemotePath, _: &RemotePath, _: bool) -> Result<()> {
                unreachable!()
            }
            async fn set_mode(&mut self, _: &RemotePath, _: u32) -> Result<()> {
                unreachable!()
            }
            async fn set_owner(&mut self, _: &RemotePath, _: (u32, u32)) -> Result<()> {
                unreachable!()
            }
            async fn read(&mut self, _: &RemotePath, _: u64) -> Result<Box<dyn RemoteReader>> {
                unreachable!()
            }
            async fn write(&mut self, _: &RemotePath, _: u64) -> Result<Box<dyn RemoteWriter>> {
                unreachable!()
            }
        }

        for (folders, tells) in
            [(&["/share"][..], true), (&["/share", "/SHARE"], true), (&["/share"], false)]
        {
            let fake = Fake::new(|_, _| Ok(()));
            let folders: std::collections::BTreeSet<_> =
                folders.iter().map(|folder| (*folder).to_owned()).collect();
            fake.state.lock().unwrap().folders = folders.clone();
            let session = Session::new(Server(fake.clone(), tells), 1);
            assert_eq!(tells_case_apart(&session, &"/share".into()).await, tells, "{folders:?}");
            assert_eq!(fake.state.lock().unwrap().folders, folders, "nothing is left behind");
        }
    }
}
