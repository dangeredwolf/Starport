use starport_client::Measured;

use crate::{Cancellation, EntryKind, RemotePath, Result, SearchFailure, run};

/// Something to measure, as it was listed.
#[derive(uniffi::Record)]
pub struct MeasuredItem {
    pub path: RemotePath,
    pub kind: EntryKind,
    pub size: Option<u64>,
}

impl From<MeasuredItem> for Measured {
    fn from(item: MeasuredItem) -> Self {
        Self { path: item.path.into(), kind: item.kind, size: item.size }
    }
}

/// What was added up so far. Foundation has a `Measurement` already.
#[derive(uniffi::Record)]
pub struct MeasuredTotals {
    /// Different after each change.
    pub revision: u64,
    /// What is in the files, which is not the same as the space they take up on the disk of the server.
    pub bytes: u64,
    /// Everything that is not a folder. Links count, but not what they lead to.
    pub files: u64,
    /// Without the one that is measured, if it is only one.
    pub folders: u64,
    /// How many files the server does not tell the size of. They are not in `bytes`.
    pub unknown: u64,
    /// How many folders the server did not let us look into.
    pub missed: u64,
    /// Whether that was for lack of permission, at least for some. Sudo mode may help then.
    pub was_denied: bool,
    pub is_running: bool,
    /// Why it ended early.
    pub failure: Option<SearchFailure>,
}

impl From<starport_client::Measurement> for MeasuredTotals {
    fn from(sum: starport_client::Measurement) -> Self {
        Self {
            revision: sum.revision,
            bytes: sum.bytes,
            files: sum.files,
            folders: sum.folders,
            unknown: sum.unknown,
            missed: sum.missed,
            was_denied: sum.was_denied,
            is_running: sum.is_running,
            failure: sum
                .error
                .map(|error| SearchFailure { kind: error.kind, message: error.message }),
        }
    }
}

/// Runs from the start until it is ended, see `Session.measure`.
#[derive(uniffi::Object)]
pub struct Measure(pub(crate) starport_client::Measure);

#[uniffi::export]
impl Measure {
    /// What there is right now.
    pub fn state(&self) -> MeasuredTotals {
        self.0.state().into()
    }

    /// The state once it is not the one with this `revision` any more. Waits for as long as it takes.
    pub async fn changed(
        &self,
        revision: u64,
        cancellation: &Cancellation,
    ) -> Result<MeasuredTotals> {
        let changed = self.0.changed(revision);
        run(cancellation, async move { Ok(changed.await?.into()) }).await
    }

    /// Nobody is interested any more. Not for use afterwards.
    pub fn end(&self) {
        self.0.end();
    }
}
