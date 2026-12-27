//! Transfers that are still there after the app has ended.

use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use starport_client::{
    AppSettings, Client, ConflictAnswer, Direction as TransferDirection, HostClient, Item,
    Need as TransferNeed, Queue, Resolution, Roots, Rules, ServerRef, Status as TransferPhase,
    caught, caught_now,
};
use starport_core::Totals;

use crate::{Problem, RemotePath, ServerAddress, Session, TransferGroup, TransferState, explained};

#[uniffi::remote(Enum)]
pub enum TransferDirection {
    Download,
    Upload,
    /// From one server to another.
    Copy,
    /// The same, without leaving the originals behind.
    Move,
    Delete,
}

/// What the user has to do before a transfer goes on.
#[uniffi::remote(Enum)]
pub enum TransferNeed {
    /// Enter a password, or something else that it takes to connect.
    SignIn,
    /// Say what to do about something that exists.
    Conflict,
    /// Agree that it goes on, as it may replace or delete what has changed in the meantime.
    Consent,
    /// The server is saved with another address now, or not at all any more.
    Server,
}

#[uniffi::remote(Enum)]
pub enum TransferPhase {
    Queued,
    /// Connecting, or finding out what there is.
    Preparing,
    Transferring,
    /// Whatever is going on ends in a moment.
    Pausing,
    Paused,
    /// For the server, or until it is worth another try.
    WaitingForConnection,
    /// See `TransferNeed`.
    WaitingForUser,
    /// Not everything has worked. Trying again only does what is missing.
    Failed,
    Completed,
    Cancelled,
}

/// Which server a transfer is about. How to log in there is not part of it.
#[derive(Debug, Clone, uniffi::Record)]
pub struct TransferServer {
    /// What the app knows it by. Empty if it is not saved.
    pub id: String,
    /// For display.
    pub name: String,
    pub address: ServerAddress,
}

impl From<TransferServer> for ServerRef {
    fn from(TransferServer { id, name, address }: TransferServer) -> Self {
        Self { id, name, address: address.into() }
    }
}

impl From<ServerRef> for TransferServer {
    fn from(ServerRef { id, name, address }: ServerRef) -> Self {
        Self { id, name, address: address.into() }
    }
}

/// How to get to a server.
#[derive(uniffi::Record)]
pub struct TransferEnd {
    pub server: TransferServer,
    pub session: Arc<Session>,
    /// It was made only for this, so it can be closed once no transfer needs it.
    #[uniffi(default = false)]
    pub is_only_for_transfers: bool,
}

impl From<TransferEnd> for (ServerRef, Arc<Client>) {
    fn from(end: TransferEnd) -> Self {
        (end.server.into(), end.session.client())
    }
}

/// Implemented by the app, which has the servers and the dialogs. Transfers are referred to by their `id`.
#[uniffi::export(with_foreign)]
#[async_trait]
pub trait TransferHost: Send + Sync {
    /// A session for a server that something is going to or coming from, along with what the server is called
    /// and where it is now. Must not ask the user anything, which only happens once it is used. `None` if the
    /// app does not know the server any more.
    async fn session(&self, server: TransferServer) -> Option<TransferEnd>;
    /// Something exists already. If the transfer is stopped, then so is the task answering this.
    async fn resolve(&self, transfer: u64, item: u32) -> ConflictAnswer;
    /// Something of a transfer has ended. If `is_over`, that was all of it.
    fn ended(&self, transfer: u64, item: u32, is_over: bool);
    /// What there is, or what its state is. Called rather often, and from any thread.
    fn changed(&self);
}

struct Host(Arc<dyn TransferHost>);

#[async_trait]
impl starport_client::QueueHost for Host {
    async fn client(&self, server: ServerRef) -> Option<HostClient> {
        let end = caught(self.0.session(server.into())).await.ok()??;
        let is_only_for_transfers = end.is_only_for_transfers;
        let (server, client) = end.into();
        Some(HostClient { server, client, is_only_for_transfers })
    }

    async fn resolve(
        &self,
        transfer: Arc<starport_client::Transfer>,
        item: usize,
    ) -> ConflictAnswer {
        let answer = caught(self.0.resolve(transfer.id(), item as u32)).await;
        answer.unwrap_or(ConflictAnswer { resolution: Resolution::Stop, for_all: false })
    }

    fn ended(&self, transfer: Arc<starport_client::Transfer>, item: Arc<Item>, is_over: bool) {
        let _ = caught_now(|| self.0.ended(transfer.id(), item.index() as u32, is_over));
    }

    fn changed(&self) {
        let _ = caught_now(|| self.0.changed());
    }
}

