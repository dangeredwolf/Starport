use std::{
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::SeqCst},
    },
    time::Instant,
};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use starport_core::{
    CopyLedger, EntryKind, Error, ErrorKind, Existing, FileProgress, Journal, Ledger, Note,
    NoteKind, Origin, Problem, RemotePath, Result, Session, Tally, Totals, copy_entry,
    download_entry, download_file, is_temporary_name, move_entry, remove_entry, upload_tree,
};
use starport_text::text;
use tokio::sync::{Semaphore, SemaphorePermit, watch};
use tokio_util::sync::CancellationToken;

use crate::{
    Client, cancelled, caught, detach, lock,
    queue::{
        Queued, Roots,
        record::{ItemDetails, ItemRecord, state_from, state_text},
        store::Store,
    },
};

/// A client that can be replaced by another one for the same server. There is none after the app was
/// started, until something is to be done.
#[derive(Debug, Clone, Default)]
pub struct ClientLink(Arc<Mutex<Option<Arc<Client>>>>);

impl From<Arc<Client>> for ClientLink {
    fn from(client: Arc<Client>) -> Self {
        Self(Arc::new(Mutex::new(Some(client))))
    }
}

impl ClientLink {
    pub fn get(&self) -> Option<Arc<Client>> {
        lock(&self.0).clone()
    }

    pub(crate) fn set(&self, client: Arc<Client>) {
        *lock(&self.0) = Some(client);
    }

    fn client(&self) -> Result<Arc<Client>> {
        self.get().ok_or_else(|| Error::new(ErrorKind::Unreachable, text!("not connected")))
    }
}

#[derive(Debug, Clone)]
pub enum Work {
    Download {
        remote: RemotePath,
        kind: EntryKind,
        local: PathBuf,
        existing: Existing,
    },
    /// Into `folder`, under the name it has.
    Upload {
        local: PathBuf,
        folder: RemotePath,
        existing: Existing,
    },
    /// From another server into `folder`, under the name it has.
    Copy {
        from: ClientLink,
        path: RemotePath,
        kind: EntryKind,
        folder: RemotePath,
        existing: Existing,
        /// Deletes the original once everything has arrived.
        is_move: bool,
    },
    Delete {
        path: RemotePath,
        kind: EntryKind,
    },
    /// A single file that somebody is waiting for, replacing `local`.
    Fetch {
        remote: RemotePath,
        local: PathBuf,
    },
}

/// Something to do, along with what is done already, so that running it again continues with what is
/// missing.
pub struct Attempt {
    work: Work,
    record: Record,
    /// Whether an earlier one had begun.
    is_again: bool,
}

/// What is done already, in the way that each kind of work keeps track of it.
enum Record {
    Download(Ledger<PathBuf>),
    Upload(Ledger<RemotePath>),
    Copy(CopyLedger),
    /// Starts over every time.
    Simple(Tally),
}

/// What there is to show for an [`Attempt`].
#[derive(Debug, Default)]
pub struct Finished {
    /// Where a download ended up.
    pub saved: Option<PathBuf>,
    /// Where an upload or a copy ended up.
    pub stored: Option<RemotePath>,
    pub problems: Vec<Problem>,
}

impl Attempt {
    /// One that goes on after the app has ended. `notes` is what was written down by an earlier one.
    pub(crate) fn kept(work: Work, journal: Arc<dyn Journal>, seed: u64, notes: Vec<Note>) -> Self {
        let base = work.base();
        let is_again = notes.iter().any(|note| note.kind == NoteKind::Begun);
        let record = match &work {
            Work::Download { .. } => Record::Download(Ledger::kept(journal, seed, &base, notes)),
            Work::Upload { .. } => Record::Upload(Ledger::kept(journal, seed, &base, notes)),
            Work::Copy { .. } => Record::Copy(CopyLedger::kept(journal, seed, notes)),
            Work::Delete { .. } | Work::Fetch { .. } => Record::Simple(Tally::default()),
        };
        Self { work, record, is_again }
    }

    pub fn new(work: Work) -> Self {
        let record = match &work {
            Work::Download { .. } => Record::Download(Ledger::default()),
            Work::Upload { .. } => Record::Upload(Ledger::default()),
            Work::Copy { .. } => Record::Copy(CopyLedger::default()),
            Work::Delete { .. } | Work::Fetch { .. } => Record::Simple(Tally::default()),
        };
        Self { work, record, is_again: false }
    }

    /// There is no need to [`note`](Client::note) the outcome. For a copy, `client` is where it goes.
    pub async fn run(&self, client: &Client) -> Result<Finished> {
        if let Work::Copy { from, .. } = &self.work {
            from.client()?.connect().await?;
            client.connect().await?;
            // From here on, it would not be clear whose fault it is.
            return self.carry_out(client.session()).await;
        }
        client.note(self.carry_out(client.session()).await)
    }

    async fn carry_out(&self, session: &Session) -> Result<Finished> {
        Ok(match (&self.work, &self.record) {
            (Work::Download { remote, kind, local, existing }, Record::Download(ledger)) => {
                let (saved, problems) =
                    download_entry(session, remote, *kind, local, *existing, ledger).await?;
                Finished { saved: Some(saved), problems, ..Finished::default() }
            }
            (Work::Upload { local, folder, existing }, Record::Upload(ledger)) => {
                let (stored, problems) =
                    upload_tree(session, local, folder, *existing, ledger).await?;
                Finished { stored: Some(stored), problems, ..Finished::default() }
            }
            (Work::Copy { from, path, kind, folder, existing, is_move }, Record::Copy(ledger)) => {
                let from = from.client()?;
                let origin = Origin { session: from.session(), path, kind: *kind };
                let (stored, problems) = match is_move {
                    true => move_entry(origin, session, folder, *existing, ledger).await?,
                    false => copy_entry(origin, session, folder, *existing, ledger).await?,
                };
                Finished { stored: Some(stored), problems, ..Finished::default() }
            }
            (Work::Delete { path, kind }, Record::Simple(tally)) => {
                let problems = remove_entry(session, path, *kind, tally).await?;
                Finished { problems, ..Finished::default() }
            }
            (Work::Fetch { remote, local }, Record::Simple(tally)) => {
                download_file(session, remote, local, None, tally).await?;
                Finished::default()
            }
            _ => unreachable!("the record is made for the work"),
        })
    }

    /// Whether there is something else now than what the user has agreed to replace. In folders, that is a
    /// problem of single files.
    fn is_outdated(&self, is_folder: bool) -> bool {
        self.is_again && !is_folder && self.work.existing() == Some(Existing::Replace)
    }

    fn tally(&self) -> &Tally {
        match &self.record {
            Record::Download(ledger) => &ledger.tally,
            Record::Upload(ledger) => &ledger.tally,
            Record::Copy(ledger) => ledger.tally(),
            Record::Simple(tally) => tally,
        }
    }

    /// Cheap enough to call many times per second.
    pub fn totals(&self) -> Totals {
        self.tally().totals()
    }
}

impl Work {
    /// What paths on this computer are relative to.
    pub(crate) fn base(&self) -> PathBuf {
        match self {
            Self::Download { local, .. } => local.parent().unwrap_or(local).into(),
            _ => PathBuf::new(),
        }
    }

    pub(crate) fn existing(&self) -> Option<Existing> {
        match self {
            Self::Download { existing, .. }
            | Self::Upload { existing, .. }
            | Self::Copy { existing, .. } => Some(*existing),
            Self::Delete { .. } | Self::Fetch { .. } => None,
        }
    }

