//! starport-core for Swift, C# and Kotlin.
//!
//! Nothing here blocks the caller. The generated code always waits for a Rust future to finish,
//! even if its task was cancelled, so everything that can take a while accepts a [`Cancellation`]
//! and ends soon after that is triggered.

#[cfg(target_os = "android")]
mod android;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod bookmarks;
#[cfg(any(target_os = "macos", windows))]
mod drive;
mod edits;
mod hash;
mod interaction;
mod keys;
mod measure;
#[cfg(target_os = "ios")]
mod mirror;
mod pins;
mod queue;
mod search;
mod server;
mod settings;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod sync;
mod text;
mod transfer;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod tunnels;

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

use starport_client::{Attempt, Client, FileItem, Finished, ModeEdit, Work, lock};
use starport_core::{
    EntryKind, Error, ErrorKind, Existing, Expect, Tally, Totals, download_file, upload_copy,
    upload_file,
};
use tokio_util::sync::CancellationToken;

use server::known_servers;

#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub use bookmarks::*;
#[cfg(any(target_os = "macos", windows))]
pub use drive::*;
pub use hash::*;
pub use interaction::*;
pub use keys::*;
pub use measure::*;
#[cfg(target_os = "ios")]
pub use mirror::*;
pub use pins::*;
pub use queue::*;
pub use search::*;
pub use server::*;
pub use settings::*;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub use sync::*;
pub use text::*;
pub use transfer::*;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub use tunnels::*;

uniffi::setup_scaffolding!("starport");

type Result<T, E = StarportError> = std::result::Result<T, E>;

#[derive(Debug, Clone, uniffi::Error)]
pub enum StarportError {
    Failed { kind: ErrorKind, message: String },
}

impl std::fmt::Display for StarportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self::Failed { message, .. } = self;
        f.write_str(message)
    }
}

impl From<Error> for StarportError {
    fn from(error: Error) -> Self {
        Self::Failed { kind: error.kind, message: error.message }
    }
}

#[uniffi::remote(Enum)]
pub enum ErrorKind {
    NotFound,
    PermissionDenied,
    AlreadyExists,
    NotEmpty,
    Unsupported,
    AuthenticationFailed,
    Untrusted,
    Cancelled,
    Unreachable,
    ConnectionLost,
    TimedOut,
    RemoteChanged,
    LocalChanged,
    LocalIo,
    NoSpace,
    TooLarge,
    InvalidInput,
    Server,
}

#[uniffi::remote(Enum)]
pub enum EntryKind {
    File,
    Directory,
    Symlink,
    Other,
}

#[uniffi::remote(Enum)]
pub enum Existing {
    Fail,
    Replace,
    KeepBoth,
}

#[uniffi::remote(Record)]
pub struct Totals {
    pub files: u64,
    pub files_done: u64,
    pub bytes: u64,
    pub bytes_done: u64,
    pub counted: bool,
}

/// Bytes rather than text, because servers do not have to use UTF-8.
#[derive(Debug, Clone, uniffi::Record)]
pub struct RemotePath {
    pub bytes: Vec<u8>,
}

impl From<starport_core::RemotePath> for RemotePath {
    fn from(path: starport_core::RemotePath) -> Self {
        Self { bytes: path.as_bytes().into() }
    }
}

impl From<RemotePath> for starport_core::RemotePath {
    fn from(path: RemotePath) -> Self {
        Self::new(path.bytes)
    }
}

impl RemotePath {
    fn core(&self) -> starport_core::RemotePath {
        self.clone().into()
    }
}

#[uniffi::export]
impl RemotePath {
    pub fn child(&self, name: Vec<u8>) -> Self {
        self.core().join(name).into()
    }

    /// The root is its own parent.
    pub fn parent(&self) -> Self {
        self.core().parent().into()
    }

    /// `None` for the root.
    pub fn name(&self) -> Option<Vec<u8>> {
        self.core().file_name().map(Into::into)
    }

    /// From the root down to this folder.
    pub fn ancestry(&self) -> Vec<Self> {
        self.core().ancestry().into_iter().map(Into::into).collect()
    }

    /// Whether it is this folder or somewhere in it.
    pub fn is_inside(&self, folder: RemotePath) -> bool {
        self.core().is_inside(&folder.into())
    }

    /// What leads here from a folder further up.
    pub fn name_below(&self, folder: RemotePath) -> Option<Vec<u8>> {
        self.core().name_below(&folder.into()).map(Into::into)
    }

