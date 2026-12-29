//! Pooled parallel FTP/FTPS workers for fast bulk folder transfers and deletes.

use std::{
    collections::HashSet,
    ops::{Deref, DerefMut},
    sync::{Arc, Mutex as StdMutex},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use starport_text::text_later;
use tokio::sync::{Mutex as AsyncMutex, Notify};

use super::{FtpRemote, STEP, Server};
use crate::{
    BulkRemote, Entry, Error, ErrorKind, Metadata, Onto, Remote, RemotePath, Result,
    error::deadline, session::sanitize_entries,
};

/// Maximum concurrent FTP connections in a bulk pool. Kept below typical 10-port passive ranges
/// (such as containerized vsftpd/ProFTPD setups) while scaling smoothly across multiple cores.
const MAX_CONNS: usize = 8;
/// Small files up to 256 KiB transfer directly in memory, skipping per-file temp/rename round trips
/// and local part-file staging.
const SMALL_FILE_LIMIT: u64 = 256 * 1024;
/// How many healthy idle connections to hand back to the connector when a bulk transfer finishes.
const RECYCLE_LIMIT: usize = 2;
/// Small spacing between concurrent new control-connection dials so bursts do not overflow small
/// `listen()` backlogs on fork-per-connection servers (which causes 1 s TCP SYN retransmissions).
const DIAL_STAGGER: Duration = Duration::from_millis(3);
/// Short waits when retrying an operation whose `EPSV`/`PASV` failed with a server-side passive
/// port bind collision (`vsf_sysutil_bind`) before any transfer command was sent.
const BIND_RETRY_DELAYS: [Duration; 3] =
    [Duration::from_millis(2), Duration::from_millis(5), Duration::from_millis(12)];

struct PoolState {
    idle: Vec<FtpRemote>,
    in_use: usize,
    opening: usize,
    cap: usize,
    refused: bool,
    next_dial: Option<Instant>,
}

enum DialFailure {
    Retry,
    Wait,
    Abort,
}

fn is_passive_bind_error(error: &Error) -> bool {
    error.is_transient() && error.message.contains("vsf_sysutil_bind")
}

pub(super) struct FtpBulk {
    server: Arc<Server>,
    state: StdMutex<PoolState>,
    available: Notify,
    /// Serializes spare-connection probes in `is_crowded`.
    crowd_probe: AsyncMutex<()>,
    /// Directories freshly created via `MKD` by this bulk transfer (free of pre-existing dangling
    /// symlinks, so vsftpd can verify absence via control-only `SIZE+CWD`).
    fresh_dirs: StdMutex<HashSet<Vec<u8>>>,
}

impl FtpBulk {
    pub(super) async fn open(server: Arc<Server>) -> Result<Self> {
        let mut idle = server.take_all_recycled();
        if idle.is_empty() {
            // Establish one connection up front so password/certificate prompts and `FEAT`
            // discovery complete once before workers dial in parallel.
            idle.push(server.open_fresh().await?);
        }
        let cap = MAX_CONNS.max(idle.len());
        Ok(Self {
            server,
            state: StdMutex::new(PoolState {
                idle,
                in_use: 0,
                opening: 0,
                cap,
                refused: false,
                next_dial: None,
            }),
            available: Notify::new(),
            crowd_probe: AsyncMutex::default(),
            fresh_dirs: StdMutex::default(),
        })
    }

    async fn acquire(&self) -> Result<PooledRemote<'_>> {
        loop {
            let notified = self.available.notified();
            tokio::pin!(notified);
            let dial_at = {
                let mut state = self.state.lock().unwrap();
                if let Some(remote) = state.idle.pop() {
                    state.in_use += 1;
                    return Ok(PooledRemote { bulk: self, remote: Some(remote) });
                }
                if state.in_use + state.opening < state.cap {
                    state.opening += 1;
                    let now = Instant::now();
                    let at = match state.next_dial {
                        Some(prev) if prev > now => prev,
                        _ => now,
                    };
                    state.next_dial = Some(at + DIAL_STAGGER);
                    Some(at)
                } else {
                    // Register before unlocking so a concurrent release cannot lose the wake.
                    notified.as_mut().enable();
                    None
                }
            };
            let Some(dial_at) = dial_at else {
                notified.await;
                continue;
            };
            let mut opening = OpeningGuard { bulk: self, active: true };
            if let Some(wait) = dial_at.checked_duration_since(Instant::now()) {
                tokio::time::sleep(wait).await;
                let mut state = self.state.lock().unwrap();
                if let Some(remote) = state.idle.pop() {
                    opening.active = false;
                    state.opening -= 1;
                    state.in_use += 1;
                    return Ok(PooledRemote { bulk: self, remote: Some(remote) });
                }
                if state.in_use + state.opening > state.cap {
                    opening.active = false;
                    state.opening -= 1;
                    self.available.notify_one();
                    continue;
                }
            }
            // Dial fresh rather than taking from `Server::recycled` so we do not steal a spare
            // connection set aside by `is_crowded()` for `Session` browsing or streaming fallbacks.
            match self.server.open_fresh().await {
                Ok(remote) => {
                    let mut state = self.state.lock().unwrap();
                    opening.active = false;
                    state.opening -= 1;
                    state.in_use += 1;
                    return Ok(PooledRemote { bulk: self, remote: Some(remote) });
                }
                Err(error) => {
                    let wait_for_release = self.available.notified();
                    tokio::pin!(wait_for_release);
                    let action = {
                        let mut state = self.state.lock().unwrap();
                        opening.active = false;
                        state.opening -= 1;
                        let live = state.in_use + state.idle.len();
                        if live > 0
                            && matches!(error.kind, ErrorKind::ConnectionLost | ErrorKind::Server)
                        {
                            // The server refused another login while existing ones are working
                            // (e.g. `421`, `530`, or an immediate hangup); cap the pool at the
                            // live count and wait for one to finish.
                            tracing::debug!(%error, live, "capping FTP bulk pool after refusal");
                            state.cap = live.max(1);
                            state.refused = true;
                            self.available.notify_waiters();
                            DialFailure::Retry
                        } else if live > 0 && error.is_transient() {
                            // Transient dial failure (such as a connect timeout) while other
                            // connections are live: keep `cap` intact and wait for a release
                            // instead of shrinking the pool permanently or busy-looping.
                            tracing::debug!(
                                %error,
                                live,
                                "transient FTP bulk dial failure; waiting for a live connection"
                            );
                            if state.idle.is_empty() {
                                wait_for_release.as_mut().enable();
                                DialFailure::Wait
                            } else {
                                DialFailure::Retry
                            }
                        } else {
                            self.available.notify_waiters();
                            DialFailure::Abort
                        }
                    };
                    match action {
                        DialFailure::Retry => continue,
                        DialFailure::Wait => {
                            wait_for_release.await;
                            continue;
                        }
                        DialFailure::Abort => return Err(error),
                    }
                }
            }
        }
    }
}