    fn with(&self, answer: Existing) -> Self {
        let mut work = self.clone();
        if let Self::Download { existing, .. }
        | Self::Upload { existing, .. }
        | Self::Copy { existing, .. } = &mut work
        {
            *existing = answer;
        }
        work
    }

    /// Doing it twice may destroy something that was not there the first time.
    fn is_destructive(&self) -> bool {
        matches!(self, Self::Delete { .. } | Self::Copy { is_move: true, .. })
            || self.existing() == Some(Existing::Replace)
    }

    /// Whether going on with it takes somebody to agree. A single file only ever replaces the version that
    /// was there when it was begun, but there is no such promise for all that may be in a folder.
    pub(crate) fn needs_consent(&self, is_folder: bool) -> bool {
        match self {
            Self::Delete { .. } | Self::Copy { is_move: true, .. } => true,
            _ => is_folder && self.existing() == Some(Existing::Replace),
        }
    }
}

#[derive(Debug, Clone)]
pub enum State {
    /// Nothing has happened yet, or it will go on by itself.
    Waiting,
    Running,
    /// `saved` is where a download ended up.
    Done {
        saved: Option<PathBuf>,
        problems: Arc<Vec<Problem>>,
    },
    /// The user did not want to replace something.
    Skipped,
    Cancelled,
    /// By the system, so this can go on later.
    Interrupted,
    Failed(Error),
}

