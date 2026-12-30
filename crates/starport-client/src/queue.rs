//! Transfers that are still there after the app has ended, in whatever way, and what goes on when.
//!
//! Everything is written down before it begins. How far each file is comes from the core, see
//! [`Journal`](starport_core::Journal), and is only ever about what has happened already. So nothing is
//! taken to be done that is not, and whatever is in doubt is looked at again.

use std::{
    cmp::Reverse,
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering::SeqCst},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use starport_core::{Error, ErrorKind, Part, Result};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::{
    Address, AppSettings, Client, ConflictAnswer, Conflicts, HistoryRule, Item, Resolution, State,
    Transfer, auth::unattended, caught, detach, enter, lock,
};
use record::{Details, Saved, TransferRecord};
use store::Store;

pub(crate) mod record;
pub(crate) mod store;

pub use record::Roots;

use crate::transfer::{ClientLink, KeptItem};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Direction {
    Download,
    Upload,
    /// From one server to another.
    Copy,
    /// The same, without leaving the originals behind.
    Move,
    Delete,
}

/// Which server something is about. How to log in there is not part of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerRef {
    /// What the app knows it by. Empty if it is not saved.
    pub id: String,
    /// For display.
    pub name: String,
    pub address: Address,
}

impl ServerRef {
    fn is_same(&self, other: &Self) -> bool {
        self.address.is_same_connection(&other.address)
    }
}

/// What the user has to do before a transfer goes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    /// Enter a password, or something else that it takes to connect.
    SignIn,
    /// Say what to do about something that exists.
    Conflict,
    /// Agree that it goes on, as it may replace or delete what has changed in the meantime.
    Consent,
    /// The server is saved with another address now, or not at all any more.
    Server,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Queued,
    /// Connecting, or finding out what there is.
    Preparing,
    Transferring,
    /// Whatever is going on ends in a moment.
    Pausing,
    Paused,
    /// For the server, or until it is worth another try.
    WaitingForConnection,
    /// See [`Need`].
    WaitingForUser,
    /// Not everything has worked. Trying again only does what is missing.
    Failed,
    Completed,
    Cancelled,
}

/// What decides how much goes on at once, and what happens by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rules {
    /// Go on with what was not finished when the app is started.
    pub resume: bool,
    pub at_once: usize,
    pub at_once_per_server: usize,
    /// Try again when the connection was the problem.
    pub retry: bool,
    pub history: HistoryRule,
}

impl From<&AppSettings> for Rules {
    fn from(settings: &AppSettings) -> Self {
        Self {
            resume: settings.resume_transfers,
            at_once: settings.max_transfers as usize,
            at_once_per_server: settings.max_transfers_per_server as usize,
            retry: settings.retry_transfers,
            history: settings.transfer_history,
        }
    }
}

/// How to get to a server.
pub struct HostClient {
    pub server: ServerRef,
    pub client: Arc<Client>,
    /// It was made for this, so it can be closed once no transfer needs it.
    pub is_only_for_transfers: bool,
}

/// The app that has the servers and the dialogs.
#[async_trait]
pub trait QueueHost: Send + Sync + 'static {
    /// A client for a server that something is going to or coming from, along with what the server is called
    /// and where it is now. Must not ask the user anything, which only happens once it is used. `None` if the
    /// app does not know the server any more.
    async fn client(&self, server: ServerRef) -> Option<HostClient>;
    /// See [`Conflicts::resolve`].
    async fn resolve(&self, transfer: Arc<Transfer>, item: usize) -> ConflictAnswer;
    /// Something of a transfer has ended. If `is_over`, that was all of it.
    fn ended(&self, transfer: Arc<Transfer>, item: Arc<Item>, is_over: bool);
    /// What there is, or what its state is. Called rather often, and from any thread.
    fn changed(&self);
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Phase {
    Queued,
    Running,
    Waiting {
        until: Option<Instant>,
        /// The user has disconnected, or the system has stopped it.
        is_held: bool,
    },
    Asking(Need),
    Paused,
    Ended,
}

/// How it is kept. What is neither paused nor over goes on the next time.
const ACTIVE: i64 = 0;
const PAUSED: i64 = 1;
const ENDED: i64 = 2;
/// No item may start until ready() has persisted the full selection.
const FILLING: i64 = 3;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Wish {
    Pause,
    Hold,
    /// Somebody changed their mind.
    GoOn,
}

/// Why something did not even begin.
pub(crate) enum Halt {
    /// Somebody has stopped it.
    Stopped,
    Need(Need),
    /// The server cannot be reached, but may be later.
    Lost(Error, Box<ServerRef>),
    /// It will not.
    Failed(Error),
}

struct Control {
    phase: Phase,
    /// What it is going to be once everything that is going on has stopped.
    wish: Option<Wish>,
    /// Whoever has begun this is still adding things.
    is_filling: bool,
    is_started: bool,
    position: i64,
    is_prioritized: bool,
    /// In a row, without getting any further.
    failures: u32,
    done: (u64, u64),
    /// The user has just asked for this, so they will not wonder about questions.
    is_attended: bool,
    has_consent: bool,
    /// Address changes need their own confirmation, for the particular end that moved.
    pending_server: Option<(bool, ServerRef)>,
    approved_server: Option<(bool, ServerRef)>,
    needs_user: bool,
    stop: CancellationToken,
    ended: Option<SystemTime>,
    trouble: Option<Error>,
    /// Which server could not be reached, if that is what it waits for.
    unreachable: Option<ServerRef>,
    server: ServerRef,
    source: Option<ServerRef>,
    answer: Option<Resolution>,
    baggage: Vec<PathBuf>,
}

/// What a [`Transfer`] knows about being in a queue.
pub(crate) struct Queued {
    queue: Weak<Queue>,
    id: u64,
    direction: Direction,
    place: String,
    store: Arc<Store>,
    roots: Arc<Roots>,
    source: ClientLink,
    control: Mutex<Control>,
    is_over: watch::Sender<bool>,
}

/// Before trying again for the first time. Every time after that takes twice as long.
const FIRST_DELAY: Duration = Duration::from_secs(5);
const LONGEST_DELAY: Duration = Duration::from_secs(600);
/// A connection that keeps breaking off will not get better by trying forever.
const AUTOMATIC_RETRIES: u32 = 10;
/// The core cleans up after what is cancelled. What it has not got to by then is left for later.
const CLEANING_UP: Duration = Duration::from_secs(5);

