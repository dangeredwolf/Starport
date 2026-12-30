use std::{
    ops::{Deref, DerefMut},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
    time::{Duration, SystemTime},
};

use futures_util::future::BoxFuture;
use starport_text::{text, text_later};
use tokio::{
    sync::{OwnedRwLockReadGuard, OwnedSemaphorePermit, RwLock, Semaphore, watch},
    time::Instant,
};

use crate::{
    BulkRemote, Connector, Entry, EntryKind, Error, ErrorKind, Existing, Expect, Fingerprint,
    HashAlgorithm, Interaction, Metadata, Progress, Purpose, Remote, RemotePath, Result, Secret,
    Space, Trail,
    error::deadline,
    remote::DirectDownload,
    vault::{self, Vaults},
};

/// Enough to open a folder while another one is still loading.
const BROWSING: usize = 2;
/// So that one large file does not hold up the others.
const EDITS: usize = 2;
const STEP: Duration = Duration::from_secs(30);
/// Listing makes many round trips, each with a deadline of its own. This only bounds the total.
const LISTING: Duration = Duration::from_secs(300);
const PING: Duration = Duration::from_secs(5);
const SWEEP: Duration = Duration::from_secs(5);
/// Connections idle for longer are checked before use. A laptop that slept, or a router that
/// forgot about us, leaves connections that look fine until something is sent.
const FRESH: Duration = Duration::from_secs(10);
/// Servers limit how many connections one user may have. After running into that limit, make do
/// with one less for this long.
const CROWDED: Duration = Duration::from_secs(60);
/// What to wait for a server to notice that a connection was closed, each time it still has not.
const HANGUP: [Duration; 3] =
    [Duration::from_millis(300), Duration::from_secs(1), Duration::from_secs(3)];

/// A server the user is working with. Connects on demand and reconnects by itself.
///
/// Dropping any future returned from here cancels it. The connection it was using is closed, as
/// it may be half way through an answer.
#[derive(Clone)]
pub struct Session {
    shared: Arc<Shared>,
    /// Which connections file data goes over.
    data: Purpose,
    /// Whether the user may be asked for the password of a vault.
    asks: bool,
    /// Set while a file is written to under its real name, see [`Session::is_overwriting`].
    overwrites: Arc<AtomicBool>,
}

struct Shared {
    connector: Arc<dyn Connector>,
    /// Has a say in whether the server is contacted. Without anybody, it always is.
    interaction: OnceLock<Arc<dyn Interaction>>,
    vaults: Arc<Vaults>,
    network: watch::Sender<Option<Instant>>,
    browsing: Lane,
    transfers: Lane,
    edits: Lane,
    drive: Lane,
    is_disconnected: AtomicBool,
    was_denied: AtomicBool,
    /// Read by whoever removes what an interrupted upload has left behind.
    sweeping: Arc<RwLock<()>>,
    last_used: Mutex<(Instant, SystemTime)>,
}

struct Lane {
    width: usize,
    permits: Arc<Semaphore>,
    leased: AtomicUsize,
    idle: Mutex<Vec<Idle>>,
}

impl Lane {
    fn new(width: usize) -> Self {
        Self {
            width,
            permits: Arc::new(Semaphore::new(width)),
            leased: AtomicUsize::new(0),
            idle: Mutex::default(),
        }
    }

    /// Closes what is not in use, except for `spare` of them. Returns whether there was any.
    fn close_idle(&self, spare: usize) -> bool {
        let mut idle = self.idle.lock().unwrap();
        let excess = idle.len().saturating_sub(spare);
        idle.drain(..excess).count() > 0
    }

    /// Hands healthy idle channels back to the connector for reuse by a bulk pool instead of
    /// closing them.
    fn recycle_idle(&self) {
        let drained: Vec<_> = self.idle.lock().unwrap().drain(..).collect();
        for idle in drained {
            idle.remote.recycle();
        }
    }
}

impl Shared {
    fn lanes(&self) -> [&Lane; 4] {
        [&self.browsing, &self.transfers, &self.edits, &self.drive]
    }

    fn lane(&self, purpose: Purpose) -> &Lane {
        match purpose {
            Purpose::Browsing => &self.browsing,
            Purpose::Transfers => &self.transfers,
            Purpose::Edits => &self.edits,
            Purpose::Drive => &self.drive,
        }
    }

    fn note(&self, error: &Error) {
        if error.kind == ErrorKind::PermissionDenied {
            self.was_denied.store(true, SeqCst);
        }
    }

    fn close_idle(&self) {
        for lane in self.lanes() {
            lane.close_idle(0);
        }
    }