    /// Where this is once `old` has become `new`, if that makes a difference.
    pub fn rebased(&self, old: RemotePath, new: RemotePath) -> Option<Self> {
        self.core().rebased(&old.into(), &new.into()).map(Into::into)
    }

    /// Resolves `.`, `..` and redundant slashes. Only for what somebody has typed, as servers may see
    /// this differently.
    pub fn normalized(&self) -> Self {
        self.core().normalized().into()
    }
}

/// Messages mostly start with the whole path, which is too much where the name of the file is given
/// already.
#[uniffi::export]
pub fn without_path(message: String, name: String) -> String {
    starport_client::without_path(&message, &name).into()
}

/// What to call something from a server on this computer, where not every name may be possible.
#[uniffi::export]
pub fn local_name(name: Vec<u8>) -> String {
    starport_core::local_name(&name)
}

/// What a server calls something in a folder.
#[derive(uniffi::Record)]
pub struct RemoteName {
    pub name: Vec<u8>,
    /// Object storage can have both a file and a folder of the same name.
    pub is_folder: bool,
}

/// What to call several things from one folder that are saved to `folder` on this computer, in the same
/// order. Names that differ on the server may be the same here, and one would replace the other.
#[uniffi::export]
pub fn local_names(folder: String, items: Vec<RemoteName>) -> Vec<String> {
    let items: Vec<_> = items.into_iter().map(|item| (item.name, item.is_folder)).collect();
    starport_core::local_names(folder.as_ref(), &items)
}

/// One row of a folder listing, with everything about it that needs to be worked out.
#[derive(uniffi::Record)]
pub struct Entry {
    /// What the server calls it. Use this to refer to it.
    pub name: Vec<u8>,
    /// For display only: names that are not UTF-8 do not survive this.
    pub text: String,
    /// Of files, in lower case and without the dot. Empty if there is none.
    pub extension: String,
    pub kind: EntryKind,
    pub size: Option<u64>,
    pub modified: Option<SystemTime>,
    /// Unix permission bits.
    pub mode: Option<u32>,
    /// The same, like `rwxr-xr-x`.
    pub permissions: Option<String>,
}

impl From<&FileItem> for Entry {
    fn from(item: &FileItem) -> Self {
        Self {
            name: item.raw_name.clone(),
            text: item.name.clone(),
            extension: item.extension(),
            kind: item.kind,
            size: item.size,
            modified: item.modified,
            mode: item.mode,
            permissions: item.permissions(),
        }
    }
}

/// Unix permissions while somebody edits them, of one file or of several at once. Where those differ, a
/// permission is neither on nor off, and stays what it is for each file until it is one or the other.
#[uniffi::remote(Record)]
pub struct ModeEdit {
    pub on: u32,
    /// Those that are on for some files and off for others. None of them are in `on`.
    pub mixed: u32,
}

/// From three or four octal digits.
#[uniffi::export]
pub fn parse_mode(text: String) -> Option<ModeEdit> {
    ModeEdit::parse(&text)
}

/// What `parse_mode` reads. `None` as long as the files differ.
#[uniffi::export]
pub fn mode_text(edit: ModeEdit) -> Option<String> {
    edit.octal()
}

/// Turns one permission on or off for all files.
#[uniffi::export]
pub fn change_mode(edit: ModeEdit, permission: u32, is_on: bool) -> ModeEdit {
    edit.with(permission, is_on)
}

/// What was in a folder at some point. Handing over what is in it takes a while for large folders, so
/// keep it for as long as the revision stays the same.
#[derive(uniffi::Object)]
pub struct Listing(Arc<starport_client::Listing>);

#[uniffi::export]
impl Listing {
    /// Different for every answer of a server.
    pub fn revision(&self) -> u64 {
        self.0.revision
    }

    pub fn entries(&self) -> Vec<Entry> {
        self.0.items.iter().map(Entry::from).collect()
    }
}

#[derive(Default, uniffi::Object)]
pub struct Cancellation(CancellationToken);

#[uniffi::export]
impl Cancellation {
    #[uniffi::constructor]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.cancel();
    }
}

/// Does `work` on our own threads, until it is done or cancelled.
pub(crate) async fn run<T: Send + 'static>(
    cancellation: &Cancellation,
    work: impl Future<Output = starport_core::Result<T>> + Send + 'static,
) -> Result<T> {
    let token = cancellation.0.clone();
    let work = async move {
        tokio::select! {
            biased;
            () = token.cancelled() => Err(starport_client::cancelled()),
            result = work => result,
        }
    };
    Ok(starport_client::run(work).await?)
}

