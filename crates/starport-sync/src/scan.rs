//! What is in a folder and everything below it.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, atomic::Ordering::Relaxed},
};

use starport_core::{
    Entry, EntryKind, Error, ErrorKind, Metadata, RemotePath, Result, Session, Site, Visit,
    is_temporary_name, remote_name, walk,
};
use tokio_util::sync::CancellationToken;

use crate::Meter;

/// What the same file is known by on both sides: the names that lead there, with slashes in between. Unlike
/// the names themselves, they are the same whether or not accents are separate characters.
pub(crate) type Key = Vec<u8>;

/// Something that was left out, and is not touched on either side.
#[derive(Debug, Clone)]
pub struct Note {
    pub(crate) key: Key,
    pub why: Why,
}

impl Note {
    /// Where it is, below the folders. Empty for the folders themselves.
    pub fn name(&self) -> String {
        String::from_utf8_lossy(&self.key).into_owned()
    }
}

#[derive(Debug, Clone)]
pub enum Why {
    /// A folder that could not be opened, or a file that could not be read.
    Unreadable(Error),
    Link,
    /// A pipe, a device, or whatever else has no contents to copy.
    NotAFile,
    /// Several things there go by the same name as far as others are concerned.
    SameName,
    /// Nobody went to look, as it seems to lead back to a folder that it is in.
    Unseen,
    /// A file on one side, and a folder on the other.
    OtherKind,
    /// The other system does not allow such a name.
    ImpossibleName,
    /// This is where we keep track of what both sides had.
    Own,
}

#[derive(Debug, Clone)]
pub(crate) struct Item {
    /// The names on this side.
    pub names: Vec<u8>,
    pub metadata: Metadata,
}

impl Item {
    pub fn is_folder(&self) -> bool {
        self.metadata.kind == EntryKind::Directory
    }
}

#[derive(Debug, Default)]
pub(crate) struct Snapshot {
    /// Files and folders only.
    pub items: BTreeMap<Key, Item>,
    /// Nothing may happen to these, nor to anything in them.
    pub closed: BTreeMap<Key, Why>,
    /// Folders with something in them that is none of our business, so they have to stay.
    pub kept: HashSet<Key>,
    /// What file managers have left behind in folders, by the folder. It goes along with that.
    pub litter: HashMap<Key, Vec<Vec<u8>>>,
    /// There is no such folder yet.
    pub is_missing: bool,
}

/// The folder that something is in, unless it is right at the top.
pub(crate) fn parent(key: &[u8]) -> Option<&[u8]> {
    key.iter().rposition(|b| *b == b'/').map(|at| &key[..at])
}

/// All folders that something is in, without the top.
pub(crate) fn ancestors(key: &[u8]) -> impl Iterator<Item = &[u8]> {
    std::iter::successors(parent(key), |key| parent(key))
}

fn joined(folder: &[u8], name: &[u8]) -> Vec<u8> {
    match folder.is_empty() {
        true => name.to_vec(),
        false => [folder, b"/", name].concat(),
    }
}

/// Patterns like `*.log`, `cache/`, or `build/*.o`. With a slash other than at the end, they start at the top,
/// and otherwise they go for anything by that name.
#[derive(Debug, Clone, Default)]
pub(crate) struct Filter(Vec<Pattern>);

#[derive(Debug, Clone)]
struct Pattern {
    names: Vec<String>,
    is_anchored: bool,
    only_folders: bool,
}

impl Filter {
    pub fn new(patterns: &[String]) -> Self {
        let patterns = patterns.iter().map(|pattern| pattern.trim()).filter(|p| !p.is_empty());
        let parse = |pattern: &str| {
            let (path, only_folders) = match pattern.strip_suffix('/') {
                Some(path) => (path, true),
                None => (pattern, false),
            };
            let is_anchored = path.contains('/');
            let names = path.split('/').filter(|name| !name.is_empty());
            let names =
                names.map(|name| String::from_utf8_lossy(&remote_name(name.as_bytes())).into());
            Pattern { names: names.collect(), is_anchored, only_folders }
        };
        Self(patterns.map(parse).filter(|pattern| !pattern.names.is_empty()).collect())
    }