impl State {
    fn is_open(&self) -> bool {
        matches!(self, Self::Waiting | Self::Running)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Resolution {
    /// Folders are merged.
    Replace,
    KeepBoth,
    /// Goes on with everything else.
    Skip,
    /// Ends the whole transfer.
    Stop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConflictAnswer {
    pub resolution: Resolution,
    /// The same goes for everything else in this transfer that exists.
    pub for_all: bool,
}

/// Asks the user. Dropped when there is nothing to answer any more.
#[async_trait]
pub trait Conflicts: Send + Sync + 'static {
    /// `item` counts from 0, in the order in which they were added.
    async fn resolve(&self, item: usize) -> ConflictAnswer;
}

pub struct Item {
    pub name: String,
    pub is_folder: bool,
    index: usize,
    work: Mutex<Work>,
    /// `None` until it is needed, for one that is kept.
    attempt: Mutex<Option<Arc<Attempt>>>,
    /// How far it was when it was last seen, until there is an attempt.
    last: Mutex<Totals>,
    state: watch::Sender<State>,
    cancellation: Mutex<CancellationToken>,
    is_suspending: AtomicBool,
    /// Waiting for the user to say what to do about something that exists.
    is_asking: AtomicBool,
    /// So that it is never at work twice.
    is_started: AtomicBool,
    kept: Option<KeptItem>,
    inherited: Mutex<Option<Inherited>>,
    /// Whether the transfer that this is part of is over. Until then, it may go on by itself.
    is_over: Option<watch::Receiver<bool>>,
}

/// What it takes to go on with an item after the app has ended.
pub(crate) struct KeptItem {
    store: Arc<Store>,
    transfer: i64,
    roots: Arc<Roots>,
    seed: AtomicU64,
    has_begun: AtomicBool,
    /// It was cancelled, and what there was then is still to be removed.
    is_restarted: AtomicBool,
    journal: Arc<ItemJournal>,
}

impl KeptItem {
    pub(crate) fn new(
        store: Arc<Store>,
        transfer: i64,
        roots: Arc<Roots>,
        id: i64,
        seed: u64,
        has_begun: bool,
    ) -> Self {
        let journal = ItemJournal { store: store.clone(), id, is_cancelled: false.into() };
        let has_begun = has_begun.into();
        Self {
            store,
            transfer,
            roots,
            seed: seed.into(),
            has_begun,
            is_restarted: false.into(),
            journal: Arc::new(journal),
        }
    }

    fn seed(&self) -> u64 {
        self.seed.load(SeqCst)
    }

    /// What was cancelled may be removed at any time from here on, so nothing else may have the same names.
    fn restart(&self, seed: u64) {
        self.seed.store(seed, SeqCst);
        self.is_restarted.store(true, SeqCst);
    }
}

/// What another item has written down, for one that takes it over.
struct Inherited {
    journal: Arc<ItemJournal>,
    seed: u64,
    notes: Pin<Box<dyn Future<Output = Vec<Note>> + Send>>,
}

#[derive(Debug)]
struct ItemJournal {
    store: Arc<Store>,
    id: i64,
    is_cancelled: AtomicBool,
}

#[async_trait]
impl Journal for ItemJournal {
    fn note(&self, note: Note) {
        self.store.note(self.id, note);
    }

    fn will_go_on(&self) -> bool {
        !self.is_cancelled.load(SeqCst)
    }

    async fn written(&self) {
        self.store.flush().await;
    }
}

/// Which files of an item are done, which are on their way, and which did not work out.
#[derive(Debug, Default)]
pub struct Files {
    pub current: Vec<FileProgress>,
    pub problems: Vec<Problem>,
    /// Some of them, sorted.
    pub done: Vec<String>,
}

impl Item {
    /// Its place in the transfer it was added to, which never changes. Counts from 0.
    pub fn index(&self) -> usize {
        self.index
    }

    pub fn state(&self) -> State {
        self.state.borrow().clone()
    }

    fn work(&self) -> Work {
        lock(&self.work).clone()
    }

    /// Reads what an earlier attempt has written down, if it is kept.
    async fn attempt(&self) -> Arc<Attempt> {
        if let Some(attempt) = &*lock(&self.attempt) {
            return attempt.clone();
        }
        let work = self.work();
        let inherited = lock(&self.inherited).take();
        let attempt = Arc::new(match &self.kept {
            _ if inherited.is_some() => {
                let Inherited { journal, seed, notes } = inherited.expect("checked just now");
                Attempt::kept(work, journal, seed, notes.await)
            }
            Some(kept) => {
                let notes = kept.store.notes(kept.journal.id).await;
                Attempt::kept(work, kept.journal.clone(), kept.seed(), notes)
            }
            None => Attempt::new(work),
        });
        // Until it is counted again.
        attempt.tally().resume_from(&lock(&self.last));
        lock(&self.attempt).get_or_insert(attempt).clone()
    }

    /// Starts over with it, as the user has decided what to do about what is there.
    fn decide(&self, existing: Existing) {
        let work = self.work().with(existing);
        *lock(&self.work) = work.clone();
        let mut attempt = lock(&self.attempt);
        *attempt = Some(Arc::new(match &self.kept {
            Some(kept) => {
                kept.store.forget_notes(kept.journal.id);
                Attempt::kept(work, kept.journal.clone(), kept.seed(), Vec::new())
            }
            None => Attempt::new(work),
        }));
        drop(attempt);
        self.save();
    }

    pub fn totals(&self) -> Totals {
        lock(&self.attempt).as_ref().map_or(*lock(&self.last), |attempt| attempt.totals())
    }

    fn save(&self) {
        let Some(kept) = &self.kept else { return };
        let state = match self.state() {
            // It is about to be, and must not come back if the app ends first.
            State::Waiting | State::Running | State::Interrupted if !kept.journal.will_go_on() => {
                State::Cancelled
            }
            state => state,
        };
        let details =
            ItemDetails::new(&self.name, self.is_folder, kept.seed(), &self.work(), &kept.roots);
        let Some(work) = details.and_then(|details| serde_json::to_string(&details).ok()) else {
            return;
        };
        kept.store.save_item(ItemRecord {
            id: kept.journal.id,
            transfer: kept.transfer,
            number: self.index as i64,
            work,
            has_begun: kept.has_begun.load(SeqCst),
            state: state_text(&state, &self.totals(), &kept.roots),
        });
    }

    fn set(&self, state: State) {
        self.state.send_replace(state);
        self.save();
    }

    /// Whether it was at work when somebody stopped it, or the app ended.
    pub(crate) fn needs_consent(&self) -> bool {
        let is_waiting = self.is(|state| matches!(state, State::Waiting));
        let has_begun = match &self.kept {
            Some(kept) => kept.has_begun.load(SeqCst),
            None => !is_waiting,
        };
        has_begun
            && (is_waiting || self.was_interrupted())
            && self.work().needs_consent(self.is_folder)
    }

    pub(crate) fn kept_id(&self) -> Option<i64> {
        self.kept.as_ref().map(|kept| kept.journal.id)
    }

    pub(crate) fn base(&self) -> PathBuf {
        lock(&self.work).base()
    }

    /// What is going on in a folder. Of the files that are done, up to `most`, without the first `skip`.
    pub async fn files(&self, skip: usize, most: usize) -> Files {
        let attempt = lock(&self.attempt).clone();
        let done = match (&attempt, &self.kept) {
            // What is not in memory is not needed there for this.
            (_, Some(kept)) => kept.store.files(kept.journal.id, skip, most).await,
            (Some(attempt), None) => match &attempt.record {
                Record::Download(ledger) => ledger.finished_files(skip, most),
                Record::Upload(ledger) => ledger.finished_files(skip, most),
                Record::Copy(ledger) => ledger.finished_files(skip, most),
                Record::Simple(_) => Vec::new(),
            },
            (None, None) => Vec::new(),
        };
        // They are where they came from. What matters is where they are in the folder.
        let top = match &*lock(&self.work) {
            Work::Download { remote: path, .. } | Work::Copy { path, .. } => {
                path.as_bytes().to_vec()
            }
            _ => Vec::new(),
        };
        let shown = |path: Vec<u8>| {
            let rest = path.strip_prefix(&top[..]).unwrap_or(&path);
            let rest = rest.strip_prefix(b"/").unwrap_or(rest);
            String::from_utf8_lossy(rest).into_owned()
        };
        let problems = match self.state() {
            State::Done { problems, .. } => problems.to_vec(),
            _ => attempt.as_ref().map(|a| a.tally().problems()).unwrap_or_default(),
        };
        Files {
            current: match self.is_running() {
                true => attempt.map(|attempt| attempt.tally().current()).unwrap_or_default(),
                false => Vec::new(),
            },
            problems,
            done: done.into_iter().map(shown).filter(|path| !path.is_empty()).collect(),
        }
    }

    fn is(&self, matches: impl Fn(&State) -> bool) -> bool {
        matches(&self.state.borrow())
    }

    fn is_running(&self) -> bool {
        self.is(|state| matches!(state, State::Running))
    }

    pub fn was_skipped(&self) -> bool {
        self.is(|state| matches!(state, State::Skipped))
    }

    /// The folder on the server that this changes.
    pub fn changes(&self) -> Option<RemotePath> {
        match &*lock(&self.work) {
            Work::Upload { folder, .. } | Work::Copy { folder, .. } => Some(folder.clone()),
            Work::Delete { path, .. } => Some(path.parent()),
            Work::Download { .. } | Work::Fetch { .. } => None,
        }
    }

    /// Whether the server did not permit this, or some of what is in a folder.
    pub fn was_denied(&self) -> bool {
        let is_denial = |error: &Error| error.kind == ErrorKind::PermissionDenied;
        self.is(|state| match state {
            State::Failed(error) => is_denial(error),
            State::Done { problems, .. } => {
                problems.iter().any(|problem| is_denial(&problem.error))
            }
            _ => false,
        })
    }

    /// Retrying the denied items can replace the original transfer only if it leaves
    /// no other problems behind, including within a partially downloaded folder.
    fn has_only_permission_errors(&self) -> bool {
        self.is(|state| match state {
            State::Failed(error) => error.kind == ErrorKind::PermissionDenied,
            State::Done { problems, .. } => {
                problems.iter().all(|p| p.error.kind == ErrorKind::PermissionDenied)
            }
            _ => false,
        })
    }

    /// The folder on another server that this moves something out of.
    pub fn empties(&self) -> Option<(Arc<Client>, RemotePath)> {
        match &*lock(&self.work) {
            Work::Copy { from, path, is_move: true, .. } => Some((from.get()?, path.parent())),
            _ => None,
        }
    }

    /// What this deletes, or moves away from another server.
    pub fn removes(&self) -> Option<RemotePath> {
        match &*lock(&self.work) {
            Work::Delete { path, .. } | Work::Copy { path, is_move: true, .. } => {
                Some(path.clone())
            }
            _ => None,
        }
    }

    fn is_worth_retrying(&self) -> bool {
        self.is(|state| match state {
            State::Failed(_) | State::Cancelled | State::Interrupted => true,
            // What was left out on purpose will be left out again.
            State::Done { problems, .. } => {
                problems.iter().any(|problem| problem.error.kind != ErrorKind::Unsupported)
            }
            State::Waiting | State::Running | State::Skipped => false,
        })
    }

    /// It did not work for reasons that tend to go away by themselves.
    fn was_interrupted(&self) -> bool {
        self.is(|state| match state {
            State::Interrupted => true,
            State::Failed(error) => error.is_transient(),
            State::Done { problems, .. } => problems.iter().any(|p| p.error.is_transient()),
            _ => false,
        })
    }

    pub fn cancel(&self) {
        let cancellation = lock(&self.cancellation);
        self.is_suspending.store(false, SeqCst);
        if let Some(kept) = &self.kept
            && self.is(|state| !matches!(state, State::Done { .. } | State::Skipped))
        {
            kept.journal.is_cancelled.store(true, SeqCst);
            // Before anything else, so that it does not come back whatever happens next.
            let id = kept.journal.id;
            let state = state_text(&State::Cancelled, &self.totals(), &kept.roots);
            kept.store.save_state(id, state);
        }
        cancellation.cancel();
        if !self.is_running() {
            self.state.send_if_modified(|state| {
                let is_open =
                    matches!(state, State::Waiting | State::Interrupted | State::Failed(_));
                if is_open {
                    *state = State::Cancelled;
                }
                is_open
            });
        }
    }

    fn suspend(&self) {
        let cancellation = lock(&self.cancellation);
        // Some may still wait for their turn.
        if self.is_started.load(SeqCst) && !cancellation.is_cancelled() {
            self.is_suspending.store(true, SeqCst);
            cancellation.cancel();
        }
    }

    fn stopped(&self) -> State {
        if self.is_suspending.load(SeqCst) { State::Interrupted } else { State::Cancelled }
    }

    /// Waits for it to be over, one way or another.
    pub async fn ended(&self) -> State {
        let mut state = self.state.subscribe();
        let mut is_over = self.is_over.clone();
        loop {
            let now = match state.wait_for(|state| !state.is_open()).await {
                Ok(state) => state.clone(),
                Err(_) => return State::Cancelled,
            };
            state.mark_unchanged();
            let Some(is_over) = &mut is_over else { return now };
            if matches!(now, State::Done { .. } | State::Skipped | State::Cancelled) {
                return now;
            }
            // Otherwise it may go on later.
            tokio::select! {
                over = is_over.wait_for(|is_over| *is_over) => {
                    if over.is_err() || !self.is(State::is_open) {
                        return self.state();
                    }
                }
                changed = state.changed() => {
                    if changed.is_err() {
                        return now;
                    }
                }
            }
        }
    }

    /// Waits for it to be over. Returns where it was saved, for a download.
    pub async fn end(&self) -> Result<Option<PathBuf>> {
        match self.ended().await {
            State::Done { saved, .. } => Ok(saved),
            State::Failed(error) => Err(error),
            _ => Err(cancelled()),
        }
    }
}

type OnEnd = Box<dyn Fn(&Arc<Item>, bool) + Send + Sync>;

/// Things copied or deleted by one action of the user, such as dropping five files. If they come from
/// another server, `client` is where they go.
pub struct Transfer {
    client: ClientLink,
    items: Mutex<Vec<Arc<Item>>>,
    running: AtomicUsize,
    meter: Mutex<Meter>,
    conflicts: Arc<dyn Conflicts>,
    /// Several items may run into something that exists at once, but the user gets to answer one after
    /// another. Set once they have answered for all.
    answer: tokio::sync::Mutex<Option<Resolution>>,
    /// Whether they did so since it was last begun. Otherwise, it was not about what has changed since.
    is_answer_new: AtomicBool,
    automatic_retries: AtomicU32,
    /// Told about every item that ends, and whether it was the last.
    on_end: OnEnd,
    /// If it is in the [`Queue`](crate::Queue).
    pub(crate) queued: Option<Queued>,
    /// How many items go on at once. Each has connections of its own, but there can be thousands of them.
    window: Semaphore,
}

const ITEMS_AT_ONCE: usize = 64;

#[derive(Default)]
struct Meter {
    last: Option<(Instant, u64)>,
    /// In bytes per second, smoothed.
    speed: Option<f64>,
}

/// How far along something is, in whole numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub totals: Totals,
    /// In bytes per second. Missing until there is something to go by.
    pub speed: Option<u64>,
    /// Only if it is worth mentioning.
    pub seconds_left: Option<u64>,
    /// From 0 to 1000. Missing while there is no telling yet.
    pub permille: Option<u32>,
}

/// A connection that keeps breaking off will not get better by trying forever.
const AUTOMATIC_RETRIES: u32 = 10;

impl Transfer {
    pub fn new(
        client: Arc<Client>,
        conflicts: Arc<dyn Conflicts>,
        on_end: impl Fn(&Arc<Item>, bool) + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self::make(client.into(), conflicts, Box::new(on_end), None))
    }

