use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Instant,
};

use async_trait::async_trait;
use starport_core::{RemotePath, Result};
use tokio::sync::{broadcast, watch};
use tokio_util::sync::CancellationToken;

use crate::{FileItem, cancelled, caught, detach, lock};

#[async_trait]
pub trait Lister: Send + Sync + 'static {
    async fn list(&self, folder: &RemotePath) -> Result<Vec<FileItem>>;
    fn is_established(&self) -> bool;
}

/// What was in a folder at some point.
#[derive(Debug)]
pub struct Listing {
    /// Different for every answer of a server.
    pub revision: u64,
    pub items: Arc<Vec<FileItem>>,
    asked: Instant,
}

impl Listing {
    /// How long ago it was asked for.
    pub fn age(&self) -> std::time::Duration {
        self.asked.elapsed()
    }
}

/// The listings of one server, shared by everybody who shows them.
pub struct Listings {
    lister: Arc<dyn Lister>,
    state: Mutex<Shared>,
    events: broadcast::Sender<Event>,
    closed: CancellationToken,
}

/// What we did ourselves, for those who show more than one folder.
#[derive(Debug, Clone)]
pub enum Event {
    /// Something in this folder has changed.
    Changed(RemotePath),
    /// This is not what it was, with everything in it.
    Gone(RemotePath),
}

#[derive(Default)]
struct Shared {
    /// The latest of each folder, to show something right away when going back to it.
    known: HashMap<RemotePath, Known>,
    /// By number, as there may be several for a folder.
    running: HashMap<u64, Request>,
    /// Which of them is up to date.
    current: HashMap<RemotePath, u64>,
    /// How often each folder was changed by us.
    changes: HashMap<RemotePath, u64>,
    last: u64,
    is_closed: bool,
}

struct Known {
    listing: Arc<Listing>,
    is_outdated: bool,
}

struct Request {
    folder: RemotePath,
    callers: usize,
    outcome: watch::Receiver<Option<Result<Arc<Listing>>>>,
    cancellation: CancellationToken,
}

struct Caller {
    listings: Arc<Listings>,
    number: u64,
}

impl Drop for Caller {
    fn drop(&mut self) {
        let is_established = self.listings.lister.is_established();
        lock(&self.listings.state).left(self.number, is_established);
    }
}

impl Shared {
    fn left(&mut self, number: u64, is_established: bool) {
        let Some(request) = self.running.get_mut(&number) else { return };
        request.callers -= 1;
        if request.callers > 0 {
            return;
        }
        // While still connecting: nobody wants to be asked for a password after moving on.
        let unwanted: Vec<_> = match is_established {
            false => vec![number],
            true => {
                let is_unwanted = |(other, request): (&u64, &Request)| {
                    (*other != number && request.callers == 0).then_some(*other)
                };
                self.running.iter().filter_map(is_unwanted).collect()
            }
        };
        for number in unwanted {
            self.cancel(number);
        }
    }

    /// Whoever asks from now on does not get to hear of that.
    fn cancel(&mut self, number: u64) {
        if let Some(request) = self.running.get(&number) {
            request.cancellation.cancel();
            if self.current.get(&request.folder) == Some(&number) {
                self.current.remove(&request.folder);
            }
        }
    }
}

impl Listings {
    pub fn new(lister: Arc<dyn Lister>) -> Arc<Self> {
        Arc::new(Self {
            lister,
            state: Mutex::default(),
            events: broadcast::Sender::new(256),
            closed: CancellationToken::new(),
        })
    }

    /// Asks the server. Anybody else already waiting for the same folder shares the answer, unless it
    /// has to be `fresh` because something was just changed.
    ///
    /// If the caller gives up, the listing may still finish on its own, as stopping it would cost a
    /// connection. But only one at a time does, so that going through folders quickly does not leave a
    /// queue behind.
    pub async fn contents(
        self: &Arc<Self>,
        folder: &RemotePath,
        fresh: bool,
    ) -> Result<Arc<Listing>> {
        let (caller, mut outcome) = self.join(folder, fresh)?;
        let answer = match outcome.wait_for(Option::is_some).await {
            Ok(answer) => answer.clone(),
            Err(_) => None,
        };
        drop(caller);
        answer.unwrap_or_else(|| Err(cancelled()))
    }

