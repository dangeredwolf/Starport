//! For systems that replicate a server, see `starport_mirror`.

use std::{path::PathBuf, sync::Arc, time::Duration, time::SystemTime};

use starport_core::Tally;
use starport_mirror::{Changes as MirrorChanges, Page as MirrorPage};

use crate::{Cancellation, Job, Outcome, Result, Session, Step, run};

pub use starport_mirror::Item as MirrorItem;

/// Links are what they lead to.
#[uniffi::remote(Record)]
pub struct MirrorItem {
    /// 0 is the root.
    pub id: i64,
    pub parent: i64,
    pub name: Vec<u8>,
    pub is_folder: bool,
    pub is_link: bool,
    pub size: Option<u64>,
    pub modified: Option<SystemTime>,
    pub mode: Option<u32>,
    /// Tells versions of the content apart.
    pub version: String,
    /// Tells versions of everything else apart.
    pub revision: i64,
}

#[uniffi::remote(Record)]
pub struct MirrorChanges {
    pub updated: Vec<MirrorItem>,
    pub gone: Vec<i64>,
    /// To ask again later.
    pub anchor: i64,
}

#[uniffi::remote(Record)]
pub struct MirrorPage {
    pub items: Vec<MirrorItem>,
    pub has_more: bool,
}

/// What is known about the files on a server.
#[derive(uniffi::Object)]
pub struct Mirror(Arc<starport_mirror::Mirror>);

#[uniffi::export]
impl Mirror {
    /// Keeps everything in `file`. `origin` tells servers apart. `start` is the folder to begin
    /// with, which is the home folder if that is empty.
    #[uniffi::constructor]
    pub fn new(file: String, origin: String, start: String) -> Result<Self> {
        let mirror = starport_mirror::Mirror::open(&PathBuf::from(file), &origin, &start)?;
        Ok(Self(Arc::new(mirror)))
    }

    pub fn item(&self, id: i64) -> Result<MirrorItem> {
        Ok(self.0.item(id)?)
    }

    /// `None` for a folder that was never listed.
    pub fn children(&self, folder: i64) -> Result<Option<Vec<MirrorItem>>> {
        Ok(self.0.children(folder)?)
    }

    /// A page of items in a folder, ordered by ID, or `None` for a folder that was never listed.
    pub fn children_page(
        &self,
        folder: i64,
        after: Option<i64>,
        limit: u32,
    ) -> Result<Option<MirrorPage>> {
        Ok(self.0.children_page(folder, after, limit as usize)?)
    }

    /// A page of everything there is, ordered by ID.
    pub fn everything_page(&self, after: Option<i64>, limit: u32) -> Result<MirrorPage> {
        Ok(self.0.all_page(after, limit as usize)?)
    }

    pub fn anchor(&self) -> Result<i64> {
        Ok(self.0.anchor()?)
    }

    /// `None` if that was too long ago to tell.
    pub fn changes(&self, since: i64) -> Result<Option<MirrorChanges>> {
        Ok(self.0.changes(since)?)
    }

    /// Lists a folder. Returns whether anything in it is different.
    pub async fn refresh(
        &self,
        session: &Session,
        folder: i64,
        cancellation: &Cancellation,
    ) -> Result<bool> {
        let (mirror, client) = (self.0.clone(), session.client());
        run(
            cancellation,
            async move { client.note(mirror.refresh(client.session(), folder).await) },
        )
        .await
    }

    /// Lists folders that were listed before, but not within the last few seconds. Returns whether
    /// anything is different.
    pub async fn refresh_known(
        &self,
        session: &Session,
        unless_within_seconds: u32,
        limit: u32,
        cancellation: &Cancellation,
    ) -> Result<bool> {
        let (mirror, client) = (self.0.clone(), session.client());
        let within = Duration::from_secs(unless_within_seconds.into());
        run(cancellation, async move {
            client.note(mirror.refresh_known(client.session(), within, limit as usize).await)
        })
        .await
    }