    /// Closes connections that nobody is using, as one of them may be what keeps us from getting
    /// another. Browsing does not lose its last one that way: with transfers taking up all the
    /// others, it would not get a new one. Returns whether there was anything to close.
    fn make_room(&self, purpose: Purpose) -> bool {
        let is_last = purpose != Purpose::Browsing && self.browsing.leased.load(SeqCst) == 0;
        [
            (&self.browsing, usize::from(is_last)),
            (&self.transfers, 0),
            (&self.edits, 0),
            (&self.drive, 0),
        ]
        .map(|(lane, spare)| lane.close_idle(spare))
        .contains(&true)
    }
}

struct Idle {
    remote: Box<dyn Remote>,
    since: Instant,
}

/// Exclusive use of one connection.
///
/// It goes back to the pool only through [`Lease::release`]. On every other path, including a
/// cancelled future, it is closed.
pub(crate) struct Lease {
    remote: Option<Box<dyn Remote>>,
    pub network: watch::Receiver<Option<Instant>>,
    shared: Arc<Shared>,
    purpose: Purpose,
    _permit: OwnedSemaphorePermit,
}

impl Deref for Lease {
    type Target = dyn Remote;
    fn deref(&self) -> &Self::Target {
        self.remote.as_deref().expect("present until released")
    }
}

impl DerefMut for Lease {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.remote.as_deref_mut().expect("present until released")
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        *self.shared.last_used.lock().unwrap() = (Instant::now(), SystemTime::now());
        self.shared.lane(self.purpose).leased.fetch_sub(1, SeqCst);
    }
}

impl Lease {
    pub fn release(mut self) {
        // Check under the same lock as close_idle so a late return from the old network
        // cannot put a stale connection back in the pool.
        let mut pool = self.shared.lane(self.purpose).idle.lock().unwrap();
        if !self.shared.is_disconnected.load(SeqCst)
            && !self.network.has_changed().unwrap_or(true)
            && let Some(mut remote) = self.remote.take()
        {
            remote.reset_cached();
            let idle = Idle { remote, since: Instant::now() };
            pool.push(idle);
        }
    }

    /// Keeps the connection only if `result` shows that it still works.
    pub fn settle<T>(self, result: Result<T>) -> Result<T> {
        // What other apps try in a mounted drive is not the doing of whoever is browsing.
        if let Err(error) = &result
            && self.purpose != Purpose::Drive
        {
            self.shared.note(error);
        }
        match &result {
            Err(error) if error.is_transient() => self.shared.connector.suspect(),
            _ => self.release(),
        }
        result
    }
}

impl Session {
    pub fn new(connector: impl Connector + 'static, simultaneous_transfers: usize) -> Self {
        Self::with_lanes(connector, simultaneous_transfers, BROWSING, Purpose::Transfers)
    }

    /// For batch clients whose connector treats browsing and transfers alike. A file
    /// can use the connection that just looked it up, at the cost of queuing folder
    /// listings behind transfers when all connections are busy.
    pub fn batch(connector: impl Connector + 'static, connections: usize) -> Self {
        Self::with_lanes(connector, connections, connections.max(1), Purpose::Browsing)
    }

    fn with_lanes(
        connector: impl Connector + 'static,
        simultaneous_transfers: usize,
        browsing: usize,
        data: Purpose,
    ) -> Self {
        let vaults = Arc::<Vaults>::default();
        let connector = vault::Connector::new(Arc::new(connector), vaults.clone());
        Self {
            shared: Arc::new(Shared {
                connector: Arc::new(connector),
                interaction: OnceLock::new(),
                vaults,
                network: watch::Sender::new(None),
                browsing: Lane::new(browsing),
                transfers: Lane::new(simultaneous_transfers.max(1)),
                edits: Lane::new(EDITS),
                drive: Lane::new(simultaneous_transfers.max(1)),
                is_disconnected: AtomicBool::new(false),
                was_denied: AtomicBool::new(false),
                sweeping: Arc::default(),
                last_used: Mutex::new((Instant::now(), SystemTime::now())),
            }),
            data,
            asks: true,
            overwrites: Arc::default(),
        }
    }

    /// The same session, for uploads and downloads that somebody is waiting for. They do not queue
    /// up behind ordinary ones.
    pub fn for_edits(&self) -> Self {
        Self { data: Purpose::Edits, ..self.clone() }
    }

    /// The same session, for what other apps read and write as if it were on this computer.
    pub fn for_drive(&self) -> Self {
        Self {
            shared: self.shared.clone(),
            data: Purpose::Drive,
            asks: false,
            overwrites: Arc::default(),
        }
    }

    /// The same session, for what nobody has asked for. Locked vaults stay locked. That also goes for
    /// [`for_drive`](Self::for_drive), as any app that looks around would lead to a question.
    pub fn without_asking(&self) -> Self {
        Self { asks: false, ..self.clone() }
    }

    /// Whether an upload through this very session has begun to overwrite a file in place, as the server
    /// does not allow anything better. Stopping it now would leave half a file.
    pub fn is_overwriting(&self) -> bool {
        self.overwrites.load(SeqCst)
    }

