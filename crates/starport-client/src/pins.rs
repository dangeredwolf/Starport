//! Folders that the user wants to get to with one click, which apps show next to the servers they are on.

use std::{
    io,
    path::{Path, PathBuf},
    sync::Mutex,
};

use serde::{Deserialize, Serialize};
use starport_core::RemotePath;

use crate::{lock, store};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Pin {
    /// The identity of a saved server, in lower case, as not all systems write these the same way.
    server: String,
    path: SavedPath,
}

/// Text if possible, as people may want to read the file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
enum SavedPath {
    Text(String),
    Bytes(Vec<u8>),
}

impl From<&RemotePath> for SavedPath {
    fn from(path: &RemotePath) -> Self {
        match std::str::from_utf8(path.as_bytes()) {
            Ok(text) => Self::Text(text.into()),
            Err(_) => Self::Bytes(path.as_bytes().into()),
        }
    }
}

impl From<&SavedPath> for RemotePath {
    fn from(path: &SavedPath) -> Self {
        match path {
            SavedPath::Text(text) => Self::new(text.as_str()),
            SavedPath::Bytes(bytes) => Self::new(bytes.as_slice()),
        }
    }
}

impl Pin {
    fn new(server: &str, path: &RemotePath) -> Self {
        Self { server: server.to_lowercase(), path: path.into() }
    }

    fn is_on(&self, server: &str) -> bool {
        self.server.eq_ignore_ascii_case(server)
    }
}

const NAME: &str = "Pins";

/// The pinned folders of all servers, and the file that they are in. Not in the one with the servers, as
/// older versions would drop them from there.
///
/// Whatever changes something returns whether it made a difference. If that cannot be saved, it is in effect
/// nevertheless.
pub struct PinStore {
    /// `None` to forget them when the app ends.
    folder: Option<PathBuf>,
    pins: Mutex<Vec<Pin>>,
}

impl PinStore {
    pub fn open(folder: &Path) -> Self {
        Self { folder: Some(folder.into()), pins: Mutex::new(store::load(folder, NAME)) }
    }

    /// For tests and the like.
    pub fn in_memory() -> Self {
        Self { folder: None, pins: Mutex::default() }
    }

    /// Those on a server, in the order in which they were pinned.
    pub fn folders(&self, server: &str) -> Vec<RemotePath> {
        let pins = lock(&self.pins);
        pins.iter().filter(|pin| pin.is_on(server)).map(|pin| (&pin.path).into()).collect()
    }

    pub fn contains(&self, server: &str, path: &RemotePath) -> bool {
        lock(&self.pins).contains(&Pin::new(server, path))
    }

    pub fn pin(&self, server: &str, path: &RemotePath) -> bool {
        self.change(|pins| pins.push(Pin::new(server, path)))
    }

    pub fn unpin(&self, server: &str, path: &RemotePath) -> bool {
        let unwanted = Pin::new(server, path);
        self.change(|pins| pins.retain(|pin| *pin != unwanted))
    }

    /// Something was renamed or moved, by our own doing. Pins stay with it.
    pub fn moved(&self, server: &str, old: &RemotePath, new: &RemotePath) -> bool {
        self.change(|pins| {
            for pin in pins.iter_mut().filter(|pin| pin.is_on(server)) {
                if let Some(path) = RemotePath::from(&pin.path).rebased(old, new) {
                    pin.path = (&path).into();
                }
            }
        })
    }

    /// The server is no longer in the list.
    pub fn forget(&self, server: &str) -> bool {
        self.change(|pins| pins.retain(|pin| !pin.is_on(server)))
    }

    /// Writes them once more, for those who have to know whether that works.
    pub fn save(&self) -> io::Result<()> {
        let pins = lock(&self.pins);
        self.folder.as_ref().map_or(Ok(()), |folder| store::save(folder, NAME, &*pins))
    }

