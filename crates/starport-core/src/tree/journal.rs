//! What a transfer writes down, so that it can go on after the app has ended, in whatever way.
//!
//! What is written down is only ever about what has happened already. So if the last of it is missing,
//! some of it is looked at again, and nothing is taken to be done that is not.

use std::{
    collections::HashMap,
    fmt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::SystemTime,
};

use async_trait::async_trait;
use data_encoding::BASE64;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{Existing, copy_ledger::is_settled, place::replaceable};
use crate::{
    Error, ErrorKind, Expect, Fingerprint, RemotePath, Result, Session, remote::named_temporary,
    transfer::retry,
};

/// What a [`Note`] is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NoteKind {
    /// Work has begun, so what is there may be ours.
    Begun,
    /// Where everything goes, now that a name has been chosen.
    Root,
    /// Which version of a file the user has agreed to replace.
    Replaces,
    /// A file that is done.
    File,
    /// A folder that was made for a copy, or was there already.
    Folder,
    /// Everything was copied, and what is left is to delete the original.
    Copied,
    /// What there is of a file that is on its way.
    Part,
}

const KINDS: [NoteKind; 7] = [
    NoteKind::Begun,
    NoteKind::Root,
    NoteKind::Replaces,
    NoteKind::File,
    NoteKind::Folder,
    NoteKind::Copied,
    NoteKind::Part,
];

impl NoteKind {
    /// Never changes, as it is kept.
    pub fn number(self) -> u8 {
        KINDS.iter().position(|kind| *kind == self).unwrap_or_default() as u8
    }

    /// `None` for what only newer versions know about.
    pub fn from_number(number: u8) -> Option<Self> {
        KINDS.get(usize::from(number)).copied()
    }
}

/// One thing to remember. It takes the place of an earlier one of the same kind with the same key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    pub kind: NoteKind,
    pub key: Vec<u8>,
    /// `None` to forget it.
    pub value: Option<Vec<u8>>,
}

/// Keeps notes for longer than the app is running.
#[async_trait]
pub trait Journal: fmt::Debug + Send + Sync + 'static {
    /// Called in the middle of everything, so it must not take long. Later notes must never be kept
    /// without the earlier ones.
    fn note(&self, note: Note);

    /// Whether somebody will want to go on with what is not finished. Not if the user has cancelled it,
    /// and then nothing should be left of it.
    fn will_go_on(&self) -> bool;

    /// Waits until all notes so far would survive a crash. Called before things for which it matters that
    /// they are only done once, such as filling a new folder.
    async fn written(&self) {}
}

pub(super) fn to_text(bytes: &[u8]) -> Value {
    BASE64.encode(bytes).into()
}

pub(super) fn from_text(value: &Value) -> Option<Vec<u8>> {
    BASE64.decode(value.as_str()?.as_bytes()).ok()
}

pub(super) fn path_bytes(path: &Path) -> Vec<u8> {
    path.as_os_str().as_encoded_bytes().to_vec()
}

#[cfg(unix)]
pub(super) fn path_from(bytes: Vec<u8>) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
    std::ffi::OsString::from_vec(bytes).into()
}

/// Names that are not Unicode are rare there, and what cannot be found is transferred again.
#[cfg(not(unix))]
pub(super) fn path_from(bytes: Vec<u8>) -> PathBuf {
    String::from_utf8_lossy(&bytes).into_owned().into()
}

/// What there is of a file that is on its way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Part {
    /// Of a download, next to where it is going to be.
    Local {
        path: PathBuf,
        version: String,
        /// Which bytes of it are there, in order, each from the first up to but not including the last.
        ranges: Vec<(u64, u64)>,
    },
    /// Of an upload, next to where it is going to be.
    Remote {
        path: RemotePath,
        target: RemotePath,
        version: String,
        /// How many bytes have arrived for sure.
        arrived: u64,
    },
    /// Of an upload to object storage, which nobody can see, but which costs money.
    Pieces {
        target: RemotePath,
        version: String,
        id: String,
        size: u64,
        /// One for each piece, in order. `None` for those that have not arrived.
        tags: Vec<Option<String>>,
    },
}

impl Part {
    /// `base` is the folder that paths on this computer are relative to.
    pub fn to_bytes(&self, base: &Path) -> Vec<u8> {
        let value = match self {
            Self::Local { path, version, ranges } => json!({
                "local": to_text(&path.to_bytes(base)), "version": version, "ranges": ranges,
            }),
            Self::Remote { path, target, version, arrived } => json!({
                "remote": to_text(path.as_bytes()), "target": to_text(target.as_bytes()),
                "version": version, "arrived": arrived,
            }),
            Self::Pieces { target, version, id, size, tags } => json!({
                "upload": id, "target": to_text(target.as_bytes()), "version": version,
                "size": size, "tags": tags,
            }),
        };
        value.to_string().into_bytes()
    }

