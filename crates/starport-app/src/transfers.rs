use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering::SeqCst},
    },
    time::{Duration, Instant, SystemTime},
};

use async_trait::async_trait;
use starport_client::{
    ConflictAnswer, Conflicts, Direction, HostClient, Item, Need, Progress, Queue, QueueHost,
    Resolution, Roots, Rules, ServerRef, State, Status as Phase, Work, detach, summary,
    without_path,
};
use starport_core::{Existing, RemotePath, Totals};
use starport_text::text;

use crate::{
    App, Change, Choice, Connection, FileItem, Question, SavedServer, Style, WeakApp, display_name,
    lock,
};

/// How often to report progress.
const BEAT: Duration = Duration::from_millis(200);
/// Folders are looked at again while things are still arriving, but not after each of a thousand
/// files.
const REPORT: Duration = Duration::from_secs(2);
/// A lot can happen at once, and nobody can read that fast.
const PAUSE: Duration = Duration::from_millis(30);
/// Those that are not in the queue count from here, which the queue will not get to.
const FIRST_DIRECT_ID: u64 = 1 << 62;

/// Things copied or deleted by one action of the user, such as dropping five files.
pub struct Transfer {
    pub id: u64,
    pub direction: Direction,
    /// Where things are going to, or being deleted from, for display.
    pub place: String,
    /// Both ends, for what is not in the queue: where things are going to, if that is a server, and the
    /// other server, if things come from one.
    direct: Option<(Arc<Connection>, Option<Arc<Connection>>)>,
    group: Arc<starport_client::Transfer>,
    app: WeakApp,
    times: Mutex<Times>,
}

struct Times {
    started: Instant,
    /// Unknown while it is active.
    ended: Option<SystemTime>,
}

impl Times {
    fn new() -> Self {
        Self { started: Instant::now(), ended: None }
    }
}

/// Asks what to do with something whose name is taken, for what is not in the queue.
struct Asking {
    id: u64,
    app: WeakApp,
}

#[async_trait]
impl Conflicts for Asking {
    async fn resolve(&self, index: usize) -> ConflictAnswer {
        match self.app.get() {
            Some(app) => app.resolve(self.id, index).await,
            None => STOP,
        }
    }
}

const STOP: ConflictAnswer = ConflictAnswer { resolution: Resolution::Stop, for_all: false };

/// What the queue needs to know, and tells.
struct Host(WeakApp);

#[async_trait]
impl QueueHost for Host {
    async fn client(&self, server: ServerRef) -> Option<HostClient> {
        let app = self.0.get()?;
        let saved = app.known_server(&server)?;
        if let Some(connection) = app.connection(saved.id) {
            return Some(HostClient {
                server: app.server_ref(&connection.server()),
                client: connection.client().clone(),
                is_only_for_transfers: false,
            });
        }
        // Nobody else gets to see this one, so there is nothing in the sidebar that the user has not opened.
        let connection = Connection::new(saved.clone(), &app).ok()?;
        Some(HostClient {
            server: app.server_ref(&saved),
            client: connection.client().clone(),
            is_only_for_transfers: true,
        })
    }

    async fn resolve(
        &self,
        transfer: Arc<starport_client::Transfer>,
        item: usize,
    ) -> ConflictAnswer {
        match self.0.get() {
            Some(app) => app.resolve(transfer.id(), item).await,
            None => STOP,
        }
    }

    fn ended(&self, transfer: Arc<starport_client::Transfer>, item: Arc<Item>, is_over: bool) {
        if let Some(app) = self.0.get()
            && let Some(transfer) = app.transfer(transfer.id())
        {
            app.ended(&item, &transfer, is_over);
        }
    }

    fn changed(&self) {
        if let Some(app) = self.0.get() {
            app.queue_changed();
        }
    }
}

/// Something in a transfer, for whoever wants to know all about it.
#[derive(Debug, Clone, PartialEq)]
pub struct Part {
    /// To be used with [`Transfer::cancel_item`], if it can be left out on its own.
    pub item: Option<usize>,
    pub name: String,
    pub status: crate::Status,
    pub is_done: bool,
}

