//! Puts a drive into the file system of Linux, and takes it out again.
//!
//! `fusermount3` does that for those who are not administrators. It comes with FUSE, and every desktop has
//! it. File managers list what is mounted somewhere in the home folder, unless a name on the way there
//! begins with a dot. One can also ask them to list what is elsewhere, but not without being an
//! administrator.

use std::{
    ffi::{OsStr, OsString},
    fs,
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{DirBuilderExt, MetadataExt},
    },
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
};

use fuser::{BackgroundSession, Config, MountOption, Session, SessionUnmounter};
use serde::{Deserialize, Serialize};
use starport_text::text;

use crate::{
    fuse::{Files, Mounted},
    lock, numbered,
    volume::Volume,
    watcher::Watcher,
};

/// Tells ours apart from what others have mounted. The system puts `fuse.` in front.
const KIND: &str = "starport-drive";
/// Remembers which directories inside a mount folder Starport created itself.
const RECORD: &str = ".starport-mounts";

static RECORD_LOCK: Mutex<()> = Mutex::new(());

#[derive(Default, Serialize, Deserialize)]
struct Created {
    /// Whether Starport created the parent mount folder itself.
    folder: bool,
    /// Mount point directory names inside the folder that Starport created.
    mounts: Vec<Vec<u8>>,
}

pub struct Mount {
    pub place: PathBuf,
    pub files: Arc<Files>,
    session: BackgroundSession,
    unmounter: SessionUnmounter,
    /// Whether it would be a surprise if it was gone.
    is_wanted: Arc<AtomicBool>,
    _watcher: Option<Watcher>,
}

impl Mount {
    /// The `origin` is shown as where the drive comes from. If somebody else puts it away, `on_eject` is
    /// called, in a thread that must not wait for the drive.
    pub fn new(
        volume: &Arc<Volume>,
        folder: &Path,
        title: &str,
        origin: &str,
        on_eject: impl Fn() + Send + Sync + 'static,
    ) -> io::Result<Self> {
        let place = prepare_place(folder, title)?;
        Self::at(place.clone(), volume, origin, on_eject).inspect_err(|_| forget_place(&place))
    }

    fn at(
        place: PathBuf,
        volume: &Arc<Volume>,
        origin: &str,
        on_eject: impl Fn() + Send + Sync + 'static,
    ) -> io::Result<Self> {
        let (files, is_wanted) = (Files::new(volume.clone()), Arc::new(AtomicBool::new(true)));
        let on_end = {
            let is_wanted = is_wanted.clone();
            Box::new(move || {
                if is_wanted.swap(false, SeqCst) {
                    on_eject();
                }
            })
        };
        let mut config = Config::default();
        config.mount_options = vec![
            MountOption::NoDev,
            MountOption::NoSuid,
            MountOption::NoAtime,
            MountOption::FSName(origin.replace('\0', "")),
            MountOption::Subtype(KIND.into()),
        ];
        let session = Session::new(Mounted { files: files.clone(), on_end }, &place, &config);
        let mut session = session.map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => io::Error::new(
                io::ErrorKind::Unsupported,
                text!("it takes “fusermount3”, which is in the package “fuse3” of most systems"),
            ),
            _ => error,
        })?;
        let unmounter = session.unmount_callable();
        let session = session.spawn()?;
        let watcher = Watcher::new(&place);
        Ok(Self { place, files, session, unmounter, is_wanted, _watcher: watcher })
    }

    /// Fails while an app still uses something on it. `force` leaves nothing but errors for that app.
    /// Has to be followed by [`discard`](Self::discard) otherwise.
    pub fn unmount(&mut self, force: bool) -> io::Result<()> {
        self.is_wanted.store(false, SeqCst);
        // Somebody may have been faster, such as a file manager.
        if is_mounted(&self.place) {
            let result = match force {
                true => self.unmounter.unmount(),
                false => fusermount(&["-u"], &self.place),
            };
            if let Err(error) = result {
                self.is_wanted.store(true, SeqCst);
                return Err(error);
            }
        }
        Ok(())
    }

    /// For when it is not mounted any more.
    pub fn discard(self) {
        forget_place(&self.place);
        // Takes a while if somebody still uses it, or if this is the thread that answers the system.
        let session = self.session;
        std::thread::spawn(move || drop(session));
    }
}

