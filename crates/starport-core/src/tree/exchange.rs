//! Single files between two folders, at least one of which is on a server. Whoever uses this knows which
//! files to send or delete, and which versions of them. If anything is different by then, it is left alone.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::AtomicU64, atomic::Ordering::Relaxed},
    time::{Duration, SystemTime},
};

use starport_text::text;
use tokio::sync::Semaphore;

use super::{
    Existing,
    bulk::{LOCAL_DISK_CONCURRENCY, SMALL_MEM_BUDGET_KIB, budget_kib, follow, retry_bulk},
    place::{make_local_dir, make_remote_dir, remove_probe, store_small_pinned, version_here},
    tally::{Begun, local_version},
    upload::read_whole,
};
use crate::{
    BulkRemote, EntryKind, Error, ErrorKind, Expect, Fingerprint, HashAlgorithm, Metadata,
    Progress, RemotePath, Result, Session,
    hash::Hasher,
    remote::temporary_name,
    transfer::{
        SourceCheck, copy, digest, download_known, download_over, retry, save_new_synced_file,
        upload_version,
    },
};

/// A file or folder, on this computer or on a server.
#[derive(Clone)]
pub enum Site {
    Here(PathBuf),
    There(Session, RemotePath),
}

impl std::fmt::Display for Site {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Here(path) => path.display().fmt(f),
            Self::There(_, path) => path.fmt(f),
        }
    }
}

impl Site {
    /// Something in this folder. `names` lead there, with slashes in between. On systems where names are
    /// text, anything else about them is lost, see [`local_name`](crate::local_name).
    pub fn join(&self, names: &[u8]) -> Self {
        match self {
            _ if names.is_empty() => self.clone(),
            Self::There(session, path) => Self::There(session.clone(), path.join(names)),
            Self::Here(path) => {
                let names = names.split(|b| *b == b'/');
                Self::Here(names.fold(path.clone(), |path, name| path.join(os_name(name))))
            }
        }
    }

    /// Whether any change after `now` to a file in here that is of this version would show.
    pub fn is_settled(&self, version: &Fingerprint, now: SystemTime) -> bool {
        // Unlike with servers, there is only one clock, and no protocol that rounds. If there is a fraction
        // of a second, then the file system keeps time precisely enough.
        let is_precise = matches!(self, Self::Here(_))
            && version.modified.is_some_and(|time| {
                let after = time.duration_since(SystemTime::UNIX_EPOCH);
                after.is_ok_and(|after| after.subsec_nanos() != 0)
                    && now.duration_since(time).is_ok_and(|age| age > Duration::from_millis(50))
            });
        is_precise || version.is_settled(now)
    }

    /// Whether two versions of a file in here are the same. `None` if they do not say.
    pub fn is_same_version(&self, one: &Fingerprint, other: &Fingerprint) -> Option<bool> {
        match self {
            // There is only one way to ask, so even the smallest difference is one.
            Self::Here(_) => Some(one.size == other.size && one.modified == other.modified),
            Self::There(..) => one.is_same_version(other),
        }
    }

    async fn stat(&self) -> Result<Metadata> {
        match self {
            Self::There(session, path) => retry(session, || session.stat(path)).await,
            Self::Here(path) => {
                let found = tokio::fs::symlink_metadata(path).await.map_err(|error| match error
                    .kind()
                {
                    std::io::ErrorKind::NotFound => Error::not_found(path.display()),
                    _ => Error::local(text!("cannot read {local}", local = path.display()), error),
                })?;
                Ok(described(&found))
            }
        }
    }

