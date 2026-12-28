//! Looking into every folder below others, without doing anything to what is there.

use std::{
    collections::{HashSet, VecDeque},
    sync::Arc,
};

use futures_util::{StreamExt, stream::FuturesUnordered};
use tokio_util::sync::CancellationToken;

use super::{
    bulk::BULK_DIR_LIST_CONCURRENCY,
    find::{LOOKALIKES, look_of},
    names::identity,
    stops_everything,
};
use crate::{
    BulkRemote, Entry, EntryKind, Error, ErrorKind, RemotePath, Result, Session, transfer::retry,
};

/// Browsing uses the same connections if there is no bulk worker, and only waits for one listing.
const DIR_CONCURRENCY: usize = 2;

/// What came of looking into one folder.
pub enum Visit {
    Listed(RemotePath, Vec<Entry>),
    /// Others are still looked into.
    Missed(RemotePath, Error),
    /// There may be more in this folder than was said, as nobody went to look: it is a link after all, or
    /// seems to lead in circles.
    Unseen(RemotePath),
}

/// Lists `folders` and all folders below them that `enters` agrees to, those closest first. Links are not
/// followed, except for `folders` themselves.
///
/// Triggering `stop` ends this once the server has answered what it was asked already. Dropping it instead
/// costs the connections it is using.
pub async fn walk(
    session: &Session,
    folders: Vec<RemotePath>,
    enters: impl Fn(&Entry) -> bool + Sync,
    stop: &CancellationToken,
    mut visit: impl FnMut(Visit) + Send,
) -> Result<()> {
    for folder in &folders {
        // If anything else is wrong, listing it says so.
        if let Err(error) = session.enter(folder).await
            && error.kind == ErrorKind::Cancelled
        {
            return Err(error);
        }
    }
    // Without one, it is slower. If that is because there is no connection, listing says so. And one that
    // takes up everything the server allows would keep the user from browsing.
    let bulk = match session.open_bulk().await.unwrap_or_default() {
        Some(bulk) if !bulk.is_crowded().await => Some(bulk),
        _ => None,
    };
    let bulk = bulk.as_deref();
    let concurrency = if bulk.is_some() { BULK_DIR_LIST_CONCURRENCY } else { DIR_CONCURRENCY };
    let is_object_storage = match bulk {
        Some(bulk) => folders.iter().any(|folder| bulk.is_object_storage(folder)),
        None => retry(session, || session.is_object_storage()).await?,
    };
    let hides_links = bulk.map_or(!is_object_storage, BulkRemote::hides_links);

    let enters = &enters;
    // The last one is what the folders that it is in look like, or nothing if it was asked for.
    let look_into = |dir: RemotePath, above: Option<Arc<[u64]>>| async move {
        let listed = async {
            if above.is_some()
                && hides_links
                && let Some(bulk) = bulk
                && retry(session, || bulk.stat(&dir)).await?.kind == EntryKind::Symlink
            {
                return Ok(None);
            }
            let mut entries = match bulk {
                Some(bulk) => retry(session, || list(bulk, &dir)).await?,
                None => session.list(&dir).await?,
            };
            let mut seen = HashSet::new();
            entries.retain(|entry| seen.insert(identity(entry, is_object_storage)));
            Ok(Some(entries))
        };
        let entries = match listed.await {
            Ok(entries) => entries,
            Err(error) => return (dir, above, Err(error)),
        };
        let is_unseen = |entries: &Vec<Entry>| above.is_some() && is_made_up(&dir, entries);
        let Some(entries) = entries.filter(|entries| !is_unseen(entries)) else {
            return (dir, above, Ok((None, false)));
        };
        let above = above.unwrap_or_default();
        if !hides_links {
            return (dir, Some(above), Ok((Some(entries), true)));
        }
        let looks = entries.iter().map(look_of).fold(0u64, u64::wrapping_add);
        let goes_on = above.iter().filter(|other| **other == looks).count() < LOOKALIKES;
        let above = above.iter().copied().chain([looks]).collect();
        (dir, Some(above), Ok((Some(entries), goes_on)))
    };

    let mut pending: VecDeque<_> = folders.into_iter().map(|folder| (folder, None)).collect();
    let mut active = FuturesUnordered::new();
    loop {
        while active.len() < concurrency
            && !stop.is_cancelled()
            && let Some((dir, above)) = pending.pop_front()
        {
            active.push(look_into(dir, above));
        }
        let Some((dir, above, result)) = active.next().await else { return Ok(()) };
        match result {
            Ok((None, _)) => {
                visit(Visit::Listed(dir.clone(), Vec::new()));
                visit(Visit::Unseen(dir));
            }
            Ok((Some(entries), goes_on)) => {
                let inner = entries
                    .iter()
                    .filter(|entry| entry.metadata.kind == EntryKind::Directory && enters(entry));
                let inner: Vec<_> = inner.map(|entry| dir.join(&entry.name)).collect();
                visit(Visit::Listed(dir, entries));
                match goes_on {
                    true => pending.extend(inner.into_iter().map(|dir| (dir, above.clone()))),
                    false => inner.into_iter().for_each(|dir| visit(Visit::Unseen(dir))),
                }
            }
            Err(error) if stops_everything(&error) => return Err(error),
            Err(error) => visit(Visit::Missed(dir, error)),
        }
    }
}