    fn change(&self, change: impl FnOnce(&mut Vec<Pin>)) -> bool {
        // Written while locked, or else an older state might end up on the disk.
        let mut pins = lock(&self.pins);
        let mut updated = pins.clone();
        change(&mut updated);
        // Nothing is there twice.
        let mut unique: Vec<Pin> = Vec::with_capacity(updated.len());
        for pin in updated {
            if !unique.contains(&pin) {
                unique.push(pin);
            }
        }
        if unique == *pins {
            return false;
        }
        *pins = unique;
        if let Some(folder) = &self.folder
            && let Err(error) = store::save(folder, NAME, &*pins)
        {
            tracing::warn!(%error, "cannot save the pinned folders");
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: &str = "0b0b1b8e-3c5b-4e0f-9e43-5b8d7e6a1c11";
    const TWO: &str = "0b0b1b8e-3c5b-4e0f-9e43-5b8d7e6a1c12";

    fn paths(paths: &[&str]) -> Vec<RemotePath> {
        paths.iter().map(|path| RemotePath::from(*path)).collect()
    }

    #[test]
    fn remembers_folders_of_each_server() {
        let folder = tempfile::tempdir().unwrap();
        let pins = PinStore::open(folder.path());
        assert!(pins.pin(ONE, &"/srv/www".into()));
        assert!(pins.pin(ONE, &"/etc".into()));
        assert!(pins.pin(TWO, &"/etc".into()));
        assert!(!pins.pin(ONE, &"/srv/www/".into()), "it is there already");
        // That is how a Mac writes them.
        assert!(!pins.pin(&ONE.to_uppercase(), &"/etc".into()));

        let pins = PinStore::open(folder.path());
        assert_eq!(pins.folders(&ONE.to_uppercase()), paths(&["/srv/www", "/etc"]));
        assert!(pins.contains(TWO, &"/etc".into()) && !pins.contains(TWO, &"/srv/www".into()));
        assert!(pins.unpin(ONE, &"/etc".into()));
        assert!(!pins.unpin(ONE, &"/etc".into()));
        assert!(pins.forget(TWO));

        let pins = PinStore::open(folder.path());
        assert_eq!(pins.folders(ONE), paths(&["/srv/www"]));
        assert_eq!(pins.folders(TWO), []);
    }

    #[test]
    fn tells_whether_they_are_saved() {
        let dir = tempfile::tempdir().unwrap();
        let blocked = dir.path().join("Pins.json");
        std::fs::create_dir_all(blocked.join("x")).unwrap();
        let pins = PinStore::open(dir.path());
        assert!(pins.pin(ONE, &"/etc".into()));
        assert!(pins.save().is_err());
        std::fs::remove_dir_all(blocked).unwrap();
        pins.save().unwrap();
        assert_eq!(PinStore::open(dir.path()).folders(ONE), paths(&["/etc"]));
    }

    #[test]
    fn follows_what_is_moved() {
        let pins = PinStore::in_memory();
        for path in ["/srv/www", "/srv/www/blog", "/srv/www2"] {
            pins.pin(ONE, &path.into());
        }
        pins.pin(TWO, &"/srv/www".into());
        assert!(pins.moved(ONE, &"/srv/www".into(), &"/srv/web".into()));
        assert_eq!(pins.folders(ONE), paths(&["/srv/web", "/srv/web/blog", "/srv/www2"]));
        assert_eq!(pins.folders(TWO), paths(&["/srv/www"]));
        assert!(!pins.moved(ONE, &"/tmp".into(), &"/var/tmp".into()));
        // Onto one that was gone.
        assert!(pins.moved(ONE, &"/srv/web".into(), &"/srv/www2".into()));
        assert_eq!(pins.folders(ONE), paths(&["/srv/www2", "/srv/www2/blog"]));
    }

    #[test]
    fn keeps_names_that_are_not_utf8() {
        let folder = tempfile::tempdir().unwrap();
        let path = RemotePath::from("/srv").join(b"caf\xe9");
        let pins = PinStore::open(folder.path());
        pins.pin(ONE, &path);
        pins.pin(ONE, &"/srv/café".into());
        assert_eq!(PinStore::open(folder.path()).folders(ONE), [path, "/srv/café".into()]);
        let file = std::fs::read_to_string(folder.path().join("Pins.json")).unwrap();
        assert!(file.contains("\"/srv/café\""), "{file}");
    }
}