/// Some of what is in a transfer. The most interesting comes first.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Parts {
    pub parts: Vec<Part>,
    /// How many files there are that are not mentioned.
    pub others: u64,
}

impl Transfer {
    fn question(&self, item: &Item, is_only: bool) -> Question {
        let (replace, detail) = match item.is_folder {
            true => (text!("Merge"), text!("Merging replaces only files with matching names.")),
            false => (text!("Replace"), text!("“Keep Both” renames the incoming file.")),
        };
        Question {
            server: self.server(),
            title: text!(
                "“{item}” already exists in “{place}”",
                item = item.name,
                place = self.place
            ),
            detail,
            fingerprint: None,
            choices: vec![
                Choice::new(&replace, Style::Destructive),
                Choice::new(&text!("Keep Both"), Style::Suggested),
                Choice::new(&if is_only { text!("Cancel") } else { text!("Skip") }, Style::Plain),
            ],
            option: (!is_only).then(|| text!("Apply to all conflicts")),
        }
    }

    /// Where things go to, or come from if they go nowhere else.
    pub fn server(&self) -> SavedServer {
        if let Some((connection, _)) = &self.direct {
            return connection.server();
        }
        self.server_at(self.group.server())
    }

    /// The connection to that, if it is open.
    pub fn connection(&self) -> Option<Arc<Connection>> {
        match &self.direct {
            Some((connection, _)) => Some(connection.clone()),
            None => self.app.get()?.connection_to(&self.group.server()?),
        }
    }

    /// The other server, if things come from one.
    pub fn source(&self) -> Option<SavedServer> {
        match &self.direct {
            Some((_, source)) => Some(source.as_ref()?.server()),
            None => Some(self.server_at(Some(self.group.source()?))),
        }
    }

    fn server_at(&self, server: Option<ServerRef>) -> SavedServer {
        let Some(server) = server else { return SavedServer::default() };
        let known = self.app.get().and_then(|app| app.known_server(&server));
        known.unwrap_or_else(|| SavedServer::from(&server))
    }

    /// Whether anything goes to this server, or comes from it. That includes what is done there in sudo mode.
    pub fn involves(&self, connection: &Arc<Connection>) -> bool {
        if let Some((target, source)) = &self.direct {
            let is_it = |end: &Arc<Connection>| {
                Arc::ptr_eq(connection, end)
                    || end.sudo().is_some_and(|ordinary| Arc::ptr_eq(connection, ordinary))
            };
            return is_it(target) || source.as_ref().is_some_and(is_it);
        }
        let address = connection.server().address();
        let is_it = |server: ServerRef| server.address.is_same_connection(&address);
        connection.sudo().is_none()
            && [self.group.server(), self.group.source()].into_iter().flatten().any(is_it)
    }

    // State

    pub fn items(&self) -> Vec<Arc<Item>> {
        self.group.items()
    }

    /// Something is going on right now.
    pub fn is_active(&self) -> bool {
        self.group.is_active()
    }

    /// Nothing is going to happen any more, unless the user wants it to.
    pub fn is_over(&self) -> bool {
        !self.is_active() && self.group.is_over()
    }

    pub fn phase(&self) -> Phase {
        self.group.status()
    }

    pub fn need(&self) -> Option<Need> {
        self.group.need()
    }

    /// Whether the server is still there, whatever its address is.
    pub(crate) fn app_knows_server(&self) -> bool {
        let app = self.app.get().zip(self.group.server());
        app.is_some_and(|(app, server)| app.known_server(&server).is_some())
    }

    /// Why it does not go on right now.
    pub(crate) fn trouble(&self) -> Option<String> {
        self.group.trouble()
    }

    pub(crate) fn retries_in(&self) -> Option<Duration> {
        self.group.retries_in()
    }

    /// Everything that did not work out, in sentences.
    pub fn problems(&self) -> Vec<String> {
        self.group.problems()
    }

