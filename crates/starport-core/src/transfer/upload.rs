//! Uploads, which replace the original in one step where the server allows it.

use std::{
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant as Moment, SystemTime},
};

use starport_text::{text, text_later};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::mpsc,
    time::Instant,
};

use super::{
    Activity, CHECKPOINT, CHUNK, Expect, FINISH, FLUSH_INTERVAL, PIPELINE_BUFFERS, Patience,
    Progress, STALL, STEP, StallTimer, buffer_pool,
    source::{LocalSource, Source},
};
use crate::{
    EntryKind, Error, ErrorKind, Fingerprint, Metadata, Part, Remote, RemotePath, RemoteWriter,
    Result, Session, Staged, Trail,
    error::deadline,
    remote::{backup_of, temporary_name},
    session::Lease,
};

/// Maximum size of a single-file `Expect::Absent` upload eligible for the direct small-file fast
/// path (`Remote::write_new_small`).
const SMALL_DIRECT_UPLOAD: u64 = 256 * 1024;

/// Servers may only say in which second a file was made, and their clocks are never quite like ours.
const CLOCK_TOLERANCE: Duration = Duration::from_secs(2);

/// Uploads `local` to `remote` and returns what the server then says about it.
///
/// The data goes to a temporary file first, which then replaces the original in one step. That
/// would lose the original's permissions, ownership or symlink, so those are carried over. Where
/// they cannot be, the original is overwritten in place instead. Servers that take whole files do all
/// of this by themselves, see [`Remote::store`].
pub async fn upload(
    session: &Session,
    local: &Path,
    remote: &RemotePath,
    expect: Expect,
    progress: impl Fn(Progress) + Send + Sync,
) -> Result<Metadata> {
    upload_known(session, local, remote, expect, None, progress).await
}

/// Like [`upload`], but fails unless the file still is the `known` version.
pub(crate) async fn upload_version(
    session: &Session,
    local: &Path,
    known: &Fingerprint,
    remote: &RemotePath,
    expect: Expect,
    progress: impl Fn(Progress) + Send + Sync,
) -> Result<Metadata> {
    // Whatever comes after this is compared with what was opened.
    let mut source = Source::Local(LocalSource::open_version(local, known).await?);
    upload_from(session, &mut source, remote, expect, None, progress).await
}

/// Like [`upload`]. With a `trail`, what has arrived is there for the next time.
pub(crate) async fn upload_known(
    session: &Session,
    local: &Path,
    remote: &RemotePath,
    expect: Expect,
    trail: Option<&Trail>,
    progress: impl Fn(Progress) + Send + Sync,
) -> Result<Metadata> {
    if remote.file_name().is_none() {
        return Err(Error::new(ErrorKind::InvalidInput, text!("{remote} is not a file name")));
    }
    let mut source = Source::Local(LocalSource::open(local).await?);
    upload_from(session, &mut source, remote, expect, trail, progress).await
}