    pub fn from_bytes(bytes: &[u8], base: &Path) -> Option<Self> {
        let value: Value = serde_json::from_slice(bytes).ok()?;
        let version = value["version"].as_str()?.to_owned();
        let remote = |name: &str| Some(RemotePath::new(from_text(&value[name])?));
        if value["local"].is_string() {
            let pair = |range: &Value| Some((range[0].as_u64()?, range[1].as_u64()?));
            let ranges: Option<Vec<_>> = value["ranges"].as_array()?.iter().map(pair).collect();
            return Some(Self::Local {
                path: PathBuf::from_bytes(from_text(&value["local"])?, base),
                version,
                ranges: ranges?,
            });
        }
        if value["remote"].is_string() {
            return Some(Self::Remote {
                path: remote("remote")?,
                target: remote("target")?,
                version,
                arrived: value["arrived"].as_u64()?,
            });
        }
        Some(Self::Pieces {
            target: remote("target")?,
            version,
            id: value["upload"].as_str()?.to_owned(),
            size: value["size"].as_u64()?,
            tags: value["tags"]
                .as_array()?
                .iter()
                .map(|tag| tag.as_str().map(ToOwned::to_owned))
                .collect(),
        })
    }

    /// Whether it takes the server to get rid of it.
    pub fn is_remote(&self) -> bool {
        !matches!(self, Self::Local { .. })
    }

    /// Gets rid of it. It is fine if it is gone already.
    pub async fn discard(&self, session: Option<&Session>) -> Result<()> {
        let result = match (self, session) {
            (Self::Local { path, .. }, _) => match tokio::fs::remove_file(path).await {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    Err(Error::local(path.display(), error))
                }
                _ => Ok(()),
            },
            (Self::Remote { path, target, .. }, Some(session)) => {
                crate::transfer::discard_upload(session, path, target).await
            }
            (Self::Pieces { target, id, .. }, Some(session)) => {
                session.discard_pieces(target, id).await
            }
            (_, None) => Err(Error::new(ErrorKind::Unreachable, "not connected")),
        };
        match result {
            Err(error) if error.kind == ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }
}

/// A file that is done.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Done<D> {
    pub destination: D,
    /// Of the original, from before it was read. Without one there is no telling whether it has changed.
    pub source: Option<Fingerprint>,
    /// Of what was stored, if that is known.
    pub stored: Option<Fingerprint>,
}

/// Paths that can be written down. Those on this computer are relative to `base` where possible, as
/// phones move the folders of apps around when they are updated.
pub(super) trait Place: Sized {
    fn to_bytes(&self, base: &Path) -> Vec<u8>;
    fn from_bytes(bytes: Vec<u8>, base: &Path) -> Self;
}

impl Place for PathBuf {
    fn to_bytes(&self, base: &Path) -> Vec<u8> {
        path_bytes(self.strip_prefix(base).unwrap_or(self))
    }
    fn from_bytes(bytes: Vec<u8>, base: &Path) -> Self {
        // An absolute path stays what it is.
        base.join(path_from(bytes))
    }
}

impl Place for RemotePath {
    fn to_bytes(&self, _: &Path) -> Vec<u8> {
        self.as_bytes().to_vec()
    }
    fn from_bytes(bytes: Vec<u8>, _: &Path) -> Self {
        Self::new(bytes)
    }
}

pub(super) fn version_text(version: Option<&Fingerprint>) -> Value {
    version.map(ToString::to_string).into()
}

pub(super) fn version_from(value: &Value) -> Option<Fingerprint> {
    value.as_str()?.parse().ok()
}

impl<D: Place> Done<D> {
    pub(super) fn to_bytes(&self, base: &Path) -> Vec<u8> {
        json!([
            to_text(&self.destination.to_bytes(base)),
            version_text(self.source.as_ref()),
            version_text(self.stored.as_ref()),
        ])
        .to_string()
        .into_bytes()
    }

    pub(super) fn from_bytes(bytes: &[u8], base: &Path) -> Option<Self> {
        let value: Value = serde_json::from_slice(bytes).ok()?;
        Some(Self {
            destination: D::from_bytes(from_text(&value[0])?, base),
            source: version_from(&value[1]),
            stored: version_from(&value[2]),
        })
    }
}

/// What a ledger has in common with others: whom to tell, and what is there of files that are on their
/// way.
#[derive(Debug, Default)]
pub(super) struct Log {
    journal: Option<Arc<dyn Journal>>,
    /// Makes the names of temporary files ones that nobody else has, and that are found again.
    seed: u64,
    /// What paths on this computer are relative to.
    pub(super) base: PathBuf,
    has_begun: AtomicBool,
    parts: Mutex<HashMap<Vec<u8>, Part>>,
    /// Who is working on each of them. Somebody who is still busy writing down what an earlier try did
    /// must not say that about what is there now.
    claims: Mutex<HashMap<Vec<u8>, u64>>,
    replaces: Mutex<Option<Option<Fingerprint>>>,
}