    /// The names that lead here from the top.
    async fn names(&self) -> Vec<Vec<Vec<u8>>> {
        let is_windows = cfg!(windows) && matches!(self, Self::Here(_));
        let split = |path: &[u8]| -> Vec<Vec<u8>> {
            let names = path.split(|b| *b == b'/' || (is_windows && *b == b'\\'));
            names.filter(|name| !matches!(*name, b"" | b".")).map(<[u8]>::to_vec).collect()
        };
        match self {
            Self::There(session, path) => {
                let resolved = session.resolve(path).await.ok();
                let paths = std::iter::once(path.clone()).chain(resolved);
                paths.map(|path| split(path.as_bytes())).collect()
            }
            Self::Here(path) => {
                let resolved = tokio::fs::canonicalize(path).await.ok();
                let paths = std::iter::once(path.clone()).chain(resolved);
                paths.map(|path| split(path.as_os_str().as_encoded_bytes())).collect()
            }
        }
    }
}

#[cfg(unix)]
fn os_name(name: &[u8]) -> &std::ffi::OsStr {
    std::os::unix::ffi::OsStrExt::from_bytes(name)
}

#[cfg(not(unix))]
fn os_name(name: &[u8]) -> String {
    super::local_name(name)
}

fn described(found: &std::fs::Metadata) -> Metadata {
    let version = local_version(found);
    let kind = match found.file_type() {
        kind if kind.is_symlink() => EntryKind::Symlink,
        kind if kind.is_dir() => EntryKind::Directory,
        kind if kind.is_file() => EntryKind::File,
        _ => EntryKind::Other,
    };
    Metadata { size: version.size, modified: version.modified, ..Metadata::new(kind) }
}

/// What was sent, and what came of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sent {
    pub source: Fingerprint,
    pub stored: Fingerprint,
    /// Whether any later change to the original would show, see [`Site::is_settled`].
    pub is_settled: bool,
}

/// Fails unless `found` is still the version of the file that somebody has decided about.
fn check(site: &Site, found: Option<&Metadata>, expected: &Fingerprint) -> Result<()> {
    let is_same = found.is_some_and(|found| {
        found.kind == EntryKind::File
            && match site {
                Site::Here(_) => site.is_same_version(&found.fingerprint(), expected) == Some(true),
                Site::There(..) => found.is_version(expected),
            }
    });
    if is_same {
        return Ok(());
    }
    Err(Error::new(ErrorKind::RemoteChanged, text!("{site} was changed in the meantime")))
}

fn check_here(path: &Path, expected: &Fingerprint) -> Result<()> {
    let found = path.symlink_metadata().ok().map(|found| described(&found));
    check(&Site::Here(path.into()), found.as_ref(), expected)
}

/// One of the two sides.
struct Dock {
    session: Option<Session>,
    /// What was begun here. The other side may have the same paths.
    begun: Begun<RemotePath>,
    bulk: Mutex<Option<Arc<dyn BulkRemote>>>,
}

impl Dock {
    async fn open(site: &Site) -> Result<Self> {
        let Site::There(session, path) = site else {
            return Ok(Self { session: None, begun: Begun::default(), bulk: Mutex::default() });
        };
        session.enter(path).await?;
        let bulk = match session.open_bulk().await? {
            Some(bulk) if !bulk.is_crowded().await => Some(bulk),
            _ => None,
        };
        Ok(Self { session: Some(session.clone()), begun: Begun::default(), bulk: Mutex::new(bulk) })
    }

    fn bulk(&self) -> Option<Arc<dyn BulkRemote>> {
        self.bulk.lock().unwrap().clone()
    }

    /// To be called before anything else uses a connection of its own, which there may be no room for.
    async fn make_room(&self) {
        if let Some(bulk) = self.bulk()
            && bulk.is_crowded().await
        {
            self.bulk.lock().unwrap().take();
        }
    }
}

/// What became of a small file.
enum Small {
    /// The versions of the source and of what was stored.
    Sent(Fingerprint, Fingerprint),
    /// It takes more care, and may only take the place of this. That can be the beginning of the file, from a
    /// try that was cut off.
    Left(Expect),
}

/// Between two folders. Many of these steps can be taken at once.
pub struct Exchange {
    docks: [Dock; 2],
    memory: Semaphore,
    disk: Semaphore,
    /// Counts up with every file, so that trying again goes on for as long as there is any progress.
    sent: AtomicU64,
}

