use std::{fmt, sync::Arc, time::Duration};

use async_trait::async_trait;
use starport_core::{
    Connector, CopyLedger, EntryKind, Error, ErrorKind, HashAlgorithm, Origin, Purpose, Remote,
    RemotePath, Result, Secret, Session, move_entry_to, vault,
};
use starport_text::text;

use crate::{
    Address, FileItem, Hashing, KnownServer, Listing, Measure, Measured, Prompter, Search,
    SshSetup,
    auth::{Authenticator, Hop},
    detach, enter,
    listings::{Lister, Listings},
    server::hops,
};

/// A server in use, with everything that is known about it. Connects when needed.
pub struct Client {
    link: Arc<Link>,
    listings: Arc<Listings>,
    /// Where it leads, including the way there. `None` if there is no way.
    address: Option<Address>,
}

/// Takes the place of a server that there is no way to, for this reason.
struct Nowhere(Error);

#[async_trait]
impl Connector for Nowhere {
    async fn open(&self, _: Purpose) -> Result<Box<dyn Remote>> {
        Err(self.0.clone())
    }
}

struct Link {
    /// `None` only while being dropped.
    session: Option<Session>,
    auth: Arc<Authenticator>,
}

impl Drop for Link {
    fn drop(&mut self) {
        // Closing connections starts tasks, but this may happen in any thread.
        let _runtime = enter();
        self.session = None;
    }
}

impl Link {
    fn session(&self) -> &Session {
        self.session.as_ref().expect("present until dropped")
    }
}

#[async_trait]
impl Lister for Link {
    async fn list(&self, folder: &RemotePath) -> Result<Vec<FileItem>> {
        let result = self.session().list(folder).await;
        self.auth.note(&result);
        let mut entries = result?;
        // This is how everybody finds what is in a vault.
        if vault::vault_of(folder).is_none()
            && vault::is_vault(entries.iter().map(|entry| entry.name.as_slice()))
            && !entries.iter().any(|entry| entry.name == vault::DECRYPTED.as_bytes())
        {
            entries.push(vault::contents_entry());
        }
        Ok(entries.into_iter().map(FileItem::from).collect())
    }

    fn is_established(&self) -> bool {
        self.auth.is_established()
    }
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client").finish_non_exhaustive()
    }
}

impl Client {
    /// For an address that may have saved servers on the way. If one of them is gone, that is what everything
    /// fails with, as the server must not be contacted in any other way.
    pub fn through(
        address: &Address,
        known: &[KnownServer],
        ssh: SshSetup,
        prompter: Arc<dyn Prompter>,
    ) -> Result<Self> {
        match address.routed(known) {
            Ok(routed) => {
                let hops = hops(&address.jumps, known)?;
                Self::to(&routed, hops, ssh, prompter, address.needs_presence(known))
            }
            Err(error) => {
                let auth = Authenticator::new(address.scheme, prompter);
                Ok(Self::of(Session::new(Nowhere(error), 1), auth))
            }
        }
    }

    /// Whether this is still the way to `address`, now that these servers are known.
    pub fn leads_to(&self, address: &Address, known: &[KnownServer]) -> bool {
        match (&self.address, address.routed(known)) {
            (Some(own), Ok(address)) => own.is_same_connection(&address),
            (own, address) => own.is_none() && address.is_err(),
        }
    }

    /// Tells a folder there apart from any other. `None` in sudo mode, and if there is no way to the server.
    pub fn folder_identity(&self, path: &RemotePath) -> Option<String> {
        Some(self.address.as_ref()?.folder_identity(path))
    }

    /// The same, but fails with the reason if there is none.
    pub async fn identify(&self, path: &RemotePath) -> Result<String> {
        if let Some(identity) = self.folder_identity(path) {
            return Ok(identity);
        }
        // If there is no way to the server, this says why.
        self.home().await?;
        Err(Error::new(
            ErrorKind::Unsupported,
            text!("folders cannot be synchronized in sudo mode"),
        ))
    }