/// How long sudo mode may go unused before it ends by itself.
#[uniffi::export]
pub fn sudo_limit_seconds() -> u64 {
    starport_client::SUDO_LIMIT.as_secs()
}

/// A single confirmation dialog. The password is never an answer by itself.
#[derive(uniffi::Object)]
pub struct SudoPrompt(Mutex<Option<starport_client::SudoPrompt>>);

impl SudoPrompt {
    /// There is nothing to say about it any more once it was confirmed.
    fn get<T: Default>(&self, get: impl FnOnce(&starport_client::SudoPrompt) -> T) -> T {
        lock(&self.0).as_ref().map(get).unwrap_or_default()
    }
}

#[uniffi::export]
impl SudoPrompt {
    pub fn account(&self) -> String {
        self.get(|prompt| prompt.account())
    }

    /// Whom sudo asks for a password: the account that is logged in.
    pub fn user(&self) -> String {
        self.get(|prompt| prompt.user().to_owned())
    }

    /// There is no need to ask for a password, only for consent.
    pub fn is_passwordless(&self) -> bool {
        self.get(|prompt| prompt.is_passwordless)
    }

    pub fn password(&self) -> Option<String> {
        self.get(|prompt| prompt.password.as_ref().map(|password| password.to_string()))
    }

    pub async fn confirm(
        &self,
        password: String,
        remember: bool,
        cancellation: &Cancellation,
    ) -> Result<Arc<Session>> {
        let prompt = lock(&self.0).take().ok_or_else(starport_client::cancelled)?;
        let password = starport_core::Secret::new(password);
        run(cancellation, async move {
            let client = prompt.confirm(password, remember).await?;
            Ok(Arc::new(Session(Arc::new(client))))
        })
        .await
    }
}

/// A server the user is working with. Connects when needed, and reconnects by itself.
#[derive(uniffi::Object)]
pub struct Session(Arc<Client>);

impl Session {
    pub(crate) fn client(&self) -> Arc<Client> {
        self.0.clone()
    }
}

#[uniffi::export]
impl Session {
    /// `known` are the saved servers, as some of them may be on the way there. If one of those is gone, that is
    /// what everything fails with.
    #[uniffi::constructor]
    pub fn new(
        address: ServerAddress,
        known: Vec<KnownServer>,
        ssh: SshSetup,
        prompter: Arc<dyn Prompter>,
    ) -> Result<Self> {
        let prompter = Arc::new(Questions(prompter));
        let known = known_servers(known);
        Ok(Self(Arc::new(Client::through(&address.into(), &known, ssh.into(), prompter)?)))
    }

    /// Whether this is still the way to `address`, now that these servers are known. What is on the way there may
    /// have been changed.
    pub fn leads_to(&self, address: ServerAddress, known: Vec<KnownServer>) -> bool {
        self.0.leads_to(&address.into(), &known_servers(known))
    }

    /// Whether the server has refused anything for lack of permission. Until then, there is no reason to
    /// offer sudo mode.
    pub fn was_denied(&self) -> bool {
        self.0.was_denied()
    }

    /// How long nobody has asked the server for anything. Nothing while something is going on.
    pub fn idle_seconds(&self) -> u64 {
        self.0.idle().as_secs()
    }

    pub async fn prepare_sudo(&self, cancellation: &Cancellation) -> Result<Arc<SudoPrompt>> {
        let client = self.client();
        run(cancellation, async move {
            let prompt = client.prepare_sudo().await?;
            Ok(Arc::new(SudoPrompt(Mutex::new(Some(prompt)))))
        })
        .await
    }

    /// Whether the server has answered yet. This is not about any particular connection.
    pub fn is_established(&self) -> bool {
        self.0.is_established()
    }

    /// The computer woke up or changed networks, so existing connections are probably dead.
    pub fn network_changed(&self) {
        self.0.network_changed();
    }

    /// The user is done with this server. Not for use afterwards. Listings end and questions go away,
    /// but transfers have to be cancelled by whoever started them.
    pub fn disconnect(&self) {
        self.0.close();
    }

    pub async fn home(&self, cancellation: &Cancellation) -> Result<RemotePath> {
        let client = self.client();
        run(cancellation, async move { client.home().await.map(Into::into) }).await
    }