impl Log {
    pub(super) fn new(journal: Arc<dyn Journal>, seed: u64, base: &Path) -> Self {
        Self { journal: Some(journal), seed, base: base.into(), ..Self::default() }
    }

    pub(super) fn is_kept(&self) -> bool {
        self.journal.is_some()
    }

    pub(super) async fn written(&self) {
        if let Some(journal) = &self.journal {
            journal.written().await;
        }
    }

    /// `value` is only worked out if there is a point to it.
    pub(super) fn note(&self, kind: NoteKind, key: &[u8], value: impl FnOnce() -> Option<Vec<u8>>) {
        if let Some(journal) = &self.journal {
            journal.note(Note { kind, key: key.to_vec(), value: value() });
        }
    }

    /// Takes in what is not particular to one kind of ledger. Returns whether it was that.
    pub(super) fn restore(&mut self, note: &Note) -> bool {
        let Some(value) = &note.value else { return true };
        match note.kind {
            NoteKind::Begun => self.has_begun.store(true, Relaxed),
            NoteKind::Part => {
                if let Some(part) = Part::from_bytes(value, &self.base) {
                    self.parts.lock().unwrap().insert(note.key.clone(), part);
                }
            }
            NoteKind::Replaces => {
                let text = String::from_utf8_lossy(value);
                *self.replaces.lock().unwrap() = Some(text.parse().ok());
            }
            _ => return false,
        }
        true
    }

    /// Returns whether it had begun before, so that what is there may be ours. Without a journal, nobody
    /// has been away in the meantime, and it is always as if it had not.
    pub(super) fn begin(&self) -> bool {
        if !self.is_kept() {
            return false;
        }
        let was_begun = self.has_begun.swap(true, Relaxed);
        if !was_begun {
            self.note(NoteKind::Begun, b"", || Some(Vec::new()));
        }
        was_begun
    }

    /// What the user has agreed to replace. `None` if that was not written down.
    pub(super) fn replaces(&self) -> Option<Option<Fingerprint>> {
        *self.replaces.lock().unwrap()
    }

    /// `None` if there was nothing in the way.
    pub(super) fn will_replace(&self, version: Option<Fingerprint>) {
        *self.replaces.lock().unwrap() = Some(version);
        self.note(NoteKind::Replaces, b"", || {
            Some(version.map(|version| version.to_string()).unwrap_or_default().into_bytes())
        });
    }

    fn set_part(&self, key: &[u8], part: Part) {
        self.note(NoteKind::Part, key, || Some(part.to_bytes(&self.base)));
        self.parts.lock().unwrap().insert(key.to_vec(), part);
    }

    fn forget_part(&self, key: &[u8]) {
        if self.parts.lock().unwrap().remove(key).is_some() {
            self.note(NoteKind::Part, key, || None);
        }
    }

    /// For one file. `None` if there is no journal, so that nothing is left behind.
    pub(super) fn trail(self: &Arc<Self>, key: &[u8], is_again: bool) -> Option<Trail> {
        self.is_kept().then(|| Trail { log: self.clone(), key: key.into(), is_again })
    }
}

/// What a single file may replace, given what the user has agreed to. That was about what was there at the
/// time, and nobody may have been looking since.
pub(super) async fn agreed(
    session: &Session,
    target: &RemotePath,
    existing: Existing,
    is_again: bool,
    log: &Log,
) -> Result<Expect> {
    if existing != Existing::Replace || !log.is_kept() {
        return Ok(replaceable(existing));
    }
    if is_again {
        return Ok(match log.replaces() {
            Some(Some(version)) => Expect::Unchanged(version),
            _ => Expect::Absent,
        });
    }
    match retry(session, || session.fingerprint(target)).await {
        Ok(version) => log.will_replace(Some(version)),
        Err(error) if error.kind == ErrorKind::NotFound => log.will_replace(None),
        Err(error) if error.is_transient() => return Err(error),
        // Whoever stores the file says what is wrong.
        Err(_) => {}
    }
    Ok(Expect::Anything)
}

/// The same, once it turns out that there is something else now.
pub(super) fn not_agreed(mut error: Error, existing: Existing, is_again: bool) -> Error {
    if is_again && existing == Existing::Replace && error.kind == ErrorKind::RemoteChanged {
        error.kind = ErrorKind::AlreadyExists;
    }
    error
}

/// What it takes to go on with one file later.
#[derive(Debug, Clone)]
pub struct Trail {
    log: Arc<Log>,
    key: Arc<[u8]>,
    /// An earlier try may have stored the file without us hearing of it.
    pub(crate) is_again: bool,
}

