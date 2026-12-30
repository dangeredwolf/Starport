//! Copying and deleting several things at once.

use std::sync::Arc;

use async_trait::async_trait;
use starport_client::{
    ConflictAnswer, Item, Progress as TransferProgress, Resolution, State, Work,
};
use starport_core::{EntryKind, ErrorKind, Existing, Totals};

use crate::{Problem, RemotePath, Session, explained, lossy_text};

#[uniffi::remote(Enum)]
pub enum Resolution {
    /// Folders are merged.
    Replace,
    KeepBoth,
    /// Goes on with everything else.
    Skip,
    /// Ends the whole transfer.
    Stop,
}

#[uniffi::remote(Record)]
pub struct ConflictAnswer {
    pub resolution: Resolution,
    /// The same goes for everything else in this transfer that exists.
    pub for_all: bool,
}

/// Implemented by the app. Asked about one thing after another. If a transfer is stopped, then so is
/// the task answering this.
#[uniffi::export(with_foreign)]
#[async_trait]
pub trait ConflictPrompter: Send + Sync {
    async fn resolve(&self, item: u32) -> ConflictAnswer;
}

struct Conflicts(Arc<dyn ConflictPrompter>);

#[async_trait]
impl starport_client::Conflicts for Conflicts {
    async fn resolve(&self, item: usize) -> ConflictAnswer {
        self.0.resolve(item as u32).await
    }
}

#[derive(Debug, Clone, uniffi::Enum)]
pub enum TransferState {
    /// Nothing has happened yet, or it will go on by itself.
    Waiting,
    Running,
    /// `local` is where a download was saved.
    Done {
        local: Option<String>,
        problems: Vec<Problem>,
    },
    /// The user did not want to replace something.
    Skipped,
    Cancelled,
    /// By the system, so this can go on later.
    Interrupted,
    Failed {
        kind: ErrorKind,
        message: String,
    },
}

impl From<State> for TransferState {
    fn from(state: State) -> Self {
        match state {
            State::Waiting => Self::Waiting,
            State::Running => Self::Running,
            State::Done { saved, problems } => Self::Done {
                local: saved.as_deref().map(lossy_text),
                problems: explained(problems.to_vec()),
            },
            State::Skipped => Self::Skipped,
            State::Cancelled => Self::Cancelled,
            State::Interrupted => Self::Interrupted,
            State::Failed(error) => Self::Failed { kind: error.kind, message: error.message },
        }
    }
}

/// How far along something is, in whole numbers.
#[uniffi::remote(Record)]
pub struct TransferProgress {
    pub totals: Totals,
    /// In bytes per second. Missing until there is something to go by.
    pub speed: Option<u64>,
    /// Only if it is worth mentioning.
    pub seconds_left: Option<u64>,
    /// From 0 to 1000. Missing while there is no telling yet.
    pub permille: Option<u32>,
}