    pub async fn make_folder(
        &self,
        session: &Session,
        folder: i64,
        name: Vec<u8>,
        cancellation: &Cancellation,
    ) -> Result<MirrorItem> {
        let (mirror, client) = (self.0.clone(), session.client());
        run(cancellation, async move {
            client.note(mirror.make_folder(client.session(), folder, &name).await)
        })
        .await
    }

    /// Also moves. Fails if something with the new name exists.
    pub async fn rename(
        &self,
        session: &Session,
        id: i64,
        folder: i64,
        name: Vec<u8>,
        cancellation: &Cancellation,
    ) -> Result<MirrorItem> {
        let (mirror, client) = (self.0.clone(), session.client());
        run(cancellation, async move {
            client.note(mirror.rename(client.session(), id, folder, &name).await)
        })
        .await
    }

    /// Downloads the latest version of a file.
    pub fn fetch(&self, session: &Session, id: i64, local: String) -> Arc<Job> {
        self.job(session, Action::Fetch { id, local: local.into() })
    }

    pub fn create(&self, session: &Session, folder: i64, name: Vec<u8>, local: String) -> Arc<Job> {
        self.job(session, Action::Create { folder, name, local: local.into() })
    }

    /// Uploads a file that was changed when it was `base`. If the server has another version by
    /// now, both are kept; when `copy_folder` and `copy_name` are set, the user's copy is stored
    /// there so the server's version stays intact where it was.
    #[uniffi::method(default(copy_folder = None, copy_name = None))]
    pub fn update(
        &self,
        session: &Session,
        id: i64,
        local: String,
        base: String,
        copy_folder: Option<i64>,
        copy_name: Option<Vec<u8>>,
    ) -> Arc<Job> {
        self.job(
            session,
            Action::Update { id, local: local.into(), base, copy_to: copy_folder.zip(copy_name) },
        )
    }

    /// Deletes for good. Fails if a file is no longer `base`.
    pub fn remove(
        &self,
        session: &Session,
        id: i64,
        base: Option<String>,
        recursive: bool,
    ) -> Arc<Job> {
        self.job(session, Action::Remove { id, base, recursive })
    }
}

impl Mirror {
    fn job(&self, session: &Session, action: Action) -> Arc<Job> {
        session.job(Step::Mirror(MirrorWork { mirror: self.0.clone(), action }))
    }
}

pub(crate) struct MirrorWork {
    mirror: Arc<starport_mirror::Mirror>,
    action: Action,
}

enum Action {
    Fetch { id: i64, local: PathBuf },
    Create { folder: i64, name: Vec<u8>, local: PathBuf },
    Update { id: i64, local: PathBuf, base: String, copy_to: Option<(i64, Vec<u8>)> },
    Remove { id: i64, base: Option<String>, recursive: bool },
}

impl MirrorWork {
    pub async fn run(
        &self,
        session: &starport_core::Session,
        tally: &Tally,
    ) -> starport_core::Result<Outcome> {
        let mirror = &self.mirror;
        let mut outcome = Outcome::default();
        match &self.action {
            Action::Fetch { id, local } => {
                outcome.item = Some(mirror.fetch(session, *id, local, tally).await?);
                outcome.local = Some(super::lossy_text(local));
            }
            Action::Create { folder, name, local } => {
                let item = mirror.create(session, *folder, name, local, tally).await?;
                outcome.item = Some(item);
            }
            Action::Update { id, local, base, copy_to } => {
                let copy_to = copy_to.as_ref().map(|(folder, name)| (*folder, name.as_slice()));
                let updated = mirror.update(session, *id, local, base, copy_to, tally).await?;
                outcome.item = Some(updated.item);
                outcome.kept_as = updated.kept_as;
            }
            Action::Remove { id, base, recursive } => {
                mirror.remove(session, *id, base.as_deref(), *recursive, tally).await?;
            }
        }
        Ok(outcome)
    }
}
