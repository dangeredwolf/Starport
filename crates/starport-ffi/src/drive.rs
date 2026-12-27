//! Servers that appear in Finder or File Explorer.

use std::{path::Path, sync::Arc};

use starport_client::caught_now;

use crate::{Cancellation, RemotePath, Result, Session, run};

/// Implemented by the app. Called from any thread, and should not take long.
#[uniffi::export(with_foreign)]
pub trait DriveObserver: Send + Sync {
    /// Something in a folder on the server was changed by means of the drive. The session knows already.
    fn folder_changed(&self, folder: RemotePath);
    /// On S3, a file and a folder may have the same name, and only one of them was moved.
    fn moved(&self, from: RemotePath, to: RemotePath, is_folder: bool);
    /// Something else is on its way now, or has failed. This does not mention every bit of progress.
    fn status_changed(&self);
    /// Somebody else has changed a file while an app on this computer did, so there are two now. The one
    /// from here is the `copy`.
    fn kept_both(&self, file: RemotePath, copy: RemotePath);
}

/// Whatever an app throws arrives here as a panic, which is no reason for the drive to stop working.
struct Observer(Arc<dyn DriveObserver>);

impl starport_drive::Observer for Observer {
    fn folder_changed(&self, folder: &starport_core::RemotePath) {
        let _ = caught_now(|| self.0.folder_changed(folder.clone().into()));
    }
    fn moved(
        &self,
        from: &starport_core::RemotePath,
        to: &starport_core::RemotePath,
        is_folder: bool,
    ) {
        let _ = caught_now(|| self.0.moved(from.clone().into(), to.clone().into(), is_folder));
    }
    fn status_changed(&self) {
        let _ = caught_now(|| self.0.status_changed());
    }
    fn kept_both(&self, file: &starport_core::RemotePath, copy: &starport_core::RemotePath) {
        let _ = caught_now(|| self.0.kept_both(file.clone().into(), copy.clone().into()));
    }
}

/// What has not been uploaded yet.
#[derive(uniffi::Record)]
pub struct DriveReport {
    pub files: Vec<DriveFile>,
    pub bytes: u64,
    pub bytes_done: u64,
}

#[derive(uniffi::Record)]
pub struct DriveFile {
    pub id: u64,
    pub path: RemotePath,
    pub is_uploading: bool,
    /// Why the server does not have it yet.
    pub problem: Option<String>,
    /// Whether it is up to the user what happens next.
    pub is_stuck: bool,
}

/// Where drives are mounted. Kept for as long as there may be any.
#[cfg(target_os = "macos")]
#[derive(uniffi::Object)]
pub struct DriveFolder {
    /// `None` if another Starport was faster. There is room for both, but only one cleans up.
    _claim: Option<starport_drive::Claim>,
}

/// Creates the folder if necessary, and puts away what a Starport that has crashed left there.
#[cfg(target_os = "macos")]
#[uniffi::export]
pub async fn claim_drive_folder(
    folder: String,
    cancellation: &Cancellation,
) -> Result<Arc<DriveFolder>> {
    run(cancellation, async move {
        let claim = tokio::task::spawn_blocking(move || {
            caught_now(|| starport_drive::claim_mounts(Path::new(&folder)))
        });
        let claim = claim.await.unwrap_or_else(|_| Err(starport_client::cancelled()))??;
        Ok(Arc::new(DriveFolder { _claim: claim }))
    })
    .await
}

#[derive(uniffi::Object)]
pub struct Drive(Arc<starport_drive::Drive>);

#[uniffi::export]
impl Session {
    /// Gets everything ready for mounting the `start` folder of the server's address, or all that is on the
    /// server if that is empty. What has not been uploaded is kept in `storage`, which has
    /// to be the same one each time for the same server.
    pub async fn start_drive(
        &self,
        start: String,
        storage: String,
        observer: Arc<dyn DriveObserver>,
        cancellation: &Cancellation,
    ) -> Result<Arc<Drive>> {
        let client = self.client();
        run(cancellation, async move {
            let (pace, observer) = (starport_drive::Pace::default(), Arc::new(Observer(observer)));
            let folder = starport_drive::top_folder(&client, &start).await?;
            let drive =
                starport_drive::Drive::start(client, folder, Path::new(&storage), pace, observer);
            Ok(Arc::new(Drive(Arc::new(drive.await?))))
        })
        .await
    }
}

