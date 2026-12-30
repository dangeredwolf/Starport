//! Downloads, which go to a part file that replaces the real one only when complete.

use std::{
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::SystemTime,
};

use starport_text::{text, text_later};
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    sync::mpsc,
    time::Instant,
};

use super::{
    Activity, CHECKPOINT, CHUNK, FINISH, FLUSH_INTERVAL, PIPELINE_BUFFERS, Patience, Progress,
    STEP, SourceCheck, StallTimer, buffer_pool, look_up,
};
use crate::{
    EntryKind, Error, ErrorKind, Existing, Fingerprint, Metadata, Part, Remote, RemotePath, Result,
    Session, Staged, Trail,
    error::deadline,
    remote::temporary_name,
    tree::{is_lasting, place},
};

/// Downloads into a temporary file next to `local`, which is replaced only once everything has
/// arrived.
pub async fn download(
    session: &Session,
    remote: &RemotePath,
    local: &Path,
    progress: impl Fn(Progress) + Send + Sync,
) -> Result<Metadata> {
    let (_, metadata) =
        download_to(session, remote, local, Existing::Replace, None, progress).await?;
    Ok(metadata)
}

/// Also returns where the file ended up. Fails with `TooLarge` if there are more than `limit` bytes.
pub(crate) async fn download_to(
    session: &Session,
    remote: &RemotePath,
    local: &Path,
    existing: Existing,
    limit: Option<u64>,
    progress: impl Fn(Progress) + Send + Sync,
) -> Result<(PathBuf, Metadata)> {
    download_known(session, remote, local, existing, limit, None, None, true, None, progress).await
}

/// Like [`download_to`], but accepts metadata already obtained from a directory listing so the
/// first attempt skips redundant `resolve` + `stat` round trips, and optionally omits per-file
/// `fsync` for bulk folder downloads. Nothing is saved unless `is_source` agrees to what has arrived. With a `trail`, what has arrived is there for the next time.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn download_known(
    session: &Session,
    remote: &RemotePath,
    local: &Path,
    existing: Existing,
    limit: Option<u64>,
    known: Option<Metadata>,
    is_source: Option<&SourceCheck<'_>>,
    sync_to_disk: bool,
    trail: Option<&Trail>,
    progress: impl Fn(Progress) + Send + Sync,
) -> Result<(PathBuf, Metadata)> {
    check_free(local, existing)?;
    session.enter(remote).await?;
    let (part, file) = PartFile::open(local, trail)?;
    let mut file = File::from_std(file);

    if known.is_none() {
        session.head_for(remote);
    }
    let mut state = Download::new(limit, known, &part);
    let result = async {
        let mut patience = Patience::new(session);
        let source = loop {
            match state.attempt(session, remote, &mut file, &progress).await {
                Ok(metadata) => break metadata,
                Err(error) => patience.after(error, state.position).await?,
            }
        };
        if let Some(is_source) = is_source {
            is_source(&source)?;
        }
        let store = async {
            #[cfg(windows)]
            mark_as_downloaded(&part.path);
            // A new file can become the baseline for sync or an external editor immediately.
            let replacing_existing =
                existing == Existing::Replace && local.symlink_metadata().is_ok();
            if sync_to_disk {
                file.sync_all().await?;
            }
            let file = file.into_std().await;
            set_time(&file, source.modified, local);
            if replacing_existing {
                keep_permissions(&file, local)?;
            }
            Ok::<_, io::Error>(())
        };
        store
            .await
            .map_err(|e| Error::local(text!("cannot save {local}", local = local.display()), e))?;
        Ok((place(&part.path, local, existing)?, source))
    };
    let result = result.await;
    part.ended(&result);
    result
}