impl Drop for FtpBulk {
    fn drop(&mut self) {
        let idle = std::mem::take(&mut self.state.get_mut().unwrap().idle);
        for remote in idle.into_iter().take(RECYCLE_LIMIT) {
            self.server.recycle(remote);
        }
    }
}

/// Releases an in-flight `opening` slot if a waiting caller is cancelled while dialing.
struct OpeningGuard<'a> {
    bulk: &'a FtpBulk,
    active: bool,
}

impl Drop for OpeningGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let mut state = self.bulk.state.lock().unwrap();
            state.opening -= 1;
            self.bulk.available.notify_one();
        }
    }
}

struct PooledRemote<'a> {
    bulk: &'a FtpBulk,
    remote: Option<FtpRemote>,
}

impl Deref for PooledRemote<'_> {
    type Target = FtpRemote;

    fn deref(&self) -> &Self::Target {
        self.remote.as_ref().expect("present until settled")
    }
}

impl DerefMut for PooledRemote<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.remote.as_mut().expect("present until settled")
    }
}

impl PooledRemote<'_> {
    fn settle<T>(mut self, result: Result<T>) -> Result<T> {
        let keep = match &result {
            Err(error) if is_passive_bind_error(error) => {
                let mut state = self.bulk.state.lock().unwrap();
                if state.cap > 1 {
                    state.cap -= 1;
                    tracing::debug!(cap = state.cap, "shrinking FTP bulk pool after bind failure");
                }
                false
            }
            Err(error) if error.is_transient() => {
                self.bulk.server.route.suspect();
                false
            }
            _ => true,
        };
        if keep
            && let Some(remote) = self.remote.take()
            && remote.ftp.is_usable()
        {
            let mut state = self.bulk.state.lock().unwrap();
            state.idle.push(remote);
        }
        result
    }
}