    /// Whether there is nothing to show for it at all.
    pub fn has_failed(&self) -> bool {
        self.group.has_failed()
    }

    pub fn was_cancelled(&self) -> bool {
        self.group.was_cancelled()
    }

    pub fn can_retry(&self) -> bool {
        self.group.can_retry()
    }

    pub fn can_pause(&self) -> bool {
        self.group.can_pause()
    }

    /// Whether it waits for something that the user need not wait for.
    pub fn can_resume(&self) -> bool {
        self.group.can_go_on()
    }

    /// Whether the user can change when it begins.
    pub fn can_be_moved(&self) -> bool {
        self.direct.is_none() && !self.is_over() && !self.is_active()
    }

    pub fn is_prioritized(&self) -> bool {
        self.group.is_prioritized()
    }

    /// Whether [`App::clear_finished_transfers`] takes it off the list.
    pub fn is_clearable(&self) -> bool {
        match self.direct {
            Some(_) => !self.is_active(),
            None => self.group.is_clearable(),
        }
    }

    fn ended_at(&self) -> Option<SystemTime> {
        self.group.ended_at().or(lock(&self.times).ended)
    }

    /// What the server did not permit, once everything is over.
    pub fn denied(&self) -> Vec<Arc<Item>> {
        self.group.denied().into_iter().filter_map(|index| self.group.item(index)).collect()
    }

    /// Waits for all of it to be over, one way or another.
    pub async fn ended(&self) {
        for item in self.items() {
            item.ended().await;
        }
    }

    pub fn totals(&self) -> Totals {
        self.group.totals()
    }

    pub fn progress(&self) -> Progress {
        self.group.progress()
    }

    pub fn saved_files(&self) -> Vec<PathBuf> {
        self.group.saved_files()
    }

    /// Up to `most` things that are in it: files if it is a single folder, and otherwise whatever the user
    /// has picked.
    pub async fn parts(self: Arc<Self>, most: usize) -> Parts {
        let items = self.items();
        if let [item] = &items[..]
            && item.is_folder
        {
            return self.files(item, most).await;
        }
        let rank = |item: &Arc<Item>| match item.state() {
            State::Running => 0,
            State::Failed(_) => 1,
            State::Done { problems, .. } if !problems.is_empty() => 1,
            State::Waiting | State::Interrupted => 2,
            _ => 3,
        };
        let mut ranked: Vec<_> = items.iter().map(|item| (rank(item), item)).collect();
        ranked.sort_by_key(|(rank, _)| *rank);
        let others = ranked.len().saturating_sub(most) as u64;
        let parts = ranked.into_iter().take(most).map(|(rank, item)| {
            let state = item.state();
            let is_open = matches!(state, State::Running | State::Waiting | State::Interrupted);
            let status = crate::words::part_status(&item.name, &state, &item.totals());
            Part {
                item: is_open.then_some(item.index()),
                name: item.name.clone(),
                status,
                is_done: rank == 3,
            }
        });
        Parts { parts: parts.collect(), others }
    }

    async fn files(&self, item: &Item, most: usize) -> Parts {
        let files = item.files(0, most).await;
        let current = files.current.into_iter().map(|file| Part {
            item: None,
            status: crate::words::file_status(&file.path, file.done, file.size),
            name: file.path,
            is_done: false,
        });
        let problems = files.problems.iter().map(|problem| Part {
            item: None,
            name: problem.path.clone(),
            status: crate::Status {
                title: problem.path.clone(),
                detail: match summary(problem) {
                    text if text.starts_with(&problem.path) => {
                        without_path(&problem.error.message, &problem.path).to_owned()
                    }
                    text => text,
                },
                progress: None,
                is_problem: true,
            },
            is_done: false,
        });
        let done = files.done.into_iter().map(|path| Part {
            item: None,
            status: crate::words::file_done(&path),
            name: path,
            is_done: true,
        });
        let parts: Vec<_> = current.chain(problems).chain(done).take(most).collect();
        let others = item.totals().files.saturating_sub(parts.len() as u64);
        Parts { parts, others }
    }

