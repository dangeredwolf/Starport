//! Files that are open in other apps.

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use starport_client::{EditFailure, FileStamp};
use starport_core::ErrorKind;

/// Tells whether a file was written to since, without reading it. What the numbers mean is up to the app,
/// as they are only compared.
#[uniffi::remote(Record)]
pub struct FileStamp {
    pub file: u64,
    pub size: u64,
    pub written: i64,
}

#[uniffi::remote(Enum)]
pub enum EditFailure {
    /// The user wanted that, also by not entering a password.
    Stopped,
    /// Another app keeps the file for itself.
    Locked,
    Failed {
        kind: ErrorKind,
    },
    /// Something that did not come from here.
    Other,
}

#[derive(uniffi::Enum)]
pub enum EditStep {
    /// Leave it until the user, or another change, says otherwise.
    Stop,
    /// Find out what the server has now, then let the user decide between the two.
    Compare,
    /// Try again after a while. The user should only hear about it if `tell` is set.
    Wait { milliseconds: u64, tell: bool },
    /// Trying again would not help, so let the user decide.
    Refuse,
}

impl From<starport_client::EditStep> for EditStep {
    fn from(step: starport_client::EditStep) -> Self {
        match step {
            starport_client::EditStep::Stop => Self::Stop,
            starport_client::EditStep::Compare => Self::Compare,
            starport_client::EditStep::Wait { pause, tell } => {
                Self::Wait { milliseconds: pause.as_millis() as u64, tell }
            }
            starport_client::EditStep::Refuse => Self::Refuse,
        }
    }
}

/// Decides when a file that is open in another app has to be uploaded, and what to do if that fails.
#[derive(Default, uniffi::Object)]
pub struct EditTracker {
    inner: Mutex<starport_client::EditTracker>,
}

impl EditTracker {
    fn lock(&self) -> MutexGuard<'_, starport_client::EditTracker> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[uniffi::export]
impl EditTracker {
    #[uniffi::constructor]
    pub fn new() -> Self {
        Self::default()
    }

    /// In a row.
    pub fn failures(&self) -> u32 {
        self.lock().failures()
    }

    /// The file as it was when it was the same as on the server. Unknown after a restart.
    pub fn settled(&self) -> Option<FileStamp> {
        self.lock().settled()
    }

    /// Whether the file may have been written to since it was the same as on the server.
    pub fn is_touched(&self, now: Option<FileStamp>) -> bool {
        self.lock().is_touched(now)
    }

    /// Whether there is something in the file that nobody has tried to upload yet.
    pub fn is_new(&self, now: Option<FileStamp>) -> bool {
        self.lock().is_new(now)
    }

    /// The server has what is in the file.
    pub fn settle(&self, now: Option<FileStamp>) {
        self.lock().settle(now);
    }

    /// The file is about to be uploaded as it is now.
    pub fn attempt(&self, now: FileStamp) {
        self.lock().attempt(now);
    }

    /// What was tried before may be tried again.
    pub fn retry(&self) {
        self.lock().retry();
    }

    /// The next upload goes next to what the server has.
    pub fn keep_both(&self) {
        self.lock().keep_both();
    }

    pub fn keeps_both(&self) -> bool {
        self.lock().keeps_both()
    }

    /// Whether to upload, given that the content is the same as on the server or not.
    pub fn needs_upload(&self, is_same: bool) -> bool {
        self.lock().needs_upload(is_same)
    }

    pub fn uploaded(&self) {
        self.lock().uploaded();
    }

    /// The pause doubles with each failure.
    pub fn failed(&self, failure: EditFailure, first_pause_milliseconds: u64) -> EditStep {
        self.lock().failed(failure, Duration::from_millis(first_pause_milliseconds)).into()
    }
}
