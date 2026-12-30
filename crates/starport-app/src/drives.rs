//! Servers as network drives, so that every app can use what is on them. They are there for as long as
//! we are connected.
//!
//! The work is done in `starport-drive`. This decides when, and puts what happens into words.

use std::{
    ffi::{OsStr, OsString},
    fs, io,
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::DirBuilderExt,
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
    time::Duration,
};

use sha2::{Digest, Sha256};
use starport_client::{DriveMode, KnownServer, Running, detach, run};
use starport_core::{Error, ErrorKind, RemotePath, Result, local_name};
use starport_drive::{Drive, Observer, Pace, Pending, Report};
use starport_text::{fill, localize, plural, text, text_later};
use tokio::{sync::OnceCell, task::JoinSet};

use crate::{
    App, Change, Connection, SavedServer, Status, WeakApp, display_name, lock, number,
    words::{capitalized, name_or_count, part, quoted},
};

/// There may be thousands of changes when a folder is copied.
const PAUSE: Duration = Duration::from_millis(200);
/// How often to report progress.
const BEAT: Duration = Duration::from_millis(500);
/// How long quitting may take. Whatever is not put away by then is by the system.
const PATIENCE: Duration = Duration::from_secs(8);
/// How many there can be of one server at the same time.
const SLOTS: usize = 3;

#[derive(Default)]
pub struct Center {
    /// Where they appear. Not known before they are wanted.
    folder: OnceLock<PathBuf>,
    /// Whether what was left in `folder` is gone.
    is_clean: OnceCell<()>,
    /// We are about to quit.
    is_over: AtomicBool,
    /// Servers that are connected, and those that were not done when they still were.
    drives: Mutex<Vec<Arc<ServerDrive>>>,
    is_beating: AtomicBool,
}

#[derive(Clone, Copy)]
enum FailedAction {
    Mount,
    Resume,
}

enum State {
    Starting,
    Mounted(PathBuf),
    /// Not in file managers, because the user has put it away there or does not want to have it. Still
    /// uploads what is left.
    Ejected,
    Failed(Error, FailedAction),
    Disconnected,
}

struct ServerDrive {
    connection: Arc<Connection>,
    app: WeakApp,
    /// Mounting and unmounting take a while, and only one of them can go on at a time.
    turn: tokio::sync::Mutex<()>,
    now: Mutex<Now>,
    /// Those that used the same storage, and have to be done with it first.
    before: Mutex<Vec<Arc<ServerDrive>>>,
    is_updating: AtomicBool,
}

struct Now {
    state: State,
    /// What it is called where it is mounted.
    title: String,
    /// The start folder of the server, as it was when `drives` were started.
    start: String,
    /// The main drive (mounted when wanted), followed by extra slots draining leftover uploads.
    drives: Vec<Arc<Drive>>,
    /// What the server does not have yet, paired with the drive slot that holds each file.
    pending: Vec<(Arc<Drive>, Pending)>,
    /// What the server does not have yet, across all slots.
    report: Report,
    /// Files that somebody else has changed as well, and what ours are called now.
    kept_both: Vec<(RemotePath, RemotePath)>,
}

#[derive(Clone)]
pub struct DriveNote {
    pub kind: DriveNoteKind,
    pub status: Status,
    drive: Arc<ServerDrive>,
    /// The specific drive slot holding `file`, for stuck files.
    owner: Option<Arc<Drive>>,
    /// The file it is about, if there is only one.
    file: Option<u64>,
    path: Option<RemotePath>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveNoteKind {
    Failure,
    /// All that will still happen by itself.
    Uploads,
    /// The server does not want a file, so the user has to decide what is to become of it.
    Stuck,
    /// Somebody else has changed a file as well.
    KeptBoth,
    /// The user has disconnected before everything was uploaded.
    LeftBehind,
}

impl Center {
    /// Puts away what a Starport that has crashed left there, the first time.
    async fn clean(&self) {
        let Some(folder) = self.folder.get().cloned() else { return };
        let work = || async {
            let work = move || starport_drive::clean_mounts(&folder);
            let _ = tokio::task::spawn_blocking(work).await;
        };
        self.is_clean.get_or_init(work).await;
    }
}

impl App {
    /// From now on, servers appear in `folder` while they are connected, if the user wants that. Also
    /// goes on with what was not uploaded the last time.
    pub fn start_drives(&self, folder: PathBuf) {
        if self.0.drives.folder.set(folder).is_err() {
            return;
        }
        let app = self.clone();
        detach(async move { app.0.drives.clean().await });
        for connection in self.connections() {
            self.drive_connected(&connection);
        }
        for server in self.servers() {
            if self.has_leftovers(&server)
                && let Ok(connection) = self.open(&server)
            {
                // This is all it takes for it to connect.
                detach(async move { drop(connection.client().home().await) });
            }
        }
    }

