//! Looking for files by name, in a folder and everything below it.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
    time::Duration,
};

use starport_core::{Entry, ErrorKind, RemotePath, Result, Visit, walk};
use tokio::{sync::watch, time::MissedTickBehavior};
use tokio_util::sync::CancellationToken;
use unicode_normalization::{UnicodeNormalization, char::canonical_combining_class};

use crate::{
    Client, FileItem, cancelled, caught, detach,
    listings::{Event, Listings},
    lock,
};

/// Nobody reads through more than this, and the user can always enter more of the name.
const LIMIT: usize = 5000;
/// Whoever is still typing does not want to know yet.
const PATIENCE: Duration = Duration::from_millis(250);
/// How often there is something new to show. Each time, apps look at everything again.
const PACE: Duration = Duration::from_millis(250);
/// How long to wait for answers that nobody needs any more, as not doing so costs a connection.
const GRACE: Duration = Duration::from_secs(10);

/// Something that was found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub path: RemotePath,
    pub item: FileItem,
    /// Which folder it is in, as text, beginning with the name of the one that was searched.
    pub location: String,
}

/// See [`Hit::location`].
fn location(folder: &RemotePath, searched: &RemotePath) -> String {
    let above = match searched.file_name() {
        Some(_) => searched.parent().as_bytes().len(),
        None => 0,
    };
    let below = folder.as_bytes().get(above..).unwrap_or_default();
    let below = if above > 0 { below.strip_prefix(b"/").unwrap_or(below) } else { below };
    String::from_utf8_lossy(below).into_owned()
}

/// What a search has come up with so far.
#[derive(Debug, Clone, Default)]
pub struct SearchState {
    /// Goes up with each change.
    pub revision: u64,
    pub hits: Arc<Vec<Hit>>,
    /// How many folders the server did not let us look into.
    pub missed: usize,
    /// Whether that was for lack of permission, at least for some. Sudo mode may help then.
    pub was_denied: bool,
    pub is_running: bool,
    /// There is more than anybody wants to see, so it gave up.
    pub is_partial: bool,
    /// Why it ended early.
    pub error: Option<starport_core::Error>,
}

/// Starts by itself, and ends when it is dropped. What was found is kept up to date after that.
pub struct Search {
    shared: Arc<Shared>,
}

struct Shared {
    folder: RemotePath,
    text: Folded,
    shows_hidden: bool,
    inner: Mutex<Inner>,
    state: watch::Sender<SearchState>,
}

#[derive(Default)]
struct Inner {
    /// By the folder they are in. Without empty ones.
    found: BTreeMap<RemotePath, Vec<FileItem>>,
    /// Along with whether that was for lack of permission.
    missed: BTreeMap<RemotePath, bool>,
    is_running: bool,
    is_partial: bool,
    error: Option<starport_core::Error>,
    has_news: bool,
    /// Ends whatever is going on for this.
    stop: CancellationToken,
    /// Only ends looking into folders.
    walk: CancellationToken,
}

/// Text in the form that is compared: neither case nor accents make a difference.
#[derive(PartialEq)]
struct Folded(String);

impl Folded {
    fn new(text: &str) -> Self {
        // Those above and below letters. In many languages other marks are more than decoration.
        let is_accent = |c: &char| (200..=240).contains(&canonical_combining_class(*c));
        let lower = text.chars().flat_map(char::to_lowercase);
        Self(lower.nfd().filter(|c| !is_accent(c)).collect())
    }

    fn is_in(&self, name: &str) -> bool {
        Self::new(name).0.contains(&self.0)
    }
}

impl Inner {
    /// Takes over what is in a folder now, instead of what was there before.
    fn put(&mut self, folder: RemotePath, items: Vec<FileItem>) {
        let old = match items.is_empty() {
            true => self.found.remove(&folder),
            false => self.found.insert(folder.clone(), items.clone()),
        };
        self.has_news |= old.unwrap_or_default() != items;
        self.has_news |= self.missed.remove(&folder).is_some();
    }

    fn count(&self) -> usize {
        self.found.values().map(Vec::len).sum()
    }
}

impl Shared {
    fn wants(&self, item: &FileItem) -> bool {
        (self.shows_hidden || !item.is_hidden()) && self.text.is_in(&item.name)
    }

    fn publish(&self, inner: &mut Inner) {
        inner.has_news = false;
        let hits = inner.found.iter().flat_map(|(folder, items)| {
            let location = location(folder, &self.folder);
            items.iter().map(move |item| Hit {
                path: folder.join(&item.raw_name),
                item: item.clone(),
                location: location.clone(),
            })
        });
        let hits = Arc::new(hits.collect());
        self.state.send_modify(|state| {
            *state = SearchState {
                revision: state.revision + 1,
                hits,
                missed: inner.missed.len(),
                was_denied: inner.missed.values().any(|was_denied| *was_denied),
                is_running: inner.is_running,
                is_partial: inner.is_partial,
                error: inner.error.clone(),
            }
        });
    }