impl Exchange {
    pub async fn open(sites: [&Site; 2]) -> Result<Self> {
        if let [Site::Here(_), Site::Here(_)] = sites {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                text!("at least one of the folders has to be on a server"),
            ));
        }
        let docks = [Dock::open(sites[0]).await?, Dock::open(sites[1]).await?];
        Ok(Self {
            docks,
            memory: Semaphore::new(SMALL_MEM_BUDGET_KIB),
            disk: Semaphore::new(LOCAL_DISK_CONCURRENCY),
            sent: AtomicU64::new(0),
        })
    }

    /// How many files to send at the same time.
    pub fn concurrency(&self) -> usize {
        let limits = self.docks.iter().filter_map(|dock| {
            let session = dock.session.as_ref()?;
            Some(dock.bulk().map_or(session.transfers_at_once(), |bulk| bulk.concurrency()))
        });
        limits.min().unwrap_or(1).max(1)
    }

    /// Sends a file to side `to`, which is 0 or 1. `known` is what a listing said about it, and this fails if
    /// it is not that version any more. With `replaces`, it takes the place of that version, and otherwise of
    /// nothing.
    pub async fn send(
        &self,
        to: usize,
        from: &Site,
        target: &Site,
        known: &Metadata,
        replaces: Option<&Fingerprint>,
        progress: impl Fn(Progress) + Send + Sync,
    ) -> Result<Sent> {
        let started = SystemTime::now();
        let mut absent = Expect::Absent;
        if replaces.is_none() {
            match self.send_small(to, from, target, known).await? {
                Small::Sent(source, stored) => {
                    let size = source.size;
                    progress(Progress { transferred: size.unwrap_or(0), total: size });
                    self.sent.fetch_add(1, Relaxed);
                    let is_settled = from.is_settled(&source, started);
                    return Ok(Sent { source, stored, is_settled });
                }
                Small::Left(expect) => absent = expect,
            }
        }
        for dock in &self.docks {
            dock.make_room().await;
        }
        let expect = match (replaces, target) {
            (None, _) => absent,
            (Some(expected), Site::There(..)) => {
                // Listings may be more or less precise than this, which is what counts for the upload.
                let found = target.stat().await.map(Some).or_else(|error| match error.kind {
                    ErrorKind::NotFound => Ok(None),
                    _ => Err(error),
                })?;
                check(target, found.as_ref(), expected)?;
                Expect::Unchanged(found.map(|found| found.fingerprint()).unwrap_or(*expected))
            }
            (Some(expected), Site::Here(_)) => Expect::Unchanged(*expected),
        };
        // The listing may be from a while ago. It describes the version if nothing has changed, and so will
        // the next one, while other answers can be more or less precise.
        let version = known.fingerprint();
        let found = from.stat().await?;
        check(from, Some(&found), &version)?;
        // It may change while it is on the way, and trying again could find another version. This answer can be
        // more precise than the listing.
        let current = found.fingerprint();
        let check_source = |found: &Metadata| check(from, Some(found), &current);
        let stored = match (from, target) {
            (Site::Here(local), Site::There(session, path)) => {
                // If it changes before that is over, the upload fails.
                let stored = upload_version(session, local, &version, path, expect, progress);
                stored.await?.fingerprint()
            }
            (Site::There(from, path), Site::There(to, target)) => {
                let (known, check) = (Some(found), Some(&check_source as &SourceCheck));
                let stored =
                    copy(from, path, known, check, to, target, expect, None, progress).await?;
                stored.fingerprint()
            }
            (Site::There(session, path), Site::Here(local)) => {
                let known = Some(found).filter(|found| found.size.is_some());
                match expect {
                    Expect::Unchanged(expected) => {
                        let check_target = |path: &Path| check_here(path, &expected);
                        let check = &check_source;
                        download_over(session, path, local, known, check_target, check, progress)
                            .await?;
                    }
                    _ => {
                        let (existing, check) =
                            (Existing::Fail, Some(&check_source as &SourceCheck));
                        download_known(
                            session, path, local, existing, None, known, check, true, None,
                            progress,
                        )
                        .await?;
                    }
                }
                self.stored_here(local).await?
            }
            (Site::Here(_), Site::Here(_)) => unreachable!("one side is a server"),
        };
        self.sent.fetch_add(1, Relaxed);
        Ok(Sent { source: version, stored, is_settled: from.is_settled(&version, started) })
    }

    async fn stored_here(&self, local: &Path) -> Result<Fingerprint> {
        version_here(local).await.ok_or_else(|| Error::not_found(local.display()))
    }

    /// Many small files go over the same connections at once, if both sides can do that.
    async fn send_small(
        &self,
        to: usize,
        from: &Site,
        target: &Site,
        known: &Metadata,
    ) -> Result<Small> {
        let left = Ok(Small::Left(Expect::Absent));
        let (reader, writer) = (self.docks[1 - to].bulk(), self.docks[to].bulk());
        let limit = |site: &Site, bulk: &Option<Arc<dyn BulkRemote>>| match (site, bulk) {
            (Site::Here(_), _) => u64::MAX,
            (_, Some(bulk)) => bulk.small_file_limit(),
            _ => 0,
        };
        let limit = limit(from, &reader).min(limit(target, &writer));
        let Some(size) = known.size.filter(|size| limit > 0 && *size <= limit) else {
            return left;
        };
        let _memory = self.memory.acquire_many(budget_kib(size)).await.expect("never closed");
        let version = known.fingerprint();
        let data = match (from, &reader) {
            (Site::Here(local), _) => {
                let _disk = self.disk.acquire().await.expect("never closed");
                let path = local.clone();
                let read = tokio::task::spawn_blocking(move || read_whole(&path, size)).await;
                let read = read.map_err(|e| Error::new(ErrorKind::LocalIo, e.to_string()))?;
                match read.map_err(|e| {
                    Error::local(text!("cannot read {source}", source = local.display()), e)
                })? {
                    Some((data, read)) if from.is_same_version(&read, &version) == Some(true) => {
                        data
                    }
                    _ => return left,
                }
            }
            (Site::There(session, path), Some(bulk)) => {
                let read = || super::bulk::read_exact_small(&**bulk, path, size);
                match retry_bulk(session, &self.sent, read).await {
                    Ok(data) => {
                        // Nothing else says which version that was.
                        let found = self.find(1 - to, from).await?;
                        check(from, found.as_ref(), &version)?;
                        data
                    }
                    Err(error)
                        if matches!(error.kind, ErrorKind::TooLarge | ErrorKind::RemoteChanged) =>
                    {
                        return left;
                    }
                    Err(error) => return Err(error),
                }
            }
            _ => return left,
        };
        match (target, &writer) {
            (Site::Here(local), _) => {
                let _disk = self.disk.acquire().await.expect("never closed");
                let (path, modified) = (local.clone(), known.modified);
                let save = move || save_new_synced_file(&path, &data, modified);
                let saved = tokio::task::spawn_blocking(save).await;
                saved.map_err(|e| Error::new(ErrorKind::LocalIo, e.to_string()))??;
                Ok(Small::Sent(version, self.stored_here(local).await?))
            }
            (Site::There(session, path), Some(bulk)) => {
                let (existing, begun) = (Existing::Fail, &self.docks[to].begun);
                let stored = store_small_pinned(
                    session, &**bulk, path, &data, existing, false, None, begun, &self.sent,
                );
                if let Some(expect) = stored.await? {
                    // Something is in the way.
                    return Ok(Small::Left(expect));
                }
                let stored = follow(session, Some(&**bulk), path).await?;
                Ok(Small::Sent(version, stored.fingerprint()))
            }
            _ => left,
        }
    }

    /// Whether two files have the same contents. Both are read to the end. Fails if they are not what the
    /// listings said, as nobody would know then which versions are the same.
    pub async fn have_same_contents(
        &self,
        files: [&Site; 2],
        known: [&Metadata; 2],
        progress: impl Fn(u64) + Send + Sync,
    ) -> Result<bool> {
        let algorithm = HashAlgorithm::Sha256;
        for dock in &self.docks {
            dock.make_room().await;
        }
        let progress = &progress;
        let read = |site: Site| async move {
            match site {
                Site::There(session, path) => {
                    let progress = |now: Progress| progress(now.transferred);
                    digest(&session, &path, algorithm, progress).await
                }
                Site::Here(path) => {
                    let _disk = self.disk.acquire().await.expect("never closed");
                    let shown = text!("cannot read {local}", local = path.display());
                    let read = move || {
                        let mut hash = Hasher::new(algorithm);
                        std::io::copy(&mut std::fs::File::open(path)?, &mut hash)?;
                        Ok(hash.finish())
                    };
                    let read = tokio::task::spawn_blocking(read).await;
                    read.map_err(|e| Error::new(ErrorKind::LocalIo, e.to_string()))?
                        .map_err(|error| Error::local(shown, error))
                }
            }
        };
        // Not at the same time: with one connection for both, each would wait for the other.
        let contents = [read(files[0].clone()).await?, read(files[1].clone()).await?];
        for (file, known) in files.into_iter().zip(known) {
            check(file, Some(&file.stat().await?), &known.fingerprint())?;
        }
        Ok(contents[0] == contents[1])
    }

    /// Creates a folder on a side. Fails if there is something by that name.
    pub async fn make_folder(&self, on: usize, folder: &Site) -> Result<()> {
        match folder {
            Site::Here(path) => make_local_dir(path, Existing::Fail, false).map(drop),
            Site::There(session, path) => {
                let name = path.file_name().ok_or_else(|| {
                    Error::new(ErrorKind::InvalidInput, text!("{path} is not a file name"))
                })?;
                let (bulk, parent) = (self.docks[on].bulk(), path.parent());
                let fail = Existing::Fail;
                make_remote_dir(
                    session,
                    bulk.as_deref(),
                    &parent,
                    name,
                    fail,
                    &self.docks[on].begun,
                )
                .await
                .map(drop)
            }
        }
    }

    /// What is there on a side, if anything is.
    pub async fn find(&self, on: usize, place: &Site) -> Result<Option<Metadata>> {
        let found = match (place, self.docks[on].bulk()) {
            (Site::There(session, path), Some(bulk)) => {
                retry(session, || async { bulk.stat(path).await }).await
            }
            _ => place.stat().await,
        };
        match found {
            Err(error) if error.kind == ErrorKind::NotFound => Ok(None),
            found => found.map(Some),
        }
    }

    /// Deletes a file for good, if it is still `expected`.
    pub async fn remove_file(&self, on: usize, file: &Site, expected: &Fingerprint) -> Result<()> {
        let bulk = self.docks[on].bulk();
        let remove = async {
            match file {
                Site::Here(path) => {
                    check(file, Some(&file.stat().await?), expected)?;
                    std::fs::remove_file(path).map_err(|error| match error.kind() {
                        std::io::ErrorKind::NotFound => Error::not_found(path.display()),
                        _ => Error::local(
                            text!("cannot delete {path}", path = path.display()),
                            error,
                        ),
                    })
                }
                Site::There(session, path) => {
                    retry(session, || async {
                        let found = match &bulk {
                            Some(bulk) => bulk.stat(path).await?,
                            None => session.stat(path).await?,
                        };
                        check(file, Some(&found), expected)?;
                        match &bulk {
                            Some(bulk) => bulk.remove_file(path).await,
                            None => session.remove_quietly(path).await,
                        }
                    })
                    .await
                }
            }
        };
        gone_already(remove.await)
    }

    /// Deletes a folder, unless there is still something in it.
    pub async fn remove_folder(&self, folder: &Site) -> Result<()> {
        gone_already(match folder {
            Site::Here(path) => std::fs::remove_dir(path).map_err(|error| match error.kind() {
                std::io::ErrorKind::NotFound => Error::not_found(path.display()),
                std::io::ErrorKind::DirectoryNotEmpty => Error::not_empty(path.display()),
                _ => Error::local(text!("cannot delete {path}", path = path.display()), error),
            }),
            Site::There(session, path) => session.remove_dir(path).await,
        })
    }
}

