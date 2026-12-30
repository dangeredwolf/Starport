//! What the Linux app does that has nothing to do with GTK: saved servers, connections, questions and
//! transfers, including how they are put into words.
//!
//! A front end implements [`Host`] and reads the state from here whenever it is told that something
//! changed. Nothing here blocks, and everything may be called from any thread. Work goes on in
//! threads of our own, so front ends do not need Tokio: a [`Running`] can be awaited anywhere.

#[cfg(target_os = "linux")]
mod autostart;
mod connection;
#[cfg(target_os = "linux")]
mod drives;
mod files;
mod history;
mod host;
#[cfg(target_os = "linux")]
mod keyring;
#[cfg(target_os = "linux")]
mod offers;
mod properties;
mod questions;
mod secrets;
mod servers;
mod settings;
mod sync;
mod transfers;
#[cfg(target_os = "linux")]
mod tray;
mod tunnels;
mod words;

use std::{
    path::PathBuf,
    sync::{Arc, Mutex, Weak},
};

#[cfg(target_os = "linux")]
pub use autostart::BACKGROUND;
pub use connection::Connection;
#[cfg(target_os = "linux")]
pub use drives::{DriveNote, DriveNoteKind};
pub use files::{FileOrder, SortKey, display_name};
pub use history::{History, Location};
pub use host::{Change, Choice, Host, Picked, Question, SecretQuestion, Style};
#[cfg(target_os = "linux")]
pub use keyring::Keyring;
pub use properties::{contents_text, size_note, size_text};
pub use secrets::SecretStore;
pub use servers::SavedServer;
pub use starport_client::{
    Answer as SecretAnswer, AppSettings, Bookmark, Bookmarks, ClearRule, ClickAction, ConflictRule,
    DriveMode, FileItem, HashProgress, Hashes, Hashing, Item as TransferItem, Jump, JumpChoices,
    LaunchMode, Measure, Measured, Measurement, ModeEdit, Presence, Running, SavedTunnel,
    Scheme as Kind, Search, SearchState, SecretPurpose, SettingChange, TunnelPhase, TunnelReport,
    folder_editors, run, terminals,
};
pub use starport_client::{Direction, HistoryRule, MOST_TRANSFERS, Need, Status as Phase};
pub use starport_sync::{
    Action as SyncAction, Conflicts, End, Mode as SyncMode, Options as SyncOptions, Plan, Reason,
    Report as SyncReport, Step as SyncStep, Why,
};
pub use sync::{Side, Syncing};
pub use transfers::{Part, Parts, Transfer};
#[cfg(target_os = "linux")]
pub use tray::TrayAction;
pub use words::{
    Status, bytes, doing, failure, items, name_or_count, number, permission_classes,
    permission_rights, quoted, route, special_permissions, status,
};

use secrets::TrustedCertificates;
use servers::ServerList;
use starport_client::{KnownServer, SettingsStore, SshSetup, lock, run_blocking};
use starport_core::{Error, ErrorKind, RemotePath};
use starport_text::text;

/// Everything the windows of an app share.
#[derive(Clone)]
pub struct App(Arc<Shared>);

struct Shared {
    host: Arc<dyn Host>,
    secrets: Arc<dyn SecretStore>,
    /// Used instead of `~/.ssh/config`.
    ssh_config: Option<PathBuf>,
    servers: Mutex<ServerList>,
    certificates: Mutex<TrustedCertificates>,
    settings: SettingsStore,
    folder: PathBuf,
    connections: Mutex<Vec<Arc<Connection>>>,
    transfers: transfers::Center,
    /// How many times folders are being synchronized right now.
    syncs: std::sync::atomic::AtomicUsize,
    tunnels: starport_client::TunnelCenter,
    #[cfg(target_os = "linux")]
    offers: Mutex<Option<offers::Offers>>,
    #[cfg(target_os = "linux")]
    drives: drives::Center,
    #[cfg(target_os = "linux")]
    autostart: std::sync::OnceLock<autostart::Autostart>,
    #[cfg(target_os = "linux")]
    tray: Mutex<tray::Tray>,
}

/// What belongs to the app, and must not keep it alive.
#[derive(Clone)]
struct WeakApp(Weak<Shared>);

impl WeakApp {
    fn get(&self) -> Option<App> {
        self.0.upgrade().map(App)
    }

    fn changed(&self, change: Change) {
        if let Some(app) = self.get() {
            app.0.host.changed(change);
        }
    }
}