    /// Counts as one more caller.
    #[allow(clippy::type_complexity)]
    fn join(
        self: &Arc<Self>,
        folder: &RemotePath,
        fresh: bool,
    ) -> Result<(Caller, watch::Receiver<Option<Result<Arc<Listing>>>>)> {
        let mut state = lock(&self.state);
        if state.is_closed {
            return Err(cancelled());
        }
        if !fresh
            && let Some(number) = state.current.get(folder).copied()
            && let Some(request) = state.running.get_mut(&number)
        {
            request.callers += 1;
            return Ok((Caller { listings: self.clone(), number }, request.outcome.clone()));
        }
        state.last += 1;
        let number = state.last;
        let (sender, outcome) = watch::channel(None);
        let cancellation = CancellationToken::new();
        let request = Request {
            folder: folder.clone(),
            callers: 1,
            outcome: outcome.clone(),
            cancellation: cancellation.clone(),
        };
        state.running.insert(number, request);
        // Whatever was asked before is not for anybody else any more.
        state.current.insert(folder.clone(), number);
        drop(state);

        let (listings, folder) = (self.clone(), folder.clone());
        detach(async move {
            let asked = Instant::now();
            // Otherwise nobody could ask for this folder again.
            let work = async { caught(listings.lister.list(&folder)).await? };
            let result = cancellation.run_until_cancelled(work).await;
            let result = match result {
                // Taking back a question looks like a refusal, but nobody has refused anything.
                Some(Err(_)) if cancellation.is_cancelled() => Err(cancelled()),
                Some(items) => items.map(|items| {
                    Arc::new(Listing { revision: number, items: Arc::new(items), asked })
                }),
                None => Err(cancelled()),
            };
            let mut state = lock(&listings.state);
            state.running.remove(&number);
            if state.current.get(&folder) == Some(&number) {
                state.current.remove(&folder);
                if let Ok(listing) = &result {
                    let known = Known { listing: listing.clone(), is_outdated: false };
                    state.known.insert(folder, known);
                }
            }
            drop(state);
            sender.send_replace(Some(result));
        });
        Ok((Caller { listings: self.clone(), number }, outcome))
    }

    /// Good enough to show until the server has answered.
    pub fn known(&self, folder: &RemotePath) -> Option<Arc<Listing>> {
        lock(&self.state).known.get(folder).map(|known| known.listing.clone())
    }

    /// Good enough to go by, because nothing is known to have changed for so long.
    pub fn recent(&self, folder: &RemotePath, age: std::time::Duration) -> Option<Arc<Listing>> {
        let state = lock(&self.state);
        let known = state.known.get(folder)?;
        (!known.is_outdated && known.listing.asked.elapsed() < age).then(|| known.listing.clone())
    }

    /// Something in the folder has changed. What was there can still be shown, but whoever asks from now
    /// on does not get an answer from before. Returns how often that has happened.
    pub fn changed(&self, folder: &RemotePath) -> u64 {
        let mut state = lock(&self.state);
        state.current.remove(folder);
        if let Some(known) = state.known.get_mut(folder) {
            known.is_outdated = true;
        }
        let changes = state.changes.entry(folder.clone()).or_default();
        *changes += 1;
        let changes = *changes;
        drop(state);
        let _ = self.events.send(Event::Changed(folder.clone()));
        changes
    }