    /// Before quitting. What was not uploaded is kept for the next time.
    pub fn stop_drives(&self) -> Running<()> {
        self.0.drives.is_over.store(true, SeqCst);
        let drives = lock(&self.0.drives.drives).clone();
        for drive in &drives {
            drive.disconnected();
        }
        run(async move {
            // At the same time, or else one that takes long would keep the others from being put away.
            let mut all = JoinSet::new();
            for drive in drives {
                all.spawn(async move { drive.close().await });
            }
            let all = tokio::time::timeout(PATIENCE, all.join_all()).await;
            all.map(drop).map_err(|_| starport_client::cancelled())
        })
    }

    fn drive(&self, connection: &Arc<Connection>) -> Arc<ServerDrive> {
        let mut drives = lock(&self.0.drives.drives);
        if let Some(known) = drives.iter().find(|d| Arc::ptr_eq(&d.connection, connection)) {
            return known.clone();
        }
        // This one goes on with what the last one has left.
        let server = connection.server();
        let (before, others) = std::mem::take(&mut *drives).into_iter().partition(|drive| {
            drive.is_disconnected() && drive.connection.server().is_same_connection(&server)
        });
        *drives = others;
        let new = Arc::new(ServerDrive {
            connection: connection.clone(),
            app: self.downgrade(),
            turn: tokio::sync::Mutex::default(),
            now: Mutex::new(Now {
                state: State::Starting,
                title: String::new(),
                start: String::new(),
                drives: Vec::new(),
                pending: Vec::new(),
                report: Report::default(),
                kept_both: Vec::new(),
            }),
            before: Mutex::new(before),
            is_updating: AtomicBool::default(),
        });
        drives.push(new.clone());
        new
    }

    /// A server has let us in.
    pub(crate) fn drive_connected(&self, connection: &Arc<Connection>) {
        let center = &self.0.drives;
        let is_known =
            || lock(&center.drives).iter().any(|d| Arc::ptr_eq(&d.connection, connection));
        let is_ours = self.connections().iter().any(|other| Arc::ptr_eq(other, connection));
        if center.folder.get().is_none()
            || center.is_over.load(SeqCst)
            || !connection.is_established()
            || !is_ours
            || is_known()
        {
            return;
        }
        let mode = self.settings().drives;
        if mode != DriveMode::OnRequest {
            let drive = self.drive(connection);
            detach(async move {
                drive.mount(false).await;
                let is_there = matches!(lock(&drive.now).state, State::Mounted(_));
                if is_there && mode == DriveMode::MountAndOpen {
                    drive.app.changed(Change::Mounted(drive.connection.clone()));
                }
            });
        } else if self.has_leftovers(&connection.server()) {
            // They were promised to be uploaded, whether anybody wants to see the server or not.
            let drive = self.drive(connection);
            detach(async move { drive.resume().await });
        }
    }

    /// It may have another name or start folder now.
    pub(crate) fn drive_server_changed(&self, connection: &Arc<Connection>) {
        let drives = lock(&self.0.drives.drives).clone();
        if let Some(drive) = drives.into_iter().find(|d| Arc::ptr_eq(&d.connection, connection)) {
            detach(async move { drive.renew().await });
        }
    }

    pub(crate) fn drive_disconnected(&self, connection: &Arc<Connection>) {
        let drives = lock(&self.0.drives.drives).clone();
        let drive = drives.into_iter().find(|d| Arc::ptr_eq(&d.connection, connection));
        let Some(drive) = drive else { return };
        drive.disconnected();
        let app = self.downgrade();
        detach(async move {
            drive.close().await;
            let Some(app) = app.get() else { return };
            if lock(&drive.now).report.files.is_empty() {
                lock(&app.0.drives.drives).retain(|other| !Arc::ptr_eq(other, &drive));
            }
            app.0.host.changed(Change::Drives);
        });
    }

    /// The user has changed their mind about whether they want to have servers there. What they have
    /// ejected or opened since stays that way otherwise.
    pub(crate) fn drives_wanted(&self, are_wanted: bool) {
        if are_wanted {
            for connection in self.connections() {
                self.drive_connected(&connection);
            }
        }
        for drive in lock(&self.0.drives.drives).clone() {
            detach(async move {
                match are_wanted {
                    true => drive.mount(false).await,
                    false => drive.unmount().await,
                }
            });
        }
    }

    pub(crate) fn drives_network_changed(&self) {
        for drive in lock(&self.0.drives.drives).clone() {
            drive.retry(false);
        }
    }