    pub(crate) fn overwrites(&self) {
        self.overwrites.store(true, SeqCst);
    }

    pub(crate) fn is_for_drive(&self) -> bool {
        self.data == Purpose::Drive
    }

    /// Says which folder will be asked for, relative to the home folder or not. Does not contact the
    /// server, but can make the difference in whether it lets us in.
    pub fn head_for(&self, folder: &RemotePath) {
        self.shared.connector.head_for(folder);
    }

    /// Call when the computer wakes or changes networks, so that dead connections are replaced
    /// right away instead of after a timeout.
    pub fn network_changed(&self) {
        self.shared.connector.suspect();
        self.shared.network.send_replace(Some(Instant::now()));
        self.shared.close_idle();
    }

    pub(crate) fn network_changes(&self) -> watch::Receiver<Option<Instant>> {
        self.shared.network.subscribe()
    }

    /// Closes all connections that are not in use, and from now on the others as soon as they are
    /// done. The session still works, but each step takes a connection of its own.
    pub async fn disconnect(&self) {
        self.shared.is_disconnected.store(true, SeqCst);
        self.shared.close_idle();
        self.shared.connector.disconnect().await;
        self.shared.vaults.lock_all();
    }

    /// Whom to ask for the passwords of vaults, and whether the server may be
    /// [contacted](Interaction::admit). Without anybody, vaults only open by [`unlock`](Self::unlock). Only the
    /// first one counts.
    pub fn ask_through(&self, interaction: Arc<dyn Interaction>) {
        let _ = self.shared.interaction.set(interaction.clone());
        self.shared.vaults.ask_through(interaction);
    }

    /// Everything that gets to the connector has to go through here first.
    async fn admitted(&self) -> Result<()> {
        match self.shared.interaction.get() {
            Some(interaction) => interaction.admit().await,
            None => Ok(()),
        }
    }

    /// Asks for the password if `path` is in a [vault](crate::vault) that is still locked. Everything that
    /// takes a path does so by itself, except for what already uses a connection.
    pub async fn enter(&self, path: &RemotePath) -> Result<()> {
        let Some(folder) = vault::vault_of(path) else { return Ok(()) };
        if self.shared.vaults.is_open(&folder) {
            return Ok(());
        }
        if !self.asks {
            return Err(vault::locked(&folder));
        }
        self.shared.vaults.unlock(&folder, || self.door(&folder)).await
    }

    async fn door(&self, folder: &RemotePath) -> Result<vault::Door> {
        let mut retried = false;
        loop {
            let mut lease = self.lease(Purpose::Browsing).await?;
            let result = vault::look(&mut *lease, folder).await;
            match lease.settle(result) {
                Err(error) if error.is_transient() && !retried => retried = true,
                result => return result,
            }
        }
    }

    /// Opens the vault that `folder` has the files of. Returns whether this was the password.
    pub async fn unlock(&self, folder: &RemotePath, password: Secret) -> Result<bool> {
        let door = self.door(folder).await?;
        self.shared.vaults.try_password(&door, password).await
    }

    /// Forgets the keys of the vault in `folder`. Whatever is still using it fails.
    pub fn lock(&self, folder: &RemotePath) {
        self.shared.vaults.lock(folder);
    }

    /// Whether `path` is in a vault that takes a password first.
    pub fn is_locked(&self, path: &RemotePath) -> bool {
        self.shared.vaults.is_locked(path)
    }

    /// Creates `folder` with a new vault in it, which is open from then on. Returns its ID, see
    /// [`SecretRequest::Vault`](crate::SecretRequest::Vault).
    pub async fn create_vault(&self, folder: &RemotePath, password: Secret) -> Result<String> {
        if vault::vault_of(folder).is_some() {
            return Err(Error::new(
                ErrorKind::Unsupported,
                text!("there cannot be a vault in another one"),
            ));
        }
        let plan = vault::Plan::new(password).await?;
        let mut lease = self.lease_for_change().await?;
        let work = plan.carry_out(&mut *lease, folder, &self.shared.vaults);
        let result = deadline(STEP, text_later!("creating the vault"), work).await;
        lease.settle(result)
    }

    /// Whether renaming can get something from one of these to the other. What goes in or out of a vault
    /// has to be copied.
    pub fn can_rename(from: &RemotePath, to: &RemotePath) -> bool {
        vault::vault_of(from) == vault::vault_of(to)
    }

    /// Connects now, to surface questions and errors at a moment of the caller's choosing.
    pub async fn connect(&self) -> Result<()> {
        let mut lease = self.lease(Purpose::Browsing).await?;
        let result = deadline(STEP, text_later!("starting SFTP"), lease.ready()).await;
        lease.settle(result)
    }