fn delay(failures: u32) -> Duration {
    FIRST_DELAY.saturating_mul(1 << failures.clamp(1, 20).saturating_sub(1)).min(LONGEST_DELAY)
}

fn seconds(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |time| time.as_secs() as i64)
}

pub struct Queue {
    me: Weak<Self>,
    store: Arc<Store>,
    roots: Arc<Roots>,
    /// What is in here belongs to transfers, and goes with them.
    staging: Option<PathBuf>,
    host: Arc<dyn QueueHost>,
    rules: Mutex<Rules>,
    transfers: Mutex<Vec<Arc<Transfer>>>,
    clients: Mutex<Vec<Known>>,
    last_id: AtomicU64,
    is_loaded: watch::Sender<bool>,
    is_closing: AtomicBool,
    is_sweeping: tokio::sync::Mutex<()>,
}

struct Known {
    server: ServerRef,
    client: Arc<Client>,
    /// Nobody else uses it.
    is_ours: bool,
}

/// Asks through the app that has the queue.
struct Asking(Weak<Queue>, Weak<Transfer>);

#[async_trait]
impl Conflicts for Asking {
    async fn resolve(&self, item: usize) -> ConflictAnswer {
        match (self.0.upgrade(), self.1.upgrade()) {
            (Some(queue), Some(transfer)) => queue.host.resolve(transfer, item).await,
            _ => ConflictAnswer { resolution: Resolution::Stop, for_all: false },
        }
    }
}

impl Queue {
    /// Returns right away, and brings back what there was as soon as it is read. Without a `folder`, nothing
    /// is kept.
    pub fn open(
        folder: Option<&Path>,
        roots: Roots,
        staging: Option<PathBuf>,
        rules: Rules,
        host: Arc<dyn QueueHost>,
    ) -> Arc<Self> {
        let store = Arc::new(Store::open(folder.map(Into::into)));
        let queue = Arc::new_cyclic(|me| Self {
            me: me.clone(),
            store,
            roots: Arc::new(roots),
            staging,
            host,
            rules: Mutex::new(rules),
            transfers: Mutex::default(),
            clients: Mutex::default(),
            last_id: AtomicU64::new(0),
            is_loaded: watch::channel(false).0,
            is_closing: AtomicBool::new(false),
            is_sweeping: Default::default(),
        });
        let loading = queue.clone();
        // Before anything is added.
        let saved = queue.store.load();
        detach(async move {
            let _ = caught(async { loading.load(saved.await).await }).await;
            loading.is_loaded.send_replace(true);
            loading.changed();
            loading.pump();
        });
        queue
    }

    /// Different from any other, now and after starting again.
    fn new_id(&self) -> u64 {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let now = u64::try_from(now.as_micros()).unwrap_or_default();
        let next = |last: u64| Some(now.max(last + 1));
        let last = self.last_id.try_update(SeqCst, SeqCst, next).unwrap_or_default();
        now.max(last + 1)
    }

    fn changed(&self) {
        self.host.changed();
    }

    async fn load(self: &Arc<Self>, saved: Saved) {
        let rules = *lock(&self.rules);
        let mut items: HashMap<i64, Vec<_>> = HashMap::new();
        for item in saved.items {
            items.entry(item.transfer).or_default().push(item);
        }
        for record in saved.transfers {
            self.last_id.fetch_max(record.id as u64, SeqCst);
            let own = items.remove(&record.id).unwrap_or_default();
            self.last_id.fetch_max(own.iter().map(|i| i.id as u64).max().unwrap_or(0), SeqCst);
            let Ok(details) = serde_json::from_str::<Details>(&record.details) else {
                // It may be from a newer version, so it stays where it is.
                tracing::warn!(id = record.id, "cannot make sense of a transfer");
                continue;
            };
            let ended = record.ended.and_then(|ended| u64::try_from(ended).ok());
            let control = Control {
                phase: match record.phase {
                    ENDED => Phase::Ended,
                    PAUSED => Phase::Paused,
                    _ if !rules.resume => Phase::Paused,
                    _ => Phase::Queued,
                },
                position: record.position,
                is_prioritized: record.is_prioritized,
                ended: ended.map(|ended| UNIX_EPOCH + Duration::from_secs(ended)),
                answer: details.answer,
                baggage: record.baggage.iter().filter_map(|p| self.roots.path(p)).collect(),
                ..Control::new(details.server, details.source)
            };
            if own.is_empty() {
                // Such as deleting things, which nobody should do over because of a list.
                self.store.remove_transfer(record.id as u64);
                continue;
            }
            let transfer = self.make(
                record.id as u64,
                details.direction,
                details.place,
                ClientLink::default(),
                ClientLink::default(),
                control,
            );
            let queued = transfer.queued();
            let restored = own.iter().filter(|item| transfer.restore(item, &queued.source)).count();
            if restored < own.len() {
                tracing::warn!(id = record.id, "cannot make sense of some of a transfer");
            }
            if record.phase == FILLING {
                // Only a prefix of the selection survived. Nothing has been sent yet.
                transfer.fail_open(&Error::new(
                    ErrorKind::InvalidInput,
                    starport_text::text!(
                        "The transfer was interrupted while adding files. Select the files again."
                    ),
                ));
            }
            let phase = {
                let mut control = lock(&queued.control);
                let is_ended = control.phase == Phase::Ended;
                if !is_ended && !transfer.has_open() {
                    // The app ended just before this was written down.
                    queued.end(&mut control);
                } else if control.phase == Phase::Queued
                    && transfer.items().iter().any(|item| item.needs_consent())
                {
                    control.phase = Phase::Asking(Need::Consent);
                }
                control.phase
            };
            queued.save();
            if phase == Phase::Ended && transfer.is_clearable() && !rules.history.keeps(ended) {
                // Nothing else remembers what is left of it.
                self.abandon(&transfer, transfer.items()).await;
                self.store.remove_transfer(transfer.id());
                self.drop_baggage(&transfer);
                continue;
            }
            lock(&self.transfers).push(transfer.clone());
            // The app may have ended before everything was cleaned up.
            self.abandon_cancelled(&transfer).await;
        }
    }

    /// Waits until everything from before is there.
    pub async fn loaded(&self) {
        let _ = self.is_loaded.subscribe().wait_for(|is_loaded| *is_loaded).await;
    }