    /// Where other apps find what is at `paths`, or else `folder`, or else all of the server. Mounts it
    /// even if the user usually does not want that.
    pub fn reveal(
        &self,
        paths: Vec<RemotePath>,
        folder: Option<RemotePath>,
        connection: &Arc<Connection>,
    ) -> Running<Vec<PathBuf>> {
        let (app, connection) = (self.clone(), connection.clone());
        run(async move {
            if connection.sudo().is_some() {
                return Err(Error::new(
                    ErrorKind::Unsupported,
                    &text!(
                        "Mounted drives use your regular login. Exit sudo mode to open files in another app, or download a copy."
                    ),
                ));
            }
            if app.0.drives.folder.get().is_none() || app.0.drives.is_over.load(SeqCst) {
                return Err(starport_client::cancelled());
            }
            let drive = app.drive(&connection);
            // Goes on even if nobody waits for it any more.
            let mounting = drive.clone();
            let _ = tokio::spawn(async move { mounting.mount(true).await }).await;
            let now = lock(&drive.now);
            let (State::Mounted(place), Some(drive)) = (&now.state, now.drives.first()) else {
                return Err(match &now.state {
                    State::Failed(error, _) => error.clone(),
                    _ => starport_client::cancelled(),
                });
            };
            let local = |path: &RemotePath| local_path(place, drive.folder(), path);
            Ok(match (paths.as_slice(), folder) {
                ([], Some(folder)) => vec![local(&folder)],
                ([], None) => vec![place.clone()],
                (paths, _) => paths.iter().map(local).collect(),
            })
        })
    }

    // From one start to the next

    /// Whether changes that were made in the drive of this server are not on it yet.
    pub fn has_leftovers(&self, server: &SavedServer) -> bool {
        storages(&self.0.folder, server, &self.known_servers())
            .iter()
            .any(|storage| has_leftovers(storage))
    }

    // What there is to say

    /// Everything about drives that the user may want to know.
    pub fn drive_notes(&self) -> Vec<DriveNote> {
        lock(&self.0.drives.drives).iter().flat_map(ServerDrive::notes).collect()
    }

    pub fn unsent_files(&self) -> Vec<String> {
        let drives = lock(&self.0.drives.drives).clone();
        let connected = drives.iter().filter(|drive| !drive.is_disconnected());
        let mut files: Vec<_> = connected
            .flat_map(|drive| lock(&drive.now).drives.clone())
            .flat_map(|drive| drive.report().files)
            .collect();
        files.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        files.into_iter().map(|file| display_name(&file.path)).collect()
    }

    /// What to say before quitting, if there is anything that is not done.
    pub fn quit_warning(&self) -> Option<String> {
        let mut said = Vec::new();
        if self.is_deleting() {
            // All others go on the next time.
            said.push(text!(
                "Some of what you are deleting, or doing as root, is not finished. Quitting now will stop it."
            ));
        }
        if self.is_syncing() {
            said.push(text!(
                "Folders are being synchronized. If you quit now, the rest is found the next time you \
                 synchronize them."
            ));
        }
        match self.unsent_files().as_slice() {
            [] => {}
            [file] => said.push(text!(
                "“{file}” is not on the server yet. The upload resumes when you next open Starport."
            )),
            files => said.push(plural!(
                files.len(),
                "{count} file hasn't finished uploading to the server. The upload will resume \
                 when you next open Starport.",
                "{count} files hasn't finished uploading to the server. The uploads will resume \
                 when you next open Starport.",
                count = number(files.len() as u64)
            )),
        }
        (!said.is_empty()).then(|| said.join("\n\n"))
    }

    pub fn is_sending(&self) -> bool {
        lock(&self.0.drives.drives).iter().any(|drive| drive.is_uploading())
    }

    pub fn clear_finished_drives(&self) {
        {
            let mut drives = lock(&self.0.drives.drives);
            for drive in &*drives {
                lock(&drive.now).kept_both.clear();
            }
            // Those that are still being put away are not cleared, as quitting waits for them.
            drives.retain(|drive| !drive.is_disconnected() || !lock(&drive.now).drives.is_empty());
        }
        self.0.host.changed(Change::Drives);
    }