    /// Whether the server has refused anything for lack of permission. Until then, there is no
    /// reason to offer sudo mode.
    pub fn was_denied(&self) -> bool {
        self.shared.was_denied.load(SeqCst)
    }

    /// How long nobody has asked the server for anything. Nothing while something is going on.
    pub fn idle(&self) -> Duration {
        if self.shared.lanes().iter().any(|lane| lane.leased.load(SeqCst) > 0) {
            return Duration::ZERO;
        }
        let (instant, time) = *self.shared.last_used.lock().unwrap();
        // One of the clocks may stand still while the computer sleeps, and the other may be set.
        instant.elapsed().max(time.elapsed().unwrap_or_default())
    }

    /// For errors from bulk workers, which do not go through a lease.
    pub(crate) fn note(&self, error: &Error) {
        self.shared.note(error);
    }

    /// Does not start sudo. The caller must ask before consuming this request.
    pub async fn prepare_sudo(&self) -> Result<crate::sftp::SudoRequest> {
        self.admitted().await?;
        self.shared.connector.prepare_sudo().await
    }

    pub async fn home(&self) -> Result<RemotePath> {
        self.read_only(STEP, text_later!("finding the home folder"), |remote| {
            Box::pin(remote.home())
        })
        .await
    }

    pub async fn list(&self, dir: &RemotePath) -> Result<Vec<Entry>> {
        self.enter(dir).await?;
        let mut entries = self
            .read_only(LISTING, text_later!("listing a folder"), |remote| {
                let dir = dir.clone();
                Box::pin(async move { remote.list(&dir).await })
            })
            .await?;
        sanitize_entries(&mut entries);
        Ok(entries)
    }

    /// Streams directory entries in batches as the server sends them, filtering unsafe names.
    pub(crate) async fn list_stream(
        &self,
        dir: &RemotePath,
        mut on_batch: impl FnMut(Vec<Entry>) + Send,
    ) -> Result<()> {
        self.enter(dir).await?;
        let mut retried = false;
        loop {
            let mut lease = self.lease(Purpose::Browsing).await?;
            let result = deadline(LISTING, text_later!("listing a folder"), async {
                let mut forward = |mut batch: Vec<Entry>| {
                    sanitize_entries(&mut batch);
                    if !batch.is_empty() {
                        on_batch(batch);
                    }
                };
                lease.list_stream(dir, &mut forward).await
            })
            .await;
            match lease.settle(result) {
                Err(error) if error.is_transient() && !retried => {
                    tracing::debug!(%error, "retrying streaming listing on a new connection");
                    retried = true;
                }
                result => return result,
            }
        }
    }