pub(super) async fn upload_from(
    session: &Session,
    source: &mut Source<'_>,
    remote: &RemotePath,
    expect: Expect,
    trail: Option<&Trail>,
    progress: impl Fn(Progress) + Send + Sync,
) -> Result<Metadata> {
    session.head_for(remote);
    session.enter(remote).await?;
    if let Some(Part::Remote { path, target, .. }) =
        trail.filter(|trail| trail.is_again).and_then(Trail::part)
    {
        // The original may have been out of the way when the app ended.
        put_back(session, &path, &target).await;
    }
    let kept = trail.map(|trail| Arc::new(KeptUpload::new(trail.clone())));
    let left = kept.as_ref().and_then(|kept| kept.left(source));
    if left.is_none()
        && let Some((trail, Part::Remote { path, .. })) =
            trail.and_then(|trail| Some((trail, trail.part()?)))
    {
        remove_temporary(session, &path).await;
        trail.forget();
    }
    // Another version gets another file. What was sent last time may still be on its way, on a connection
    // that nobody is using any more.
    let temporary_name = match trail.zip(source.version()) {
        Some((trail, version)) => trail.temporary_name(remote, &version, "upload"),
        None => temporary_name(remote, "upload"),
    };
    let mut state = Upload {
        requested: remote,
        expect,
        size: source.size(),
        temporary_name,
        leftover: Leftover { session: session.clone(), path: None, replacing: None, kept },
        left,
        staged: None,
        plan: None,
        sent: 0,
        tail: 0,
        confirmed: None,
        may_go_direct: !session.is_for_drive(),
        direct_sent: None,
        creating_since: None,
        opened: false,
        // It may be there already, or the beginning of it if it is small.
        interrupted: trail.filter(|trail| trail.is_again).map(|_| Interrupted {
            sent: source.size(),
            direct_sent: match source.size() <= SMALL_DIRECT_UPLOAD {
                true => SMALL_DIRECT_UPLOAD,
                false => 0,
            },
            is_from_before: true,
            created_since: None,
        }),
        committing: false,
    };
    let mut patience = Patience::new(session);
    let result = loop {
        match state.attempt(session, source, &progress).await {
            Ok(Sent::Everything) => {}
            Ok(Sent::Stored(metadata)) => break Ok(metadata),
            Ok(Sent::Vanished(target)) => {
                let error = match state.already_there(session, source).await {
                    Ok(Stored::Everything(metadata)) => break Ok(metadata),
                    Err(error) if error.kind != ErrorKind::NotFound => error,
                    _ => Error::new(
                        ErrorKind::Server,
                        text!("the uploaded copy of {target} disappeared"),
                    ),
                };
                match patience.after(error, state.arrived()).await {
                    Ok(()) => continue,
                    Err(error) => break Err(error),
                }
            }
            Err(error) if state.may_be_there(&error) => {
                match state.already_there(session, source).await {
                    Ok(Stored::Everything(metadata)) => {
                        state.clean_up(session).await;
                        break Ok(metadata);
                    }
                    Ok(Stored::Beginning(version)) => {
                        // Nobody else's work, so it may be replaced.
                        state.expect = Expect::Unchanged(version);
                        state.interrupted = None;
                        let error = Error::lost(text!("the upload of {remote} was cut off"));
                        match patience.after(error, 0).await {
                            Ok(()) => continue,
                            Err(error) => break Err(error),
                        }
                    }
                    _ => break Err(error),
                }
            }
            Err(error) => {
                if error.is_transient()
                    && (state.opened || state.committing || state.creating_since.is_some())
                {
                    let direct_sent = state
                        .direct_sent
                        .as_ref()
                        .map_or(0, |counter| counter.load(Ordering::Relaxed));
                    state.interrupted = Some(Interrupted {
                        sent: state.sent,
                        direct_sent,
                        is_from_before: false,
                        created_since: state.creating_since,
                    });
                }
                match patience.after(error, state.arrived()).await {
                    Ok(()) => continue,
                    Err(error) => break Err(error),
                }
            }
        }
        match source.check().await {
            Ok(()) => state.committing = true,
            Err(error) => break Err(error),
        }
    };
    match &result {
        // Whoever tries again can go on with it.
        Err(error) if error.is_transient() && state.keeps_leftover() => {}
        Err(_) => {
            state.clean_up(session).await;
            state.leftover.forget();
        }
        Ok(_) => {
            state.leftover.forget();
            // Both are taken in any case, so that dropping `leftover` does not remove anything.
            match (state.leftover.path.take(), state.leftover.replacing.take()) {
                // Its new version is in place, but we did not hear whether the old one is gone.
                (Some(temporary), Some(target)) => {
                    remove_temporary(session, &backup_of(&temporary, &target)).await;
                }
                // It was not used in the end, but may still be there.
                (Some(temporary), None) if state.plan.as_ref().is_some_and(Plan::in_place) => {
                    remove_temporary(session, &temporary).await;
                }
                _ => {}
            }
        }
    }
    result
}

/// The temporary file of an upload, as soon as it may exist. If the upload is dropped half way through,
/// because somebody has cancelled it, this goes on to remove the file.
struct Leftover {
    session: Session,
    path: Option<RemotePath>,
    /// What it was about to replace, from then until we hear that it did. The original may be under
    /// another name, see [`backup_of`].
    replacing: Option<RemotePath>,
    /// Somebody may want to go on with it.
    kept: Option<Arc<KeptUpload>>,
}

impl Leftover {
    fn forget(&self) {
        if let Some(kept) = &self.kept {
            kept.is_over.store(true, Ordering::Relaxed);
            kept.trail.forget();
        }
    }
}

/// How far an upload is, for whoever goes on with it.
struct KeptUpload {
    trail: Trail,
    is_over: AtomicBool,
    state: Mutex<KeptState>,
}

struct KeptState {
    /// Where it is, where it is going, and which version it is of, if that would show.
    what: Option<(RemotePath, RemotePath, String)>,
    /// What the server has said. It counts on after we have stopped listening.
    confirmed: Option<Arc<AtomicU64>>,
    /// Otherwise, what was sent, without what may be missing at the end of it.
    sent: u64,
    saved: Moment,
}

impl KeptUpload {
    fn new(trail: Trail) -> Self {
        let state = KeptState { what: None, confirmed: None, sent: 0, saved: Moment::now() };
        Self { trail, is_over: AtomicBool::new(false), state: Mutex::new(state) }
    }

    /// What there is from an earlier try, if it is of this version.
    fn left(&self, source: &mut Source<'_>) -> Option<(RemotePath, u64)> {
        match self.trail.part()? {
            Part::Remote { path, version, arrived, .. } if source.recall(&version) => {
                Some((path, arrived))
            }
            _ => None,
        }
    }

    fn begins(&self, what: Option<(RemotePath, RemotePath, String)>, position: u64) {
        let mut state = self.state.lock().unwrap();
        (state.what, state.confirmed, state.sent) = (what, None, position);
        drop(state);
        self.save();
    }

    fn confirms(&self, counter: Option<Arc<AtomicU64>>) {
        self.state.lock().unwrap().confirmed = counter;
    }

    /// Every now and then, this is written down.
    fn moved(&self, sent: u64) {
        let mut state = self.state.lock().unwrap();
        state.sent = sent;
        if state.saved.elapsed() >= CHECKPOINT {
            state.saved = Moment::now();
            drop(state);
            self.save();
        }
    }

