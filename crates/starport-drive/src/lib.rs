//! Shows a server as a network drive, so that every app on this computer can use what is on it.
//!
//! Macs know how to use a server that speaks NFS without installing anything. So we are one, for nobody
//! but the Mac that we are running on (`nfs`). Linux uses FUSE (`fuse`) and Windows uses the WinFsp
//! driver (`windows`). We pass on what the system wants to the real server (see [`Client`]).
//! What makes this more than a translation is that a file system is asked many more questions, and
//! expected to answer much faster, than any server far away could:
//!
//! - Listings are kept for a while, along with what we have changed ourselves (`state`).
//! - Files arrive ahead of whoever is reading them (`reads`).
//! - Whatever is written stays here until it is complete, and is uploaded afterwards (`drafts`,
//!   `uploads`).
//! - What takes longer goes on by itself while the system is told to ask again (`steps`).
#![cfg(any(unix, windows))]

mod drafts;
#[cfg(target_os = "linux")]
mod fuse;
#[cfg(target_os = "linux")]
mod fuse_mount;
#[cfg(target_os = "macos")]
mod mount;
mod names;
#[cfg(unix)]
mod nfs;
#[cfg(all(test, unix))]
#[path = "../../starport-client/tests/nobody/mod.rs"]
mod nobody;
mod nodes;
mod reads;
mod state;
mod steps;
mod uploads;
mod volume;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod watcher;
#[cfg(windows)]
mod windows;
#[cfg(unix)]
mod xdr;

#[cfg(target_os = "macos")]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::{
    fs, io,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
#[cfg(unix)]
use std::{path::PathBuf, sync::OnceLock};

use starport_client::{Client, detach, lock};
use starport_core::{Error, ErrorKind, RemotePath, Result};

pub use drafts::Pace;
use drafts::{Draft, Phase};
use starport_text::{fill, localize, text, text_later};
use volume::{Answer, Status, Volume};
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use watcher::Watcher;
#[cfg(windows)]
pub use windows::is_driver_installed;

/// Hears about what the drive does to the server. Called from any thread, and should not take long.
pub trait Observer: Send + Sync + 'static {
    /// Something in a folder on the server was changed by means of the drive.
    fn folder_changed(&self, folder: &RemotePath);
    /// On S3, a file and a folder may have the same name, and only one of them was moved.
    fn moved(&self, from: &RemotePath, to: &RemotePath, is_folder: bool);
    /// See [`Drive::report`]. This does not mention every bit of progress.
    fn status_changed(&self);
    /// Somebody else has changed a file while an app on this computer did, so there are two now. The
    /// one from here is the `copy`.
    fn kept_both(&self, file: &RemotePath, copy: &RemotePath);
    /// Somebody else has unmounted the drive, such as the user in a file manager. It still uploads what is
    /// left. On a Mac, the system tells everybody about that, so we do not.
    fn ejected(&self) {}
}

#[derive(Debug, Clone)]
pub struct Options {
    pub pace: Pace,
    /// Whom everything on the drive belongs to, as a user and a group.
    #[cfg(unix)]
    pub owner: (u32, u32),
    /// Whether links appear as what they lead to. A server cannot give Windows a link to follow by itself
    /// that leads out of what the drive shows, and most apps there have never heard of links.
    pub follows_links: bool,
}

/// What has not been uploaded yet.
#[derive(Debug, Clone, Default)]
pub struct Report {
    pub files: Vec<Pending>,
    /// Of those that are not stuck.
    pub bytes: u64,
    pub bytes_done: u64,
}

#[derive(Debug, Clone)]
pub struct Pending {
    /// For [`Drive::export`] and so on.
    pub id: u64,
    pub path: RemotePath,
    pub is_uploading: bool,
    pub problem: Option<Error>,
    /// Whether it is up to the user what happens next.
    pub is_stuck: bool,
}

impl Report {
    /// Whether something will still happen by itself.
    pub fn is_busy(&self) -> bool {
        self.files.iter().any(|file| !file.is_stuck)
    }
}