/// Like [`download`], but only takes the place of a file that `is_expected` still agrees to once
/// everything has arrived, and if `is_source` agrees to what that was.
pub(crate) async fn download_over(
    session: &Session,
    remote: &RemotePath,
    local: &Path,
    known: Option<Metadata>,
    is_expected: impl Fn(&Path) -> Result<()>,
    is_source: &SourceCheck<'_>,
    progress: impl Fn(Progress) + Send + Sync,
) -> Result<()> {
    is_expected(local)?;
    let name = local.file_name().unwrap_or_default().to_string_lossy();
    let name = temporary_name(&RemotePath::new(name.as_bytes()), "part");
    let arrived = local.with_file_name(String::from_utf8_lossy(&name).as_ref());
    let (arrived, _) = download_known(
        session,
        remote,
        &arrived,
        Existing::Fail,
        None,
        known,
        Some(is_source),
        false,
        None,
        progress,
    )
    .await?;
    // Nothing in here waits, so nobody can cancel it half way through.
    let replace = || {
        let failed = |e| Error::local(text!("cannot save {local}", local = local.display()), e);
        let file = std::fs::File::options().write(true).open(&arrived).map_err(failed)?;
        file.sync_all().map_err(failed)?;
        keep_permissions(&file, local).map_err(failed)?;
        drop(file);
        is_expected(local)?;
        place(&arrived, local, Existing::Replace).map(drop)
    };
    replace().inspect_err(|_| {
        let _ = std::fs::remove_file(&arrived);
    })
}

/// Checked again at the end. This is to not find out only then.
fn check_free(local: &Path, existing: Existing) -> Result<()> {
    if existing == Existing::Fail && local.symlink_metadata().is_ok() {
        return Err(Error::new(
            ErrorKind::AlreadyExists,
            text!("{local} already exists", local = local.display()),
        ));
    }
    Ok(())
}

/// Sync requires a new file, even when an existing name leads to identical bytes.
/// Its history can be committed as soon as this returns.
pub(crate) fn save_new_synced_file(
    local: &Path,
    data: &[u8],
    modified: Option<SystemTime>,
) -> Result<PathBuf> {
    use std::io::Write;
    let (part, mut file) = stage_download(local, Existing::Fail, None)?;
    file.write_all(data)
        .map_err(|e| Error::local(text!("cannot save {local}", local = local.display()), e))?;
    commit_download(part, file, local, modified, Existing::Fail, true)
}

/// Saves a small file whose complete bytes are already in memory. Inside a newly created folder,
/// this writes directly in one blocking step without
/// temporary files, renames, or per-file `fsync`.
///
/// Unless it is to be replaced, a file that has these very bytes already counts as saved. An
/// interrupted transfer may have saved it without anybody noticing.
pub(crate) fn save_small_file(
    local: &Path,
    data: &[u8],
    modified: Option<SystemTime>,
    existing: Existing,
    fresh_dir: bool,
) -> Result<PathBuf> {
    use std::io::Write;
    let failed = |e| Error::local(text!("cannot save {local}", local = local.display()), e);
    if fresh_dir {
        match std::fs::File::create_new(local) {
            Ok(mut file) => {
                if let Err(error) = file.write_all(data) {
                    drop(file);
                    let _ = std::fs::remove_file(local);
                    return Err(failed(error));
                }
                set_time(&file, modified, local);
                #[cfg(windows)]
                mark_as_downloaded(local);
                return Ok(local.to_owned());
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(failed(error)),
        }
    }
    if existing != Existing::Replace && has_contents(local, data) {
        return Ok(local.to_owned());
    }
    let (part, mut file) = stage_download(local, existing, None)?;
    file.write_all(data).map_err(failed)?;
    set_time(&file, modified, local);
    if existing == Existing::Replace {
        keep_permissions(&file, local).map_err(failed)?;
    }
    drop(file);
    #[cfg(windows)]
    mark_as_downloaded(&part.path);
    place(&part.path, local, existing)
}

/// Creates a temporary part file beside `local` after checking `Existing::Fail`, or goes on with the one
/// that an earlier try has left.
pub(crate) fn stage_download(
    local: &Path,
    existing: Existing,
    trail: Option<&Trail>,
) -> Result<(PartFile, std::fs::File)> {
    check_free(local, existing)?;
    PartFile::open(local, trail)
}

/// Syncs (when requested), applies metadata, and atomically moves a finished part file into place.
pub(crate) fn commit_download(
    part: PartFile,
    file: std::fs::File,
    local: &Path,
    modified: Option<SystemTime>,
    existing: Existing,
    sync_to_disk: bool,
) -> Result<PathBuf> {
    let store = || -> io::Result<()> {
        #[cfg(windows)]
        mark_as_downloaded(&part.path);
        let replacing_existing = existing == Existing::Replace && local.symlink_metadata().is_ok();
        if sync_to_disk {
            file.sync_all()?;
        }
        set_time(&file, modified, local);
        if replacing_existing {
            keep_permissions(&file, local)?;
        }
        Ok(())
    };
    let result = store()
        .map_err(|e| Error::local(text!("cannot save {local}", local = local.display()), e))
        .and_then(|()| {
            drop(file);
            place(&part.path, local, existing)
        });
    part.ended(&result);
    result
}

/// Not every volume has these, and that is no reason to throw the file away.
fn set_time(file: &std::fs::File, modified: Option<SystemTime>, local: &Path) {
    if let Some(modified) = modified
        && let Err(error) = file.set_modified(modified)
    {
        tracing::debug!(local = %local.display(), %error, "cannot set the time");
    }
}

/// Gives a new file the permissions of the one that it replaces. Not every volume has these, so this only
/// fails if others could get to see what they couldn't before.
fn keep_permissions(file: &std::fs::File, replaced: &Path) -> io::Result<()> {
    let Ok(replaced) = std::fs::metadata(replaced) else { return Ok(()) };
    let wanted = replaced.permissions();
    let Err(error) = file.set_permissions(wanted.clone()) else { return Ok(()) };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if file.metadata()?.permissions().mode() & !wanted.mode() & 0o077 != 0 {
            return Err(error);
        }
    }
    tracing::debug!(?wanted, %error, "cannot keep the permissions");
    Ok(())
}

