//! Where the queue is kept. Everything goes through one thread, which writes many changes at once, so that
//! neither the user nor a transfer waits for the disk.

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::SeqCst},
        mpsc,
    },
    time::{Duration, Instant},
};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use starport_core::{Note, NoteKind, Part};
use tokio::sync::oneshot;

use super::record::{ItemRecord, LeftoverRecord, Saved, TransferRecord};
use crate::lock;

pub(super) const FILE: &str = "Transfers.db";
/// Goes up whenever older versions could not make sense of what is in it any more.
const VERSION: i64 = 1;
/// How long changes are collected for.
const BATCH: Duration = Duration::from_millis(250);
/// Before trying to write again, for example because the disk is full.
const PAUSE: Duration = Duration::from_secs(2);

/// Each step leads from one version to the next, so the first is from an empty file.
const STEPS: [&str; VERSION as usize] = ["
    CREATE TABLE transfers (
        id INTEGER PRIMARY KEY,
        position INTEGER NOT NULL,
        is_prioritized INTEGER NOT NULL,
        phase INTEGER NOT NULL,
        ended INTEGER,
        details TEXT NOT NULL
    );
    CREATE TABLE items (
        id INTEGER PRIMARY KEY,
        transfer INTEGER NOT NULL REFERENCES transfers ON DELETE CASCADE,
        number INTEGER NOT NULL,
        work TEXT NOT NULL,
        has_begun INTEGER NOT NULL,
        state TEXT NOT NULL
    );
    CREATE INDEX items_of_transfers ON items (transfer);
    CREATE TABLE notes (
        item INTEGER NOT NULL REFERENCES items ON DELETE CASCADE,
        kind INTEGER NOT NULL,
        key BLOB NOT NULL,
        value BLOB NOT NULL,
        PRIMARY KEY (item, kind, key)
    ) WITHOUT ROWID;
    CREATE TABLE leftovers (
        id INTEGER PRIMARY KEY,
        server TEXT NOT NULL,
        part BLOB NOT NULL
    );
    CREATE TABLE baggage (
        transfer INTEGER NOT NULL REFERENCES transfers ON DELETE CASCADE,
        path TEXT NOT NULL,
        PRIMARY KEY (transfer, path)
    ) WITHOUT ROWID;
"];

/// Can be done again if it did not work.
type Change = Box<dyn Fn(&Connection) -> rusqlite::Result<()> + Send>;

enum Command {
    Change(Change),
    Read(Box<dyn FnOnce(&mut Connection) + Send>),
    /// Says whether everything before it is on the disk.
    Flush(oneshot::Sender<bool>),
    /// Drops it once the file is closed.
    Close(oneshot::Sender<()>),
}

#[derive(Debug)]
pub(crate) struct Store {
    commands: Mutex<mpsc::Sender<Command>>,
    /// Whether what is in the file is all there was.
    is_complete: Arc<AtomicBool>,
}

impl Store {
    /// Without a folder, everything is forgotten when the app ends. Returns right away, whatever state the
    /// file is in.
    pub(super) fn open(folder: Option<PathBuf>) -> Self {
        let (commands, received) = mpsc::channel();
        let is_complete = Arc::new(AtomicBool::new(false));
        let is_known = is_complete.clone();
        let work = move || {
            let (mut connection, is_complete) = connect(folder.as_deref());
            is_known.store(is_complete, SeqCst);
            let closed = serve(&mut connection, &received);
            drop(connection);
            drop(closed);
        };
        if let Err(error) = std::thread::Builder::new().name("starport-queue".into()).spawn(work) {
            tracing::error!(%error, "cannot keep transfers");
        }
        Self { commands: Mutex::new(commands), is_complete }
    }

    fn send(&self, command: Command) {
        let _ = lock(&self.commands).send(command);
    }

    fn change(&self, change: impl Fn(&Connection) -> rusqlite::Result<()> + Send + 'static) {
        self.send(Command::Change(Box::new(change)));
    }

    /// What there is now, whatever happens until somebody waits for it.
    fn request<T: Send + 'static>(
        &self,
        read: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> oneshot::Receiver<rusqlite::Result<T>> {
        let (sender, receiver) = oneshot::channel();
        self.send(Command::Read(Box::new(move |connection| {
            // As some of them take things out, roll back unless both the work and commit succeed.
            let found = connection.transaction().and_then(|transaction| {
                let found = read(&transaction)?;
                transaction.commit()?;
                Ok(found)
            });
            let _ = sender.send(found.inspect_err(|error| {
                tracing::warn!(%error, "cannot read kept transfers");
            }));
        })));
        receiver
    }

    async fn read<T: Send + 'static>(
        &self,
        read: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> Option<T> {
        self.request(read).await.ok()?.ok()
    }

    /// Waits until everything so far would survive a power cut. If it does not work, that is no reason not
    /// to go on.
    pub(crate) async fn flush(&self) -> bool {
        let (sender, receiver) = oneshot::channel();
        self.send(Command::Flush(sender));
        receiver.await.unwrap_or(false)
    }

    /// Writes everything down and lets go of the file. Nothing is kept from then on.
    pub(super) async fn close(&self) {
        let (sender, receiver) = oneshot::channel();
        self.send(Command::Close(sender));
        let _ = receiver.await;
    }

    /// Without what is added from here on.
    pub(super) fn load(&self) -> impl Future<Output = Saved> + use<> {
        let saved = self.request(load);
        async { saved.await.ok().and_then(Result::ok).unwrap_or_default() }
    }

    pub(super) fn save_transfer(&self, transfer: TransferRecord) {
        self.change(move |db| {
            let TransferRecord { id, position, is_prioritized, phase, ended, details, .. } =
                &transfer;
            let sql =
                "INSERT INTO transfers VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT (id) DO UPDATE SET
                position = excluded.position, is_prioritized = excluded.is_prioritized,
                phase = excluded.phase, ended = excluded.ended, details = excluded.details";
            let mut insert = db.prepare_cached(sql)?;
            insert.execute(params![id, position, is_prioritized, phase, ended, details])?;
            Ok(())
        });
    }

    pub(super) fn remove_transfer(&self, id: u64) {
        self.change(move |db| {
            db.prepare_cached("DELETE FROM transfers WHERE id = ?")?.execute([id as i64])?;
            Ok(())
        });
    }

    pub(crate) fn save_item(&self, item: ItemRecord) {
        self.change(move |db| {
            // It may have been removed in the meantime.
            let sql = "INSERT INTO items SELECT ?1, ?2, ?3, ?4, ?5, ?6
                WHERE EXISTS (SELECT 1 FROM transfers WHERE id = ?2) ON CONFLICT (id) DO UPDATE SET
                work = excluded.work, has_begun = excluded.has_begun, state = excluded.state";
            let ItemRecord { id, transfer, number, work, has_begun, state } = &item;
            let mut insert = db.prepare_cached(sql)?;
            insert.execute(params![id, transfer, number, work, has_begun, state])?;
            Ok(())
        });
    }

    pub(crate) fn save_state(&self, item: i64, state: String) {
        self.change(move |db| {
            db.prepare_cached("UPDATE items SET state = ? WHERE id = ?")?
                .execute(params![state, item])?;
            Ok(())
        });
    }

    pub(crate) fn note(&self, item: i64, note: Note) {
        self.change(move |db| {
            let kind = note.kind.number();
            match &note.value {
                Some(value) => {
                    let sql = "INSERT OR REPLACE INTO notes SELECT ?1, ?2, ?3, ?4
                        WHERE EXISTS (SELECT 1 FROM items WHERE id = ?1)";
                    let mut insert = db.prepare_cached(sql)?;
                    insert.execute(params![item, kind, note.key, value])?;
                }
                None => {
                    let sql = "DELETE FROM notes WHERE item = ? AND kind = ? AND key = ?";
                    db.prepare_cached(sql)?.execute(params![item, kind, note.key])?;
                }
            }
            Ok(())
        });
    }

    /// Without what is noted from here on.
    pub(crate) fn notes(&self, item: i64) -> impl Future<Output = Vec<Note>> + Send + use<> {
        let notes = self.request(move |db| notes(db, item, None));
        async { notes.await.ok().and_then(Result::ok).unwrap_or_default() }
    }

    /// Starts over with an item, as the user has decided something else about it.
    pub(crate) fn forget_notes(&self, item: i64) {
        self.change(move |db| {
            db.prepare_cached("DELETE FROM notes WHERE item = ?")?.execute([item])?;
            Ok(())
        });
    }

    /// The files of an item that are done, by where they came from, in order.
    pub(crate) async fn files(&self, item: i64, skip: usize, most: usize) -> Vec<Vec<u8>> {
        let read = move |db: &Connection| {
            let sql =
                "SELECT key FROM notes WHERE item = ? AND kind = ? ORDER BY key LIMIT ? OFFSET ?";
            let kind = NoteKind::File.number();
            db.prepare_cached(sql)?
                .query_map(params![item, kind, most as i64, skip as i64], |row| row.get(0))?
                .collect()
        };
        self.read(read).await.unwrap_or_default()
    }

    /// What there is of files that nobody is going to go on with is from now on to be removed. Returns those
    /// that are on this computer.
    pub(crate) async fn give_up(&self, items: Vec<i64>, server: String) -> Vec<(i64, Vec<u8>)> {
        let read = move |db: &Connection| {
            let mut here = Vec::new();
            for item in items {
                for note in notes(db, item, Some(NoteKind::Part))? {
                    let part = note.value.unwrap_or_default();
                    if Part::from_bytes(&part, Path::new("")).is_none_or(|p| p.is_remote()) {
                        db.execute(
                            "INSERT INTO leftovers (server, part) VALUES (?, ?)",
                            params![server, part],
                        )?;
                    } else {
                        here.push((item, part));
                    }
                }
                let kind = NoteKind::Part.number();
                db.execute("DELETE FROM notes WHERE item = ? AND kind = ?", params![item, kind])?;
            }
            Ok(here)
        };
        self.read(read).await.unwrap_or_default()
    }

    pub(super) fn remove_leftover(&self, id: i64) {
        self.change(move |db| {
            db.execute("DELETE FROM leftovers WHERE id = ?", [id])?;
            Ok(())
        });
    }

    pub(super) async fn leftovers(&self) -> Vec<LeftoverRecord> {
        self.read(leftovers).await.unwrap_or_default()
    }

    pub(super) fn add_baggage(&self, transfer: u64, path: String) {
        self.change(move |db| {
            let sql = "INSERT OR IGNORE INTO baggage SELECT ?1, ?2
                WHERE EXISTS (SELECT 1 FROM transfers WHERE id = ?1)";
            db.execute(sql, params![transfer as i64, path])?;
            Ok(())
        });
    }

    /// Temporary files of all transfers, also of those that this version cannot make sense of. `None` if there
    /// may be others that are not known, as their file cannot be read.
    pub(super) async fn baggage(&self) -> Option<Vec<String>> {
        let found = self.read(|db| {
            let mut baggage = db.prepare("SELECT path FROM baggage")?;
            baggage.query_map([], |row| row.get(0))?.collect()
        });
        found.await.filter(|_| self.is_complete.load(SeqCst))
    }

    pub(super) fn drop_baggage(&self, transfer: u64) {
        self.change(move |db| {
            db.execute("DELETE FROM baggage WHERE transfer = ?", [transfer as i64])?;
            Ok(())
        });
    }
}

fn notes(db: &Connection, item: i64, only: Option<NoteKind>) -> rusqlite::Result<Vec<Note>> {
    let sql = "SELECT kind, key, value FROM notes WHERE item = ?1 AND (?2 IS NULL OR kind = ?2)";
    let mut select = db.prepare_cached(sql)?;
    let mut rows = select.query(params![item, only.map(NoteKind::number)])?;
    let mut notes = Vec::new();
    while let Some(row) = rows.next()? {
        // Whatever else there may be is from a newer version, and there is a reason why it can still be read
        // by this one.
        if let Some(kind) = NoteKind::from_number(row.get(0)?) {
            notes.push(Note { kind, key: row.get(1)?, value: Some(row.get(2)?) });
        }
    }
    Ok(notes)
}

fn leftovers(db: &Connection) -> rusqlite::Result<Vec<LeftoverRecord>> {
    db.prepare_cached("SELECT id, server, part FROM leftovers")?
        .query_map([], |row| {
            Ok(LeftoverRecord { id: row.get(0)?, server: row.get(1)?, part: row.get(2)? })
        })?
        .collect()
}

fn load(db: &Connection) -> rusqlite::Result<Saved> {
    let transfer = |row: &rusqlite::Row<'_>| {
        Ok(TransferRecord {
            id: row.get(0)?,
            position: row.get(1)?,
            is_prioritized: row.get(2)?,
            phase: row.get(3)?,
            ended: row.get(4)?,
            details: row.get(5)?,
            baggage: Vec::new(),
        })
    };
    let item = |row: &rusqlite::Row<'_>| {
        Ok(ItemRecord {
            id: row.get(0)?,
            transfer: row.get(1)?,
            number: row.get(2)?,
            work: row.get(3)?,
            has_begun: row.get(4)?,
            state: row.get(5)?,
        })
    };
    let mut transfers: Vec<TransferRecord> = db
        .prepare("SELECT * FROM transfers ORDER BY position, id")?
        .query_map([], transfer)?
        .collect::<rusqlite::Result<_>>()?;
    let mut baggage = db.prepare("SELECT path FROM baggage WHERE transfer = ?")?;
    for transfer in &mut transfers {
        let paths = baggage.query_map([transfer.id], |row| row.get(0))?;
        transfer.baggage = paths.collect::<rusqlite::Result<_>>()?;
    }
    let items = db
        .prepare("SELECT * FROM items ORDER BY transfer, number")?
        .query_map([], item)?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Saved { transfers, items })
}

