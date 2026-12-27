//! What transfers look like where they are kept. Never contains secrets: servers are only referred to, and
//! whoever connects to them has to find out for themselves how to log in.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, percent_encode};
use serde::{Deserialize, Serialize};
use starport_core::{EntryKind, Error, ErrorKind, Existing, Problem, RemotePath, Totals};

use super::{Direction, ServerRef};
use crate::{Resolution, State, Work, transfer::ClientLink};

#[derive(Debug, Default)]
pub(crate) struct Saved {
    pub transfers: Vec<TransferRecord>,
    pub items: Vec<ItemRecord>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct TransferRecord {
    pub id: i64,
    pub position: i64,
    pub is_prioritized: bool,
    pub phase: i64,
    /// In seconds since 1970.
    pub ended: Option<i64>,
    pub details: String,
    pub baggage: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct ItemRecord {
    pub id: i64,
    pub transfer: i64,
    pub number: i64,
    pub work: String,
    pub has_begun: bool,
    pub state: String,
}

pub(crate) struct LeftoverRecord {
    pub id: i64,
    pub server: String,
    pub part: Vec<u8>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Details {
    pub direction: Direction,
    pub place: String,
    pub server: ServerRef,
    pub source: Option<ServerRef>,
    /// What the user has decided about everything that exists.
    pub answer: Option<Resolution>,
}

/// Folders that the system may move to another place between two launches, which phones do with those of
/// apps. Paths in them are kept without that part.
#[derive(Debug, Clone, Default)]
pub struct Roots(pub Vec<(String, PathBuf)>);

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LocalPath {
    root: Option<String>,
    path: String,
}

/// As names need not be text.
fn encode(bytes: &[u8]) -> String {
    percent_encode(bytes, NON_ALPHANUMERIC).to_string()
}

fn decode(text: &str) -> Vec<u8> {
    percent_decode_str(text).collect()
}

fn remote(path: &RemotePath) -> String {
    encode(path.as_bytes())
}

fn remote_from(text: &str) -> RemotePath {
    RemotePath::new(decode(text))
}

impl Roots {
    fn save(&self, path: &Path) -> LocalPath {
        let inside = |(name, root): &(String, PathBuf)| {
            Some((name.clone(), path.strip_prefix(root).ok()?.to_owned()))
        };
        let (root, path) = match self.0.iter().find_map(inside) {
            Some((name, path)) => (Some(name), path),
            None => (None, path.to_owned()),
        };
        LocalPath { root, path: encode(path.as_os_str().as_encoded_bytes()) }
    }

    fn restore(&self, saved: &LocalPath) -> PathBuf {
        let path = path_from(decode(&saved.path));
        let root = self.0.iter().find(|(name, _)| Some(name) == saved.root.as_ref());
        root.map_or(path.clone(), |(_, root)| root.join(path))
    }

    pub(crate) fn text(&self, path: &Path) -> String {
        serde_json::to_string(&self.save(path)).unwrap_or_default()
    }

    pub(crate) fn path(&self, text: &str) -> Option<PathBuf> {
        Some(self.restore(&serde_json::from_str(text).ok()?))
    }
}

#[cfg(unix)]
fn path_from(bytes: Vec<u8>) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
    std::ffi::OsString::from_vec(bytes).into()
}

/// Names that are not Unicode are rare there, and will not be found.
#[cfg(not(unix))]
fn path_from(bytes: Vec<u8>) -> PathBuf {
    String::from_utf8_lossy(&bytes).into_owned().into()
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ItemDetails {
    pub name: String,
    pub is_folder: bool,
    pub seed: u64,
    existing: Rule,
    #[serde(flatten)]
    work: WorkRecord,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Rule {
    Fail,
    KeepBoth,
    Replace,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Kind {
    File,
    Folder,
    Link,
    Other,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "work", rename_all = "camelCase", rename_all_fields = "camelCase")]
enum WorkRecord {
    Download { remote: String, kind: Kind, local: LocalPath },
    Upload { local: LocalPath, folder: String },
    Copy { path: String, kind: Kind, folder: String, is_move: bool },
}

const RULES: [(Existing, Rule); 3] = [
    (Existing::Fail, Rule::Fail),
    (Existing::KeepBoth, Rule::KeepBoth),
    (Existing::Replace, Rule::Replace),
];

impl From<EntryKind> for Kind {
    fn from(kind: EntryKind) -> Self {
        match kind {
            EntryKind::File => Self::File,
            EntryKind::Directory => Self::Folder,
            EntryKind::Symlink => Self::Link,
            EntryKind::Other => Self::Other,
        }
    }
}

impl From<Kind> for EntryKind {
    fn from(kind: Kind) -> Self {
        match kind {
            Kind::File => Self::File,
            Kind::Folder => Self::Directory,
            Kind::Link => Self::Symlink,
            Kind::Other => Self::Other,
        }
    }
}

impl ItemDetails {
    /// `None` for what is not to be kept: deleting something is not to happen at a time when nobody expects
    /// it, and others do not wait for a file that they have asked for until the app is started again.
    pub fn new(name: &str, is_folder: bool, seed: u64, work: &Work, roots: &Roots) -> Option<Self> {
        let record = match work {
            Work::Download { remote: path, kind, local, .. } => WorkRecord::Download {
                remote: remote(path),
                kind: (*kind).into(),
                local: roots.save(local),
            },
            Work::Upload { local, folder, .. } => {
                WorkRecord::Upload { local: roots.save(local), folder: remote(folder) }
            }
            Work::Copy { path, kind, folder, is_move, .. } => WorkRecord::Copy {
                path: remote(path),
                kind: (*kind).into(),
                folder: remote(folder),
                is_move: *is_move,
            },
            Work::Delete { .. } | Work::Fetch { .. } => return None,
        };
        let existing = RULES.iter().find(|(rule, _)| Some(*rule) == work.existing())?.1;
        Some(Self { name: name.into(), is_folder, seed, existing, work: record })
    }

    pub fn work(&self, roots: &Roots, source: &ClientLink) -> Work {
        let existing = match self.existing {
            Rule::Fail => Existing::Fail,
            Rule::KeepBoth => Existing::KeepBoth,
            Rule::Replace => Existing::Replace,
        };
        match &self.work {
            WorkRecord::Download { remote, kind, local } => Work::Download {
                remote: remote_from(remote),
                kind: (*kind).into(),
                local: roots.restore(local),
                existing,
            },
            WorkRecord::Upload { local, folder } => {
                Work::Upload { local: roots.restore(local), folder: remote_from(folder), existing }
            }
            WorkRecord::Copy { path, kind, folder, is_move } => Work::Copy {
                from: source.clone(),
                path: remote_from(path),
                kind: (*kind).into(),
                folder: remote_from(folder),
                existing,
                is_move: *is_move,
            },
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Trouble {
    /// Only for problems with some of a folder.
    #[serde(default)]
    path: String,
    kind: String,
    message: String,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "camelCase")]
enum Outcome {
    /// Not over yet, whatever it was doing.
    Open,
    Done {
        saved: Option<LocalPath>,
        problems: Vec<Trouble>,
    },
    Skipped,
    Cancelled,
    Failed {
        error: Trouble,
    },
}

#[derive(Serialize, Deserialize)]
struct StateRecord {
    #[serde(flatten)]
    outcome: Outcome,
    totals: [u64; 4],
}

/// Of a folder with thousands of files that cannot be read, nobody goes through all of them.
const MOST_PROBLEMS: usize = 1000;

const KINDS: [ErrorKind; 18] = [
    ErrorKind::NotFound,
    ErrorKind::PermissionDenied,
    ErrorKind::AlreadyExists,
    ErrorKind::NotEmpty,
    ErrorKind::Unsupported,
    ErrorKind::AuthenticationFailed,
    ErrorKind::Untrusted,
    ErrorKind::Cancelled,
    ErrorKind::Unreachable,
    ErrorKind::ConnectionLost,
    ErrorKind::TimedOut,
    ErrorKind::RemoteChanged,
    ErrorKind::LocalChanged,
    ErrorKind::LocalIo,
    ErrorKind::NoSpace,
    ErrorKind::TooLarge,
    ErrorKind::InvalidInput,
    ErrorKind::Server,
];

impl Trouble {
    fn new(path: &str, error: &Error) -> Self {
        let kind = format!("{:?}", error.kind);
        Self { path: path.into(), kind, message: error.message.clone() }
    }

    fn error(&self) -> Error {
        let kind = KINDS.into_iter().find(|kind| format!("{kind:?}") == self.kind);
        Error::new(kind.unwrap_or(ErrorKind::Server), self.message.clone())
    }
}

pub(crate) fn state_text(state: &State, totals: &Totals, roots: &Roots) -> String {
    let outcome = match state {
        State::Waiting | State::Running | State::Interrupted => Outcome::Open,
        State::Done { saved, problems } => Outcome::Done {
            saved: saved.as_ref().map(|path| roots.save(path)),
            problems: problems
                .iter()
                .take(MOST_PROBLEMS)
                .map(|problem| Trouble::new(&problem.path, &problem.error))
                .collect(),
        },
        State::Skipped => Outcome::Skipped,
        State::Cancelled => Outcome::Cancelled,
        State::Failed(error) => Outcome::Failed { error: Trouble::new("", error) },
    };
    let record = StateRecord {
        outcome,
        totals: [totals.files, totals.files_done, totals.bytes, totals.bytes_done],
    };
    serde_json::to_string(&record).unwrap_or_default()
}

/// Whatever was going on is interrupted now.
pub(crate) fn state_from(text: &str, has_begun: bool, roots: &Roots) -> Option<(State, Totals)> {
    let StateRecord { outcome, totals: [files, files_done, bytes, bytes_done] } =
        serde_json::from_str(text).ok()?;
    let state = match outcome {
        Outcome::Open if has_begun => State::Interrupted,
        Outcome::Open => State::Waiting,
        Outcome::Done { saved, problems } => State::Done {
            saved: saved.map(|path| roots.restore(&path)),
            problems: Arc::new(
                problems
                    .iter()
                    .map(|problem| Problem { path: problem.path.clone(), error: problem.error() })
                    .collect(),
            ),
        },
        Outcome::Skipped => State::Skipped,
        Outcome::Cancelled => State::Cancelled,
        Outcome::Failed { error } => State::Failed(error.error()),
    };
    Some((state, Totals { files, files_done, bytes, bytes_done, counted: files > 0 }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_survives_being_kept_even_if_folders_move() {
        let then = Roots(vec![("files".into(), "/container/1".into())]);
        let now = Roots(vec![("files".into(), "/container/2".into())]);
        let name = RemotePath::new(b"/caf\xe9".to_vec());
        let download = Work::Download {
            remote: name.clone(),
            kind: EntryKind::Directory,
            local: "/container/1/a b".into(),
            existing: Existing::KeepBoth,
        };
        let details = ItemDetails::new("a", true, 5, &download, &then).unwrap();
        let text = serde_json::to_string(&details).unwrap();
        let details: ItemDetails = serde_json::from_str(&text).unwrap();
        let work = details.work(&now, &ClientLink::default());
        let Work::Download { remote, kind, local, existing } = work else { panic!() };
        assert_eq!((remote, kind), (name.clone(), EntryKind::Directory));
        assert_eq!((local, existing), ("/container/2/a b".into(), Existing::KeepBoth));

        let upload = Work::Upload {
            local: "/elsewhere".into(),
            folder: name.clone(),
            existing: Existing::Replace,
        };
        let details = ItemDetails::new("a", false, 5, &upload, &then).unwrap();
        let Work::Upload { local, .. } = details.work(&now, &ClientLink::default()) else {
            panic!()
        };
        assert_eq!(local, PathBuf::from("/elsewhere"));
        let delete = Work::Delete { path: name, kind: EntryKind::File };
        assert!(ItemDetails::new("a", false, 5, &delete, &then).is_none());
    }

    #[test]
    fn states_survive_being_kept() {
        let roots = Roots::default();
        let totals = Totals { files: 3, files_done: 2, bytes: 9, bytes_done: 5, counted: true };
        let back = |state: State, has_begun| {
            let (state, found) =
                state_from(&state_text(&state, &totals, &roots), has_begun, &roots).unwrap();
            assert_eq!(found, totals);
            state
        };
        assert!(matches!(back(State::Running, true), State::Interrupted));
        assert!(matches!(back(State::Waiting, false), State::Waiting));
        assert!(matches!(back(State::Cancelled, true), State::Cancelled));
        for kind in KINDS {
            let State::Failed(error) = back(State::Failed(Error::new(kind, "no")), true) else {
                panic!()
            };
            assert_eq!((error.kind, &*error.message), (kind, "no"));
        }
        let problems = vec![Problem {
            path: "/a".into(),
            error: Error::new(ErrorKind::PermissionDenied, "no"),
        }];
        let done = State::Done { saved: Some("/b".into()), problems: Arc::new(problems) };
        let State::Done { saved, problems } = back(done, true) else { panic!() };
        assert_eq!(saved, Some("/b".into()));
        assert_eq!(
            (&*problems[0].path, problems[0].error.kind),
            ("/a", ErrorKind::PermissionDenied)
        );
    }
}