/// Where a drive should begin. That is the folder in which the user wants to `start`, whether it is there
/// right now or not. Without one, it is everything on the server, or else the home folder if the server does
/// not let them see that.
pub async fn top_folder(client: &Client, start: &str) -> Result<RemotePath> {
    if !start.is_empty() {
        return client.start_folder(start).await;
    }
    let top = RemotePath::from("/");
    match client.contents(&top, false).await {
        Ok(_) => Ok(top),
        Err(error) => match error.kind {
            ErrorKind::PermissionDenied | ErrorKind::NotFound | ErrorKind::Server => {
                client.home().await
            }
            _ => Err(error),
        },
    }
}

pub struct Drive {
    volume: Arc<Volume>,
    /// The private directory in which we speak NFS, and what the system needs to find the top folder.
    #[cfg(unix)]
    nfs: OnceLock<(tempfile::TempDir, Vec<u8>)>,
    #[cfg(all(unix, not(target_os = "linux")))]
    mounted: Mutex<Option<PathBuf>>,
    #[cfg(target_os = "macos")]
    watcher: Mutex<Option<Watcher>>,
    #[cfg(target_os = "linux")]
    mount: Arc<Mutex<Option<fuse_mount::Mount>>>,
    #[cfg(windows)]
    mounted: Mutex<Option<windows::Mounted>>,
    /// Nobody else may use the same storage in the meantime.
    claim: Mutex<Option<Claim>>,
}

impl Drive {
    /// Gets everything ready for mounting the `folder` of a server. What has not been uploaded is kept in
    /// `storage`, which has to be the same one each time for the same server. Goes on right away with what
    /// was left there.
    pub async fn start(
        client: Arc<Client>,
        folder: RemotePath,
        storage: &Path,
        pace: Pace,
        observer: Arc<dyn Observer>,
    ) -> Result<Self> {
        let local = |error: io::Error| {
            Error::new(
                ErrorKind::LocalIo,
                text!("cannot use {storage}: {error}", storage = storage.display()),
            )
        };
        let claim = claim(storage).map_err(local)?;
        let claim = claim.ok_or_else(|| {
            Error::new(ErrorKind::AlreadyExists, text!("another Starport already has this drive"))
        })?;
        #[cfg(unix)]
        let metadata = fs::metadata(storage).map_err(local)?;
        let drafts = Draft::restore(storage).map_err(local)?;
        let options = Options {
            pace,
            #[cfg(unix)]
            owner: (metadata.uid(), metadata.gid()),
            follows_links: cfg!(windows),
        };
        let storage = storage.to_owned();
        let volume = Arc::new(Volume::new(client, folder, options, storage, observer, drafts));

        let drive = Self {
            volume: volume.clone(),
            #[cfg(unix)]
            nfs: OnceLock::new(),
            #[cfg(not(target_os = "linux"))]
            mounted: Mutex::default(),
            #[cfg(target_os = "macos")]
            watcher: Mutex::default(),
            #[cfg(target_os = "linux")]
            mount: Arc::default(),
            claim: Mutex::new(Some(claim)),
        };
        #[cfg(target_os = "macos")]
        drive.speak_nfs()?;
        drive.until_closed(uploads::upload_all(volume.clone()));
        drive.until_closed(volume.spread_news());
        Ok(drive)
    }

    fn until_closed(&self, work: impl Future<Output = ()> + Send + 'static) {
        let closing = self.volume.closing.clone();
        detach(async move {
            closing.run_until_cancelled(work).await;
        });
    }

    #[cfg(unix)]
    fn speak_nfs(&self) -> Result<()> {
        let cannot_listen = |error| Error::new(ErrorKind::LocalIo, text!("cannot listen: {error}"));
        let (dir, listener) = nfs::Server::listen().map_err(cannot_listen)?;
        let server = nfs::Server { volume: self.volume.clone(), secret: rand::random() };
        let server = Arc::new(server);
        if self.nfs.set((dir, server.root())).is_ok() {
            self.until_closed(server.run(listener));
        }
        Ok(())
    }

    pub fn folder(&self) -> &RemotePath {
        &self.volume.root
    }

    /// Where it is in the file system, if it is.
    #[cfg(unix)]
    pub fn mounted(&self) -> Option<PathBuf> {
        #[cfg(target_os = "linux")]
        return lock(&self.mount).as_ref().map(|mount| mount.place.clone());
        #[cfg(not(target_os = "linux"))]
        lock(&self.mounted).clone()
    }

    // What is on its way

