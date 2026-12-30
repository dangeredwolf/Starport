//! Lets a system replicate a server: iOS, for one, shows servers in its Files app that way, and lets
//! every app open and save what is on them.
//!
//! Such systems know files by an identity that outlives renames, want to hear what has changed since
//! they last asked, and send changes made on their side at some later time. Servers know none of
//! that. They have paths, and say what is there right now. A [`Mirror`] stands in between. It
//! remembers what it has seen of a server, and works out the rest from the difference.
//!
//! Two rules hold here:
//!
//! 1. **No work is lost.** What was changed on both sides is kept twice, see [`Mirror::update`].
//! 2. **Nothing is deleted that nobody has seen**, see [`Mirror::remove`].

mod claims;
mod store;

use std::{
    collections::HashMap,
    path::Path,
    sync::Mutex,
    time::{Duration, Instant},
};

use futures_util::{StreamExt, stream};
use starport_core::{
    Entry, EntryKind, Error, ErrorKind, Expect, Fingerprint, Metadata, RemotePath, Result, Session,
    Tally, download_file, is_temporary_name, remove_entry, upload_copy, upload_file,
};
use starport_text::text;

use claims::{Claim, Claims, Held, Listing};
pub use store::{Changes, Item, ItemId, Page, ROOT};
use store::{Seen, Store};

/// Links that are looked up at the same time.
const LINKS: usize = 4;

pub struct Mirror {
    store: Mutex<Store>,
    /// Where the root is. A relative path starts at the home folder.
    start: RemotePath,
    /// What everybody is up to. When both are needed, this is locked before the store.
    claims: Claims,
    refreshed: Mutex<HashMap<ItemId, Instant>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Updated {
    pub item: Item,
    /// The server had something else by then, and still has. What was to replace it is next to it,
    /// under this name.
    pub kept_as: Option<Vec<u8>>,
}

impl Mirror {
    /// Continues with what is in `file`, unless that is about another server. `origin` tells them
    /// apart. An empty `start` stands for the home folder.
    pub fn open(file: &Path, origin: &str, start: &str) -> Result<Self> {
        Ok(Self {
            store: Mutex::new(Store::open(file, &format!("{origin}\n{start}"))?),
            start: RemotePath::new(start),
            claims: Claims::default(),
            refreshed: Mutex::default(),
        })
    }

    fn store(&self) -> std::sync::MutexGuard<'_, Store> {
        self.store.lock().unwrap()
    }

