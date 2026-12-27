//! What is remembered, in a small database. No step in here takes long.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
    time::{Duration, SystemTime},
};

use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use starport_core::{EntryKind, Error, ErrorKind, Fingerprint, Metadata, RemotePath, Result};
use starport_text::text;

/// Never used again after something is deleted.
pub type ItemId = i64;

pub const ROOT: ItemId = 0;

const FORMAT: i64 = 2;
/// Deletions that can still be asked about. Whoever has missed more has to start over.
const GONE: i64 = 20_000;
/// Listings may round times down to the minute, which looking up a single file does not.
const ROUNDING: Duration = Duration::from_secs(60);

/// A file or folder, as it was last seen. Links are what they lead to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub id: ItemId,
    /// The root is its own parent.
    pub parent: ItemId,
    pub name: Vec<u8>,
    pub is_folder: bool,
    pub is_link: bool,
    pub size: Option<u64>,
    pub modified: Option<SystemTime>,
    pub mode: Option<u32>,
    /// Tells versions of the content apart. A [`Fingerprint`].
    pub version: String,
    /// The anchor at which anything about this last changed.
    pub revision: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Changes {
    pub updated: Vec<Item>,
    pub gone: Vec<ItemId>,
    pub anchor: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    pub items: Vec<Item>,
    pub has_more: bool,
}

/// An entry of a listing.
pub struct Seen {
    pub name: Vec<u8>,
    /// Of what it leads to, if it is a link.
    pub metadata: Metadata,
    pub is_link: bool,
}

pub struct Store {
    db: Connection,
}

fn failed(error: rusqlite::Error) -> Error {
    Error::new(ErrorKind::LocalIo, text!("cannot keep track of files: {error}"))
}

fn unknown() -> Error {
    Error::new(ErrorKind::NotFound, text!("this no longer exists"))
}

const COLUMNS: &str =
    "id, parent, name, is_folder, is_link, size, modified, mode, version, revision";

fn item(row: &Row<'_>) -> rusqlite::Result<Item> {
    Ok(Item {
        id: row.get(0)?,
        parent: row.get(1)?,
        name: row.get(2)?,
        is_folder: row.get(3)?,
        is_link: row.get(4)?,
        size: row.get::<_, Option<i64>>(5)?.map(i64::cast_unsigned),
        modified: row.get::<_, Option<i64>>(6)?.and_then(time),
        mode: row.get(7)?,
        version: row.get(8)?,
        revision: row.get(9)?,
    })
}

fn time(nanos: i64) -> Option<SystemTime> {
    let distance = Duration::from_nanos(nanos.unsigned_abs());
    match nanos {
        0.. => SystemTime::UNIX_EPOCH.checked_add(distance),
        _ => SystemTime::UNIX_EPOCH.checked_sub(distance),
    }
}

/// Good for the years 1678 to 2262. Anything else is not a date that a file could have.
fn nanos(time: SystemTime) -> Option<i64> {
    match time.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_nanos()).ok(),
        Err(before) => i64::try_from(before.duration().as_nanos()).ok().map(|n| -n),
    }
}

/// Whether two descriptions can be of the same version, although one came from an imprecise
/// listing (such as FTP `LIST`, which rounds times down to the minute) and the other came from
/// looking up the file directly.
pub fn is_probably_same(a: Fingerprint, b: Fingerprint) -> bool {
    fn agree<T>(a: Option<T>, b: Option<T>, same: impl Fn(T, T) -> bool) -> bool {
        match (a, b) {
            (Some(a), Some(b)) => same(a, b),
            _ => true,
        }
    }
    agree(a.size, b.size, |a, b| a == b)
        && agree(a.revision, b.revision, |a, b| a == b)
        && agree(a.modified, b.modified, |ta, tb| match (a.modified_rounded, b.modified_rounded) {
            (false, false) | (true, true) => ta == tb,
            (true, false) => tb.duration_since(ta).is_ok_and(|distance| distance < ROUNDING),
            (false, true) => ta.duration_since(tb).is_ok_and(|distance| distance < ROUNDING),
        })
}