    /// Reports progress for as long as there is any.
    fn beat_for_drives(&self) {
        if self.0.drives.is_beating.swap(true, SeqCst) {
            return;
        }
        let app = self.downgrade();
        detach(async move {
            loop {
                tokio::time::sleep(BEAT).await;
                let Some(app) = app.get() else { return };
                let drives = lock(&app.0.drives.drives).clone();
                let busy: Vec<_> = drives.iter().filter(|drive| drive.is_uploading()).collect();
                if busy.is_empty() {
                    app.0.drives.is_beating.store(false, SeqCst);
                    return;
                }
                for drive in busy {
                    drive.update();
                }
                app.0.host.changed(Change::Progress);
            }
        });
    }
}

/// Starts every free slot that still has leftover uploads, or else the first free unused slot.
async fn start_available(
    storages: Vec<PathBuf>,
    connection: &Arc<Connection>,
    start: &str,
    observer: &Arc<dyn Observer>,
) -> Result<Vec<Arc<Drive>>> {
    let (used, unused): (Vec<_>, Vec<_>) =
        storages.into_iter().partition(|storage| has_leftovers(storage));
    let client = connection.client();
    let folder = starport_drive::top_folder(client, start).await?;
    let mut started = Vec::new();
    let mut last = starport_client::cancelled();
    for storage in used {
        let (client, observer) = (client.clone(), observer.clone());
        match Drive::start(client, folder.clone(), &storage, Pace::default(), observer).await {
            Ok(drive) => started.push(Arc::new(drive)),
            Err(error) if error.kind == ErrorKind::AlreadyExists => last = error,
            Err(error) => {
                close_drives(started).await;
                return Err(error);
            }
        }
    }
    if !started.is_empty() {
        return Ok(started);
    }
    for storage in unused {
        let (client, observer) = (client.clone(), observer.clone());
        match Drive::start(client, folder.clone(), &storage, Pace::default(), observer).await {
            Ok(drive) => return Ok(vec![Arc::new(drive)]),
            Err(error) if error.kind == ErrorKind::AlreadyExists => last = error,
            Err(error) => return Err(error),
        }
    }
    Err(last)
}

async fn close_drives(drives: Vec<Arc<Drive>>) {
    if drives.is_empty() {
        return;
    }
    let _ = tokio::task::spawn_blocking(move || {
        for drive in drives {
            drive.close();
        }
    })
    .await;
}

struct Combined {
    report: Report,
    pending: Vec<(Arc<Drive>, Pending)>,
    finished_extras: Vec<Arc<Drive>>,
}

fn combine_reports(drives: &[Arc<Drive>]) -> Combined {
    let mut report = Report::default();
    let mut pending = Vec::new();
    let mut finished_extras = Vec::new();
    for (index, drive) in drives.iter().enumerate() {
        let part = drive.report();
        if index > 0 && part.files.is_empty() {
            finished_extras.push(drive.clone());
            continue;
        }
        report.bytes += part.bytes;
        report.bytes_done += part.bytes_done;
        for file in part.files {
            pending.push((drive.clone(), file.clone()));
            report.files.push(file);
        }
    }
    report.files.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    pending.sort_unstable_by(|(_, a), (_, b)| a.path.cmp(&b.path));
    Combined { report, pending, finished_extras }
}

fn has_leftovers(storage: &Path) -> bool {
    let mut files = fs::read_dir(storage).into_iter().flatten().flatten();
    files.any(|file| file.path().extension().is_some_and(|extension| extension == "json"))
}

/// Where something on the server is on this computer. What is outside of the folder that the drive shows is
/// there as well, just not listed.
fn local_path(place: &Path, root: &RemotePath, path: &RemotePath) -> PathBuf {
    let (between, rest) = match path.is_inside(root) {
        true => ("/", &path.as_bytes()[root.as_bytes().len()..]),
        false => ("/.server/", path.as_bytes()),
    };
    let rest = &rest[rest.iter().take_while(|byte| **byte == b'/').count()..];
    let mut whole = place.as_os_str().to_owned().into_vec();
    if !rest.is_empty() || between != "/" {
        whole.extend(between.as_bytes());
        // Names on servers do not have to be text.
        whole.extend(rest);
    }
    std::ffi::OsString::from_vec(whole).into()
}

impl ServerDrive {
    fn is_disconnected(&self) -> bool {
        matches!(lock(&self.now).state, State::Disconnected)
    }

    fn is_uploading(&self) -> bool {
        let now = lock(&self.now);
        !matches!(now.state, State::Disconnected) && now.report.is_busy()
    }

    fn changed(&self) {
        self.app.changed(Change::Drives);
    }

    fn show(&self, state: State) {
        {
            let mut now = lock(&self.now);
            // There is no way back from that.
            if matches!(now.state, State::Disconnected) {
                return;
            }
            now.state = state;
        }
        self.changed();
    }

    fn is_wanted(&self) -> bool {
        self.app.get().is_some_and(|app| app.settings().drives != DriveMode::OnRequest)
    }

    // Mounting

    /// Makes sure that it is there. `always` is for when the user has asked for this very one.
    async fn mount(self: &Arc<Self>, always: bool) {
        let _turn = self.turn.lock().await;
        let is_there = matches!(lock(&self.now).state, State::Mounted(_));
        if is_there {
            self.renew_in_turn().await;
        } else if !self.is_disconnected() && (always || self.is_wanted()) {
            self.mount_in_turn().await;
        }
    }

    /// Mounts it again if the user calls the server something else by now, or starts in another folder.
    async fn renew(self: &Arc<Self>) {
        let _turn = self.turn.lock().await;
        self.renew_in_turn().await;
    }

