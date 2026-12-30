use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::Duration,
};

use starport_client::{
    Client, FileItem, Hashing, Measure, Measured, ModeEdit, Search, SshSetup, detach,
};
use starport_core::{EntryKind, HashAlgorithm, RemotePath, Result, Secret};

use crate::{App, Change, SavedServer, WeakApp, lock, questions::Questions};

/// A server in use, shared by every window that shows it. Stays until the user disconnects.
pub struct Connection {
    server: Arc<Mutex<SavedServer>>,
    client: Arc<Client>,
    app: WeakApp,
    /// The ordinary connection that this is an elevated one of.
    sudo: Option<Arc<Connection>>,
}

impl Connection {
    pub(crate) fn new(server: SavedServer, app: &App) -> Result<Arc<Self>> {
        let (address, known) = (server.address(), app.known_servers());
        let ssh = SshSetup { config_file: app.0.ssh_config.clone(), own: None };
        let server = Arc::new(Mutex::new(server));
        let questions = Arc::new(Questions { server: server.clone(), app: app.downgrade() });
        let client = Arc::new(Client::through(&address, &known, ssh, questions)?);
        Ok(Arc::new(Self { server, client, app: app.downgrade(), sudo: None }))
    }

    /// Whether this can be turned into an elevated connection.
    pub fn can_elevate(&self) -> bool {
        self.sudo.is_none() && lock(&self.server).kind == crate::Kind::Sftp
    }

    /// Whether to suggest that: only once the server has refused something.
    pub fn offers_sudo(&self) -> bool {
        self.can_elevate() && self.client.was_denied()
    }

    pub async fn prepare_sudo(&self) -> Result<starport_client::SudoPrompt> {
        self.client.prepare_sudo().await
    }

    pub async fn elevated(
        self: Arc<Self>,
        prompt: starport_client::SudoPrompt,
        password: starport_core::Secret,
        remember: bool,
    ) -> Result<Arc<Self>> {
        let client = Arc::new(prompt.confirm(password, remember).await?);
        Ok(Arc::new(Self {
            server: self.server.clone(),
            client,
            app: self.app.clone(),
            sudo: Some(self),
        }))
    }

    pub fn sudo(&self) -> Option<&Arc<Self>> {
        self.sudo.as_ref()
    }

    /// If both lead to the same server, the one to use for what is between them, such as moving something
    /// from one tab to another. Only one of them may be elevated.
    pub fn in_common(self: &Arc<Self>, other: &Arc<Self>) -> Option<Arc<Self>> {
        let is_same = Arc::ptr_eq(self.sudo().unwrap_or(self), other.sudo().unwrap_or(other));
        is_same.then(|| if self.sudo.is_some() { self.clone() } else { other.clone() })
    }

    /// Whether this is an elevated connection that nobody has used for a while. Not while a transfer waits
    /// for an answer, either.
    pub fn is_sudo_over(self: &Arc<Self>) -> bool {
        self.sudo.is_some()
            && self.client.idle() >= starport_client::SUDO_LIMIT
            && !self.is_transferring()
    }

    pub fn end_sudo(self: &Arc<Self>) {
        if self.sudo.is_some() {
            if let Some(app) = self.app.get() {
                app.0.transfers.cancel_direct(Some(self));
            }
            self.client.close();
        }
    }