    /// One that is in a queue.
    pub(crate) fn queued_as(
        client: ClientLink,
        queued: Queued,
        answer: Option<Resolution>,
        around: impl FnOnce(&Weak<Self>) -> (Arc<dyn Conflicts>, OnEnd),
    ) -> Arc<Self> {
        Arc::new_cyclic(|me| {
            let (conflicts, on_end) = around(me);
            let answer = tokio::sync::Mutex::new(answer);
            Self { answer, ..Self::make(client, conflicts, on_end, Some(queued)) }
        })
    }

    fn make(
        client: ClientLink,
        conflicts: Arc<dyn Conflicts>,
        on_end: OnEnd,
        queued: Option<Queued>,
    ) -> Self {
        Self {
            client,
            items: Mutex::default(),
            running: AtomicUsize::new(0),
            meter: Mutex::default(),
            conflicts,
            answer: tokio::sync::Mutex::default(),
            is_answer_new: AtomicBool::new(false),
            automatic_retries: AtomicU32::new(0),
            on_end,
            queued,
            window: Semaphore::new(ITEMS_AT_ONCE),
        }
    }

    /// Starts right away, unless this is in a queue. There it is written down first, and starts when it is
    /// its turn.
    pub fn add(self: &Arc<Self>, name: String, is_folder: bool, work: Work) -> Arc<Item> {
        let kept = self.queued.as_ref().map(|queued| {
            let id = queued.new_id();
            queued.keep(id as i64, id, false)
        });
        // Only what can be kept, see `ItemDetails::new`.
        let kept = kept.filter(|_| work.existing().is_some());
        self.begin(name, is_folder, work, (None, None), kept)
    }

    /// Goes on with something of another transfer that has ended, over the connection of this one. What
    /// was done or answered there stays that way.
    pub fn take_over(self: &Arc<Self>, item: &Item) -> Arc<Item> {
        let attempt = lock(&item.attempt).clone();
        let inherited = item.kept.as_ref().filter(|_| attempt.is_none()).map(|kept| {
            // Right away, as the other one may be removed next.
            let notes = Box::pin(kept.store.notes(kept.journal.id));
            Inherited { journal: kept.journal.clone(), seed: kept.seed(), notes }
        });
        self.begin(item.name.clone(), item.is_folder, item.work(), (attempt, inherited), None)
    }

    fn begin(
        self: &Arc<Self>,
        name: String,
        is_folder: bool,
        work: Work,
        (attempt, inherited): (Option<Arc<Attempt>>, Option<Inherited>),
        kept: Option<KeptItem>,
    ) -> Arc<Item> {
        let state = if self.queued.is_some() { State::Waiting } else { State::Running };
        let item = self.insert(name, is_folder, work, attempt, kept, (state, Totals::default()));
        *lock(&item.inherited) = inherited;
        item.save();
        match &self.queued {
            // Whoever adds many things at once does not have to wait for the last of them.
            Some(queued) => queued.added(self, &item),
            None => self.start(item.clone()),
        }
        item
    }

    fn insert(
        &self,
        name: String,
        is_folder: bool,
        work: Work,
        attempt: Option<Arc<Attempt>>,
        kept: Option<KeptItem>,
        (state, last): (State, Totals),
    ) -> Arc<Item> {
        let mut items = lock(&self.items);
        let item = Arc::new(Item {
            name,
            is_folder,
            index: items.len(),
            work: Mutex::new(work),
            attempt: Mutex::new(attempt),
            last: Mutex::new(last),
            state: watch::channel(state).0,
            cancellation: Mutex::default(),
            is_suspending: AtomicBool::new(false),
            is_asking: AtomicBool::new(false),
            is_started: AtomicBool::new(false),
            kept,
            inherited: Mutex::default(),
            is_over: self.queued.as_ref().map(|queued| queued.is_over()),
        });
        items.push(item.clone());
        item
    }

    /// Puts back what an earlier Starport has written down. `false` if there is no making sense of it.
    pub(crate) fn restore(&self, record: &ItemRecord, source: &ClientLink) -> bool {
        let Some(queued) = &self.queued else { return false };
        let roots = queued.roots();
        let Ok(details) = serde_json::from_str::<ItemDetails>(&record.work) else { return false };
        let Some(state) = state_from(&record.state, record.has_begun, roots) else { return false };
        let kept = queued.keep(record.id, details.seed, record.has_begun);
        let work = details.work(roots, source);
        self.insert(details.name, details.is_folder, work, None, Some(kept), state);
        true
    }