    async fn renew_in_turn(self: &Arc<Self>) {
        let server = self.connection.server();
        let (place, drive) = {
            let now = lock(&self.now);
            let (State::Mounted(place), Some(drive)) = (&now.state, now.drives.first()) else {
                return;
            };
            if now.title == server.title() && now.start == server.folder {
                return;
            }
            (place.clone(), drive.clone())
        };
        self.show(State::Starting);
        match drive.unmount(false).await {
            Ok(()) => self.mount_in_turn().await,
            // Some app has a file open there, which matters more. There will be another time.
            Err(_) => self.show(State::Mounted(place)),
        }
    }

    async fn mount_in_turn(self: &Arc<Self>) {
        self.show(State::Starting);
        let mounted = async {
            let app = self.app.get().ok_or_else(starport_client::cancelled)?;
            let folder = app.0.drives.folder.get().ok_or_else(starport_client::cancelled)?;
            let drive = self.started(&app).await?;
            app.0.drives.clean().await;
            // What was started is put away by whoever has disconnected.
            if self.is_disconnected() {
                return Err(starport_client::cancelled());
            }
            let server = self.connection.server();
            lock(&self.now).title = server.title().into();
            drive.mount(folder, server.title(), &server.subtitle()).await
        };
        // Disconnecting in the meantime comes after this, and takes care of it.
        self.show(match mounted.await {
            Ok(place) => State::Mounted(place),
            Err(error) => State::Failed(error, FailedAction::Mount),
        });
    }

    /// Goes on with what is left to upload, without mounting it.
    async fn resume(self: &Arc<Self>) {
        let _turn = self.turn.lock().await;
        {
            let now = lock(&self.now);
            if !now.drives.is_empty() || matches!(now.state, State::Disconnected) {
                return;
            }
        }
        self.show(State::Starting);
        let Some(app) = self.app.get() else { return };
        self.show(match self.started(&app).await {
            Ok(_) => State::Ejected,
            Err(error) => State::Failed(error, FailedAction::Resume),
        });
    }

    async fn started(self: &Arc<Self>, app: &App) -> Result<Arc<Drive>> {
        let server = self.connection.server();
        let known = {
            let now = lock(&self.now);
            now.drives.first().filter(|_| now.start == server.folder).cloned()
        };
        if let Some(drive) = known {
            return Ok(drive);
        }
        // One that starts elsewhere, if any. The new one goes on with what it has left.
        self.stop().await;
        self.close_before().await;
        let listener: Arc<dyn Observer> = Arc::new(Listener(Arc::downgrade(self)));
        let storages = storages(&app.0.folder, &server, &app.known_servers());
        let drives = start_available(storages, &self.connection, &server.folder, &listener).await?;
        let primary = drives[0].clone();
        {
            let mut now = lock(&self.now);
            (now.drives, now.start) = (drives, server.folder);
        }
        self.update();
        Ok(primary)
    }

    /// Puts it away, but goes on with uploading.
    async fn unmount(&self) {
        let _turn = self.turn.lock().await;
        let drive = {
            let now = lock(&self.now);
            let State::Mounted(_) = now.state else { return };
            now.drives.first().cloned()
        };
        if let Some(drive) = drive.filter(|_| !self.is_wanted()) {
            put_away(&drive).await;
            self.show(State::Ejected);
        }
    }

    fn disconnected(self: &Arc<Self>) {
        self.update();
        self.show(State::Disconnected);
    }

    /// What was not uploaded is kept for the next time. Does nothing if it was closed before, but waits for
    /// that.
    async fn close(&self) {
        self.show(State::Disconnected);
        let _turn = self.turn.lock().await;
        self.close_before().await;
        self.stop().await;
    }

    async fn close_before(&self) {
        let before = std::mem::take(&mut *lock(&self.before));
        for other in before {
            Box::pin(other.close()).await;
        }
    }

    async fn stop(&self) {
        let drives = lock(&self.now).drives.clone();
        if drives.is_empty() {
            return;
        }
        put_away(&drives[0]).await;
        let report = combine_reports(&drives).report;
        // Writes what is left to the disk.
        close_drives(drives).await;
        let mut now = lock(&self.now);
        now.report = report;
        now.pending.clear();
        now.drives.clear();
    }

    // Files on their way

    fn update(self: &Arc<Self>) {
        let drives = lock(&self.now).drives.clone();
        if drives.is_empty() {
            return;
        }
        // Not while locked, as the drive may be telling us something at the same time.
        let Combined { report, pending, finished_extras } = combine_reports(&drives);
        let news = {
            let mut now = lock(&self.now);
            if !finished_extras.is_empty() {
                now.drives.retain(|d| !finished_extras.iter().any(|done| Arc::ptr_eq(done, d)));
            }
            now.report = report;
            let old = std::mem::replace(&mut now.pending, pending);
            let was_stuck = |owner: &Arc<Drive>, file: &Pending| {
                old.iter().any(|(d, o)| Arc::ptr_eq(d, owner) && o.id == file.id && o.is_stuck)
            };
            now.pending
                .iter()
                .filter(|(owner, file)| file.is_stuck && !was_stuck(owner, file))
                .cloned()
                .collect::<Vec<_>>()
        };
        if !finished_extras.is_empty() {
            detach(close_drives(finished_extras));
        }
        if let Some(app) = self.app.get() {
            for (owner, file) in news {
                app.0.host.changed(Change::DriveNews(self.stuck(&owner, &file)));
            }
            if self.is_uploading() {
                app.beat_for_drives();
            }
        }
        self.changed();
    }