fn has_contents(path: &Path, data: &[u8]) -> bool {
    // Reading a pipe may never end.
    path.symlink_metadata().is_ok_and(|found| found.is_file() && found.len() == data.len() as u64)
        && std::fs::read(path).is_ok_and(|found| found == data)
}

/// Says that a file came from somewhere else, as browsers do. Windows then warns before running
/// it, and Office does not run macros in it. On a Mac the system takes care of this.
#[cfg(windows)]
fn mark_as_downloaded(file: &Path) {
    let mut stream = file.as_os_str().to_owned();
    stream.push(":Zone.Identifier");
    // Not every volume has a place for this.
    let _ = std::fs::write(stream, "[ZoneTransfer]\r\nZoneId=3\r\n");
}

/// Removes what an earlier try has left next to `local`, which has everything already. If the app ended
/// while the file was given its real name, it can have both.
pub(crate) fn remove_part(local: &Path, trail: &Trail) {
    if let Ok(part) = PartFile::beside(local, Some(trail))
        && let Err(error) = std::fs::remove_file(&part)
        && error.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(part = %part.display(), %error, "left a temporary file behind");
    }
    trail.forget();
}

/// Deleted when dropped, which after a successful rename does nothing. Unless somebody is going to go on
/// with it: then it stays, and what is in it is written down.
pub(crate) struct PartFile {
    pub(crate) path: PathBuf,
    kept: Option<Arc<KeptFile>>,
}

struct KeptFile {
    trail: Trail,
    claim: u64,
    path: PathBuf,
    state: Mutex<KeptState>,
}

struct KeptState {
    /// `None` while there is no telling whether another version would be noticed.
    version: Option<String>,
    /// What is in the file for sure, in order and without overlaps.
    ranges: Vec<(u64, u64)>,
    saved: std::time::Instant,
    is_saving: bool,
    /// Nobody needs it any more.
    is_over: bool,
}

/// Adds a range to others, which are in order.
fn add_range(ranges: &mut Vec<(u64, u64)>, (start, end): (u64, u64)) {
    if start >= end {
        return;
    }
    let first = ranges.partition_point(|range| range.1 < start);
    let last = ranges.partition_point(|range| range.0 <= end);
    let merged = ranges[first..last]
        .iter()
        .fold((start, end), |all, range| (all.0.min(range.0), all.1.max(range.1)));
    ranges.splice(first..last, [merged]);
}

impl KeptFile {
    fn part(&self) -> Option<Part> {
        let state = self.state.lock().unwrap();
        let version = state.version.clone().filter(|_| !state.is_over)?;
        let ranges = state.ranges.clone();
        let is_any = !ranges.is_empty();
        is_any.then(|| Part::Local { path: self.path.clone(), version, ranges })
    }