    fn make(
        self: &Arc<Self>,
        id: u64,
        direction: Direction,
        place: String,
        client: ClientLink,
        source: ClientLink,
        control: Control,
    ) -> Arc<Transfer> {
        let is_over = watch::channel(control.phase == Phase::Ended).0;
        let answer = control.answer;
        let queued = Queued {
            queue: self.me.clone(),
            id,
            direction,
            place,
            store: self.store.clone(),
            roots: self.roots.clone(),
            source,
            control: Mutex::new(control),
            is_over,
        };
        Transfer::queued_as(client, queued, answer, |transfer| {
            let (queue, transfer) = (self.me.clone(), transfer.clone());
            let asking = Asking(queue.clone(), transfer.clone());
            let on_end = move |item: &Arc<Item>, is_over| {
                if let (Some(queue), Some(transfer)) = (queue.upgrade(), transfer.upgrade()) {
                    queue.host.ended(transfer, item.clone(), is_over);
                    queue.changed();
                }
            };
            (Arc::new(asking), Box::new(on_end))
        })
    }

    /// To add things to, followed by [`Transfer::ready`]. `source` is where they come from, if that is another
    /// server.
    pub fn begin(
        self: &Arc<Self>,
        direction: Direction,
        place: String,
        (server, client): (ServerRef, Arc<Client>),
        source: Option<(ServerRef, Arc<Client>)>,
    ) -> Arc<Transfer> {
        let id = self.new_id();
        let (source, from) = source.unzip();
        let control = Control {
            position: id as i64,
            is_filling: true,
            is_attended: true,
            ..Control::new(server, source)
        };
        let from = from.map(ClientLink::from).unwrap_or_default();
        let transfer = self.make(id, direction, place, client.into(), from, control);
        transfer.queued().save();
        lock(&self.transfers).push(transfer.clone());
        self.changed();
        transfer
    }

    pub fn set_rules(self: &Arc<Self>, rules: Rules) {
        *lock(&self.rules) = rules;
        self.pump();
    }

    /// What is going on comes first, then what is next, and then what is over, with the latest first.
    pub fn transfers(&self) -> Vec<Arc<Transfer>> {
        let mut transfers = lock(&self.transfers).clone();
        transfers.sort_by_cached_key(|transfer| {
            let control = lock(&transfer.queued().control);
            match control.phase {
                Phase::Running => (0, Reverse(false), control.position, Reverse(0)),
                Phase::Ended => {
                    let ended = control.ended.map_or(0, seconds);
                    (2, Reverse(false), -ended, Reverse(transfer.id()))
                }
                _ => (1, Reverse(control.is_prioritized), control.position, Reverse(0)),
            }
        });
        transfers
    }

    pub fn transfer(&self, id: u64) -> Option<Arc<Transfer>> {
        lock(&self.transfers).iter().find(|transfer| transfer.id() == id).cloned()
    }

    // What goes on when

    /// Starts whatever may start now.
    fn pump(self: &Arc<Self>) {
        if !*self.is_loaded.borrow() || self.is_closing.load(SeqCst) {
            return;
        }
        let rules = *lock(&self.rules);
        let mut started = Vec::new();
        {
            // Held for all of it, so that two of these do not start more than there is room for.
            let transfers = lock(&self.transfers);
            let now = Instant::now();
            let mut busy: Vec<ServerRef> = Vec::new();
            let mut running = 0;
            let mut ready = Vec::new();
            for transfer in &*transfers {
                let mut control = lock(&transfer.queued().control);
                if let Phase::Waiting { until: Some(until), .. } = control.phase
                    && until <= now
                {
                    control.phase = Phase::Queued;
                }
                match control.phase {
                    // Somebody who is out for lunch should not keep everything else waiting.
                    Phase::Running if !transfer.is_only_asking() => {
                        running += 1;
                        busy.extend(control.servers());
                    }
                    Phase::Queued if !control.is_filling => ready.push(transfer),
                    _ => {}
                }
            }
            let count = |busy: &[ServerRef], server: &ServerRef| {
                busy.iter().filter(|other| other.is_same(server)).count()
            };
            while running < rules.at_once.max(1) {
                let next = ready
                    .iter()
                    .enumerate()
                    .filter_map(|(index, transfer)| {
                        let control = lock(&transfer.queued().control);
                        let most = control.servers().map(|server| count(&busy, &server)).max()?;
                        // Servers with less to do come first, or a long queue for one would keep others
                        // waiting.
                        let order = (!control.is_prioritized, most, control.position);
                        (most < rules.at_once_per_server.max(1)).then_some((order, index))
                    })
                    .min();
                let Some((_, index)) = next else { break };
                let transfer = ready.remove(index);
                let mut control = lock(&transfer.queued().control);
                // Pause can arrive after the candidate list was collected.
                if control.phase != Phase::Queued {
                    continue;
                }
                control.phase = Phase::Running;
                control.is_started = false;
                control.stop = CancellationToken::new();
                control.trouble = None;
                control.unreachable = None;
                running += 1;
                busy.extend(control.servers());
                drop(control);
                started.push(transfer.clone());
            }
        }
        if started.is_empty() {
            return;
        }
        for transfer in started {
            self.launch(transfer);
        }
        self.changed();
    }

    fn launch(self: &Arc<Self>, transfer: Arc<Transfer>) {
        let queue = self.clone();
        detach(async move {
            let queued = transfer.queued();
            let stop = lock(&queued.control).stop.clone();
            // Not to be interrupted, or nobody would know about what is left.
            queue.abandon(&transfer, transfer.take_restarted()).await;
            let ready = stop.run_until_cancelled(caught(queue.prepare(&transfer))).await;
            let halt = match ready {
                None => Halt::Stopped,
                Some(Err(error)) | Some(Ok(Err(Halt::Failed(error)))) => Halt::Failed(error),
                Some(Ok(Err(halt))) => halt,
                Some(Ok(Ok(()))) => {
                    let may_start = {
                        let mut control = lock(&queued.control);
                        control.is_started = !stop.is_cancelled();
                        control.is_started
                    };
                    transfer.select(true, false);
                    if may_start && transfer.start_waiting() {
                        return;
                    }
                    Halt::Stopped
                }
            };
            if queued.settle(&transfer, Some(halt))
                && let Some(last) = transfer.items().last()
            {
                queue.host.ended(transfer.clone(), last.clone(), true);
            }
        });
    }