    fn retry(self: &Arc<Self>, even_stuck: bool) {
        let (failed, drives) = {
            let now = lock(&self.now);
            let failed = match now.state {
                State::Failed(_, action) => Some(action),
                _ => None,
            };
            (failed, now.drives.clone())
        };
        if let Some(action) = failed
            && even_stuck
        {
            let this = self.clone();
            detach(async move {
                match action {
                    FailedAction::Mount => this.mount(true).await,
                    FailedAction::Resume => match this.is_wanted() {
                        true => this.mount(true).await,
                        false => this.resume().await,
                    },
                }
            });
        }
        if !drives.is_empty() {
            for drive in drives {
                drive.retry(even_stuck);
            }
            // If it does not help, that is news.
            self.update();
        }
    }

    // Words

    fn notes(self: &Arc<Self>) -> Vec<DriveNote> {
        let now = lock(&self.now);
        if let State::Disconnected = now.state {
            return if now.report.files.is_empty() { vec![] } else { vec![self.left_behind(&now)] };
        }
        let stuck = now.pending.iter().filter(|(_, file)| file.is_stuck);
        let mut notes: Vec<_> = stuck.map(|(owner, file)| self.stuck(owner, file)).collect();
        if let State::Failed(error, _) = &now.state {
            notes.push(self.failure(error));
        }
        if now.report.is_busy() {
            notes.push(self.uploads(&now.report));
        }
        notes.extend(now.kept_both.iter().map(|(file, copy)| self.kept_both(file, copy)));
        notes
    }

    fn note(self: &Arc<Self>, kind: DriveNoteKind, title: String, detail: String) -> DriveNote {
        let is_problem = matches!(kind, DriveNoteKind::Failure | DriveNoteKind::Stuck);
        let status = Status { title, detail, progress: None, is_problem };
        DriveNote { kind, status, drive: self.clone(), owner: None, file: None, path: None }
    }

    fn title(&self) -> String {
        quoted(self.connection.server().title())
    }

    fn failure(self: &Arc<Self>, error: &Error) -> DriveNote {
        let title = text!("{server} couldn't be shown in other apps", server = self.title());
        self.note(DriveNoteKind::Failure, title, capitalized(&error.message))
    }

    fn uploads(self: &Arc<Self>, report: &Report) -> DriveNote {
        let files: Vec<_> = report.files.iter().filter(|file| !file.is_stuck).collect();
        let (what, server) = (count(&files), self.title());
        let problem = files.iter().find_map(|file| file.problem.as_ref());
        if let Some(problem) = problem.filter(|_| !files.iter().any(|file| file.is_uploading)) {
            let title = not_there(&files, &server);
            return self.note(DriveNoteKind::Uploads, title, capitalized(&problem.message));
        }
        let detail = match report.bytes {
            0 => text!("Waiting…"),
            all => part(report.bytes_done, all),
        };
        let title = text!("Uploading {what} to {server}");
        let mut note = self.note(DriveNoteKind::Uploads, title, detail);
        note.status.progress = Some(report.bytes_done as f64 / report.bytes.max(1) as f64);
        note
    }

    fn stuck(self: &Arc<Self>, owner: &Arc<Drive>, file: &Pending) -> DriveNote {
        let name = display_name(&file.path);
        let problem = file.problem.as_ref().map_or("", |error| error.message.as_str());
        let detail = capitalized(starport_client::without_path(problem, &name));
        let title = text!("“{name}” couldn't be saved to the server");
        let mut note = self.note(DriveNoteKind::Stuck, title, detail);
        note.owner = Some(owner.clone());
        note.file = Some(file.id);
        note.path = Some(file.path.clone());
        note
    }

    fn kept_both(self: &Arc<Self>, file: &RemotePath, copy: &RemotePath) -> DriveNote {
        let title = text!("“{file}” was changed on the server as well", file = display_name(file));
        let detail = text!("Yours is next to it as “{copy}”.", copy = display_name(copy));
        let mut note = self.note(DriveNoteKind::KeptBoth, title, detail);
        note.path = Some(copy.clone());
        note
    }