    /// Only says what is in the file once that would survive a power cut. Takes a while.
    fn save(&self) {
        if let Some(part) = self.part() {
            let file = std::fs::OpenOptions::new().write(true).open(&self.path);
            match file.and_then(|file| file.sync_data()) {
                Ok(()) if !self.state.lock().unwrap().is_over => {
                    self.trail.keep_as(self.claim, part);
                }
                Ok(()) => {}
                Err(error) => {
                    tracing::debug!(part = %self.path.display(), %error, "cannot keep it");
                }
            }
        }
        self.state.lock().unwrap().is_saving = false;
    }
}

impl PartFile {
    fn beside(local: &Path, trail: Option<&Trail>) -> Result<PathBuf> {
        let name = local.file_name().ok_or_else(|| {
            Error::new(
                ErrorKind::InvalidInput,
                text!("{local} is not a file name", local = local.display()),
            )
        })?;
        let name = RemotePath::new(&*name.to_string_lossy());
        let name = match trail {
            Some(trail) => trail.temporary_name(&name, "", "part"),
            None => temporary_name(&name, "part"),
        };
        Ok(local.with_file_name(String::from_utf8_lossy(&name).as_ref()))
    }

    pub(crate) fn open(local: &Path, trail: Option<&Trail>) -> Result<(Self, std::fs::File)> {
        let path = Self::beside(local, trail)?;
        let failed = |e| Error::local(text!("cannot write to {part}", part = path.display()), e);
        let mut left = None;
        let mut claim = 0;
        if let Some(trail) = trail {
            claim = trail.claim();
            if let Some(Part::Local { path: known, version, ranges }) = trail.part()
                && known == path
                && let Some(last) = ranges.last()
                // Not what a link leads to.
                && path.symlink_metadata().is_ok_and(|f| f.is_file() && f.len() >= last.1)
                && let Ok(file) = std::fs::OpenOptions::new().read(true).write(true).open(&path)
            {
                left = Some((file, version, ranges));
            }
            if left.is_none() {
                trail.forget();
                // From just before the app ended, and nobody knows what is in it.
                match std::fs::remove_file(&path) {
                    Err(error) if error.kind() != io::ErrorKind::NotFound => {
                        return Err(failed(error));
                    }
                    _ => {}
                }
            }
        }
        let (file, version, ranges) = match left {
            Some((file, version, ranges)) => (file, Some(version), ranges),
            None => {
                let mut open = std::fs::OpenOptions::new();
                open.read(true).write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    open.mode(0o600);
                }
                (open.open(&path).map_err(failed)?, None, Vec::new())
            }
        };
        let kept = trail.map(|trail| {
            let state = KeptState {
                version,
                ranges,
                saved: std::time::Instant::now(),
                is_saving: false,
                is_over: false,
            };
            let (trail, path) = (trail.clone(), path.clone());
            Arc::new(KeptFile { trail, claim, path, state: Mutex::new(state) })
        });
        Ok((Self { path, kept }, file))
    }

    /// What there is from an earlier try, and of which version.
    pub(crate) fn left(&self) -> Option<(String, Vec<(u64, u64)>)> {
        let state = self.kept.as_ref()?.state.lock().unwrap();
        Some((state.version.clone()?, state.ranges.clone()))
    }

    /// Whatever is written from here on is of this version, along with what is there of it already.
    /// Everything else does not count. `None` if later versions may look the same.
    pub(crate) fn begins(&self, version: Option<String>) {
        if let Some(kept) = &self.kept {
            let mut state = kept.state.lock().unwrap();
            if state.version != version || version.is_none() {
                state.ranges.clear();
                state.version = version;
            }
        }
    }

    /// Forgets about everything from here on, because it is going to be written again.
    pub(crate) fn cut(&self, position: u64) {
        if let Some(kept) = &self.kept {
            let mut state = kept.state.lock().unwrap();
            state.ranges.retain_mut(|range| {
                range.1 = range.1.min(position);
                range.0 < range.1
            });
        }
    }

    /// The system has these bytes now. Every now and then, this is written down.
    pub(crate) fn wrote(&self, start: u64, end: u64) {
        let Some(kept) = &self.kept else { return };
        {
            let mut state = kept.state.lock().unwrap();
            add_range(&mut state.ranges, (start, end));
            if state.is_saving || state.version.is_none() || state.saved.elapsed() < CHECKPOINT {
                return;
            }
            state.saved = std::time::Instant::now();
            state.is_saving = true;
        }
        let kept = kept.clone();
        tokio::task::spawn_blocking(move || kept.save());
    }

    /// Whoever tries again after losing the connection can go on with it, or once there is enough space.
    /// But not after anything else.
    pub(crate) fn ended<T>(&self, result: &Result<T>) {
        let can_go_on = |error: &Error| error.is_transient() || error.kind == ErrorKind::NoSpace;
        if !matches!(result, Err(error) if can_go_on(error)) {
            self.discard();
        }
    }

    /// It is of no use any more, or has its real name by now.
    pub(crate) fn discard(&self) {
        if let Some(kept) = &self.kept {
            kept.state.lock().unwrap().is_over = true;
        }
    }
}