    pub(crate) fn start(self: &Arc<Self>, item: Arc<Item>) {
        if item.is_started.swap(true, SeqCst) {
            return;
        }
        let cancellation = {
            let mut current = lock(&item.cancellation);
            // Somebody may have been faster.
            if let Some(queued) = &self.queued
                && (!queued.may_start() || !item.is(|state| matches!(state, State::Waiting)))
            {
                item.is_started.store(false, SeqCst);
                return;
            }
            *current = CancellationToken::new();
            item.is_suspending.store(false, SeqCst);
            current.clone()
        };
        self.running.fetch_add(1, SeqCst);
        if self.queued.is_none() {
            item.state.send_replace(State::Running);
        }
        let transfer = self.clone();
        detach(async move {
            // Whatever happens, somebody waits for this to be over.
            let work =
                async { caught(transfer.perform(&item)).await.unwrap_or_else(State::Failed) };
            let state = match cancellation.run_until_cancelled(work).await {
                Some(State::Failed(_) | State::Cancelled) | None if cancellation.is_cancelled() => {
                    item.stopped()
                }
                Some(state) => state,
                None => item.stopped(),
            };
            item.is_asking.store(false, SeqCst);
            transfer.forget_contents(&item, &state);
            // There may be thousands of files in there, and only few come back to this.
            let last = item.totals();
            *lock(&item.last) = last;
            if item.kept.is_some() {
                *lock(&item.attempt) = None;
            }
            item.is_started.store(false, SeqCst);
            let is_over = if let Some(queued) = &transfer.queued {
                item.set(state);
                transfer.running.fetch_sub(1, SeqCst) == 1 && queued.settle(&transfer, None)
            } else {
                // An ended() waiter can retry immediately. Count this attempt out before
                // exposing its final state, while holding the state lock.
                let mut was_last = false;
                item.state.send_modify(|current| {
                    *current = state;
                    was_last = transfer.running.fetch_sub(1, SeqCst) == 1;
                });
                was_last
            };
            (transfer.on_end)(&item, is_over);
        });
    }

    async fn perform(&self, item: &Item) -> State {
        if let Some(queued) = &self.queued {
            let permit = self.window.acquire().await;
            item.state.send_replace(State::Running);
            if let Some(kept) = &item.kept {
                kept.has_begun.store(true, SeqCst);
                item.save();
                kept.store.flush().await;
            }
            return queued.without_asking(self.carry_out(item, permit.ok())).await;
        }
        self.carry_out(item, None).await
    }

    /// What is known about folders on the server may not be true any more.
    fn forget_contents(&self, item: &Item, state: &State) {
        let Some(client) = self.client.get() else { return };
        match &item.work() {
            Work::Upload { folder, .. } => {
                client.changed(folder);
                if item.is_folder {
                    client.gone(&folder.join(&item.name));
                }
            }
            Work::Copy { from, path, folder, is_move, .. } => {
                client.changed(folder);
                if item.is_folder {
                    client.gone(&folder.join(path.file_name().unwrap_or_default()));
                }
                if *is_move && let Some(from) = from.get() {
                    from.changed(&path.parent());
                    if matches!(state, State::Done { .. }) {
                        from.gone(path);
                    }
                }
            }
            Work::Delete { path, .. } => {
                client.changed(&path.parent());
                if matches!(state, State::Done { .. }) {
                    client.gone(path);
                }
            }
            Work::Download { .. } | Work::Fetch { .. } => {}
        }
    }

    /// `permit` is what lets this go on along with others.
    async fn carry_out(&self, item: &Item, mut permit: Option<SemaphorePermit<'_>>) -> State {
        loop {
            if self.queued.is_some() && permit.is_none() {
                let Ok(acquired) = self.window.acquire().await else {
                    return State::Cancelled;
                };
                permit = Some(acquired);
            }
            let attempt = item.attempt().await;
            let result = match self.client.client() {
                Ok(client) => attempt.run(&client).await,
                Err(error) => Err(error),
            };
            match result {
                Ok(Finished { saved, problems, .. }) => {
                    return State::Done { saved, problems: problems.into() };
                }
                Err(error)
                    if error.kind == ErrorKind::AlreadyExists
                        && (attempt.work.existing() == Some(Existing::Fail)
                            || attempt.is_outdated(item.is_folder)) =>
                {
                    // Meanwhile, others can go on.
                    drop(permit.take());
                    item.is_asking.store(true, SeqCst);
                    if let Some(queued) = &self.queued {
                        queued.changed();
                    }
                    let resolution =
                        self.resolve(item.index, attempt.is_outdated(item.is_folder)).await;
                    item.is_asking.store(false, SeqCst);
                    if let Some(queued) = &self.queued {
                        queued.changed();
                    }
                    let existing = match resolution {
                        Resolution::Replace => Existing::Replace,
                        Resolution::KeepBoth => Existing::KeepBoth,
                        Resolution::Skip => return State::Skipped,
                        Resolution::Stop => {
                            self.cancel_items();
                            return State::Cancelled;
                        }
                    };
                    item.decide(existing);
                }
                Err(error) if error.kind == ErrorKind::Cancelled => return State::Cancelled,
                Err(error) => return State::Failed(error),
            }
        }
    }

    async fn resolve(&self, index: usize, is_outdated: bool) -> Resolution {
        let mut answer = self.answer.lock().await;
        if let Some(answer) = *answer
            && (!is_outdated || self.is_answer_new.load(SeqCst))
        {
            return answer;
        }
        let ConflictAnswer { resolution, for_all } = self.conflicts.resolve(index).await;
        // Whoever tries again after stopping wants to be asked again.
        if for_all && resolution != Resolution::Stop {
            *answer = Some(resolution);
            self.is_answer_new.store(true, SeqCst);
            if let Some(queued) = &self.queued {
                queued.answered(resolution);
            }
        }
        resolution
    }

    // State

    pub fn items(&self) -> Vec<Arc<Item>> {
        lock(&self.items).clone()
    }

    pub fn item(&self, index: usize) -> Option<Arc<Item>> {
        lock(&self.items).get(index).cloned()
    }

    fn any(&self, matches: impl Fn(&State) -> bool) -> bool {
        lock(&self.items).iter().any(|item| item.is(&matches))
    }

    pub(crate) fn client_link(&self) -> &ClientLink {
        &self.client
    }

    pub(crate) fn has_items(&self) -> bool {
        !lock(&self.items).is_empty()
    }

    pub(crate) fn has_waiting(&self) -> bool {
        self.any(|state| matches!(state, State::Waiting))
    }

    /// What has kept something from being done that may work later.
    pub(crate) fn last_trouble(&self) -> Option<Error> {
        lock(&self.items).iter().find_map(|item| match item.state() {
            State::Failed(error) if error.is_transient() => Some(error),
            State::Done { problems, .. } => {
                problems.iter().map(|problem| &problem.error).find(|e| e.is_transient()).cloned()
            }
            _ => None,
        })
    }

    /// Nothing can be done about any of it, for the same reason.
    pub(crate) fn fail_open(&self, error: &Error) {
        for item in self.items() {
            if item.is(|state| matches!(state, State::Waiting | State::Interrupted)) {
                item.set(State::Failed(error.clone()));
            }
        }
    }

    pub(crate) fn has_running(&self) -> bool {
        self.running.load(SeqCst) > 0
    }