    // Control

    pub fn cancel(&self) {
        self.group.cancel();
    }

    /// Leaves out one of the things in it.
    pub fn cancel_item(&self, item: usize) {
        self.group.cancel_item(item);
    }

    /// Stays like this until the user wants it to go on, even if the app is started again.
    pub fn pause(&self) {
        self.group.pause();
    }

    /// Picks up where it ended.
    pub fn retry(&self) {
        *lock(&self.times) = Times::new();
        if !self.group.retry(false).is_empty()
            && let Some(app) = self.app.get()
        {
            app.transfers_changed();
        }
    }
}

/// All transfers.
#[derive(Default)]
pub struct Center {
    queue: OnceLock<Arc<Queue>>,
    /// What there is to say here about those in the queue.
    known: Mutex<HashMap<u64, Arc<Transfer>>>,
    /// Those that end with the app: deleting things, whatever goes on as root, and what other apps ask for.
    /// Latest first.
    direct: Mutex<Vec<Arc<Transfer>>>,
    last_id: AtomicU64,
    /// Folders on servers that need to be looked at again.
    touched: Mutex<Vec<(Arc<Connection>, RemotePath)>>,
    is_beating: Mutex<bool>,
    is_told: AtomicBool,
    /// Goes up whenever it is worked out anew when to clear something.
    tidied: AtomicU64,
}

impl Center {
    pub(crate) fn queue(&self) -> &Arc<Queue> {
        self.queue.get().expect("it is opened along with the app")
    }

    /// Only those that do not go on later.
    pub fn cancel_direct(&self, connection: Option<&Arc<Connection>>) {
        for transfer in lock(&self.direct).iter() {
            if connection.is_none_or(|connection| transfer.involves(connection)) {
                transfer.cancel();
            }
        }
    }

    fn report(&self) {
        for (connection, folder) in std::mem::take(&mut *lock(&self.touched)) {
            connection.changed(folder);
        }
    }
}

impl From<&ServerRef> for SavedServer {
    fn from(server: &ServerRef) -> Self {
        let id = server.id.parse().unwrap_or_else(|_| uuid::Uuid::new_v4());
        Self { id, name: server.name.clone(), ..Self::default() }.at(server.address.clone())
    }
}

impl App {
    pub(crate) fn open_queue(&self, folder: &Path) {
        let rules = Rules::from(&self.settings());
        let host = Arc::new(Host(self.downgrade()));
        let queue = Queue::open(Some(folder), Roots::default(), None, rules, host);
        let _ = self.0.transfers.queue.set(queue);
    }

    /// What the queue remembers a server by.
    pub(crate) fn server_ref(&self, server: &SavedServer) -> ServerRef {
        let is_saved = self.server(server.id).is_some();
        let id = if is_saved { server.id.to_string() } else { String::new() };
        ServerRef { id, name: server.title().to_owned(), address: server.address() }
    }

    /// The server as it is now. `None` if it was removed.
    fn known_server(&self, server: &ServerRef) -> Option<SavedServer> {
        if let Ok(id) = server.id.parse() {
            return self.server(id);
        }
        // It was never saved, so there is only what the user has entered back then.
        let open = self.connection_to(server).map(|connection| connection.server());
        Some(open.unwrap_or_else(|| server.into()))
    }

    fn connection_to(&self, server: &ServerRef) -> Option<Arc<Connection>> {
        let is_it = |c: &Arc<Connection>| c.server().address().is_same_connection(&server.address);
        self.connections().into_iter().find(is_it)
    }