    pub fn events(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    /// For those who keep listings themselves, to find out whether somebody else has called
    /// [`changed`](Self::changed).
    pub fn changes(&self, folder: &RemotePath) -> u64 {
        lock(&self.state).changes.get(folder).copied().unwrap_or(0)
    }

    /// Forgets what was in a folder that is no longer there.
    pub fn gone(&self, path: &RemotePath) {
        let mut state = lock(&self.state);
        state.known.retain(|folder, _| !folder.is_inside(path));
        state.current.retain(|folder, _| !folder.is_inside(path));
        drop(state);
        let _ = self.events.send(Event::Gone(path.clone()));
    }

    /// Waits until this is closed.
    pub async fn closed(&self) {
        self.closed.cancelled().await;
    }

    /// Ends what is going on, now and from now on.
    pub fn close(&self) {
        self.closed.cancel();
        let mut state = lock(&self.state);
        state.is_closed = true;
        state.current.clear();
        for request in state.running.values() {
            request.cancellation.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
        time::Duration,
    };

    use starport_core::{EntryKind, ErrorKind};
    use tokio::sync::Semaphore;

    use super::*;

    /// Answers one request per permit. Every answer is a file named after its number.
    struct Stub {
        permits: Semaphore,
        asked: AtomicUsize,
        dropped: AtomicUsize,
        is_established: AtomicBool,
        is_broken: AtomicBool,
    }

    struct Asking<'a>(&'a Stub, bool);

    impl Drop for Asking<'_> {
        fn drop(&mut self) {
            if !self.1 {
                self.0.dropped.fetch_add(1, SeqCst);
            }
        }
    }

    #[async_trait]
    impl Lister for Stub {
        async fn list(&self, _: &RemotePath) -> Result<Vec<FileItem>> {
            let number = self.asked.fetch_add(1, SeqCst) + 1;
            assert!(!self.is_broken.load(SeqCst), "broken");
            let mut asking = Asking(self, false);
            self.permits.acquire().await.unwrap().forget();
            asking.1 = true;
            Ok(vec![FileItem {
                raw_name: Vec::new(),
                name: number.to_string(),
                kind: EntryKind::File,
                size: None,
                modified: None,
                mode: None,
            }])
        }

        fn is_established(&self) -> bool {
            self.is_established.load(SeqCst)
        }
    }

    fn setup(is_established: bool) -> (Arc<Stub>, Arc<Listings>) {
        let stub = Arc::new(Stub {
            permits: Semaphore::new(0),
            asked: AtomicUsize::new(0),
            dropped: AtomicUsize::new(0),
            is_established: AtomicBool::new(is_established),
            is_broken: AtomicBool::new(false),
        });
        (stub.clone(), Listings::new(stub))
    }

    type Asked = tokio::task::JoinHandle<Result<Arc<Listing>>>;

    async fn ask(listings: &Arc<Listings>, stub: &Stub, folder: &str, fresh: bool) -> Asked {
        let before = stub.asked.load(SeqCst);
        let callers = || lock(&listings.state).running.values().map(|r| r.callers).sum::<usize>();
        let waiting = callers();
        let (own, folder) = (listings.clone(), RemotePath::from(folder));
        let task = tokio::spawn(async move { own.contents(&folder, fresh).await });
        until(|| callers() > waiting && (!fresh || stub.asked.load(SeqCst) > before)).await;
        task
    }