    /// For an address that is [routed](Address::routed).
    pub fn new(address: &Address, ssh: SshSetup, prompter: Arc<dyn Prompter>) -> Result<Self> {
        Self::to(address, hops(&address.jumps, &[])?, ssh, prompter, false)
    }

    fn to(
        address: &Address,
        hops: Vec<Hop>,
        ssh: SshSetup,
        prompter: Arc<dyn Prompter>,
        needs_presence: bool,
    ) -> Result<Self> {
        let auth = Authenticator::guarding(address.scheme, hops, prompter, needs_presence);
        let session = address.session(ssh, auth.clone())?;
        Ok(Self { address: Some(address.clone()), ..Self::of(session, auth) })
    }

    fn of(session: Session, auth: Arc<Authenticator>) -> Self {
        session.ask_through(auth.clone());
        let link = Arc::new(Link { session: Some(session), auth });
        Self { listings: Listings::new(link.clone()), link, address: None }
    }

    /// Whether the server has refused anything for lack of permission. Until then, there is no reason to
    /// offer sudo mode.
    pub fn was_denied(&self) -> bool {
        self.session().was_denied()
    }

    /// How long nobody has asked the server for anything. Nothing while something is going on.
    pub fn idle(&self) -> Duration {
        self.session().idle()
    }

    /// Prepare a confirmation dialog. A saved password only fills the field.
    pub async fn prepare_sudo(&self) -> Result<SudoPrompt> {
        let request = self.session().prepare_sudo().await?;
        let prompter = self.link.auth.prompter.clone();
        let purpose = crate::SecretPurpose::Sudo {
            user: request.user.clone(),
            host: self.link.auth.place(&request.host),
            port: request.port,
        };
        let is_passwordless = request.is_passwordless(SUDO_USER).await;
        let mut password = None;
        if !is_passwordless {
            password = prompter.saved_secret(&purpose).await;
            if password.is_none() {
                let login = crate::SecretPurpose::Password {
                    user: request.user.clone(),
                    host: self.link.auth.place(&request.host),
                    port: request.port,
                    scheme: crate::Scheme::Sftp,
                };
                password = prompter.saved_secret(&login).await;
            }
        }
        Ok(SudoPrompt { request, prompter, purpose, is_passwordless, password })
    }

    /// For tests, which bring their own server.
    #[doc(hidden)]
    pub fn with_session(session: Session, prompter: Arc<dyn Prompter>) -> Self {
        Self::of(session, Authenticator::new(crate::Scheme::Sftp, prompter))
    }

    /// The outcome of using this directly should go through [`note`](Self::note).
    pub fn session(&self) -> &Session {
        self.link.session()
    }

    /// Whether the server has answered yet. The core reconnects by itself, so this is not about any
    /// particular connection.
    pub fn is_established(&self) -> bool {
        self.link.auth.is_established()
    }

    /// Whether somebody has called [`close`](Self::close).
    pub fn is_closed(&self) -> bool {
        self.link.auth.is_closed()
    }

    /// Takes the outcome of something for what it says about whether the server has let us in, saving or
    /// forgetting what the user has entered.
    pub fn note<T>(&self, result: Result<T>) -> Result<T> {
        self.link.auth.note(&result);
        result
    }

    /// Makes sure that the server lets us in, for when it couldn't be told afterwards which one of two did
    /// not.
    pub(crate) async fn connect(&self) -> Result<()> {
        self.note(self.session().connect().await)
    }

    // Folders

    pub async fn home(&self) -> Result<RemotePath> {
        self.note(self.session().home().await)
    }

    /// What `folder` in an [`Address`] means.
    pub async fn start_folder(&self, folder: &str) -> Result<RemotePath> {
        // It may have been changed since the session was made.
        self.session().head_for(&folder.into());
        if folder.starts_with('/') {
            return Ok(folder.into());
        }
        let home = self.home().await?;
        Ok(if folder.is_empty() { home } else { home.join(folder) })
    }