    /// See [`Claims::claim`].
    async fn claim(&self, wanted: impl Fn(&Store) -> Result<Claim>) -> Result<Held<'_>> {
        self.claims.claim(|| wanted(&self.store())).await
    }

    /// To put something into a folder.
    async fn claim_name(&self, folder: ItemId, name: &[u8]) -> Result<Held<'_>> {
        self.claim(|store| {
            Ok(Claim {
                paths: store.way_to(folder)?,
                names: vec![(folder, name.to_vec())],
                ..Claim::default()
            })
        })
        .await
    }

    pub fn item(&self, id: ItemId) -> Result<Item> {
        self.store().item(id)
    }

    /// Everything in a folder, or `None` if it was never listed.
    pub fn children(&self, folder: ItemId) -> Result<Option<Vec<Item>>> {
        let store = self.store();
        Ok(if store.is_listed(folder)? { Some(store.children(folder)?) } else { None })
    }

    /// A page of items in a folder, ordered by ID, or `None` if it was never listed.
    pub fn children_page(
        &self,
        folder: ItemId,
        after: Option<ItemId>,
        limit: usize,
    ) -> Result<Option<Page>> {
        let store = self.store();
        Ok(if store.is_listed(folder)? {
            Some(store.children_page(folder, after, limit)?)
        } else {
            None
        })
    }

    /// A page of everything there is, ordered by ID.
    pub fn all_page(&self, after: Option<ItemId>, limit: usize) -> Result<Page> {
        self.store().all_page(after, limit)
    }

    /// Stands for the current state, to ask for [`changes`](Self::changes) later.
    pub fn anchor(&self) -> Result<i64> {
        self.store().anchor()
    }

    /// `None` if that was too long ago to tell.
    pub fn changes(&self, since: i64) -> Result<Option<Changes>> {
        self.store().changes(since)
    }

    /// Where something is on the server. Only the first time does this take a connection.
    pub async fn path(&self, session: &Session, id: ItemId) -> Result<RemotePath> {
        let known = self.store().root()?;
        let root = match known {
            Some(root) => root,
            None => {
                let root = match self.start.as_bytes() {
                    [b'/', ..] => self.start.clone(),
                    b"." => session.home().await?,
                    folder => session.home().await?.join(folder),
                };
                self.store().set_root(&root)?;
                root
            }
        };
        let names = self.store().names(id)?;
        Ok(names.iter().fold(root, |path, name| path.join(name)))
    }

    /// Lists a folder. Returns whether anything in it is different from what was known.
    pub async fn refresh(&self, session: &Session, folder: ItemId) -> Result<bool> {
        let listing = self
            .claim(|store| {
                Ok(Claim {
                    paths: store.way_to(folder)?,
                    lists: Some(Listing::of(folder)),
                    ..Claim::default()
                })
            })
            .await?;
        let path = self.path(session, folder).await?;
        let entries = match session.list(&path).await {
            Err(error) if error.kind == ErrorKind::NotFound && folder != ROOT => {
                self.store().forget(folder)?;
                return Err(error);
            }
            entries => entries?,
        };
        let seen = self.look_closer(session, &path, entries).await?;
        listing.with_uncertain(|uncertain| {
            // Otherwise there is more to see, so it stays due.
            if uncertain.is_empty() {
                self.refreshed.lock().unwrap().insert(folder, Instant::now());
            }
            self.store().record(folder, seen, uncertain)
        })
    }

    /// Lists again what was listed before, but not within the time given, the oldest first. Returns
    /// whether anything is different. Folders that cannot be listed are left for another time.
    pub async fn refresh_known(
        &self,
        session: &Session,
        unless_within: Duration,
        limit: usize,
    ) -> Result<bool> {
        let mut folders = self.store().listed()?;
        {
            let refreshed = self.refreshed.lock().unwrap();
            folders.retain(|id| refreshed.get(id).is_none_or(|at| at.elapsed() >= unless_within));
            // Never-refreshed and least-recently-refreshed folders go first so none are starved.
            folders.sort_by_key(|id| refreshed.get(id).copied());
        }
        folders.truncate(limit);
        let mut changed = false;
        for folder in folders {
            match self.refresh(session, folder).await {
                Ok(different) => changed |= different,
                // Gone, which is news as well.
                Err(error) if error.kind == ErrorKind::NotFound => changed = true,
                Err(error) => {
                    // A locked vault may have no saved password. That affects
                    // only this subtree, even if opening it asked for credentials.
                    let affects_only_folder = match error.kind {
                        ErrorKind::PermissionDenied => true,
                        ErrorKind::AuthenticationFailed | ErrorKind::Cancelled => {
                            session.is_locked(&self.path(session, folder).await?)
                        }
                        ErrorKind::Untrusted | ErrorKind::LocalIo => false,
                        _ => folder != ROOT && !error.is_transient(),
                    };
                    if !affects_only_folder {
                        return Err(error);
                    }
                    self.refreshed.lock().unwrap().insert(folder, Instant::now());
                }
            }
        }
        Ok(changed)
    }

    /// Leaves out what is of no use to anybody else, and finds out where links lead.
    async fn look_closer(
        &self,
        session: &Session,
        folder: &RemotePath,
        entries: Vec<Entry>,
    ) -> Result<Vec<Seen>> {
        let entries = entries.into_iter().filter(|entry| !is_temporary_name(&entry.name));
        stream::iter(entries)
            .map(|Entry { name, metadata }| async move {
                match metadata.kind {
                    EntryKind::File | EntryKind::Directory => {
                        Ok(Some(Seen { name, metadata, is_link: false }))
                    }
                    EntryKind::Other => Ok(None),
                    EntryKind::Symlink => {
                        let path = folder.join(&name);
                        match target(session, &path).await {
                            Ok(target) => {
                                Ok(target.map(|metadata| Seen { name, metadata, is_link: true }))
                            }
                            Err(error) if error.is_transient() => Err(error),
                            // It leads nowhere, or to where we may not go.
                            Err(_) => Ok(None),
                        }
                    }
                }
            })
            .buffered(LINKS)
            .filter_map(|result| async { result.transpose() })
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect()
    }

    /// Passes on a failure, and takes note if it means that `id` is no more. Takes a claim to its
    /// path, or it may just be elsewhere.
    fn noted<T>(&self, id: ItemId, result: Result<T>) -> Result<T> {
        if let Err(error) = &result
            && error.kind == ErrorKind::NotFound
            && id != ROOT
        {
            self.store().forget(id)?;
        }
        result
    }

    /// Downloads the latest version, which is not necessarily the one that was known.
    pub async fn fetch(
        &self,
        session: &Session,
        id: ItemId,
        local: &Path,
        tally: &Tally,
    ) -> Result<Item> {
        loop {
            let path = self.path(session, id).await?;
            // This can take long, and nobody should have to wait for it to rename something.
            let fetched = download_file(&session.for_edits(), &path, local, None, tally).await;
            let _still = self
                .claim(|store| Ok(Claim { paths: store.way_to(id)?, ..Claim::default() }))
                .await?;
            if self.path(session, id).await? != path {
                // Whatever that was, it may have been about something else.
                continue;
            }
            let metadata = self.noted(id, fetched)?;
            return self.store().fetched(id, &metadata);
        }
    }

    /// Uploads a new file. Fails with `AlreadyExists` if there is one with that name, except if that
    /// has the very same content, as after an upload of which nobody heard that it succeeded.
    pub async fn create(
        &self,
        session: &Session,
        folder: ItemId,
        name: &[u8],
        local: &Path,
        tally: &Tally,
    ) -> Result<Item> {
        check_name(name)?;
        let _claim = self.claim_name(folder, name).await?;
        let path = self.path(session, folder).await?.join(name);
        let edits = session.for_edits();
        let stored = match upload_file(&edits, local, &path, Expect::Absent, tally).await {
            Err(error) if error.kind == ErrorKind::AlreadyExists => {
                // No file is this version, so this only succeeds if there is nothing to do.
                let none = Fingerprint {
                    size: None,
                    modified: None,
                    modified_rounded: false,
                    revision: Some(0),
                };
                match upload_file(&edits, local, &path, Expect::Unchanged(none), tally).await {
                    Err(other) if other.is_transient() => return Err(other),
                    result => result.map_err(|_| error)?,
                }
            }
            result => self.noted(folder, result)?,
        };
        self.store().stored(folder, name, &stored)
    }

    /// Uploads a new version of a file that was `base` when it was changed.
    ///
    /// If the server has something else by now, both are kept. The one that was there first stays
    /// intact where it is, and the other is stored next to it (or at `copy_to` when a rename or
    /// move was requested at the same time). If the server has nothing, the file is back.
    pub async fn update(
        &self,
        session: &Session,
        id: ItemId,
        local: &Path,
        base: &str,
        copy_to: Option<(ItemId, &[u8])>,
        tally: &Tally,
    ) -> Result<Updated> {
        if let Some((_, name)) = copy_to {
            check_name(name)?;
        }
        let _claim = self
            .claim(|store| {
                let item = store.item(id)?;
                let mut paths = store.way_to(id)?;
                // It only matters if there is a conflict whether that still exists.
                if let Some((folder, _)) = copy_to
                    && let Ok(way) = store.way_to(folder)
                {
                    paths.extend(way);
                }
                Ok(Claim { paths, names: vec![(item.parent, item.name)], ..Claim::default() })
            })
            .await?;
        let item = self.item(id)?;
        let path = self.path(session, id).await?;
        let edits = session.for_edits();
        let expect = Expect::Unchanged(base.parse()?);
        let stored = match upload_file(&edits, local, &path, expect, tally).await {
            Err(error) if error.kind == ErrorKind::RemoteChanged => {
                match session.follow(&path).await {
                    Err(error) if error.kind == ErrorKind::NotFound => {
                        upload_file(&edits, local, &path, Expect::Absent, tally).await?
                    }
                    theirs => {
                        let theirs = theirs?;
                        let (target_folder, target_path) = match copy_to {
                            Some((folder, name)) => {
                                (folder, self.path(session, folder).await?.join(name))
                            }
                            None => (item.parent, path.clone()),
                        };
                        let (copy, metadata) =
                            upload_copy(&edits, local, &target_path, tally).await?;
                        let name = copy.file_name().unwrap_or_default();
                        self.claims.stored(target_folder, name);
                        let mut store = self.store();
                        store.stored(target_folder, name, &metadata)?;
                        let item = store.fetched(id, &theirs)?;
                        return Ok(Updated { item, kept_as: Some(name.to_vec()) });
                    }
                }
            }
            result => result?,
        };
        Ok(Updated { item: self.store().fetched(id, &stored)?, kept_as: None })
    }

    /// If there is such a folder already, that is just as good.
    pub async fn make_folder(
        &self,
        session: &Session,
        folder: ItemId,
        name: &[u8],
    ) -> Result<Item> {
        check_name(name)?;
        let _claim = self.claim_name(folder, name).await?;
        let path = self.path(session, folder).await?.join(name);
        match session.make_dir(&path).await {
            Err(error) if error.kind == ErrorKind::AlreadyExists => {
                if session.follow(&path).await?.kind != EntryKind::Directory {
                    return Err(error);
                }
            }
            result => self.noted(folder, result)?,
        }
        self.store().stored(folder, name, &Metadata::new(EntryKind::Directory))
    }

    /// Never replaces anything.
    pub async fn rename(
        &self,
        session: &Session,
        id: ItemId,
        folder: ItemId,
        name: &[u8],
    ) -> Result<Item> {
        check_name(name)?;
        let _claim = self
            .claim(|store| {
                let item = store.item(id)?;
                let mut paths = store.way_to(id)?;
                paths.extend(store.way_to(folder)?);
                let names = vec![(item.parent, item.name), (folder, name.to_vec())];
                Ok(Claim { paths, moves: Some(id), names, lists: None })
            })
            .await?;
        let item = self.item(id)?;
        if item.parent == folder && item.name == name {
            return Ok(item);
        }
        if self.store().is_inside(folder, id)? {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                text!("a folder cannot be moved into itself"),
            ));
        }
        let from = self.path(session, id).await?;
        let dest_dir = self.path(session, folder).await?;
        let to = dest_dir.join(name);
        let kind = if item.is_folder { EntryKind::Directory } else { EntryKind::File };
        if let Err(error) = session.rename_entry(&from, kind, &to, false).await {
            if error.kind == ErrorKind::NotFound {
                match session.stat(&from).await {
                    Err(stat_error) if stat_error.kind == ErrorKind::NotFound => {
                        if id != ROOT {
                            self.store().forget(id)?;
                        }
                    }
                    Ok(_) if folder != ROOT => {
                        if let Err(dest_error) = session.stat(&dest_dir).await
                            && dest_error.kind == ErrorKind::NotFound
                        {
                            self.store().forget(folder)?;
                        }
                    }
                    _ => {}
                }
            }
            return Err(error);
        }
        self.store().moved(id, folder, name)
    }

    /// Deletes for good. A file only if it is still the version that the user has seen, and a folder
    /// with something in it only if `recursive`.
    pub async fn remove(
        &self,
        session: &Session,
        id: ItemId,
        base: Option<&str>,
        recursive: bool,
        tally: &Tally,
    ) -> Result<()> {
        let claim = self.claim(|store| {
            let item = store.item(id)?;
            let names = vec![(item.parent, item.name)];
            Ok(Claim { paths: store.way_to(id)?, names, ..Claim::default() })
        });
        let _claim = match claim.await {
            Err(error) if error.kind == ErrorKind::NotFound => return Ok(()),
            claim => claim?,
        };
        let item = self.item(id)?;
        let path = self.path(session, id).await?;
        let result = self.remove_from_server(session, &item, &path, base, recursive, tally).await;
        match result {
            Err(error) if error.kind != ErrorKind::NotFound => Err(error),
            _ => {
                self.store().forget(id)?;
                Ok(())
            }
        }
    }

    async fn remove_from_server(
        &self,
        session: &Session,
        item: &Item,
        path: &RemotePath,
        base: Option<&str>,
        recursive: bool,
        tally: &Tally,
    ) -> Result<()> {
        if item.is_link {
            // What it leads to is none of our business.
            return remove_entry(session, path, EntryKind::Symlink, tally).await.map(drop);
        }
        if item.is_folder {
            if !recursive {
                return match session.remove_dir(path).await {
                    Err(error) if error.kind == ErrorKind::Server => match session.list(path).await
                    {
                        Ok(entries) if !entries.is_empty() => Err(Error::new(
                            ErrorKind::NotEmpty,
                            text!("{path}: the folder is not empty"),
                        )),
                        _ => Err(error),
                    },
                    result => result,
                };
            }
            let problems = remove_entry(session, path, EntryKind::Directory, tally).await?;
            return match problems.into_iter().next() {
                Some(problem) => Err(problem.error),
                None => Ok(()),
            };
        }
        if let Some(base) = base {
            let base: Fingerprint = base.parse()?;
            let current = session.fingerprint(path).await?;
            if !store::is_probably_same(base, current) {
                return Err(Error::new(
                    ErrorKind::RemoteChanged,
                    text!("{path} was changed on the server in the meantime"),
                ));
            }
        }
        remove_entry(session, path, EntryKind::File, tally).await.map(drop)
    }
}

/// What a link stands for. Nothing if it leads to a folder that it is in itself: whoever goes through
/// all folders would never arrive.
async fn target(session: &Session, link: &RemotePath) -> Result<Option<Metadata>> {
    let metadata = session.follow(link).await?;
    if metadata.kind == EntryKind::Directory {
        let target = session.resolve(link).await?;
        let is_inside = link.as_bytes().starts_with(&[target.as_bytes(), b"/"].concat());
        if is_inside || target.as_bytes() == b"/" {
            return Ok(None);
        }
    }
    let is_useful = matches!(metadata.kind, EntryKind::File | EntryKind::Directory);
    Ok(is_useful.then_some(metadata))
}

fn check_name(name: &[u8]) -> Result<()> {
    if matches!(name, b"" | b"." | b"..") || name.contains(&b'/') || name.contains(&0) {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            text!("“{name}” cannot be a name", name = String::from_utf8_lossy(name)),
        ));
    }
    Ok(())
}