    pub fn report(&self) -> Report {
        let state = lock(&self.volume.state);
        let mut report = Report::default();
        for (path, draft) in &state.drafts {
            let Some(place) = state.place(path) else { continue };
            let draft_state = draft.state();
            if !draft_state.is_dirty {
                continue;
            }
            let (is_uploading, problem, is_stuck) = match &draft_state.phase {
                Phase::Resting => (false, None, false),
                Phase::Sending(tally) => {
                    report.bytes_done += tally.totals().bytes_done.min(draft_state.size);
                    (true, None, false)
                }
                Phase::Waiting(_, error) => (false, Some(error.clone()), false),
                Phase::Refused(error) | Phase::Incomplete(error) => {
                    (false, Some(error.clone()), true)
                }
            };
            // Nothing will become of the others for now.
            if !is_stuck {
                report.bytes += draft_state.size;
            }
            report.files.push(Pending {
                id: draft.id,
                path: place,
                is_uploading,
                problem,
                is_stuck,
            });
        }
        report.files.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        report
    }

    /// Tries to upload everything again right away. Files that are stuck are only tried again if the user
    /// wants that.
    pub fn retry(&self, even_stuck: bool) {
        for draft in lock(&self.volume.state).drafts.values() {
            draft.hurry(even_stuck);
        }
        self.volume.wake.notify_one();
        self.volume.observer.status_changed();
    }

    /// Saves a file somewhere else that couldn't be uploaded.
    pub fn export(&self, id: u64, to: &Path) -> Result<()> {
        let draft = self.draft(id)?;
        fs::copy(draft.content(), to).map(drop).map_err(|error| {
            Error::new(ErrorKind::LocalIo, text!("cannot save {to}: {error}", to = to.display()))
        })
    }

    /// Writes a file that couldn't be uploaded into `to`.
    pub fn export_to(&self, id: u64, to: &mut impl io::Write) -> Result<()> {
        let draft = self.draft(id)?;
        let mut content = fs::File::open(draft.content()).map_err(|error| {
            Error::new(ErrorKind::LocalIo, text!("cannot read the file: {error}"))
        })?;
        io::copy(&mut content, to)
            .map(drop)
            .map_err(|error| Error::new(ErrorKind::LocalIo, text!("cannot save the copy: {error}")))
    }

    /// Goes back to what the server has. What an app has written is lost.
    pub async fn discard(&self, id: u64) -> Result<()> {
        let draft = self.draft(id)?;
        let _stopped = draft.stop().await;
        lock(&self.volume.state).drop_draft(&draft.path());
        self.volume.observer.status_changed();
        Ok(())
    }

    fn draft(&self, id: u64) -> Result<Arc<Draft>> {
        let state = lock(&self.volume.state);
        let draft = state.drafts.values().find(|draft| draft.id == id);
        draft
            .cloned()
            .ok_or_else(|| Error::new(ErrorKind::NotFound, text!("it is not there any more")))
    }