impl Drop for PooledRemote<'_> {
    fn drop(&mut self) {
        // Drop any unreturned remote outside the pool lock.
        let _discarded = self.remote.take();
        let mut state = self.bulk.state.lock().unwrap();
        state.in_use -= 1;
        self.bulk.available.notify_one();
    }
}

#[async_trait]
impl BulkRemote for FtpBulk {
    fn concurrency(&self) -> usize {
        MAX_CONNS
    }

    fn small_file_limit(&self) -> u64 {
        SMALL_FILE_LIMIT
    }

    async fn is_crowded(&self) -> bool {
        if self.state.lock().unwrap().refused {
            return true;
        }
        if self.server.has_recycled() {
            return false;
        }
        let _probe = self.crowd_probe.lock().await;
        if self.state.lock().unwrap().refused {
            return true;
        }
        if self.server.has_recycled() {
            return false;
        }
        // If the pool already holds multiple idle connections, hand one back to `Server` so a
        // separate `Session` lease (browsing or streaming fallback) can adopt it immediately.
        {
            let mut state = self.state.lock().unwrap();
            if state.idle.len() > 1
                && let Some(spare) = state.idle.pop()
            {
                drop(state);
                self.server.recycle(spare);
                return false;
            }
        }
        // Otherwise probe once whether the server accepts another connection alongside this pool.
        // On success, recycle that warm connection into `Server` for `Session` to reuse.
        match self.server.open_fresh().await {
            Ok(spare) => {
                self.server.recycle(spare);
                false
            }
            Err(error) => {
                if matches!(error.kind, ErrorKind::ConnectionLost | ErrorKind::Server) {
                    let mut state = self.state.lock().unwrap();
                    let live = state.in_use + state.idle.len();
                    state.cap = live.max(1);
                    state.refused = true;
                    tracing::debug!(%error, live, "FTP bulk pool is crowded");
                }
                true
            }
        }
    }

    async fn list_stream(
        &self,
        dir: &RemotePath,
        on_batch: &mut (dyn FnMut(Vec<Entry>) + Send),
    ) -> Result<()> {
        let mut attempt = 0;
        loop {
            let mut conn = self.acquire().await?;
            let entries = conn.list(dir).await;
            match conn.settle(entries) {
                Ok(mut entries) => {
                    sanitize_entries(&mut entries);
                    if !entries.is_empty() {
                        on_batch(entries);
                    }
                    return Ok(());
                }
                Err(error)
                    if is_passive_bind_error(&error) && attempt < BIND_RETRY_DELAYS.len() =>
                {
                    tokio::time::sleep(BIND_RETRY_DELAYS[attempt]).await;
                    attempt += 1;
                }
                Err(error) => return Err(error),
            }
        }
    }

    async fn stat(&self, path: &RemotePath) -> Result<Metadata> {
        let mut attempt = 0;
        loop {
            let mut conn = self.acquire().await?;
            let result = deadline(STEP, text_later!("looking up a file"), conn.stat(path)).await;
            match conn.settle(result) {
                Err(error)
                    if is_passive_bind_error(&error) && attempt < BIND_RETRY_DELAYS.len() =>
                {
                    tokio::time::sleep(BIND_RETRY_DELAYS[attempt]).await;
                    attempt += 1;
                }
                outcome => return outcome,
            }
        }
    }