    fn save(&self) {
        let state = self.state.lock().unwrap();
        let Some((path, target, version)) = state.what.clone() else { return };
        let confirmed = state.confirmed.as_ref().map(|counter| counter.load(Ordering::Relaxed));
        let arrived = confirmed.unwrap_or(state.sent);
        drop(state);
        self.trail.keep(Part::Remote { path, target, version, arrived });
    }

    /// Whether what is on the server stays there.
    fn stays(&self) -> bool {
        !self.is_over.load(Ordering::Relaxed)
            && self.trail.will_go_on()
            && self.state.lock().unwrap().what.as_ref().is_some_and(|what| !what.2.is_empty())
    }
}

/// Removes what an upload that nobody goes on with has left on the server.
pub(crate) async fn discard_upload(
    session: &Session,
    path: &RemotePath,
    target: &RemotePath,
) -> Result<()> {
    session.enter(target).await?;
    put_back(session, path, target).await;
    session.remove_file(path).await
}

impl Drop for Leftover {
    fn drop(&mut self) {
        let keeps = self.kept.as_ref().is_some_and(|kept| kept.stays());
        if let Some(kept) = self.kept.as_ref().filter(|_| keeps) {
            kept.save();
        }
        let Some(path) = self.path.take() else { return };
        let replacing = self.replacing.take();
        if keeps && replacing.is_none() {
            return;
        }
        if let Some(kept) = self.kept.as_ref().filter(|_| !keeps) {
            kept.is_over.store(true, Ordering::Relaxed);
        }
        let kept = self.kept.take();
        let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
        let session = self.session.clone();
        let sweep = session.sweep();
        runtime.spawn(async move {
            let _sweep = sweep;
            if let Some(target) = replacing {
                put_back(&session, &path, &target).await;
            }
            if keeps {
                return;
            }
            // Not by the connection that was used for it, where all that was sent already is ahead of us.
            match session.remove_file(&path).await {
                Err(error) if error.kind != ErrorKind::NotFound => {
                    tracing::warn!(%path, %error, "left a temporary file behind");
                }
                // Until then, somebody may have to remove it later.
                _ => {
                    if let Some(kept) = kept {
                        kept.trail.forget();
                    }
                }
            }
        });
    }
}

/// Gives the original its name back if the connection dropped after it was moved out of the way for
/// `temporary`, and before that took its place.
async fn put_back(session: &Session, temporary: &RemotePath, target: &RemotePath) {
    let backup = backup_of(temporary, target);
    let look = async {
        let mut lease = session.transfer_lease().await?;
        let result = async {
            if existing(lease.stat(target).await)?.is_none()
                && existing(lease.stat(&backup).await)?.is_some()
            {
                lease.rename(&backup, target, false).await?;
            }
            Ok(())
        };
        let result = result.await;
        lease.settle(result)
    };
    if let Err(error) = deadline(STEP, text_later!("cleaning up"), look).await {
        tracing::warn!(%target, %backup, %error, "the original may be left under another name");
    }
}

async fn remove_temporary(session: &Session, path: &RemotePath) {
    let remove = async {
        let mut lease = session.transfer_lease().await?;
        let result = lease.remove_file(path).await;
        lease.settle(result)
    };
    if let Err(error) = deadline(STEP, text_later!("cleaning up"), remove).await
        && error.kind != ErrorKind::NotFound
    {
        tracing::warn!(%path, %error, "left a temporary file behind");
    }
}

#[derive(Debug, Clone)]
struct Plan {
    destination: RemotePath,
    /// Where it ends up. Differs from `destination` unless overwriting in place.
    target: RemotePath,
    replaces: bool,
}

impl Plan {
    fn in_place(&self) -> bool {
        self.destination == self.target
    }
}

struct Upload<'a> {
    requested: &'a RemotePath,
    expect: Expect,
    size: u64,
    /// Chosen once, so that retries reuse the file instead of littering.
    temporary_name: Vec<u8>,
    leftover: Leftover,
    /// The temporary file of an earlier try, and how much of it is there for sure.
    left: Option<(RemotePath, u64)>,
    /// The same for servers that take whole files, which look after unfinished ones.
    staged: Option<Staged>,
    plan: Option<Plan>,
    sent: u64,
    /// How much at the end of that may not have arrived, if the writer does not count.
    tail: u64,
    /// Keep the writer's counter even if a network change interrupts `finish`. It can advance
    /// while we are waiting for the last acknowledgements.
    confirmed: Option<Arc<AtomicU64>>,
    /// Mounted drives stop uploads and start them over whenever something is moved or written to.
    /// They would take what a direct one left behind for somebody else's file.
    may_go_direct: bool,
    /// Bytes actually written on the wire by a direct upload writer during the current attempt.
    direct_sent: Option<Arc<AtomicU64>>,
    /// When the current attempt asked for a new file under the real name.
    creating_since: Option<SystemTime>,
    /// Whether the current attempt got past precondition checks and opened a writer.
    opened: bool,
    /// Set when an attempt failed transiently after opening a writer or starting commit, or while the
    /// server was asked to make the file.
    interrupted: Option<Interrupted>,
    /// All data is stored and the final rename has been, or is about to be, requested.
    committing: bool,
}