    /// What is going on comes first, then what is next, and then what is over, with the latest first.
    pub fn transfers(&self) -> Vec<Arc<Transfer>> {
        let center = &self.0.transfers;
        let groups = center.queue().transfers();
        let mut all: Vec<_> = {
            let mut known = lock(&center.known);
            known.retain(|id, _| groups.iter().any(|group| group.id() == *id));
            let known = groups.into_iter().map(|group| {
                let wrap = || Arc::new(Transfer::of(group.clone(), self.downgrade()));
                known.entry(group.id()).or_insert_with(wrap).clone()
            });
            known.collect()
        };
        all.splice(0..0, lock(&center.direct).iter().cloned());
        // Sorting keeps those in order that this says nothing about.
        all.sort_by_cached_key(|transfer| match transfer.is_over() {
            false => (!transfer.is_active(), None),
            true => (true, Some(std::cmp::Reverse(transfer.ended_at()))),
        });
        all
    }

    pub fn transfer(&self, id: u64) -> Option<Arc<Transfer>> {
        self.transfers().into_iter().find(|transfer| transfer.id == id)
    }

    /// Whether anything is going on, or about to.
    pub fn is_transferring(&self) -> bool {
        self.transfers().iter().any(|transfer| transfer.is_active())
    }

    /// Whether there is anything that would not go on the next time.
    pub(crate) fn is_deleting(&self) -> bool {
        lock(&self.0.transfers.direct).iter().any(|transfer| transfer.is_active())
    }

    async fn resolve(&self, id: u64, index: usize) -> ConflictAnswer {
        let Some(transfer) = self.transfer(id) else { return STOP };
        if let Some(resolution) = self.settings().conflicts.resolution() {
            return ConflictAnswer { resolution, for_all: true };
        }
        let items = transfer.items();
        let is_only = items.len() == 1;
        let question = transfer.question(&items[index], is_only);
        let Some(picked) = self.0.host.choose(question).await else { return STOP };
        let resolution = match picked.index {
            0 => Resolution::Replace,
            1 => Resolution::KeepBoth,
            _ if is_only => Resolution::Stop,
            _ => Resolution::Skip,
        };
        ConflictAnswer { resolution, for_all: picked.option }
    }

    fn begin(
        &self,
        direction: Direction,
        connection: &Arc<Connection>,
        source: Option<&Arc<Connection>>,
        place: String,
    ) -> Arc<Transfer> {
        let center = &self.0.transfers;
        let is_root = |connection: &Arc<Connection>| connection.sudo().is_some();
        if direction == Direction::Delete || is_root(connection) || source.is_some_and(is_root) {
            let transfer = self.direct_transfer(direction, connection, source, place);
            lock(&center.direct).insert(0, transfer.clone());
            return transfer;
        }
        let end = |connection: &Arc<Connection>| {
            (self.server_ref(&connection.server()), connection.client().clone())
        };
        let group = center.queue().begin(direction, place, end(connection), source.map(end));
        let transfer = Arc::new(Transfer::of(group, self.downgrade()));
        lock(&center.known).entry(transfer.id).or_insert(transfer).clone()
    }

    fn direct_transfer(
        &self,
        direction: Direction,
        connection: &Arc<Connection>,
        source: Option<&Arc<Connection>>,
        place: String,
    ) -> Arc<Transfer> {
        let id = FIRST_DIRECT_ID + self.0.transfers.last_id.fetch_add(1, SeqCst);
        let app = self.downgrade();
        let asking = Arc::new(Asking { id, app: self.downgrade() });
        let on_end = move |item: &Arc<Item>, is_over| {
            if let Some(app) = app.get()
                && let Some(transfer) = app.transfer(id)
            {
                app.ended(item, &transfer, is_over);
            }
        };
        let client = connection.client().clone();
        Arc::new(Transfer {
            id,
            direction,
            place,
            direct: Some((connection.clone(), source.cloned())),
            group: starport_client::Transfer::new(client, asking, on_end),
            app: self.downgrade(),
            times: Mutex::new(Times::new()),
        })
    }