impl Drop for PartFile {
    fn drop(&mut self) {
        if let Some(kept) = &self.kept {
            if kept.trail.will_go_on()
                && kept.part().is_some()
                && let Ok(runtime) = tokio::runtime::Handle::try_current()
            {
                let kept = kept.clone();
                runtime.spawn_blocking(move || kept.save());
                return;
            }
            kept.state.lock().unwrap().is_over = true;
            kept.trail.forget();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

struct Download<'a> {
    part: &'a PartFile,
    version: Option<Fingerprint>,
    /// Protocol-specific file version from the original open, carried across retries.
    staged: Option<Staged>,
    position: u64,
    limit: Option<u64>,
    /// The server is in the middle of sending the file.
    is_reading: bool,
    /// Metadata already known from a directory listing; consumed on the first attempt.
    known: Option<Metadata>,
    /// Whether the local part file may have anything in it. Set before writing, because a write
    /// that is interrupted can still reach the disk.
    has_written: bool,
    /// The first part is from before the app was started, so there is nothing in `staged` about it.
    is_left: bool,
}

impl<'a> Download<'a> {
    fn new(limit: Option<u64>, known: Option<Metadata>, part: &'a PartFile) -> Self {
        let mut state = Self {
            part,
            version: None,
            staged: None,
            position: 0,
            limit,
            is_reading: false,
            known,
            has_written: false,
            is_left: false,
        };
        if let Some((version, ranges)) = part.left() {
            state.has_written = true;
            // All in one piece, or it was not us.
            if let (Ok(version), [(0, end)]) = (version.parse(), &ranges[..]) {
                state.version = Some(version);
                state.position = *end;
                state.is_left = true;
            }
        }
        state
    }
}

/// Servers do not always know how large a file is, so this is asked again as it arrives.
fn check_size(path: &RemotePath, size: u64, limit: Option<u64>) -> Result<()> {
    match limit {
        Some(limit) if size > limit => {
            Err(Error::new(ErrorKind::TooLarge, text!("{path} is larger than {limit} bytes")))
        }
        _ => Ok(()),
    }
}

impl Download<'_> {
    async fn attempt(
        &mut self,
        session: &Session,
        path: &RemotePath,
        file: &mut File,
        progress: &(impl Fn(Progress) + Sync),
    ) -> Result<Metadata> {
        let mut lease = session.transfer_lease().await?;
        let activity = Activity::default();
        let network = lease.network.clone();
        self.is_reading = false;
        let fetch = self.fetch(&mut *lease, path, file, progress, &activity);
        let result = activity.run(network, fetch).await;
        match result {
            // The rest of the file is still on its way, so nobody else can use this connection.
            Err(error) if self.is_reading && !error.is_transient() => Err(error),
            result => lease.settle(result),
        }
    }

    /// Says which version is being written, and from where.
    fn mark(&self) {
        let version = self.version.filter(is_lasting).map(|version| version.to_string());
        self.part.begins(version);
        self.part.cut(self.position);
    }

    /// Fails for folders and for what is too large.
    fn check(&self, path: &RemotePath, source: &Metadata) -> Result<()> {
        if source.kind == EntryKind::Directory {
            return Err(Error::new(ErrorKind::InvalidInput, text!("{path} is a folder")));
        }
        check_size(path, source.size.unwrap_or(0), self.limit)
    }

    async fn fetch(
        &mut self,
        remote: &mut dyn Remote,
        path: &RemotePath,
        file: &mut File,
        progress: &(dyn Fn(Progress) + Sync),
        activity: &Activity,
    ) -> Result<Metadata> {
        let mut source = match self.known.take() {
            Some(known) if known.kind != EntryKind::Symlink => known,
            _ => look_up(remote, path).await?,
        };
        self.check(path, &source)?;
        // Continuing with a different version would splice two files together.
        if self.version.replace(source.fingerprint()) != Some(source.fingerprint()) {
            self.position = 0;
            self.staged = None;
            self.is_left = false;
        }
        self.mark();
        let cannot_write = |e: io::Error| Error::local(text!("cannot write the download"), e);
        if self.has_written || self.position > 0 {
            file.set_len(self.position).await.map_err(cannot_write)?;
            file.seek(io::SeekFrom::Start(self.position)).await.map_err(cannot_write)?;
        }

        let position = self.position;
        let open = async {
            // It has the same size and date, or this would have started over.
            if position > 0 && self.is_left && self.staged.is_none() {
                return remote.read_sized(path, position, source.size).await;
            }
            remote.read_resumable(path, position, source.size, &mut self.staged).await
        };
        let mut reader = match deadline(STEP, text_later!("opening the file"), open).await {
            Err(error) if self.position > 0 && error.kind == ErrorKind::RemoteChanged => {
                // Even if size and mtime matched, the protocol detected a replacement or change.
                self.position = 0;
                self.staged = None;
                self.is_left = false;
                source = look_up(remote, path).await?;
                self.check(path, &source)?;
                self.version = Some(source.fingerprint());
                self.mark();
                file.set_len(0).await.map_err(cannot_write)?;
                file.seek(io::SeekFrom::Start(0)).await.map_err(cannot_write)?;
                deadline(
                    STEP,
                    text_later!("opening the file"),
                    remote.read_resumable(path, 0, source.size, &mut self.staged),
                )
                .await?
            }
            result => result?,
        };
        self.is_reading = true;
        let remaining = source.size.map(|size| size.saturating_sub(self.position));
        progress(Progress { transferred: self.position, total: source.size });

        if remaining.is_some_and(|left| left <= CHUNK as u64) {
            let capacity = remaining.unwrap_or(CHUNK as u64).clamp(1, CHUNK as u64) as usize;
            let mut buffer = vec![0; capacity];
            let mut stall = StallTimer::new(activity);
            loop {
                let read = stall
                    .run(text_later!("downloading"), async {
                        reader.read(&mut buffer).await.map_err(|e| reader.explain(e))
                    })
                    .await?;
                if read == 0 {
                    break;
                }
                check_size(path, self.position + read as u64, self.limit)?;
                self.has_written = true;
                file.write_all(&buffer[..read]).await.map_err(cannot_write)?;
                // Only the next write waits for this one.
                self.part.wrote(0, self.position);
                self.position += read as u64;
                progress(Progress { transferred: self.position, total: source.size });
            }
        } else {
            let (empty_tx, mut empty_rx) = buffer_pool(CHUNK, PIPELINE_BUFFERS);
            let (full_tx, mut full_rx) = mpsc::channel::<(Vec<u8>, usize)>(PIPELINE_BUFFERS);
            let mut received = self.position;
            let total = source.size;
            let limit = self.limit;

            let net_read = async {
                let mut stall = StallTimer::new(activity);
                while let Some(mut buf) = empty_rx.recv().await {
                    let mut filled = 0;
                    let started = Instant::now();
                    let mut eof = false;
                    while filled < buf.len() {
                        let read = stall
                            .run(text_later!("downloading"), async {
                                reader.read(&mut buf[filled..]).await.map_err(|e| reader.explain(e))
                            })
                            .await?;
                        if read == 0 {
                            eof = true;
                            break;
                        }
                        filled += read;
                        if started.elapsed() >= FLUSH_INTERVAL {
                            break;
                        }
                    }
                    if filled > 0 {
                        received += filled as u64;
                        check_size(path, received, limit)?;
                        progress(Progress { transferred: received, total });
                        if full_tx.send((buf, filled)).await.is_err() {
                            break;
                        }
                    }
                    if eof {
                        break;
                    }
                }
                drop(full_tx);
                Ok::<(), Error>(())
            };

            let part = self.part;
            let position = &mut self.position;
            let has_written = &mut self.has_written;
            let disk_write = async {
                while let Some((buf, len)) = full_rx.recv().await {
                    *has_written = true;
                    file.write_all(&buf[..len]).await.map_err(cannot_write)?;
                    // Only the next write waits for this one.
                    part.wrote(0, *position);
                    *position += len as u64;
                    let _ = empty_tx.send(buf).await;
                }
                Ok::<(), Error>(())
            };

            tokio::try_join!(net_read, disk_write)?;
        }
        file.flush().await.map_err(cannot_write)?;
        self.is_reading = false;
        deadline(FINISH, text_later!("finishing the download"), reader.finish()).await?;
        match source.size {
            Some(size) if self.position < size => Err(Error::lost(text!(
                "the server stopped after {position} of {size} bytes",
                position = self.position
            ))),
            _ => Ok(source),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::Fake;

    #[test]
    fn a_new_sync_download_must_create_a_distinct_file() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("a");
        save_new_synced_file(&path, b"same", None).unwrap();
        let error = save_new_synced_file(&path, b"same", None).unwrap_err();
        assert_eq!(error.kind, ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&path).unwrap(), b"same");
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn parts_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let folder = tempfile::tempdir().unwrap();
        let (_part, file) = PartFile::open(&folder.path().join("a"), None).unwrap();
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o077, 0);
    }