    /// Opens a multiplexed bulk worker if the underlying protocol supports it.
    pub(crate) async fn open_bulk(&self) -> Result<Option<Arc<dyn BulkRemote>>> {
        self.admitted().await?;
        // Hand any idle transfer channel back to the connector so the bulk pool can adopt it
        // immediately (and so low `MaxSessions` servers don't collide with an idle SFTP channel).
        if self.shared.connector.has_bulk() {
            self.shared.lane(self.data).recycle_idle();
            if self.shared.connector.shares_idle() && self.data != Purpose::Browsing {
                self.shared.browsing.recycle_idle();
            }
        }
        self.shared.connector.open_bulk().await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn download_direct(
        &self,
        remote: &RemotePath,
        selected: Option<EntryKind>,
        local: &std::path::Path,
        existing: Existing,
        sync_to_disk: bool,
        trail: Option<&Trail>,
        progress: &(dyn Fn(Progress) + Send + Sync),
    ) -> Result<DirectDownload> {
        self.admitted().await?;
        self.shared
            .connector
            .download_direct(self, remote, selected, local, existing, sync_to_disk, trail, progress)
            .await
    }

    pub(crate) async fn upload_direct(
        &self,
        local: &std::path::Path,
        remote: &RemotePath,
        expect: Expect,
        trail: Option<&Trail>,
        progress: &(dyn Fn(Progress) + Send + Sync),
    ) -> Result<bool> {
        self.admitted().await?;
        self.shared.connector.upload_direct(self, local, remote, expect, trail, progress).await
    }

    pub(crate) async fn discard_pieces(&self, target: &RemotePath, id: &str) -> Result<()> {
        self.admitted().await?;
        self.shared.connector.discard_pieces(target, id).await
    }

    pub async fn stat(&self, path: &RemotePath) -> Result<Metadata> {
        self.enter(path).await?;
        self.read_only(STEP, text_later!("looking up a file"), |remote| {
            let path = path.clone();
            Box::pin(async move { remote.stat(&path).await })
        })
        .await
    }

    /// Describes what a path leads to: like [`stat`](Self::stat), except that symlinks are followed.
    pub async fn follow(&self, path: &RemotePath) -> Result<Metadata> {
        self.enter(path).await?;
        let metadata = self
            .read_only(STEP, text_later!("looking up a file"), |remote| {
                let path = path.clone();
                Box::pin(async move { remote.follow(&path).await })
            })
            .await?;
        self.behind(path, metadata).await
    }

    /// Looks up `path` before downloading it. Uses the transfer lane whenever browsing is not open
    /// yet (avoiding a second SSH connection for cold downloads) or whenever a warm transfer
    /// channel is already ready (allowing the transfer or bulk pool to reuse the same channel and
    /// any pre-opened directory handle). When using browsing, starts prewarming a transfer channel
    /// in parallel if the transfer transport is already connected.
    pub(crate) async fn follow_for_download(
        &self,
        path: &RemotePath,
        selected: Option<EntryKind>,
    ) -> Result<Metadata> {
        self.enter(path).await?;
        let use_transfer = self.prefer_transfer_lane_for_lookup();
        if !use_transfer {
            self.shared.connector.prewarm_transfer();
        }
        let purpose = if use_transfer { self.data } else { Purpose::Browsing };
        let preopen_dir = use_transfer && selected != Some(EntryKind::File);
        let metadata = self
            .read_only_on(purpose, STEP, text_later!("looking up a file"), |remote| {
                let path = path.clone();
                Box::pin(
                    async move { remote.follow_for_download(&path, selected, preopen_dir).await },
                )
            })
            .await?;
        self.behind(path, metadata).await
    }

    fn prefer_transfer_lane_for_lookup(&self) -> bool {
        let has_idle_transfers = !self.shared.lane(self.data).idle.lock().unwrap().is_empty();
        let has_idle_browsing = !self.shared.browsing.idle.lock().unwrap().is_empty();
        let browsing_active = self.shared.browsing.leased.load(SeqCst) > 0;
        (!has_idle_browsing && !browsing_active)
            || has_idle_transfers
            || self.shared.connector.has_ready_transfer()
    }

    /// Describes what `path` leads to if `metadata` says that it is a symlink.
    async fn behind(&self, path: &RemotePath, metadata: Metadata) -> Result<Metadata> {
        if metadata.kind != EntryKind::Symlink {
            return Ok(metadata);
        }
        let target = self.resolve(path).await?;
        if target != *path {
            return self.stat(&target).await;
        }
        // FTP does not say where links lead. But only a folder can be listed.
        let kind = match self.list(path).await {
            Ok(_) => EntryKind::Directory,
            Err(error) if error.is_transient() => return Err(error),
            Err(_) => EntryKind::File,
        };
        Ok(Metadata { kind, size: None, ..metadata })
    }

    /// Where a path leads once all links in it are followed. Stays the same if the server does not
    /// say, as with FTP.
    pub async fn resolve(&self, path: &RemotePath) -> Result<RemotePath> {
        self.enter(path).await?;
        self.read_only(STEP, text_later!("following a link"), |remote| {
            let path = path.clone();
            Box::pin(async move { remote.resolve(&path).await })
        })
        .await
    }

    /// How much fits where `folder` is. `None` if the server does not say.
    pub async fn space(&self, folder: &RemotePath) -> Result<Option<Space>> {
        let space = self.read_only(STEP, text_later!("looking up the free space"), |remote| {
            let folder = folder.clone();
            Box::pin(async move { remote.space(&folder).await })
        });
        // Some that do not know say that there is nothing at all.
        Ok(space.await?.filter(|space| space.total > 0))
    }

    pub fn supports_links(&self) -> bool {
        self.shared.connector.supports_links()
    }

    /// An address where anyone can download a file until `lifetime` is over. It cannot be taken back.
    pub async fn link(&self, path: &RemotePath, lifetime: Duration) -> Result<String> {
        self.read_only(STEP, text_later!("creating a link"), |remote| {
            let path = path.clone();
            Box::pin(async move { remote.link(&path, lifetime).await })
        })
        .await
    }

    /// Which version of a file the server has, comparable with what uploads and downloads return.
    pub async fn fingerprint(&self, path: &RemotePath) -> Result<Fingerprint> {
        self.enter(path).await?;
        self.read_only(STEP, text_later!("looking up a file"), |remote| {
            let path = path.clone();
            Box::pin(async move { Ok(remote.follow(&path).await?.fingerprint()) })
        })
        .await
    }

    /// See [`Connector::hash`].
    pub(crate) async fn hash_there(
        &self,
        path: &RemotePath,
        algorithm: HashAlgorithm,
        metadata: &Metadata,
    ) -> Result<Option<String>> {
        self.admitted().await?;
        let result = self.shared.connector.hash(path, algorithm, metadata).await;
        if result.as_ref().is_err_and(Error::is_transient) {
            self.shared.connector.suspect();
        }
        result
    }

    pub async fn make_dir(&self, path: &RemotePath) -> Result<()> {
        self.head_for(path);
        self.enter(path).await?;
        let mut lease = self.lease_for_change().await?;
        let result = deadline(STEP, text_later!("creating a folder"), lease.make_dir(path)).await;
        lease.settle(result)
    }

    pub fn supports_symlinks(&self) -> bool {
        self.shared.connector.supports_symlinks()
    }

    /// Relative targets are relative to the link's parent and need not exist yet.
    pub async fn symlink(&self, path: &RemotePath, target: &[u8]) -> Result<()> {
        if !self.supports_symlinks() {
            return Err(Error::new(
                ErrorKind::Unsupported,
                text!("cannot create symbolic links on this server"),
            ));
        }
        if path.file_name().is_none() || path.as_bytes().contains(&0) {
            return Err(Error::new(ErrorKind::InvalidInput, text!("invalid symbolic link name")));
        }
        if target.is_empty() || target.contains(&0) {
            return Err(Error::new(ErrorKind::InvalidInput, text!("invalid symbolic link target")));
        }
        self.enter(path).await?;
        let mut lease = self.lease_for_change().await?;
        let result =
            deadline(STEP, text_later!("creating a symbolic link"), lease.symlink(path, target))
                .await;
        lease.settle(result)
    }

    pub async fn remove_file(&self, path: &RemotePath) -> Result<()> {
        self.enter(path).await?;
        let mut lease = self.lease_for_change().await?;
        let result = deadline(STEP, text_later!("deleting a file"), lease.remove_file(path)).await;
        lease.settle(result)
    }

    pub async fn remove_dir(&self, path: &RemotePath) -> Result<()> {
        self.enter(path).await?;
        let mut lease = self.lease_for_change().await?;
        let result = deadline(STEP, text_later!("deleting a folder"), lease.remove_dir(path)).await;
        lease.settle(result)
    }

    pub async fn rename(&self, from: &RemotePath, to: &RemotePath, replace: bool) -> Result<()> {
        self.rename_selected(from, None, to, replace).await
    }

    /// Like [`rename`](Self::rename), for an entry selected from a listing. On S3 the kind
    /// distinguishes an object from a folder of the same name.
    pub async fn rename_entry(
        &self,
        from: &RemotePath,
        kind: EntryKind,
        to: &RemotePath,
        replace: bool,
    ) -> Result<()> {
        self.rename_selected(from, Some(kind), to, replace).await
    }

    async fn rename_selected(
        &self,
        from: &RemotePath,
        selected: Option<EntryKind>,
        to: &RemotePath,
        replace: bool,
    ) -> Result<()> {
        self.enter(from).await?;
        self.enter(to).await?;
        let mut lease = self.lease_for_change().await?;
        let stores_whole_files = lease.capabilities().stores_whole_files;
        let renaming = match selected {
            Some(kind) => lease.rename_entry(from, kind, to, replace),
            None => lease.rename(from, to, replace),
        };
        let result = match stores_whole_files {
            // May copy everything, which has deadlines of its own.
            true => renaming.await,
            false => deadline(STEP, text_later!("renaming"), renaming).await,
        };
        lease.settle(result)
    }

    pub async fn set_mode(&self, path: &RemotePath, mode: u32) -> Result<()> {
        self.enter(path).await?;
        let mut lease = self.lease_for_change().await?;
        let result =
            deadline(STEP, text_later!("changing permissions"), lease.set_mode(path, mode)).await;
        lease.settle(result)
    }

    /// Asking twice is harmless, so a connection that fails is replaced and the question repeated.
    async fn read_only<T>(
        &self,
        limit: Duration,
        step: &str,
        operation: impl for<'a> Fn(&'a mut dyn Remote) -> BoxFuture<'a, Result<T>>,
    ) -> Result<T> {
        self.read_only_on(Purpose::Browsing, limit, step, operation).await
    }