    /// What the folder in an address means. Asks the server only if it has to.
    pub async fn start_folder(
        &self,
        folder: String,
        cancellation: &Cancellation,
    ) -> Result<RemotePath> {
        let client = self.client();
        run(cancellation, async move { client.start_folder(&folder).await.map(Into::into) }).await
    }

    /// What is in a folder. Anybody else already waiting for the same folder shares the answer, unless
    /// it has to be `fresh` because something was just changed.
    pub async fn contents(
        &self,
        folder: RemotePath,
        fresh: bool,
        cancellation: &Cancellation,
    ) -> Result<Arc<Listing>> {
        let client = self.client();
        run(cancellation, async move {
            Ok(Arc::new(Listing(client.contents(&folder.into(), fresh).await?)))
        })
        .await
    }

    /// The latest listing of a folder, to show something until the server has answered.
    pub fn known(&self, folder: RemotePath) -> Option<Arc<Listing>> {
        self.0.known(&folder.into()).map(|listing| Arc::new(Listing(listing)))
    }

    /// The same, but only if nothing is known to have changed, and if it is not older than this.
    pub fn recent(&self, folder: RemotePath, milliseconds: u64) -> Option<Arc<Listing>> {
        let age = Duration::from_millis(milliseconds);
        self.0.recent(&folder.into(), age).map(|listing| Arc::new(Listing(listing)))
    }

    /// To be called after changing what is in a folder other than by what is here.
    pub fn changed(&self, folder: RemotePath) {
        self.0.changed(&folder.into());
    }

    /// The same for something that is no longer there.
    pub fn gone(&self, path: RemotePath) {
        self.0.gone(&path.into());
    }

    /// Looks for everything in `folder` and below it that has `text` in its name. Handing over the search
    /// that this replaces, while the user is still typing, saves doing it all over.
    pub fn search(
        &self,
        folder: RemotePath,
        text: String,
        shows_hidden: bool,
        previous: Option<Arc<Search>>,
    ) -> Arc<Search> {
        let previous = previous.as_ref().map(|search| &search.0);
        Arc::new(Search(self.0.search(folder.into(), &text, shows_hidden, previous)))
    }

    /// Adds up the sizes of these, with everything in them. Goes on by itself, next to everything else.
    pub fn measure(&self, items: Vec<MeasuredItem>) -> Arc<Measure> {
        Arc::new(Measure(self.0.measure(items.into_iter().map(Into::into).collect())))
    }

    /// Whether this is a folder, or a link to one.
    pub async fn is_folder(&self, path: RemotePath, cancellation: &Cancellation) -> Result<bool> {
        let client = self.client();
        run(cancellation, async move { client.is_folder(&path.into()).await }).await
    }

    /// Where a path leads once all links in it are followed. Fails if the server cannot follow
    /// links or if the target does not exist.
    pub async fn resolve(
        &self,
        path: RemotePath,
        cancellation: &Cancellation,
    ) -> Result<RemotePath> {
        let client = self.client();
        run(cancellation, async move { Ok(client.resolve(&path.into()).await?.into()) }).await
    }

    pub async fn make_folder(&self, path: RemotePath, cancellation: &Cancellation) -> Result<()> {
        let client = self.client();
        run(cancellation, async move { client.make_folder(&path.into()).await }).await
    }

    pub fn supports_symlinks(&self) -> bool {
        self.0.session().supports_symlinks()
    }

    pub async fn symlink(
        &self,
        path: RemotePath,
        target: String,
        cancellation: &Cancellation,
    ) -> Result<()> {
        let client = self.client();
        run(cancellation, async move { client.symlink(&path.into(), target.as_bytes()).await })
            .await
    }

    /// Creates `folder` with a new Cryptomator vault in it, which is open from then on. If `remember`, the
    /// password goes to [`Prompter::save_secret`].
    pub async fn create_vault(
        &self,
        folder: RemotePath,
        password: String,
        remember: bool,
        cancellation: &Cancellation,
    ) -> Result<()> {
        let (client, password) = (self.client(), starport_core::Secret::new(password));
        run(cancellation, async move {
            client.create_vault(&folder.into(), password, remember).await
        })
        .await
    }

    /// The folder of the vault that `path` is in. `None` if it is not in any, or that is locked.
    pub fn open_vault(&self, path: RemotePath) -> Option<RemotePath> {
        self.0.open_vault(&path.into()).map(Into::into)
    }