    pub fn is_active(&self) -> bool {
        match &self.queued {
            Some(queued) => queued.is_busy(self),
            None => self.any(|state| matches!(state, State::Running)),
        }
    }

    /// Whether the user has to say what to do about something that exists, and nothing else is going on.
    pub(crate) fn is_only_asking(&self) -> bool {
        let items = lock(&self.items);
        let mut running = items.iter().filter(|item| item.is_running()).peekable();
        running.peek().is_some() && running.all(|item| item.is_asking.load(SeqCst))
    }

    pub(crate) fn is_asking(&self) -> bool {
        lock(&self.items).iter().any(|item| item.is_running() && item.is_asking.load(SeqCst))
    }

    /// Everything that did not work out, in sentences.
    pub fn problems(&self) -> Vec<String> {
        let explain = |item: &Arc<Item>| match item.state() {
            State::Failed(error) => {
                vec![format!("{}: {}", item.name, without_path(&error.message, &item.name))]
            }
            State::Done { problems, .. } => problems.iter().map(summary).collect(),
            _ => Vec::new(),
        };
        lock(&self.items).iter().flat_map(explain).collect()
    }

    /// Whether there is nothing to show for it at all.
    pub fn has_failed(&self) -> bool {
        self.any(|state| matches!(state, State::Failed(_)))
            && !self.any(|state| !matches!(state, State::Failed(_) | State::Skipped))
            && self.is_over()
    }

    pub fn was_cancelled(&self) -> bool {
        self.any(|state| matches!(state, State::Cancelled))
    }

    /// The system wanted everything to stop for now.
    pub fn was_interrupted(&self) -> bool {
        self.any(|state| matches!(state, State::Interrupted))
    }

    pub fn skipped(&self) -> usize {
        lock(&self.items).iter().filter(|item| item.was_skipped()).count()
    }

    /// Whether there is nothing left to do about it, so that nobody misses it in a list.
    pub fn is_settled(&self) -> bool {
        !self.is_active() && self.is_over() && !self.was_interrupted() && self.problems().is_empty()
    }

    /// Whether nothing is going to happen any more, unless somebody wants it to.
    pub fn is_over(&self) -> bool {
        self.queued.as_ref().is_none_or(|queued| *queued.is_over().borrow())
    }

    pub fn can_retry(&self) -> bool {
        !self.is_active()
            && self.is_over()
            && lock(&self.items).iter().any(|item| item.is_worth_retrying())
    }

    /// What the server did not permit, once everything is over. Not what goes from one server to another,
    /// as either of them may have said so.
    pub fn denied(&self) -> Vec<usize> {
        if self.is_active() {
            return Vec::new();
        }
        self.items()
            .into_iter()
            .filter(|item| item.was_denied())
            .filter(|item| !matches!(*lock(&item.work), Work::Copy { .. }))
            .map(|item| item.index)
            .collect()
    }

    /// Whether every problem was a permission denial.
    pub fn was_only_denied(&self) -> bool {
        self.items().iter().all(|item| item.has_only_permission_errors())
    }

    /// Whether it is safe to pick this up again without asking. Never repeats what the user stopped, or
    /// anything that destroys something.
    pub fn can_resume(&self) -> bool {
        if let Some(queued) = &self.queued {
            return queued.is_held();
        }
        let items = self.items();
        self.can_retry()
            && self.automatic_retries.load(SeqCst) < AUTOMATIC_RETRIES
            && !self.was_cancelled()
            && items.iter().any(|item| item.was_interrupted())
            && !items.iter().any(|i| i.is_worth_retrying() && lock(&i.work).is_destructive())
    }

    /// Of everything that was not skipped.
    pub fn totals(&self) -> Totals {
        let items = lock(&self.items);
        let counted: Vec<_> =
            items.iter().filter(|item| !item.was_skipped()).map(|item| item.totals()).collect();
        overall(&counted)
    }

    pub fn saved_files(&self) -> Vec<PathBuf> {
        let saved = |item: &Arc<Item>| match item.state() {
            State::Done { saved, .. } => saved,
            _ => None,
        };
        lock(&self.items).iter().filter_map(saved).collect()
    }

    /// To be called several times per second while this is active, which is what the speed goes by.
    pub fn progress(&self) -> Progress {
        let totals = self.totals();
        let speed = {
            let mut meter = lock(&self.meter);
            if self.is_active() {
                meter.measure(Instant::now(), totals.bytes_done);
            }
            meter.speed
        };
        progress(totals, speed)
    }

    // Control

    pub fn cancel(self: &Arc<Self>) {
        self.cancel_items();
        if let Some(queued) = &self.queued {
            queued.cancelled(self);
        }
    }

    /// Leaves out one of them. The others go on.
    pub fn cancel_item(self: &Arc<Self>, index: usize) {
        let Some(item) = self.item(index) else { return };
        item.cancel();
        if let Some(queued) = &self.queued
            && !self.has_open()
            && !self.is_active()
        {
            queued.cancelled(self);
        }
    }

    fn cancel_items(&self) {
        for item in self.items() {
            item.cancel();
        }
    }

    /// Stops because the system wants it to. It can go on later.
    pub fn suspend(&self) {
        match &self.queued {
            Some(queued) => queued.hold(self),
            None => self.suspend_items(),
        }
    }

    pub(crate) fn suspend_items(&self) {
        for item in self.items() {
            item.suspend();
        }
    }

    /// Picks up where it ended, and returns which items that is about. If nobody has asked for it, only
    /// what is safe, see [`can_resume`](Self::can_resume).
    pub fn retry(self: &Arc<Self>, is_automatic: bool) -> Vec<usize> {
        if let Some(queued) = &self.queued {
            return queued.retry(self, is_automatic);
        }
        if self.is_active() || (is_automatic && !self.can_resume()) {
            return Vec::new();
        }
        match is_automatic {
            true => drop(self.automatic_retries.fetch_add(1, SeqCst)),
            false => self.automatic_retries.store(0, SeqCst),
        }
        *lock(&self.meter) = Meter::default();
        let mut restarted = Vec::new();
        for item in self.items() {
            if item.is_worth_retrying() {
                restarted.push(item.index);
                self.start(item);
            }
        }
        restarted
    }

    /// Chooses what goes on the next time, and returns which items that is about. What was cancelled only does
    /// if somebody tries the whole of it again.
    pub(crate) fn select(&self, is_automatic: bool, with_cancelled: bool) -> Vec<usize> {
        *lock(&self.meter) = Meter::default();
        let is_selected = |item: &&Arc<Item>| match item.state() {
            State::Waiting | State::Interrupted => true,
            State::Cancelled => with_cancelled && !item.is_started.load(SeqCst),
            _ if is_automatic => item.was_interrupted(),
            _ => item.is_worth_retrying(),
        };
        let items = self.items();
        let selected = items.iter().filter(is_selected).map(|item| {
            if let Some(kept) = &item.kept {
                kept.journal.is_cancelled.store(false, SeqCst);
                if let Some(queued) = &self.queued
                    && item.is(|state| matches!(state, State::Cancelled))
                {
                    kept.restart(queued.new_id());
                }
            }
            item.set(State::Waiting);
            item.index
        });
        selected.collect()
    }

    /// Those that go on after they were cancelled, once.
    pub(crate) fn take_restarted(&self) -> Vec<Arc<Item>> {
        let mut items = self.items();
        items.retain(|item| {
            item.kept.as_ref().is_some_and(|kept| kept.is_restarted.swap(false, SeqCst))
        });
        items
    }