    /// Waits until everything that can be uploaded is.
    pub async fn finish(&self) {
        self.retry(true);
        while self.report().is_busy() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    // Ending

    /// Stops answering the system, so unmount it before. What has not been uploaded yet is kept for the
    /// next time.
    pub fn close(&self) {
        self.volume.closing.cancel();
        // Whoever has not done that before does not care who still uses it.
        #[cfg(target_os = "linux")]
        {
            let mount = lock(&self.mount).take();
            if let Some(mut mount) = mount {
                let _ = mount.unmount(true);
                mount.discard();
            }
        }
        let state = lock(&self.volume.state);
        for (path, draft) in &state.drafts {
            let is_wanted = state.place(path).is_some();
            if is_wanted && let Err(error) = draft.save() {
                tracing::warn!(%path, %error, "a file is lost");
                continue;
            }
            // Nobody knows when there will be a next time, so nothing else stays here until then.
            draft.remove_unless(|draft| is_wanted && draft.is_dirty);
        }
        *lock(&self.claim) = None;
    }
}

impl Drop for Drive {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(target_os = "macos")]
impl Drive {
    /// Makes it appear in Finder with this `title`. The place in `folder` is chosen here. See also
    /// [`claim_mounts`].
    pub async fn mount(&self, folder: &Path, title: &str, is_browsable: bool) -> Result<PathBuf> {
        let (folder, title) = (folder.to_owned(), file_name(title));
        let (socket, root) = self.nfs_address();
        let work = move || {
            /// Where others are about to mount something, which the system does not know yet.
            static CHOSEN: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

            // The system only knows the real path of what is mounted.
            fs::DirBuilder::new().recursive(true).mode(0o700).create(&folder)?;
            let folder = fs::canonicalize(folder)?;
            let mut chosen = lock(&CHOSEN);
            let taken: Vec<_> = mount::mounted().into_iter().map(|(path, _)| path).collect();
            let mut free = numbered(&title).map(|name| folder.join(name)).filter(|path| {
                // Even looking at the others could take long, if they do not answer.
                !chosen.contains(path)
                    && !taken.iter().any(|taken| taken == path.as_os_str().as_encoded_bytes())
            });
            let place = free.next().ok_or_else(|| io::Error::from(io::ErrorKind::AlreadyExists))?;
            chosen.push(place.clone());
            drop(chosen);
            // The kernel uses the export name as the volume name, including the
            // number that distinguishes two mounts with the same title.
            let name = place.file_name().unwrap_or_default().to_string_lossy();
            let mount = || {
                fs::DirBuilder::new().recursive(true).mode(0o700).create(&place)?;
                let source =
                    mount::Source { socket: &socket, root: &root, name: &name, is_browsable };
                mount::mount(&source, &place).inspect_err(|_| drop(fs::remove_dir(&place)))
            };
            let result = mount();
            lock(&CHOSEN).retain(|chosen| *chosen != place);
            result.map(|()| (Watcher::new(&place), place))
        };
        let (watcher, place) = blocking(work)
            .await
            .map_err(|error| failed(&error, text_later!("couldn't mount the drive: {error}")))?;
        *lock(&self.watcher) = watcher;
        *lock(&self.mounted) = Some(place.clone());
        Ok(place)
    }

    /// Fails while an app still uses something on it, unless `force` is set.
    pub async fn unmount(&self, force: bool) -> Result<()> {
        let Some(place) = self.mounted() else { return Ok(()) };
        let work = move || {
            let is_there = |place: &Path| {
                let place = place.as_os_str().as_encoded_bytes();
                mount::mounted().iter().any(|(path, _)| path == place)
            };
            // Somebody may have been faster, such as Finder.
            if is_there(&place) {
                mount::unmount(&place, force)?;
            }
            let _ = fs::remove_dir(&place);
            Ok(())
        };
        blocking(work)
            .await
            .map_err(|error| failed(&error, text_later!("couldn't eject the drive: {error}")))?;
        *lock(&self.watcher) = None;
        *lock(&self.mounted) = None;
        Ok(())
    }
}

#[cfg(target_os = "linux")]
impl Drive {
    /// Makes it appear in file managers, with this `title`, and `origin` for where it comes from. The place
    /// in `folder` is chosen here. See also [`clean_mounts`].
    pub async fn mount(&self, folder: &Path, title: &str, origin: &str) -> Result<PathBuf> {
        if let Some(place) = self.mounted() {
            return Ok(place);
        }
        let (folder, title) = (folder.to_owned(), file_name(title));
        let (volume, origin) = (self.volume.clone(), format!("{origin}:/"));
        let (current, observer) = (Arc::downgrade(&self.mount), self.volume.observer.clone());
        let on_eject = move || {
            let Some(current) = current.upgrade() else { return };
            let observer = observer.clone();
            // This is called by who has to come to an end first.
            std::thread::spawn(move || {
                let mount = lock(&current).take();
                if let Some(mount) = mount {
                    mount.discard();
                }
                observer.ejected();
            });
        };
        let work = move || fuse_mount::Mount::new(&volume, &folder, &title, &origin, on_eject);
        let mount = blocking(work)
            .await
            .map_err(|error| failed(&error, text_later!("couldn't mount the drive: {error}")))?;
        let place = mount.place.clone();
        *lock(&self.mount) = Some(mount);
        Ok(place)
    }