    /// Forgets the keys of the vault in `folder`, which is what [`open_vault`](Self::open_vault) returns.
    /// Whoever is showing any of its contents should go there.
    pub fn lock_vault(&self, folder: RemotePath) {
        self.0.lock_vault(&folder.into());
    }

    /// Also moves. Fails if something with the new name exists. `kind` is the one of what is renamed,
    /// as there can be a file and a folder of the same name on S3.
    pub async fn rename(
        &self,
        from: RemotePath,
        kind: EntryKind,
        to: RemotePath,
        cancellation: &Cancellation,
    ) -> Result<()> {
        let client = self.client();
        run(cancellation, async move { client.rename(&from.into(), kind, &to.into()).await }).await
    }

    /// The permissions of these files, to be edited. Those of a link are the ones of what it leads to.
    pub async fn modes(
        &self,
        paths: Vec<RemotePath>,
        cancellation: &Cancellation,
    ) -> Result<ModeEdit> {
        let client = self.client();
        let paths: Vec<_> = paths.into_iter().map(Into::into).collect();
        run(cancellation, async move { client.modes(&paths).await }).await
    }

    /// Files that the server refuses to change do not keep the others from being changed.
    pub async fn set_modes(
        &self,
        paths: Vec<RemotePath>,
        edit: ModeEdit,
        cancellation: &Cancellation,
    ) -> Result<()> {
        let client = self.client();
        let paths: Vec<_> = paths.into_iter().map(Into::into).collect();
        run(cancellation, async move { client.set_modes(&paths, edit).await }).await
    }

    /// Whether there can be links to files that work without logging in.
    pub fn supports_links(&self) -> bool {
        self.0.session().supports_links()
    }

    /// An address where anyone can download a file for this many seconds, up to 7 days.
    pub async fn link(
        &self,
        path: RemotePath,
        seconds: u64,
        cancellation: &Cancellation,
    ) -> Result<String> {
        let client = self.client();
        let lifetime = Duration::from_secs(seconds);
        run(cancellation, async move { client.link(&path.into(), lifetime).await }).await
    }

    /// Which version of a file the server has. This says nothing by itself, but can be compared
    /// with other versions of the same file, and handed to `store`.
    pub async fn version(&self, path: RemotePath, cancellation: &Cancellation) -> Result<String> {
        let client = self.client();
        run(cancellation, async move { client.version(&path.into()).await }).await
    }

    /// Downloads a single file that somebody is waiting for, replacing `local`. With a `limit`,
    /// this fails for files that have more bytes than that.
    #[uniffi::method(default(limit = None))]
    pub fn fetch(&self, remote: RemotePath, local: String, limit: Option<u64>) -> Arc<Job> {
        self.job(Step::Fetch { remote: remote.into(), local: local.into(), limit })
    }

    /// Uploads a file that was edited, unless the server has something else than `expected` by
    /// now. Without that, the server must not have the file at all.
    pub fn store(&self, local: String, remote: RemotePath, expected: Option<String>) -> Arc<Job> {
        self.job(Step::Store { local: local.into(), remote: remote.into(), expected })
    }

    /// Uploads a file that was edited under another name if its own is taken.
    pub fn store_copy(&self, local: String, remote: RemotePath) -> Arc<Job> {
        self.job(Step::StoreCopy { local: local.into(), remote: remote.into() })
    }

    /// A file or a folder. On S3 there can be both of the same name, which `kind` is for.
    pub fn download(
        &self,
        remote: RemotePath,
        kind: EntryKind,
        local: String,
        existing: Existing,
    ) -> Arc<Job> {
        self.transfer(Work::Download { remote: remote.into(), kind, local: local.into(), existing })
    }

    pub fn upload(&self, local: String, folder: RemotePath, existing: Existing) -> Arc<Job> {
        self.transfer(Work::Upload { local: local.into(), folder: folder.into(), existing })
    }

    /// Deletes a file or a folder for good, including everything in it. On S3 there can be both of the
    /// same name, which `kind` is for.
    pub fn delete_entry(&self, path: RemotePath, kind: EntryKind) -> Arc<Job> {
        self.transfer(Work::Delete { path: path.into(), kind })
    }
}

impl Session {
    /// The same as in a [`TransferGroup`], but on its own.
    fn transfer(&self, work: Work) -> Arc<Job> {
        self.prepare(Task::Transfer(Attempt::new(work)))
    }