    pub(crate) fn start_waiting(self: &Arc<Self>) -> bool {
        let is_waiting = |item: &Arc<Item>| item.is(|state| matches!(state, State::Waiting));
        let waiting: Vec<_> = self.items().into_iter().filter(is_waiting).collect();
        let is_any = !waiting.is_empty();
        self.is_answer_new.store(false, SeqCst);
        // All at once, or else the first may be over before the last has begun.
        self.running.fetch_add(1, SeqCst);
        for item in waiting {
            self.start(item);
        }
        self.running.fetch_sub(1, SeqCst) != 1 && is_any
    }

    /// What is left to do without anybody asking for it.
    pub(crate) fn has_open(&self) -> bool {
        let items = lock(&self.items);
        items
            .iter()
            .any(|item| item.is(|state| matches!(state, State::Waiting)) || item.was_interrupted())
    }
}

impl Meter {
    fn measure(&mut self, now: Instant, bytes: u64) {
        let Some((then, before)) = self.last else {
            self.last = Some((now, bytes));
            return;
        };
        let elapsed = now.duration_since(then).as_secs_f64();
        if elapsed < 0.5 {
            return;
        }
        self.last = Some((now, bytes));
        // A resumed upload steps back a little.
        let current = bytes.saturating_sub(before) as f64 / elapsed;
        self.speed = Some(self.speed.map_or(current, |speed| speed * 0.7 + current * 0.3));
    }
}

/// Several things together.
pub fn overall(all: &[Totals]) -> Totals {
    all.iter().fold(Totals { counted: true, ..Totals::default() }, |sum, totals| Totals {
        files: sum.files + totals.files,
        files_done: sum.files_done + totals.files_done,
        bytes: sum.bytes + totals.bytes,
        bytes_done: sum.bytes_done + totals.bytes_done,
        counted: sum.counted && totals.counted,
    })
}

/// The speed is in bytes per second.
pub fn progress(totals: Totals, speed: Option<f64>) -> Progress {
    // Many tiny files take their time without moving many bytes.
    let (done, all) = match totals.bytes > 1_000_000 {
        true => (totals.bytes_done, totals.bytes),
        false => (totals.files_done, totals.files),
    };
    let is_known = totals.counted && totals.files > 0;
    let permille = is_known.then(|| (u128::from(done.min(all)) * 1000 / u128::from(all)) as u32);
    let speed = speed.map(|speed| speed as u64).filter(|speed| *speed > 0);
    let left = totals.bytes.saturating_sub(totals.bytes_done);
    let seconds_left = speed
        .filter(|_| totals.counted && left > 0)
        .map(|speed| left / speed)
        .filter(|seconds| (3..360_000).contains(seconds));
    Progress { totals, speed, seconds_left, permille }
}

/// Messages from the core mostly start with the path already.
pub fn summary(problem: &Problem) -> String {
    let message = &problem.error.message;
    match message.contains(&problem.path) {
        true => message.clone(),
        false => format!("{}: {message}", problem.path),
    }
}

/// Messages from the core mostly start with the whole path, which is too much where the name of the file
/// is given already.
pub fn without_path<'a>(message: &'a str, name: &str) -> &'a str {
    if !message.starts_with('/') {
        return message;
    }
    let is_it = |last: &str| {
        // Files have another name until all of them has arrived.
        last == name
            || (is_temporary_name(last.as_bytes())
                && last
                    .strip_prefix('.')
                    .and_then(|rest| rest.strip_prefix(name))
                    .is_some_and(|rest| rest.starts_with('.') && rest.matches('.').count() == 2))
    };
    let mut ends = message.match_indices(": ");
    ends.find(|(end, _)| {
        Path::new(&message[..*end]).file_name().is_some_and(|last| last.to_str().is_some_and(is_it))
    })
    .map_or(message, |(end, separator)| &message[end + separator.len()..])
}

#[cfg(test)]
mod tests {
    use std::{
        io,
        task::{Context, Poll},
        time::Duration,
    };

    use starport_core::{
        Capabilities, Connector, Entry, Metadata, Purpose, Remote, RemoteReader, RemoteWriter,
        Secret, SecretRequest, TrustDecision, TrustQuestion,
    };
    use tokio::io::{AsyncRead, ReadBuf};

    use super::*;
    use crate::{
        Address, Answer, AppSettings, Direction, HostClient, Prompter, Queue, QueueHost, Rules,
        SecretPurpose, ServerRef,
    };

    struct Silent;

    #[async_trait]
    impl Prompter for Silent {
        async fn saved_secret(&self, _: &SecretPurpose) -> Option<Secret> {
            None
        }
        async fn save_secret(&self, _: &SecretPurpose, _: &Secret) {}
        async fn secret(&self, _: SecretRequest, _: Option<String>) -> Option<Answer> {
            None
        }
        async fn is_trusted(&self, _: &TrustQuestion) -> bool {
            false
        }
        async fn trust(&self, _: TrustQuestion, _: Option<String>) -> TrustDecision {
            TrustDecision::Reject
        }
        async fn connected(&self) {}
    }

    struct GatedRead {
        active: AtomicUsize,
        peak: AtomicUsize,
        started: AtomicUsize,
        open: watch::Receiver<bool>,
    }