    fn left_behind(self: &Arc<Self>, now: &Now) -> DriveNote {
        let files: Vec<_> = now.report.files.iter().collect();
        let title = not_there(&files, &self.title());
        let detail = text!("Uploads resume when you next connect.");
        self.note(DriveNoteKind::LeftBehind, title, detail)
    }
}

fn count(files: &[&Pending]) -> String {
    name_or_count(files, |file| display_name(&file.path))
}

fn not_there(files: &[&Pending], server: &str) -> String {
    match files {
        [file] => text!("{file} is not on {server} yet", file = quoted(display_name(&file.path))),
        files => plural!(
            files.len(),
            "{count} item is not on {server} yet",
            "{count} items are not on {server} yet",
            count = number(files.len() as u64)
        ),
    }
}

impl DriveNote {
    pub fn connection(&self) -> &Arc<Connection> {
        &self.drive.connection
    }

    /// Whether both are about the same thing, even if there is something else to say by now.
    pub fn is_same(&self, other: &Self) -> bool {
        let same_owner = match (&self.owner, &other.owner) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        Arc::ptr_eq(&self.drive, &other.drive)
            && same_owner
            && (self.kind, self.file, &self.path) == (other.kind, other.file, &other.path)
    }

    /// Whether the user can make it go away.
    pub fn is_finished(&self) -> bool {
        matches!(self.kind, DriveNoteKind::KeptBoth | DriveNoteKind::LeftBehind)
    }

    pub fn file_name(&self) -> String {
        self.path.as_ref().map(display_name).unwrap_or_default()
    }

    /// Mounts or uploads again.
    pub fn retry(&self) {
        self.drive.retry(true);
    }

    fn file(&self) -> Result<(Arc<Drive>, u64)> {
        self.owner.clone().zip(self.file).ok_or_else(starport_client::cancelled)
    }

    /// Saves the user's version somewhere else, replacing what is there.
    pub fn save(&self, to: PathBuf) -> Running<()> {
        let file = self.file();
        run(async move {
            let (drive, id) = file?;
            let name = to.file_name().ok_or_else(starport_client::cancelled)?.to_owned();
            let work = move || {
                let (copy, mut temp) = unique_temp(&to, &name).map_err(cannot_save)?;
                let result = drive
                    .export_to(id, &mut temp)
                    .and_then(|()| temp.sync_all().map_err(cannot_save))
                    .and_then(|()| {
                        drop(temp);
                        fs::rename(&copy, &to).map_err(cannot_save)
                    });
                result.inspect_err(|_| drop(fs::remove_file(&copy)))
            };
            tokio::task::spawn_blocking(work).await.map_err(|_| starport_client::cancelled())?
        })
    }