fn serve(
    connection: &mut Connection,
    commands: &mpsc::Receiver<Command>,
) -> Option<oneshot::Sender<()>> {
    let mut unwritten: Vec<Change> = Vec::new();
    loop {
        // After something went wrong, there may be nothing else to wait for.
        let first = match unwritten.is_empty() {
            true => commands.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
            false => commands.recv_timeout(PAUSE),
        };
        let mut is_over = matches!(first, Err(mpsc::RecvTimeoutError::Disconnected));
        let mut closing = None;
        let until = Instant::now() + BATCH;
        let mut next = first.ok();
        let mut waiting = Vec::new();
        while let Some(command) = next.take() {
            match command {
                Command::Change(change) => unwritten.push(change),
                Command::Read(read) => {
                    write(connection, &mut unwritten);
                    read(connection);
                }
                Command::Flush(sender) => waiting.push(sender),
                Command::Close(sender) => {
                    is_over = true;
                    closing = Some(sender);
                    break;
                }
            }
            let left = until.saturating_duration_since(Instant::now());
            next = match waiting.is_empty() && !is_over {
                true => commands.recv_timeout(left).ok(),
                // Others may be waiting as well.
                false => commands.try_recv().ok(),
            };
        }
        let is_written = write(connection, &mut unwritten);
        for sender in waiting {
            let _ = sender.send(is_written);
        }
        if is_over {
            return closing;
        }
    }
}