    /// Everything that it takes before the first file.
    async fn prepare(self: &Arc<Self>, transfer: &Arc<Transfer>) -> Result<(), Halt> {
        // From here on, it is there whatever happens.
        self.store.flush().await;
        let queued = transfer.queued();
        let (is_attended, has_consent, source) = {
            let control = lock(&queued.control);
            (control.is_attended, control.has_consent, control.source.clone())
        };
        if !has_consent && transfer.items().iter().any(|item| item.needs_consent()) {
            return Err(Halt::Need(Need::Consent));
        }
        let server = lock(&queued.control).server.clone();
        let mut ends = vec![(server, transfer.client_link().clone(), false)];
        ends.extend(source.map(|source| (source, queued.source.clone(), true)));
        for (server, link, is_source) in ends {
            let client = match link.get().filter(|client| !client.is_closed()) {
                Some(client) => client,
                None => {
                    let (now, client) =
                        self.client(&server).await.ok_or(Halt::Need(Need::Server))?;
                    if !now.is_same(&server) {
                        let mut control = lock(&queued.control);
                        let approved = control.approved_server.take();
                        if !approved.is_some_and(|(side, address)| {
                            side == is_source && address.is_same(&now)
                        }) {
                            control.pending_server = Some((is_source, now));
                            return Err(Halt::Need(Need::Server));
                        }
                    }
                    link.set(client.clone());
                    {
                        let mut control = lock(&queued.control);
                        match is_source {
                            true => control.source = Some(now),
                            false => control.server = now,
                        }
                    }
                    queued.save();
                    client
                }
            };
            let (result, needs_user) = match is_attended {
                true => (client.connect().await, false),
                false => unattended(client.connect()).await,
            };
            if let Err(error) = result {
                let is_refused = matches!(
                    error.kind,
                    ErrorKind::AuthenticationFailed | ErrorKind::Untrusted | ErrorKind::Cancelled
                );
                return Err(match error.is_transient() {
                    _ if needs_user || is_refused => {
                        lock(&queued.control).trouble = Some(error);
                        Halt::Need(Need::SignIn)
                    }
                    true => Halt::Lost(error, server.into()),
                    false => Halt::Failed(error),
                });
            }
            self.sweep(&client, &server);
            self.reached(&server);
        }
        Ok(())
    }

    /// There is no point in everybody finding out for themselves.
    fn unreachable(&self, server: &ServerRef, until: Option<Instant>, failures: u32) {
        for transfer in lock(&self.transfers).iter() {
            let mut control = lock(&transfer.queued().control);
            if control.phase == Phase::Queued && control.servers().any(|own| own.is_same(server)) {
                control.phase = Phase::Waiting { until, is_held: false };
                control.failures = control.failures.max(failures);
                control.unreachable = Some(server.clone());
            }
        }
    }

    /// The opposite. Those that have lost their connection half way through still wait, or two of them could
    /// keep waking each other up.
    fn reached(self: &Arc<Self>, server: &ServerRef) {
        let mut is_any = false;
        for transfer in lock(&self.transfers).iter() {
            let mut control = lock(&transfer.queued().control);
            if matches!(control.phase, Phase::Waiting { is_held: false, .. })
                && control.unreachable.as_ref().is_some_and(|other| other.is_same(server))
            {
                control.phase = Phase::Queued;
                control.failures = 0;
                control.unreachable = None;
                is_any = true;
            }
        }
        if is_any {
            self.changed();
            self.pump();
        }
    }

    fn pump_at(&self, time: Option<Instant>) {
        let Some(time) = time else { return };
        let queue = self.me.clone();
        detach(async move {
            tokio::time::sleep_until(time.into()).await;
            if let Some(queue) = queue.upgrade() {
                queue.pump();
            }
        });
    }

    async fn client(&self, server: &ServerRef) -> Option<(ServerRef, Arc<Client>)> {
        {
            let mut clients = lock(&self.clients);
            clients.retain(|known| !known.client.is_closed());
            if let Some(known) = clients.iter().find(|known| known.server.is_same(server)) {
                return Some((known.server.clone(), known.client.clone()));
            }
        }
        let HostClient { server: now, client, is_only_for_transfers } =
            self.host.client(server.clone()).await?;
        let mut clients = lock(&self.clients);
        // Somebody else may have been faster.
        if let Some(known) = clients.iter().find(|known| known.server.is_same(&now)) {
            return Some((known.server.clone(), known.client.clone()));
        }
        let is_ours = is_only_for_transfers;
        clients.push(Known { server: now.clone(), client: client.clone(), is_ours });
        Some((now, client))
    }

    /// Ends connections that were only made for transfers, once there are none left.
    fn release_clients(&self) {
        let needed: Vec<ServerRef> = lock(&self.transfers)
            .iter()
            .flat_map(|transfer| {
                let control = lock(&transfer.queued().control);
                let is_needed =
                    !matches!(control.phase, Phase::Ended | Phase::Paused | Phase::Asking(_));
                control.servers().filter(move |_| is_needed).collect::<Vec<_>>()
            })
            .collect();
        let unused: Vec<_> = lock(&self.clients)
            .extract_if(.., |known| {
                known.is_ours && !needed.iter().any(|server| server.is_same(&known.server))
            })
            .collect();
        for known in unused {
            known.client.close();
        }
    }

    // What the user, the app and the system want

    fn each(&self, act: impl Fn(&Arc<Transfer>)) {
        let transfers = lock(&self.transfers).clone();
        transfers.iter().for_each(act);
    }

    /// The user has connected to a server. What was waiting for that goes on.
    pub fn connected(self: &Arc<Self>, server: &ServerRef, client: &Arc<Client>) {
        {
            let mut clients = lock(&self.clients);
            clients.retain(|known| !known.server.is_same(server));
            let (server, client) = (server.clone(), client.clone());
            clients.push(Known { server, client, is_ours: false });
        }
        self.each(|transfer| {
            let queued = transfer.queued();
            let mut control = lock(&queued.control);
            let is_waiting =
                matches!(control.phase, Phase::Waiting { .. } | Phase::Asking(Need::SignIn));
            if !control.servers().any(|own| own.is_same(server)) {
                return;
            }
            if control.phase == Phase::Running {
                control.go_on_after_hold();
                return;
            }
            if control.server.is_same(server) {
                transfer.client_link().set(client.clone());
            }
            if control.source.as_ref().is_some_and(|source| source.is_same(server)) {
                queued.source.set(client.clone());
            }
            if is_waiting {
                control.phase = Phase::Queued;
                control.failures = 0;
            }
        });
        self.sweep(client, server);
        self.changed();
        self.pump();
    }