    /// Goes back to what the server has. Before that, `trash` gets the user's version. If that does not
    /// work, nothing is lost.
    pub fn discard(
        &self,
        trash: impl FnOnce(&Path) -> io::Result<()> + Send + 'static,
    ) -> Running<()> {
        let (file, this) = (self.file(), self.clone());
        run(async move {
            let (drive, id) = file?;
            let app = this.drive.app.get().ok_or_else(starport_client::cancelled)?;
            // On the same disk as the home folder, as others may not have a trash.
            let folder = app.0.folder.join("Discarded").join(uuid::Uuid::new_v4().to_string());
            let name = this.path.as_ref().and_then(RemotePath::file_name).unwrap_or(b"file");
            let copy = folder.join(local_name(name));
            let exporting = drive.clone();
            let work = move || {
                let result = fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(&folder)
                    .map_err(|error| {
                        cannot(text_later!("cannot make room for it: {error}"), &error)
                    })
                    .and_then(|()| exporting.export(id, &copy))
                    .and_then(|()| {
                        trash(&copy).map_err(|error| {
                            cannot(text_later!("cannot move it to the trash: {error}"), &error)
                        })
                    });
                let _ = fs::remove_dir_all(&folder);
                let _ = folder.parent().map(fs::remove_dir);
                result
            };
            let trashed = tokio::task::spawn_blocking(work).await;
            trashed.map_err(|_| starport_client::cancelled())??;
            drive.discard(id).await?;
            this.drive.update();
            Ok(())
        })
    }
}

/// Where in `folder` drives keep what they need. The same for the same server, whatever it is called and
/// wherever it starts. There are several as only one drive can use each.
fn storages(folder: &Path, server: &SavedServer, known: &[KnownServer]) -> Vec<PathBuf> {
    let address = server.address();
    // If there is no way, nothing is going to be sent either.
    let address = address.routed(known).unwrap_or(address);
    let mut identity = serde_json::to_vec(&address.identity()).expect("text and numbers");
    if !address.jumps.is_empty() {
        // Private networks often use the same names for different servers. A saved server on the way there may
        // lead to another one now, where nobody wants what was meant for the previous one.
        identity.extend(serde_json::to_vec(&address.jumps).expect("text and numbers"));
    }
    let digest = Sha256::digest(identity);
    let name: String = digest[..10].iter().map(|byte| format!("{byte:02x}")).collect();
    let folder = folder.join("Drives");
    (1..=SLOTS).map(|slot| folder.join(format!("{name}-{slot}"))).collect()
}

fn unique_temp(to: &Path, name: &OsStr) -> io::Result<(PathBuf, fs::File)> {
    let base = name.as_bytes();
    let stem = &base[..base.len().min(200)];
    for _ in 0..16 {
        let mut hidden = Vec::with_capacity(1 + stem.len() + 33);
        hidden.push(b'.');
        hidden.extend_from_slice(stem);
        hidden.extend_from_slice(format!(".{}", uuid::Uuid::new_v4().simple()).as_bytes());
        let copy = to.with_file_name(OsString::from_vec(hidden));
        match fs::OpenOptions::new().write(true).create_new(true).open(&copy) {
            Ok(file) => return Ok((copy, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

fn cannot_save(error: io::Error) -> Error {
    cannot(text_later!("cannot save the copy: {error}"), &error)
}

fn cannot(text: &str, error: &io::Error) -> Error {
    Error::new(ErrorKind::LocalIo, fill(localize(text), &[("error", error)]))
}

async fn put_away(drive: &Drive) {
    if drive.unmount(false).await.is_err() {
        // Some app has a file open there. It would have to do without the server anyway.
        if let Err(error) = drive.unmount(true).await {
            tracing::warn!(%error, "a drive stays");
        }
    }
}

/// Hears what the drive has to say, in its threads.
struct Listener(Weak<ServerDrive>);

impl Observer for Listener {
    fn folder_changed(&self, folder: &RemotePath) {
        if let Some(drive) = self.0.upgrade() {
            drive.connection.changed(folder.clone());
        }
    }

    fn moved(&self, from: &RemotePath, to: &RemotePath, is_folder: bool) {
        if let Some(drive) = self.0.upgrade()
            && let Some(app) = drive.app.get()
        {
            app.moved(&drive.connection, from, to, is_folder);
        }
    }

    fn status_changed(&self) {
        let Some(drive) = self.0.upgrade() else { return };
        if !drive.is_updating.swap(true, SeqCst) {
            detach(async move {
                tokio::time::sleep(PAUSE).await;
                drive.is_updating.store(false, SeqCst);
                drive.update();
            });
        }
    }

    fn kept_both(&self, file: &RemotePath, copy: &RemotePath) {
        let Some(drive) = self.0.upgrade() else { return };
        lock(&drive.now).kept_both.push((file.clone(), copy.clone()));
        drive.app.changed(Change::DriveNews(drive.kept_both(file, copy)));
        drive.changed();
    }

    /// Also when it was us, but then there is nothing left to say about it.
    fn ejected(&self) {
        let Some(drive) = self.0.upgrade() else { return };
        if matches!(lock(&drive.now).state, State::Mounted(_)) {
            drive.show(State::Ejected);
        }
    }
}

#[cfg(test)]
mod tests {
    use starport_client::Jump;

    use super::*;

    #[test]
    fn finds_files_on_drives() {
        let find = |root: &str, path: &str| {
            local_path(Path::new("/home/me/Starport/A"), &root.into(), &path.into())
        };
        assert_eq!(find("/", "/"), Path::new("/home/me/Starport/A"));
        assert_eq!(find("/", "/etc/hosts"), Path::new("/home/me/Starport/A/etc/hosts"));
        assert_eq!(find("/srv", "/srv"), Path::new("/home/me/Starport/A"));
        assert_eq!(find("/srv", "/srv/www"), Path::new("/home/me/Starport/A/www"));
        assert_eq!(find("/srv", "/etc"), Path::new("/home/me/Starport/A/.server/etc"));
    }

    #[test]
    fn same_storages_only_for_same_server() {
        let of = |server: &SavedServer| storages(Path::new("/data"), server, &[]);
        let alias = SavedServer { host: "my-box".into(), user: "me".into(), ..Default::default() };
        let port22 = SavedServer { port: Some(22), ..alias.clone() };
        let keyed = SavedServer { ssh_key: Some("/keys/work".into()), ..alias.clone() };
        let empty_key = SavedServer { ssh_key: Some(String::new()), ..alias.clone() };
        let renamed = SavedServer { name: "Box".into(), folder: "/srv".into(), ..alias.clone() };
        assert_eq!(of(&alias).len(), SLOTS);
        assert_ne!(of(&alias), of(&port22));
        assert_ne!(of(&alias), of(&keyed));
        assert_eq!(of(&alias), of(&empty_key));
        assert_eq!(of(&alias), of(&renamed));

        let mut gate = SavedServer { host: "gate".into(), ..Default::default() };
        let through = vec![Jump::saved(gate.id.to_string())];
        let inner = SavedServer { through, ..alias.clone() };
        let behind = |gate: &SavedServer| storages(Path::new("/data"), &inner, &[gate.known()]);
        let before = behind(&gate);
        assert_ne!(before, of(&alias));
        gate.name = "Gate".into();
        assert_eq!(behind(&gate), before);
        gate.host = "other".into();
        assert_ne!(behind(&gate), before);
    }
}