    async fn until(is_true: impl Fn() -> bool) {
        for _ in 0..400 {
            if is_true() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("that never happened");
    }

    async fn give_up(task: Asked) {
        task.abort();
        let _ = task.await;
    }

    fn name(listing: &Listing) -> &str {
        &listing.items[0].name
    }

    #[tokio::test]
    async fn waiting_for_the_same_folder_shares_the_answer() {
        let (stub, listings) = setup(true);
        let first = ask(&listings, &stub, "/a", false).await;
        let second = ask(&listings, &stub, "/a", false).await;
        give_up(first).await;
        stub.permits.add_permits(1);
        let answer = second.await.unwrap().unwrap();
        assert_eq!((name(&answer), stub.asked.load(SeqCst)), ("1", 1));
        assert!(Arc::ptr_eq(&listings.known(&"/a".into()).unwrap(), &answer));
        assert!(listings.recent(&"/a".into(), Duration::from_secs(60)).is_some());
        assert!(listings.recent(&"/a".into(), Duration::ZERO).is_none());
    }

    #[tokio::test]
    async fn a_fresh_answer_is_never_replaced_by_an_older_one() {
        let (stub, listings) = setup(true);
        let old = ask(&listings, &stub, "/a", true).await;
        let new = ask(&listings, &stub, "/a", true).await;
        // They are answered in order, so the old one is there first.
        stub.permits.add_permits(1);
        assert_eq!(name(&old.await.unwrap().unwrap()), "1", "whoever waits still gets it");
        assert!(listings.known(&"/a".into()).is_none());
        stub.permits.add_permits(1);
        new.await.unwrap().unwrap();
        assert_eq!(name(&listings.known(&"/a".into()).unwrap()), "2");
    }

    #[tokio::test]
    async fn changes_outdate_what_is_on_its_way() {
        let (stub, listings) = setup(true);
        let folder = RemotePath::from("/a");
        let first = ask(&listings, &stub, "/a", true).await;
        stub.permits.add_permits(1);
        first.await.unwrap().unwrap();
        let early = ask(&listings, &stub, "/a", true).await;
        assert_eq!(listings.changed(&folder), 1);
        assert_eq!(listings.changes(&folder), 1);
        assert_eq!(name(&listings.known(&folder).unwrap()), "1", "better than nothing");
        assert!(listings.recent(&folder, Duration::from_secs(60)).is_none());
        let late = ask(&listings, &stub, "/a", false).await;
        until(|| stub.asked.load(SeqCst) == 3).await;
        stub.permits.add_permits(2);
        early.await.unwrap().unwrap();
        assert_eq!(name(&late.await.unwrap().unwrap()), "3");
        assert_eq!(name(&listings.known(&folder).unwrap()), "3");

        let inside = ask(&listings, &stub, "/a/b", true).await;
        listings.gone(&folder);
        stub.permits.add_permits(1);
        inside.await.unwrap().unwrap();
        assert!(listings.known(&folder).is_none() && listings.known(&"/a/b".into()).is_none());
    }

    #[tokio::test]
    async fn moving_on_leaves_only_one_behind() {
        let (stub, listings) = setup(true);
        for folder in ["/a", "/b", "/c"] {
            give_up(ask(&listings, &stub, folder, true).await).await;
        }
        until(|| stub.dropped.load(SeqCst) == 2).await;
        stub.permits.add_permits(3);
        until(|| listings.known(&"/c".into()).is_some()).await;
        assert!(listings.known(&"/a".into()).is_none());
    }

    #[tokio::test]
    async fn moving_on_while_connecting_takes_everything_back() {
        let (stub, listings) = setup(false);
        give_up(ask(&listings, &stub, "/a", true).await).await;
        until(|| stub.dropped.load(SeqCst) == 1).await;
        // This must not end up with the one that was just stopped.
        let again = ask(&listings, &stub, "/a", false).await;
        stub.permits.add_permits(1);
        assert_eq!(name(&again.await.unwrap().unwrap()), "2");
    }

    #[tokio::test]
    async fn a_bug_does_not_make_a_folder_inaccessible() {
        let (stub, listings) = setup(true);
        let folder = RemotePath::from("/a");
        stub.is_broken.store(true, SeqCst);
        let error = listings.contents(&folder, false).await.unwrap_err();
        assert_eq!((error.kind, &*error.message), (ErrorKind::Server, "internal error: broken"));
        stub.is_broken.store(false, SeqCst);
        stub.permits.add_permits(1);
        assert_eq!(name(&listings.contents(&folder, false).await.unwrap()), "2");
    }

    #[tokio::test]
    async fn closing_ends_everything() {
        let (stub, listings) = setup(true);
        let waiting = ask(&listings, &stub, "/a", true).await;
        listings.close();
        assert_eq!(waiting.await.unwrap().unwrap_err().kind, ErrorKind::Cancelled);
        let late = listings.contents(&"/a".into(), false).await;
        assert_eq!(late.unwrap_err().kind, ErrorKind::Cancelled);
    }
}