impl Trail {
    pub(crate) fn part(&self) -> Option<Part> {
        self.log.parts.lock().unwrap().get(&*self.key).cloned()
    }

    pub(crate) fn keep(&self, part: Part) {
        self.log.set_part(&self.key, part);
    }

    pub(crate) fn forget(&self) {
        self.log.forget_part(&self.key);
    }

    /// Returns what [`keep_as`](Self::keep_as) takes, until somebody else claims it.
    pub(crate) fn claim(&self) -> u64 {
        let mut claims = self.log.claims.lock().unwrap();
        let claim = claims.entry(self.key.to_vec()).or_default();
        *claim += 1;
        *claim
    }

    pub(crate) fn keep_as(&self, claim: u64, part: Part) {
        let claims = self.log.claims.lock().unwrap();
        if claims.get(&*self.key) == Some(&claim) {
            self.log.set_part(&self.key, part);
        }
    }

    pub(crate) fn will_go_on(&self) -> bool {
        self.log.journal.as_ref().is_some_and(|journal| journal.will_go_on())
    }

    /// Always the same for the same `version` of the same file.
    pub(crate) fn temporary_name(
        &self,
        target: &RemotePath,
        version: &str,
        purpose: &str,
    ) -> Vec<u8> {
        let mut hash = Sha256::new();
        hash.update(self.log.seed.to_le_bytes());
        for part in [&*self.key, target.as_bytes(), version.as_bytes()] {
            hash.update((part.len() as u64).to_le_bytes());
            hash.update(part);
        }
        let hash = hash.finalize();
        named_temporary(target, purpose, u32::from_le_bytes([hash[0], hash[1], hash[2], hash[3]]))
    }
}

/// Whether going on with this version later is safe, because any change until then will show.
pub(crate) fn is_lasting(version: &Fingerprint) -> bool {
    version.size.is_some() && is_settled(version, SystemTime::now())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Remembers everything, like a real one does.
    #[derive(Debug, Default)]
    pub(crate) struct Memory {
        pub(crate) notes: Mutex<HashMap<(NoteKind, Vec<u8>), Vec<u8>>>,
        pub(crate) is_cancelled: AtomicBool,
    }

    impl Journal for Memory {
        fn note(&self, note: Note) {
            let mut notes = self.notes.lock().unwrap();
            match note.value {
                Some(value) => notes.insert((note.kind, note.key), value),
                None => notes.remove(&(note.kind, note.key)),
            };
        }
        fn will_go_on(&self) -> bool {
            !self.is_cancelled.load(Relaxed)
        }
    }

    #[test]
    fn parts_survive_being_written_down() {
        let version = "1@2".to_owned();
        let target = RemotePath::new(b"/caf\xe9".to_vec());
        for part in [
            Part::Local {
                path: "/a/b".into(),
                version: version.clone(),
                ranges: vec![(0, 5), (9, 12)],
            },
            Part::Remote {
                path: "/x".into(),
                target: target.clone(),
                version: version.clone(),
                arrived: 7,
            },
            Part::Pieces {
                target,
                version,
                id: "id".into(),
                size: 8,
                tags: vec![Some("\"a\"".into()), None],
            },
        ] {
            let kept = part.to_bytes(Path::new("/a"));
            assert_eq!(Part::from_bytes(&kept, Path::new("/a")), Some(part.clone()));
            // The app has moved, and everything with it.
            let moved = Part::from_bytes(&kept, Path::new("/new")).unwrap();
            match (part, moved) {
                (Part::Local { .. }, Part::Local { path, .. }) => {
                    assert_eq!(path, Path::new("/new/b"));
                }
                (part, moved) => assert_eq!(part, moved),
            }
        }
        assert_eq!(Part::from_bytes(b"{}", Path::new("")), None);
        assert_eq!(Part::from_bytes(b"nonsense", Path::new("")), None);
        for kind in KINDS {
            assert_eq!(NoteKind::from_number(kind.number()), Some(kind));
        }
        assert_eq!(NoteKind::from_number(200), None);
    }

    #[test]
    fn temporary_names_are_found_again_but_are_nobody_elses() {
        let log = |seed| Arc::new(Log::new(Arc::new(Memory::default()), seed, Path::new("/")));
        let name = |seed, key: &[u8], target: &str| {
            log(seed).trail(key, false).unwrap().temporary_name(&target.into(), "", "part")
        };
        assert_eq!(name(1, b"a", "/x"), name(1, b"a", "/x"));
        assert_ne!(name(1, b"a", "/x"), name(2, b"a", "/x"));
        assert_ne!(name(1, b"a", "/x"), name(1, b"b", "/x"));
        assert_ne!(name(1, b"a", "/a/x"), name(1, b"a", "/b/x"));
        assert!(crate::is_temporary_name(&name(1, b"a", "/x")));
    }
}