    /// The same once its transfers are done, as going elsewhere is no reason to stop them. They cannot be
    /// resumed.
    pub fn leave_sudo(self: &Arc<Self>) {
        if self.sudo.is_none() || !self.is_transferring() {
            return self.end_sudo();
        }
        let elevated = self.clone();
        detach(async move {
            while elevated.is_transferring() {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            elevated.end_sudo();
        });
    }

    fn is_transferring(self: &Arc<Self>) -> bool {
        let transfers = self.app.get().map(|app| app.transfers()).unwrap_or_default();
        transfers.iter().any(|t| t.is_active() && t.involves(self))
    }

    pub fn server(&self) -> SavedServer {
        lock(&self.server).clone()
    }

    /// Updates details that do not affect the network connection, such as the name or start folder.
    pub(crate) fn update_server(&self, server: &SavedServer) {
        *lock(&self.server) = server.clone();
    }

    pub(crate) fn client(&self) -> &Arc<Client> {
        &self.client
    }

    /// Whether the server has answered yet. The core reconnects by itself, so this is not about any
    /// particular connection.
    pub fn is_established(&self) -> bool {
        self.client.is_established()
    }

    // Folders

    pub async fn start_folder(&self) -> Result<RemotePath> {
        self.client.start_folder(&self.server().folder).await
    }

    /// Whether this is the list of buckets or shares. They are managed elsewhere, and there are no
    /// files next to them, so nothing can be changed there.
    pub fn is_top_list(&self, folder: &RemotePath) -> bool {
        self.server().kind.has_top_list() && folder.as_bytes() == b"/"
    }

    pub fn last_known_contents(&self, folder: &RemotePath) -> Option<Arc<Vec<FileItem>>> {
        self.client.known(folder).map(|listing| listing.items.clone())
    }

    /// Asks the server, see [`Client::contents`].
    pub async fn contents(
        self: Arc<Self>,
        folder: RemotePath,
        fresh: bool,
    ) -> Result<Arc<Vec<FileItem>>> {
        Ok(self.client.contents(&folder, fresh).await?.items.clone())
    }

    /// Looks for files by name, see [`Client::search`].
    pub fn search(
        &self,
        folder: RemotePath,
        text: &str,
        shows_hidden: bool,
        previous: Option<&Search>,
    ) -> Search {
        self.client.search(folder, text, shows_hidden, previous)
    }

    /// Has a search that was started before go on with this, such as once it is in sudo mode.
    pub fn go_on_searching(&self, search: &Search) {
        search.go_on(&self.client);
    }

    /// Adds up how large these are, see [`Client::measure`].
    pub fn measure(&self, items: Vec<Measured>) -> Measure {
        self.client.measure(items)
    }

    // Changing things

    /// Whether this is a folder, or a link to one.
    pub async fn is_folder(&self, path: &RemotePath) -> Result<bool> {
        self.client.is_folder(path).await
    }

    /// Where a path leads once all links in it are followed. Fails if the server cannot follow
    /// links or if the target does not exist.
    pub async fn resolve(&self, path: &RemotePath) -> Result<RemotePath> {
        self.client.resolve(path).await
    }

    pub async fn make_folder(self: &Arc<Self>, path: &RemotePath) -> Result<()> {
        self.client.make_folder(path).await?;
        self.changed(path.parent());
        Ok(())
    }

    /// Creates a folder with a Cryptomator vault in it, which is open from then on.
    pub async fn create_vault(
        self: &Arc<Self>,
        folder: &RemotePath,
        password: Secret,
        remember: bool,
    ) -> Result<()> {
        self.client.create_vault(folder, password, remember).await?;
        self.changed(folder.parent());
        Ok(())
    }

    /// The folder of the vault that `path` is in. `None` if it is not in any, or that is locked.
    pub fn open_vault(&self, path: &RemotePath) -> Option<RemotePath> {
        self.client.open_vault(path)
    }

    /// For the folder of a vault that is open.
    pub fn lock_vault(self: &Arc<Self>, folder: &RemotePath) {
        for connection in [Some(self), self.sudo()].into_iter().flatten() {
            connection.client.lock_vault(folder);
            self.app.changed(Change::Locked(connection.clone(), folder.clone()));
        }
    }

    pub fn supports_symlinks(&self) -> bool {
        self.client.session().supports_symlinks()
    }

    /// Whether there can be links to files that work without logging in.
    pub fn supports_links(&self) -> bool {
        self.client.session().supports_links()
    }

    /// An address where anyone can download a file until `lifetime` is over.
    pub async fn link(&self, path: &RemotePath, lifetime: Duration) -> Result<String> {
        self.client.link(path, lifetime).await
    }

    /// Prepares to calculate the hashes of these files, on the server if it can do that.
    pub fn hashing(&self, paths: Vec<RemotePath>, algorithm: HashAlgorithm) -> Arc<Hashing> {
        Arc::new(self.client.hashing(paths, algorithm))
    }

    pub async fn symlink(self: &Arc<Self>, path: &RemotePath, target: &str) -> Result<()> {
        self.client.symlink(path, target.as_bytes()).await?;
        self.changed(path.parent());
        Ok(())
    }

    /// Also moves. Fails if something with the new name exists. See [`Client::rename`] for `kind`.
    pub async fn rename(
        self: &Arc<Self>,
        from: &RemotePath,
        kind: EntryKind,
        to: &RemotePath,
    ) -> Result<()> {
        self.client.rename(from, kind, to).await?;
        if let Some(app) = self.app.get() {
            app.moved(self, from, to, kind == EntryKind::Directory);
        }
        self.changed(from.parent());
        if from.parent() != to.parent() {
            self.changed(to.parent());
        }
        Ok(())
    }

    /// Whether files here have Unix permissions that can be changed.
    pub fn has_permissions(&self) -> bool {
        self.server().kind.has_permissions()
    }

    /// The permissions of these, to be edited, see [`Client::modes`].
    pub async fn modes(&self, paths: &[RemotePath]) -> Result<ModeEdit> {
        self.client.modes(paths).await
    }

    pub async fn set_modes(self: &Arc<Self>, paths: &[RemotePath], edit: ModeEdit) -> Result<()> {
        let result = self.client.set_modes(paths, edit).await;
        // Some may have been changed even if others were not.
        for folder in paths.iter().map(RemotePath::parent).collect::<HashSet<_>>() {
            self.changed(folder);
        }
        result
    }

    /// Something in `folder` changed, so whoever shows it should look again.
    pub(crate) fn changed(self: &Arc<Self>, folder: RemotePath) {
        if let Some(ordinary) = self.sudo() {
            ordinary.client.changed(&folder);
            ordinary.changed(folder.clone());
        }
        self.app.changed(Change::Folder(self.clone(), folder));
    }
}