    /// Whatever is in a folder that this applies to is never looked at.
    pub fn excludes(&self, key: &[u8], is_folder: bool) -> bool {
        let names: Vec<_> = key.split(|b| *b == b'/').collect();
        self.0.iter().any(|pattern| {
            if pattern.only_folders && !is_folder {
                return false;
            }
            let names = match pattern.is_anchored {
                true => &names[..],
                false => &names[names.len() - 1..],
            };
            names.len() == pattern.names.len()
                && names
                    .iter()
                    .zip(&pattern.names)
                    .all(|(name, pattern)| matches(pattern.as_bytes(), name))
        })
    }
}

/// `*` stands for any number of characters, and `?` for one.
fn matches(pattern: &[u8], name: &[u8]) -> bool {
    let (mut p, mut n) = (0, 0);
    let mut star = None;
    let next = |at: usize| {
        let mut end = at + 1;
        while name.get(end).is_some_and(|b| b & 0xc0 == 0x80) {
            end += 1;
        }
        end
    };
    while n < name.len() {
        match pattern.get(p) {
            Some(b'*') => {
                star = Some((p, n));
                p += 1;
            }
            Some(b'?') => (p, n) = (p + 1, next(n)),
            Some(b) if *b == name[n] => (p, n) = (p + 1, n + 1),
            _ => match star {
                Some((at, from)) => {
                    star = Some((at, from + 1));
                    (p, n) = (at + 1, from + 1);
                }
                None => return false,
            },
        }
    }
    pattern[p..].iter().all(|b| *b == b'*')
}

const LITTER: [&[u8]; 3] = [b".DS_Store", b"Thumbs.db", b"desktop.ini"];

/// Puts together what was found in each folder.
struct Survey<'a> {
    filter: &'a Filter,
    meter: &'a Meter,
    /// Files of ours in there.
    own: HashSet<Vec<u8>>,
    snapshot: Snapshot,
}

impl Survey<'_> {
    /// Takes in what is in a folder. Returns the folders to look into.
    fn listed(&mut self, folder: &(Key, Vec<u8>), entries: Vec<Entry>) -> Vec<(Key, Vec<u8>)> {
        let (folder_key, folder_names) = folder;
        let mut inner = Vec::new();
        let mut seen = HashSet::new();
        self.meter.found.fetch_add(entries.len() as u64, Relaxed);
        for Entry { name, metadata } in entries {
            let key = joined(folder_key, &remote_name(&name));
            let names = joined(folder_names, &name);
            let is_folder = metadata.kind == EntryKind::Directory;
            if is_temporary_name(&name) || self.filter.excludes(&key, is_folder) {
                self.snapshot.kept.insert(folder_key.clone());
                continue;
            }
            if metadata.kind == EntryKind::File
                && LITTER.iter().any(|litter| litter.eq_ignore_ascii_case(&name))
            {
                self.snapshot.litter.entry(folder_key.clone()).or_default().push(names);
                continue;
            }
            if self.own.contains(&names) {
                self.snapshot.closed.insert(key, Why::Own);
                continue;
            }
            if !seen.insert(key.clone()) {
                // Neither of them, as there is no telling which one the other side has.
                self.snapshot.items.remove(&key);
                self.snapshot.closed.insert(key, Why::SameName);
                continue;
            }
            match metadata.kind {
                EntryKind::Symlink => drop(self.snapshot.closed.insert(key, Why::Link)),
                EntryKind::Other => drop(self.snapshot.closed.insert(key, Why::NotAFile)),
                EntryKind::File | EntryKind::Directory => {
                    if is_folder {
                        inner.push((key.clone(), names.clone()));
                    }
                    self.snapshot.items.insert(key, Item { names, metadata });
                }
            }
        }
        inner.retain(|(key, _)| !self.snapshot.closed.contains_key(key));
        inner
    }

    fn missed(&mut self, key: &Key, error: Error) -> Result<()> {
        if !key.is_empty() {
            self.snapshot.closed.insert(key.clone(), Why::Unreadable(error));
            return Ok(());
        }
        if error.kind == ErrorKind::NotFound {
            self.snapshot.is_missing = true;
            return Ok(());
        }
        Err(error)
    }

    /// Nothing below what is closed counts, whichever was found first.
    fn finish(mut self) -> Snapshot {
        let closed = std::mem::take(&mut self.snapshot.closed);
        let is_open = |key: &[u8]| {
            !closed.contains_key(key) && !ancestors(key).any(|key| closed.contains_key(key))
        };
        // Folders that are closed are still there.
        self.snapshot.items.retain(|key, _| is_open(key));
        self.snapshot.closed = closed;
        self.snapshot
    }
}

