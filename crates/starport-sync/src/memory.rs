//! What both sides had when they were last the same, in a small database. No step in here takes long.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, SystemTime},
};

#[cfg(unix)]
use std::os::unix::ffi::OsStringExt;

use rusqlite::{Connection, OptionalExtension, params};
use starport_core::{Error, ErrorKind, Fingerprint, Result, Site};
use starport_text::text;

use crate::scan::{Item, Key};

const FORMAT: i64 = 1;

const LOCAL: &str = "file:";

/// Tells a folder on this computer apart from any other.
pub fn local_identity(folder: &Path) -> String {
    let mut name = LOCAL.to_owned();
    for chunk in folder.as_os_str().as_encoded_bytes().utf8_chunks() {
        name += &chunk.valid().replace('%', "%25");
        // Not every name is text. Taking one for another would mix up what is known about them.
        chunk.invalid().iter().for_each(|byte| name += &format!("%{byte:02X}"));
    }
    name
}

/// The folder that [`local_identity`] was about.
fn local_folder(name: &str) -> Option<PathBuf> {
    let mut parts = name.strip_prefix(LOCAL)?.split('%');
    let mut path = parts.next()?.as_bytes().to_vec();
    for part in parts {
        path.push(u8::from_str_radix(part.get(..2)?, 16).ok()?);
        path.extend_from_slice(&part.as_bytes()[2..]);
    }
    #[cfg(unix)]
    return Some(std::ffi::OsString::from_vec(path).into());
    #[cfg(not(unix))]
    return String::from_utf8(path).ok().map(PathBuf::from);
}

/// How something was described on each side when it was the same.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Known {
    pub is_folder: bool,
    pub versions: [Fingerprint; 2],
    /// Whether any change since would show, for each side.
    pub is_settled: [bool; 2],
}

impl Known {
    pub fn folder(items: [&Item; 2]) -> Self {
        let versions = items.map(|item| item.metadata.fingerprint());
        Self { is_folder: true, versions, is_settled: [true; 2] }
    }

    /// `seen` is from before anybody looked at them.
    pub fn file(sites: &[Site; 2], versions: [Fingerprint; 2], seen: SystemTime) -> Self {
        let is_settled = [0, 1].map(|at| sites[at].is_settled(&versions[at], seen));
        Self { is_folder: false, versions, is_settled }
    }
}

/// The database, which has any number of [pairs](Pair) of folders.
#[derive(Clone)]
pub struct Memory(Arc<Mutex<Connection>>);

fn failed(error: rusqlite::Error) -> Error {
    Error::new(ErrorKind::LocalIo, text!("cannot keep track of files: {error}"))
}

impl Memory {
    pub fn open(file: &Path) -> Result<Self> {
        if let Some(folder) = file.parent() {
            std::fs::create_dir_all(folder).map_err(|error| {
                Error::new(
                    ErrorKind::LocalIo,
                    text!("cannot use {folder}: {error}", folder = folder.display()),
                )
            })?;
        }
        Self::prepare(Connection::open(file).map_err(failed)?)
    }

    /// Forgets everything when it is dropped.
    pub fn volatile() -> Result<Self> {
        Self::prepare(Connection::open_in_memory().map_err(failed)?)
    }