    pub fn upload(
        &self,
        files: Vec<PathBuf>,
        folder: &RemotePath,
        connection: &Arc<Connection>,
    ) -> Arc<Transfer> {
        let transfer = self.begin(Direction::Upload, connection, None, display_name(folder));
        for local in files {
            let name = local.file_name().unwrap_or(local.as_os_str()).to_string_lossy().into();
            let is_folder = local.is_dir();
            let work = Work::Upload { local, folder: folder.clone(), existing: Existing::Fail };
            transfer.group.add(name, is_folder, work);
        }
        self.begun(transfer)
    }

    /// From `source` into `folder` on another server. To move things, the originals are deleted once
    /// everything has arrived.
    pub fn copy(
        &self,
        files: Vec<(RemotePath, FileItem)>,
        source: &Arc<Connection>,
        folder: &RemotePath,
        connection: &Arc<Connection>,
        is_move: bool,
    ) -> Arc<Transfer> {
        let direction = if is_move { Direction::Move } else { Direction::Copy };
        let transfer = self.begin(direction, connection, Some(source), display_name(folder));
        for (path, item) in files {
            let work = Work::Copy {
                from: source.client().clone().into(),
                path,
                kind: item.kind,
                folder: folder.clone(),
                existing: Existing::Fail,
                is_move,
            };
            transfer.group.add(item.name.clone(), item.is_folder(), work);
        }
        self.begun(transfer)
    }

    /// Into `folder` under the names they have on the server.
    pub fn download(
        &self,
        files: Vec<(RemotePath, FileItem)>,
        connection: &Arc<Connection>,
        folder: &Path,
        existing: Existing,
    ) -> Arc<Transfer> {
        let place = folder.file_name().unwrap_or(folder.as_os_str()).to_string_lossy().into();
        let transfer = self.begin(Direction::Download, connection, None, place);
        let names: Vec<_> =
            files.iter().map(|(_, item)| (item.raw_name.clone(), item.is_folder())).collect();
        let names = starport_core::local_names(folder, &names);
        for ((remote, item), name) in files.into_iter().zip(names) {
            // Only what would be in the way of something else gets another name.
            let local = match name == starport_core::local_name(&item.raw_name) {
                true => folder.join(local_name(&item.raw_name)),
                false => folder.join(name),
            };
            let work = Work::Download { remote, kind: item.kind, local, existing };
            transfer.group.add(item.name.clone(), item.is_folder(), work);
        }
        self.begun(transfer)
    }

    /// Everything was added to it.
    fn begun(&self, transfer: Arc<Transfer>) -> Arc<Transfer> {
        transfer.group.ready();
        self.transfers_changed();
        transfer
    }

    /// A file manager can pause between reads long enough for the user to clear
    /// the previous transfer. Look it up and start the next item under the same
    /// lock as Clear, so a running download is always in the transfer list.
    #[cfg(target_os = "linux")]
    pub(crate) fn download_offered(
        &self,
        group: &Mutex<Option<u64>>,
        connection: &Arc<Connection>,
        remote: RemotePath,
        item: &FileItem,
        local: PathBuf,
    ) -> Arc<Item> {
        let added = {
            let mut id = lock(group);
            let mut transfers = lock(&self.0.transfers.direct);
            let transfer = match transfers.iter().find(|t| Some(t.id) == *id) {
                Some(transfer) => transfer,
                None => {
                    let transfer = self.direct_transfer(
                        Direction::Download,
                        connection,
                        None,
                        text!("another app"),
                    );
                    *id = Some(transfer.id);
                    transfers.insert(0, transfer);
                    &transfers[0]
                }
            };
            // The file is unlinked as soon as the receiving app reads it.
            transfer.group.add(item.name.clone(), false, Work::Fetch { remote, local })
        };
        self.transfers_changed();
        added
    }

    /// For good, so ask first.
    pub fn delete(
        &self,
        files: Vec<(RemotePath, FileItem)>,
        connection: &Arc<Connection>,
    ) -> Arc<Transfer> {
        let place = connection.server().title().to_owned();
        let transfer = self.begin(Direction::Delete, connection, None, place);
        for (path, item) in files {
            let work = Work::Delete { path, kind: item.kind };
            transfer.group.add(item.name.clone(), item.is_folder(), work);
        }
        self.begun(transfer)
    }