/// A folder that the system may move to another place between two launches, which phones do with those of
/// apps. `name` stays the same.
#[derive(uniffi::Record)]
pub struct TransferRoot {
    pub name: String,
    pub path: String,
}

/// All transfers of the app. There should be only one of these.
#[derive(uniffi::Object)]
pub struct TransferQueue(Arc<Queue>);

#[uniffi::export]
impl TransferQueue {
    /// Returns right away, and brings back what there was as soon as it is read. `folder` is where the app
    /// keeps its own files. Without one, nothing is kept. What is in `staging` belongs to transfers, see
    /// `TransferGroup.add_baggage`.
    #[uniffi::constructor]
    pub fn new(
        folder: Option<String>,
        roots: Vec<TransferRoot>,
        staging: Option<String>,
        settings: AppSettings,
        host: Arc<dyn TransferHost>,
    ) -> Self {
        let folder = folder.map(std::path::PathBuf::from);
        let roots = roots.into_iter().map(|root| (root.name, root.path.into())).collect();
        let (rules, host) = (Rules::from(&settings), Arc::new(Host(host)));
        Self(Queue::open(folder.as_deref(), Roots(roots), staging.map(Into::into), rules, host))
    }

    /// Waits until everything from before is there.
    pub async fn loaded(&self) {
        self.0.loaded().await;
    }

    /// What is going on comes first, then what is next, and then what is over, with the latest first.
    pub fn transfers(&self) -> Vec<Arc<TransferGroup>> {
        self.0.transfers().into_iter().map(|transfer| Arc::new(transfer.into())).collect()
    }

    /// To add things to, followed by `TransferGroup.ready`. `place` is where they go, for display. `source` is
    /// where they come from, if that is another server.
    #[uniffi::method(default(source = None))]
    pub fn begin(
        &self,
        direction: TransferDirection,
        place: String,
        server: TransferEnd,
        source: Option<TransferEnd>,
    ) -> TransferGroup {
        self.0.begin(direction, place, server.into(), source.map(Into::into)).into()
    }

    pub fn use_settings(&self, settings: AppSettings) {
        self.0.set_rules(Rules::from(&settings));
    }

    /// The user has connected to a server. What was waiting for that goes on.
    pub fn connected(&self, end: TransferEnd) {
        let (server, client) = end.into();
        self.0.connected(&server, &client);
    }

    /// The user does not want to be connected any more. What was going on is not lost, but waits until they
    /// do again, or until the app is started the next time.
    pub fn disconnected(&self, server: TransferServer) {
        self.0.disconnected(&server.into());
    }

    /// The computer woke up or changed networks, so it is worth another try right away.
    pub fn network_changed(&self) {
        self.0.network_changed();
    }

    pub fn pause_all(&self) {
        self.0.pause_all();
    }

    pub fn resume_all(&self) {
        self.0.resume_all();
    }

    pub fn cancel_all(&self) {
        self.0.cancel_all();
    }

    /// Goes before everything else that has not begun yet.
    pub fn prioritize(&self, transfer: u64, is_prioritized: bool) {
        self.0.prioritize(transfer, is_prioritized);
    }

    /// Changes in which order things begin. Without `before`, it is the last.
    pub fn move_before(&self, transfer: u64, before: Option<u64>) {
        self.0.move_before(transfer, before);
    }

    /// Takes a transfer off the list. If it is not over, this also cancels it.
    pub fn remove(&self, transfer: u64) {
        self.0.remove(transfer);
    }

    /// Takes everything off the list for which there is nothing left to do. What is paused, or could still be
    /// finished, stays.
    pub fn clear_finished(&self) {
        self.0.clear_finished();
    }

    /// Temporary files of the app that transfers still need. Whoever cleans up has to leave these alone.
    /// `None` if there may be others, in which case nothing should be cleaned up.
    pub async fn baggage(&self) -> Option<Vec<String>> {
        Some(self.0.baggage().await?.iter().map(|path| crate::lossy_text(path)).collect())
    }

    /// Stops everything because the app is about to end, for up to as long as this. All of it goes on the
    /// next time, unless it was paused. Not for use afterwards.
    pub async fn close(&self, milliseconds: u32) {
        let queue = self.0.clone();
        // It measures time, which only works in our own threads.
        let closing = async move {
            queue.close(Duration::from_millis(milliseconds.into())).await;
            Ok(())
        };
        let _ = starport_client::run(closing).await;
    }
}