    fn prepare(mut db: Connection) -> Result<Self> {
        let mut prepare = || {
            db.busy_timeout(Duration::from_secs(5))?;
            db.pragma_update(None, "journal_mode", "WAL")?;
            db.pragma_update(None, "synchronous", "NORMAL")?;
            db.pragma_update(None, "foreign_keys", true)?;
            let tx = db.transaction()?;
            let format: i64 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
            if format == 0 {
                tx.execute_batch(
                    "CREATE TABLE pairs (
                         id INTEGER PRIMARY KEY,
                         first TEXT NOT NULL,
                         second TEXT NOT NULL,
                         used INTEGER NOT NULL,
                         UNIQUE (first, second)
                     );
                     CREATE TABLE files (
                         pair INTEGER NOT NULL REFERENCES pairs (id) ON DELETE CASCADE,
                         name BLOB NOT NULL,
                         is_folder INTEGER NOT NULL,
                         first TEXT NOT NULL,
                         second TEXT NOT NULL,
                         first_settled INTEGER NOT NULL,
                         second_settled INTEGER NOT NULL,
                         PRIMARY KEY (pair, name)
                     ) WITHOUT ROWID;",
                )?;
                tx.pragma_update(None, "user_version", FORMAT)?;
            }
            tx.commit()?;
            Ok(format)
        };
        let format = prepare().map_err(failed)?;
        // Taking it for empty would bring back what was deleted.
        if format > FORMAT {
            return Err(Error::new(
                ErrorKind::Unsupported,
                text!("a newer version of Starport has synchronized folders here"),
            ));
        }
        Ok(Self(Arc::new(Mutex::new(db))))
    }

    fn db(&self) -> MutexGuard<'_, Connection> {
        self.0.lock().unwrap()
    }

    /// What is known about two folders. `first` and `second` tell them apart from any others, wherever they
    /// are. It makes no difference which one comes first.
    pub fn pair(&self, first: &str, second: &str) -> Pair {
        let is_flipped = first > second;
        let names = if is_flipped { [second, first] } else { [first, second] };
        Pair { memory: self.clone(), names: names.map(Into::into), is_flipped }
    }

    /// The folder that `place` was last synchronized with, among those that begin with `prefix`.
    fn partner(&self, place: &str, prefix: &str) -> Result<Option<String>> {
        let found = self.db().query_row(
            "SELECT CASE first WHEN ?1 THEN second ELSE first END AS other FROM pairs
             WHERE ?1 IN (first, second) AND substr(other, 1, length(?2)) = ?2
             ORDER BY used DESC, id DESC LIMIT 1",
            [place, prefix],
            |row| row.get(0),
        );
        found.optional().map_err(failed)
    }

    /// The folder on this computer that `place` was last synchronized with.
    pub fn local_partner(&self, place: &str) -> Result<Option<PathBuf>> {
        let found = self.partner(place, LOCAL)?;
        Ok(found.and_then(|name| local_folder(&name)))
    }
}

/// What is known about two folders.
#[derive(Clone)]
pub struct Pair {
    memory: Memory,
    names: [String; 2],
    is_flipped: bool,
}

impl Pair {
    /// Where all of this is kept, which must not be synchronized while it is in use.
    pub(crate) fn files(&self) -> Vec<PathBuf> {
        let file = self.memory.db().path().filter(|path| !path.is_empty()).map(PathBuf::from);
        let Some(file) = file.and_then(|file| file.canonicalize().ok()) else { return Vec::new() };
        let with = |ending| {
            let mut name = file.clone().into_os_string();
            name.push(ending);
            name.into()
        };
        ["", "-wal", "-shm", "-journal"].map(with).into()
    }

    fn oriented<T>(&self, mut both: [T; 2]) -> [T; 2] {
        if self.is_flipped {
            both.reverse();
        }
        both
    }