/// Which is just as good.
fn gone_already(result: Result<()>) -> Result<()> {
    match result {
        Err(error) if error.kind == ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// Fails if one of two folders is in the other, or if they are the same. Different connections may lead to
/// the same files, so this goes by whether an empty folder that is made in one for a moment shows up in the
/// other. If `may_be_denied`, that is not possible in the one with this number, and nothing to worry about.
pub async fn check_apart(sites: [&Site; 2], may_be_denied: Option<usize>) -> Result<()> {
    for (at, (inner, outer)) in [(sites[0], sites[1]), (sites[1], sites[0])].into_iter().enumerate()
    {
        let (inner, outer) = (inner.clone(), outer.clone());
        // On its own, so that it is cleaned up even if nobody wants to know any more.
        let look = tokio::spawn(async move { is_within(&inner, &outer).await });
        let look = look
            .await
            .map_err(|error| Error::new(ErrorKind::Server, text!("internal error: {error}")))?;
        match look {
            Ok(false) => {}
            Ok(true) => {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    text!("both folders have the same files, or one is inside the other"),
                ));
            }
            Err(error)
                if may_be_denied == Some(at)
                    && matches!(error.kind, ErrorKind::PermissionDenied | ErrorKind::LocalIo) => {}
            Err(error) => {
                return Err(
                    error.context(text!("couldn't check whether both folders are the same"))
                );
            }
        }
    }
    Ok(())
}