impl Store {
    pub fn open(file: &Path, origin: &str) -> Result<Self> {
        if let Some(folder) = file.parent() {
            std::fs::create_dir_all(folder).map_err(|error| {
                Error::new(
                    ErrorKind::LocalIo,
                    text!("cannot use {folder}: {error}", folder = folder.display()),
                )
            })?;
        }
        let db = Connection::open(file).map_err(failed)?;
        let mut store = Self { db };
        store.prepare(origin).map_err(failed)?;
        Ok(store)
    }

    fn prepare(&mut self, origin: &str) -> rusqlite::Result<()> {
        self.db.busy_timeout(Duration::from_secs(5))?;
        self.db.pragma_update(None, "journal_mode", "WAL")?;
        self.db.pragma_update(None, "synchronous", "NORMAL")?;
        let tx = self.db.transaction()?;
        let format: i64 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if format != FORMAT {
            tx.execute_batch(
                "DROP TABLE IF EXISTS items;
                 DROP TABLE IF EXISTS gone;
                 DROP TABLE IF EXISTS state;
                 CREATE TABLE items (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     parent INTEGER NOT NULL,
                     name BLOB NOT NULL,
                     is_folder INTEGER NOT NULL,
                     is_link INTEGER NOT NULL DEFAULT 0,
                     size INTEGER,
                     modified INTEGER,
                     mode INTEGER,
                     version TEXT NOT NULL,
                     -- What the last listing said, which may be less precise than the version.
                     listed_as TEXT,
                     is_listed INTEGER NOT NULL DEFAULT 0,
                     revision INTEGER NOT NULL
                 );
                 CREATE UNIQUE INDEX names ON items (parent, name, is_folder);
                 CREATE INDEX children ON items (parent, id);
                 CREATE INDEX revisions ON items (revision);
                 CREATE TABLE gone (id INTEGER PRIMARY KEY, revision INTEGER NOT NULL);
                 CREATE TABLE state (
                     origin TEXT NOT NULL,
                     root BLOB,
                     anchor INTEGER NOT NULL,
                     -- Changes up to here are forgotten.
                     horizon INTEGER NOT NULL
                 );
                 INSERT INTO state (origin, anchor, horizon) VALUES ('', 0, 0);",
            )?;
            tx.pragma_update(None, "user_version", FORMAT)?;
        }
        let known: String = tx.query_row("SELECT origin FROM state", [], |row| row.get(0))?;
        if known != origin {
            // The numbers go on from where they were, so that nobody takes old for new.
            tx.execute_batch("DELETE FROM items; DELETE FROM gone;")?;
            tx.execute(
                "UPDATE state SET origin = ?1, root = NULL, anchor = anchor + 1, horizon = anchor + 1",
                [origin],
            )?;
            tx.execute(
                "INSERT INTO items (id, parent, name, is_folder, version, revision)
                 SELECT ?1, ?1, x'', 1, '', anchor FROM state",
                [ROOT],
            )?;
        }
        let horizon: Option<i64> = tx
            .query_row(
                "SELECT revision FROM gone ORDER BY revision DESC LIMIT 1 OFFSET ?1",
                [GONE],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(horizon) = horizon {
            tx.execute("DELETE FROM gone WHERE revision <= ?1", [horizon])?;
            tx.execute("UPDATE state SET horizon = ?1", [horizon])?;
        }
        tx.commit()
    }

    /// All of `work`, or nothing.
    fn change<T>(&mut self, work: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        let tx = self.db.transaction().map_err(failed)?;
        let value = work(&tx)?;
        tx.commit().map_err(failed)?;
        Ok(value)
    }

    pub fn item(&self, id: ItemId) -> Result<Item> {
        find(&self.db, id)
    }

    fn items(&self, condition: &str, value: i64) -> Result<Vec<Item>> {
        let query = format!("SELECT {COLUMNS} FROM items WHERE {condition} ORDER BY id");
        let read = || {
            let mut statement = self.db.prepare_cached(&query)?;
            statement.query_map([value], item)?.collect::<rusqlite::Result<Vec<_>>>()
        };
        read().map_err(failed)
    }

    pub fn children(&self, folder: ItemId) -> Result<Vec<Item>> {
        // The root is its own parent, but not its own child.
        self.items("parent = ?1 AND id != 0", folder)
    }

    pub fn children_page(
        &self,
        folder: ItemId,
        after: Option<ItemId>,
        limit: usize,
    ) -> Result<Page> {
        self.page("parent = ?1 AND id != 0", folder, after, limit)
    }

    pub fn all_page(&self, after: Option<ItemId>, limit: usize) -> Result<Page> {
        self.page("id != ?1", ROOT, after, limit)
    }

    fn page(
        &self,
        condition: &str,
        value: i64,
        after: Option<ItemId>,
        limit: usize,
    ) -> Result<Page> {
        let limit = limit.max(1);
        let cursor = after.unwrap_or(-1);
        // One more than asked for tells whether there is another page.
        let fetch = i64::try_from(limit).unwrap_or(i64::MAX).saturating_add(1);
        let query = format!(
            "SELECT {COLUMNS} FROM items WHERE {condition} AND id > ?2 ORDER BY id LIMIT ?3"
        );
        let read = || {
            let mut statement = self.db.prepare_cached(&query)?;
            statement.query_map([value, cursor, fetch], item)?.collect::<rusqlite::Result<Vec<_>>>()
        };
        let mut items = read().map_err(failed)?;
        let has_more = items.len() > limit;
        items.truncate(limit);
        Ok(Page { items, has_more })
    }

    pub fn is_listed(&self, folder: ItemId) -> Result<bool> {
        self.db
            .query_row("SELECT is_listed FROM items WHERE id = ?1", [folder], |row| row.get(0))
            .optional()
            .map_err(failed)?
            .ok_or_else(unknown)
    }

    pub fn listed(&self) -> Result<Vec<ItemId>> {
        let read = || {
            let mut statement =
                self.db.prepare("SELECT id FROM items WHERE is_listed ORDER BY id")?;
            statement.query_map([], |row| row.get(0))?.collect::<rusqlite::Result<Vec<_>>>()
        };
        read().map_err(failed)
    }

    pub fn anchor(&self) -> Result<i64> {
        self.db.query_row("SELECT anchor FROM state", [], |row| row.get(0)).map_err(failed)
    }

    pub fn changes(&self, since: i64) -> Result<Option<Changes>> {
        let (anchor, horizon): (i64, i64) = self
            .db
            .query_row("SELECT anchor, horizon FROM state", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .map_err(failed)?;
        if since < horizon || since > anchor {
            return Ok(None);
        }
        let updated = self.items("revision > ?1 AND id != 0", since)?;
        let read = || {
            let mut statement =
                self.db.prepare_cached("SELECT id FROM gone WHERE revision > ?1")?;
            statement.query_map([since], |row| row.get(0))?.collect::<rusqlite::Result<Vec<_>>>()
        };
        Ok(Some(Changes { updated, gone: read().map_err(failed)?, anchor }))
    }

    pub fn root(&self) -> Result<Option<RemotePath>> {
        let root: Option<Vec<u8>> =
            self.db.query_row("SELECT root FROM state", [], |row| row.get(0)).map_err(failed)?;
        Ok(root.map(RemotePath::new))
    }

    pub fn set_root(&self, root: &RemotePath) -> Result<()> {
        self.db.execute("UPDATE state SET root = ?1", [root.as_bytes()]).map_err(failed)?;
        Ok(())
    }

    /// Of everything from below the root to this, in order.
    pub fn names(&self, mut id: ItemId) -> Result<Vec<Vec<u8>>> {
        let mut names = Vec::new();
        while id != ROOT {
            let item = self.item(id)?;
            names.push(item.name);
            id = item.parent;
        }
        names.reverse();
        Ok(names)
    }

    /// This, and every folder that it is in, except for the root, which is always where it is.
    pub fn way_to(&self, mut id: ItemId) -> Result<Vec<ItemId>> {
        let mut way = Vec::new();
        while id != ROOT {
            way.push(id);
            id = self.item(id)?.parent;
        }
        Ok(way)
    }

    /// Whether `id` is `folder` or somewhere in it.
    pub fn is_inside(&self, mut id: ItemId, folder: ItemId) -> Result<bool> {
        loop {
            if id == folder {
                return Ok(true);
            }
            if id == ROOT {
                return Ok(false);
            }
            id = self.item(id)?.parent;
        }
    }

    /// Takes over a complete listing, except for the names that it is `uncertain` about. Returns
    /// whether there was anything new in it.
    pub fn record(
        &mut self,
        folder: ItemId,
        entries: Vec<Seen>,
        uncertain: &HashSet<Vec<u8>>,
    ) -> Result<bool> {
        self.change(|tx| {
            let anchor = next_anchor(tx)?;
            find(tx, folder)?;
            let mut old: HashMap<(Vec<u8>, bool), (Item, Option<String>)> = HashMap::new();
            {
                let query =
                    format!("SELECT {COLUMNS}, listed_as FROM items WHERE parent = ?1 AND id != 0");
                let mut statement = tx.prepare_cached(&query).map_err(failed)?;
                let rows = statement
                    .query_map([folder], |row| Ok((item(row)?, row.get(10)?)))
                    .map_err(failed)?;
                for row in rows {
                    let (item, listed_as) = row.map_err(failed)?;
                    if !uncertain.contains(&item.name) {
                        old.insert((item.name.clone(), item.is_folder), (item, listed_as));
                    }
                }
            }
            let mut is_different = false;
            let mut recorded: HashSet<(Vec<u8>, bool)> = HashSet::new();
            for seen in entries.into_iter().filter(|seen| !uncertain.contains(&seen.name)) {
                let is_folder = seen.metadata.kind == EntryKind::Directory;
                let key = (seen.name.clone(), is_folder);
                if !recorded.insert(key.clone()) {
                    continue;
                }
                let known = old.remove(&key);
                is_different |= match known {
                    Some((item, listed_as)) => {
                        update_from_listing(tx, &item, listed_as, &seen, anchor)?
                    }
                    None => {
                        let listed_as = seen.metadata.fingerprint().to_string();
                        insert(tx, folder, &seen, Some(&listed_as), anchor)?;
                        true
                    }
                };
            }
            for (item, _) in old.into_values() {
                forget(tx, item.id, anchor)?;
                is_different = true;
            }
            tx.execute("UPDATE items SET is_listed = 1 WHERE id = ?1", [folder]).map_err(failed)?;
            Ok(is_different)
        })
    }

    /// The content of a file is known to be, or to have become, what `metadata` says.
    pub fn fetched(&mut self, id: ItemId, metadata: &Metadata) -> Result<Item> {
        self.change(|tx| {
            let anchor = next_anchor(tx)?;
            fetched(tx, id, metadata, anchor)
        })
    }

    /// There is something new in a folder, or something that was there was replaced.
    pub fn stored(&mut self, folder: ItemId, name: &[u8], metadata: &Metadata) -> Result<Item> {
        self.change(|tx| {
            let anchor = next_anchor(tx)?;
            find(tx, folder)?;
            // Somebody else may have listed the folder just now, and found it there.
            let is_folder = metadata.kind == EntryKind::Directory;
            if let Some(known) = find_named(tx, folder, name, is_folder)? {
                if known.is_folder {
                    return Ok(known);
                }
                return fetched(tx, known.id, metadata, anchor);
            }
            let seen = Seen { name: name.to_vec(), metadata: metadata.clone(), is_link: false };
            let id = insert(tx, folder, &seen, None, anchor)?;
            find(tx, id)
        })
    }

    pub fn moved(&mut self, id: ItemId, folder: ItemId, name: &[u8]) -> Result<Item> {
        self.change(|tx| {
            let anchor = next_anchor(tx)?;
            let item = find(tx, id)?;
            find(tx, folder)?;
            if let Some(other) = find_named(tx, folder, name, item.is_folder)?
                && other.id != id
            {
                // The server would not have allowed it if that still existed.
                forget(tx, other.id, anchor)?;
            }
            tx.execute(
                "UPDATE items SET parent = ?2, name = ?3, revision = ?4 WHERE id = ?1",
                params![id, folder, name, anchor],
            )
            .map_err(failed)?;
            find(tx, id)
        })
    }

    /// With everything in it.
    pub fn forget(&mut self, id: ItemId) -> Result<()> {
        self.change(|tx| {
            let anchor = next_anchor(tx)?;
            forget(tx, id, anchor)
        })
    }
}

fn next_anchor(tx: &Transaction<'_>) -> Result<i64> {
    tx.query_row("UPDATE state SET anchor = anchor + 1 RETURNING anchor", [], |row| row.get(0))
        .map_err(failed)
}

fn find(db: &Connection, id: ItemId) -> Result<Item> {
    db.prepare_cached(&format!("SELECT {COLUMNS} FROM items WHERE id = ?1"))
        .and_then(|mut statement| statement.query_row([id], item).optional())
        .map_err(failed)?
        .ok_or_else(unknown)
}

fn find_named(
    tx: &Transaction<'_>,
    folder: ItemId,
    name: &[u8],
    is_folder: bool,
) -> Result<Option<Item>> {
    tx.prepare_cached(&format!(
        "SELECT {COLUMNS} FROM items WHERE parent = ?1 AND name = ?2 AND is_folder = ?3 AND id != 0"
    ))
    .and_then(|mut statement| {
        statement.query_row(params![folder, name, is_folder], item).optional()
    })
    .map_err(failed)
}

fn insert(
    tx: &Transaction<'_>,
    folder: ItemId,
    seen: &Seen,
    listed_as: Option<&str>,
    anchor: i64,
) -> Result<ItemId> {
    let metadata = &seen.metadata;
    tx.prepare_cached(
        "INSERT INTO items
             (parent, name, is_folder, is_link, size, modified, mode, version, listed_as, revision)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
    )
    .and_then(|mut statement| {
        statement.insert(params![
            folder,
            seen.name,
            metadata.kind == EntryKind::Directory,
            seen.is_link,
            metadata.size.map(u64::cast_signed),
            metadata.modified.and_then(nanos),
            metadata.mode,
            metadata.fingerprint().to_string(),
            listed_as,
            anchor,
        ])
    })
    .map_err(failed)
}

fn update_from_listing(
    tx: &Transaction<'_>,
    known: &Item,
    listed_as: Option<String>,
    seen: &Seen,
    anchor: i64,
) -> Result<bool> {
    let metadata = &seen.metadata;
    let listed = metadata.fingerprint();
    let is_same_version = known.is_folder
        || match listed_as.as_ref().and_then(|text| text.parse::<Fingerprint>().ok()) {
            // Two listings are worded the same way.
            Some(before) => before == listed,
            // It is from ourselves that we know this version, not from a listing.
            None => known
                .version
                .parse()
                .is_ok_and(|version: Fingerprint| is_probably_same(version, listed)),
        };
    let listed = listed.to_string();
    let (size, modified, version) = if is_same_version && !known.is_folder {
        // What is known already is at least as precise.
        (known.size, known.modified, known.version.clone())
    } else {
        (metadata.size, metadata.modified, listed.clone())
    };
    let is_same = is_same_version
        && known.is_link == seen.is_link
        && known.mode == metadata.mode
        && known.modified.and_then(nanos) == modified.and_then(nanos);
    if is_same && listed_as.as_deref() == Some(listed.as_str()) {
        return Ok(false);
    }
    tx.prepare_cached(
        "UPDATE items SET is_link = ?2, size = ?3, modified = ?4, mode = ?5, version = ?6,
             listed_as = ?7, revision = ?8
         WHERE id = ?1",
    )
    .and_then(|mut statement| {
        statement.execute(params![
            known.id,
            seen.is_link,
            size.map(u64::cast_signed),
            modified.and_then(nanos),
            metadata.mode,
            version,
            listed,
            if is_same { known.revision } else { anchor },
        ])
    })
    .map_err(failed)?;
    Ok(!is_same)
}

fn fetched(tx: &Transaction<'_>, id: ItemId, metadata: &Metadata, anchor: i64) -> Result<Item> {
    let known = find(tx, id)?;
    let version = metadata.fingerprint();
    if known.version == version.to_string() {
        return Ok(known);
    }
    // If the last listing was about this version, the next one has nothing new to say. Otherwise its
    // own words for this version are yet to be learned.
    tx.execute(
        "UPDATE items SET size = ?2, modified = ?3, mode = coalesce(?4, mode), version = ?5,
             listed_as = CASE WHEN ?6 THEN listed_as END, revision = ?7
         WHERE id = ?1",
        params![
            id,
            metadata.size.map(u64::cast_signed),
            metadata.modified.and_then(nanos),
            metadata.mode,
            version.to_string(),
            known.version.parse().is_ok_and(|known| is_probably_same(known, version)),
            anchor,
        ],
    )
    .map_err(failed)?;
    find(tx, id)
}

fn forget(tx: &Transaction<'_>, id: ItemId, anchor: i64) -> Result<()> {
    if id == ROOT {
        return Ok(());
    }
    const INSIDE: &str = "WITH RECURSIVE inside (id) AS (
             VALUES (?1) UNION SELECT items.id FROM items JOIN inside ON items.parent = inside.id
         )";
    let run = || {
        tx.execute(
            &format!(
                "{INSIDE} INSERT OR REPLACE INTO gone (id, revision)
                 SELECT id, ?2 FROM items WHERE id IN inside"
            ),
            [id, anchor],
        )?;
        tx.execute(&format!("{INSIDE} DELETE FROM items WHERE id IN inside"), [id])
    };
    run().map_err(failed)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("mirror"), "a").unwrap();
        (dir, store)
    }

    fn record(store: &mut Store, folder: ItemId, entries: Vec<Seen>) -> Result<bool> {
        store.record(folder, entries, &HashSet::new())
    }

    fn at(seconds: u64) -> Option<SystemTime> {
        SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(1_700_000_000 + seconds))
    }

    fn file(name: &str, size: u64, modified: Option<SystemTime>) -> Seen {
        let metadata = Metadata { size: Some(size), modified, ..Metadata::new(EntryKind::File) };
        Seen { name: name.into(), metadata, is_link: false }
    }

    fn rounded_file(name: &str, size: u64, modified: Option<SystemTime>) -> Seen {
        let metadata = Metadata {
            size: Some(size),
            modified,
            modified_rounded: true,
            ..Metadata::new(EntryKind::File)
        };
        Seen { name: name.into(), metadata, is_link: false }
    }

    fn folder(name: &str) -> Seen {
        Seen { name: name.into(), metadata: Metadata::new(EntryKind::Directory), is_link: false }
    }

    fn names(items: &[Item]) -> Vec<String> {
        items.iter().map(|item| String::from_utf8_lossy(&item.name).into_owned()).collect()
    }

    #[test]
    fn only_differences_are_news() {
        let (_dir, mut store) = store();
        let listing = || vec![file("a", 1, at(0)), file("b", 2, at(0)), folder("c")];
        assert!(record(&mut store, ROOT, listing()).unwrap());
        let anchor = store.anchor().unwrap();
        let before = store.children(ROOT).unwrap();
        assert_eq!(names(&before), ["a", "b", "c"]);

        assert!(!record(&mut store, ROOT, listing()).unwrap());
        let changes = store.changes(anchor).unwrap().unwrap();
        assert!(changes.updated.is_empty() && changes.gone.is_empty(), "{changes:?}");

        assert!(record(&mut store, ROOT, vec![file("a", 1, at(0)), file("b", 3, at(5))]).unwrap());
        let changes = store.changes(anchor).unwrap().unwrap();
        assert_eq!(names(&changes.updated), ["b"]);
        assert_eq!(changes.updated[0].id, before[1].id);
        assert_ne!(changes.updated[0].version, before[1].version);
        assert_eq!(changes.gone, [before[2].id]);
    }

    #[test]
    fn uncertain_names_stay_as_they_are() {
        let (_dir, mut store) = store();
        record(&mut store, ROOT, vec![file("a", 1, at(0)), file("b", 1, at(0))]).unwrap();
        let before = store.children(ROOT).unwrap();
        let uncertain = [b"a".to_vec(), b"b".to_vec(), b"c".to_vec()].into();
        let listing = vec![file("a", 2, at(5)), file("c", 1, at(0)), file("d", 1, at(0))];
        assert!(store.record(ROOT, listing, &uncertain).unwrap());
        let after = store.children(ROOT).unwrap();
        assert_eq!(names(&after), ["a", "b", "d"]);
        assert_eq!(after[..2], before);
    }

    #[test]
    fn nothing_is_moved_into_a_folder_that_is_gone() {
        let (_dir, mut store) = store();
        record(&mut store, ROOT, vec![folder("a"), file("b", 1, None)]).unwrap();
        let items = store.children(ROOT).unwrap();
        store.forget(items[0].id).unwrap();
        let error = store.moved(items[1].id, items[0].id, b"b").unwrap_err();
        assert_eq!(error.kind, ErrorKind::NotFound);
        assert_eq!(store.item(items[1].id).unwrap(), items[1]);
    }

    #[test]
    fn a_folder_goes_with_everything_in_it() {
        let (_dir, mut store) = store();
        record(&mut store, ROOT, vec![folder("a")]).unwrap();
        let a = store.children(ROOT).unwrap()[0].id;
        record(&mut store, a, vec![folder("b"), file("c", 1, None)]).unwrap();
        let b = store.children(a).unwrap()[0].id;
        record(&mut store, b, vec![file("d", 1, None)]).unwrap();
        let anchor = store.anchor().unwrap();
        assert_eq!(store.names(store.children(b).unwrap()[0].id).unwrap(), [b"a", b"b", b"d"]);
        assert!(store.is_inside(b, a).unwrap() && !store.is_inside(a, b).unwrap());

        // A file takes its place, which is not the same thing.
        record(&mut store, ROOT, vec![file("a", 1, None)]).unwrap();
        let changes = store.changes(anchor).unwrap().unwrap();
        assert_eq!(changes.gone.len(), 4);
        assert_eq!(names(&changes.updated), ["a"]);
        assert_ne!(changes.updated[0].id, a);
        assert_eq!(store.item(b).unwrap_err().kind, ErrorKind::NotFound);
    }

    /// Otherwise the system would download what it has just uploaded.
    #[test]
    fn listings_that_round_are_no_news_about_ones_own_upload() {
        let (_dir, mut store) = store();
        let precise = file("a", 5, at(42)).metadata;
        let item = store.stored(ROOT, b"a", &precise).unwrap();
        // The minute began 42 seconds earlier, and this listing rounds down.
        assert!(!record(&mut store, ROOT, vec![rounded_file("a", 5, at(0))]).unwrap());
        assert_eq!(store.item(item.id).unwrap(), item);
        // Now that the server's own words are known, any difference counts.
        assert!(record(&mut store, ROOT, vec![rounded_file("a", 5, at(60))]).unwrap());
        assert_ne!(store.item(item.id).unwrap().version, item.version);
    }

    #[test]
    fn precise_timestamp_changes_under_a_minute_are_not_lost() {
        let (_dir, mut store) = store();
        let uploaded = file("a", 5, at(10)).metadata;
        let item = store.stored(ROOT, b"a", &uploaded).unwrap();
        // A same-size remote edit 15 seconds later before the first listing must be noticed.
        assert!(record(&mut store, ROOT, vec![file("a", 5, at(25))]).unwrap());
        let updated = store.item(item.id).unwrap();
        assert_ne!(updated.version, item.version);
        assert_eq!(updated.modified, at(25));

        // Even an imprecise listing that moved forward into a newer minute is news.
        let uploaded_b = file("b", 5, at(42)).metadata;
        let item_b = store.stored(ROOT, b"b", &uploaded_b).unwrap();
        assert!(
            record(&mut store, ROOT, vec![file("a", 5, at(25)), rounded_file("b", 5, at(60))])
                .unwrap()
        );
        assert_ne!(store.item(item_b.id).unwrap().version, item_b.version);
    }

    #[test]
    fn looking_closer_at_a_file_does_not_make_the_next_listing_news() {
        let (_dir, mut store) = store();
        record(&mut store, ROOT, vec![rounded_file("a", 5, at(0))]).unwrap();
        let id = store.children(ROOT).unwrap()[0].id;
        let precise = store.fetched(id, &file("a", 5, at(42)).metadata).unwrap();
        assert!(!record(&mut store, ROOT, vec![rounded_file("a", 5, at(0))]).unwrap());
        assert_eq!(store.item(id).unwrap(), precise);
    }

    #[test]
    fn s3_object_and_prefix_sharing_a_name_coexist_with_stable_ids() {
        let (_dir, mut store) = store();
        assert!(
            record(&mut store, ROOT, vec![folder("reports"), file("reports", 10, at(0))]).unwrap()
        );
        let first = store.children(ROOT).unwrap();
        assert_eq!(first.len(), 2);
        let dir_id = first.iter().find(|i| i.is_folder).unwrap().id;
        let file_id = first.iter().find(|i| !i.is_folder).unwrap().id;
        assert_ne!(dir_id, file_id);

        // Recording the same listing again is no news and preserves both IDs.
        assert!(
            !record(&mut store, ROOT, vec![folder("reports"), file("reports", 10, at(0))]).unwrap()
        );
        assert_eq!(store.item(dir_id).unwrap().is_folder, true);
        assert_eq!(store.item(file_id).unwrap().is_folder, false);

        // Deleting only the object keeps the prefix and its children intact.
        record(&mut store, dir_id, vec![file("q1.pdf", 3, at(0))]).unwrap();
        let child_id = store.children(dir_id).unwrap()[0].id;
        assert!(record(&mut store, ROOT, vec![folder("reports")]).unwrap());
        assert_eq!(store.item(file_id).unwrap_err().kind, ErrorKind::NotFound);
        assert_eq!(store.item(dir_id).unwrap().id, dir_id);
        assert_eq!(store.item(child_id).unwrap().id, child_id);
    }

    #[test]
    fn pagination_orders_by_id_and_tracks_more_pages() {
        let (_dir, mut store) = store();
        record(
            &mut store,
            ROOT,
            vec![file("a", 1, None), file("b", 2, None), file("c", 3, None), folder("d")],
        )
        .unwrap();
        let d = store.children(ROOT).unwrap().into_iter().find(|i| i.is_folder).unwrap().id;
        record(&mut store, d, vec![file("e", 4, None)]).unwrap();

        let p1 = store.children_page(ROOT, None, 2).unwrap();
        assert_eq!(p1.items.len(), 2);
        assert!(p1.has_more);
        let p2 = store.children_page(ROOT, Some(p1.items.last().unwrap().id), 2).unwrap();
        assert_eq!(p2.items.len(), 2);
        assert!(!p2.has_more);
        let combined: Vec<_> = p1.items.into_iter().chain(p2.items).map(|i| i.id).collect();
        assert_eq!(
            combined,
            store.children(ROOT).unwrap().into_iter().map(|i| i.id).collect::<Vec<_>>()
        );

        let all1 = store.all_page(None, 3).unwrap();
        assert_eq!(all1.items.len(), 3);
        assert!(all1.has_more);
        let all2 = store.all_page(Some(all1.items.last().unwrap().id), 3).unwrap();
        assert_eq!(all2.items.len(), 2);
        assert!(!all2.has_more);
    }

    #[test]
    fn what_is_known_outlives_a_restart_but_not_a_new_address() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deep/down/mirror");
        let mut store = Store::open(&path, "a").unwrap();
        record(&mut store, ROOT, vec![file("a", 1, at(0))]).unwrap();
        store.set_root(&"/home/me".into()).unwrap();
        let (id, anchor) = (store.children(ROOT).unwrap()[0].id, store.anchor().unwrap());
        drop(store);

        let store = Store::open(&path, "a").unwrap();
        assert_eq!(store.item(id).unwrap().modified, at(0));
        assert_eq!(store.root().unwrap(), Some("/home/me".into()));
        assert!(store.changes(anchor).unwrap().unwrap().updated.is_empty());
        drop(store);

        let store = Store::open(&path, "b").unwrap();
        assert!(store.all_page(None, 1).unwrap().items.is_empty());
        assert!(store.root().unwrap().is_none());
        assert!(!store.is_listed(ROOT).unwrap());
        assert_eq!(store.changes(anchor).unwrap(), None);
        let mut store = store;
        record(&mut store, ROOT, vec![file("a", 1, at(0))]).unwrap();
        assert!(store.children(ROOT).unwrap()[0].id > id);
    }

    #[test]
    fn dates_of_all_kinds() {
        let early = SystemTime::UNIX_EPOCH - Duration::new(5, 1);
        assert_eq!(nanos(early).and_then(time), Some(early));
        assert_eq!(nanos(SystemTime::UNIX_EPOCH + Duration::from_secs(u64::MAX / 2_000_000)), None);
    }
}
