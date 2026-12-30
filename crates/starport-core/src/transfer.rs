//! Uploads and downloads that survive bad networks and never leave a half-written file under the
//! real name, wherever the server makes that possible.

mod copy;
mod download;
mod hash;
mod source;
mod upload;

use std::{
    future::Future,
    pin::Pin,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use starport_text::{localize, text, text_later};
use tokio::{
    sync::{mpsc, watch},
    time::Instant,
};

use crate::{
    Error, ErrorKind, Fingerprint, Metadata, Remote, RemotePath, Result, Session, error::deadline,
};

use copy::PrivateFolder;
pub(crate) use copy::copy;
pub use download::download;
pub(crate) use download::{
    PartFile, commit_download, download_known, download_over, download_to, remove_part,
    save_new_synced_file, save_small_file, stage_download,
};
pub use hash::{FileHash, hash_file};
pub(crate) use source::{SourceCheck, digest};
pub use upload::upload;
pub(crate) use upload::{discard_upload, upload_known, upload_version};

const STEP: Duration = Duration::from_secs(30);
/// No bytes moved for this long means the connection is dead, however slow the link.
const STALL: Duration = Duration::from_secs(30);
/// Closing an upload waits for everything still in flight, which on a slow link takes a while.
const FINISH: Duration = Duration::from_secs(180);
const CHUNK: usize = 512 * 1024;
/// Number of reusable buffers in flight between the network and disk halves of a transfer.
const PIPELINE_BUFFERS: usize = 4;
/// On slow links, flush partial download buffers to disk at least this often so progress stays
/// smooth and resume checkpoints advance.
const FLUSH_INTERVAL: Duration = Duration::from_millis(250);
/// How often to write down how far a file is, for the next time that the app is started. It takes the
/// disk some time to say that it has everything.
pub(crate) const CHECKPOINT: Duration = Duration::from_secs(4);
/// Failures in a row without a single byte of progress before giving up.
const PATIENCE: u32 = 5;
/// Routes and DNS may take a while to settle after switching networks. Fast failures should
/// not exhaust all our retries in the first few seconds.
const RECOVERY: Duration = Duration::from_secs(60);
/// A path notification need not affect this connection. Keep it while bytes are moving.
const NETWORK_STALL: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub transferred: u64,
    pub total: Option<u64>,
}

/// What an upload may replace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expect {
    Anything,
    /// Only create, never replace.
    Absent,
    /// Only this version. This is what makes editing safe: if somebody else saved the file in the
    /// meantime, the upload fails with `RemoteChanged` and their work is untouched. Except when the
    /// server has the very same content already, perhaps from an upload of which we never heard
    /// that it succeeded. Then there is nothing to do.
    Unchanged(Fingerprint),
}

impl Expect {
    /// Fails if `found` at `path` is something else.
    pub(crate) fn check(self, path: &RemotePath, found: Option<&Metadata>) -> Result<()> {
        match (self, found) {
            (Self::Absent, Some(_)) => {
                Err(Error::new(ErrorKind::AlreadyExists, text!("{path} already exists")))
            }
            (Self::Unchanged(expected), found)
                if found.map(Metadata::fingerprint) != Some(expected) =>
            {
                Err(Error::new(
                    ErrorKind::RemoteChanged,
                    match found {
                        Some(_) => text!("{path} was changed on the server in the meantime"),
                        None => text!("{path} was deleted on the server in the meantime"),
                    },
                ))
            }
            _ => Ok(()),
        }
    }
}

/// Counts failures, forgiving them whenever there was progress in between.
pub(crate) struct Patience {
    network: watch::Receiver<Option<Instant>>,
    failures: u32,
    furthest: u64,
    interrupted: Option<Instant>,
}

impl Patience {
    pub(crate) fn new(session: &Session) -> Self {
        Self { network: session.network_changes(), failures: 0, furthest: 0, interrupted: None }
    }

    /// Waits before the next try, or returns the error if there should not be one.
    pub(crate) async fn after(&mut self, error: Error, position: u64) -> Result<()> {
        if !error.is_transient() {
            return Err(error);
        }
        if position > self.furthest {
            self.furthest = position;
            self.failures = 0;
            self.interrupted = None;
        }
        let since = self.interrupted.get_or_insert_with(Instant::now);
        let changed = self.network.borrow().is_some_and(|last| last.elapsed() < RECOVERY);
        // Callers without a path monitor can also lose their route mid-transfer.
        let lost_route = self.furthest > 0 && error.kind == ErrorKind::Unreachable;
        let recovering = (changed || lost_route) && since.elapsed() < RECOVERY;
        self.failures += 1;
        if self.failures >= PATIENCE && !recovering {
            return Err(error.context(text!("gave up after several attempts")));
        }
        tracing::debug!(%error, position, "transfer interrupted, will resume");
        tokio::select! {
            () = tokio::time::sleep(Duration::from_millis(250 << self.failures.min(5))) => {}
            _ = self.network.changed() => {}
        }
        Ok(())
    }
}