    /// See `Listings::contents`.
    pub async fn contents(&self, folder: &RemotePath, fresh: bool) -> Result<Arc<Listing>> {
        self.listings.contents(folder, fresh).await
    }

    /// See `Listings::known`.
    pub fn known(&self, folder: &RemotePath) -> Option<Arc<Listing>> {
        self.listings.known(folder)
    }

    /// See `Listings::recent`.
    pub fn recent(&self, folder: &RemotePath, age: Duration) -> Option<Arc<Listing>> {
        self.listings.recent(folder, age)
    }

    /// See `Listings::changed`.
    pub fn changed(&self, folder: &RemotePath) -> u64 {
        self.listings.changed(folder)
    }

    /// See `Listings::changes`.
    pub fn changes(&self, folder: &RemotePath) -> u64 {
        self.listings.changes(folder)
    }

    /// See `Listings::gone`.
    pub fn gone(&self, path: &RemotePath) {
        self.listings.gone(path);
    }

    pub(crate) fn listings(&self) -> &Arc<Listings> {
        &self.listings
    }

    /// Waits until [`close`](Self::close) is called.
    pub(crate) async fn closed(&self) {
        self.listings.closed().await;
    }

    /// Looks for everything in `folder` and below it that has `text` in its name. Handing over the search
    /// that this replaces, while the user is still typing, saves doing it all over.
    pub fn search(
        self: &Arc<Self>,
        folder: RemotePath,
        text: &str,
        shows_hidden: bool,
        previous: Option<&Search>,
    ) -> Search {
        Search::new(self, folder, text, shows_hidden, previous)
    }

    /// Adds up the sizes of these, with everything in them. Goes on by itself, next to everything else.
    pub fn measure(self: &Arc<Self>, items: Vec<Measured>) -> Measure {
        Measure::new(self, items)
    }

    // Single steps

    pub async fn list(&self, folder: &RemotePath) -> Result<Vec<FileItem>> {
        self.link.list(folder).await
    }

    /// Whether this is a folder, or a link to one.
    pub async fn is_folder(&self, path: &RemotePath) -> Result<bool> {
        let metadata = self.note(self.session().follow(path).await)?;
        Ok(metadata.kind == EntryKind::Directory)
    }

    /// Where a path leads once all links in it are followed. Fails if the server cannot follow
    /// links or if the target does not exist.
    pub async fn resolve(&self, path: &RemotePath) -> Result<RemotePath> {
        if !self.session().supports_symlinks() {
            return Err(Error::new(
                ErrorKind::Unsupported,
                text!("cannot follow symbolic links on this server"),
            ));
        }
        let target = self.note(self.session().resolve(path).await)?;
        self.note(self.session().stat(&target).await)?;
        Ok(target)
    }

    /// An address where anyone can download a file until `lifetime` is over.
    pub async fn link(&self, path: &RemotePath, lifetime: Duration) -> Result<String> {
        self.note(self.session().link(path, lifetime).await)
    }

    /// Prepares to calculate the hashes of these files, on the server if it can do that.
    pub fn hashing(self: &Arc<Self>, paths: Vec<RemotePath>, algorithm: HashAlgorithm) -> Hashing {
        Hashing::new(self.clone(), paths, algorithm)
    }

    pub async fn version(&self, path: &RemotePath) -> Result<String> {
        Ok(self.note(self.session().fingerprint(path).await)?.to_string())
    }

    pub async fn make_folder(&self, path: &RemotePath) -> Result<()> {
        self.note(self.session().make_dir(path).await)?;
        self.changed(&path.parent());
        Ok(())
    }

    pub async fn symlink(&self, path: &RemotePath, target: &[u8]) -> Result<()> {
        self.note(self.session().symlink(path, target).await)?;
        self.changed(&path.parent());
        Ok(())
    }