    /// Goes on with only what the server did not permit before. `connection` is one that may. This takes
    /// the place of the first attempt, unless there is more to say about that. Does nothing if that is
    /// gone, as it may have been taken care of while the user was being asked.
    pub fn redo_denied(
        &self,
        transfer: &Arc<Transfer>,
        connection: &Arc<Connection>,
    ) -> Option<Arc<Transfer>> {
        let denied = transfer.denied();
        if denied.is_empty() || !self.transfers().iter().any(|known| known.id == transfer.id) {
            return None;
        }
        let retry = self.begin(transfer.direction, connection, None, transfer.place.clone());
        for item in denied {
            retry.group.take_over(&item);
        }
        if transfer.group.was_only_denied() {
            self.forget(transfer);
        }
        Some(self.begun(retry))
    }

    fn forget(&self, transfer: &Transfer) {
        match transfer.direct {
            Some(_) => {
                lock(&self.0.transfers.direct).retain(|known| known.id != transfer.id);
                self.0.host.changed(Change::Transfers);
            }
            None => self.0.transfers.queue().remove(transfer.id),
        }
    }

    /// Takes a transfer off the list, and stops it if it is not over.
    pub fn remove_transfer(&self, transfer: &Transfer) {
        transfer.cancel();
        self.forget(transfer);
    }

    /// Waits until everything from before is there.
    pub async fn transfers_loaded(&self) {
        self.0.transfers.queue().loaded().await;
    }

    pub fn pause_all_transfers(&self) {
        self.0.transfers.queue().pause_all();
    }

    pub fn resume_all_transfers(&self) {
        self.0.transfers.queue().resume_all();
        self.transfers_changed();
    }

    /// Whether to begin with this before anything else.
    pub fn prioritize_transfer(&self, transfer: &Transfer, is_prioritized: bool) {
        self.0.transfers.queue().prioritize(transfer.id, is_prioritized);
    }

    /// Changes which one is next. Without `before`, this is the last.
    pub fn move_transfer(&self, transfer: &Transfer, before: Option<&Transfer>) {
        self.0.transfers.queue().move_before(transfer.id, before.map(|before| before.id));
    }

    /// Stops everything because the app is about to end. Most of it goes on the next time.
    pub async fn stop_transfers(&self) {
        self.0.transfers.cancel_direct(None);
        self.0.transfers.queue().close(Duration::from_secs(3)).await;
    }

    /// Leaves what can still be finished.
    pub fn clear_finished_transfers(&self) {
        lock(&self.0.transfers.direct).retain(|transfer| transfer.is_active());
        self.0.transfers.queue().clear_finished();
        self.0.host.changed(Change::Transfers);
    }

    /// Clears what has been done for as long as the user wants to see it, and comes back for the rest.
    pub(crate) fn tidy_transfers(&self) {
        let turn = self.0.transfers.tidied.fetch_add(1, SeqCst) + 1;
        let Some(delay) = self.settings().clear_transfers.delay() else { return };
        // How much longer this one stays, if it goes by itself at all.
        let left = |transfer: &Transfer| {
            let ended = transfer.ended_at().filter(|_| transfer.group.is_settled())?;
            Some(delay.saturating_sub(ended.elapsed().unwrap_or_default()))
        };
        let (gone, rest): (Vec<_>, Vec<_>) =
            self.transfers().into_iter().partition(|t| left(t) == Some(Duration::ZERO));
        let is_gone = |id| gone.iter().any(|transfer| transfer.id == id);
        lock(&self.0.transfers.direct).retain(|transfer| !is_gone(transfer.id));
        self.0.transfers.queue().clear(|transfer| is_gone(transfer.id()));
        let (is_different, next) =
            (!gone.is_empty(), rest.iter().filter_map(|transfer| left(transfer)).min());
        if is_different {
            self.0.host.changed(Change::Transfers);
        }
        let Some(next) = next else { return };
        let app = self.downgrade();
        detach(async move {
            tokio::time::sleep(next).await;
            if let Some(app) = app.get()
                && app.0.transfers.tidied.load(SeqCst) == turn
            {
                app.tidy_transfers();
            }
        });
    }