    pub(crate) fn load(&self) -> Result<HashMap<Key, Known>> {
        let db = self.memory.db();
        let read = || {
            let mut statement = db.prepare_cached(
                "SELECT files.name, is_folder, files.first, files.second,
                        first_settled, second_settled
                 FROM files JOIN pairs ON pair = id WHERE pairs.first = ?1 AND pairs.second = ?2",
            )?;
            let rows = statement.query_map(self.names.each_ref(), |row| {
                Ok((
                    row.get::<_, Vec<u8>>(0)?,
                    row.get::<_, bool>(1)?,
                    [row.get::<_, String>(2)?, row.get(3)?],
                    [row.get::<_, bool>(4)?, row.get(5)?],
                ))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
        };
        let rows = read().map_err(failed)?;
        let known = rows.into_iter().map(|(name, is_folder, [first, second], is_settled)| {
            let versions = self.oriented([first.parse()?, second.parse()?]);
            let is_settled = self.oriented(is_settled);
            Ok((name, Known { is_folder, versions, is_settled }))
        });
        known.collect()
    }

    /// Forgets those without anything to know. All of them are written down, or none.
    pub(crate) fn note(&self, changes: &[(Key, Option<Known>)]) -> Result<()> {
        let mut db = self.memory.db();
        let mut write = || {
            let tx = db.transaction()?;
            let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
            // Always more than any other, as clocks can be set back.
            let pair: i64 = tx.query_row(
                "INSERT INTO pairs (first, second, used) VALUES
                     (?1, ?2, max(?3, (SELECT coalesce(max(used), 0) + 1 FROM pairs)))
                 ON CONFLICT DO UPDATE SET used = excluded.used RETURNING id",
                params![self.names[0], self.names[1], now.map_or(0, |now| now.as_nanos() as i64)],
                |row| row.get(0),
            )?;
            {
                let mut insert = tx.prepare_cached(
                    "INSERT OR REPLACE INTO files (pair, name, is_folder, first, second,
                     first_settled, second_settled) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                )?;
                let mut delete =
                    tx.prepare_cached("DELETE FROM files WHERE pair = ?1 AND name = ?2")?;
                for (name, known) in changes {
                    let Some(known) = known else {
                        delete.execute(params![pair, name])?;
                        continue;
                    };
                    let [first, second] =
                        self.oriented(known.versions.map(|version| version.to_string()));
                    let [one, other] = self.oriented(known.is_settled);
                    let row = params![pair, name, known.is_folder, first, second, one, other];
                    insert.execute(row)?;
                }
            }
            tx.commit()
        };
        write().map_err(failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairs_are_the_same_from_either_side() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("inner/Syncs.db");
        let version = |size| Fingerprint {
            size: Some(size),
            modified: Some(SystemTime::UNIX_EPOCH + Duration::from_nanos(1_234_567_890_123)),
            modified_rounded: false,
            revision: None,
        };
        let known = Known {
            is_folder: false,
            versions: [version(1), version(2)],
            is_settled: [true, false],
        };
        let name = b"caf\xe9/x".to_vec();
        {
            let memory = Memory::open(&file).unwrap();
            memory.pair("b", "a").note(&[(name.clone(), Some(known.clone()))]).unwrap();
            memory.pair("b", "c").note(&[]).unwrap();
        }
        let memory = Memory::open(&file).unwrap();
        assert_eq!(memory.pair("b", "a").load().unwrap()[&name], known);
        let flipped =
            Known { versions: [version(2), version(1)], is_settled: [false, true], ..known };
        assert_eq!(memory.pair("a", "b").load().unwrap()[&name], flipped);
        assert!(memory.pair("b", "c").load().unwrap().is_empty());
        assert_eq!(memory.partner("b", "").unwrap().as_deref(), Some("c"));
        assert_eq!(memory.partner("a", "").unwrap().as_deref(), Some("b"));
        assert_eq!(memory.partner("a", "x").unwrap(), None);
        memory.pair("a", "b").note(&[(name, None)]).unwrap();
        assert!(memory.pair("b", "a").load().unwrap().is_empty());
    }

    #[test]
    fn folders_are_told_apart_whatever_they_are_called() {
        let mut folders = vec![PathBuf::from("/a%FF b"), "/caf\u{e9}".into(), "/a".into()];
        #[cfg(unix)]
        folders.extend(
            [b"/a\xff b".to_vec(), b"/a\xfe b".to_vec()]
                .map(|name| PathBuf::from(std::ffi::OsString::from_vec(name))),
        );
        let names: std::collections::HashSet<_> =
            folders.iter().map(|folder| local_identity(folder)).collect();
        assert_eq!(names.len(), folders.len());
        let memory = Memory::volatile().unwrap();
        for folder in folders {
            memory.pair("there", &local_identity(&folder)).note(&[]).unwrap();
            // The one that was used last, even if that was just now.
            assert_eq!(memory.local_partner("there").unwrap(), Some(folder));
        }
        memory.pair("there", &local_identity(Path::new("/a"))).note(&[]).unwrap();
        assert_eq!(memory.local_partner("there").unwrap(), Some("/a".into()));
        // As if the clock was set back since.
        memory.db().execute("UPDATE pairs SET used = used + 1000000000000000000", []).unwrap();
        memory.pair("there", &local_identity(Path::new("/new"))).note(&[]).unwrap();
        assert_eq!(memory.local_partner("there").unwrap(), Some("/new".into()));
        memory.pair("there", &local_identity(Path::new("/a"))).note(&[]).unwrap();
        assert_eq!(memory.local_partner("there").unwrap(), Some("/a".into()));
    }

    #[test]
    fn a_newer_format_is_not_taken_for_an_empty_one() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("Syncs.db");
        drop(Memory::open(&file).unwrap());
        Connection::open(&file).unwrap().pragma_update(None, "user_version", 99).unwrap();
        assert_eq!(Memory::open(&file).err().unwrap().kind, ErrorKind::Unsupported);
    }
}