    /// Also moves. Fails if something with the new name exists. `kind` is the one of what is renamed, as
    /// there can be a file and a folder of the same name on S3.
    ///
    /// This takes as long as a transfer if it goes into a vault or out of one.
    pub async fn rename(&self, from: &RemotePath, kind: EntryKind, to: &RemotePath) -> Result<()> {
        let result = self.note(match Session::can_rename(from, to) {
            true => self.session().rename_entry(from, kind, to, false).await,
            false => self.recrypt(from, kind, to).await,
        });
        if result.is_ok() {
            self.gone(from);
        }
        // A server can fail after moving only part of a folder.
        self.changed(&from.parent());
        self.changed(&to.parent());
        result
    }

    async fn recrypt(&self, from: &RemotePath, kind: EntryKind, to: &RemotePath) -> Result<()> {
        let session = self.session();
        // Better now than after copying it.
        match session.stat(to).await {
            Ok(_) => {
                let taken = text!("{path} already exists", path = to);
                return Err(Error::new(ErrorKind::AlreadyExists, taken));
            }
            Err(error) if error.kind == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let origin = Origin { session, path: from, kind };
        let ledger = CopyLedger::default();
        let problems = move_entry_to(origin, session, to, &ledger).await?;
        problems.into_iter().next().map_or(Ok(()), |problem| Err(problem.error))
    }

    // Vaults

    /// Creates `folder` with a new Cryptomator vault in it, which is open from then on.
    pub async fn create_vault(
        &self,
        folder: &RemotePath,
        password: Secret,
        remember: bool,
    ) -> Result<()> {
        let id = self.note(self.session().create_vault(folder, password.clone()).await)?;
        self.changed(&folder.parent());
        if remember {
            let purpose = crate::SecretPurpose::Vault { id };
            self.link.auth.prompter.save_secret(&purpose, &password).await;
        }
        Ok(())
    }

    /// The folder of the vault that `path` is in. `None` if it is not in any, or that is locked.
    pub fn open_vault(&self, path: &RemotePath) -> Option<RemotePath> {
        vault::vault_of(path).filter(|_| !self.session().is_locked(path))
    }

    /// Forgets the keys of the vault in `folder`, and everything that is known about its contents.
    pub fn lock_vault(&self, folder: &RemotePath) {
        self.session().lock(folder);
        self.gone(&vault::contents_of(folder));
    }

    // Ending

    /// The computer woke up or changed networks, so existing connections are probably dead.
    pub fn network_changed(&self) {
        let _runtime = enter();
        self.session().network_changed();
    }

    /// Ends what is going on, and takes back what is being asked. Not for use afterwards. Transfers have
    /// to be cancelled by whoever started them.
    pub fn close(&self) {
        self.listings.close();
        self.link.auth.close();
        // Finished transfers still refer to this, so it will not go away by itself.
        let session = self.session().clone();
        detach(async move { session.disconnect().await });
    }
}

/// Whom sudo turns us into.
const SUDO_USER: &str = "root";

/// How long sudo mode may go unused before it ends by itself. Not everybody remembers to leave it.
pub const SUDO_LIMIT: Duration = Duration::from_secs(15 * 60);

/// One dialog for one authenticated SSH connection. Dropping it cancels the request.
pub struct SudoPrompt {
    request: starport_core::sftp::SudoRequest,
    prompter: Arc<dyn Prompter>,
    purpose: crate::SecretPurpose,
    /// There is no need to ask for a password, only for consent.
    pub is_passwordless: bool,
    pub password: Option<starport_core::Secret>,
}

impl SudoPrompt {
    /// Whom sudo asks for a password: the account that is logged in, not the one it leads to.
    pub fn user(&self) -> &str {
        &self.request.user
    }

    pub fn account(&self) -> String {
        self.user().to_owned()
    }

    pub async fn confirm(self, password: starport_core::Secret, remember: bool) -> Result<Client> {
        let session = self.request.confirm(SUDO_USER, &password).await?;
        if remember && !password.is_empty() {
            self.prompter.save_secret(&self.purpose, &password).await;
        }
        let auth = Authenticator::elevated(self.prompter);
        Ok(Client::of(session, auth))
    }
}