impl App {
    /// `folder` is where settings are kept.
    pub fn new(
        folder: PathBuf,
        ssh_config: Option<PathBuf>,
        secrets: Arc<dyn SecretStore>,
        host: Arc<dyn Host>,
    ) -> Self {
        let app = Self(Arc::new_cyclic(|app| Shared {
            host,
            secrets,
            ssh_config,
            servers: Mutex::new(ServerList::load(&folder)),
            certificates: Mutex::new(TrustedCertificates::load(&folder)),
            settings: SettingsStore::open(&folder),
            tunnels: tunnels::open(&folder, WeakApp(app.clone())),
            folder: folder.clone(),
            connections: Mutex::default(),
            transfers: transfers::Center::default(),
            syncs: Default::default(),
            #[cfg(target_os = "linux")]
            offers: Mutex::default(),
            #[cfg(target_os = "linux")]
            drives: drives::Center::default(),
            #[cfg(target_os = "linux")]
            autostart: Default::default(),
            #[cfg(target_os = "linux")]
            tray: Mutex::default(),
        }));
        app.open_queue(&folder);
        app
    }

    fn downgrade(&self) -> WeakApp {
        WeakApp(Arc::downgrade(&self.0))
    }

    // Servers

    pub fn servers(&self) -> Vec<SavedServer> {
        lock(&self.0.servers).all().to_vec()
    }

    pub fn server(&self, id: uuid::Uuid) -> Option<SavedServer> {
        lock(&self.0.servers).all().iter().find(|server| server.id == id).cloned()
    }

    /// Adds the server, or updates the one with the same identity.
    pub fn save_server(&self, server: SavedServer) -> std::io::Result<()> {
        if let Some(existing) = self.connection(server.id)
            && existing.server().is_same_connection(&server)
        {
            self.update_connection(&existing, &server);
        }
        lock(&self.0.servers).save(server)?;
        self.servers_changed();
        Ok(())
    }

    /// To be asked before a server that is in the list is saved with other details, or removed if there are none. If
    /// this has to do with whether the user must confirm that it is them, they have to do so now. Returns whether
    /// to go on. Fails if there would be no way to do that later on.
    pub fn may_change_server(
        &self,
        id: uuid::Uuid,
        replacement: Option<&SavedServer>,
    ) -> Running<bool> {
        let current = self.server(id);
        let is_lost = current.as_ref().is_some_and(|server| server.loses_guard(replacement));
        let is_new = current.is_some_and(|server| !server.requires_presence)
            && replacement.is_some_and(|server| server.requires_presence);
        let app = self.clone();
        run(async move {
            if !is_lost && !is_new {
                return Ok(true);
            }
            match app.0.host.confirm_presence().await {
                Presence::Confirmed => Ok(true),
                Presence::Declined => Ok(false),
                // Nobody could connect like that. Without this, there would be no way out of it.
                Presence::Unavailable if is_lost => Ok(true),
                Presence::Unavailable => Err(Error::new(
                    ErrorKind::Unsupported,
                    text!(
                        "This computer has no way to confirm that it is you. That needs polkit, and Starport to \
                         be installed from a package."
                    ),
                )),
            }
        })
    }

    /// What the user has saved in other apps and not here.
    pub fn find_bookmarks(&self) -> Running<Bookmarks> {
        let known = self.known_addresses();
        run_blocking(move || Ok(starport_client::find_bookmarks(&known)))
    }

    /// The same for files that the user has chosen.
    pub fn read_bookmarks(&self, files: Vec<PathBuf>) -> Running<Bookmarks> {
        let known = self.known_addresses();
        run_blocking(move || starport_client::read_bookmarks(&files, &known))
    }

    fn known_addresses(&self) -> Vec<starport_client::Address> {
        self.servers().iter().map(SavedServer::address).collect()
    }

    /// Puts them into our own list.
    pub fn import_bookmarks(&self, bookmarks: Vec<Bookmark>) -> std::io::Result<()> {
        let servers = bookmarks.into_iter().map(|bookmark| {
            SavedServer { name: bookmark.name, ..Default::default() }.at(bookmark.address)
        });
        lock(&self.0.servers).add(servers)?;
        self.servers_changed();
        Ok(())
    }

    /// Also disconnects from it.
    pub fn remove_server(&self, id: uuid::Uuid) -> std::io::Result<()> {
        if let Some(connection) = self.connection(id) {
            self.close(&connection);
        }
        lock(&self.0.servers).remove(id)?;
        self.servers_changed();
        Ok(())
    }

    /// To the place in the sidebar that another server has now.
    pub fn move_server(&self, id: uuid::Uuid, index: usize) -> std::io::Result<()> {
        let is_moved = lock(&self.0.servers).move_to(id, index)?;
        if is_moved {
            self.servers_changed();
        }
        Ok(())
    }