#[derive(Debug, Clone, Copy)]
struct Interrupted {
    sent: u64,
    /// Non-zero only when a direct write to the target path was interrupted without an explicit
    /// server refusal.
    direct_sent: u64,
    /// The app ended meanwhile, after it had chosen this name.
    is_from_before: bool,
    /// The server was asked to make a new file under the real name. Unless it has said that it did, all
    /// we know is that such a file would be empty and no older than this.
    created_since: Option<SystemTime>,
}

impl Interrupted {
    /// Whether an empty file is what is left of this upload. Somebody else's is not to be replaced.
    fn explains_empty(&self, modified: Option<SystemTime>, now: SystemTime) -> bool {
        self.is_from_before
            || self.created_since.is_some_and(|since| {
                self.direct_sent > 0
                    || modified.is_some_and(|modified| {
                        modified + CLOCK_TOLERANCE >= since && modified <= now + CLOCK_TOLERANCE
                    })
            })
    }
}

/// What the server has where our upload should be.
enum Stored {
    Everything(Metadata),
    /// Of what we were sending when the connection dropped.
    Beginning(Fingerprint),
    SomethingElse,
}

enum Sent {
    Everything,
    Stored(Metadata),
    /// The temporary file is gone. Either a previous try renamed it to this, but the connection dropped
    /// before we heard, or somebody deleted it. Only the contents can tell: what was there before
    /// may well have the same size.
    Vanished(RemotePath),
}

