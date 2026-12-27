//! What to do about a file that was opened in another app, whenever that app writes to it. Watching the
//! file, copying it and talking to the user are up to the app.

use std::time::Duration;

use starport_core::ErrorKind;

/// Retrying does not get any less frequent than this.
const LONGEST_PAUSE: Duration = Duration::from_secs(300);

/// Tells whether a file was written to since, without reading it. Some apps write to the file, some put
/// another in its place. What the numbers mean is up to the system, as they are only compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStamp {
    pub file: u64,
    pub size: u64,
    pub written: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditFailure {
    /// The user wanted that, also by not entering a password.
    Stopped,
    /// Another app keeps the file for itself.
    Locked,
    Failed {
        kind: ErrorKind,
    },
    /// Something that the core has nothing to do with.
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditStep {
    /// Leave it until the user, or another change, says otherwise.
    Stop,
    /// Find out what the server has now, then let the user decide between the two.
    Compare,
    /// Try again after a while. The user should only hear about it if `tell` is set.
    Wait { pause: Duration, tell: bool },
    /// Trying again would not help, so let the user decide.
    Refuse,
}

/// The local side of one file. Without a stamp, there is no such file.
#[derive(Debug, Default)]
pub struct EditTracker {
    /// The file as it was when it was the same as on the server. Unknown after a restart.
    settled: Option<FileStamp>,
    /// The file as it was when it was last tried to upload it. Trying the same again is not up to
    /// [`is_new`](Self::is_new), or else it would never end.
    tried: Option<FileStamp>,
    keeps_both: bool,
    failures: u32,
}

impl EditTracker {
    /// In a row.
    pub fn failures(&self) -> u32 {
        self.failures
    }

    pub fn settled(&self) -> Option<FileStamp> {
        self.settled
    }

    /// Whether the file may have been written to since it was the same as on the server.
    pub fn is_touched(&self, now: Option<FileStamp>) -> bool {
        now.is_some() && now != self.settled
    }

    /// Whether there is something in the file that nobody has tried to upload yet.
    pub fn is_new(&self, now: Option<FileStamp>) -> bool {
        self.is_touched(now) && now != self.tried
    }

    /// The server has what is in the file.
    pub fn settle(&mut self, now: Option<FileStamp>) {
        self.settled = now;
        self.tried = None;
    }

    /// The file is about to be uploaded as it is now.
    pub fn attempt(&mut self, now: FileStamp) {
        self.tried = Some(now);
    }

    /// What was tried before may be tried again.
    pub fn retry(&mut self) {
        self.tried = None;
    }

    /// The next upload goes next to what the server has.
    pub fn keep_both(&mut self) {
        self.keeps_both = true;
    }

    pub fn keeps_both(&self) -> bool {
        self.keeps_both
    }

    /// Apps also write to files without changing anything.
    pub fn needs_upload(&self, is_same: bool) -> bool {
        !is_same || self.keeps_both
    }

    pub fn uploaded(&mut self) {
        self.keeps_both = false;
        self.failures = 0;
    }

    /// `first_pause` doubles with each failure.
    pub fn failed(&mut self, failure: EditFailure, first_pause: Duration) -> EditStep {
        self.keeps_both = false;
        let is_locked = failure == EditFailure::Locked;
        match failure {
            EditFailure::Stopped | EditFailure::Failed { kind: ErrorKind::Cancelled } => {
                EditStep::Stop
            }
            EditFailure::Failed { kind: ErrorKind::RemoteChanged | ErrorKind::AlreadyExists } => {
                EditStep::Compare
            }
            EditFailure::Failed { kind } if !kind.is_transient() => EditStep::Refuse,
            EditFailure::Other => EditStep::Refuse,
            EditFailure::Failed { .. } | EditFailure::Locked => {
                let pause =
                    first_pause.saturating_mul(1 << self.failures.min(5)).min(LONGEST_PAUSE);
                self.failures = self.failures.saturating_add(1);
                // Apps that lock files let go of them sooner or later, and then this is not news.
                EditStep::Wait { pause, tell: self.failures == 1 && !is_locked }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST: Duration = Duration::from_secs(10);

    fn stamp(written: i64) -> FileStamp {
        FileStamp { file: 1, size: 2, written }
    }

    #[test]
    fn only_what_is_new_is_uploaded() {
        let mut edit = EditTracker::default();
        edit.settle(Some(stamp(1)));
        assert!(!edit.is_new(Some(stamp(1))));
        assert!(!edit.is_new(None), "it was deleted, or is being replaced");
        assert!(edit.is_new(Some(stamp(2))));

        edit.attempt(stamp(2));
        assert!(!edit.is_new(Some(stamp(2))), "it would never end");
        assert!(edit.is_touched(Some(stamp(2))), "but it is not on the server");
        assert!(edit.is_new(Some(stamp(3))), "it was saved again during the upload");
        edit.retry();
        assert!(edit.is_new(Some(stamp(2))));

        edit.settle(Some(stamp(2)));
        assert!(!edit.is_touched(Some(stamp(2))));
        assert!(edit.is_touched(Some(stamp(3))));
    }

    #[test]
    fn everything_is_looked_at_after_a_restart() {
        let edit = EditTracker::default();
        assert!(edit.is_new(Some(stamp(1))));
        assert!(!edit.needs_upload(true));
        assert!(edit.needs_upload(false));
    }

    #[test]
    fn pauses_get_longer() {
        let mut edit = EditTracker::default();
        let lost = EditFailure::Failed { kind: ErrorKind::ConnectionLost };
        let steps: Vec<_> = (0..7).map(|_| edit.failed(lost, FIRST)).collect();
        let expected =
            [10, 20, 40, 80, 160, 300, 300].into_iter().enumerate().map(|(index, seconds)| {
                EditStep::Wait { pause: Duration::from_secs(seconds), tell: index == 0 }
            });
        assert_eq!(steps, expected.collect::<Vec<_>>());
        assert_eq!(edit.failures(), 7);
        edit.uploaded();
        assert_eq!(edit.failed(lost, FIRST), EditStep::Wait { pause: FIRST, tell: true });
    }

    #[test]
    fn locks_are_not_news() {
        let mut edit = EditTracker::default();
        assert_eq!(
            edit.failed(EditFailure::Locked, FIRST),
            EditStep::Wait { pause: FIRST, tell: false }
        );
    }

    #[test]
    fn some_failures_are_for_the_user_to_decide() {
        let mut edit = EditTracker::default();
        edit.keep_both();
        assert!(edit.keeps_both() && edit.needs_upload(true));
        for kind in [ErrorKind::RemoteChanged, ErrorKind::AlreadyExists] {
            assert_eq!(edit.failed(EditFailure::Failed { kind }, FIRST), EditStep::Compare);
        }
        assert!(!edit.keeps_both(), "that was the answer to another question");
        for failure in
            [EditFailure::Failed { kind: ErrorKind::PermissionDenied }, EditFailure::Other]
        {
            assert_eq!(edit.failed(failure, FIRST), EditStep::Refuse);
        }
        for failure in [EditFailure::Stopped, EditFailure::Failed { kind: ErrorKind::Cancelled }] {
            assert_eq!(edit.failed(failure, FIRST), EditStep::Stop);
        }
        assert_eq!(edit.failures(), 0);
    }
}