/// `own` are files of ours, which may be anywhere on this computer.
pub(crate) async fn scan(
    site: &Site,
    filter: &Filter,
    own: &[PathBuf],
    meter: &Arc<Meter>,
) -> Result<Snapshot> {
    match site {
        Site::There(session, path) => scan_there(session, path, filter, meter).await,
        Site::Here(path) => {
            let stop = CancellationToken::new();
            let _stop = stop.clone().drop_guard();
            let (path, filter, meter) = (path.clone(), filter.clone(), meter.clone());
            let own = own.to_vec();
            let look = move || scan_here(path, &filter, &own, &meter, &stop);
            tokio::task::spawn_blocking(look)
                .await
                .map_err(|error| Error::new(ErrorKind::LocalIo, error.to_string()))?
        }
    }
}

async fn scan_there(
    session: &Session,
    top: &RemotePath,
    filter: &Filter,
    meter: &Meter,
) -> Result<Snapshot> {
    let mut survey = Survey { filter, meter, own: HashSet::new(), snapshot: Snapshot::default() };
    // By where they are, as that is what we are told.
    let mut folders = HashMap::from([(top.clone(), (Key::new(), Vec::new()))]);
    let mut failure = None;
    let stop = CancellationToken::new();
    // A name alone does not tell where it is, so folders that are excluded by path are listed in vain.
    let anywhere = filter.0.iter().filter(|pattern| !pattern.is_anchored).cloned();
    let anywhere = Filter(anywhere.collect());
    let enters = |entry: &Entry| {
        !is_temporary_name(&entry.name) && !anywhere.excludes(&remote_name(&entry.name), true)
    };
    walk(session, vec![top.clone()], enters, &stop, |visit| match visit {
        Visit::Listed(path, entries) => {
            let Some(folder) = folders.get(&path).cloned() else { return };
            for (key, names) in survey.listed(&folder, entries) {
                folders.insert(top.join(&names), (key, names));
            }
        }
        Visit::Missed(path, error) => {
            if let Some((key, _)) = folders.get(&path)
                && let Err(error) = survey.missed(key, error)
            {
                failure.get_or_insert(error);
                stop.cancel();
            }
        }
        Visit::Unseen(path) => {
            if let Some((key, _)) = folders.get(&path) {
                survey.snapshot.closed.insert(key.clone(), Why::Unseen);
            }
        }
    })
    .await?;
    match failure {
        Some(error) => Err(error),
        None => Ok(survey.finish()),
    }
}

/// The names of those in `top`, below that.
fn names_in(top: &Path, files: &[PathBuf]) -> HashSet<Vec<u8>> {
    let Ok(top) = top.canonicalize() else { return HashSet::new() };
    let below = files.iter().filter_map(|file| {
        let names = file.strip_prefix(&top).ok()?.components();
        let names: Vec<_> = names.map(|name| name.as_os_str().as_encoded_bytes()).collect();
        Some(names.join(&b'/'))
    });
    below.collect()
}