    /// Fails while an app still uses something on it, unless `force` is set.
    pub async fn unmount(&self, force: bool) -> Result<()> {
        let Some(mut mount) = lock(&self.mount).take() else { return Ok(()) };
        let files = mount.files.clone();
        let current = self.mount.clone();
        let work = move || match mount.unmount(force) {
            Ok(()) => {
                mount.discard();
                Ok(())
            }
            Err(error) => {
                *lock(&current) = Some(mount);
                Err(error)
            }
        };
        blocking(work)
            .await
            .map_err(|error| failed(&error, text_later!("couldn't eject the drive: {error}")))?;
        let _ = tokio::time::timeout(Duration::from_secs(3), files.tidy()).await;
        Ok(())
    }
}

/// If a Starport that had drives in this folder was not able to put them away, nobody answers for them any
/// more. So this does it. Those of another Starport that is still running stay.
#[cfg(target_os = "linux")]
pub fn clean_mounts(folder: &Path) {
    fuse_mount::clean(folder);
}

/// Prepares a folder for mounting drives in it. If a Starport that had some there was not able to put them
/// away, nobody answers for them any more, and whoever looks at them has to wait for that. So this does it.
/// For as long as the result is kept, another Starport leaves them alone.
#[cfg(target_os = "macos")]
pub fn claim_mounts(folder: &Path) -> Result<Option<Claim>> {
    let claimed = claim(folder)
        .map_err(|error| failed(&error, text_later!("couldn't prepare for drives: {error}")))?;
    if claimed.is_some() {
        let folder = fs::canonicalize(folder).unwrap_or_else(|_| folder.to_owned());
        for (path, kind) in mount::mounted() {
            let path = RemotePath::new(path);
            let path = Path::new(std::ffi::OsStr::from_bytes(path.as_bytes()));
            if kind == "nfs" && path.starts_with(&folder) {
                let result = mount::unmount(path, true);
                tracing::info!(?result, path = %path.display(), "a drive was left behind");
            }
        }
        for entry in fs::read_dir(&folder).into_iter().flatten().flatten() {
            // Only works for empty folders, which is just as well.
            let _ = fs::remove_dir(entry.path());
        }
    }
    Ok(claimed)
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn failed(error: &io::Error, text: &str) -> Error {
    let kind = match error.kind() {
        io::ErrorKind::PermissionDenied => ErrorKind::PermissionDenied,
        io::ErrorKind::Unsupported => ErrorKind::Unsupported,
        _ => ErrorKind::LocalIo,
    };
    Error::new(kind, fill(localize(text), &[("error", error)]))
}

/// The system may take its time for this, and asks us in the meantime.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    tokio::task::spawn_blocking(work).await.map_err(io::Error::other)?
}

/// Finder shows the name of the folder in which something is mounted, and so do other file managers.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn file_name(title: &str) -> String {
    let name: String = title
        .chars()
        .map(|letter| if matches!(letter, '/' | ':' | '\0') { '-' } else { letter })
        .take(80)
        .collect();
    match name.trim_start_matches('.').trim() {
        "" => "Starport".into(),
        name => name.into(),
    }
}

/// The `title`, and what else to try if that is taken, as two servers may have the same one.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn numbered(title: &str) -> impl Iterator<Item = String> {
    (1..100).map(move |number| match number {
        1 => title.to_owned(),
        _ => format!("{title} {number}"),
    })
}

/// A folder that no other Starport uses for as long as this is kept.
#[derive(Debug)]
pub struct Claim(fs::File);

impl Drop for Claim {
    fn drop(&mut self) {
        // Closing the file is not enough. A process that is being started has it as well for a moment.
        if let Err(error) = self.0.unlock() {
            tracing::warn!(%error, "a folder may stay locked");
        }
    }
}

/// Creates a folder that is nobody else's business. `None` if another Starport is using it.
fn claim(folder: &Path) -> io::Result<Option<Claim>> {
    // On Windows, that is up to the folder above.
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    builder.recursive(true).create(folder)?;
    let options = fs::OpenOptions::new().write(true).create(true).truncate(false).clone();
    let file = options.open(folder.join(".lock"))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(Claim(file))),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(error)) => Err(error),
    }
}

/// For tests, which have to talk to the drive as a Mac does, wherever they run.
#[cfg(unix)]
#[doc(hidden)]
impl Drive {
    fn nfs_address(&self) -> (PathBuf, Vec<u8>) {
        let (dir, root) = self.nfs.get().expect("listening");
        (dir.path().join("nfs"), root.clone())
    }

    pub async fn address(&self) -> (PathBuf, Vec<u8>) {
        lock(&self.volume.state).is_mac = true;
        if self.nfs.get().is_none() {
            self.speak_nfs().expect("a socket");
        }
        self.nfs_address()
    }
}