    async fn follow(&self, path: &RemotePath) -> Result<Metadata> {
        let mut attempt = 0;
        loop {
            let mut conn = self.acquire().await?;
            let result = deadline(STEP, text_later!("looking up a file"), conn.follow(path)).await;
            match conn.settle(result) {
                Err(error)
                    if is_passive_bind_error(&error) && attempt < BIND_RETRY_DELAYS.len() =>
                {
                    tokio::time::sleep(BIND_RETRY_DELAYS[attempt]).await;
                    attempt += 1;
                }
                outcome => return outcome,
            }
        }
    }

    async fn read_small(&self, path: &RemotePath, expected_size: Option<u64>) -> Result<Vec<u8>> {
        if expected_size.is_some_and(|size| size > SMALL_FILE_LIMIT) {
            return Err(Error::new(
                ErrorKind::TooLarge,
                format!("{path} is larger than {SMALL_FILE_LIMIT} bytes"),
            ));
        }
        let mut attempt = 0;
        loop {
            let mut conn = self.acquire().await?;
            let result = conn.read_small(path, expected_size, SMALL_FILE_LIMIT).await;
            match conn.settle(result) {
                Err(error)
                    if is_passive_bind_error(&error) && attempt < BIND_RETRY_DELAYS.len() =>
                {
                    tokio::time::sleep(BIND_RETRY_DELAYS[attempt]).await;
                    attempt += 1;
                }
                outcome => return outcome,
            }
        }
    }

    async fn make_dir(&self, path: &RemotePath) -> Result<()> {
        let mut conn = self.acquire().await?;
        let key = conn.argument(path);
        let result = deadline(STEP, text_later!("creating a folder"), conn.make_dir(path)).await;
        let outcome = conn.settle(result);
        if outcome.is_ok()
            && let Ok(key) = key
        {
            self.fresh_dirs.lock().unwrap().insert(key);
        }
        outcome
    }

    async fn write_small(&self, path: &RemotePath, data: &[u8], onto: Onto) -> Result<bool> {
        let check_exists = onto != Onto::FreshFolder;
        let mut attempt = 0;
        loop {
            let mut conn = self.acquire().await?;
            if check_exists {
                let fresh_parent = conn
                    .argument(&path.parent())
                    .ok()
                    .is_some_and(|key| self.fresh_dirs.lock().unwrap().contains(&key));
                let exists = deadline(
                    STEP,
                    text_later!("looking up a file"),
                    conn.exists(path, fresh_parent),
                )
                .await;
                match exists {
                    Ok(true) => return conn.settle(Ok(false)),
                    Ok(false) => {}
                    Err(error) => match conn.settle(Err(error)) {
                        Err(error)
                            if is_passive_bind_error(&error)
                                && attempt < BIND_RETRY_DELAYS.len() =>
                        {
                            tokio::time::sleep(BIND_RETRY_DELAYS[attempt]).await;
                            attempt += 1;
                            continue;
                        }
                        outcome => return outcome,
                    },
                }
            }
            let result = conn.write_small_direct(path, data).await.map(|()| true);
            match conn.settle(result) {
                // `vsf_sysutil_bind` occurs during `EPSV`/`PASV` before `STOR` is ever sent, so
                // retrying on a remaining healthy connection is safe and avoids a 500 ms backoff.
                Err(error)
                    if is_passive_bind_error(&error) && attempt < BIND_RETRY_DELAYS.len() =>
                {
                    tokio::time::sleep(BIND_RETRY_DELAYS[attempt]).await;
                    attempt += 1;
                }
                outcome => return outcome,
            }
        }
    }

    async fn remove_file(&self, path: &RemotePath) -> Result<()> {
        let mut conn = self.acquire().await?;
        let result = deadline(STEP, text_later!("deleting a file"), conn.remove_file(path)).await;
        conn.settle(result)
    }

    async fn remove_dir(&self, path: &RemotePath) -> Result<()> {
        let mut conn = self.acquire().await?;
        let result = deadline(STEP, text_later!("deleting a folder"), conn.remove_dir(path)).await;
        conn.settle(result)
    }
}