/// How several things are coming along together. The speed is in bytes per second.
#[uniffi::export(default(speed = None))]
pub fn overall_progress(all: Vec<Totals>, speed: Option<u64>) -> TransferProgress {
    let speed = speed.map(|speed| speed as f64);
    starport_client::progress(starport_client::overall(&all), speed)
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct TransferSummary {
    /// Everything that did not work out, in sentences.
    pub problems: Vec<String>,
    /// Whether there is nothing to show for it at all.
    pub has_failed: bool,
    pub was_cancelled: bool,
    /// By the system.
    pub was_interrupted: bool,
    pub skipped: u32,
    /// Whether there is nothing left to do about it, so that nobody misses it in a list.
    pub is_settled: bool,
    pub can_retry: bool,
    /// Whether it is safe to pick this up again without asking. Never repeats what the user stopped,
    /// or anything that destroys something.
    pub can_resume: bool,
    /// What the server did not permit, once everything is over.
    pub denied: Vec<u32>,
    /// Whether that is all that went wrong.
    pub was_only_denied: bool,
    pub saved_files: Vec<String>,
}

/// Things copied or deleted by one action of the user, such as dropping five files. They are referred
/// to by number, starting from 0.
#[derive(uniffi::Object)]
pub struct TransferGroup(pub(crate) Arc<starport_client::Transfer>);

impl From<Arc<starport_client::Transfer>> for TransferGroup {
    fn from(transfer: Arc<starport_client::Transfer>) -> Self {
        Self(transfer)
    }
}

impl TransferGroup {
    fn add(&self, name: String, is_folder: bool, work: Work) -> u32 {
        self.0.add(name, is_folder, work).index() as u32
    }

    fn item(&self, item: u32) -> Option<Arc<Item>> {
        self.0.item(item as usize)
    }
}

/// Everything starts as soon as it is added, which is to be done by one thread. For what is in a
/// [`TransferQueue`](crate::TransferQueue), see there.
#[uniffi::export]
impl TransferGroup {
    #[uniffi::constructor]
    pub fn new(session: &Session, conflicts: Arc<dyn ConflictPrompter>) -> Self {
        let conflicts = Arc::new(Conflicts(conflicts));
        Self(starport_client::Transfer::new(session.client(), conflicts, |_, _| {}))
    }

    /// Into `folder` on the server.
    pub fn add_upload(
        &self,
        name: String,
        is_folder: bool,
        local: String,
        folder: RemotePath,
        existing: Existing,
    ) -> u32 {
        let work = Work::Upload { local: local.into(), folder: folder.into(), existing };
        self.add(name, is_folder, work)
    }

    /// To `local`, or next to it.
    pub fn add_download(
        &self,
        name: String,
        remote: RemotePath,
        kind: EntryKind,
        local: String,
        existing: Existing,
    ) -> u32 {
        let is_folder = kind == EntryKind::Directory;
        let work = Work::Download { remote: remote.into(), kind, local: local.into(), existing };
        self.add(name, is_folder, work)
    }

    /// From another server, which `from` is about, into `folder` on this one. Moving also deletes the
    /// original, once everything has arrived.
    #[allow(clippy::too_many_arguments)]
    pub fn add_copy(
        &self,
        name: String,
        from: &Session,
        path: RemotePath,
        kind: EntryKind,
        folder: RemotePath,
        existing: Existing,
        is_move: bool,
    ) -> u32 {
        let is_folder = kind == EntryKind::Directory;
        let (from, path, folder) = (from.client().into(), path.into(), folder.into());
        self.add(name, is_folder, Work::Copy { from, path, kind, folder, existing, is_move })
    }

    pub fn add_delete(&self, name: String, path: RemotePath, kind: EntryKind) -> u32 {
        let is_folder = kind == EntryKind::Directory;
        self.add(name, is_folder, Work::Delete { path: path.into(), kind })
    }

    /// Goes on with something of another group that has ended, over the connection of this one. What was
    /// done or answered there stays that way.
    pub fn take_over(&self, other: &TransferGroup, item: u32) -> Option<u32> {
        Some(self.0.take_over(&*other.item(item)?).index() as u32)
    }

    /// Waits for one of them to be over, one way or another.
    pub async fn end(&self, item: u32) -> TransferState {
        match self.item(item) {
            Some(item) => item.ended().await.into(),
            None => TransferState::Cancelled,
        }
    }

    /// To be called several times per second while this is active, which is what the speed goes by.
    pub fn progress(&self) -> TransferProgress {
        self.0.progress()
    }

    pub fn summary(&self) -> TransferSummary {
        TransferSummary {
            problems: self.0.problems(),
            has_failed: self.0.has_failed(),
            was_cancelled: self.0.was_cancelled(),
            was_interrupted: self.0.was_interrupted(),
            skipped: self.0.skipped() as u32,
            is_settled: self.0.is_settled(),
            can_retry: self.0.can_retry(),
            can_resume: self.0.can_resume(),
            denied: self.0.denied().into_iter().map(|item| item as u32).collect(),
            was_only_denied: self.0.was_only_denied(),
            saved_files: self.0.saved_files().iter().map(|path| lossy_text(path)).collect(),
        }
    }

    pub fn cancel(&self) {
        self.0.cancel();
    }

    /// Stops because the system wants it to. It can go on later.
    pub fn suspend(&self) {
        self.0.suspend();
    }

    /// Picks up where it ended, and returns what is running again. If nobody has asked for it, this
    /// only does what is safe.
    pub fn retry(&self, is_automatic: bool) -> Vec<u32> {
        self.0.retry(is_automatic).into_iter().map(|item| item as u32).collect()
    }
}

#[cfg(all(test, unix))]
#[path = "../../starport-core/tests/common/mod.rs"]
pub(crate) mod common;

#[cfg(test)]
pub(crate) mod tests {
    use starport_client::SecretPurpose;
    use starport_core::{TrustDecision, TrustQuestion};

    use super::*;
    use crate::{Prompter, Scheme, SecretAnswer, SecretRequest, ServerAddress, SshSetup};

    /// Nothing here gets as far as asking.
    pub(crate) struct Nobody;

    #[async_trait]
    impl Prompter for Nobody {
        async fn confirm_presence(&self) -> starport_client::Presence {
            starport_client::Presence::Declined
        }
        async fn saved_secret(&self, _: SecretPurpose) -> Option<String> {
            None
        }
        async fn save_secret(&self, _: SecretPurpose, _: String) {}
        async fn secret(&self, _: SecretRequest, _: Option<String>) -> Option<SecretAnswer> {
            None
        }
        async fn is_trusted(&self, _: TrustQuestion) -> bool {
            false
        }
        async fn trust(&self, _: TrustQuestion, _: Option<String>) -> TrustDecision {
            TrustDecision::Reject
        }
        async fn connected(&self) {}
    }

    #[async_trait]
    impl ConflictPrompter for Nobody {
        async fn resolve(&self, _: u32) -> ConflictAnswer {
            ConflictAnswer { resolution: Resolution::Stop, for_all: false }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn standalone_jobs_report_paths_and_keep_progress_on_retry() {
        use std::fs;

        let server = common::Sshd::start("").await;
        server.introduce(server.port);
        let config = server.target(server.port, "").config_file.unwrap();
        let ssh = SshSetup::System { config_file: Some(lossy_text(&config)) };
        let address = crate::parse_address("sftp://test".into()).unwrap();
        let session = Session::new(address, vec![], ssh, Arc::new(Nobody)).unwrap();
        let cancellation = crate::Cancellation::new();
        let folder = RemotePath { bytes: lossy_text(&server.files()).into_bytes() };
        let source = server.root().join("site");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("page"), "abc").unwrap();

        let upload = session.upload(lossy_text(&source), folder.clone(), Existing::Fail);
        let remote = folder.child(b"site".to_vec());
        let local = server.root().join("saved");
        let download = session.download(
            remote.clone(),
            EntryKind::Directory,
            lossy_text(&local),
            Existing::Fail,
        );
        // A fresh job would fail on the second pass because both destinations exist.
        for _ in 0..2 {
            let sent = upload.run(&cancellation).await.unwrap();
            assert!(sent.problems.is_empty() && sent.local.is_none());
            assert_eq!(sent.remote.unwrap().bytes, remote.bytes);
            let received = download.run(&cancellation).await.unwrap();
            assert!(received.problems.is_empty() && received.remote.is_none());
            assert_eq!(received.local.unwrap(), lossy_text(&local));
            for job in [&upload, &download] {
                let totals = job.totals();
                assert_eq!((totals.files_done, totals.bytes_done), (1, 3));
            }
        }
        let delete = session.delete_entry(remote, EntryKind::Directory);
        assert!(delete.run(&cancellation).await.unwrap().problems.is_empty());
        assert_eq!(delete.totals().files_done, 1);
        assert!(!server.files().join("site").exists());
        assert_eq!(fs::read(local.join("page")).unwrap(), b"abc");
    }

    fn group() -> TransferGroup {
        let address = ServerAddress {
            scheme: Scheme::FtpUnencrypted,
            host: "127.0.0.1".into(),
            port: None,
            user: String::new(),
            region: None,
            folder: String::new(),
            ssh_key: None,
            jumps: vec![],
        };
        let ssh = SshSetup::System { config_file: None };
        let session = Session::new(address, vec![], ssh, Arc::new(Nobody)).unwrap();
        TransferGroup::new(&session, Arc::new(Nobody))
    }

    /// Fails before it needs a server.
    fn add_missing(group: &TransferGroup, name: &str) -> u32 {
        let folder = RemotePath { bytes: b"/".to_vec() };
        group.add_upload(name.into(), false, String::new(), folder, Existing::Fail)
    }

    #[test]
    fn concurrent_adds_return_their_own_number() {
        let group = group();
        std::thread::scope(|scope| {
            for worker in 0..4 {
                let group = &group;
                scope.spawn(move || {
                    for n in 0..50 {
                        let name = format!("{worker}-{n}");
                        let number = add_missing(group, &name);
                        assert_eq!(group.item(number).unwrap().name, name);
                    }
                });
            }
        });
        for number in 0..200 {
            assert!(matches!(
                starport_client::wait(group.end(number)),
                TransferState::Failed { .. }
            ));
        }
    }

    #[test]
    fn numbers_follow_the_order_of_adding() {
        let (first, second) = (group(), group());
        for (number, name) in ["a", "b", "c"].into_iter().enumerate() {
            assert_eq!(add_missing(&first, name), number as u32);
        }
        assert_eq!(add_missing(&second, "d"), 0);
        for item in 0..3 {
            let state = starport_client::wait(first.end(item));
            assert!(matches!(state, TransferState::Failed { .. }));
        }

        // Numbers are those of the group that takes over, whatever they were before.
        assert_eq!(second.take_over(&first, 2), Some(1));
        assert_eq!(second.take_over(&first, 0), Some(2));
        assert_eq!(second.take_over(&first, 3), None);
        assert_eq!(add_missing(&second, "e"), 3);
        let names: Vec<_> = (0..4).map(|item| second.item(item).unwrap().name.clone()).collect();
        assert_eq!(names, ["d", "c", "a", "e"]);
    }
}