/// What there is to say about a transfer, apart from how far it is.
#[derive(Debug, Clone, uniffi::Record)]
pub struct TransferDetails {
    pub phase: TransferPhase,
    /// What the user has to do, if it is waiting for them.
    pub need: Option<TransferNeed>,
    /// Why it does not go on right now, in a sentence.
    pub trouble: Option<String>,
    /// How long until it tries again by itself.
    pub retries_in_seconds: Option<u64>,
    /// In seconds since 1970, if it is over.
    pub ended: Option<i64>,
    /// Whether it goes on without the user, or is about to ask them something.
    pub is_active: bool,
    /// Nothing is going to happen any more, unless the user wants it to.
    pub is_over: bool,
    pub can_pause: bool,
    /// Whether it waits for something that the user need not wait for.
    pub can_resume: bool,
    /// Whether there is nothing left to do about it, or the user does not want it any more.
    pub is_clearable: bool,
    pub is_prioritized: bool,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct TransferItem {
    pub name: String,
    pub is_folder: bool,
    pub state: TransferState,
    pub totals: Totals,
    /// The folder on the server that this changes.
    pub changes: Option<RemotePath>,
    /// What this deletes, or moves away from the other server.
    pub removes: Option<RemotePath>,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct TransferFile {
    pub path: String,
    pub size: u64,
    pub done: u64,
}

/// Which files of a folder are done, which are on their way, and which did not work out.
#[derive(Debug, Clone, uniffi::Record)]
pub struct TransferFiles {
    pub current: Vec<TransferFile>,
    pub problems: Vec<Problem>,
    /// Some of them, sorted.
    pub done: Vec<String>,
}

/// For those in a [`TransferQueue`].
#[uniffi::export]
impl TransferGroup {
    /// Stays the same after starting again.
    pub fn id(&self) -> u64 {
        self.0.id()
    }

    pub fn direction(&self) -> Option<TransferDirection> {
        self.0.direction()
    }

    /// Where things are going to, for display.
    pub fn place(&self) -> String {
        self.0.place().into()
    }

    pub fn server(&self) -> Option<TransferServer> {
        self.0.server().map(Into::into)
    }

    /// Where things come from, if that is another server.
    pub fn source(&self) -> Option<TransferServer> {
        self.0.source().map(Into::into)
    }

    pub fn details(&self) -> TransferDetails {
        let ended = self.0.ended_at();
        let ended = ended.and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok());
        TransferDetails {
            phase: self.0.status(),
            need: self.0.need(),
            trouble: self.0.trouble(),
            retries_in_seconds: self.0.retries_in().map(|time| time.as_secs()),
            ended: ended.map(|time| time.as_secs() as i64),
            is_active: self.0.is_under_way(),
            is_over: !self.0.is_active() && self.0.is_over(),
            can_pause: self.0.can_pause(),
            can_resume: self.0.can_go_on(),
            is_clearable: self.0.is_clearable(),
            is_prioritized: self.0.is_prioritized(),
        }
    }

    pub fn count(&self) -> u32 {
        self.0.items().len() as u32
    }

    /// Some of what is in it, as there can be thousands.
    pub fn items(&self, skip: u32, most: u32) -> Vec<TransferItem> {
        let items = self.0.items().into_iter().skip(skip as usize).take(most as usize);
        let item = |item: Arc<Item>| TransferItem {
            name: item.name.clone(),
            is_folder: item.is_folder,
            state: item.state().into(),
            totals: item.totals(),
            changes: item.changes().map(Into::into),
            removes: item.removes().map(Into::into),
        };
        items.map(item).collect()
    }

    /// What is going on in a folder. Of the files that are done, up to `most`, without the first `skip`.
    pub async fn files(&self, item: u32, skip: u32, most: u32) -> Option<TransferFiles> {
        let files = self.0.item(item as usize)?.files(skip as usize, most as usize).await;
        let file = |file: starport_core::FileProgress| TransferFile {
            path: file.path,
            size: file.size,
            done: file.done,
        };
        Some(TransferFiles {
            current: files.current.into_iter().map(file).collect(),
            problems: explained(files.problems),
            done: files.done,
        })
    }

    /// Everything was added, so it can begin when it is its turn. Until then, nothing of it does.
    pub fn ready(&self) {
        self.0.ready();
    }

    /// Stays like this until the user wants it to go on, even if the app is started again.
    pub fn pause(&self) {
        self.0.pause();
    }

    /// Goes on with what is paused or waiting, for the user.
    pub fn resume(&self) {
        self.0.resume();
    }

    /// Leaves out one of them. The others go on.
    pub fn cancel_item(&self, item: u32) {
        self.0.cancel_item(item as usize);
    }

    /// A temporary file or folder that is only there for this, and goes when it is over. It has to be in the
    /// `staging` folder of the queue for that.
    pub fn add_baggage(&self, path: String) {
        self.0.add_baggage(path.into());
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::{fs, sync::Mutex};

    use starport_core::Existing;

    use super::*;
    use crate::{
        SshSetup, lossy_text,
        transfer::{common::Sshd, tests::Nobody},
    };

    struct App {
        config: String,
        over: Mutex<Vec<u64>>,
    }

    #[async_trait]
    impl TransferHost for App {
        async fn session(&self, server: TransferServer) -> Option<TransferEnd> {
            let ssh = SshSetup::System { config_file: Some(self.config.clone()) };
            let session =
                Session::new(server.address.clone(), vec![], ssh, Arc::new(Nobody)).unwrap();
            Some(TransferEnd { server, session: Arc::new(session), is_only_for_transfers: true })
        }
        async fn resolve(&self, _: u64, _: u32) -> ConflictAnswer {
            panic!("an exception in the app")
        }
        fn ended(&self, transfer: u64, _: u32, is_over: bool) {
            if is_over {
                self.over.lock().unwrap().push(transfer);
            }
        }
        fn changed(&self) {
            panic!("this must not matter")
        }
    }

    #[tokio::test]
    async fn transfers_are_still_there_after_starting_again() {
        let server = Sshd::start("").await;
        server.introduce(server.port);
        let config = lossy_text(&server.target(server.port, "").config_file.unwrap());
        let host = Arc::new(App { config, over: Mutex::default() });
        let home = server.root().join("home");
        let local = server.root().join("site");
        fs::create_dir_all(local.join("sub")).unwrap();
        fs::write(local.join("sub/page"), "abc").unwrap();
        let open = || {
            let root = TransferRoot { name: "root".into(), path: lossy_text(&server.root()) };
            let settings = AppSettings {
                transfer_history: starport_client::HistoryRule::Forever,
                ..Default::default()
            };
            TransferQueue::new(Some(lossy_text(&home)), vec![root], None, settings, host.clone())
        };
        let address = crate::parse_address("sftp://test".into()).unwrap();
        let name = "Test".to_owned();
        let end = host.session(TransferServer { id: "1".into(), name, address }).await.unwrap();
        let queue = open();
        let group = queue.begin(TransferDirection::Upload, "files".into(), end, None);
        let folder = RemotePath { bytes: lossy_text(&server.files()).into_bytes() };
        group.add_upload("site".into(), true, lossy_text(&local), folder, Existing::Fail);
        group.pause();
        group.ready();
        assert!(matches!(group.details().phase, TransferPhase::Paused));
        // Apps ask on threads of their own.
        std::thread::spawn(move || {
            let mut closing = std::pin::pin!(queue.close(5000));
            let mut context = std::task::Context::from_waker(std::task::Waker::noop());
            while closing.as_mut().poll(&mut context).is_pending() {
                std::thread::sleep(Duration::from_millis(5));
            }
        })
        .join()
        .unwrap();

        let queue = open();
        queue.loaded().await;
        let [group] = &queue.transfers()[..] else { panic!("it is gone") };
        assert_eq!((group.place(), group.server().unwrap().name), ("files".into(), "Test".into()));
        let item = &group.items(0, 10)[0];
        assert!(item.is_folder && matches!(item.state, TransferState::Waiting));
        group.resume();
        assert!(matches!(group.end(0).await, TransferState::Done { .. }));
        // What is in it has ended just before all of it does.
        let are_over = async |count: usize| {
            while host.over.lock().unwrap().len() < count {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        are_over(1).await;
        assert_eq!(fs::read(server.files().join("site/sub/page")).unwrap(), b"abc");
        assert_eq!(group.files(0, 0, 10).await.unwrap().done, ["sub/page"]);
        let ended = group.details().ended;
        assert!(ended.is_some_and(|ended| ended > 1_700_000_000), "{ended:?}");
        assert_eq!(*host.over.lock().unwrap(), [group.id()]);
        // Without an answer, nothing is replaced.
        let end = host.session(group.server().unwrap()).await.unwrap();
        let again = queue.begin(TransferDirection::Upload, "files".into(), end, None);
        let folder = RemotePath { bytes: lossy_text(&server.files()).into_bytes() };
        again.add_upload("site".into(), true, lossy_text(&local), folder, Existing::Fail);
        again.ready();
        assert!(matches!(again.end(0).await, TransferState::Cancelled));
        are_over(2).await;
        queue.clear_finished();
        assert!(queue.transfers().is_empty());
    }
}