    fn visited(&self, visit: Visit, stop: &CancellationToken) {
        let mut inner = lock(&self.inner);
        // Nobody wants to know any more.
        if stop.is_cancelled() {
            return;
        }
        match visit {
            Visit::Listed(folder, entries) => {
                let items = entries.into_iter().map(FileItem::from);
                inner.put(folder, items.filter(|item| self.wants(item)).collect());
                if inner.count() >= LIMIT {
                    inner.is_partial = true;
                    stop.cancel();
                }
            }
            // It was deleted in the meantime.
            Visit::Missed(folder, error) if error.kind == ErrorKind::NotFound => {
                inner.put(folder, Vec::new());
            }
            // Whoever searches gets there another way, or not at all.
            Visit::Unseen(_) => {}
            Visit::Missed(folder, error) => {
                inner.missed.insert(folder, error.kind == ErrorKind::PermissionDenied);
                inner.has_news = true;
            }
        }
    }

    /// Looks into `folders` until `stop`, which belongs to this alone.
    async fn run(&self, client: &Client, folders: Vec<RemotePath>, stop: &CancellationToken) {
        if stop.run_until_cancelled(tokio::time::sleep(PATIENCE)).await.is_none() {
            return;
        }
        let enters = |entry: &Entry| self.shows_hidden || !entry.name.starts_with(b".");
        let look = async {
            let visit = |visit| self.visited(visit, stop);
            client.note(walk(client.session(), folders, enters, stop, visit).await)
        };
        let overdue = async {
            stop.cancelled().await;
            tokio::time::sleep(GRACE).await;
        };
        let work = async {
            tokio::select! {
                result = caught(look) => result.and_then(|result| result),
                () = overdue => Err(cancelled()),
                () = client.closed() => Err(cancelled()),
            }
        };
        let mut pace = tokio::time::interval(PACE);
        pace.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut work = std::pin::pin!(work);
        let result = loop {
            tokio::select! {
                result = &mut work => break result,
                _ = pace.tick() => {
                    let mut inner = lock(&self.inner);
                    if inner.has_news && !stop.is_cancelled() {
                        self.publish(&mut inner);
                    }
                }
            }
        };
        let mut inner = lock(&self.inner);
        // If it was stopped, that was said already, and another one may be running by now. Except if there
        // was enough, which is no failure.
        if !stop.is_cancelled() || (inner.is_running && inner.is_partial) {
            inner.is_running = false;
            inner.error = result.err().filter(|_| !inner.is_partial);
            self.publish(&mut inner);
        }
    }

    /// Looks again where something has changed.
    async fn follow(
        &self,
        listings: &Arc<Listings>,
        mut events: tokio::sync::broadcast::Receiver<Event>,
    ) {
        use tokio::sync::broadcast::error::{RecvError, TryRecvError};
        loop {
            let mut event = match events.recv().await {
                Ok(event) => Some(event),
                Err(RecvError::Lagged(_)) => None,
                Err(RecvError::Closed) => return,
            };
            let mut folders = BTreeSet::new();
            // Often there are several at once, for the same folder.
            loop {
                match event {
                    Some(Event::Changed(folder)) if folder.is_inside(&self.folder) => {
                        folders.insert(folder);
                    }
                    Some(Event::Gone(path)) => {
                        let inner = lock(&self.inner);
                        folders.extend(inner.found.keys().filter(|f| f.is_inside(&path)).cloned());
                    }
                    _ => {}
                }
                event = match events.try_recv() {
                    Ok(event) => Some(event),
                    Err(TryRecvError::Lagged(_)) => None,
                    Err(_) => break,
                };
            }
            for folder in folders {
                if !self.reaches(&folder) {
                    continue;
                }
                let items = match listings.contents(&folder, false).await {
                    Ok(listing) => {
                        listing.items.iter().filter(|item| self.wants(item)).cloned().collect()
                    }
                    Err(error) if error.kind == ErrorKind::NotFound => Vec::new(),
                    Err(_) => continue,
                };
                let mut inner = lock(&self.inner);
                inner.put(folder, items);
                if inner.has_news {
                    self.publish(&mut inner);
                }
            }
        }
    }

    /// Whether what is in `folder` belongs to what is looked for, which is not so in hidden folders.
    fn reaches(&self, folder: &RemotePath) -> bool {
        self.shows_hidden
            || folder.ancestry().iter().all(|step| {
                self.folder.is_inside(step)
                    || !step.file_name().is_some_and(|name| name.starts_with(b"."))
            })
    }
}