async fn list(bulk: &dyn BulkRemote, dir: &RemotePath) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    bulk.list_stream(dir, &mut |batch| entries.extend(batch)).await?;
    Ok(entries)
}

/// Linux describes itself in these, with several folders for each process, none of which is a file that
/// anybody has put there. Most belong to others, so there would always be something that was denied.
fn is_made_up(dir: &RemotePath, entries: &[Entry]) -> bool {
    let has = |names: &[&str]| {
        names.iter().all(|name| entries.iter().any(|entry| entry.name == name.as_bytes()))
    };
    match dir.as_bytes() {
        b"/proc" => has(&["self", "meminfo"]),
        b"/sys" => has(&["devices", "kernel"]),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::Fake;

    fn session(files: &[&str]) -> Session {
        let fake = Fake::new(|_, _| Ok(()));
        {
            let mut state = fake.state.lock().unwrap();
            for file in files {
                state.put(file, "", 60);
                let ancestry = RemotePath::from(*file).parent().ancestry();
                state.folders.extend(ancestry.iter().map(ToString::to_string));
            }
        }
        Session::new(fake, 2)
    }

    async fn listed(session: &Session, folders: &[&str], stop_at: Option<&str>) -> Vec<String> {
        let folders = folders.iter().map(|folder| RemotePath::from(*folder)).collect();
        let stop = CancellationToken::new();
        let (mut listed, mut unseen) = (Vec::new(), Vec::new());
        let enters = |entry: &Entry| !entry.name.starts_with(b".");
        let visit = |visit| {
            let folder = match visit {
                Visit::Listed(folder, _) => folder,
                Visit::Unseen(folder) => return unseen.push(folder.to_string()),
                Visit::Missed(..) => panic!("missed something"),
            };
            if stop_at.is_some_and(|name| folder == name.into()) {
                stop.cancel();
            }
            listed.push(folder.to_string());
        };
        walk(session, folders, enters, &stop, visit).await.unwrap();
        // Linux made that one up.
        assert!(unseen.iter().all(|folder| folder == "/proc"), "{unseen:?}");
        assert_eq!(unseen.len(), usize::from(listed.contains(&"/a/x/deep".into())));
        listed
    }

    #[tokio::test]
    async fn goes_everywhere_but_where_it_should_not() {
        let files = ["/a/x/deep/1", "/b/2", "/.c/3", "/proc/self/4", "/proc/meminfo", "/sys/5/6"];
        let session = session(&files);
        // What is close comes first. `/sys` is one that somebody has made.
        let all = ["/", "/a", "/b", "/proc", "/sys", "/a/x", "/sys/5", "/a/x/deep"];
        assert_eq!(listed(&session, &["/"], None).await, all);
        assert_eq!(listed(&session, &["/proc", "/.c"], None).await, ["/proc", "/.c", "/proc/self"]);
        assert_eq!(listed(&session, &["/"], Some("/")).await, ["/"]);
    }
}