/// Ensures `folder` exists and returns its canonical path along with whether Starport created it.
fn ensure_folder(folder: &Path) -> io::Result<(PathBuf, bool)> {
    if let Some(parent) = folder.parent() {
        fs::create_dir_all(parent)?;
    }
    let is_new = match fs::DirBuilder::new().mode(0o700).create(folder) {
        Ok(()) => true,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists && folder.is_dir() => false,
        Err(error) => return Err(error),
    };
    Ok((fs::canonicalize(folder)?, is_new))
}

/// Creates a folder with this name, or a similar one, and records that Starport owns it.
fn prepare_place(folder: &Path, title: &str) -> io::Result<PathBuf> {
    let (folder, created_folder) = ensure_folder(folder)?;
    let place = free_place(&folder, title).inspect_err(|_| {
        if created_folder {
            let _ = fs::remove_dir(&folder);
        }
    })?;
    let name = place.file_name().ok_or_else(|| io::Error::other("missing mount name"))?;
    let name = name.as_bytes().to_vec();
    if let Err(error) = with_record(&folder, true, |record| {
        record.folder |= created_folder;
        if !record.mounts.contains(&name) {
            record.mounts.push(name);
        }
    }) {
        let _ = fs::remove_dir(&place);
        if created_folder {
            let _ = fs::remove_dir(&folder);
        }
        return Err(error);
    }
    Ok(place)
}