    pub(crate) fn job(&self, step: Step) -> Arc<Job> {
        self.prepare(Task::Step(step, Tally::default()))
    }

    fn prepare(&self, task: Task) -> Arc<Job> {
        Arc::new(Job { client: self.client(), task: Arc::new(task) })
    }
}

enum Task {
    Transfer(Attempt),
    Step(Step, Tally),
}

/// What only the apps that use this do, mostly with single files.
pub(crate) enum Step {
    Fetch {
        remote: starport_core::RemotePath,
        local: PathBuf,
        limit: Option<u64>,
    },
    Store {
        local: PathBuf,
        remote: starport_core::RemotePath,
        expected: Option<String>,
    },
    StoreCopy {
        local: PathBuf,
        remote: starport_core::RemotePath,
    },
    #[cfg(target_os = "ios")]
    Mirror(MirrorWork),
}

impl Step {
    async fn run(
        &self,
        session: &starport_core::Session,
        tally: &Tally,
    ) -> starport_core::Result<Outcome> {
        let edits = session.for_edits();
        Ok(match self {
            Step::Fetch { remote, local, limit } => {
                let metadata = download_file(&edits, remote, local, *limit, tally).await?;
                let version = Some(metadata.fingerprint().to_string());
                Outcome { local: Some(lossy_text(local)), version, ..Default::default() }
            }
            Step::Store { local, remote, expected } => {
                let expect = match expected {
                    Some(version) => Expect::Unchanged(version.parse()?),
                    None => Expect::Absent,
                };
                let metadata = upload_file(&edits, local, remote, expect, tally).await?;
                let version = Some(metadata.fingerprint().to_string());
                Outcome { remote: Some(remote.clone().into()), version, ..Default::default() }
            }
            Step::StoreCopy { local, remote } => {
                let (stored, metadata) = upload_copy(&edits, local, remote, tally).await?;
                let version = Some(metadata.fingerprint().to_string());
                Outcome { remote: Some(stored.into()), version, ..Default::default() }
            }
            #[cfg(target_os = "ios")]
            Step::Mirror(work) => work.run(session, tally).await?,
        })
    }
}

#[derive(Default, uniffi::Record)]
pub struct Outcome {
    /// Where a download was saved.
    pub local: Option<String>,
    /// Where an upload was stored.
    pub remote: Option<RemotePath>,
    /// Which version the server has now. Only for single files that are being edited.
    pub version: Option<String>,
    /// For work on a mirror, what the file is like now.
    #[cfg(target_os = "ios")]
    pub item: Option<MirrorItem>,
    /// The server had another version of a file by the time it was uploaded, and still has. This
    /// one is next to it, under this name.
    #[cfg(target_os = "ios")]
    pub kept_as: Option<Vec<u8>>,
    pub problems: Vec<Problem>,
}

impl From<Finished> for Outcome {
    fn from(Finished { saved, stored, problems }: Finished) -> Self {
        Self {
            local: saved.as_deref().map(lossy_text),
            remote: stored.map(Into::into),
            problems: explained(problems),
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct Problem {
    pub path: String,
    pub kind: ErrorKind,
    /// Mentions the path.
    pub message: String,
}

/// Something that takes a while. Does nothing until it is run.
#[derive(uniffi::Object)]
pub struct Job {
    client: Arc<Client>,
    task: Arc<Task>,
}

#[uniffi::export]
impl Job {
    /// Running it again after a failure continues with what is missing.
    pub async fn run(&self, cancellation: &Cancellation) -> Result<Outcome> {
        let (client, task) = (self.client.clone(), self.task.clone());
        run(cancellation, async move {
            match &*task {
                Task::Transfer(attempt) => attempt.run(&client).await.map(Into::into),
                Task::Step(step, tally) => client.note(step.run(client.session(), tally).await),
            }
        })
        .await
    }

    /// Cheap enough to call many times per second.
    pub fn totals(&self) -> Totals {
        match &*self.task {
            Task::Transfer(attempt) => attempt.totals(),
            Task::Step(_, tally) => tally.totals(),
        }
    }
}

fn explained(problems: Vec<starport_core::Problem>) -> Vec<Problem> {
    let explain = |problem: starport_core::Problem| Problem {
        message: starport_client::summary(&problem),
        path: problem.path,
        kind: problem.error.kind,
    };
    problems.into_iter().map(explain).collect()
}

fn lossy_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}