    /// The user does not want to be connected any more. What was going on is not lost, but waits until they
    /// do again, or until the app is started the next time.
    pub fn disconnected(&self, server: &ServerRef) {
        lock(&self.clients).retain(|known| !known.server.is_same(server));
        self.each(|transfer| {
            let is_involved =
                lock(&transfer.queued().control).servers().any(|own| own.is_same(server));
            if is_involved {
                transfer.queued().hold(transfer);
            }
        });
        self.changed();
    }

    /// The computer woke up or changed networks, so it is worth another try right away.
    pub fn network_changed(self: &Arc<Self>) {
        for known in lock(&self.clients).iter().filter(|known| known.is_ours) {
            known.client.network_changed();
        }
        self.each(|transfer| {
            let mut control = lock(&transfer.queued().control);
            if matches!(control.phase, Phase::Waiting { is_held: false, .. }) {
                control.phase = Phase::Queued;
                control.failures = 0;
            }
        });
        self.pump();
    }

    pub fn pause_all(&self) {
        self.each(|transfer| transfer.pause());
    }

    pub fn resume_all(&self) {
        self.each(|transfer| {
            if !transfer.is_over() {
                transfer.resume();
            }
        });
    }

    pub fn cancel_all(&self) {
        self.each(|transfer| {
            if !transfer.is_over() {
                transfer.cancel();
            }
        });
    }

    /// Goes before everything else that has not begun yet.
    pub fn prioritize(self: &Arc<Self>, id: u64, is_prioritized: bool) {
        let Some(transfer) = self.transfer(id) else { return };
        lock(&transfer.queued().control).is_prioritized = is_prioritized;
        transfer.queued().save();
        self.changed();
        self.pump();
    }

    /// Changes in which order things begin. Without `before`, it is the last.
    pub fn move_before(self: &Arc<Self>, id: u64, before: Option<u64>) {
        if before == Some(id) {
            return;
        }
        let mut waiting = self.transfers();
        waiting.retain(|transfer| !transfer.is_over());
        let Some(from) = waiting.iter().position(|transfer| transfer.id() == id) else { return };
        let moved = waiting.remove(from);
        let to = before.and_then(|before| waiting.iter().position(|t| t.id() == before));
        let to = to.unwrap_or(waiting.len());
        // Whatever comes before something that goes first has to go first as well.
        let next = waiting.get(to).map(|next| lock(&next.queued().control).is_prioritized);
        let previous =
            to.checked_sub(1).map(|to| lock(&waiting[to].queued().control).is_prioritized);
        waiting.insert(to, moved.clone());
        let is_prioritized = next == Some(true) || (next.is_none() && previous == Some(true));
        lock(&moved.queued().control).is_prioritized = is_prioritized;
        for (position, transfer) in waiting.iter().enumerate() {
            let is_different = {
                let mut control = lock(&transfer.queued().control);
                std::mem::replace(&mut control.position, position as i64) != position as i64
            };
            if is_different || transfer.id() == id {
                transfer.queued().save();
            }
        }
        self.changed();
        self.pump();
    }

    /// Takes a transfer off the list. If it is not over, this also cancels it.
    pub fn remove(self: &Arc<Self>, id: u64) {
        let Some(transfer) = self.transfer(id) else { return };
        transfer.cancel();
        self.forget(vec![transfer]);
    }

    /// Takes everything off the list for which there is nothing left to do. What is paused, or could still be
    /// finished, stays.
    pub fn clear_finished(self: &Arc<Self>) {
        self.clear(|_| true);
    }

    /// The same for some of them. Returns whether there were any.
    pub fn clear(self: &Arc<Self>, is_selected: impl Fn(&Arc<Transfer>) -> bool) -> bool {
        let mut transfers = lock(&self.transfers).clone();
        transfers.retain(|transfer| transfer.is_clearable() && is_selected(transfer));
        let is_any = !transfers.is_empty();
        self.forget(transfers);
        is_any
    }

    fn forget(self: &Arc<Self>, forgotten: Vec<Arc<Transfer>>) {
        if forgotten.is_empty() {
            return;
        }
        let is_forgotten = |id| forgotten.iter().any(|transfer| transfer.id() == id);
        lock(&self.transfers).retain(|transfer| !is_forgotten(transfer.id()));
        let queue = self.clone();
        detach(async move {
            for transfer in forgotten {
                // It may still be on its way to being over.
                let mut is_over = transfer.queued().is_over();
                let _ = is_over.wait_for(|is_over| *is_over).await;
                queue.abandon(&transfer, transfer.items()).await;
                queue.store.remove_transfer(transfer.id());
                queue.drop_baggage(&transfer);
            }
        });
        self.release_clients();
        self.changed();
    }

    // Cleaning up

    /// Nobody goes on with these, so what there is of files that are not complete has to go.
    async fn abandon(self: &Arc<Self>, transfer: &Arc<Transfer>, items: Vec<Arc<Item>>) {
        let ids: Vec<_> = items.iter().filter_map(|item| item.kept_id()).collect();
        if ids.is_empty() {
            return;
        }
        let server = lock(&transfer.queued().control).server.clone();
        let text = serde_json::to_string(&server).unwrap_or_default();
        for (id, part) in self.store.give_up(ids, text).await {
            let item = items.iter().find(|item| item.kept_id() == Some(id));
            if let Some(part) = item.and_then(|item| Part::from_bytes(&part, &item.base()))
                && let Err(error) = part.discard(None).await
            {
                tracing::warn!(%error, "left an unfinished download behind");
            }
        }
        if let Some(client) = transfer.client_link().get() {
            self.sweep(&client, &server);
        }
    }

    async fn abandon_cancelled(self: &Arc<Self>, transfer: &Arc<Transfer>) {
        let mut items = transfer.items();
        items.retain(|item| matches!(item.state(), State::Cancelled));
        self.abandon(transfer, items).await;
    }

    /// Removes what is left on a server of uploads that nobody goes on with, now that there is a connection.
    fn sweep(self: &Arc<Self>, client: &Arc<Client>, server: &ServerRef) {
        if !client.is_established() || client.is_closed() {
            return;
        }
        let (queue, client, server) = (self.clone(), client.clone(), server.clone());
        detach(async move {
            let _turn = queue.is_sweeping.lock().await;
            for leftover in queue.store.leftovers().await {
                let is_there = serde_json::from_str::<ServerRef>(&leftover.server)
                    .is_ok_and(|other| other.is_same(&server));
                if !is_there {
                    continue;
                }
                let part = Part::from_bytes(&leftover.part, Path::new(""));
                let result = match part {
                    Some(part) => unattended(part.discard(Some(client.session()))).await.0,
                    None => Ok(()),
                };
                match result {
                    Err(error) if error.is_transient() => return,
                    Err(error) => tracing::warn!(%error, "left an unfinished upload behind"),
                    Ok(()) => {}
                }
                queue.store.remove_leftover(leftover.id);
            }
        });
    }