    async fn read_only_on<T>(
        &self,
        purpose: Purpose,
        limit: Duration,
        step: &str,
        operation: impl for<'a> Fn(&'a mut dyn Remote) -> BoxFuture<'a, Result<T>>,
    ) -> Result<T> {
        let mut retried = false;
        loop {
            let mut lease = self.lease(purpose).await?;
            let result = deadline(limit, step, operation(&mut *lease)).await;
            match lease.settle(result) {
                Err(error) if error.is_transient() && !retried => {
                    tracing::debug!(%error, step, "retrying on a new connection");
                    retried = true;
                }
                result => return result,
            }
        }
    }

    /// Kept while something is cleaned up in the background.
    pub(crate) fn sweep(&self) -> Option<OwnedRwLockReadGuard<()>> {
        self.shared.sweeping.clone().try_read_owned().ok()
    }

    /// Waits until the temporary files of interrupted uploads are gone. They could not be found any more
    /// if a folder above them was moved first.
    pub async fn swept(&self) {
        if tokio::time::timeout(SWEEP, self.shared.sweeping.write()).await.is_err() {
            tracing::warn!("cleaning up takes too long to wait for it");
        }
    }

    /// For changes. If the connection fails part way we cannot know whether the change was made,
    /// so it is reported rather than repeated. To keep that rare, a reused connection has to show
    /// that it works first.
    async fn lease_for_change(&self) -> Result<Lease> {
        self.lease_verified(Purpose::Browsing, Duration::ZERO).await
    }

    /// Object storage can have both an object and a prefix at the same path. On a
    /// filesystem, check again before descending in case a folder became a link.
    /// Also returns whether the remote is object storage.
    pub(crate) async fn removal_kind(
        &self,
        path: &RemotePath,
        selected: Option<EntryKind>,
    ) -> Result<(EntryKind, bool)> {
        self.enter(path).await?;
        self.read_only(STEP, text_later!("checking what to delete"), |remote| {
            let path = path.clone();
            Box::pin(async move {
                let is_object_storage = remote.capabilities().is_object_storage;
                let kind = match selected {
                    Some(kind) if is_object_storage => kind,
                    _ => {
                        let kind = remote.stat(&path).await?.kind;
                        if selected.is_some_and(|expected| expected != kind) {
                            return Err(Error::new(
                                ErrorKind::RemoteChanged,
                                text!("{path} changed since it was selected"),
                            ));
                        }
                        kind
                    }
                };
                if kind == EntryKind::Directory {
                    remote.check_removable(&path).await?;
                }
                Ok((kind, is_object_storage))
            })
        })
        .await
    }

    /// Whether an object and a folder can go by the same name.
    pub(crate) async fn is_object_storage(&self) -> Result<bool> {
        self.read_only(STEP, text_later!("listing a folder"), |remote| {
            let is_object_storage = remote.capabilities().is_object_storage;
            Box::pin(async move { Ok(is_object_storage) })
        })
        .await
    }

    /// Whether this uses the same connections. Two sessions may well be for the same server.
    pub(crate) fn is_same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.shared, &other.shared)
    }

    /// How many files the server is expected to put up with at the same time.
    pub fn transfers_at_once(&self) -> usize {
        self.shared.transfers.width
    }

    /// Like [`remove_file`](Self::remove_file), for deleting many. It stays out of the way of
    /// browsing.
    pub(crate) async fn remove_quietly(&self, path: &RemotePath) -> Result<()> {
        self.enter(path).await?;
        let mut lease = self.transfer_lease().await?;
        let result = deadline(STEP, text_later!("deleting a file"), lease.remove_file(path)).await;
        lease.settle(result)
    }

    pub(crate) async fn transfer_lease(&self) -> Result<Lease> {
        let mut lease = self.lease(self.data).await?;
        // Check the granted purpose: a crowded server may have put the edit in the
        // transfer queue instead. This also covers an idle edit channel being reused.
        if lease.purpose == Purpose::Edits && self.shared.transfers.leased.load(SeqCst) > 0 {
            lease.prioritize_edit().await;
        }
        Ok(lease)
    }

    async fn lease(&self, purpose: Purpose) -> Result<Lease> {
        self.lease_verified(purpose, FRESH).await
    }

    async fn lease_verified(&self, mut purpose: Purpose, fresh: Duration) -> Result<Lease> {
        self.admitted().await?;
        let shared = &self.shared;
        let mut has_room = false;
        let mut has_waited = false;
        let mut hangup = HANGUP.into_iter();
        loop {
            let lane = shared.lane(purpose);
            let permit = lane.permits.clone().acquire_owned().await.expect("never closed");
            let network = self.network_changes();
            let opened = match self.take_any_idle(purpose, fresh).await {
                Some(remote) => Ok(remote),
                None => shared.connector.open(purpose).await,
            };
            let error = match opened {
                Ok(remote) => {
                    lane.leased.fetch_add(1, SeqCst);
                    return Ok(Lease {
                        remote: Some(remote),
                        network,
                        shared: shared.clone(),
                        purpose,
                        _permit: permit,
                    });
                }
                Err(error) if may_be_crowded(&error) => error,
                Err(error) => return Err(error),
            };
            let is_refusal = is_refusal(&error);
            has_room |= is_refusal && shared.make_room(purpose);
            if has_room && let Some(pause) = hangup.next() {
                tracing::debug!(%error, "closed idle connections to make room");
                tokio::time::sleep(pause).await;
            } else if lane.leased.load(SeqCst) > 0 {
                tracing::debug!(%error, "waiting for a connection that is in use");
                tokio::spawn(async move {
                    tokio::time::sleep(CROWDED).await;
                    drop(permit);
                });
            } else if matches!(purpose, Purpose::Edits | Purpose::Drive)
                && shared.transfers.leased.load(SeqCst) > 0
            {
                // Better in line with everything else than not at all.
                tracing::debug!(%error, ?purpose, "no connection, using one for transfers");
                purpose = Purpose::Transfers;
            } else if is_refusal && shared.browsing.close_idle(0) {
                tracing::debug!(%error, "giving up the last connection for browsing");
                hangup = HANGUP.into_iter();
                has_room = true;
            } else if is_refusal && !has_waited {
                // The server may still be busy with connections from before the user disconnected.
                tracing::debug!(%error, "trying once more");
                has_waited = true;
                tokio::time::sleep(HANGUP[1]).await;
            } else {
                return Err(error);
            }
        }
    }

    async fn take_any_idle(&self, purpose: Purpose, fresh: Duration) -> Option<Box<dyn Remote>> {
        let shared = &self.shared;
        if let Some(remote) = self.take_idle(shared.lane(purpose), fresh).await {
            return Some(remote);
        }
        if !shared.connector.shares_idle() {
            return None;
        }
        for other in [Purpose::Browsing, Purpose::Transfers, Purpose::Edits, Purpose::Drive] {
            if other != purpose
                && let Some(remote) = self.take_idle(shared.lane(other), fresh).await
            {
                return Some(remote);
            }
        }
        None
    }

    async fn take_idle(&self, lane: &Lane, fresh: Duration) -> Option<Box<dyn Remote>> {
        loop {
            // Taken in its own statement so that the lock is not held while pinging.
            let idle = lane.idle.lock().unwrap().pop();
            let mut idle = idle?;
            if idle.since.elapsed() < fresh
                || deadline(PING, text_later!("checking the connection"), idle.remote.ping())
                    .await
                    .is_ok()
            {
                return Some(idle.remote);
            }
            // Idle connections die together, so do not spend a timeout on each.
            tracing::debug!("an idle connection stopped responding");
            lane.idle.lock().unwrap().clear();
            self.shared.connector.suspect();
        }
    }
}