/// Creates a folder with this name, or a similar one. Whatever is there already is left alone.
fn free_place(folder: &Path, title: &str) -> io::Result<PathBuf> {
    for name in numbered(title) {
        let place = folder.join(name);
        match fs::DirBuilder::new().mode(0o700).create(&place) {
            Ok(()) => return Ok(place),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

/// Removes a mount point Starport created and deletes the parent folder only if Starport created it too.
fn forget_place(place: &Path) {
    let _ = fs::remove_dir(place);
    if let (Some(folder), Some(name)) = (place.parent(), place.file_name()) {
        let name = name.as_bytes();
        let _ = with_record(folder, false, |record| {
            record.mounts.retain(|entry| entry.as_slice() != name);
        });
    }
}

fn with_record(folder: &Path, create: bool, update: impl FnOnce(&mut Created)) -> io::Result<()> {
    let _guard = lock(&RECORD_LOCK);
    let path = folder.join(RECORD);
    let mut file = loop {
        let opened = fs::OpenOptions::new().read(true).write(true).create(create).open(&path);
        let file = match opened {
            Ok(file) => file,
            Err(error) if !create && error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        file.lock()?;
        let opened_meta = file.metadata()?;
        match fs::metadata(&path) {
            Ok(current)
                if current.dev() == opened_meta.dev() && current.ino() == opened_meta.ino() =>
            {
                break file;
            }
            // Whoever had it before has put it away, or somebody has created another one since.
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if !create {
                    return Ok(());
                }
            }
            Err(error) => return Err(error),
        }
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let mut record: Created = serde_json::from_slice(&bytes).unwrap_or_else(|error| {
        // A new one has nothing in it.
        if !bytes.is_empty() {
            tracing::warn!(%error, path = %path.display(), "cannot tell which folders are ours");
        }
        Created::default()
    });
    update(&mut record);
    if record.mounts.is_empty() {
        let _ = fs::remove_file(&path);
        if record.folder {
            let _ = fs::remove_dir(folder);
        }
        return Ok(());
    }
    let bytes = serde_json::to_vec(&record).map_err(io::Error::other)?;
    file.seek(SeekFrom::Start(0))?;
    file.set_len(0)?;
    file.write_all(&bytes)
}

/// Puts away what a Starport that has crashed left in `folder`. Those of another one that is running stay.
pub fn clean(folder: &Path) {
    let Ok(folder) = fs::canonicalize(folder) else { return };
    let ours = mounted().into_iter().filter(|place| place.starts_with(&folder));
    for place in ours {
        // The system answers this by itself if there is nobody else to do so.
        let is_dead = |error: io::Error| error.kind() == io::ErrorKind::NotConnected;
        if fs::metadata(&place).is_err_and(is_dead) {
            let result = fusermount(&["-u", "-z"], &place);
            tracing::info!(?result, place = %place.display(), "a drive was left behind");
        }
    }
    let active = mounted();
    let _ = with_record(&folder, false, |record| {
        record.mounts.retain(|name| {
            let place = folder.join(OsStr::from_bytes(name));
            if active.iter().any(|other| other == &place) {
                return true;
            }
            match fs::remove_dir(&place) {
                Ok(()) => false,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
                    ) =>
                {
                    false
                }
                Err(_) => true,
            }
        });
    });
}

fn is_mounted(place: &Path) -> bool {
    mounted().iter().any(|other| other == place)
}

/// Where there are drives, also those of others.
fn mounted() -> Vec<PathBuf> {
    let all = fs::read("/proc/self/mountinfo").unwrap_or_default();
    all.split(|byte| *byte == b'\n').filter_map(place_of).collect()
}

/// The place is the fifth word in a line. What kind it is comes after a dash, as there can be any number of
/// words before that.
fn place_of(line: &[u8]) -> Option<PathBuf> {
    let mut words = line.split(|byte| *byte == b' ');
    let place = words.nth(4)?;
    let kind = words.skip_while(|word| *word != b"-").nth(1)?;
    (kind.strip_prefix(b"fuse.") == Some(KIND.as_bytes()))
        .then(|| OsString::from_vec(unescape(place)).into())
}

/// Spaces and the like are written as `\040`.
fn unescape(text: &[u8]) -> Vec<u8> {
    let mut result = Vec::with_capacity(text.len());
    let mut rest = text;
    while let Some((first, others)) = rest.split_first() {
        let code = others.get(..3).filter(|_| *first == b'\\');
        let code =
            code.and_then(|code| u8::from_str_radix(std::str::from_utf8(code).ok()?, 8).ok());
        result.push(code.unwrap_or(*first));
        rest = if code.is_some() { &others[3..] } else { others };
    }
    result
}

fn fusermount(options: &[&str], place: &Path) -> io::Result<()> {
    let run = |tool| Command::new(tool).args(options).arg("--").arg(place).output();
    let output = match run("fusermount3") {
        Err(error) if error.kind() == io::ErrorKind::NotFound => run("fusermount")?,
        output => output?,
    };
    match output.status.success() {
        true => Ok(()),
        false => Err(io::Error::other(String::from_utf8_lossy(&output.stderr).trim().to_owned())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_drives_among_everything_else() {
        let line = |place: &str, kind: &str| {
            format!(
                "39 59 0:58 / {place} rw,nosuid shared:592 master:1 - {kind} me@host rw,user_id=1"
            )
        };
        let found =
            place_of(line(r"/home/me/Starport/My\040Server\134", "fuse.starport-drive").as_bytes());
        assert_eq!(found, Some(r"/home/me/Starport/My Server\".into()));
        for other in ["fuse.starport", "fuse", "ext4"] {
            assert_eq!(place_of(line("/a", other).as_bytes()), None);
        }
        assert_eq!(place_of(b""), None);
        assert_eq!(unescape(br"a\04"), br"a\04");
    }

    #[test]
    fn leaves_the_folders_of_others_alone() {
        let folder = tempfile::tempdir().unwrap();
        fs::create_dir(folder.path().join("a")).unwrap();
        fs::write(folder.path().join("a/file"), "").unwrap();
        fs::write(folder.path().join("a 2"), "").unwrap();
        fs::create_dir(folder.path().join("empty")).unwrap();
        fs::DirBuilder::new().mode(0o700).create(folder.path().join("private")).unwrap();
        assert_eq!(prepare_place(folder.path(), "a").unwrap(), folder.path().join("a 3"));
        clean(folder.path());
        let left = |name: &str| folder.path().join(name).exists();
        assert!(
            left("a/file")
                && left("a 2")
                && left("empty")
                && left("private")
                && !left("a 3")
                && folder.path().exists()
        );
        assert!(!folder.path().join(RECORD).exists());
    }

    #[test]
    fn removes_parent_only_when_starport_created_it() {
        let root = tempfile::tempdir().unwrap();
        let created_parent = root.path().join("Starport");
        let place = prepare_place(&created_parent, "My Server").unwrap();
        assert_eq!(place, fs::canonicalize(&created_parent).unwrap().join("My Server"));
        clean(&created_parent);
        assert!(!created_parent.exists());

        // If a user creates a 0700 folder inside a Starport-created parent, neither is deleted.
        let place = prepare_place(&created_parent, "My Server").unwrap();
        let private = created_parent.join("private");
        fs::DirBuilder::new().mode(0o700).create(&private).unwrap();
        clean(&created_parent);
        assert!(!place.exists() && private.exists() && created_parent.exists());

        // An existing empty 0700 parent folder is never deleted by clean.
        let user_parent = root.path().join("UserStarport");
        fs::DirBuilder::new().mode(0o700).create(&user_parent).unwrap();
        let place = prepare_place(&user_parent, "My Server").unwrap();
        clean(&user_parent);
        assert!(!place.exists() && user_parent.exists());
    }
}