    fn drop_baggage(&self, transfer: &Transfer) {
        let baggage = std::mem::take(&mut lock(&transfer.queued().control).baggage);
        if baggage.is_empty() {
            return;
        }
        self.store.drop_baggage(transfer.id());
        for path in baggage {
            // Never anything that belongs to the user.
            let is_staged = self.staging.as_ref().is_some_and(|staging| {
                path != *staging
                    && path.starts_with(staging)
                    && !path.components().any(|part| part == std::path::Component::ParentDir)
            });
            if !is_staged {
                continue;
            }
            detach(async move {
                let removed = match tokio::fs::symlink_metadata(&path).await {
                    Ok(found) if found.is_dir() => tokio::fs::remove_dir_all(&path).await,
                    Ok(_) => tokio::fs::remove_file(&path).await,
                    Err(_) => Ok(()),
                };
                if let Err(error) = removed {
                    tracing::warn!(path = %path.display(), %error, "left a temporary file behind");
                }
            });
        }
    }

    /// Temporary files of the app that transfers still need. Whoever cleans up has to leave these alone.
    /// `None` if there may be others, in which case nothing should be cleaned up.
    pub async fn baggage(&self) -> Option<Vec<PathBuf>> {
        self.loaded().await;
        let paths = self.store.baggage().await?;
        paths.iter().map(|path| self.roots.path(path)).collect()
    }

    /// Stops everything because the app is about to end, for up to as long as `limit`. All of it goes on the
    /// next time, unless it was paused.
    pub async fn close(&self, limit: Duration) {
        self.is_closing.store(true, SeqCst);
        self.each(|transfer| {
            if transfer.is_active() {
                transfer.queued().hold(transfer);
            }
        });
        let stopped = async {
            while lock(&self.transfers).iter().any(|transfer| transfer.is_active()) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            // Partial downloads are written to the disk first.
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        if tokio::time::timeout(limit, stopped).await.is_err() {
            tracing::warn!("ended before everything had stopped");
        }
        let _ = tokio::time::timeout(limit, self.store.close()).await;
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        let _runtime = enter();
        lock(&self.clients).clear();
    }
}

impl Control {
    fn new(server: ServerRef, source: Option<ServerRef>) -> Self {
        Self {
            phase: Phase::Queued,
            wish: None,
            is_filling: false,
            is_started: false,
            position: 0,
            is_prioritized: false,
            failures: 0,
            done: (0, 0),
            is_attended: false,
            has_consent: false,
            pending_server: None,
            approved_server: None,
            needs_user: false,
            stop: CancellationToken::new(),
            ended: None,
            trouble: None,
            unreachable: None,
            server,
            source,
            answer: None,
            baggage: Vec::new(),
        }
    }

    /// It was told to wait, but is wanted again before it got to do so. Nobody has consented to anything by
    /// that. Returns whether this changes anything.
    fn go_on_after_hold(&mut self) -> bool {
        let is_held = matches!(self.wish, Some(Wish::Hold));
        if is_held {
            self.wish = Some(Wish::GoOn);
            self.has_consent = false;
        }
        is_held
    }

    fn servers(&self) -> impl Iterator<Item = ServerRef> + use<> {
        let source = self.source.clone();
        [Some(self.server.clone()), source].into_iter().flatten()
    }
}

impl Queued {
    pub(crate) fn new_id(&self) -> u64 {
        self.queue.upgrade().map_or(0, |queue| queue.new_id())
    }

    pub(crate) fn keep(&self, id: i64, seed: u64, has_begun: bool) -> KeptItem {
        KeptItem::new(self.store.clone(), self.id as i64, self.roots.clone(), id, seed, has_begun)
    }

    pub(crate) fn roots(&self) -> &Roots {
        &self.roots
    }

    pub(crate) fn is_over(&self) -> watch::Receiver<bool> {
        self.is_over.subscribe()
    }

    pub(crate) fn changed(&self) {
        if let Some(queue) = self.queue.upgrade() {
            queue.changed();
            // There may be room for something else while the user is thinking.
            queue.pump();
        }
    }

    fn save(&self) {
        let control = lock(&self.control);
        let details = Details {
            direction: self.direction,
            place: self.place.clone(),
            server: control.server.clone(),
            source: control.source.clone(),
            answer: control.answer,
        };
        self.store.save_transfer(TransferRecord {
            id: self.id as i64,
            position: control.position,
            is_prioritized: control.is_prioritized,
            phase: match control.phase {
                Phase::Ended => ENDED,
                _ if control.is_filling => FILLING,
                Phase::Paused => PAUSED,
                _ if control.wish == Some(Wish::Pause) => PAUSED,
                _ => ACTIVE,
            },
            ended: control.ended.map(seconds),
            details: serde_json::to_string(&details).unwrap_or_default(),
            baggage: Vec::new(),
        });
    }

    pub(crate) fn answered(&self, resolution: Resolution) {
        lock(&self.control).answer = Some(resolution);
        self.save();
    }

    /// Something was added to it.
    pub(crate) fn added(&self, transfer: &Arc<Transfer>, item: &Arc<Item>) {
        let is_started = {
            let mut control = lock(&self.control);
            if control.phase == Phase::Ended {
                control.phase = Phase::Queued;
                control.ended = None;
                self.is_over.send_replace(false);
            }
            control.phase == Phase::Running && control.is_started
        };
        match is_started {
            true => transfer.start(item.clone()),
            false => self.changed(),
        }
    }

    /// Checked while holding the item's cancellation lock. Any later pause must
    /// therefore cancel the new token, and an earlier pause prevents starting.
    pub(crate) fn may_start(&self) -> bool {
        let control = lock(&self.control);
        control.phase == Phase::Running && !control.stop.is_cancelled()
    }

    pub(crate) fn is_busy(&self, transfer: &Transfer) -> bool {
        lock(&self.control).phase == Phase::Running || transfer.has_running()
    }

    /// Whether it was stopped by the system or the connection, and goes on as soon as it is told to.
    pub(crate) fn is_held(&self) -> bool {
        matches!(lock(&self.control).phase, Phase::Waiting { .. })
    }

