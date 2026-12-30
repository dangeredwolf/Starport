//! What the system can do with the files on a drive, in terms of what a server can do.

use std::{
    borrow::Cow,
    collections::HashSet,
    io,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

use starport_client::{Client, detach};
use starport_core::{
    EntryKind, Error, ErrorKind, Metadata, RemotePath, Result, Session, Space, Tally,
    download_file, vault,
};
use tokio::{
    sync::{Notify, RwLock, RwLockReadGuard, Semaphore, mpsc},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

use crate::{
    Observer, Options,
    drafts::{Draft, whole_seconds},
    lock, names,
    nodes::{DETACHED, Kind, NodeId, ROOT, SERVER},
    reads::Reads,
    state::{Seen, State, item},
    steps::{Steps, key, until},
};

/// Why something cannot be done, as far as the system wants to know.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    NotFound,
    Io,
    Refused,
    Exists,
    NotAFolder,
    IsAFolder,
    Invalid,
    TooLarge,
    Full,
    NotEmpty,
    /// It was there, but is not any more.
    Stale,
    Unsupported,
    /// Not even the first part of the answer fits in where it should go.
    #[cfg_attr(windows, expect(dead_code))]
    TooSmall,
    /// The same question may be answered in a while.
    Later,
    /// As if this was on another disk. Whoever wants to move it has to copy it, and most know how to.
    Elsewhere,
}

pub type Answer<T> = std::result::Result<T, Status>;

impl From<&Error> for Status {
    fn from(error: &Error) -> Self {
        match error.kind {
            ErrorKind::NotFound => Self::NotFound,
            ErrorKind::PermissionDenied => Self::Refused,
            ErrorKind::AlreadyExists => Self::Exists,
            ErrorKind::NotEmpty => Self::NotEmpty,
            ErrorKind::Unsupported => Self::Unsupported,
            ErrorKind::TooLarge => Self::TooLarge,
            ErrorKind::InvalidInput => Self::Invalid,
            _ => Self::Io,
        }
    }
}

impl From<io::Error> for Status {
    fn from(error: io::Error) -> Self {
        tracing::warn!(%error, "cannot access what is kept of a drive");
        match error.kind() {
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => Self::Full,
            _ => Self::Io,
        }
    }
}

/// A listing is good enough for this long.
const VALID: Duration = Duration::from_secs(60);
/// But from here on, the server is asked for a new one in the meantime.
const REFRESH: Duration = Duration::from_secs(15);
/// Somebody is looking at the folder right now.
const FRESH: Duration = Duration::from_secs(3);
/// Something is missing that might have been created elsewhere in the meantime.
const MISSED: Duration = Duration::from_secs(5);
/// How long it is worth waiting for a connection to come back.
const OUTAGE: Duration = Duration::from_secs(45);
/// How many links to look at at once.
const LOOKS: usize = 8;
/// Changes to a folder are told together.
const GATHER: Duration = Duration::from_millis(400);

/// For servers that do not say how much fits on them. Apps refuse to save anything where they see too
/// little, so this is more than anybody needs, and none of it is used.
pub const UNKNOWN_SPACE: Space = Space { total: 1 << 50, available: 1 << 50 };

#[derive(Debug, Clone)]
pub struct Attributes {
    pub id: NodeId,
    /// Of what is behind it, for a link that is followed.
    pub kind: Kind,
    #[cfg(windows)]
    pub is_link: bool,
    pub mode: u32,
    pub size: u64,
    pub modified: SystemTime,
    /// Different whenever something in the folder is.
    #[cfg_attr(windows, expect(dead_code))]
    pub generation: u64,
}

#[cfg(unix)]
impl Attributes {
    /// In seconds and nanoseconds since 1970.
    pub fn time(&self) -> (u64, u32) {
        let since = self.modified.duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
        // Folders are different whenever something in them is, no matter how quickly that happens.
        let fraction = match self.kind {
            Kind::Folder => (self.generation % 1_000_000_000) as u32,
            _ => since.subsec_nanos(),
        };
        (since.as_secs(), fraction)
    }
}

/// What an app wants from a file that it creates.
#[derive(Debug, Clone, Copy)]
pub enum Creation {
    /// If there is one already, it is fine too. With a size of 0 it is emptied.
    #[cfg_attr(windows, expect(dead_code))]
    Any(Changes),
    New(Changes),
    /// Whoever comes with the same number created it.
    #[cfg_attr(windows, expect(dead_code))]
    Exclusive([u8; 8]),
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Changes {
    pub mode: Option<u32>,
    pub size: Option<u64>,
    pub modified: Option<SystemTime>,
}

pub struct Entry {
    pub id: NodeId,
    pub name: Vec<u8>,
    #[cfg(target_os = "linux")]
    pub kind: Kind,
    /// `None` if it takes more than a listing to tell.
    pub attributes: Option<Attributes>,
}

pub struct Volume {
    pub client: Arc<Client>,
    pub options: Options,
    pub storage: PathBuf,
    pub observer: Arc<dyn Observer>,
    pub root: RemotePath,
    pub state: Mutex<State>,
    pub reads: Reads,
    steps: Arc<Steps>,
    /// How much fits on the server, and when it said so.
    space: Mutex<Option<(Space, Instant)>>,
    /// Held while something is moved, as everything else goes by paths.
    pub moving: RwLock<()>,
    /// The first and the last of several failures in a row.
    trouble: Mutex<Option<(Instant, Instant)>>,
    /// Folders that others should look at again.
    news: Mutex<HashSet<RemotePath>>,
    has_news: Notify,
    pub uploads: Arc<Semaphore>,
    /// There may be something to upload.
    pub wake: Notify,
    /// Links that are looked at right now.
    looks: Arc<Semaphore>,
    /// Gets to know folders in which the server has something else than before.
    pub watcher: Mutex<Option<mpsc::UnboundedSender<RemotePath>>>,
    pub closing: CancellationToken,
}

impl Volume {
    pub fn new(
        client: Arc<Client>,
        root: RemotePath,
        options: Options,
        storage: PathBuf,
        observer: Arc<dyn Observer>,
        drafts: Vec<Draft>,
    ) -> Self {
        let mut state = State::new(root.clone(), options.follows_links);
        state.drafts.extend(drafts.into_iter().map(|draft| (draft.path(), Arc::new(draft))));
        // Leaves room for whoever wants to read something in the meantime.
        let uploads = client.session().transfers_at_once().div_ceil(2);
        Self {
            reads: Reads::new(client.clone()),
            client,
            options,
            storage,
            observer,
            root,
            state: Mutex::new(state),
            steps: Arc::default(),
            space: Mutex::default(),
            moving: RwLock::default(),
            trouble: Mutex::default(),
            news: Mutex::default(),
            has_news: Notify::new(),
            uploads: Arc::new(Semaphore::new(uploads)),
            wake: Notify::new(),
            looks: Arc::new(Semaphore::new(LOOKS)),
            watcher: Mutex::default(),
            closing: CancellationToken::new(),
        }
    }

    /// For as long as the result is kept, everything stays where it is.
    async fn standstill(&self) -> Answer<RwLockReadGuard<'_, ()>> {
        tokio::time::timeout_at(until(), self.moving.read()).await.map_err(|_| Status::Later)
    }

    /// Apps look at whatever there is. That should not lead to questions about locked vaults.
    fn session(&self) -> Session {
        self.client.session().without_asking()
    }

    fn path(&self, id: NodeId) -> Answer<RemotePath> {
        lock(&self.state).nodes.path(id).ok_or(Status::Stale)
    }

    /// Fails for what is in a locked vault, no matter how much of it is still known here.
    fn check_open(&self, path: &RemotePath) -> Answer<()> {
        let place = {
            let state = lock(&self.state);
            state.existing(path).or_else(|| state.place(path))
        };
        match place.filter(|place| self.client.session().is_locked(place)) {
            Some(place) => Err(self.failed(&vault::locked(&place))),
            None => Ok(()),
        }
    }

    /// Whether a folder is still where it was before waiting for [`moving`](Self::moving). Otherwise, paths
    /// from back then lead to something else, and whoever wants something has to ask again.
    fn is_still_at(&self, folder: NodeId, path: &RemotePath) -> Answer<()> {
        if self.path(folder)? == *path { Ok(()) } else { Err(Status::Later) }
    }

    /// How much fits where the drive begins. Only the first one to ask has to wait for the server.
    pub async fn space(self: &Arc<Self>) -> Space {
        let known = *lock(&self.space);
        if known.is_none_or(|(_, since)| since.elapsed() >= REFRESH) {
            let volume = self.clone();
            let work = async move {
                let result = volume.session().space(&volume.root).await;
                let found = volume.outcome(result).map(|found| found.unwrap_or(UNKNOWN_SPACE));
                let mut space = lock(&volume.space);
                // Better what it was before than nothing.
                let before = space.map_or(UNKNOWN_SPACE, |(before, _)| before);
                *space = Some((found.unwrap_or(before), Instant::now()));
                Ok(())
            };
            let key = key("space", &[]);
            match known {
                Some(_) => self.steps.begin(key, work),
                None => drop(self.steps.run(key, work).await),
            }
        }
        lock(&self.space).map_or(UNKNOWN_SPACE, |(space, _)| space)
    }

    pub async fn attributes(self: &Arc<Self>, id: NodeId) -> Answer<Attributes> {
        let path = self.path(id)?;
        // Whoever is still writing to a file can go on, even if its vault is locked by now.
        let is_kept = lock(&self.state).drafts.contains_key(&path);
        let is_known = State::is_detached(&path) || (is_kept && self.check_open(&path).is_err());
        if id != ROOT && id != SERVER && !is_known {
            self.load(&path.parent(), VALID).await?;
            self.look_behind(vec![path.clone()]).await?;
        }
        if let Some(attributes) = self.known_attributes(id)? {
            return Ok(attributes);
        }
        self.look(&path).await?;
        self.known_attributes(id)?.ok_or(Status::Io)
    }
}

#[cfg(target_os = "linux")]
impl Volume {
    pub fn opened(&self, id: NodeId) {
        *lock(&self.state).open.entry(id).or_default() += 1;
    }

    /// Returns whether the last handle closed and this node was already detached.
    pub fn closed(&self, id: NodeId) -> bool {
        let mut state = lock(&self.state);
        let Some(count) = state.open.get_mut(&id) else { return false };
        *count -= 1;
        if *count > 0 {
            return false;
        }
        state.open.remove(&id);
        state.nodes.is_detached(id)
    }

    pub fn is_detached(&self, id: NodeId) -> bool {
        lock(&self.state).nodes.is_detached(id)
    }

    /// Drops all open handle tracking and returns detached nodes that still need cleanup.
    pub fn take_detached(&self) -> Vec<NodeId> {
        let mut state = lock(&self.state);
        state.open.clear();
        state.nodes.detached()
    }

    pub async fn discard_detached(self: &Arc<Self>, id: NodeId) -> Answer<()> {
        let Some(path) = lock(&self.state).nodes.path(id).filter(State::is_detached) else {
            return Ok(());
        };
        let key = key("discard", &[&id.to_be_bytes()]);
        let volume = self.clone();
        self.steps.run(key, async move { volume.discard_detached_now(id, &path).await }).await
    }
}

impl Volume {
    /// For a file that nobody has open any more by the time that it is detached.
    async fn discard_closed(&self, id: NodeId) {
        if let Err(status) = self.discard_detached_now(id, &State::detached_path(id)).await {
            tracing::warn!(?status, "a deleted file stays on the server by another name");
        }
    }

    async fn discard_detached_now(&self, id: NodeId, path: &RemotePath) -> Answer<()> {
        let _moving = self.moving.read().await;
        let seen = {
            let mut state = lock(&self.state);
            let Some(seen) = state.seen(path) else {
                state.nodes.remove(DETACHED, id.to_string().as_bytes());
                return Ok(());
            };
            seen
        };
        let _stopped = match &seen.draft {
            Some(draft) => Some(draft.stop().await),
            None => None,
        };
        let place = lock(&self.state).existing(path);
        if let Some(place) = place {
            let result = self.session().remove_file(&place).await;
            match self.changed_by(result) {
                Ok(()) | Err(Status::NotFound) => {}
                Err(status) => return Err(status),
            }
            self.vacated(&place);
        }
        let mut state = lock(&self.state);
        state.forget(path);
        state.nodes.remove(DETACHED, id.to_string().as_bytes());
        drop(state);
        self.observer.status_changed();
        Ok(())
    }

    /// `None` if the size of a file is not known.
    pub fn known_attributes(&self, id: NodeId) -> Answer<Option<Attributes>> {
        let state = lock(&self.state);
        let path = state.nodes.path(id).ok_or(Status::Stale)?;
        let seen = state.seen(&path).ok_or(Status::Stale)?;
        let generation = if seen.kind == Kind::Folder { state.generation(&path) } else { 0 };
        Ok(describe(id, &seen, generation))
    }

    /// Asks about a single file, and takes that over into the listing.
    async fn look(self: &Arc<Self>, path: &RemotePath) -> Answer<()> {
        let (volume, path) = (self.clone(), path.clone());
        let key = key("look", &[path.as_bytes()]);
        self.steps
            .run(key, async move {
                let place = lock(&volume.state).existing(&path).ok_or(Status::NotFound)?;
                let result = volume.session().follow(&place).await;
                let mut metadata = volume.outcome(result)?;
                if metadata.kind == EntryKind::File {
                    metadata.size.get_or_insert(0);
                }
                volume.put(&path, Some(&metadata));
                Ok(())
            })
            .await
    }

    pub async fn lookup(self: &Arc<Self>, folder: NodeId, name: &[u8]) -> Answer<NodeId> {
        match name {
            b"." => return Ok(folder),
            b".." => return lock(&self.state).nodes.parent(folder).ok_or(Status::Stale),
            name if folder == ROOT && names::is_server(name) => return Ok(SERVER),
            _ => {}
        }
        let path = self.path(folder)?;
        self.load(&path, VALID).await?;
        let spelled = |volume: &Self| path.join(lock(&volume.state).spelled(&path, name));
        self.look_behind(vec![spelled(self)]).await?;
        if let Some(id) = self.child(folder, name)? {
            return Ok(id);
        }
        if names::is_worth_asking(name) && !lock(&self.state).is_held(&path.join(name)) {
            self.load(&path, MISSED).await?;
            self.look_behind(vec![spelled(self)]).await?;
        }
        self.child(folder, name)?.ok_or(Status::NotFound)
    }

    fn child(&self, folder: NodeId, name: &[u8]) -> Answer<Option<NodeId>> {
        let mut state = lock(&self.state);
        let path = state.nodes.path(folder).ok_or(Status::Stale)?;
        let name = state.spelled(&path, name);
        let Some(seen) = state.seen(&path.join(&name)) else { return Ok(None) };
        state.nodes.child(folder, &name, seen.kind).map(Some).ok_or(Status::Stale)
    }

    /// Everything in a folder in an order that does not change, starting `after` one of them.
    pub async fn entries(self: &Arc<Self>, folder: NodeId, after: NodeId) -> Answer<Vec<Entry>> {
        let path = self.path(folder)?;
        // Not in the middle, although it would do no harm.
        self.load(&path, if after == 0 { FRESH } else { VALID }).await?;
        let links = {
            let state = lock(&self.state);
            let inside = state.names(&path).into_iter().map(|name| path.join(name));
            inside.filter(|path| state.age_behind(path).is_some()).collect()
        };
        self.look_behind(links).await?;
        let mut state = lock(&self.state);
        if state.nodes.path(folder).as_ref() != Some(&path) {
            return Err(Status::Stale);
        }
        let mut entries = Vec::new();
        for name in state.names(&path) {
            let inside = path.join(&name);
            let Some(seen) = state.seen(&inside) else { continue };
            let id = state.nodes.child(folder, &name, seen.kind).ok_or(Status::Stale)?;
            if id > after {
                let attributes = describe(id, &seen, state.generation(&inside));
                entries.push(Entry {
                    id,
                    name,
                    #[cfg(target_os = "linux")]
                    kind: seen.kind,
                    attributes,
                });
            }
        }
        entries.sort_unstable_by_key(|entry| entry.id);
        Ok(entries)
    }

    /// Finds out what those of the paths that are links lead to, if links are followed. That is done again
    /// from time to time, but nobody has to wait for that.
    async fn look_behind(self: &Arc<Self>, mut paths: Vec<RemotePath>) -> Answer<()> {
        {
            let state = lock(&self.state);
            paths.retain(|path| state.age_behind(path).is_some_and(|age| age >= VALID));
        }
        let key = |path: &RemotePath| key("behind", &[path.as_bytes()]);
        let look = |path: &RemotePath| {
            let (volume, path) = (self.clone(), path.clone());
            async move {
                let _permit = volume.looks.acquire().await;
                let place = lock(&volume.state).existing(&path).ok_or(Status::NotFound)?;
                let found = match volume.session().follow(&place).await {
                    Err(error) if error.is_transient() => return Err(volume.failed(&error)),
                    // Without a size, there is no telling how much to read. This is FTP.
                    Ok(found) if found.kind == EntryKind::File && found.size.is_none() => None,
                    found => found.ok(),
                };
                lock(&volume.state).put_behind(&path, found.as_ref());
                Ok(())
            }
        };
        // All at once, as every one of them takes a while.
        for path in &paths {
            self.steps.begin(key(path), look(path));
        }
        for path in &paths {
            if lock(&self.state).is_followed(path) {
                continue;
            }
            // Something is there in any case.
            if let Err(Status::Later) = self.steps.run(key(path), look(path)).await {
                return Err(Status::Later);
            }
        }
        Ok(())
    }

    pub async fn target(self: &Arc<Self>, id: NodeId) -> Answer<Vec<u8>> {
        let path = self.path(id)?;
        self.check_open(&path)?;
        let known = |volume: &Self| {
            let state = lock(&volume.state);
            let link = state.links.get(&path).filter(|(since, _)| since.elapsed() < VALID);
            link.map(|(_, target)| target.clone())
        };
        if let Some(target) = known(self) {
            return Ok(target);
        }
        let (volume, link) = (self.clone(), path.clone());
        self.steps
            .run(key("target", &[path.as_bytes()]), async move {
                let place = lock(&volume.state).existing(&link).ok_or(Status::NotFound)?;
                let target = match volume.session().resolve(&place).await {
                    Err(error) if error.is_transient() => return Err(volume.failed(&error)),
                    // FTP does not say where links lead.
                    Ok(target) if target == place => None,
                    other => other.ok(),
                };
                let mut state = lock(&volume.state);
                let text = match target.and_then(|target| state.route_to(&target)) {
                    Some(steps) => {
                        let above = state.route(id).ok_or(Status::Stale)?.len() - 1;
                        let mut route = vec![b"..".to_vec(); above];
                        route.extend(steps);
                        if route.is_empty() { b".".to_vec() } else { route.join(&b'/') }
                    }
                    // It has to say something, and this leads nowhere as well.
                    None => b".server/unknown/".to_vec(),
                };
                state.links.insert(link, (Instant::now(), text));
                Ok(())
            })
            .await?;
        known(self).ok_or(Status::Io)
    }

    /// Sees to it that the listing of a folder is not older than `age`.
    async fn load(self: &Arc<Self>, path: &RemotePath, age: Duration) -> Answer<()> {
        self.check_open(path)?;
        let is_known = match self.known_folder(path).as_ref() {
            Some(folder) if folder.is_recent(age.min(REFRESH)) => return Ok(()),
            Some(folder) if folder.is_recent(age) => {
                let (volume, path) = (self.clone(), path.clone());
                detach(async move {
                    let _ = volume.list(&path).await;
                });
                return Ok(());
            }
            Some(_) => true,
            None => false,
        };
        match self.list(path).await {
            // Better than nothing, unless it was locked in the meantime.
            Err(status) if is_known && status != Status::NotFound => self.check_open(path),
            result => result,
        }
    }

    fn known_folder(&self, path: &RemotePath) -> Option<Known> {
        let mut state = lock(&self.state);
        let place = state.place(path);
        let folder = state.use_folder(path)?;
        if let Some(place) = place
            && self.client.changes(&place) != folder.heard
        {
            folder.checked = None;
        }
        Some(Known { is_local: folder.is_local, checked: folder.checked })
    }

    async fn list(self: &Arc<Self>, path: &RemotePath) -> Answer<()> {
        let (volume, path) = (self.clone(), path.clone());
        let key = key("list", &[path.as_bytes()]);
        self.steps.run(key, async move { volume.list_now(&path).await }).await
    }

    async fn list_now(&self, path: &RemotePath) -> Answer<()> {
        // Until nothing has changed while the server was answering.
        for _ in 0..3 {
            let look = |state: &State| {
                (
                    state.moves,
                    state.folders.get(path).map(|folder| (folder.changes, folder.is_local)),
                )
            };
            let (place, before) = {
                let state = lock(&self.state);
                (state.place(path).ok_or(Status::NotFound)?, look(&state))
            };
            let heard = self.client.changes(&place);
            // Our own window may have just asked.
            let listing = match self.client.recent(&place, FRESH) {
                Some(listing) => Ok(listing),
                None => match self.session().is_locked(&place) {
                    true => Err(vault::locked(&place)),
                    false => self.client.contents(&place, false).await,
                },
            };
            let listing = match self.outcome(listing) {
                Ok(listing) => listing,
                Err(status) => {
                    let mut state = lock(&self.state);
                    if let Some(folder) = state.folders.get_mut(path) {
                        // Others may be answered with what is known, but not if there is no such folder.
                        folder.checked = (status != Status::NotFound).then(Instant::now);
                    }
                    if status == Status::NotFound && look(&state) == before && *path != self.root {
                        // Whatever was not uploaded yet stays, and will tell.
                        state.outdate(&path.parent());
                    }
                    return Err(status);
                }
            };
            let mut state = lock(&self.state);
            if look(&state) == before {
                let generation = state.generation(path);
                let mut items = Cow::Borrowed(&*listing.items);
                // Programs that go through everything would fail there.
                if self.session().is_locked(&vault::contents_of(&place)) {
                    items.to_mut().retain(|item| item.raw_name != vault::DECRYPTED.as_bytes());
                }
                state.adopt(path, &items, Instant::now() - listing.age(), heard);
                if state.generation(path) != generation
                    && let Some(watcher) = &*lock(&self.watcher)
                {
                    let _ = watcher.send(path.clone());
                }
                return Ok(());
            }
        }
        // It will calm down at some point.
        match lock(&self.state).folders.contains_key(path) {
            true => Ok(()),
            false => Err(Status::Later),
        }
    }

    /// Also returns whether this is the end.
    pub async fn read(
        self: &Arc<Self>,
        id: NodeId,
        offset: u64,
        count: u64,
    ) -> Answer<(Vec<u8>, bool)> {
        self.check_open(&self.path(id)?)?;
        self.attributes(id).await?;
        let (path, seen, place) = loop {
            let path = self.path(id)?;
            let (seen, place) = {
                let state = lock(&self.state);
                (state.seen(&path).ok_or(Status::Stale)?, state.existing(&path))
            };
            let Some(draft) = &seen.draft else { break (path, seen, place) };
            if let Some(data) = draft.read(offset, count)? {
                let is_end = offset + data.len() as u64 >= draft.state().size;
                return Ok((data, is_end));
            }
        };
        let version = match (seen.kind, seen.version) {
            (Kind::File, Some(version)) => version,
            (Kind::Folder, _) => return Err(Status::IsAFolder),
            _ => return Err(Status::Invalid),
        };
        let place = place.ok_or(Status::Stale)?;
        match self.reads.read(&place, version, offset, count, until()).await {
            Ok(Some(data)) => {
                // Waiting for it may have taken a while.
                self.check_open(&path)?;
                self.worked();
                let is_end = offset + data.len() as u64 >= version.size;
                Ok((data, is_end))
            }
            Ok(None) => Err(Status::Later),
            Err(error) if error.kind == ErrorKind::RemoteChanged => {
                // The system finds out by itself that it has to start over.
                self.look(&path).await?;
                Err(Status::Later)
            }
            Err(error) => {
                if error.kind == ErrorKind::NotFound {
                    lock(&self.state).outdate(&path.parent());
                }
                Err(self.failed(&error))
            }
        }
    }

    /// The local copy of a file, which the server gets later. If it is not needed as a `whole`, a new one
    /// is empty, and so will be the file on the server.
    async fn draft(self: &Arc<Self>, id: NodeId, whole: bool) -> Answer<Arc<Draft>> {
        self.attributes(id).await?;
        if let Some(draft) = self.known_draft(id)? {
            return Ok(draft);
        }
        let volume = self.clone();
        let key = key(if whole { "fetch" } else { "replace" }, &[&id.to_be_bytes()]);
        self.steps
            .run(key, async move {
                let (path, place, moved) = {
                    let state = lock(&volume.state);
                    let path = state.nodes.path(id).ok_or(Status::Stale)?;
                    let place = state.existing(&path).ok_or(Status::Stale)?;
                    (path, place, state.nodes.moved(id))
                };
                let draft = Draft::create(&volume.storage, path, None)?;
                let result = volume.fill(&draft, &place, whole).await;
                let result = result.map_err(|error| volume.failed(&error));
                // Not any earlier, as nobody could move anything for as long as it is downloaded.
                let _moving = volume.moving.read().await;
                let now = lock(&volume.state).nodes.moved(id);
                let result = match now {
                    None => Err(Status::Stale),
                    // This may be of another file that has its name now. Even if not, object storage gives
                    // a file another date when it is moved, as if somebody else had changed it.
                    Some(_) if now != moved => Err(Status::Later),
                    Some(_) => result,
                };
                match result {
                    Ok(()) => volume.adopt_draft(id, draft, whole),
                    Err(status) => {
                        draft.remove();
                        Err(status)
                    }
                }
            })
            .await?;
        self.known_draft(id)?.ok_or(Status::Later)
    }

    fn known_draft(&self, id: NodeId) -> Answer<Option<Arc<Draft>>> {
        let state = lock(&self.state);
        let path = state.nodes.path(id).ok_or(Status::Stale)?;
        let seen = state.seen(&path).ok_or(Status::Stale)?;
        match seen.kind {
            Kind::File => Ok(seen.draft),
            Kind::Folder => Err(Status::IsAFolder),
            Kind::Link => Err(Status::Invalid),
        }
    }

    async fn fill(&self, draft: &Draft, place: &RemotePath, whole: bool) -> Result<()> {
        let session = self.client.session().for_drive();
        let metadata = if whole {
            let content = draft.content();
            download_file(&session, place, &content, None, &Tally::default()).await?
        } else {
            session.follow(place).await?
        };
        let size = std::fs::metadata(draft.content()).map_or(0, |metadata| metadata.len());
        let mut state = draft.state();
        state.base = Some(metadata.fingerprint());
        state.size = size;
        Ok(())
    }

    fn adopt_draft(&self, id: NodeId, draft: Draft, whole: bool) -> Answer<()> {
        let mut state = lock(&self.state);
        // It may have been deleted in the meantime.
        let path = state.nodes.path(id);
        let seen = path.as_ref().and_then(|path| state.seen(path));
        let (Some(path), Some(seen)) = (path, seen) else {
            draft.remove();
            return Err(Status::Stale);
        };
        if seen.draft.is_some() {
            draft.remove();
            return Ok(());
        }
        let mut inner = draft.state();
        inner.path = path.clone();
        inner.modified = whole_seconds(seen.modified);
        if !whole {
            // Whoever wanted this may have to come back for the answer, and finds it empty already.
            inner.written();
        }
        drop(inner);
        state.touch(&path.parent());
        state.drafts.insert(path, Arc::new(draft));
        drop(state);
        self.wake.notify_one();
        Ok(())
    }

    pub async fn write(
        self: &Arc<Self>,
        id: NodeId,
        offset: u64,
        data: &[u8],
        is_last: bool,
    ) -> Answer<()> {
        loop {
            let draft = self.draft(id, true).await?;
            // It may have been let go of just now.
            if draft.write(offset, data)?.is_some() {
                return self.written(&draft, is_last);
            }
        }
    }

    fn written(&self, draft: &Draft, is_last: bool) -> Answer<()> {
        if is_last {
            draft.state().close();
            self.save(draft)?;
        }
        self.wake.notify_one();
        Ok(())
    }

    /// From here on, it does not get lost.
    fn save(&self, draft: &Draft) -> Answer<()> {
        // Until it is written down, so that nothing is moved in the meantime.
        let state = lock(&self.state);
        match state.place(&draft.path()) {
            Some(_) => draft.save().map_err(|error| self.failed(&error)),
            None => {
                draft.unsave();
                Ok(())
            }
        }
    }

    pub async fn commit(self: &Arc<Self>, id: NodeId) -> Answer<()> {
        match self.known_draft(id)? {
            Some(draft) if draft.state().is_dirty => self.written(&draft, true),
            _ => Ok(()),
        }
    }

    pub async fn change(self: &Arc<Self>, id: NodeId, changes: Changes) -> Answer<()> {
        let before = self.attributes(id).await?;
        if let Some(size) = changes.size
            && (before.kind != Kind::File || size != before.size)
        {
            loop {
                let draft = self.draft(id, size > 0).await?;
                if draft.resize(size)?.is_some() {
                    self.written(&draft, false)?;
                    break;
                }
            }
        }
        let path = self.path(id)?;
        if let Some(mode) = changes.mode.map(|mode| mode & 0o7777)
            && mode & 0o777 != before.mode
        {
            self.change_mode(&path, mode).await?;
        }
        if let Some(modified) = changes.modified {
            // The server has its own idea of that. But apps that copy files look at whether it worked.
            let mut state = lock(&self.state);
            match state.drafts.get(&path) {
                Some(draft) => draft.state().modified = whole_seconds(modified),
                None => state.show(&path, modified),
            }
            state.touch(&path.parent());
        }
        Ok(())
    }

    async fn change_mode(self: &Arc<Self>, path: &RemotePath, mode: u32) -> Answer<()> {
        let (place, creating) = {
            let state = lock(&self.state);
            let place = state.existing(path);
            let draft = state.drafts.get(path);
            let mut creating = None;
            if let Some(draft) = draft {
                let mut inner = draft.state();
                inner.mode = Some(mode);
                if place.is_none() && matches!(inner.phase, crate::drafts::Phase::Sending(_)) {
                    creating = Some(draft.clone());
                }
            }
            (place, creating)
        };
        if place.is_none() && creating.is_none() {
            return Ok(());
        }
        let (volume, path) = (self.clone(), path.clone());
        self.steps
            .run(key("mode", &[path.as_bytes(), &mode.to_be_bytes()]), async move {
                let place = match (place, creating) {
                    (Some(place), _) => place,
                    // The upload already chose its permissions. Apply this change
                    // once the file appears, unless it moved or changed again.
                    (None, Some(draft)) => {
                        let _sent = draft.sending.lock().await;
                        let state = lock(&volume.state);
                        if !state.drafts.get(&path).is_some_and(|d| Arc::ptr_eq(d, &draft))
                            || draft.state().mode != Some(mode)
                        {
                            return Ok(());
                        }
                        let Some(place) = state.existing(&path) else { return Ok(()) };
                        place
                    }
                    (None, None) => return Ok(()),
                };
                match volume.session().set_mode(&place, mode).await {
                    // There is no such thing on all servers, and nobody would copy anything to them if
                    // that was an error.
                    Err(error) if error.kind == ErrorKind::Unsupported => return Ok(()),
                    result => volume.changed_by(result)?,
                }
                let mut state = lock(&volume.state);
                state.set_mode(&path, mode);
                Ok(())
            })
            .await
    }

    pub async fn create(
        self: &Arc<Self>,
        folder: NodeId,
        name: &[u8],
        how: Creation,
    ) -> Answer<NodeId> {
        loop {
            let path = self.target_path(folder, name).await?;
            if let Some(id) = self.child(folder, name)? {
                return self.create_again(id, &path, how).await;
            }
            // Otherwise, somebody else was faster, or the folder is elsewhere now.
            if let Some(id) = self.create_now(folder, &path, how).await? {
                return Ok(id);
            }
        }
    }

    /// There is something by that name already.
    async fn create_again(
        self: &Arc<Self>,
        id: NodeId,
        path: &RemotePath,
        how: Creation,
    ) -> Answer<NodeId> {
        let seen = lock(&self.state).seen(path).ok_or(Status::Stale)?;
        match how {
            Creation::Any(_) if seen.kind == Kind::Folder => Err(Status::IsAFolder),
            Creation::Any(changes) if seen.kind == Kind::File => {
                self.change(id, changes).await.map(|()| id)
            }
            Creation::Exclusive(verifier)
                if seen.draft.is_some_and(|draft| draft.state().verifier == Some(verifier)) =>
            {
                Ok(id)
            }
            _ => Err(Status::Exists),
        }
    }

    /// `None` if it is not possible to have it at `path` any more.
    async fn create_now(
        &self,
        folder: NodeId,
        path: &RemotePath,
        how: Creation,
    ) -> Answer<Option<NodeId>> {
        let changes = match how {
            Creation::Any(changes) | Creation::New(changes) => changes,
            Creation::Exclusive(_) => Changes::default(),
        };
        let _moving = self.standstill().await?;
        let draft = Draft::create(&self.storage, path.clone(), None)?;
        let mut inner = draft.state();
        inner.written();
        inner.mode = changes.mode.map(|mode| mode & 0o7777);
        if let Creation::Exclusive(verifier) = how {
            inner.verifier = Some(verifier);
        }
        if let Some(modified) = changes.modified {
            inner.modified = whole_seconds(modified);
        }
        drop(inner);
        let mut state = lock(&self.state);
        let is_there = state.nodes.path(folder).is_some_and(|folder| folder == path.parent());
        if !is_there || state.seen(path).is_some() {
            draft.remove();
            return Ok(None);
        }
        state.drafts.insert(path.clone(), Arc::new(draft));
        state.touch(&path.parent());
        let id = state.nodes.child(folder, path.file_name().unwrap_or_default(), Kind::File);
        drop(state);
        self.wake.notify_one();
        id.map(Some).ok_or(Status::Io)
    }

    /// Where to create something. Looks at the folder first.
    async fn target_path(self: &Arc<Self>, folder: NodeId, name: &[u8]) -> Answer<RemotePath> {
        if name.is_empty() || matches!(name, b"." | b"..") || name.contains(&b'/') {
            return Err(Status::Invalid);
        }
        if names::is_unwanted(name, folder == ROOT, lock(&self.state).is_mac) {
            return Err(Status::Refused);
        }
        let path = self.path(folder)?;
        self.load(&path, VALID).await?;
        let path = path.join(lock(&self.state).spelled(&path, name));
        self.look_behind(vec![path.clone()]).await?;
        Ok(path)
    }

    #[cfg(unix)]
    pub async fn symlink(
        self: &Arc<Self>,
        folder: NodeId,
        name: &[u8],
        target: &[u8],
    ) -> Answer<NodeId> {
        if !self.client.session().supports_symlinks() {
            return Err(Status::Unsupported);
        }
        let path = self.target_path(folder, name).await?;
        let volume = self.clone();
        let target = target.to_vec();
        self.steps
            .run(key("symlink", &[path.as_bytes(), &target]), async move {
                let _moving = volume.moving.read().await;
                volume.is_still_at(folder, &path.parent())?;
                let place = {
                    let state = lock(&volume.state);
                    if state.seen(&path).is_some() {
                        return Err(Status::Exists);
                    }
                    state.place(&path).ok_or(Status::Unsupported)?
                };
                volume.changed_by(volume.session().symlink(&place, &target).await)?;
                // Reads still go through target(), which keeps the system on this drive.
                let metadata = Metadata {
                    size: Some(target.len() as u64),
                    mode: Some(0o777),
                    modified: Some(SystemTime::now()),
                    ..Metadata::new(EntryKind::Symlink)
                };
                volume.put(&path, Some(&metadata));
                Ok(())
            })
            .await?;
        self.child(folder, name)?.ok_or(Status::Io)
    }

    pub async fn make_folder(
        self: &Arc<Self>,
        folder: NodeId,
        name: &[u8],
        mode: Option<u32>,
    ) -> Answer<NodeId> {
        let path = self.target_path(folder, name).await?;
        let volume = self.clone();
        self.steps
            .run(key("folder", &[path.as_bytes()]), async move {
                let _moving = volume.moving.read().await;
                volume.is_still_at(folder, &path.parent())?;
                let place = {
                    let mut state = lock(&volume.state);
                    if state.seen(&path).is_some() {
                        return Err(Status::Exists);
                    }
                    let Some(place) = state.place(&path) else {
                        state.add_folder(&path, true, 0);
                        return Ok(());
                    };
                    place
                };
                let session = volume.session();
                volume.changed_by(session.make_dir(&place).await)?;
                let mut metadata = new_folder();
                // Whoever wants it for themselves has a reason.
                if let Some(mode) = mode.filter(|mode| mode & 0o077 == 0) {
                    match session.set_mode(&place, mode).await {
                        Ok(()) => metadata.mode = Some(mode),
                        // Not every server has permissions.
                        Err(error) if error.kind == ErrorKind::Unsupported => {}
                        Err(error) => {
                            // Whatever goes in there would be for everybody to see.
                            if let Err(error) = session.remove_dir(&place).await {
                                tracing::warn!(%place, %error, "a folder is not private");
                                volume.put(&path, Some(&metadata));
                            }
                            // Not to be asked again, as it would be in its own way.
                            return Err(Status::from(&error));
                        }
                    }
                }
                volume.put(&path, Some(&metadata));
                let heard = volume.client.changes(&place);
                lock(&volume.state).add_folder(&path, false, heard);
                Ok(())
            })
            .await?;
        self.child(folder, name)?.ok_or(Status::Io)
    }

    pub async fn remove(
        self: &Arc<Self>,
        folder: NodeId,
        name: &[u8],
        is_folder: bool,
    ) -> Answer<()> {
        let above = self.path(folder)?;
        self.load(&above, VALID).await?;
        let name = lock(&self.state).spelled(&above, name);
        let path = above.join(&name);
        self.look_behind(vec![path.clone()]).await?;
        let key = key(if is_folder { "rmdir" } else { "remove" }, &[path.as_bytes()]);
        let volume = self.clone();
        self.steps
            .run(key, async move {
                let result = volume.remove_now((folder, &above), &name, &path, is_folder).await;
                volume.wake.notify_one();
                if let Some(id) = result? {
                    volume.discard_closed(id).await;
                }
                Ok(())
            })
            .await
    }

    async fn remove_now(
        &self,
        (folder, above): (NodeId, &RemotePath),
        name: &[u8],
        path: &RemotePath,
        is_folder: bool,
    ) -> Answer<Option<NodeId>> {
        // Detaching an open file or moving drafts out of a link needs the same lock as rename.
        let open_file = |state: &State| {
            state.nodes.child_id(folder, name).filter(|id| state.open.contains_key(id))
        };
        let exclusive = {
            let state = lock(&self.state);
            state.seen(path).is_some_and(|seen| seen.is_link) || open_file(&state).is_some()
        };
        let (_read, _write) = match exclusive {
            true => (None, Some(self.moving.write().await)),
            false => (Some(self.moving.read().await), None),
        };
        self.is_still_at(folder, above)?;
        let (seen, affected, stays_open) = {
            let state = lock(&self.state);
            let seen = state.seen(path).ok_or(Status::NotFound)?;
            match (seen.is_folder(), is_folder) {
                (true, false) => return Err(Status::IsAFolder),
                (false, true) => return Err(Status::NotAFolder),
                _ => {}
            }
            let affected: Vec<_> = if seen.is_link {
                state
                    .drafts
                    .iter()
                    .filter(|(other, _)| other.is_inside(path))
                    .map(|(other, draft)| (other.clone(), draft.clone()))
                    .collect()
            } else {
                seen.draft.iter().map(|draft| (path.clone(), draft.clone())).collect()
            };
            let stays_open =
                seen.kind == Kind::File && !seen.is_link && open_file(&state).is_some();
            (seen, affected, stays_open)
        };
        if !exclusive && (seen.is_link || stays_open) {
            return Err(Status::Later);
        }
        // Something that is just being uploaded may be there once that is over.
        let mut stopped = Vec::with_capacity(affected.len());
        for (_, draft) in &affected {
            stopped.push(draft.stop().await);
        }
        let (place, pending) = {
            let state = lock(&self.state);
            if is_folder && state.has_own(path) {
                return Err(Status::NotEmpty);
            }
            let pending: Vec<_> = if seen.is_link {
                affected
                    .iter()
                    .filter(|(other, draft)| {
                        let inner = draft.state();
                        inner.is_dirty && !inner.is_gone && state.place(other).is_some()
                    })
                    .cloned()
                    .collect()
            } else {
                Vec::new()
            };
            (state.existing(path), pending)
        };
        let relocated = if !pending.is_empty() {
            let Some(place) = &place else {
                return Err(Status::Refused);
            };
            let session = self.session();
            let target = match session.resolve(place).await {
                Ok(target)
                    if target != *place && !target.is_inside(place) && !target.is_inside(path) =>
                {
                    target
                }
                Ok(_) => return Err(Status::Refused),
                Err(error) if error.is_transient() => return Err(self.failed(&error)),
                Err(_) => return Err(Status::Refused),
            };
            let state = lock(&self.state);
            let mut moves = Vec::with_capacity(pending.len());
            for (old, draft) in pending {
                let Some(new_path) = old.rebased(path, &target) else {
                    return Err(Status::Refused);
                };
                if state.place(&new_path).is_none() {
                    return Err(Status::Refused);
                }
                if state.drafts.get(&new_path).is_some_and(|other| other.state().is_dirty) {
                    return Err(Status::Refused);
                }
                moves.push((old, new_path, draft));
            }
            moves
        } else {
            Vec::new()
        };
        // A detached handle can keep using its draft. Otherwise keep the original under a
        // temporary name on the server until the last handle closes.
        let mut hidden = None;
        if let Some(place) = place {
            if stays_open && seen.draft.is_none() {
                hidden = Some(self.hide_on_server(&place, seen.entry_kind()).await?);
            } else {
                let session = self.session();
                let result = match is_folder {
                    true => {
                        // Unlinking a child can interrupt its upload. Its temporary file
                        // is removed asynchronously and would make rmdir fail with ENOTEMPTY.
                        session.swept().await;
                        session.remove_dir(&place).await
                    }
                    false => session.remove_file(&place).await,
                };
                match self.changed_by(result) {
                    // That is what was wanted.
                    Ok(()) | Err(Status::NotFound) => {}
                    Err(status) => return Err(status),
                }
                self.vacated(&place);
            }
        }
        let (saved, discard) = {
            let mut state = lock(&self.state);
            let mut saved = Vec::with_capacity(relocated.len());
            for (old, new_path, draft) in relocated {
                if state.drafts.remove(&old).is_some() {
                    state.drop_draft(&new_path);
                    draft.state().path = new_path.clone();
                    state.drafts.insert(new_path.clone(), draft.clone());
                    state.touch(&new_path.parent());
                    self.reads.forget(&new_path);
                    saved.push(draft);
                }
            }
            let discard = if stays_open {
                let detached = state.detach(folder, name, path, hidden);
                detached.filter(|id| !state.open.contains_key(id))
            } else {
                state.forget(path);
                state.nodes.remove(folder, name);
                None
            };
            (saved, discard)
        };
        for draft in &saved {
            if let Err(status) = self.save(draft) {
                tracing::warn!(?status, "a file may not survive a crash");
            }
        }
        drop(stopped);
        self.observer.status_changed();
        Ok(discard)
    }

    /// Renames `place` to a unique temporary name next to it without replacing any existing file.
    async fn hide_on_server(&self, place: &RemotePath, kind: EntryKind) -> Answer<RemotePath> {
        let session = self.session();
        for _ in 0..16 {
            let hidden = place.parent().join(names::hidden(place));
            match self.changed_by(session.rename_entry(place, kind, &hidden, false).await) {
                Ok(()) => {
                    self.reads.forget(place);
                    self.reads.forget(&hidden);
                    self.client.gone(place);
                    self.client.gone(&hidden);
                    self.tell(&place.parent());
                    return Ok(hidden);
                }
                Err(Status::Exists) => continue,
                Err(status) => return Err(status),
            }
        }
        Err(Status::Exists)
    }

    pub async fn rename(
        self: &Arc<Self>,
        from: (NodeId, &[u8]),
        to: (NodeId, &[u8]),
    ) -> Answer<()> {
        let target = self.target_path(to.0, to.1).await?;
        let folder = self.path(from.0)?;
        self.load(&folder, VALID).await?;
        let source = folder.join(lock(&self.state).spelled(&folder, from.1));
        if source == target {
            return Ok(());
        }
        self.look_behind(vec![source.clone()]).await?;
        if target.is_inside(&source) {
            return Err(Status::Invalid);
        }
        let places = {
            let state = lock(&self.state);
            (state.place(&source), state.place(&target))
        };
        // Into a vault or out of one.
        if let (Some(source), Some(target)) = places
            && !Session::can_rename(&source, &target)
        {
            return Err(Status::Elsewhere);
        }
        let (volume, folders) = (self.clone(), (from.0, to.0));
        self.steps
            .run(key("rename", &[source.as_bytes(), target.as_bytes()]), async move {
                let moving = volume.moving.write().await;
                // This also means that the target is still not inside the source.
                let is_there = volume
                    .is_still_at(folders.0, &folder)
                    .and_then(|()| volume.is_still_at(folders.1, &target.parent()));
                let result = match is_there {
                    Ok(()) => volume.rename_now((folders.0, &source), (folders.1, &target)).await,
                    Err(status) => Err(status),
                };
                drop(moving);
                // Uploads were stopped for this, and none could begin.
                volume.wake.notify_one();
                if let Some(id) = result? {
                    volume.discard_closed(id).await;
                }
                Ok(())
            })
            .await
    }

    async fn rename_now(
        &self,
        (from_folder, from): (NodeId, &RemotePath),
        (to_folder, to): (NodeId, &RemotePath),
    ) -> Answer<Option<NodeId>> {
        let affected: Vec<_> = {
            let state = lock(&self.state);
            let is_affected = |path: &RemotePath| path.is_inside(from) || path == to;
            let affected = state.drafts.iter().filter(|(path, _)| is_affected(path));
            affected.map(|(_, draft)| draft.clone()).collect()
        };
        let mut stopped = Vec::new();
        for draft in &affected {
            stopped.push(draft.stop().await);
        }
        self.session().swept().await;

        let to_name = to.file_name().unwrap_or_default();
        let (seen, replaced, replaced_open, source, destination, mut existing) = {
            let state = lock(&self.state);
            let seen = state.seen(from).ok_or(Status::NotFound)?;
            let replaced = state.seen(to);
            let replaced_open = (!seen.is_folder()
                && replaced.as_ref().is_some_and(|seen| seen.kind == Kind::File))
            .then(|| {
                state.nodes.child_id(to_folder, to_name).filter(|id| state.open.contains_key(id))
            })
            .flatten();
            (
                seen,
                replaced,
                replaced_open,
                state.existing(from),
                state.place(to),
                state.existing(to),
            )
        };
        let is_folder = seen.is_folder();
        let replaced_is_folder = replaced.as_ref().map(Seen::is_folder);
        match (is_folder, replaced_is_folder) {
            (true, Some(false)) => return Err(Status::NotAFolder),
            (false, Some(true)) => return Err(Status::IsAFolder),
            (true, Some(true)) if lock(&self.state).has_own(to) => return Err(Status::NotEmpty),
            _ => {}
        }

        let session = self.session();
        let mut removed = None;
        if is_folder && let Some(existing) = &existing {
            let mode = lock(&self.state).known(to).and_then(|item| item.mode);
            // Only works if there is nothing in it.
            self.changed_by(session.remove_dir(existing).await)?;
            removed = Some((existing.clone(), mode));
        }

        // Preserve an open file at the destination so existing handles keep reading its contents.
        let replaced_has_draft = replaced.as_ref().is_some_and(|seen| seen.draft.is_some());
        let mut hidden_replaced = None;
        if replaced_open.is_some()
            && !replaced_has_draft
            && let Some(place) = existing.take()
        {
            // Only files are open.
            let hidden = self.hide_on_server(&place, EntryKind::File).await?;
            hidden_replaced = Some((place, hidden));
        }

        let is_replacing = !is_folder && existing.is_some();
        // Object storage makes a copy, with another date. That is no reason to suspect somebody else, if
        // nobody had changed it up to now.
        let mut unchanged = Vec::new();
        for draft in affected.iter().filter(|_| source.is_some()) {
            let place = lock(&self.state).place(&draft.path());
            let known = draft.state().base;
            if let (Some(place), Some(known)) = (place, known)
                && draft.path().is_inside(from)
                && session.fingerprint(&place).await.is_ok_and(|found| found == known)
            {
                unchanged.push(draft.clone());
            }
        }
        // Files that are only here replace others by being uploaded, which keeps their permissions.
        let mut base = None;
        let mut alias = None;
        let server_result: Answer<()> = async {
            match (&source, &destination) {
                (Some(source), Some(destination)) => {
                    let renamed =
                        session.rename_entry(source, seen.entry_kind(), destination, is_replacing);
                    self.changed_by(renamed.await)?;
                    alias = (destination != to).then(|| destination.clone());
                    self.moved_away(source, destination, is_folder);
                }
                (Some(source), None) => {
                    let hidden = self.hide_on_server(source, seen.entry_kind()).await?;
                    self.observer.moved(source, &hidden, is_folder);
                    alias = Some(hidden);
                }
                (None, Some(destination)) if is_folder => self.publish(from, destination).await?,
                (None, Some(destination)) if is_replacing => {
                    match session.fingerprint(destination).await {
                        Ok(found) => base = Some(found),
                        Err(error) if error.kind == ErrorKind::NotFound => {}
                        Err(error) => return Err(self.failed(&error)),
                    }
                }
                (None, _) => {}
            }
            Ok(())
        }
        .await;
        if let Err(status) = server_result {
            if let Some((original, hidden)) = hidden_replaced {
                let renamed =
                    session.rename_entry(&hidden, EntryKind::File, &original, false).await;
                if let Err(error) = renamed {
                    tracing::warn!(%hidden, %original, %error, "a replaced file stays hidden");
                }
                self.reads.forget(&hidden);
                self.reads.forget(&original);
                self.client.gone(&hidden);
                self.client.gone(&original);
                self.tell(&original.parent());
            }
            if let Some((place, mode)) = removed
                && !self.bring_back(&place, mode).await
            {
                self.put(to, None);
            }
            return Err(status);
        }
        if removed.is_some() {
            self.put(to, None);
        }

        let is_new = source.is_none() && destination.is_some();
        let own = lock(&self.state).own(from);
        let (drafts, places, discard) = {
            let mut state = lock(&self.state);
            // Still there until the upload is done.
            let replaced = state.kept(to).filter(|_| is_new && is_replacing);
            let detached = if replaced_open.is_some() {
                state.detach(to_folder, to_name, to, hidden_replaced.map(|(_, hidden)| hidden))
            } else {
                None
            };
            state.moved(from, to, alias);
            state
                .nodes
                .rename((from_folder, from.file_name().unwrap_or_default()), (to_folder, to_name));
            if let Some(replaced) = replaced {
                state.put_back(to, replaced);
            }
            if is_new && is_folder {
                for path in own.0.iter().filter_map(|path| path.rebased(from, to)) {
                    state.settle_folder(&path);
                }
                for path in own.1.iter().filter_map(|(path, _)| path.rebased(from, to)) {
                    state.settle_alias(&path);
                }
            }
            let drafts: Vec<_> = affected
                .iter()
                .filter(|draft| !draft.state().is_gone && !State::is_detached(&draft.path()))
                .collect();
            let places: Vec<_> = drafts.iter().map(|draft| state.place(&draft.path())).collect();
            let discard = detached.filter(|id| !state.open.contains_key(id));
            (drafts, places, discard)
        };
        for (draft, place) in drafts.into_iter().zip(places) {
            let was_unchanged = unchanged.iter().any(|unchanged| Arc::ptr_eq(unchanged, draft));
            let found = match &place {
                Some(place) if was_unchanged => session.fingerprint(place).await.ok(),
                _ => None,
            };
            let mut inner = draft.state();
            if let (Some(found), Some(known)) = (found, inner.base)
                && found.size == known.size
            {
                inner.base = Some(found);
            }
            if is_new && !is_folder {
                inner.base = base;
                inner.is_dirty = true;
            }
            if inner.is_dirty {
                // Whoever moves it has finished writing.
                inner.close();
            }
            drop(inner);
            self.save(draft)?;
        }
        drop(stopped);
        self.observer.status_changed();
        Ok(discard)
    }

    /// Creates an empty folder again that was removed for something that did not take its place after all.
    /// Returns whether it is there.
    async fn bring_back(&self, place: &RemotePath, mode: Option<u32>) -> bool {
        let session = self.session();
        match self.client.note(session.make_dir(place).await) {
            Ok(()) => {
                if let Some(mode) = mode
                    && let Err(error) = session.set_mode(place, mode & 0o7777).await
                {
                    tracing::warn!(%place, %error, "a folder lost its permissions");
                }
                true
            }
            Err(error) if error.kind == ErrorKind::AlreadyExists => true,
            Err(error) => {
                tracing::warn!(%error, "an empty folder couldn't be brought back");
                false
            }
        }
    }

    fn moved_away(&self, from: &RemotePath, to: &RemotePath, is_folder: bool) {
        self.vacated(from);
        self.vacated(to);
        self.observer.moved(from, to, is_folder);
    }

    /// Something else is at `place` on the server now, or nothing.
    fn vacated(&self, place: &RemotePath) {
        self.reads.forget(place);
        self.client.gone(place);
        self.tell(&place.parent());
    }

    /// Creates folders that were only here up to now, along with what belongs in them. The files are
    /// uploaded later.
    async fn publish(&self, from: &RemotePath, destination: &RemotePath) -> Answer<()> {
        let session = self.session();
        let (folders, aliases) = lock(&self.state).own(from);
        for folder in &folders {
            let Some(place) = folder.rebased(from, destination) else { continue };
            self.changed_by(session.make_dir(&place).await)?;
        }
        for (path, alias) in &aliases {
            let Some(place) = path.rebased(from, destination) else { continue };
            self.changed_by(session.rename(alias, &place, false).await)?;
        }
        self.tell(&destination.parent());
        Ok(())
    }

    /// Takes over what the server has now.
    pub fn put(&self, path: &RemotePath, metadata: Option<&Metadata>) {
        let mut state = lock(&self.state);
        let name = path.file_name().unwrap_or_default();
        state.put(path, metadata.map(|metadata| item(name, metadata)));
        let place = state.place(path);
        drop(state);
        if let Some(place) = place {
            self.tell(&place.parent());
        }
    }

    /// Lets others know that something on the server was changed by us.
    pub fn tell(&self, folder: &RemotePath) {
        let changes = self.client.changed(folder);
        {
            // This was us. If it was not the only change, there is no telling, and it is not up to date.
            let mut state = lock(&self.state);
            let known = state.folders.get_mut(folder);
            if let Some(known) = known.filter(|known| known.heard + 1 == changes) {
                known.heard = changes;
            }
        }
        lock(&self.news).insert(folder.clone());
        self.has_news.notify_one();
    }

    /// Passes it on, a little later, as there is often more to come.
    pub async fn spread_news(self: Arc<Self>) {
        loop {
            self.has_news.notified().await;
            tokio::time::sleep(GATHER).await;
            for folder in std::mem::take(&mut *lock(&self.news)) {
                self.observer.folder_changed(&folder);
            }
        }
    }

    fn worked(&self) {
        *lock(&self.trouble) = None;
    }

    fn outcome<T>(&self, result: Result<T>) -> Answer<T> {
        match self.client.note(result) {
            Ok(value) => {
                self.worked();
                Ok(value)
            }
            Err(error) => Err(self.failed(&error)),
        }
    }

    /// For what may have happened even if we do not know. Asking again would not be the same.
    fn changed_by<T>(&self, result: Result<T>) -> Answer<T> {
        self.client.note(result).map_err(|error| {
            tracing::debug!(%error, "a change was not possible");
            match error.kind {
                ErrorKind::Unreachable => self.failed(&error),
                _ => Status::from(&error),
            }
        })
    }

    /// If the connection is gone, it is worth waiting for another one, but not forever.
    fn failed(&self, error: &Error) -> Status {
        if !error.is_transient() {
            if error.kind != ErrorKind::NotFound {
                tracing::debug!(%error, "something on a drive failed");
            }
            return Status::from(error);
        }
        let (mut trouble, now) = (lock(&self.trouble), Instant::now());
        let first =
            trouble.filter(|(_, last)| last.elapsed() < OUTAGE).map_or(now, |(first, _)| first);
        *trouble = Some((first, now));
        if first.elapsed() < OUTAGE { Status::Later } else { Status::Io }
    }
}

/// Windows does not care about upper and lower case, so somebody has to know all names in a folder.
#[cfg(windows)]
impl Volume {
    /// Sees to it that [`names`](Self::names) knows what is in a folder.
    pub async fn look_into(self: &Arc<Self>, folder: NodeId) -> Answer<()> {
        self.load(&self.path(folder)?, VALID).await
    }

    /// All names in a folder, and a number for this state of it. `None` if that is still `known`.
    pub fn names(&self, folder: NodeId, known: Option<u64>) -> Answer<Option<(u64, Names)>> {
        let state = lock(&self.state);
        let path = state.nodes.path(folder).ok_or(Status::Stale)?;
        let generation = state.generation(&path);
        if generation != 0 && known == Some(generation) {
            return Ok(None);
        }
        Ok(Some((generation, state.names(&path))))
    }

    /// The folder in which something is, and its name there.
    pub fn whereabouts(&self, id: NodeId) -> Answer<(NodeId, Vec<u8>)> {
        let state = lock(&self.state);
        let parent = state.nodes.parent(id).ok_or(Status::Stale)?;
        let path = state.nodes.path(id).ok_or(Status::Stale)?;
        Ok((parent, path.file_name().unwrap_or_default().into()))
    }

    /// The number of a folder, if the system has ever asked for it.
    pub fn known_id(&self, path: &RemotePath) -> Option<NodeId> {
        lock(&self.state).nodes.find(path)
    }

    /// Whoever is looking at a folder may believe something that is not true.
    pub fn look_at(&self, folder: NodeId) {
        if let (Ok(path), Some(watcher)) = (self.path(folder), &*lock(&self.watcher)) {
            let _ = watcher.send(path);
        }
    }

    /// Something was changed in one of our own windows, so what is shown elsewhere is not up to date.
    pub async fn look_again(self: &Arc<Self>, folder: &RemotePath) {
        let is_known = lock(&self.state).folders.contains_key(folder);
        if is_known {
            let _ = self.load(folder, VALID).await;
        }
    }
}

#[cfg(windows)]
type Names = std::collections::BTreeSet<Vec<u8>>;

struct Known {
    is_local: bool,
    checked: Option<Instant>,
}

impl Known {
    fn is_recent(&self, age: Duration) -> bool {
        self.is_local || self.checked.is_some_and(|checked| checked.elapsed() < age)
    }
}

fn describe(id: NodeId, seen: &Seen, generation: u64) -> Option<Attributes> {
    Some(Attributes {
        id,
        kind: seen.kind,
        #[cfg(windows)]
        is_link: seen.is_link,
        mode: seen.mode,
        size: if seen.kind == Kind::File { seen.size? } else { seen.size.unwrap_or(0) },
        modified: seen.modified,
        generation,
    })
}

fn new_folder() -> Metadata {
    Metadata { modified: Some(SystemTime::now()), ..Metadata::new(EntryKind::Directory) }
}

/// Everything here is on this side only, so that no server is needed.
#[cfg(all(test, unix))]
mod tests {
    use starport_client::{Address, SshSetup};
    use tempfile::TempDir;

    use super::*;
    use crate::{Pace, nobody::Nobody};

    impl Observer for Nobody {
        fn folder_changed(&self, _: &RemotePath) {}
        fn moved(&self, _: &RemotePath, _: &RemotePath, _: bool) {}
        fn status_changed(&self) {}
        fn kept_both(&self, _: &RemotePath, _: &RemotePath) {}
    }

    /// A folder that is kept from the server, with others in it: `a`, `a/x`, `b` and `b/x`.
    struct Setup {
        volume: Arc<Volume>,
        top: NodeId,
        a: NodeId,
        b: NodeId,
        _storage: TempDir,
    }

    /// A folder, and what is in it as a path from the top.
    type Place<'a> = (NodeId, &'a str);

    fn path(below: &str) -> RemotePath {
        RemotePath::from("/home/.TemporaryItems").join(below)
    }

    impl Setup {
        fn new() -> Self {
            let ssh = SshSetup { config_file: None, own: None };
            let address = Address::parse("sftp://test.invalid").unwrap();
            let client = Arc::new(Client::new(&address, ssh, Arc::new(Nobody)).unwrap());
            let storage = tempfile::tempdir().unwrap();
            let options = Options { pace: Pace::default(), owner: (0, 0), follows_links: false };
            let (root, place) = ("/home".into(), storage.path().to_path_buf());
            let volume = Volume::new(client, root, options, place, Arc::new(Nobody), vec![]);
            let (top, a, b) = {
                let mut state = lock(&volume.state);
                state.is_mac = true;
                for below in ["", "a", "a/x", "b", "b/x"] {
                    state.add_folder(&path(below), true, 0);
                }
                let mut child =
                    |folder, name: &[u8]| state.nodes.child(folder, name, Kind::Folder).unwrap();
                let top = child(ROOT, b".TemporaryItems");
                let (a, b) = (child(top, b"a"), child(top, b"b"));
                child(a, b"x");
                child(b, b"x");
                (top, a, b)
            };
            Self { volume: Arc::new(volume), top, a, b, _storage: storage }
        }

        /// Asks for something that has to wait while others are moved, one after the other.
        async fn during<T>(
            &self,
            moves: &[(Place<'_>, Place<'_>)],
            question: impl Future<Output = Answer<T>>,
        ) -> Answer<T> {
            let moving = self.volume.moving.write().await;
            let work = async {
                for ((from, source), (to, target)) in moves {
                    let from = (*from, &path(source));
                    let to = (*to, &path(target));
                    assert_eq!(self.volume.rename_now(from, to).await, Ok(None));
                }
                drop(moving);
            };
            // The question comes first, and gets as far as it can without the lock.
            tokio::join!(biased; question, work).0
        }

        /// The same, while `a` becomes `c`, and `b` becomes `a`.
        async fn while_replaced<T>(&self, question: impl Future<Output = Answer<T>>) -> Answer<T> {
            let top = self.top;
            let moves = [((top, "a"), (top, "c")), ((top, "b"), (top, "a"))];
            let answer = self.during(&moves, question).await;
            assert_eq!(self.volume.path(self.a), Ok(path("c")));
            assert_eq!(self.volume.path(self.b), Ok(path("a")));
            answer
        }

        fn has(&self, path: &str) -> bool {
            lock(&self.volume.state).seen(&self::path(path)).is_some()
        }
    }

    #[tokio::test]
    async fn folders_do_not_end_up_in_each_other() {
        let setup = Setup::new();
        let (volume, top, a, b) = (&setup.volume, setup.top, setup.a, setup.b);
        let rename = || volume.rename((top, b"b"), (a, b"b"));
        let answer = setup.during(&[((top, "a"), (b, "b/a"))], rename()).await;
        assert_eq!(answer, Err(Status::Later));
        // The system asks again.
        assert_eq!(rename().await, Err(Status::Invalid));
        assert_eq!((volume.path(a), volume.path(b)), (Ok(path("b/a")), Ok(path("b"))));
    }

    #[tokio::test]
    async fn what_is_moved_is_what_was_meant() {
        let setup = Setup::new();
        let (volume, top, a) = (&setup.volume, setup.top, setup.a);
        let rename = || volume.rename((a, b"x"), (top, b"y"));
        assert_eq!(setup.while_replaced(rename()).await, Err(Status::Later));
        assert!(setup.has("a/x") && setup.has("c/x") && !setup.has("y"));
        assert_eq!(rename().await, Ok(()));
        assert!(setup.has("a/x") && !setup.has("c/x") && setup.has("y"));
    }

    #[tokio::test]
    async fn what_is_deleted_is_what_was_meant() {
        let setup = Setup::new();
        let remove = || setup.volume.remove(setup.a, b"x", true);
        assert_eq!(setup.while_replaced(remove()).await, Err(Status::Later));
        assert!(setup.has("a/x") && setup.has("c/x"));
        assert_eq!(remove().await, Ok(()));
        assert!(setup.has("a/x") && !setup.has("c/x"));
    }

    #[tokio::test]
    async fn new_folders_are_where_they_were_meant_to_be() {
        let setup = Setup::new();
        let make = || setup.volume.make_folder(setup.a, b"new", None);
        assert_eq!(setup.while_replaced(make()).await, Err(Status::Later));
        assert!(!setup.has("a/new") && !setup.has("c/new"));
        assert!(make().await.is_ok());
        assert!(!setup.has("a/new") && setup.has("c/new"));
    }
}