impl Search {
    /// Everything in `folder` and below it that has `text` in its name. What is known already is there
    /// right away. That includes what `previous` has found, if this is for more of the same name.
    pub(crate) fn new(
        client: &Arc<Client>,
        folder: RemotePath,
        text: &str,
        shows_hidden: bool,
        previous: Option<&Self>,
    ) -> Self {
        let shared = Arc::new(Shared {
            folder: folder.clone(),
            text: Folded::new(text),
            shows_hidden,
            inner: Mutex::default(),
            state: watch::Sender::default(),
        });
        let mut inner = Inner { is_running: true, ..Default::default() };
        let previous = previous.map(|search| &*search.shared).filter(|old| {
            old.folder == folder
                && old.shows_hidden == shows_hidden
                && shared.text.0.contains(&old.text.0)
        });
        if let Some(old) = previous {
            let old = lock(&old.inner);
            for (folder, items) in &old.found {
                let items = items.iter().filter(|item| shared.wants(item)).cloned().collect();
                inner.put(folder.clone(), items);
            }
            // Then it has been everywhere, and there cannot be anything else.
            if !old.is_running && !old.is_partial && old.error.is_none() {
                inner.is_running = false;
                inner.missed = old.missed.clone();
            }
        }
        if let Some(known) = client.known(&folder).filter(|_| previous.is_none()) {
            let items = known.items.iter().filter(|item| shared.wants(item)).cloned().collect();
            inner.put(folder.clone(), items);
        }
        shared.publish(&mut inner);
        let is_running = inner.is_running;
        *lock(&shared.inner) = inner;
        let search = Self { shared };
        search.start(client, is_running.then(|| vec![folder]));
        search
    }

    /// Follows what changes, and looks into `folders` if there are any.
    fn start(&self, client: &Arc<Client>, folders: Option<Vec<RemotePath>>) {
        let (stop, walk) = {
            let mut inner = lock(&self.shared.inner);
            inner.walk = inner.stop.child_token();
            (inner.stop.clone(), inner.walk.clone())
        };
        if let Some(folders) = folders {
            let (shared, client) = (self.shared.clone(), client.clone());
            detach(async move { shared.run(&client, folders, &walk).await });
        }
        let (shared, client) = (self.shared.clone(), client.clone());
        let events = client.listings().events();
        detach(async move {
            tokio::select! {
                () = stop.cancelled() => {}
                () = client.closed() => {}
                () = shared.follow(client.listings(), events) => {}
            }
        });
    }

    /// Goes on with another connection to the same server, such as one in sudo mode. If this was done, only
    /// what the server did not let us look into is left.
    pub fn go_on(&self, client: &Arc<Client>) {
        let folders = {
            let mut inner = lock(&self.shared.inner);
            inner.stop.cancel();
            inner.stop = CancellationToken::new();
            let was_done = !inner.is_running && inner.error.is_none();
            let missed = std::mem::take(&mut inner.missed);
            let folders = match was_done {
                true => missed.into_keys().collect(),
                false => vec![self.shared.folder.clone()],
            };
            inner.is_running = !folders.is_empty() && !inner.is_partial;
            inner.error = None;
            self.shared.publish(&mut inner);
            inner.is_running.then_some(folders)
        };
        self.start(client, folders);
    }

    pub fn state(&self) -> SearchState {
        self.shared.state.borrow().clone()
    }

    /// The state once it is not the one with this `revision` any more. Waits for as long as it takes.
    pub fn changed(&self, revision: u64) -> impl Future<Output = Result<SearchState>> + use<> {
        let mut state = self.shared.state.subscribe();
        async move {
            let state = state.wait_for(|state| state.revision != revision).await;
            state.map(|state| state.clone()).map_err(|_| cancelled())
        }
    }

    /// Ends the search, but keeps what was found.
    pub fn stop(&self) {
        let mut inner = lock(&self.shared.inner);
        if inner.is_running {
            inner.walk.cancel();
            inner.is_running = false;
            inner.error = Some(cancelled());
            self.shared.publish(&mut inner);
        }
    }

    /// Nobody is interested any more. The same as dropping it, for languages where that may take a while.
    pub fn end(&self) {
        lock(&self.shared.inner).stop.cancel();
    }
}

impl Drop for Search {
    fn drop(&mut self) {
        self.end();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neither_case_nor_accents_matter() {
        for (text, name) in [
            ("read", "README.md"),
            ("cafe", "Caf\u{e9}"),
            ("CAF\u{c9}", "cafe\u{301}.txt"),
            ("\u{43c}\u{438}\u{440}", "\u{41c}\u{418}\u{420}"),
            (".TAR", "a.tar.gz"),
        ] {
            assert!(Folded::new(text).is_in(name), "{text} in {name}");
        }
        assert!(!Folded::new("readme2").is_in("README"));
    }

    #[test]
    fn locations_begin_with_the_folder() {
        for (folder, searched, expected) in [
            ("/srv/www/a/b", "/srv/www", "www/a/b"),
            ("/srv/www", "/srv/www", "www"),
            ("/srv/a", "/srv", "srv/a"),
            ("/etc/ssh", "/", "/etc/ssh"),
            ("/", "/", "/"),
        ] {
            assert_eq!(location(&folder.into(), &searched.into()), expected);
        }
    }
}