impl Upload<'_> {
    fn keeps_leftover(&self) -> bool {
        self.leftover.kept.as_ref().is_some_and(|kept| kept.stays())
    }

    fn confirmed(&self) -> Option<u64> {
        self.confirmed.as_ref().map(|counter| counter.load(Ordering::Relaxed))
    }

    /// What the server has for sure.
    fn arrived(&self) -> u64 {
        self.confirmed().unwrap_or(self.sent.saturating_sub(self.tail))
    }

    /// Whether what is in our way could be this very upload, of which we did not hear that it
    /// succeeded.
    fn may_be_there(&self, error: &Error) -> bool {
        match error.kind {
            ErrorKind::RemoteChanged => true,
            ErrorKind::AlreadyExists => self.interrupted.as_ref().is_some_and(|interrupted| {
                interrupted.sent == self.size
                    || interrupted.direct_sent > 0
                    || interrupted.created_since.is_some()
            }),
            _ => false,
        }
    }

    async fn attempt(
        &mut self,
        session: &Session,
        source: &mut Source<'_>,
        progress: &(impl Fn(Progress) + Sync),
    ) -> Result<Sent> {
        self.opened = false;
        self.direct_sent = None;
        self.creating_since = None;
        if self.committing {
            let mut lease = session.transfer_lease().await?;
            let result =
                deadline(FINISH, text_later!("replacing the file"), self.commit(&mut *lease)).await;
            return lease.settle(result);
        }
        let mut lease = source.connect(session).await?;
        let activity = Activity::default();
        let network = lease.network.clone();
        let send = self.send(&mut *lease, source, progress, &activity);
        let result = activity.run(network, send).await;
        if !source.disconnect() {
            return lease.settle(result);
        }
        // This connection is fine, unless it is still waiting for the rest of the file.
        if !self.opened {
            lease.release();
        }
        result
    }

    async fn send(
        &mut self,
        remote: &mut dyn Remote,
        source: &mut Source<'_>,
        progress: &(dyn Fn(Progress) + Sync),
        activity: &Activity,
    ) -> Result<Sent> {
        // Fast path for brand-new small local files (`Expect::Absent`): create exclusively and
        // write in one shot without temporary-file `stat` + `rename` + `stat` round trips.
        if self.may_go_direct
            && self.expect == Expect::Absent
            && self.plan.is_none()
            && self.interrupted.is_none()
            && !remote.capabilities().stores_whole_files
            && let Some(data) = source.read_small(SMALL_DIRECT_UPLOAD).await?
        {
            let direct_sent = Arc::new(AtomicU64::new(0));
            self.direct_sent = Some(direct_sent.clone());
            self.creating_since = Some(SystemTime::now());
            let written = deadline(
                FINISH,
                text_later!("uploading"),
                remote.write_new_small(self.requested, &data, &direct_sent),
            )
            .await;
            if direct_sent.load(Ordering::Relaxed) > 0 {
                self.opened = true;
            }
            if let Some(metadata) = written? {
                self.sent = self.size;
                progress(Progress { transferred: self.size, total: Some(self.size) });
                return Ok(Sent::Stored(metadata));
            }
            self.direct_sent = None;
            self.creating_since = None;
        }
        let is_same = source.prepare().await?;
        let resuming = self.plan.is_some() && is_same;
        if !is_same {
            // Continuing with a different version would splice two files together.
            (self.size, self.sent) = (source.size(), 0);
            (self.staged, self.confirmed, self.left) = (None, None, None);
        }
        let plan = match &self.plan {
            Some(plan) => plan.clone(),
            None => {
                let plan =
                    deadline(FINISH, text_later!("preparing the upload"), self.prepare(remote))
                        .await?;
                self.plan.insert(plan).clone()
            }
        };
        // Only if that is where it goes this time.
        let left = self.left.take().filter(|(path, _)| *path == plan.destination);
        let resuming = resuming || (left.is_some() && is_same);
        if let Some((_, arrived)) = left {
            self.confirmed = Some(Arc::new(AtomicU64::new(arrived)));
        }
        let stores_whole = remote.capabilities().stores_whole_files;
        self.tail = remote.capabilities().unconfirmed_tail;
        let mut position = 0;
        if resuming && !stores_whole {
            let stored = match deadline(
                STEP,
                text_later!("checking progress"),
                remote.stat(&plan.destination),
            )
            .await
            {
                Ok(metadata) => metadata.size.unwrap_or(0),
                Err(error) if error.kind == ErrorKind::NotFound => 0,
                Err(error) => return Err(error),
            };
            position = match self.confirmed() {
                Some(confirmed) => stored.min(confirmed),
                None => stored.min(self.sent).saturating_sub(self.tail),
            };
        }
        if !stores_whole && plan.in_place() {
            self.leftover.session.overwrites();
        }
        let open = async {
            if stores_whole {
                remote.store(&plan.target, self.size, self.expect, &mut self.staged).await
            } else {
                remote
                    .write_resumable(&plan.destination, position, self.size, &mut self.staged)
                    .await
            }
        };
        let mut writer = match deadline(STEP, text_later!("opening the file"), open).await {
            // The server wants to know more about the first part than we do after a restart.
            Err(error)
                if position > 0
                    && self.staged.is_none()
                    && matches!(error.kind, ErrorKind::RemoteChanged | ErrorKind::Unsupported) =>
            {
                position = 0;
                let open =
                    remote.write_resumable(&plan.destination, 0, self.size, &mut self.staged);
                deadline(STEP, text_later!("opening the file"), open).await?
            }
            result => result?,
        };
        self.interrupted = None;
        self.opened = true;
        self.confirmed = writer.confirmed_counter();
        self.direct_sent = writer.direct_sent_counter();
        if stores_whole {
            position = self.confirmed().unwrap_or(0);
        }
        // A new writer may not report acknowledgements, even if the last one did. Its
        // unconfirmed tail must be measured from this attempt's writes alone.
        self.sent = position;
        source.open(position).await?;
        let kept = self.leftover.kept.clone();
        if let Some(kept) = &kept {
            let is_apart = !stores_whole && !plan.in_place();
            // Without a version it is of no use to anybody, but has to be removed.
            let version = source.version().unwrap_or_default();
            let what = is_apart.then(|| (plan.destination.clone(), plan.target.clone(), version));
            kept.begins(what, position.saturating_sub(self.tail));
            kept.confirms(self.confirmed.clone());
        }
        let total = Some(self.size);
        progress(Progress { transferred: position, total });

        if self.size.saturating_sub(position) <= CHUNK as u64 {
            let capacity = self.size.saturating_sub(position).clamp(1, CHUNK as u64) as usize;
            let mut buffer = vec![0; capacity];
            let mut stall = StallTimer::new(activity);
            loop {
                let read = source.read(&mut buffer, &mut stall).await?;
                if read == 0 {
                    break;
                }
                stall.poke();
                write_all(&mut *writer, &buffer[..read], &mut stall, &mut self.sent).await?;
                if let Some(kept) = &kept {
                    kept.moved(self.sent.saturating_sub(self.tail));
                }
                progress(Progress { transferred: self.sent, total });
            }
        } else {
            let (empty_tx, mut empty_rx) = buffer_pool(CHUNK, PIPELINE_BUFFERS);
            let (full_tx, mut full_rx) = mpsc::channel::<(Vec<u8>, usize)>(PIPELINE_BUFFERS);

            let mut interruption = None;
            let fill = async {
                let mut stall = StallTimer::new(activity);
                while let Some(mut buf) = empty_rx.recv().await {
                    let mut filled = 0;
                    let started = Instant::now();
                    let mut eof = false;
                    while filled < buf.len() {
                        let read = match source.read(&mut buf[filled..], &mut stall).await {
                            Err(error) if error.is_transient() => {
                                interruption = Some(error);
                                0
                            }
                            result => result?,
                        };
                        if read == 0 {
                            eof = true;
                            break;
                        }
                        filled += read;
                        if started.elapsed() >= FLUSH_INTERVAL {
                            break;
                        }
                    }
                    if filled > 0 && full_tx.send((buf, filled)).await.is_err() {
                        break;
                    }
                    if eof {
                        break;
                    }
                }
                drop(full_tx);
                Ok::<(), Error>(())
            };

            let tail = self.tail;
            let sent = &mut self.sent;
            let net_write = async {
                let mut stall = StallTimer::new(activity);
                while let Some((buf, len)) = full_rx.recv().await {
                    // Waiting for the source is not the fault of this server.
                    stall.poke();
                    write_all(&mut *writer, &buf[..len], &mut stall, sent).await?;
                    if let Some(kept) = &kept {
                        kept.moved(sent.saturating_sub(tail));
                    }
                    progress(Progress { transferred: *sent, total });
                    let _ = empty_tx.send(buf).await;
                }
                Ok::<(), Error>(())
            };

            tokio::try_join!(fill, net_write)?;
            if let Some(error) = interruption {
                // What has arrived already does not have to be sent again, once we hear that it has.
                let flush = async { writer.flush().await.map_err(|e| writer.explain(e)) };
                let _ = deadline(STALL, text_later!("uploading"), flush).await;
                return Err(error);
            }
        }
        if stores_whole {
            // Finishing puts it in place, so this is the last chance to notice.
            source.check().await?;
        }
        deadline(FINISH, text_later!("finishing the upload"), writer.finish()).await?;
        Ok(Sent::Everything)
    }

    /// Decides how to get the data in place without damaging what is there.
    async fn prepare(&mut self, remote: &mut dyn Remote) -> Result<Plan> {
        // Write through symlinks instead of replacing them with a file.
        let (target, original) = match remote.stat(self.requested).await {
            Ok(link) if link.kind == EntryKind::Symlink => {
                let target = remote.resolve(self.requested).await?;
                if target == *self.requested {
                    // The protocol cannot tell us where it leads.
                    self.expect.check(self.requested, Some(&link))?;
                    return Ok(Plan { destination: target.clone(), target, replaces: true });
                }
                let original = existing(remote.stat(&target).await)?;
                (target, original)
            }
            found => (self.requested.clone(), existing(found)?),
        };
        if original.as_ref().is_some_and(|o| o.kind == EntryKind::Directory) {
            return Err(Error::new(ErrorKind::InvalidInput, text!("{target} is a folder")));
        }
        self.expect.check(self.requested, original.as_ref())?;
        if remote.capabilities().stores_whole_files {
            let replaces = original.is_some();
            return Ok(Plan { destination: target.clone(), target, replaces });
        }

        // A server source may not have had a known version when its first part
        // was named. Reuse the recorded sibling only after prepare checked the version.
        let temporary = match &self.left {
            Some((path, _))
                if path.parent() == target.parent()
                    && path != &target
                    && path.file_name().is_some_and(crate::remote::is_upload_temporary) =>
            {
                path.clone()
            }
            _ => target.sibling(&self.temporary_name),
        };
        self.leftover.path = Some(temporary.clone());
        let plan = Plan {
            destination: temporary.clone(),
            target: target.clone(),
            replaces: original.is_some(),
        };
        let in_place = Plan { destination: target.clone(), target, replaces: true };

        let Some(original) = original else {
            return Ok(plan);
        };
        let is_left = match &self.left {
            Some((path, _)) if *path == temporary => {
                existing(remote.stat(&temporary).await)?.is_some_and(|f| f.kind == EntryKind::File)
            }
            _ => false,
        };
        // Create it empty first, so that a private file's contents are never readable by others.
        let created = match is_left {
            true => Ok(()),
            false => match remote.write(&temporary, 0).await {
                Ok(writer) => writer.finish().await,
                Err(error) => Err(error),
            },
        };
        match created {
            Ok(()) => {}
            // Allowed to change the file, but not to add one next to it.
            Err(error) if matches!(error.kind, ErrorKind::PermissionDenied | ErrorKind::Server) => {
                tracing::debug!(%error, "cannot create a temporary file, writing in place");
                return Ok(in_place);
            }
            Err(error) => return Err(error),
        }
        match dress(remote, &temporary, (&in_place.target, &original)).await {
            Ok(()) => Ok(plan),
            Err(error) if error.is_transient() => Err(error),
            Err(error) => {
                tracing::debug!(%error, "cannot reproduce the original's attributes, writing in place");
                match remote.remove_file(&temporary).await {
                    Ok(()) => self.leftover.path = None,
                    // Tried again at the end.
                    Err(error) => {
                        tracing::debug!(%temporary, %error, "cannot remove the temporary file yet");
                    }
                }
                Ok(in_place)
            }
        }
    }

    /// Compares the server's file with ours.
    async fn already_there(&self, session: &Session, source: &mut Source<'_>) -> Result<Stored> {
        let lease = source.connect(session).await?;
        let result = self.compare(lease, source).await;
        source.disconnect();
        result
    }

    async fn compare(&self, mut lease: Lease, source: &mut Source<'_>) -> Result<Stored> {
        let (path, stored) = deadline(STEP, text_later!("looking up the file"), async {
            let path = lease.resolve(self.requested).await?;
            let stored = lease.stat(&path).await?;
            Ok((path, stored))
        })
        .await?;
        // Only recover a partial file after an interrupted direct write where non-empty bytes from
        // this upload reached the server without an explicit refusal.
        let direct_sent =
            self.interrupted.as_ref().map_or(0, |interrupted| interrupted.direct_sent);
        // The connection or the app may also have ended after the file was made, and before anything was
        // in it. Nothing is lost if it is somebody else's after all.
        let may_be_empty = self.interrupted.as_ref().is_some_and(|interrupted| {
            interrupted.explains_empty(stored.modified, SystemTime::now())
        });
        let expected = match stored.size {
            // If the server does not say, then reading it will tell.
            None => self.size,
            Some(size) if size == self.size => size,
            Some(0) if may_be_empty => 0,
            Some(size) if size > 0 && size < self.size && size <= direct_sent => size,
            _ => {
                lease.release();
                return Ok(Stored::SomethingElse);
            }
        };
        if stored.kind == EntryKind::Directory {
            lease.release();
            return Ok(Stored::SomethingElse);
        }
        let mut reader =
            deadline(STEP, text_later!("opening the file"), lease.read(&path, 0)).await?;
        if !source.prepare().await? {
            return Ok(Stored::SomethingElse);
        }
        source.open(0).await?;
        let activity = Activity::default();
        let mut stall = StallTimer::new(&activity);
        let (mut theirs, mut ours) = (vec![0; CHUNK], vec![0; CHUNK]);
        let mut compared = 0;
        loop {
            let read = deadline(STALL, text_later!("comparing"), async {
                reader.read(&mut theirs).await.map_err(|e| reader.explain(e))
            })
            .await?;
            if read == 0 {
                break;
            }
            compared += read as u64;
            // Leaving early drops the lease, and with it a connection that is still sending.
            if compared > expected {
                return Ok(Stored::SomethingElse);
            }
            let mut filled = 0;
            while filled < read {
                match source.read(&mut ours[filled..read], &mut stall).await? {
                    0 => return Ok(Stored::SomethingElse),
                    more => filled += more,
                }
            }
            if theirs[..read] != ours[..read] {
                return Ok(Stored::SomethingElse);
            }
        }
        deadline(FINISH, text_later!("finishing the comparison"), reader.finish()).await?;
        lease.release();
        Ok(match compared == expected {
            true if expected == self.size => Stored::Everything(stored),
            true => Stored::Beginning(stored.fingerprint()),
            false => Stored::SomethingElse,
        })
    }

    async fn commit(&mut self, remote: &mut dyn Remote) -> Result<Sent> {
        let plan = self.plan.clone().expect("data was sent");
        let stored = match remote.stat(&plan.destination).await {
            Err(error) if error.kind == ErrorKind::NotFound && !plan.in_place() => {
                return Ok(Sent::Vanished(plan.target));
            }
            result => result?,
        };
        if stored.size.is_some_and(|size| size != self.size) {
            return Err(Error::new(
                ErrorKind::Server,
                text!(
                    "the server stored {stored} of {size} bytes of {target}",
                    stored = stored.size.unwrap_or_default(),
                    size = self.size,
                    target = plan.target
                ),
            ));
        }
        if plan.in_place() {
            return Ok(Sent::Stored(stored));
        }
        // Again, because a long upload leaves plenty of time for someone else to save.
        let mut current = existing(remote.stat(&plan.target).await)?;
        let backup = backup_of(&plan.destination, &plan.target);
        let mut is_aside = false;
        if current.is_none() && plan.replaces && self.interrupted.is_some() {
            // The connection may have dropped after the original was moved out of the way.
            current = existing(remote.stat(&backup).await)?;
            is_aside = current.is_some();
        }
        self.expect.check(self.requested, current.as_ref())?;
        self.leftover.replacing = plan.replaces.then(|| plan.target.clone());
        remote.rename(&plan.destination, &plan.target, plan.replaces && !is_aside).await?;
        if is_aside && let Err(error) = remote.remove_file(&backup).await {
            tracing::warn!(%backup, %error, "replaced the file but couldn't remove the backup");
        }
        self.leftover.replacing = None;
        remote.stat(&plan.target).await.map(Sent::Stored)
    }

    async fn clean_up(&mut self, session: &Session) {
        if let Some(temporary) = self.leftover.path.clone() {
            if let Some(target) = self.leftover.replacing.clone() {
                put_back(session, &temporary, &target).await;
            }
            remove_temporary(session, &temporary).await;
            self.leftover.path = None;
        }
    }
}

