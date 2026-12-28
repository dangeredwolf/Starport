//! Keeping two folders the same, see [`starport_sync`]. Phones have no paths for most of the folders that
//! somebody might choose there.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use starport_client::{Client, lock};
use starport_core::Site;
use starport_sync::{Action, Conflicts, End, Memory, Meter, Mode, Pair, Reason, Why};

use crate::{Cancellation, Problem, RemotePath, Result, Session, explained, lossy_text, run};

/// One of the two folders.
#[derive(Clone, uniffi::Enum)]
pub enum SyncSide {
    /// On this computer.
    Here { path: String },
    /// Not in sudo mode.
    There { session: Arc<Session>, folder: RemotePath },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum SyncEnd {
    First,
    Second,
}

impl From<SyncEnd> for End {
    fn from(end: SyncEnd) -> Self {
        match end {
            SyncEnd::First => Self::First,
            SyncEnd::Second => Self::Second,
        }
    }
}

impl From<End> for SyncEnd {
    fn from(end: End) -> Self {
        match end {
            End::First => Self::First,
            End::Second => Self::Second,
        }
    }
}

#[derive(Debug, Clone, uniffi::Enum)]
pub enum SyncMode {
    /// Whatever was added, changed, or deleted on either side since the last time also is on the other.
    Both,
    /// Files that are new or newer go to one side. Nothing is deleted there.
    Update { to: SyncEnd },
    /// One side becomes the same as the other. What only it has is deleted.
    Mirror { to: SyncEnd },
}

/// What to do about a file that was changed on both sides.
#[derive(Debug, Clone, uniffi::Enum)]
pub enum SyncConflicts {
    /// Neither is touched until somebody decides.
    Leave,
    /// If the dates tell.
    KeepNewer,
    Keep {
        end: SyncEnd,
    },
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct SyncOptions {
    pub mode: SyncMode,
    pub conflicts: SyncConflicts,
    /// Patterns for what to leave alone on both sides, like `*.log`, `cache/`, or `build/*.o`.
    pub excludes: Vec<String>,
    /// Does not read files to find out whether they are the same if they are of the same size.
    pub trusts_size: bool,
}

impl From<SyncOptions> for starport_sync::Options {
    fn from(options: SyncOptions) -> Self {
        Self {
            mode: match options.mode {
                SyncMode::Both => Mode::Both,
                SyncMode::Update { to } => Mode::Update { to: to.into() },
                SyncMode::Mirror { to } => Mode::Mirror { to: to.into() },
            },
            conflicts: match options.conflicts {
                SyncConflicts::Leave => Conflicts::Leave,
                SyncConflicts::KeepNewer => Conflicts::KeepNewer,
                SyncConflicts::Keep { end } => Conflicts::Keep(end.into()),
            },
            excludes: options.excludes,
            trusts_size: options.trusts_size,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum SyncAction {
    MakeFolder {
        on: SyncEnd,
    },
    Copy {
        to: SyncEnd,
    },
    Remove {
        from: SyncEnd,
    },
    /// Somebody has to say which one to keep, see `SyncPlan.resolve`.
    Conflict,
}

impl From<Action> for SyncAction {
    fn from(action: Action) -> Self {
        match action {
            Action::MakeFolder { on } => Self::MakeFolder { on: on.into() },
            Action::Copy { to } => Self::Copy { to: to.into() },
            Action::Remove { from } => Self::Remove { from: from.into() },
            Action::Conflict => Self::Conflict,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum SyncReason {
    /// The other side does not have it.
    New,
    /// It is different from what the other side has.
    Changed,
    /// It was changed on one side after it was deleted on the other.
    ChangedAndDeleted,
    /// The file that is replaced is newer, or was changed as well.
    ReplacesNewer,
    /// The other side does not have it any more, or never did.
    Gone,
    ChangedOnBoth,
}

impl From<Reason> for SyncReason {
    fn from(reason: Reason) -> Self {
        match reason {
            Reason::New => Self::New,
            Reason::Changed => Self::Changed,
            Reason::ChangedAndDeleted => Self::ChangedAndDeleted,
            Reason::ReplacesNewer => Self::ReplacesNewer,
            Reason::Gone => Self::Gone,
            Reason::ChangedOnBoth => Self::ChangedOnBoth,
        }
    }
}

/// What a side has of something.
#[derive(Debug, Clone, uniffi::Record)]
pub struct SyncVersion {
    pub size: Option<u64>,
    pub modified: Option<std::time::SystemTime>,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct SyncStep {
    /// Where it is, below the folders. For display only.
    pub name: String,
    pub action: SyncAction,
    pub reason: SyncReason,
    pub is_folder: bool,
    /// Whether to do it, see `SyncPlan.set_on`.
    pub is_on: bool,
    /// How much there is to send.
    pub size: u64,
    /// `None` for what a side does not have.
    pub first: Option<SyncVersion>,
    pub second: Option<SyncVersion>,
}

impl From<&starport_sync::Step> for SyncStep {
    fn from(step: &starport_sync::Step) -> Self {
        let version = |end| {
            let version = step.version(end)?;
            Some(SyncVersion { size: version.size, modified: version.modified })
        };
        Self {
            name: step.name(),
            action: step.action.into(),
            reason: step.reason.into(),
            is_folder: step.is_folder,
            is_on: step.is_on,
            size: step.size(),
            first: version(End::First),
            second: version(End::Second),
        }
    }
}

/// Why something is left alone on both sides.
#[derive(Debug, Clone, uniffi::Enum)]
pub enum SyncObstacle {
    /// A folder that could not be opened, or a file that could not be read.
    Unreadable {
        message: String,
    },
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

#[derive(Debug, Clone, uniffi::Record)]
pub struct SyncNote {
    /// Where it is, below the folders. Empty for the folders themselves.
    pub name: String,
    pub obstacle: SyncObstacle,
}

impl From<&starport_sync::Note> for SyncNote {
    fn from(note: &starport_sync::Note) -> Self {
        let obstacle = match &note.why {
            Why::Unreadable(error) => SyncObstacle::Unreadable { message: error.message.clone() },
            Why::Link => SyncObstacle::Link,
            Why::NotAFile => SyncObstacle::NotAFile,
            Why::SameName => SyncObstacle::SameName,
            Why::Unseen => SyncObstacle::Unseen,
            Why::OtherKind => SyncObstacle::OtherKind,
            Why::ImpossibleName => SyncObstacle::ImpossibleName,
            Why::Own => SyncObstacle::Own,
        };
        Self { name: note.name(), obstacle }
    }
}

/// What is going to happen to one side, without the steps that are off.
#[derive(Debug, Clone, uniffi::Record)]
pub struct SyncChanges {
    /// Files that go there.
    pub files: u64,
    pub bytes: u64,
    /// Folders that are created there, which may include the one that is synchronized.
    pub folders: u64,
    /// Files and folders that are deleted there.
    pub removals: u64,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct SyncSummary {
    pub first: SyncChanges,
    pub second: SyncChanges,
    pub conflicts: u64,
    /// Files and folders that are the same already.
    pub same: u64,
    /// There is nothing to do.
    pub is_empty: bool,
    /// The side that loses all of its files, or most of them if there are many. Ask about that, as more often
    /// than not somebody has picked the wrong folder, or a disk is not connected.
    pub drastic: Option<SyncEnd>,
}

/// How far along something is.
#[derive(Debug, Clone, uniffi::Record)]
pub struct SyncProgress {
    /// Files and folders that were found while comparing.
    pub found: u64,
    /// Whether files are read to compare their contents. The numbers below are about that until it is over.
    pub is_reading: bool,
    /// Files to be sent or deleted.
    pub files: u64,
    pub files_done: u64,
    pub bytes: u64,
    pub bytes_done: u64,
    /// The file that was begun last.
    pub current: String,
}

impl From<&Meter> for SyncProgress {
    fn from(meter: &Meter) -> Self {
        let reading = meter.read();
        Self {
            found: reading.found,
            is_reading: reading.is_reading,
            files: reading.files,
            files_done: reading.files_done,
            bytes: reading.bytes,
            bytes_done: reading.bytes_done,
            current: reading.current,
        }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct SyncReport {
    pub copied: u64,
    /// Folders that were created.
    pub created: u64,
    pub removed: u64,
    /// What was left out, and why. The next time, it is tried again.
    pub problems: Vec<Problem>,
}

#[derive(Clone)]
enum Place {
    Here(PathBuf),
    There(Arc<Client>, starport_core::RemotePath),
}

impl From<SyncSide> for Place {
    fn from(side: SyncSide) -> Self {
        match side {
            SyncSide::Here { path } => Self::Here(path.into()),
            SyncSide::There { session, folder } => Self::There(session.client(), folder.into()),
        }
    }
}

impl Place {
    fn site(&self) -> Site {
        match self {
            Self::Here(path) => Site::Here(path.clone()),
            Self::There(client, folder) => Site::There(client.session().clone(), folder.clone()),
        }
    }

    async fn identity(&self) -> starport_core::Result<String> {
        match self {
            Self::Here(path) => Ok(starport_sync::local_identity(path)),
            Self::There(client, folder) => client.identify(folder).await,
        }
    }
}

struct Folders {
    storage: PathBuf,
    places: [Place; 2],
}

impl Folders {
    async fn pair(&self) -> starport_core::Result<Pair> {
        let names = [self.places[0].identity().await?, self.places[1].identity().await?];
        Ok(Memory::open(&self.storage)?.pair(&names[0], &names[1]))
    }
}

/// Two folders to synchronize. Which one is the first does not matter for what is known about them.
#[derive(uniffi::Object)]
pub struct SyncPair {
    folders: Arc<Folders>,
    /// Of the comparison that was begun last.
    meter: Mutex<Arc<Meter>>,
}

#[uniffi::export]
impl SyncPair {
    /// `storage` is the file that keeps track of what both sides had when they were last the same. It is
    /// `Syncs.db` next to the saved servers, for all pairs.
    #[uniffi::constructor]
    pub fn new(storage: String, first: SyncSide, second: SyncSide) -> Self {
        let places = [first.into(), second.into()];
        Self {
            folders: Arc::new(Folders { storage: storage.into(), places }),
            meter: Mutex::default(),
        }
    }

    /// Finds out what there is to do. Changes nothing.
    pub async fn compare(
        &self,
        options: SyncOptions,
        cancellation: &Cancellation,
    ) -> Result<Arc<SyncPlan>> {
        let (folders, meter) = (self.folders.clone(), Arc::new(Meter::default()));
        *lock(&self.meter) = meter.clone();
        run(cancellation, async move {
            let pair = folders.pair().await?;
            let sites = folders.places.each_ref().map(Place::site);
            let plan = starport_sync::compare(sites, &pair, &options.into(), &meter).await?;
            Ok(Arc::new(SyncPlan { folders, plan: Mutex::new(plan), meter: Mutex::default() }))
        })
        .await
    }

    /// How far along `compare` is. Cheap enough to call many times per second.
    pub fn progress(&self) -> SyncProgress {
        SyncProgress::from(&**lock(&self.meter))
    }
}

/// Everything there is to do, for the user to look at and to change. Steps are referred to by number, starting
/// from 0. Numbers that there are no steps for are ignored.
#[derive(uniffi::Object)]
pub struct SyncPlan {
    folders: Arc<Folders>,
    plan: Mutex<starport_sync::Plan>,
    meter: Mutex<Arc<Meter>>,
}

/// Whoever shows a folder that was changed has to look again, however this ends.
struct Touched(Vec<(Arc<Client>, starport_core::RemotePath)>);

impl Drop for Touched {
    fn drop(&mut self) {
        for (client, folder) in &self.0 {
            client.changed(folder);
        }
    }
}

#[uniffi::export]
impl SyncPlan {
    /// Handing these over takes a while if there are many. They only change by `set_on` and `resolve`.
    pub fn steps(&self) -> Vec<SyncStep> {
        lock(&self.plan).steps().iter().map(Into::into).collect()
    }

    /// What is left alone on both sides.
    pub fn notes(&self) -> Vec<SyncNote> {
        lock(&self.plan).notes.iter().map(Into::into).collect()
    }

    pub fn summary(&self) -> SyncSummary {
        let plan = lock(&self.plan);
        let changes = |end| {
            let (files, bytes) = plan.copies(end);
            SyncChanges {
                files: files as u64,
                bytes,
                folders: plan.folders(end) as u64,
                removals: plan.removals(end) as u64,
            }
        };
        SyncSummary {
            first: changes(End::First),
            second: changes(End::Second),
            conflicts: plan.conflicts() as u64,
            same: plan.same as u64,
            is_empty: plan.is_empty(),
            drastic: plan.is_drastic().map(Into::into),
        }
    }

    /// Whether to carry out a step. Others that are of no use without it, or that it needs, follow along, so
    /// look at the `steps` again. Conflicts have to be resolved instead.
    pub fn set_on(&self, step: u32, is_on: bool) {
        let mut plan = lock(&self.plan);
        if (step as usize) < plan.steps().len() {
            plan.set(step as usize, is_on);
        }
    }

    /// Decides about a conflict. Without `keep`, both files stay as they are. Also changes the direction of
    /// anything else that both sides have, but only one side ever changes with an update or a mirror: to keep
    /// what is there, the step is turned off.
    pub fn resolve(&self, step: u32, keep: Option<SyncEnd>) {
        let mut plan = lock(&self.plan);
        if (step as usize) < plan.steps().len() {
            plan.resolve(step as usize, keep.map(Into::into));
        }
    }

    /// The folders on a server whose contents are going to change, for whoever shows them. Nothing for one that is
    /// on this computer.
    pub fn touched(&self, on: SyncEnd) -> Vec<RemotePath> {
        let sites = lock(&self.plan).touched(on.into());
        let folder = |site| match site {
            Site::There(_, folder) => Some(folder.into()),
            Site::Here(_) => None,
        };
        sites.into_iter().filter_map(folder).collect()
    }

    /// Carries out the plan as it is now. Whatever has changed since the comparison is left alone and is among
    /// the problems. If this is cancelled, what was done until then is remembered. Compare again afterwards.
    pub async fn apply(&self, cancellation: &Cancellation) -> Result<SyncReport> {
        let (folders, plan) = (self.folders.clone(), lock(&self.plan).clone());
        let meter = Arc::new(Meter::default());
        *lock(&self.meter) = meter.clone();
        run(cancellation, async move {
            let pair = folders.pair().await?;
            let mut touched = Touched(Vec::new());
            for (place, end) in folders.places.iter().zip([End::First, End::Second]) {
                let Place::There(client, _) = place else { continue };
                for site in plan.touched(end) {
                    if let Site::There(_, folder) = site {
                        touched.0.push((client.clone(), folder));
                    }
                }
            }
            let report = starport_sync::apply(&plan, &pair, &meter).await?;
            Ok(SyncReport {
                copied: report.copied as u64,
                created: report.created as u64,
                removed: report.removed as u64,
                problems: explained(report.problems),
            })
        })
        .await
    }

    /// How far along `apply` is. Cheap enough to call many times per second.
    pub fn progress(&self) -> SyncProgress {
        SyncProgress::from(&**lock(&self.meter))
    }
}

/// The folder on this computer that a folder on a server was last synchronized with, to suggest it again.
/// For `storage`, see [`SyncPair`].
#[uniffi::export]
pub async fn last_synced_folder(
    storage: String,
    session: &Session,
    folder: RemotePath,
) -> Result<Option<String>> {
    let client = session.client();
    let work = async move {
        // There is no reason to make a file for this.
        let Some(name) =
            client.folder_identity(&folder.into()).filter(|_| Path::new(&storage).exists())
        else {
            return Ok(None);
        };
        let found = Memory::open(Path::new(&storage))?.local_partner(&name)?;
        Ok(found.as_deref().map(lossy_text))
    };
    Ok(starport_client::run(work).await?)
}

#[cfg(all(test, unix))]
mod tests {
    use std::{fs, sync::Arc};

    use super::*;
    use crate::{
        SshSetup,
        transfer::{common, tests::Nobody},
    };

    #[tokio::test]
    async fn synchronizes_as_the_user_decides() {
        let server = common::Sshd::start("").await;
        server.introduce(server.port);
        let config = server.target(server.port, "").config_file.unwrap();
        let ssh = SshSetup::System { config_file: Some(lossy_text(&config)) };
        let address = crate::parse_address("sftp://test".into()).unwrap();
        let session = Arc::new(Session::new(address, vec![], ssh, Arc::new(Nobody)).unwrap());
        let folder = RemotePath { bytes: lossy_text(&server.files()).into_bytes() };
        let local = server.root().join("local");
        fs::create_dir(&local).unwrap();
        for (name, here, there) in [("both", "one", "other"), ("clash", "mine", "theirs")] {
            fs::write(local.join(name), here).unwrap();
            fs::write(server.files().join(name), there).unwrap();
        }
        fs::write(local.join("new"), "new").unwrap();
        fs::write(local.join("unwanted"), "").unwrap();

        let storage = lossy_text(&server.root().join("Syncs.db"));
        let last = || last_synced_folder(storage.clone(), &session, folder.clone());
        assert_eq!(last().await.unwrap(), None);
        assert!(!Path::new(&storage).exists());
        let here = SyncSide::Here { path: lossy_text(&local) };
        let there = SyncSide::There { session: session.clone(), folder: folder.clone() };
        let pair = SyncPair::new(storage.clone(), here, there);
        let options = |mode| SyncOptions {
            mode,
            conflicts: SyncConflicts::Leave,
            excludes: vec![],
            trusts_size: false,
        };
        let cancellation = Cancellation::new();
        let plan = pair.compare(options(SyncMode::Both), &cancellation).await.unwrap();
        assert!(pair.progress().found > 0);
        let steps = plan.steps();
        let number = |name: &str| steps.iter().position(|step| step.name == name).unwrap() as u32;
        assert_eq!(plan.summary().conflicts, 2);
        assert_eq!(steps[number("clash") as usize].first.as_ref().unwrap().size, Some(4));
        assert!(steps[number("new") as usize].second.is_none());
        plan.set_on(number("unwanted"), false);
        plan.resolve(number("clash"), Some(SyncEnd::Second));
        plan.set_on(99, true);
        plan.resolve(99, None);
        let summary = plan.summary();
        assert_eq!((summary.first.files, summary.second.files, summary.conflicts), (1, 1, 1));

        assert_eq!(plan.touched(SyncEnd::Second)[0].bytes, folder.bytes);
        assert!(plan.touched(SyncEnd::First).is_empty());

        // Whoever shows the folder has to look again.
        session.contents(folder.clone(), true, &cancellation).await.unwrap();
        assert!(session.recent(folder.clone(), 60_000).is_some());
        let report = plan.apply(&cancellation).await.unwrap();
        assert_eq!((report.copied, report.problems.len()), (2, 0));
        assert_eq!(plan.progress().files_done, 2);
        assert!(session.recent(folder.clone(), 60_000).is_none());
        assert_eq!(fs::read(local.join("clash")).unwrap(), b"theirs");
        assert_eq!(fs::read(local.join("both")).unwrap(), b"one");
        assert_eq!(fs::read(server.files().join("new")).unwrap(), b"new");
        assert!(!server.files().join("unwanted").exists());
        assert_eq!(last().await.unwrap(), Some(lossy_text(&local)));

        let stopped = Cancellation::new();
        stopped.cancel();
        let mirror = || options(SyncMode::Mirror { to: SyncEnd::First });
        assert!(pair.compare(mirror(), &stopped).await.is_err());
        let plan = pair.compare(mirror(), &cancellation).await.unwrap();
        assert_eq!(plan.summary().first.removals, 1);
        plan.apply(&cancellation).await.unwrap();
        assert!(!local.join("unwanted").exists());
        assert_eq!(fs::read(local.join("both")).unwrap(), b"other");
    }
}