/// Directory traversal runs alongside the file transfers. Giving up on a listing or a parent
/// folder too soon would cancel all the copies in progress.
pub(crate) async fn retry<T, F: Future<Output = Result<T>>>(
    session: &Session,
    operation: impl Fn() -> F,
) -> Result<T> {
    let mut patience = Patience::new(session);
    loop {
        match operation().await {
            Ok(value) => return Ok(value),
            Err(error) => {
                session.note(&error);
                patience.after(error, 0).await?;
            }
        }
    }
}

/// Watch the entire data phase, including waiting for outstanding writes to be acknowledged.
/// The final rename is separate: interrupting it could leave a replacement half done.
#[derive(Default)]
struct Activity {
    moved: AtomicBool,
}

impl Activity {
    async fn run<T>(
        &self,
        mut network: watch::Receiver<Option<Instant>>,
        operation: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let stalled = async {
            loop {
                let _ = network.changed().await;
                // A connection that kept working for a full stall interval can go back to
                // its usual deadlines, including the longer wait for the final reply.
                let until = Instant::now() + STALL;
                while Instant::now() < until {
                    self.moved.store(false, Ordering::Relaxed);
                    tokio::time::sleep(NETWORK_STALL).await;
                    if !self.moved.load(Ordering::Relaxed) {
                        return;
                    }
                }
            }
        };
        tokio::select! {
            biased;
            result = operation => result,
            () = stalled => Err(Error::lost(text!("the connection stopped responding after a network change"))),
        }
    }
}

/// Describes the file that `path` leads to.
async fn look_up(remote: &mut dyn Remote, path: &RemotePath) -> Result<Metadata> {
    deadline(STEP, text_later!("looking up the file"), remote.follow(path)).await
}

/// Enforces [`STALL`] across a tight I/O loop without arming a fresh timer on every small read or
/// write.
struct StallTimer<'a> {
    activity: &'a Activity,
    sleep: Pin<Box<tokio::time::Sleep>>,
    armed_at: Instant,
}

impl<'a> StallTimer<'a> {
    fn new(activity: &'a Activity) -> Self {
        let now = Instant::now();
        Self { activity, sleep: Box::pin(tokio::time::sleep_until(now + STALL)), armed_at: now }
    }

    fn poke(&mut self) {
        // Even a small write counts. On slow links it may take several seconds to fill
        // a buffer and report progress to the caller.
        self.activity.moved.store(true, Ordering::Relaxed);
        let now = Instant::now();
        if now.duration_since(self.armed_at) >= Duration::from_secs(1) {
            self.sleep.as_mut().reset(now + STALL);
            self.armed_at = now;
        }
    }

    async fn run<T>(&mut self, step: &str, future: impl Future<Output = Result<T>>) -> Result<T> {
        tokio::select! {
            biased;
            result = future => {
                self.poke();
                result
            }
            () = &mut self.sleep => Err(Error::new(
                ErrorKind::TimedOut,
                text!("the server didn't respond within {seconds}s while {step}", seconds = STALL.as_secs(), step = localize(step)),
            )),
        }
    }
}

fn buffer_pool(size: usize, count: usize) -> (mpsc::Sender<Vec<u8>>, mpsc::Receiver<Vec<u8>>) {
    let (tx, rx) = mpsc::channel(count);
    for _ in 0..count {
        let _ = tx.try_send(vec![0; size]);
    }
    (tx, rx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_working_connection_keeps_going_after_a_network_change() {
        let (network, changes) = watch::channel(None);
        let activity = Activity::default();
        let transfer = async {
            let mut timer = StallTimer::new(&activity);
            let start = Instant::now();
            network.send_replace(Some(start));
            while start.elapsed() < STALL + NETWORK_STALL {
                timer
                    .run("uploading", async {
                        tokio::time::sleep(NETWORK_STALL / 2).await;
                        Ok(())
                    })
                    .await?;
            }
            // A slow final acknowledgement should now have the usual deadline.
            tokio::time::sleep(NETWORK_STALL * 2).await;
            Ok(())
        };
        activity.run(changes, transfer).await.unwrap();
    }
}