/// All of it or nothing, in which case it is tried again later.
fn write(connection: &mut Connection, changes: &mut Vec<Change>) -> bool {
    if changes.is_empty() {
        return true;
    }
    let result = connection.transaction_with_behavior(TransactionBehavior::Immediate).and_then(
        |transaction| {
            for change in changes.iter() {
                change(&transaction)?;
            }
            transaction.commit()
        },
    );
    match result {
        Ok(()) => changes.clear(),
        Err(error) => tracing::warn!(%error, "cannot keep transfers, trying again"),
    }
    changes.is_empty()
}

/// Makes do without a file if there is no way to have one. Also returns whether nothing was left behind.
fn connect(folder: Option<&Path>) -> (Connection, bool) {
    if let Some(folder) = folder {
        match open(folder) {
            Ok(opened) => return opened,
            Err(error) => tracing::error!(%error, "transfers will be forgotten when the app ends"),
        }
    }
    let mut connection = Connection::open_in_memory().expect("there is enough memory");
    prepare(&mut connection).expect("an empty database works");
    (connection, false)
}

#[derive(Debug, thiserror::Error)]
enum Trouble {
    #[error("{0}")]
    Database(#[from] rusqlite::Error),
    #[error("{0}")]
    Io(#[from] io::Error),
    #[error("it is from a newer version ({0})")]
    Newer(i64),
    #[error("it is damaged: {0}")]
    Damaged(String),
}

fn open(folder: &Path) -> Result<(Connection, bool), Trouble> {
    make_private(folder)?;
    let file = folder.join(FILE);
    let set_aside = match open_file(&file) {
        Err(Trouble::Newer(version)) => format!("version {version}"),
        Err(Trouble::Damaged(reason)) => {
            tracing::error!(file = %file.display(), reason, "cannot make sense of it");
            "damaged".into()
        }
        result => return result.map(|connection| (connection, true)),
    };
    // It may be repairable, or of use to the version that it is from.
    let base = archive_base(folder, &set_aside);
    for suffix in ["", "-wal", "-shm"] {
        let from = folder.join(format!("{FILE}{suffix}"));
        let to = folder.join(format!("{base}{suffix}"));
        match fs::rename(&from, &to) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
    }
    open_file(&file).map(|connection| (connection, false))
}

fn archive_base(folder: &Path, label: &str) -> String {
    for number in 1u64.. {
        let base = match number {
            1 => format!("Transfers ({label}).db"),
            n => format!("Transfers ({label} {n}).db"),
        };
        let taken = ["", "-wal", "-shm"]
            .iter()
            .any(|suffix| fs::symlink_metadata(folder.join(format!("{base}{suffix}"))).is_ok());
        if !taken {
            return base;
        }
    }
    unreachable!()
}

/// Only for the user to read, as it says what they have on which server.
fn make_private(folder: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    let mut options = fs::OpenOptions::new();
    builder.recursive(true);
    options.append(true).create(true);
    #[cfg(unix)]
    {
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    }
    builder.create(folder)?;
    options.open(folder.join(FILE)).map(drop)
}

fn open_file(file: &Path) -> Result<Connection, Trouble> {
    let classify = |error: rusqlite::Error| match error.sqlite_error_code() {
        Some(rusqlite::ErrorCode::NotADatabase | rusqlite::ErrorCode::DatabaseCorrupt) => {
            Trouble::Damaged(error.to_string())
        }
        _ => error.into(),
    };
    let mut connection = Connection::open(file).map_err(classify)?;
    // Another Starport may have it, and two of them must not do the same things.
    connection.pragma_update(None, "locking_mode", "EXCLUSIVE").map_err(classify)?;
    connection.pragma_update(None, "journal_mode", "WAL").map_err(classify)?;
    connection.pragma_update(None, "synchronous", "FULL").map_err(classify)?;
    let state: Option<String> = connection
        .query_row("PRAGMA quick_check(1)", [], |row| row.get(0))
        .optional()
        .map_err(classify)?;
    if let Some(problem) = state.filter(|state| state != "ok") {
        return Err(Trouble::Damaged(problem));
    }
    prepare(&mut connection).map_err(|trouble| match trouble {
        Trouble::Database(error) => classify(error),
        trouble => trouble,
    })?;
    Ok(connection)
}

/// Brings it to the latest version.
fn prepare(connection: &mut Connection) -> Result<(), Trouble> {
    connection.pragma_update(None, "foreign_keys", true)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version: i64 = transaction.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    let steps = usize::try_from(version).ok().and_then(|version| STEPS.get(version..));
    let Some(steps) = steps else { return Err(Trouble::Newer(version)) };
    for step in steps {
        transaction.execute_batch(step)?;
    }
    transaction.pragma_update(None, "user_version", VERSION)?;
    transaction.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn transfer(id: i64) -> TransferRecord {
        TransferRecord { id, details: format!("details of {id}"), ..Default::default() }
    }

    fn item(id: i64, transfer: i64) -> ItemRecord {
        ItemRecord {
            id,
            transfer,
            work: "work".into(),
            state: "state".into(),
            ..Default::default()
        }
    }

    fn file(key: &str) -> Note {
        Note { kind: NoteKind::File, key: key.into(), value: Some(b"done".to_vec()) }
    }

    #[tokio::test]
    async fn everything_is_there_the_next_time() {
        let folder = tempfile::tempdir().unwrap();
        {
            let store = Store::open(Some(folder.path().into()));
            for id in [1, 2] {
                store.save_transfer(transfer(id));
                store.save_item(item(id * 10, id));
                store.add_baggage(id as u64, "/staged".into());
            }
            for key in ["b", "a", "c"] {
                store.note(10, file(key));
            }
            store.note(10, Note { value: None, ..file("c") });
            store.note(20, file("x"));
            // Nobody has to care about the order in which things end.
            store.remove_transfer(2);
            store.save_item(item(20, 2));
            store.note(20, file("y"));
            assert!(store.flush().await);
        }
        let store = Store::open(Some(folder.path().into()));
        let saved = store.load().await;
        let expected = TransferRecord { baggage: vec!["/staged".into()], ..transfer(1) };
        assert_eq!(saved.transfers, [expected]);
        assert_eq!(saved.items, [item(10, 1)]);
        assert_eq!(store.baggage().await.unwrap(), ["/staged"]);
        assert_eq!(store.files(10, 0, 9).await, [b"a", b"b"]);
        assert_eq!(store.files(10, 1, 9).await, [b"b"]);
        assert!(store.notes(20).await.is_empty());
    }

    #[tokio::test]
    async fn what_cannot_be_read_is_put_out_of_the_way() {
        let folder = tempfile::tempdir().unwrap();
        fs::write(folder.path().join(FILE), "this is not a database, but long enough").unwrap();
        let store = Store::open(Some(folder.path().into()));
        store.save_transfer(transfer(1));
        assert!(store.flush().await);
        assert_eq!(store.load().await.transfers.len(), 1);
        // Who knows what the old one needs.
        assert_eq!(store.baggage().await, None);
        drop(store);
        assert!(folder.path().join("Transfers (damaged).db").exists());

        // From the future.
        until_unlocked(folder.path(), |db| db.pragma_update(None, "user_version", 99)).await;
        let store = Store::open(Some(folder.path().into()));
        assert!(store.load().await.transfers.is_empty());
        let aside = Connection::open(folder.path().join("Transfers (version 99).db")).unwrap();
        let count: i64 =
            aside.query_row("SELECT count(*) FROM transfers", [], |row| row.get(0)).unwrap();
        assert_eq!(count, 1);
    }

    /// The thread takes a moment to end.
    async fn until_unlocked(folder: &Path, work: impl Fn(&Connection) -> rusqlite::Result<()>) {
        for _ in 0..200 {
            if Connection::open(folder.join(FILE)).and_then(|db| work(&db)).is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("it stays locked");
    }

    #[tokio::test]
    async fn repeated_recovery_preserves_every_archive() {
        let folder = tempfile::tempdir().unwrap();
        let first = b"first corrupt database, long enough to fail";
        let second = b"second corrupt database, also long enough";
        fs::write(folder.path().join(FILE), first).unwrap();
        let store = Store::open(Some(folder.path().into()));
        assert!(store.load().await.transfers.is_empty());
        store.close().await;

        fs::write(folder.path().join(FILE), second).unwrap();
        let store = Store::open(Some(folder.path().into()));
        assert!(store.load().await.transfers.is_empty());
        store.close().await;

        assert_eq!(fs::read(folder.path().join("Transfers (damaged).db")).unwrap(), first);
        assert_eq!(fs::read(folder.path().join("Transfers (damaged 2).db")).unwrap(), second);
    }

    #[tokio::test]
    async fn give_up_rolls_back_the_whole_batch_on_failure() {
        let store = Store::open(None);
        store.save_transfer(transfer(1));
        store.save_item(item(10, 1));
        store.save_item(item(20, 1));
        let local_part =
            Part::Local { path: "partial.part".into(), version: "v".into(), ranges: vec![(0, 1)] }
                .to_bytes(Path::new(""));
        let remote = |path: &str| {
            Part::Remote {
                path: starport_core::RemotePath::new(path),
                target: starport_core::RemotePath::new(b"/target".to_vec()),
                version: "v".into(),
                arrived: 1,
            }
            .to_bytes(Path::new(""))
        };
        let (remote_part_1, remote_part_2) = (remote("/a.part"), remote("/b.part"));
        store.note(
            10,
            Note { kind: NoteKind::Part, key: b"local".to_vec(), value: Some(local_part.clone()) },
        );
        store.note(
            10,
            Note {
                kind: NoteKind::Part,
                key: b"remote".to_vec(),
                value: Some(remote_part_1.clone()),
            },
        );
        store.note(
            20,
            Note {
                kind: NoteKind::Part,
                key: b"remote".to_vec(),
                value: Some(remote_part_2.clone()),
            },
        );
        store.change(|db| {
            db.execute_batch(
                "CREATE TRIGGER fail_second_item BEFORE DELETE ON notes WHEN OLD.item = 20
                 BEGIN SELECT RAISE(ABORT, 'simulated failure'); END;",
            )
        });
        assert!(store.flush().await);

        // Failing on item 20 must roll back item 10's leftover insert and note deletion too.
        assert!(store.give_up(vec![10, 20], "srv".into()).await.is_empty());
        assert!(store.leftovers().await.is_empty());
        assert_eq!(store.notes(10).await.len(), 2);
        assert_eq!(store.notes(20).await.len(), 1);

        // Once the error condition is gone, the whole batch succeeds atomically.
        store.change(|db| db.execute_batch("DROP TRIGGER fail_second_item;"));
        assert!(store.flush().await);
        let local = store.give_up(vec![10, 20], "srv".into()).await;
        assert_eq!(local, vec![(10, local_part)]);
        let leftovers = store.leftovers().await;
        assert_eq!(leftovers.len(), 2);
        assert!(store.notes(10).await.is_empty());
        assert!(store.notes(20).await.is_empty());
    }

    #[tokio::test]
    async fn only_one_has_the_file() {
        let folder = tempfile::tempdir().unwrap();
        let first = Store::open(Some(folder.path().into()));
        first.save_transfer(transfer(1));
        assert!(first.flush().await);
        let second = Store::open(Some(folder.path().into()));
        assert!(second.load().await.transfers.is_empty());
        second.save_transfer(transfer(2));
        assert!(second.flush().await);
        assert_eq!(first.load().await.transfers.len(), 1);
    }
}