    /// Does the work of an item, without asking the user anything they do not expect.
    pub(crate) async fn without_asking(&self, work: impl Future<Output = State>) -> State {
        if lock(&self.control).is_attended {
            return work.await;
        }
        let (state, needs_user) = unattended(work).await;
        if needs_user && matches!(state, State::Failed(_) | State::Cancelled) {
            lock(&self.control).needs_user = true;
            return State::Interrupted;
        }
        state
    }

    /// Stops what is going on, if anything.
    fn stop(&self, transfer: &Transfer, wish: Wish, otherwise: Phase) {
        {
            let mut control = lock(&self.control);
            // What the user has paused stays paused, also if it has not got to that yet.
            let is_settled = control.wish == Some(Wish::Pause)
                || matches!(
                    control.phase,
                    Phase::Paused | Phase::Asking(Need::Consent | Need::Server)
                );
            if wish == Wish::Hold && is_settled {
                return;
            }
            match control.phase {
                Phase::Ended => return,
                Phase::Running => {
                    control.wish = Some(wish);
                    control.stop.cancel();
                }
                _ => control.phase = otherwise,
            }
        }
        self.save();
        transfer.suspend_items();
        self.changed();
    }

    pub(crate) fn hold(&self, transfer: &Transfer) {
        self.stop(transfer, Wish::Hold, Phase::Waiting { until: None, is_held: true });
    }

    /// Everything of it was cancelled, and what is still going on is about to end.
    pub(crate) fn cancelled(&self, transfer: &Arc<Transfer>) {
        let is_ended = {
            let mut control = lock(&self.control);
            control.wish = None;
            control.stop.cancel();
            let is_ended = !matches!(control.phase, Phase::Running | Phase::Ended);
            if is_ended {
                self.end(&mut control);
            }
            is_ended
        };
        if is_ended {
            self.save();
            self.clean_up(transfer, Duration::ZERO);
            self.changed();
        }
    }

    fn end(&self, control: &mut Control) {
        control.phase = Phase::Ended;
        control.ended = Some(SystemTime::now());
        (control.is_attended, control.has_consent) = (false, false);
        self.is_over.send_replace(true);
    }

    fn clean_up(&self, transfer: &Arc<Transfer>, after: Duration) {
        let Some(queue) = self.queue.upgrade() else { return };
        let transfer = transfer.clone();
        detach(async move {
            tokio::time::sleep(after).await;
            queue.abandon_cancelled(&transfer).await;
            queue.release_clients();
        });
    }

    /// Works out what comes next once nothing is going on any more. Returns whether that is nothing.
    pub(crate) fn settle(&self, transfer: &Arc<Transfer>, halt: Option<Halt>) -> bool {
        let Some(queue) = self.queue.upgrade() else { return true };
        let rules = *lock(&queue.rules);
        if let Some(Halt::Failed(error)) = &halt {
            transfer.fail_open(error);
        }
        let mut wake = None;
        let mut lost = None;
        let is_over = {
            let mut control = lock(&self.control);
            if control.phase != Phase::Running || transfer.has_running() {
                return false;
            }
            let wish = control.wish.take();
            let needs_user = std::mem::take(&mut control.needs_user);
            control.is_started = false;
            let mut later = |control: &mut Control| {
                if !rules.retry {
                    if let Some(error) = &control.trouble {
                        transfer.fail_open(error);
                    }
                    return Phase::Ended;
                }
                let totals = transfer.totals();
                let done = (totals.files_done, totals.bytes_done);
                if done > control.done {
                    control.failures = 0;
                }
                control.done = control.done.max(done);
                control.failures += 1;
                let is_worth_it = control.failures <= AUTOMATIC_RETRIES;
                wake = is_worth_it.then(|| Instant::now() + delay(control.failures));
                Phase::Waiting { until: wake, is_held: false }
            };
            let phase = match (wish, halt) {
                _ if !transfer.has_open() => Phase::Ended,
                (Some(Wish::Pause), _) => Phase::Paused,
                (Some(Wish::GoOn), _) => Phase::Queued,
                (Some(Wish::Hold), _) => Phase::Waiting { until: None, is_held: true },
                (None, Some(Halt::Need(need))) => Phase::Asking(need),
                (None, Some(Halt::Lost(error, server))) => {
                    control.trouble = Some(error);
                    let phase = later(&mut control);
                    if let Phase::Waiting { until, .. } = phase {
                        control.unreachable = Some((*server).clone());
                        lost = Some((server, until, control.failures));
                    }
                    phase
                }
                _ if needs_user => Phase::Asking(Need::SignIn),
                _ if transfer.items().iter().any(|item| item.needs_consent()) => {
                    Phase::Asking(Need::Consent)
                }
                // Something was added just now.
                _ if transfer.has_waiting() => Phase::Queued,
                _ => {
                    control.trouble = transfer.last_trouble();
                    later(&mut control)
                }
            };
            control.phase = phase;
            control.approved_server = None;
            if phase != Phase::Asking(Need::Server) {
                control.pending_server = None;
            }
            if wish != Some(Wish::GoOn) {
                (control.is_attended, control.has_consent) = (false, false);
            }
            if phase == Phase::Ended {
                self.end(&mut control);
            }
            phase == Phase::Ended
        };
        self.save();
        if let Some((server, until, failures)) = lost {
            queue.unreachable(&server, until, failures);
        }
        match is_over && transfer.was_cancelled() {
            true => self.clean_up(transfer, CLEANING_UP),
            false => queue.release_clients(),
        }
        // What was cancelled can be tried again, which takes the files that it is about.
        if is_over && !transfer.can_retry() {
            queue.drop_baggage(transfer);
        }
        queue.pump_at(wake);
        self.changed();
        is_over
    }

    /// A manual retry confirms a changed address only if that was the pending question.
    pub(crate) fn retry(&self, transfer: &Arc<Transfer>, is_automatic: bool) -> Vec<usize> {
        let mut control = lock(&self.control);
        if is_automatic && control.phase == Phase::Running {
            if control.go_on_after_hold() {
                drop(control);
                self.save();
                self.changed();
            }
            return Vec::new();
        }
        if control.phase == Phase::Running {
            if control.wish.is_some() {
                control.wish = Some(Wish::GoOn);
                (control.is_attended, control.has_consent) = (true, true);
                drop(control);
                self.save();
                self.changed();
            }
            return Vec::new();
        }
        let is_possible = match is_automatic {
            true => matches!(control.phase, Phase::Waiting { .. }),
            false => control.phase != Phase::Running,
        };
        if !is_possible {
            return Vec::new();
        }
        let selected = transfer.select(is_automatic, control.phase == Phase::Ended);
        if selected.is_empty() {
            return selected;
        }
        if !is_automatic {
            if control.phase == Phase::Asking(Need::Server) {
                control.approved_server = control.pending_server.take();
            }
            (control.is_attended, control.has_consent) = (true, true);
        }
        control.phase = Phase::Queued;
        control.failures = 0;
        control.ended = None;
        drop(control);
        self.is_over.send_replace(false);
        self.save();
        self.changed();
        selected
    }
}

/// What is different about transfers in a queue. For all others, most of this makes no difference.
impl Transfer {
    fn queued(&self) -> &Queued {
        self.queued.as_ref().expect("only the queue does this, with what is in there")
    }