fn scan_here(
    top: PathBuf,
    filter: &Filter,
    own: &[PathBuf],
    meter: &Meter,
    stop: &CancellationToken,
) -> Result<Snapshot> {
    let own = names_in(&top, own);
    let mut survey = Survey { filter, meter, own, snapshot: Snapshot::default() };
    let site = Site::Here(top);
    let mut folders = vec![(Key::new(), Vec::new())];
    while let Some(folder) = folders.pop() {
        if stop.is_cancelled() {
            return Err(Error::new(ErrorKind::Cancelled, "cancelled"));
        }
        let Site::Here(path) = site.join(&folder.1) else { unreachable!() };
        match list_here(&path) {
            Ok(entries) => folders.extend(survey.listed(&folder, entries)),
            Err(error) => {
                let kind = match error.kind() {
                    std::io::ErrorKind::NotFound => ErrorKind::NotFound,
                    _ => ErrorKind::LocalIo,
                };
                let message = format!("{}: {error}", path.display());
                survey.missed(&folder.0, Error::new(kind, message))?;
            }
        }
    }
    Ok(survey.finish())
}

/// All or nothing: one that cannot be described must not look as if it was deleted.
fn list_here(path: &Path) -> std::io::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let found = match entry.metadata() {
            Ok(found) => found,
            // Deleted just now.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let kind = match found.file_type() {
            kind if kind.is_symlink() => EntryKind::Symlink,
            kind if kind.is_dir() => EntryKind::Directory,
            kind if kind.is_file() => EntryKind::File,
            _ => EntryKind::Other,
        };
        let metadata = Metadata {
            size: Some(found.len()),
            modified: found.modified().ok(),
            ..Metadata::new(kind)
        };
        entries.push(Entry { name: entry.file_name().as_encoded_bytes().to_vec(), metadata });
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_go_for_names_or_for_paths() {
        let excludes = |pattern: &str, key: &str, is_folder| {
            Filter::new(&[pattern.into()]).excludes(key.as_bytes(), is_folder)
        };
        assert!(excludes("*.log", "a/b/x.log", false) && excludes("*.log", "x.log", true));
        assert!(!excludes("*.log", "x.log.txt", false) && !excludes("*.log", "x.LOG", false));
        assert!(excludes("cache/", "a/cache", true) && !excludes("cache/", "a/cache", false));
        assert!(
            excludes("build/*.o", "build/x.o", false)
                && !excludes("build/*.o", "a/build/x.o", false)
        );
        assert!(
            excludes("/only-here", "only-here", false)
                && !excludes("/only-here", "a/only-here", false)
        );
        assert!(excludes("caf?", "café", false) && !excludes("caf?", "caf", false));
        assert!(excludes("cafe\u{301}", "café", false));
        assert!(excludes("a*b*c", "a-b-b-c", false) && !excludes("a*b*c", "a-c-b", false));
        assert!(!excludes(" ", "a", false) && !excludes("/", "a", true));
    }

    #[test]
    fn what_is_closed_takes_everything_below_along() {
        let (filter, meter) = (Filter::default(), Meter::default());
        let mut survey = Survey {
            filter: &filter,
            meter: &meter,
            own: HashSet::new(),
            snapshot: Snapshot::default(),
        };
        let entry = |name: &str, kind| Entry { name: name.into(), metadata: Metadata::new(kind) };
        let top = (Key::new(), Vec::new());
        let inner = survey.listed(
            &top,
            vec![
                entry("a", EntryKind::Directory),
                entry("a-b", EntryKind::File),
                entry("link", EntryKind::Symlink),
                // The same in two ways.
                entry("caf\u{e9}", EntryKind::Directory),
                entry("cafe\u{301}", EntryKind::Directory),
            ],
        );
        assert_eq!(inner, [(b"a".to_vec(), b"a".to_vec())]);
        survey.listed(&inner[0], vec![entry("x", EntryKind::File)]);
        survey.missed(&b"a".to_vec(), Error::new(ErrorKind::PermissionDenied, "no")).unwrap();
        let snapshot = survey.finish();
        assert_eq!(snapshot.items.keys().collect::<Vec<_>>(), [b"a-b"]);
        assert_eq!(snapshot.closed.len(), 3);
    }
}