#[uniffi::export]
impl Drive {
    pub fn folder(&self) -> RemotePath {
        self.0.folder().clone().into()
    }

    /// Fails while an app still uses something on it, unless `force` is set.
    pub async fn unmount(&self, force: bool) -> Result<()> {
        let drive = self.0.clone();
        Ok(starport_client::run(async move { drive.unmount(force).await }).await?)
    }

    pub fn report(&self) -> DriveReport {
        let report = self.0.report();
        let files = report.files.into_iter().map(|file| DriveFile {
            id: file.id,
            path: file.path.into(),
            is_uploading: file.is_uploading,
            problem: file.problem.map(|error| error.message),
            is_stuck: file.is_stuck,
        });
        DriveReport { files: files.collect(), bytes: report.bytes, bytes_done: report.bytes_done }
    }

    /// Tries to upload what has failed again right away. Files that are stuck are only tried again if the
    /// user wants that.
    pub fn retry(&self, even_stuck: bool) {
        self.0.retry(even_stuck);
    }

    /// Saves a file somewhere else that couldn't be uploaded.
    pub async fn export(&self, id: u64, to: String) -> Result<()> {
        let drive = self.0.clone();
        Ok(starport_client::run(async move { drive.export(id, Path::new(&to)) }).await?)
    }

    /// Goes back to what the server has. What an app has written is lost.
    pub async fn discard(&self, id: u64) -> Result<()> {
        let drive = self.0.clone();
        Ok(starport_client::run(async move { drive.discard(id).await }).await?)
    }

    /// Stops answering the system, so unmount it before. What has not been uploaded yet is kept for the
    /// next time.
    pub fn close(&self) {
        self.0.close();
    }
}

#[cfg(target_os = "macos")]
#[uniffi::export]
impl Drive {
    /// Makes it appear in Finder as `title`. Returns where it is. Without `is_browsable`, nobody gets to
    /// see it who does not know that.
    pub async fn mount(&self, folder: String, title: String, is_browsable: bool) -> Result<String> {
        let drive = self.0.clone();
        let work = async move {
            let place = drive.mount(Path::new(&folder), &title, is_browsable).await?;
            Ok(crate::lossy_text(&place))
        };
        Ok(starport_client::run(work).await?)
    }
}

/// Whether this computer has the driver that drives need, which is WinFsp.
#[cfg(windows)]
#[uniffi::export]
pub fn is_drive_possible() -> bool {
    starport_drive::is_driver_installed()
}

#[cfg(windows)]
#[uniffi::export]
impl Drive {
    /// Makes it appear in File Explorer as `title`. It gets the `letter` if nobody else has it. Returns
    /// where it is, such as `Z:\`.
    pub async fn mount(&self, title: String, letter: Option<String>) -> Result<String> {
        let (drive, letter) = (self.0.clone(), letter.and_then(|letter| letter.chars().next()));
        Ok(starport_client::run(async move { drive.mount(&title, letter).await }).await?)
    }

    /// Where it is. `None` once it is not there any more, whoever has taken it away.
    pub fn mounted(&self) -> Option<String> {
        self.0.mounted()
    }

    /// Where something on the server is in File Explorer, if it is on the drive.
    pub fn place(&self, path: RemotePath) -> Option<String> {
        self.0.place(&path.into())
    }

    /// Something in a folder on the server was changed by other means than the drive.
    pub async fn look_again(&self, folder: RemotePath) -> Result<()> {
        let drive = self.0.clone();
        let work = async move {
            drive.look_again(&folder.into()).await;
            Ok(())
        };
        Ok(starport_client::run(work).await?)
    }
}