/// One connection for file data from each, for something that needs both.
///
/// They are always taken in the same order. Otherwise copies in opposite directions could each hold what
/// the other one is waiting for.
pub(crate) async fn lease_both(from: &Session, to: &Session) -> Result<(Lease, Lease)> {
    let is_in_order = Arc::as_ptr(&from.shared) < Arc::as_ptr(&to.shared);
    let (first, second) = if is_in_order { (from, to) } else { (to, from) };
    loop {
        let mut held = first.transfer_lease().await?;
        let since = Instant::now();
        let other = match second.transfer_lease().await {
            Ok(other) => other,
            Err(error) => {
                held.release();
                return Err(error);
            }
        };
        // That may have been a long wait.
        if since.elapsed() >= FRESH
            && deadline(PING, text_later!("checking the connection"), held.ping()).await.is_err()
        {
            first.shared.connector.suspect();
            other.release();
            continue;
        }
        return Ok(if is_in_order { (held, other) } else { (other, held) });
    }
}

/// A name like `../../.ssh/config` from a hostile server would escape the folder that a download
/// is saved in.
pub(crate) fn sanitize_entries(entries: &mut Vec<Entry>) {
    entries.retain(|entry| {
        !matches!(entry.name.as_slice(), b"" | b"." | b"..") && !entry.name.contains(&b'/')
    });
}