    pub fn cancel_all_transfers(&self) {
        self.0.transfers.cancel_direct(None);
        self.0.transfers.queue().cancel_all();
    }

    /// If `is_over`, this was all that was left of it.
    fn ended(&self, item: &Item, transfer: &Arc<Transfer>, is_over: bool) {
        let center = &self.0.transfers;
        let (target, source) = match &transfer.direct {
            Some((target, source)) => (Some(target.clone()), source.clone()),
            // Nobody looks at it if it is not open.
            None => {
                let open = |server: Option<ServerRef>| self.connection_to(&server?);
                (open(transfer.group.server()), open(transfer.group.source()))
            }
        };
        let emptied = source.zip(item.empties().map(|(_, folder)| folder));
        let filled = target.zip(item.changes());
        for (connection, folder) in filled.into_iter().chain(emptied) {
            let mut touched = lock(&center.touched);
            let known = touched
                .iter()
                .any(|(other, path)| Arc::ptr_eq(other, &connection) && *path == folder);
            if !known {
                touched.push((connection, folder));
            }
        }
        if is_over {
            center.report();
            let took = {
                let mut times = lock(&transfer.times);
                times.ended = Some(SystemTime::now());
                times.started.elapsed()
            };
            if !transfer.problems().is_empty() {
                self.0.host.changed(Change::Failed(transfer.clone()));
            } else {
                if !transfer.was_cancelled() && self.settings().is_worth_telling(took) {
                    self.0.host.changed(Change::Finished(transfer.clone()));
                }
                self.tidy_transfers();
            }
        }
        self.0.host.changed(Change::Transfers);
    }

    /// Passes on what the queue says, but not every bit of it on its own.
    fn queue_changed(&self) {
        if self.0.transfers.is_told.swap(true, SeqCst) {
            return;
        }
        let app = self.downgrade();
        detach(async move {
            tokio::time::sleep(PAUSE).await;
            if let Some(app) = app.get() {
                app.0.transfers.is_told.store(false, SeqCst);
                app.transfers_changed();
            }
        });
    }

    /// Reports progress for as long as there is any.
    fn transfers_changed(&self) {
        self.0.host.changed(Change::Transfers);
        if std::mem::replace(&mut *lock(&self.0.transfers.is_beating), true) {
            return;
        }
        let app = self.downgrade();
        detach(async move {
            let mut reported = Instant::now();
            loop {
                tokio::time::sleep(BEAT).await;
                let Some(app) = app.get() else { return };
                let center = &app.0.transfers;
                {
                    // Together, so that whoever starts something now sees that this has ended.
                    let mut is_beating = lock(&center.is_beating);
                    if !app.is_transferring() {
                        *is_beating = false;
                        return;
                    }
                }
                for transfer in app.transfers().iter().filter(|transfer| transfer.is_active()) {
                    transfer.progress();
                }
                if reported.elapsed() > REPORT {
                    reported = Instant::now();
                    center.report();
                }
                app.0.host.changed(Change::Progress);
            }
        });
    }
}

impl Transfer {
    /// One that is in the queue.
    fn of(group: Arc<starport_client::Transfer>, app: WeakApp) -> Self {
        Self {
            id: group.id(),
            direction: group.direction().unwrap_or(Direction::Copy),
            place: group.place().to_owned(),
            direct: None,
            group,
            app,
            times: Mutex::new(Times::new()),
        }
    }
}

/// Servers and Unix agree on what a name is: bytes.
#[cfg(unix)]
fn local_name(raw: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::OsStr::from_bytes(raw).into()
}

/// Elsewhere, a name like `..\..\x` would lead out of the folder.
#[cfg(not(unix))]
fn local_name(raw: &[u8]) -> PathBuf {
    starport_core::local_name(raw).into()
}