    /// Loses the connection while the first write is still waiting for the disk.
    fn resume_during_first_write(size: usize, cut: usize) {
        // File operations share this one thread, so blocking it holds up the write.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let folder = tempfile::tempdir().unwrap();
            let (part, file) = PartFile::open(&folder.path().join("file"), None).unwrap();
            let local = part.path.clone();
            let mut file = File::from_std(file);
            let data: String = (0..size).map(|i| char::from((i % 127) as u8)).collect();
            let mut remote = Fake::new(|_, _| Ok(()));
            {
                let mut state = remote.state.lock().unwrap();
                state.put("/file", &data, 1000);
                state.cut = Some(cut);
            }
            let mut state = Download::new(None, None, &part);
            let path = RemotePath::from("/file");
            let activity = Activity::default();

            let (release, blocked) = std::sync::mpsc::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || blocked.recv());
            let error =
                state.fetch(&mut remote, &path, &mut file, &|_| {}, &activity).await.unwrap_err();
            assert!(error.is_transient(), "{error}");
            assert_eq!(local.metadata().unwrap().len(), 0, "the write was not held up");
            release.send(()).unwrap();
            blocker.await.unwrap().unwrap();

            state.fetch(&mut remote, &path, &mut file, &|_| {}, &activity).await.unwrap();
            assert!(std::fs::read(&local).unwrap() == data.as_bytes(), "download is corrupt");
        });
    }

    #[test]
    fn ranges_are_merged() {
        let mut ranges = Vec::new();
        for (range, expected) in [
            ((5, 5), vec![]),
            ((10, 20), vec![(10, 20)]),
            ((30, 40), vec![(10, 20), (30, 40)]),
            ((0, 5), vec![(0, 5), (10, 20), (30, 40)]),
            ((20, 25), vec![(0, 5), (10, 25), (30, 40)]),
            ((12, 14), vec![(0, 5), (10, 25), (30, 40)]),
            ((4, 32), vec![(0, 40)]),
        ] {
            add_range(&mut ranges, range);
            assert_eq!(ranges, expected, "{range:?}");
        }
    }

    #[test]
    fn small_downloads_resume_during_the_first_write() {
        resume_during_first_write(1000, 400);
    }

    #[test]
    fn large_downloads_resume_during_the_first_write() {
        resume_during_first_write(3 * CHUNK, CHUNK);
    }
}