    /// Stays the same after starting again. 0 for one that is not in the queue.
    pub fn id(&self) -> u64 {
        self.queued.as_ref().map_or(0, |queued| queued.id)
    }

    pub fn direction(&self) -> Option<Direction> {
        self.queued.as_ref().map(|queued| queued.direction)
    }

    /// Where things are going to, for display.
    pub fn place(&self) -> &str {
        self.queued.as_ref().map_or("", |queued| &queued.place)
    }

    pub fn server(&self) -> Option<ServerRef> {
        self.queued.as_ref().map(|queued| lock(&queued.control).server.clone())
    }

    /// Where things come from, if that is another server.
    pub fn source(&self) -> Option<ServerRef> {
        lock(&self.queued.as_ref()?.control).source.clone()
    }

    pub fn is_prioritized(&self) -> bool {
        self.queued.as_ref().is_some_and(|queued| lock(&queued.control).is_prioritized)
    }

    /// When it was over.
    pub fn ended_at(&self) -> Option<SystemTime> {
        lock(&self.queued.as_ref()?.control).ended
    }

    pub fn status(&self) -> Status {
        let phase = self.queued.as_ref().map(|queued| {
            let control = lock(&queued.control);
            (control.phase, matches!(control.wish, Some(Wish::Pause | Wish::Hold)))
        });
        match phase {
            Some((Phase::Queued, _)) => Status::Queued,
            Some((Phase::Running, true)) => Status::Pausing,
            Some((Phase::Waiting { .. }, _)) => Status::WaitingForConnection,
            Some((Phase::Asking(_), _)) => Status::WaitingForUser,
            Some((Phase::Paused, _)) => Status::Paused,
            None | Some((Phase::Running | Phase::Ended, _)) if self.is_active() => {
                let totals = self.totals();
                match self.is_only_asking() {
                    true => Status::WaitingForUser,
                    false
                        if !totals.counted && totals.bytes_done == 0 && totals.files_done == 0 =>
                    {
                        Status::Preparing
                    }
                    false => Status::Transferring,
                }
            }
            _ if self.has_open() || !self.problems().is_empty() => Status::Failed,
            _ if self.was_cancelled() => Status::Cancelled,
            _ => Status::Completed,
        }
    }

    /// What the user has to do, if it is waiting for them.
    pub fn need(&self) -> Option<Need> {
        let phase = self.queued.as_ref().map(|queued| lock(&queued.control).phase);
        match phase {
            Some(Phase::Asking(need)) => Some(need),
            _ => self.is_asking().then_some(Need::Conflict),
        }
    }

    /// Whether it goes on without the user, or is about to ask them something.
    pub fn is_under_way(&self) -> bool {
        match self.status() {
            Status::Queued | Status::Preparing | Status::Transferring | Status::Pausing => true,
            Status::WaitingForUser => self.need() == Some(Need::Conflict),
            _ => false,
        }
    }

    /// Whether it waits for something that the user need not wait for.
    pub fn can_go_on(&self) -> bool {
        match self.status() {
            Status::Paused | Status::Pausing | Status::WaitingForConnection => true,
            Status::WaitingForUser => self.need() != Some(Need::Conflict),
            _ => false,
        }
    }

    /// Why it does not go on right now, in a sentence.
    pub fn trouble(&self) -> Option<String> {
        let control = lock(&self.queued.as_ref()?.control);
        match control.phase {
            Phase::Waiting { .. } | Phase::Asking(_) => {
                control.trouble.as_ref().map(|error| error.message.clone())
            }
            _ => None,
        }
    }

    /// How long until it tries again by itself.
    pub fn retries_in(&self) -> Option<Duration> {
        match lock(&self.queued.as_ref()?.control).phase {
            Phase::Waiting { until, .. } => Some(until?.saturating_duration_since(Instant::now())),
            _ => None,
        }
    }

    /// Everything was added, so it can begin when it is its turn. Until then, nothing of it does.
    pub fn ready(self: &Arc<Self>) {
        let Some(queued) = &self.queued else { return };
        if !std::mem::take(&mut lock(&queued.control).is_filling) {
            return;
        }
        if !self.has_items() {
            queued.cancelled(self);
        } else {
            queued.save();
        }
        queued.changed();
    }

    pub fn can_pause(&self) -> bool {
        self.queued.is_some()
            && !matches!(
                self.status(),
                Status::Pausing
                    | Status::Paused
                    | Status::Failed
                    | Status::Completed
                    | Status::Cancelled
            )
    }

    /// Stays like this until the user wants it to go on, even if the app is started again.
    pub fn pause(self: &Arc<Self>) {
        if let Some(queued) = &self.queued {
            queued.stop(self, Wish::Pause, Phase::Paused);
        }
    }

    /// Goes on with what is paused or waiting, for the user.
    pub fn resume(self: &Arc<Self>) {
        self.retry(false);
    }

    /// Whether there is nothing left to do about it, or the user does not want it any more.
    pub fn is_clearable(&self) -> bool {
        self.is_over()
            && !self.is_active()
            && !self.has_open()
            && (!self.can_retry() || self.status() == Status::Cancelled)
    }

    /// A temporary file or folder that is only there for this, and goes when it is over. It has to be in the
    /// folder for that, see [`Queue::open`].
    pub fn add_baggage(&self, path: PathBuf) {
        if let Some(queued) = &self.queued {
            queued.store.add_baggage(queued.id, queued.roots.text(&path));
            lock(&queued.control).baggage.push(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_longer_every_time() {
        let delays: Vec<_> = [1, 2, 3, 8, 30].map(|n| delay(n).as_secs()).into();
        assert_eq!(delays, [5, 10, 20, 600, 600]);
    }
}