/// The server was there, but would not have us.
fn is_refusal(error: &Error) -> bool {
    matches!(error.kind, ErrorKind::ConnectionLost | ErrorKind::Server)
}

/// Each server has its own way of saying "too many connections", and some just hang up.
fn may_be_crowded(error: &Error) -> bool {
    error.is_transient() || error.kind == ErrorKind::Server
}

#[cfg(test)]
mod batch_tests {
    use super::*;

    struct OneLogin(Arc<AtomicUsize>);

    #[async_trait::async_trait]
    impl Connector for OneLogin {
        async fn open(&self, _: Purpose) -> Result<Box<dyn Remote>> {
            if self.0.fetch_add(1, SeqCst) > 0 {
                return Err(Error::lost("421 too many connections"));
            }
            Ok(Box::new(crate::fake::Fake::new(|_, _| Ok(()))))
        }
    }

    #[tokio::test]
    async fn batch_reuses_browsing_connection_even_after_refusal() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let session = Session::batch(OneLogin(attempts.clone()), 2);
        session.connect().await.unwrap();
        let first = session.transfer_lease().await.unwrap();
        assert_eq!(attempts.load(SeqCst), 1);
        let next = session.transfer_lease();
        tokio::pin!(next);
        assert!(futures_util::poll!(&mut next).is_pending());
        assert_eq!(attempts.load(SeqCst), 2);
        first.release();
        next.await.unwrap().release();
        assert_eq!(attempts.load(SeqCst), 2);
    }
}