async fn is_within(inner: &Site, outer: &Site) -> Result<bool> {
    let name = temporary_name(&"starport".into(), "probe");
    let probe = inner.join(&name);
    let paths = inner.names().await;
    match &probe {
        Site::Here(path) => std::fs::create_dir(path)
            .map_err(|e| Error::local(text!("cannot create {path}", path = path.display()), e))?,
        Site::There(session, path) => session.make_dir(path).await?,
    }
    let look = async {
        let mut seen = std::collections::HashSet::new();
        for path in &paths {
            for at in (0..=path.len()).rev() {
                let place = [&path[at..], std::slice::from_ref(&name)].concat().join(&b'/');
                if !seen.insert(place.clone()) {
                    continue;
                }
                match outer.join(&place).stat().await {
                    Ok(_) => return Ok(true),
                    Err(error) if error.is_transient() => return Err(error),
                    // The others are only guesses, and need not even be possible.
                    Err(_) => {}
                }
            }
        }
        Ok(false)
    };
    let result = look.await;
    match &probe {
        Site::Here(path) => {
            let _ = std::fs::remove_dir(path);
        }
        Site::There(session, path) => remove_probe(session, path).await,
    }
    result
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;

    use super::*;
    use crate::{Connector, Entry, Onto, Purpose, Remote, fake::Fake};

    /// Loses the connection after the first small file was begun. If `has_other`, somebody else goes on with
    /// that file as soon as anybody has looked at it.
    #[derive(Clone)]
    struct CutOff {
        fake: Fake,
        has_other: bool,
    }

    #[async_trait]
    impl Connector for CutOff {
        async fn open(&self, purpose: Purpose) -> Result<Box<dyn Remote>> {
            self.fake.open(purpose).await
        }
        async fn open_bulk(&self) -> Result<Option<Arc<dyn BulkRemote>>> {
            Ok(Some(Arc::new(self.clone())))
        }
    }

    #[async_trait]
    impl BulkRemote for CutOff {
        fn concurrency(&self) -> usize {
            4
        }
        fn small_file_limit(&self) -> u64 {
            1024
        }
        async fn list_stream(
            &self,
            _: &RemotePath,
            _: &mut (dyn FnMut(Vec<Entry>) + Send),
        ) -> Result<()> {
            unreachable!()
        }
        async fn stat(&self, path: &RemotePath) -> Result<Metadata> {
            self.fake.clone().stat(path).await
        }
        async fn follow(&self, path: &RemotePath) -> Result<Metadata> {
            self.stat(path).await
        }
        async fn read_small(&self, path: &RemotePath, _: Option<u64>) -> Result<Vec<u8>> {
            let mut state = self.fake.state.lock().unwrap();
            let text = state.text(&path.to_string()).unwrap();
            if self.has_other {
                state.put(&path.to_string(), "con, and what somebody else writes", 0);
            }
            Ok(text.into())
        }
        async fn make_dir(&self, _: &RemotePath) -> Result<()> {
            unreachable!()
        }
        async fn write_small(&self, path: &RemotePath, _: &[u8], onto: Onto) -> Result<bool> {
            assert!(onto == Onto::Nothing, "this would empty the file");
            let mut state = self.fake.state.lock().unwrap();
            if state.files.contains_key(&path.to_string()) {
                return Ok(false);
            }
            state.put(&path.to_string(), "con", 1000);
            Err(Error::lost("cut off"))
        }
        async fn remove_file(&self, _: &RemotePath) -> Result<()> {
            unreachable!()
        }
        async fn remove_dir(&self, _: &RemotePath) -> Result<()> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn short_bulk_replies_cannot_be_saved_as_complete() {
        let fake = Fake::new(|_, _| Ok(()));
        fake.state.lock().unwrap().put("/file", "short", 1000);
        let bulk = CutOff { fake, has_other: false };
        let error =
            crate::tree::bulk::read_exact_small(&bulk, &"/file".into(), 10).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::RemoteChanged);
    }

    #[tokio::test]
    async fn what_was_cut_off_is_only_replaced_if_nobody_else_goes_on_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let from = Site::Here(dir.path().join("file"));
        std::fs::write(dir.path().join("file"), "contents").unwrap();
        let known = from.stat().await.unwrap();
        for has_other in [false, true] {
            let fake = Fake::new(|_, _| Ok(()));
            let session = Session::new(CutOff { fake: fake.clone(), has_other }, 2);
            let target = Site::There(session, "/file".into());
            let exchange = Exchange::open([&from, &target]).await.unwrap();
            let sent = exchange.send(1, &from, &target, &known, None, |_| {}).await;
            assert_eq!(sent.is_err(), has_other, "{sent:?}");
            let state = fake.state.lock().unwrap();
            let expected =
                if has_other { "con, and what somebody else writes" } else { "contents" };
            assert_eq!(state.text("/file").unwrap(), expected);
            assert_eq!(state.files.len(), 1, "something was left behind");
        }
    }

    #[tokio::test]
    async fn trying_again_does_not_send_another_version() {
        let dir = tempfile::tempdir().unwrap();
        let other = Session::new(Fake::new(|_, _| Ok(())), 2);
        let targets = [
            Site::Here(dir.path().join("new")),
            Site::Here(dir.path().join("old")),
            Site::There(other, "/new".into()),
        ];
        std::fs::write(dir.path().join("old"), "old").unwrap();
        for target in targets {
            // Only changes when it is about to be cut off, so that all earlier checks were fine.
            let mut is_first = true;
            let fake = Fake::new(move |files, step| {
                if step == "read /file" && std::mem::take(&mut is_first) {
                    files.put("/file", "another version", 0);
                }
                Ok(())
            });
            {
                let mut state = fake.state.lock().unwrap();
                state.put("/file", "contents", 1000);
                state.cut = Some(3);
            }
            let from = Site::There(Session::new(fake, 2), "/file".into());
            let known = from.stat().await.unwrap();
            let before = target.stat().await.ok().map(|found| found.fingerprint());
            let exchange = Exchange::open([&from, &target]).await.unwrap();
            let sent = exchange.send(1, &from, &target, &known, before.as_ref(), |_| {}).await;
            assert_eq!(sent.unwrap_err().kind, ErrorKind::RemoteChanged, "{target}");
            assert_eq!(target.stat().await.ok().map(|found| found.fingerprint()), before);
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1, "something was left behind");
        assert_eq!(std::fs::read(dir.path().join("old")).unwrap(), b"old");
    }
}