/// Adds to `sent` whenever the server takes some of `data`, so that it is right even if this fails or is
/// dropped half way through.
async fn write_all(
    writer: &mut dyn RemoteWriter,
    data: &[u8],
    stall: &mut StallTimer<'_>,
    sent: &mut u64,
) -> Result<()> {
    let mut rest = data;
    while !rest.is_empty() {
        let written = stall
            .run(text_later!("uploading"), async {
                writer.write(rest).await.map_err(|e| writer.explain(e))
            })
            .await?;
        if written == 0 {
            return Err(Error::lost(text!("the server stopped accepting data")));
        }
        rest = &rest[written..];
        *sent += written as u64;
    }
    Ok(())
}

fn existing(found: Result<Metadata>) -> Result<Option<Metadata>> {
    match found {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Gives the temporary file the original's permissions and owner. An error means it cannot.
async fn dress(
    remote: &mut dyn Remote,
    temporary: &RemotePath,
    (target, original): (&RemotePath, &Metadata),
) -> Result<()> {
    let current = remote.stat(temporary).await?;
    // Owner first: changing it clears the set-user-ID bits.
    match original.owner {
        Some(owner) if current.owner != Some(owner) => remote.set_owner(temporary, owner).await?,
        Some(_) => {}
        None => remote.check_same_owner(temporary, target).await?,
    }
    match original.mode {
        Some(mode) if current.mode != Some(mode) => remote.set_mode(temporary, mode).await,
        Some(_) => Ok(()),
        None => {
            Err(Error::new(ErrorKind::Unsupported, text!("the server does not report permissions")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::Fake;

    #[test]
    fn only_a_new_empty_file_can_be_ours() {
        let now = SystemTime::now();
        let since = now - Duration::from_secs(10);
        let lost = Interrupted {
            sent: 0,
            direct_sent: 0,
            is_from_before: false,
            created_since: Some(since),
        };
        let ago = |seconds| Some(now - Duration::from_secs(seconds));
        assert!(lost.explains_empty(ago(9), now));
        // Without fractions of a second.
        assert!(lost.explains_empty(ago(11), now));
        assert!(!lost.explains_empty(ago(60), now));
        assert!(!lost.explains_empty(Some(now + Duration::from_secs(60)), now));
        assert!(!lost.explains_empty(None, now));
        // The server has said that it is.
        assert!(Interrupted { direct_sent: 1, ..lost }.explains_empty(None, now));
        assert!(!Interrupted { created_since: None, ..lost }.explains_empty(ago(9), now));
        // A whole file was sent, which the server may have refused because of this one.
        let put = Interrupted { direct_sent: 1, created_since: None, ..lost };
        assert!(!put.explains_empty(ago(9), now));
    }

    /// Replaces a file on a server that cannot do so in one step. The connection drops once, after the
    /// `nth` renaming. If `is_final`, the next one is refused.
    async fn replace(nth: usize, is_final: bool) -> (Result<Metadata>, Vec<(String, String)>) {
        let mut renamed = 0;
        let fake = Fake::new(move |files, step| {
            let Some(paths) = step.strip_prefix("rename ") else { return Ok(()) };
            renamed += 1;
            if renamed == nth {
                return Err(Error::lost("cut off"));
            }
            if is_final && renamed == nth + 1 {
                let (from, to) = paths.split_once(' ').unwrap();
                let file = files.files.remove(to).unwrap();
                files.files.insert(from.into(), file);
                return Err(Error::new(ErrorKind::PermissionDenied, "refused"));
            }
            Ok(())
        });
        fake.state.lock().unwrap().put("/file", "old", 1000);
        let session = Session::new(fake.clone(), 2);
        let version = session.fingerprint(&"/file".into()).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("file");
        std::fs::write(&local, "new contents").unwrap();
        let expect = Expect::Unchanged(version);
        let result = upload(&session, &local, &"/file".into(), expect, |_| {}).await;
        let state = fake.state.lock().unwrap();
        let files = state.files.keys().map(|name| (name.clone(), state.text(name).unwrap()));
        (result, files.collect())
    }

    #[tokio::test]
    async fn replacing_in_two_steps_survives_a_dropped_connection() {
        // After moving the original out of the way, and after putting the new file in its place.
        for nth in [1, 2] {
            let (result, files) = replace(nth, false).await;
            result.unwrap();
            assert_eq!(files, [("/file".into(), "new contents".into())], "{nth}");
        }
    }

    #[tokio::test]
    async fn only_the_known_version_is_sent() {
        let fake = Fake::new(|_, _| Ok(()));
        fake.state.lock().unwrap().put("/file", "old", 1000);
        let session = Session::new(fake.clone(), 2);
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("file");
        std::fs::write(&local, "new contents").unwrap();
        let found = local.metadata().unwrap();
        let known = Fingerprint {
            size: Some(found.len()),
            modified: found.modified().ok(),
            modified_rounded: false,
            revision: None,
        };
        let send = async || {
            let (remote, expect) = ("/file".into(), Expect::Anything);
            upload_version(&session, &local, &known, &remote, expect, |_| {}).await
        };
        std::fs::write(&local, "newer contents").unwrap();
        assert_eq!(send().await.unwrap_err().kind, ErrorKind::LocalChanged);
        assert_eq!(fake.state.lock().unwrap().text("/file").unwrap(), "old");
        std::fs::write(&local, "new contents").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&local)
            .unwrap()
            .set_modified(known.modified.unwrap())
            .unwrap();
        send().await.unwrap();
        assert_eq!(fake.state.lock().unwrap().text("/file").unwrap(), "new contents");
    }

    #[tokio::test]
    async fn writing_in_place_does_not_leave_the_temporary_file_behind() {
        let mut is_first = true;
        let fake = Fake::new(move |files, step| {
            if step.starts_with("compare owners ") {
                return Err(Error::new(ErrorKind::PermissionDenied, "not the same"));
            }
            if let Some(path) = step.strip_prefix("remove ")
                && std::mem::take(&mut is_first)
            {
                files.put(path, "", 0);
                return Err(Error::new(ErrorKind::Server, "busy"));
            }
            Ok(())
        });
        fake.state.lock().unwrap().put("/file", "old", 1000);
        let session = Session::new(fake.clone(), 2);
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("file");
        std::fs::write(&local, "new contents").unwrap();
        upload(&session, &local, &"/file".into(), Expect::Anything, |_| {}).await.unwrap();
        let state = fake.state.lock().unwrap();
        assert_eq!(state.files.keys().collect::<Vec<_>>(), ["/file"]);
        assert_eq!(state.text("/file").unwrap(), "new contents");
    }

    #[tokio::test]
    async fn failing_to_replace_in_two_steps_puts_the_original_back() {
        let (result, files) = replace(1, true).await;
        assert_eq!(result.unwrap_err().kind, ErrorKind::PermissionDenied);
        assert_eq!(files, [("/file".into(), "old".into())]);
    }
}