    struct ActiveGuard<'a>(&'a AtomicUsize);

    impl Drop for ActiveGuard<'_> {
        fn drop(&mut self) {
            self.0.fetch_sub(1, SeqCst);
        }
    }

    struct BytesReader(io::Cursor<Vec<u8>>);

    impl AsyncRead for BytesReader {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            let mut slice = [0u8; 64];
            let read = io::Read::read(&mut self.0, &mut slice[..buf.remaining().min(64)])?;
            buf.put_slice(&slice[..read]);
            Poll::Ready(Ok(()))
        }
    }

    #[async_trait]
    impl RemoteReader for BytesReader {
        async fn finish(self: Box<Self>) -> Result<()> {
            Ok(())
        }
        fn explain(&self, error: io::Error) -> Error {
            Error::new(ErrorKind::LocalIo, error.to_string())
        }
    }

    struct FakeRemote(Arc<GatedRead>);

    #[async_trait]
    impl Remote for FakeRemote {
        fn capabilities(&self) -> Capabilities {
            Capabilities::default()
        }
        async fn ping(&mut self) -> Result<()> {
            Ok(())
        }
        async fn home(&mut self) -> Result<RemotePath> {
            Ok(RemotePath::new(b"/".to_vec()))
        }
        async fn list(&mut self, _: &RemotePath) -> Result<Vec<Entry>> {
            Ok(Vec::new())
        }
        async fn stat(&mut self, _: &RemotePath) -> Result<Metadata> {
            Ok(Metadata { size: Some(3), ..Metadata::new(EntryKind::File) })
        }
        async fn resolve(&mut self, path: &RemotePath) -> Result<RemotePath> {
            Ok(path.clone())
        }
        async fn make_dir(&mut self, _: &RemotePath) -> Result<()> {
            unreachable!()
        }
        async fn remove_file(&mut self, _: &RemotePath) -> Result<()> {
            unreachable!()
        }
        async fn remove_dir(&mut self, _: &RemotePath) -> Result<()> {
            unreachable!()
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
            let now = self.0.active.fetch_add(1, SeqCst) + 1;
            let _guard = ActiveGuard(&self.0.active);
            self.0.peak.fetch_max(now, SeqCst);
            self.0.started.fetch_add(1, SeqCst);
            let mut open = self.0.open.clone();
            let _ = open.wait_for(|is_open| *is_open).await;
            Ok(Box::new(BytesReader(io::Cursor::new(b"new".to_vec()))))
        }
        async fn write(&mut self, _: &RemotePath, _: u64) -> Result<Box<dyn RemoteWriter>> {
            unreachable!()
        }
    }

    struct FakeConnector(Arc<GatedRead>);

    #[async_trait]
    impl Connector for FakeConnector {
        async fn open(&self, _: Purpose) -> Result<Box<dyn Remote>> {
            Ok(Box::new(FakeRemote(self.0.clone())))
        }
    }

    struct BatchConflictHost {
        expected: usize,
        resolution: Resolution,
    }

    #[async_trait]
    impl QueueHost for BatchConflictHost {
        async fn client(&self, _: ServerRef) -> Option<HostClient> {
            None
        }
        async fn resolve(&self, transfer: Arc<Transfer>, _: usize) -> ConflictAnswer {
            let deadline = Instant::now() + Duration::from_secs(10);
            while transfer.items().iter().filter(|item| item.is_asking.load(SeqCst)).count()
                < self.expected
            {
                assert!(Instant::now() < deadline, "not all conflicts arrived");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            ConflictAnswer { resolution: self.resolution, for_all: true }
        }
        fn ended(&self, _: Arc<Transfer>, _: Arc<Item>, _: bool) {}
        fn changed(&self) {}
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn conflict_retries_respect_the_queued_window() {
        let count = ITEMS_AT_ONCE + 1;
        for resolution in [Resolution::Replace, Resolution::KeepBoth] {
            let dir = tempfile::tempdir().unwrap();
            let (gate_tx, gate_rx) = watch::channel(false);
            let gated = Arc::new(GatedRead {
                active: AtomicUsize::new(0),
                peak: AtomicUsize::new(0),
                started: AtomicUsize::new(0),
                open: gate_rx,
            });
            // More protocol slots than the queue window, so only `Transfer::window` bounds concurrency.
            let session = Session::new(FakeConnector(gated.clone()), ITEMS_AT_ONCE * 2);
            let client = Arc::new(Client::with_session(session, Arc::new(Silent)));
            let server = ServerRef {
                id: "s".into(),
                name: "S".into(),
                address: Address::parse("sftp://example.invalid").unwrap(),
            };
            let host = Arc::new(BatchConflictHost { expected: count, resolution });
            let queue = Queue::open(
                None,
                Roots::default(),
                None,
                Rules::from(&AppSettings::default()),
                host,
            );
            queue.loaded().await;
            let transfer = queue.begin(Direction::Download, "here".into(), (server, client), None);
            for i in 0..count {
                let name = format!("f{i}.txt");
                let local = dir.path().join(&name);
                std::fs::write(&local, "old").unwrap();
                let remote = RemotePath::new(format!("/{name}").into_bytes());
                transfer.add(
                    name,
                    false,
                    Work::Download {
                        remote,
                        kind: EntryKind::File,
                        local,
                        existing: Existing::Fail,
                    },
                );
            }
            transfer.ready();

            let deadline = Instant::now() + Duration::from_secs(10);
            while gated.active.load(SeqCst) < ITEMS_AT_ONCE {
                assert!(Instant::now() < deadline, "retried items did not fill the window");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            // Give the 65th item a chance to sneak in if it did not reacquire a permit.
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(gated.active.load(SeqCst), ITEMS_AT_ONCE, "{resolution:?}");
            assert_eq!(gated.peak.load(SeqCst), ITEMS_AT_ONCE, "{resolution:?}");
            assert_eq!(transfer.window.available_permits(), 0, "{resolution:?}");

            gate_tx.send_replace(true);
            for item in transfer.items() {
                assert!(matches!(item.ended().await, State::Done { .. }), "{resolution:?}");
            }
            assert_eq!(gated.peak.load(SeqCst), ITEMS_AT_ONCE, "{resolution:?}");
            assert_eq!(gated.started.load(SeqCst), count, "{resolution:?}");
            assert_eq!(transfer.window.available_permits(), ITEMS_AT_ONCE, "{resolution:?}");
            queue.close(Duration::from_secs(5)).await;
        }
    }

    fn totals(files: (u64, u64), bytes: (u64, u64), counted: bool) -> Totals {
        let ((files_done, files), (bytes_done, bytes)) = (files, bytes);
        Totals { files, files_done, bytes, bytes_done, counted }
    }

    #[test]
    fn measures_in_whole_numbers() {
        let unknown = progress(totals((0, 0), (0, 0), true), None);
        assert_eq!((unknown.permille, unknown.seconds_left), (None, None));
        assert_eq!(progress(totals((1, 4), (0, 900), true), None).permille, Some(250));
        assert_eq!(progress(totals((1, 4), (0, 900), false), Some(9.0)).permille, None);
        let large = progress(totals((0, 4), (1_000_000, 4_000_000), true), Some(1000.4));
        assert_eq!(
            (large.permille, large.speed, large.seconds_left),
            (Some(250), Some(1000), Some(3000))
        );
        let nearly = progress(totals((0, 1), (3_999_999, 4_000_000), true), Some(1000.0));
        assert_eq!((nearly.permille, nearly.seconds_left), (Some(999), None));
        assert_eq!(progress(totals((0, 1), (0, 9), true), Some(0.4)).speed, None);
        let all = [totals((1, 2), (3, 4), true), totals((1, 1), (1, 1), false)];
        assert_eq!(overall(&all), totals((2, 3), (4, 5), false));
        assert!(overall(&[]).counted);
    }

    #[test]
    fn smooths_the_speed() {
        let mut meter = Meter::default();
        let start = Instant::now();
        let at = |millis| start + Duration::from_millis(millis);
        meter.measure(at(0), 0);
        meter.measure(at(400), 900);
        assert_eq!(meter.speed, None);
        meter.measure(at(1000), 1000);
        assert_eq!(meter.speed, Some(1000.0));
        meter.measure(at(2000), 3000);
        assert_eq!(meter.speed, Some(1300.0));
        meter.measure(at(3000), 2000);
        assert_eq!(meter.speed.map(f64::round), Some(910.0), "a step back is no speed");
    }

    #[test]
    fn leaves_out_paths_that_go_without_saying() {
        for (message, expected) in [
            ("/srv/a.txt: permission denied", "permission denied"),
            ("/srv/.a.txt.0123abcd.starport-upload: disk full: quota", "disk full: quota"),
            ("/srv/x: y/a.txt: no", "no"),
            ("/a.txt: no", "no"),
            (
                "/srv/.b.a.txt.0123abcd.starport-upload: no",
                "/srv/.b.a.txt.0123abcd.starport-upload: no",
            ),
            ("/srv/b.txt: no", "/srv/b.txt: no"),
            ("connection lost: a.txt: x", "connection lost: a.txt: x"),
        ] {
            assert_eq!(without_path(message, "a.txt"), expected);
        }
        let problem = |message: &str| Problem {
            path: "/srv/a".into(),
            error: Error::new(ErrorKind::Server, message),
        };
        assert_eq!(summary(&problem("/srv/a: no")), "/srv/a: no");
        assert_eq!(summary(&problem("no")), "/srv/a: no");
    }
}