    /// The folders of a server that are in the sidebar.
    pub fn pinned(&self, id: uuid::Uuid) -> Vec<RemotePath> {
        lock(&self.0.servers).pinned(id)
    }

    /// Puts folders into the sidebar, along with their server if that is only in use for now.
    pub fn pin(&self, server: &SavedServer, folders: &[RemotePath]) -> std::io::Result<()> {
        let mut servers = lock(&self.0.servers);
        let result = folders.iter().try_for_each(|folder| servers.pin(server, folder));
        drop(servers);
        self.servers_changed();
        result
    }

    pub fn unpin(&self, id: uuid::Uuid, folders: &[RemotePath]) {
        let servers = lock(&self.0.servers);
        folders.iter().for_each(|folder| servers.unpin(id, folder));
        drop(servers);
        self.servers_changed();
    }

    /// What was at `from` is now at `to`, by our own doing.
    fn moved(
        &self,
        connection: &Arc<Connection>,
        from: &RemotePath,
        to: &RemotePath,
        is_folder: bool,
    ) {
        let changes_pins = lock(&self.0.servers).moved(&connection.server(), from, to, is_folder);
        self.0.host.changed(Change::Moved(connection.clone(), from.clone(), to.clone()));
        if changes_pins {
            self.servers_changed();
        }
    }

    fn servers_changed(&self) {
        self.0.host.changed(Change::Servers);
        self.tunnel_servers_changed();
        #[cfg(target_os = "linux")]
        self.update_tray();
    }

    fn known_servers(&self) -> Vec<KnownServer> {
        lock(&self.0.servers).all().iter().map(SavedServer::known).collect()
    }

    /// The ways to get to `server`.
    pub fn jump_choices(&self, server: &SavedServer) -> JumpChoices {
        let (id, known) = (server.id.to_string(), self.known_servers());
        JumpChoices::new(Some(&id), &server.through, &known, true)
    }

    /// What the user calls the servers on the way there and `server` itself.
    pub fn route(&self, server: &SavedServer) -> starport_core::Result<String> {
        let mut route = server.address().route(&self.known_servers())?;
        route.push(server.title().into());
        Ok(route.join(" → "))
    }

    /// What to run in a terminal for a shell on this server.
    pub fn shell_command(&self, server: &SavedServer) -> starport_core::Result<Vec<String>> {
        let ssh = SshSetup { config_file: self.0.ssh_config.clone(), own: None };
        let command = server.address().routed(&self.known_servers())?.shell_command(ssh);
        command.ok_or_else(|| {
            Error::new(ErrorKind::Unsupported, text!("There is no SSH session for this server."))
        })
    }

    // Connections

    pub fn connections(&self) -> Vec<Arc<Connection>> {
        lock(&self.0.connections).clone()
    }

    pub fn connection(&self, id: uuid::Uuid) -> Option<Arc<Connection>> {
        lock(&self.0.connections).iter().find(|c| c.server().id == id).cloned()
    }

    /// The connection to `server`, which is not contacted until it is asked for something.
    pub fn open(&self, server: &SavedServer) -> starport_core::Result<Arc<Connection>> {
        if let Some(existing) = self.connection(server.id) {
            if existing.client().leads_to(&server.address(), &self.known_servers()) {
                self.update_connection(&existing, server);
                return Ok(existing);
            }
            self.close(&existing);
        }
        let connection = Connection::new(server.clone(), self)?;
        lock(&self.0.connections).push(connection.clone());
        self.0.host.changed(Change::Connections);
        Ok(connection)
    }

    fn update_connection(&self, connection: &Arc<Connection>, server: &SavedServer) {
        connection.update_server(server);
        #[cfg(target_os = "linux")]
        self.drive_server_changed(connection);
    }

    pub fn close(&self, connection: &Arc<Connection>) {
        {
            let mut connections = lock(&self.0.connections);
            let before = connections.len();
            connections.retain(|other| !Arc::ptr_eq(other, connection));
            if connections.len() == before {
                return;
            }
        }
        self.0.transfers.cancel_direct(Some(connection));
        self.0.transfers.queue().disconnected(&self.server_ref(&connection.server()));
        #[cfg(target_os = "linux")]
        self.drive_disconnected(connection);
        connection.client().close();
        self.0.host.changed(Change::Closed(connection.clone()));
        self.0.host.changed(Change::Connections);
    }

    /// The computer woke up or changed networks, so existing connections are probably dead.
    pub fn network_changed(&self) {
        for connection in self.connections() {
            connection.client().network_changed();
        }
        self.0.transfers.queue().network_changed();
        #[cfg(target_os = "linux")]
        self.drives_network_changed();
        self.0.tunnels.network_changed();
        self.0.host.changed(Change::Network);
    }
}
