//! SFTP over SSH.
//!
//! A session normally shares two SSH connections, one for browsing and one for file data.
//! Extra connections from a bounded pool can speed up large transfers and keep edits responsive.
//!
//! The second connection logs in with what the first one learned. On servers where that would
//! mean another one-time code, everything shares a single connection.

pub(crate) mod auth;
mod bulk;
pub(crate) mod config;
pub(crate) mod connection;
pub(crate) mod gateway;
mod hash;
mod keys;
mod known_hosts;
mod outbox;
pub(crate) mod proxy;
mod sudo;

pub use sudo::SudoRequest;

use std::{
    collections::{BTreeMap, VecDeque},
    future::Future,
    io,
    pin::Pin,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use futures_util::{
    StreamExt,
    future::{join_all, try_join_all},
    stream::{FuturesOrdered, FuturesUnordered},
};
use russh::{client, keys::PublicKey};
use russh_sftp::{
    client::{
        Config as SftpConfig, RawSftpSession,
        error::Error as SftpError,
        rawsession::{Limits as SftpLimits, PendingWrite},
    },
    extensions,
    protocol::{FileAttributes, FileType, OpenFlags, SftpHandle, SftpString, StatusCode, Version},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::{Mutex, OwnedSemaphorePermit, Semaphore, mpsc, watch},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

pub use config::{OwnFiles, SshTarget};
pub use keys::{HeldKey, KeyInfo, KeyKind, KeyRing, PublicInfo, describe_key, generate_key};

use crate::{
    BulkRemote, Capabilities, Connector, Entry, EntryKind, Error, ErrorKind, HashAlgorithm,
    Interaction, Metadata, Purpose, Remote, RemotePath, RemoteReader, RemoteWriter, Result, Secret,
    Space,
    error::deadline,
    remote::{only_changes_case, replace_with_backup},
    route::Way,
};
use auth::Remembered;
use config::Settings;
use connection::{Connection, log_in, log_in_silently};
use starport_text::{text, text_later};

const CONNECT: Duration = Duration::from_secs(15);
const PING: Duration = Duration::from_secs(5);
/// russh sends no keepalives unless told to. Without them a connection that died during sleep
/// looks alive forever.
const KEEPALIVE: Duration = Duration::from_secs(10);
/// 2 MiB in flight per SFTP write lane, matching OpenSSH's `CHAN_SES_WINDOW_DEFAULT`.
const WRITE_WINDOW_BYTES: usize = 2 * 1024 * 1024;
/// 16 × 128 KiB keeps 2 MiB in flight on Unix servers while cutting per-packet SFTP overhead 4×.
const WRITE_SIZE: u32 = 128 * 1024;
/// Win32-OpenSSH pipes `sshd-session.exe` to `sftp-server.exe` over 32 KiB channel packets; 32 KiB
/// page-aligned writes avoid pipe stalls while 64 in-flight requests still fill the 2 MiB window.
const WIN_OPENSSH_WRITE_SIZE: usize = 32 * 1024;
/// Enough concurrent read requests to fill a high-BDP link even when the server returns smaller
/// chunks (e.g. 64 KiB) while keeping low-latency pipelines saturated.
const READS_IN_FLIGHT: usize = 96;
/// russh only sends WINDOW_ADJUST once half the window is consumed, so 32 MiB keeps at least
/// 16 MiB open for the server (~160 MB/s at 100 ms RTT).
const SSH_WINDOW_SIZE: u32 = 32 * 1024 * 1024;
/// Largest SSH channel packet size russh accepts without warning (65535 max, 4-byte aligned).
const SSH_MAX_PACKET_SIZE: u32 = 65532;
/// Bounded channel capacity between russh's session loop and ChannelRx; sized to hold a full
/// window of 32 KiB packets without stalling the session loop.
const SSH_CHANNEL_BUFFER: usize = 1024;
/// Coalesces russh's 4-byte length + body reads into large socket reads.
const TCP_READ_BUFFER: usize = 256 * 1024;
/// OpenSSH limits each SSH channel's receive window to 2 MiB (`CHAN_SES_WINDOW_DEFAULT`), which
/// caps single-channel uploads to ~2 MiB / RTT (~15 MB/s at 100 ms). For larger files on POSIX
/// SFTP servers, striping non-overlapping writes across multiple SFTP channels on the same SSH
/// connection multiplies the effective upload window without opening extra TCP connections.
const STRIPE_MIN_SIZE: u64 = 4 * 1024 * 1024;
/// Extra SFTP channels per SSH connection reserved for striped uploads, leaving room within
/// OpenSSH's default `MaxSessions 10` for concurrent transfers and edits.
const STRIPE_LANES: usize = 6;
const LANE_WRITE_SIZE: usize = 128 * 1024;
/// Write packet overhead excluding handle: len(4) + type(1) + id(4) + handle_len(4) + offset(8)
/// + data_len(4).
pub(super) const SFTP_WRITE_OVERHEAD: usize = 25;
/// Read reply overhead: len(4) + type(1) + id(4) + data_len(4).
pub(super) const SFTP_READ_OVERHEAD: usize = 13;
/// On high-latency links, a single TCP connection is capped by OS default 4 MiB socket buffers
/// (~220–320 Mbps at 80–100 ms RTT). For large files over high-RTT links, striping across a few
/// extra SSH connections multiplies the aggregate TCP window and server crypto cores.
const MULTI_CONN_MIN_SIZE: u64 = 16 * 1024 * 1024;
/// Win32-OpenSSH spawns an external `sftp-server.exe` over Windows pipes, capping single-connection
/// throughput even on loopback/LAN. Stripe large files across helper connections deterministically.
const MULTI_CONN_WINDOWS_LOCAL_MIN_SIZE: u64 = 32 * 1024 * 1024;
const MULTI_CONN_MIN_RTT: Duration = Duration::from_millis(20);
pub(crate) const MULTI_CONN_HELPERS: usize = 3;
/// Write channels per SSH connection when striping across multiple TCP connections.
const MULTI_CONN_WRITE_LANES_PER_CONN: usize = 3;
/// Target in-flight bytes per download worker and total bounded lookahead across all workers.
const STRIPE_READ_INFLIGHT_BYTES: usize = 8 * 1024 * 1024;
const STRIPE_READ_LOOKAHEAD_BYTES: usize = 48 * 1024 * 1024;
const STRIPE_UNKNOWN: u8 = 0;
const STRIPE_UNSUPPORTED: u8 = 1;
const STRIPE_SUPPORTED: u8 = 2;
/// Seconds to wait for the answer to a simple question.
pub(super) const METADATA_REPLY: u64 = 15;
/// Seconds to wait for a block of data. On a slow link this covers everything queued before it;
/// stalled connections are still caught sooner by the transfer loop's stall deadline.
pub(super) const DATA_REPLY: u64 = 180;
/// Reconnects within one attempt to log in. Each costs the server a failed login, and fail2ban, or
/// OpenSSH's own `PerSourcePenalties`, count those.
const LOGIN_CONNECTIONS: usize = 3;

pub struct SftpConnector {
    core: Arc<ConnectorCore>,
}

pub(super) struct ConnectorCore {
    target: SshTarget,
    interaction: Arc<dyn Interaction>,
    state: Mutex<State>,
    sudo_sessions: CancellationToken,
    /// Cancelled on disconnect or drop to abort any in-flight background transfer preconnect.
    stop: CancellationToken,
    /// How the server is reached, once that is known. Also among the settings, but those may be in use.
    way: StdMutex<Way>,
    /// Whether to log in for transfers as soon as browsing works, before any is asked for.
    preconnects: bool,
    /// Counts reasons to doubt that existing connections still work.
    pub(super) suspicions: AtomicU64,
    /// Caps extra SSH connections across striped transfers, bulk operations and edits.
    helper_permits: Arc<Semaphore>,
    /// Cached SFTP server limits and extension support learned from the first SFTP channel.
    /// Published as soon as `SSH_FXP_VERSION` arrives and updated once `limits@openssh.com`
    /// replies asynchronously.
    pub(super) features: watch::Sender<Option<ServerFeatures>>,
    /// Ensures `limits@openssh.com` is queried at most once per connector.
    pub(super) limits_requested: AtomicBool,
}

#[derive(Clone, Copy, Default)]
pub(super) struct ServerFeatures {
    pub(super) limits: Option<SftpLimits>,
    pub(super) posix_rename: bool,
    pub(super) hardlink: bool,
    pub(super) statvfs: bool,
    /// Verified single-threaded FIFO OpenSSH `sftp-server`, where pipelining `WRITE + FSTAT +
    /// CLOSE` or `MKDIR + OPEN` on the same channel executes strictly in arrival order.
    pub(super) fifo_pipeline: bool,
    pub(super) max_packet_len: u32,
}

impl ServerFeatures {
    pub(super) fn default_for(max_packet_len: u32) -> Self {
        Self { max_packet_len: max_packet_len.max(1), ..Self::default() }
    }

    pub(super) fn from_version(
        version: &Version,
        limits: Option<SftpLimits>,
        is_openssh: bool,
        max_packet_len: u32,
    ) -> Self {
        let has = |name, ver| version.extensions.get(name).is_some_and(|v| v == ver);
        let packet_len = limits
            .and_then(|l| l.packet_len)
            .map_or(max_packet_len, |n| (n as u32).min(max_packet_len));
        let posix_rename = has(extensions::POSIX_RENAME, "1");
        let hardlink = has(extensions::HARDLINK, "1");
        let fsync = has(extensions::FSYNC, "1");
        Self {
            limits,
            posix_rename,
            hardlink,
            statvfs: has(extensions::STATVFS, "2"),
            fifo_pipeline: is_openssh && posix_rename && hardlink && fsync,
            max_packet_len: packet_len.max(1),
        }
    }

    pub(super) fn with_limits(mut self, limits: SftpLimits, default_packet_len: u32) -> Self {
        let packet_len =
            limits.packet_len.map_or(default_packet_len, |n| (n as u32).min(default_packet_len));
        self.limits = Some(limits);
        self.max_packet_len = packet_len.max(1);
        self
    }

    pub(super) fn max_read_len(&self) -> u32 {
        let packet_cap = (self.max_packet_len as usize).saturating_sub(SFTP_READ_OVERHEAD) as u64;
        self.limits.and_then(|l| l.read_len).map_or(packet_cap, |n| n.min(packet_cap)).max(1) as u32
    }

    pub(super) fn max_write_len(&self, handle_len: usize, preferred: usize) -> usize {
        let overhead = SFTP_WRITE_OVERHEAD + handle_len;
        let packet_cap = (self.max_packet_len as usize).saturating_sub(overhead);
        let server_cap = self
            .limits
            .and_then(|l| l.write_len)
            .map_or(usize::MAX, |n| n.min(usize::MAX as u64) as usize);
        preferred.min(packet_cap).min(server_cap).max(1)
    }
}

/// Polls `fut` once with a no-op waker so an SFTP request is synchronously queued onto
/// `RawSftpSession`'s FIFO write channel in exact call order.
pub(super) fn poll_once<F: Future + Unpin>(fut: &mut F) -> Option<F::Output> {
    let mut noop = Context::from_waker(Waker::noop());
    match Pin::new(fut).poll(&mut noop) {
        Poll::Ready(out) => Some(out),
        Poll::Pending => None,
    }
}

/// Closes the underlying SFTP session and cancels any still-running background init/limits task
/// when the last `SftpChannel` / `BulkChannel` owner drops.
pub(super) struct SessionGuard {
    raw: Arc<RawSftpSession>,
    tasks: StdMutex<Vec<tokio::task::AbortHandle>>,
}

impl SessionGuard {
    pub(super) fn new(raw: Arc<RawSftpSession>) -> Arc<Self> {
        Arc::new(Self { raw, tasks: StdMutex::new(Vec::new()) })
    }

    pub(super) fn track(&self, handle: tokio::task::AbortHandle) {
        self.tasks.lock().unwrap().push(handle);
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        for task in self.tasks.lock().unwrap().drain(..) {
            task.abort();
        }
        let _ = self.raw.close_session();
    }
}

/// A directory handle pre-opened in parallel with `SSH_FXP_STAT` when preparing a download.
pub(super) struct PreopenedDir {
    pub(super) path: RemotePath,
    pub(super) handle: SftpHandle,
}

pub(super) struct SftpChannel {
    pub(super) raw: Arc<RawSftpSession>,
    pub(super) guard: Arc<SessionGuard>,
    pub(super) connection: Arc<Connection>,
    pub(super) features: watch::Receiver<Option<ServerFeatures>>,
    pub(super) init: watch::Receiver<Option<Result<()>>>,
    pub(super) preopened_dir: StdMutex<Option<PreopenedDir>>,
    closed: AtomicBool,
}

impl SftpChannel {
    pub(super) fn from_parts(
        raw: Arc<RawSftpSession>,
        guard: Arc<SessionGuard>,
        connection: Arc<Connection>,
        features: watch::Receiver<Option<ServerFeatures>>,
        init: watch::Receiver<Option<Result<()>>>,
        preopened_dir: Option<PreopenedDir>,
    ) -> Self {
        Self {
            raw,
            guard,
            connection,
            features,
            init,
            preopened_dir: StdMutex::new(preopened_dir),
            closed: AtomicBool::new(false),
        }
    }

    pub(super) fn clone_shared(&self) -> Self {
        Self::from_parts(
            self.raw.clone(),
            self.guard.clone(),
            self.connection.clone(),
            self.features.clone(),
            self.init.clone(),
            None,
        )
    }

    pub(super) fn features(&self) -> ServerFeatures {
        self.features
            .borrow()
            .unwrap_or_else(|| ServerFeatures::default_for(SftpConfig::default().max_packet_len))
    }

    pub(super) fn take_preopened_dir(&self, path: &RemotePath) -> Option<SftpHandle> {
        let mut slot = self.preopened_dir.lock().unwrap();
        if slot.as_ref().is_some_and(|dir| &dir.path == path) {
            return slot.take().map(|dir| dir.handle);
        }
        None
    }

    pub(super) fn store_preopened_dir(&self, path: RemotePath, handle: SftpHandle) {
        let prev = self.preopened_dir.lock().unwrap().replace(PreopenedDir { path, handle });
        if let Some(old) = prev {
            let _ = close_handle_nowait(&self.raw, old.handle);
        }
    }

    pub(super) fn clear_preopened_dir(&self) {
        if let Some(old) = self.preopened_dir.lock().unwrap().take() {
            let _ = close_handle_nowait(&self.raw, old.handle);
        }
    }

    pub(super) async fn resolve_error(&self, path: &RemotePath, error: SftpError) -> Error {
        if matches!(error, SftpError::IO(_) | SftpError::UnexpectedBehavior(_) | SftpError::Timeout)
            && self.init.borrow().is_none()
            && let Err(init_err) = self.ensure_init().await
        {
            self.mark_closed();
            return init_err;
        }
        if let Some(init_err) = self.init_error() {
            self.mark_closed();
            return init_err;
        }
        let translated = translate(&self.connection, path, error);
        if translated.is_transient() {
            self.mark_closed();
        }
        translated
    }

    pub(super) fn init_error(&self) -> Option<Error> {
        let borrow = self.init.borrow();
        match borrow.as_ref() {
            Some(Err(err)) => Some(err.clone()),
            _ => None,
        }
    }

    pub(super) async fn ensure_init(&self) -> Result<()> {
        if let Some(res) = self.init.borrow().as_ref() {
            return res.clone();
        }
        let mut rx = self.init.clone();
        let _ = rx.wait_for(Option::is_some).await;
        match rx.borrow().as_ref() {
            Some(res) => res.clone(),
            None => Err(Error::lost(text!("couldn't start SFTP"))),
        }
    }

    pub(super) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
            || self.connection.is_closed()
            || self.init_error().is_some()
    }

    pub(super) fn mark_closed(&self) {
        self.closed.store(true, Ordering::Relaxed);
    }

    pub(super) async fn open(
        connection: Arc<Connection>,
        core: &Arc<ConnectorCore>,
    ) -> Result<Self> {
        let stream = open_sftp_stream(&connection).await?;
        if connection.is_openssh {
            return Ok(Self::init_pipelined(stream, connection, core));
        }
        Self::init_stream(stream, connection, Some(core)).await
    }

    /// Starts `SSH_FXP_INIT` (and `limits@openssh.com` once per connector) synchronously on the
    /// channel's FIFO queue and returns immediately so the caller's first SFTP request pipelines
    /// directly behind `SSH_FXP_INIT` in the same round trip.
    pub(super) fn init_pipelined<S>(
        stream: S,
        connection: Arc<Connection>,
        core: &Arc<ConnectorCore>,
    ) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let config = SftpConfig { request_timeout_secs: METADATA_REPLY, ..Default::default() };
        let max_packet_len = config.max_packet_len;
        let mut raw = RawSftpSession::new_with_config(stream, config);
        if let Some(limits) = core.features.borrow().and_then(|f| f.limits) {
            raw.set_limits(limits);
        }
        let raw = Arc::new(raw);
        let guard = SessionGuard::new(raw.clone());

        let raw_init = raw.clone();
        let mut init_fut = Box::pin(async move { raw_init.init().await });
        let init_first = poll_once(&mut init_fut);

        // Queue `limits@openssh.com` right after `SSH_FXP_INIT` once per connector so we learn
        // read/write/handle limits in the exact same RTT as `SSH_FXP_VERSION` and the first op.
        let limits_fut = if !core.limits_requested.swap(true, Ordering::AcqRel) {
            let raw_lim = raw.clone();
            let mut fut = Box::pin(async move { raw_lim.limits().await });
            let first = poll_once(&mut fut);
            Some((fut, first))
        } else {
            None
        };

        let (init_tx, init_rx) = watch::channel(None);
        let conn_bg = connection.clone();
        let core_bg = core.clone();
        let task = tokio::spawn(async move {
            let version = match init_first {
                Some(res) => res,
                None => {
                    tokio::time::timeout(CONNECT, init_fut).await.unwrap_or(Err(SftpError::Timeout))
                }
            };
            match version {
                Ok(version) => {
                    core_bg.record_version(&version, conn_bg.is_openssh, max_packet_len);
                    let lim_ok = if let Some((lim_fut, lim_first)) = limits_fut {
                        let lim_res = match lim_first {
                            Some(res) => res,
                            None => tokio::time::timeout(CONNECT, lim_fut)
                                .await
                                .unwrap_or(Err(SftpError::Timeout)),
                        };
                        match lim_res {
                            Ok(limits) => {
                                core_bg.record_limits(SftpLimits::from(limits), max_packet_len);
                                true
                            }
                            Err(SftpError::Status(s))
                                if s.status_code == StatusCode::OpUnsupported =>
                            {
                                true
                            }
                            Err(_) => false,
                        }
                    } else {
                        true
                    };
                    if !lim_ok {
                        core_bg.limits_requested.store(false, Ordering::Release);
                    }
                    let _ = init_tx.send(Some(Ok(())));
                }
                Err(error) => {
                    if limits_fut.is_some() {
                        core_bg.limits_requested.store(false, Ordering::Release);
                    }
                    let err = if conn_bg.handle.is_closed() {
                        Error::lost(text!("couldn't start SFTP: {error}"))
                    } else {
                        Error::new(
                            ErrorKind::Unsupported,
                            text!("this server does not offer SFTP to this account ({error})"),
                        )
                    };
                    let _ = init_tx.send(Some(Err(err)));
                }
            }
        });
        guard.track(task.abort_handle());

        Self::from_parts(raw, guard, connection, core.features.subscribe(), init_rx, None)
    }

    pub(super) async fn init_stream<S>(
        stream: S,
        connection: Arc<Connection>,
        core: Option<&Arc<ConnectorCore>>,
    ) -> Result<Self>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let config = SftpConfig { request_timeout_secs: METADATA_REPLY, ..Default::default() };
        let max_packet_len = config.max_packet_len;
        let mut raw = RawSftpSession::new_with_config(stream, config);
        let version = raw.init().await.map_err(|error| {
            if connection.handle.is_closed() {
                Error::lost(text!("couldn't start SFTP: {error}"))
            } else {
                Error::new(
                    ErrorKind::Unsupported,
                    text!("this server does not offer SFTP to this account ({error})"),
                )
            }
        })?;
        let has_limits = version.extensions.get(extensions::LIMITS).is_some_and(|v| v == "1");
        if let Some(limits) = core.and_then(|c| c.features.borrow().and_then(|f| f.limits)) {
            raw.set_limits(limits);
        }
        let raw = Arc::new(raw);
        let guard = SessionGuard::new(raw.clone());

        let features_rx = match core {
            Some(core) => {
                core.record_version(&version, connection.is_openssh, max_packet_len);
                if has_limits && !core.limits_requested.swap(true, Ordering::AcqRel) {
                    // Queue `limits@openssh.com` asynchronously so it rides alongside the first
                    // real SFTP request instead of adding an extra startup RTT.
                    let raw_lim = raw.clone();
                    let mut lim_fut = Box::pin(async move { raw_lim.limits().await });
                    let lim_first = poll_once(&mut lim_fut);
                    let core_bg = core.clone();
                    let task = tokio::spawn(async move {
                        let res = match lim_first {
                            Some(res) => res,
                            None => tokio::time::timeout(CONNECT, lim_fut)
                                .await
                                .unwrap_or(Err(SftpError::Timeout)),
                        };
                        match res {
                            Ok(limits) => {
                                core_bg.record_limits(SftpLimits::from(limits), max_packet_len);
                            }
                            Err(SftpError::Status(s))
                                if s.status_code == StatusCode::OpUnsupported => {}
                            Err(_) => {
                                core_bg.limits_requested.store(false, Ordering::Release);
                            }
                        }
                    });
                    guard.track(task.abort_handle());
                }
                core.features.subscribe()
            }
            None => {
                let (tx, rx) = watch::channel(Some(ServerFeatures::from_version(
                    &version,
                    None,
                    connection.is_openssh,
                    max_packet_len,
                )));
                if has_limits {
                    let raw_lim = raw.clone();
                    let mut lim_fut = Box::pin(async move { raw_lim.limits().await });
                    let lim_first = poll_once(&mut lim_fut);
                    let task = tokio::spawn(async move {
                        let res = match lim_first {
                            Some(res) => res,
                            None => tokio::time::timeout(CONNECT, lim_fut)
                                .await
                                .unwrap_or(Err(SftpError::Timeout)),
                        };
                        if let Ok(limits) = res {
                            let limits = SftpLimits::from(limits);
                            tx.send_modify(|f| {
                                if let Some(current) = f.as_mut() {
                                    *current = current.with_limits(limits, max_packet_len);
                                }
                            });
                        }
                    });
                    guard.track(task.abort_handle());
                }
                rx
            }
        };
        let (_, init_rx) = watch::channel(Some(Ok(())));
        Ok(Self::from_parts(raw, guard, connection, features_rx, init_rx, None))
    }
}

impl Drop for SftpChannel {
    fn drop(&mut self) {
        self.clear_preopened_dir();
    }
}

/// Queues `SSH_FXP_CLOSE` in FIFO order without blocking a round trip for `Status(Ok)`.
pub(super) fn close_handle_nowait(raw: &RawSftpSession, handle: SftpHandle) -> bool {
    !matches!(futures_util::FutureExt::now_or_never(raw.close(handle)), Some(Err(_)))
}

type HelperSnapshot = (Settings, Remembered, Option<PublicKey>);
type HelperConnect = JoinHandle<Option<(Arc<Connection>, OwnedSemaphorePermit)>>;

/// Starts to connect one helper for each permit, which stays with the connection that comes of it.
fn connect_helpers(
    core: &Arc<ConnectorCore>,
    (settings, remembered, trusted): &HelperSnapshot,
    permits: Vec<OwnedSemaphorePermit>,
    cancel: &CancellationToken,
) -> Vec<HelperConnect> {
    let connect = |permit| {
        let (core, cancel) = (core.clone(), cancel.clone());
        let (settings, remembered, trusted) =
            (settings.clone(), remembered.clone(), trusted.clone());
        tokio::spawn(async move {
            tokio::select! {
                biased;
                () = cancel.cancelled() => None,
                conn = core.connect_helper(&settings, remembered, trusted) => {
                    conn.map(|c| (c, permit))
                }
            }
        })
    };
    permits.into_iter().map(connect).collect()
}

#[derive(Default)]
struct State {
    settings: Option<Settings>,
    browsing: Option<Arc<Connection>>,
    transfers: Option<Arc<Connection>>,
    /// One preinitialized SFTP channel on `transfers`, ready for the next transfer or bulk pool.
    warm_transfer: Option<SftpChannel>,
    /// In-flight background preconnect of `transfers` and its initial SFTP channel. Becomes true, or is
    /// closed, once it is over.
    warming: Option<watch::Receiver<bool>>,
    remembered: Remembered,
    /// Host key accepted for this session only.
    trusted: Option<PublicKey>,
    is_disconnected: bool,
}

impl Drop for SftpConnector {
    fn drop(&mut self) {
        self.core.stop.cancel();
        self.core.sudo_sessions.cancel();
    }
}

impl SftpConnector {
    pub fn new(target: SshTarget, interaction: Arc<dyn Interaction>) -> Self {
        Self::with_preconnects(target, interaction, true)
    }

    /// For something short that transfers nothing. A connection opened just in case would be
    /// abandoned halfway through its login, which OpenSSH's `PerSourcePenalties` count, so a few
    /// such sessions in a row could get this computer locked out for a while.
    pub fn for_browsing(target: SshTarget, interaction: Arc<dyn Interaction>) -> Self {
        Self::with_preconnects(target, interaction, false)
    }

    fn with_preconnects(
        target: SshTarget,
        interaction: Arc<dyn Interaction>,
        preconnects: bool,
    ) -> Self {
        Self {
            core: Arc::new(ConnectorCore {
                target,
                interaction,
                state: Mutex::default(),
                sudo_sessions: CancellationToken::new(),
                stop: CancellationToken::new(),
                way: StdMutex::default(),
                preconnects,
                suspicions: AtomicU64::new(0),
                helper_permits: Arc::new(Semaphore::new(MULTI_CONN_HELPERS)),
                features: watch::Sender::new(None),
                limits_requested: AtomicBool::new(false),
            }),
        }
    }
}

impl ConnectorCore {
    pub(super) fn record_version(&self, version: &Version, is_openssh: bool, max_packet_len: u32) {
        self.features.send_modify(|slot| {
            let limits = slot.and_then(|f| f.limits);
            *slot = Some(ServerFeatures::from_version(version, limits, is_openssh, max_packet_len));
        });
    }

    pub(super) fn record_limits(&self, limits: SftpLimits, default_packet_len: u32) {
        self.features.send_modify(|slot| {
            let updated = match *slot {
                Some(current) => current.with_limits(limits, default_packet_len),
                None => ServerFeatures::default_for(default_packet_len)
                    .with_limits(limits, default_packet_len),
            };
            *slot = Some(updated);
        });
    }

    /// Asks the user whatever it takes.
    async fn connect(&self, state: &mut State) -> Result<Connection> {
        let State { settings, remembered, trusted, .. } = state;
        let settings = match settings {
            Some(settings) => settings,
            None => {
                let resolved = config::resolve(&self.target).await?;
                *self.way.lock().unwrap() = resolved.way.clone();
                settings.insert(resolved)
            }
        };
        let suspicions = self.suspicions.load(Ordering::Relaxed);
        let interaction = self.interaction.as_ref();
        let result = log_in(settings, remembered, trusted, interaction, suspicions, None).await;
        if state.is_disconnected {
            state.settings = None;
            *self.way.lock().unwrap() = Way::Direct;
        }
        Ok(result?)
    }

    /// Preconnects the transfer SSH connection and initializes one SFTP channel in the background
    /// right after browsing authenticates, when credentials allow silent reuse.
    fn maybe_prewarm_transfers(self: &Arc<Self>, state: &mut State) {
        if state.transfers.as_ref().is_some_and(|c| c.is_closed()) {
            state.transfers = None;
            state.warm_transfer = None;
        }
        if !self.preconnects
            || state.transfers.is_some()
            || state.warming.is_some()
            || self.stop.is_cancelled()
        {
            return;
        }
        let Some((settings, remembered, trusted)) = state.helper_snapshot() else {
            return;
        };
        let (tx, rx) = watch::channel(false);
        state.warming = Some(rx);
        let core = self.clone();
        tokio::spawn(async move {
            let conn = tokio::select! {
                biased;
                () = core.stop.cancelled() => None,
                conn = core.connect_helper(&settings, remembered, trusted) => conn,
            };
            let mut published = None;
            if let Some(conn) = conn {
                let mut state = core.state.lock().await;
                if !state.is_disconnected && !core.stop.is_cancelled() && state.transfers.is_none()
                {
                    state.transfers = Some(conn.clone());
                    published = Some(conn);
                }
            }
            if let Some(conn) = published {
                let channel = tokio::select! {
                    biased;
                    () = core.stop.cancelled() => None,
                    res = deadline(CONNECT, text_later!("starting SFTP"), SftpChannel::open(conn.clone(), &core)) => {
                        res.ok()
                    }
                };
                let mut state = core.state.lock().await;
                if !state.is_disconnected
                    && !core.stop.is_cancelled()
                    && state.transfers.as_ref().is_some_and(|c| Arc::ptr_eq(c, &conn))
                    && state.warm_transfer.is_none()
                    && let Some(channel) = channel
                {
                    state.warm_transfer = Some(channel);
                }
                state.warming = None;
            } else {
                let mut state = core.state.lock().await;
                state.warming = None;
            }
            let _ = tx.send(true);
        });
    }

    /// Returns a working transfer SSH connection plus a preinitialized SFTP channel if ready.
    pub(super) async fn open_transfer_for_bulk(
        &self,
    ) -> Result<(Arc<Connection>, Option<SftpChannel>)> {
        loop {
            let mut state = self.state.lock().await;
            let purpose = match state.remembered.one_time_code {
                true => Purpose::Browsing,
                false => Purpose::Transfers,
            };
            if purpose != Purpose::Browsing {
                if state.warm_transfer.is_none()
                    && let Some(mut warming) = state.warming.clone()
                {
                    drop(state);
                    let _ = warming.wait_for(|is_done| *is_done).await;
                    continue;
                }
                if let Some(channel) = state.warm_transfer.take() {
                    if self.still_works(&channel.connection).await && !channel.is_closed() {
                        let conn = channel.connection.clone();
                        return Ok((conn, Some(channel)));
                    }
                    if state.transfers.as_ref().is_some_and(|c| Arc::ptr_eq(c, &channel.connection))
                    {
                        state.transfers = None;
                    }
                }
            }
            if let Some(connection) = state.connection(purpose).clone() {
                if self.still_works(&connection).await {
                    return Ok((connection, None));
                }
                tracing::debug!(?purpose, "the SSH connection no longer works, replacing it");
                *state.connection(purpose) = None;
            }
            let connection = Arc::new(self.connect(&mut state).await?);
            if !state.is_disconnected {
                *state.connection(purpose) = Some(connection.clone());
            }
            return Ok((connection, None));
        }
    }

    /// Returns a healthy primary transfer SFTP channel to the warm slot for immediate reuse by
    /// the next transfer or bulk operation.
    pub(super) fn recycle_transfer_channel(&self, channel: SftpChannel) {
        if self.stop.is_cancelled() || channel.is_closed() {
            return;
        }
        let Ok(mut state) = self.state.try_lock() else { return };
        if !state.is_disconnected
            && !self.stop.is_cancelled()
            && state.warm_transfer.is_none()
            && state.transfers.as_ref().is_some_and(|c| Arc::ptr_eq(c, &channel.connection))
        {
            state.warm_transfer = Some(channel);
        }
    }

    /// Returns a working SSH connection for transfers (sharing browsing when OTP is in use).
    pub(super) async fn open_transfer_connection(&self) -> Result<Arc<Connection>> {
        let (connection, warm) = self.open_transfer_for_bulk().await?;
        if let Some(channel) = warm {
            self.recycle_transfer_channel(channel);
        }
        Ok(connection)
    }

    /// Drops a cached transfer/browsing connection if it matches `dead`, so the next reconnect
    /// dials immediately instead of waiting on a ping timeout.
    pub(super) async fn drop_connection(&self, dead: &Arc<Connection>) {
        let mut state = self.state.lock().await;
        if state.transfers.as_ref().is_some_and(|c| Arc::ptr_eq(c, dead)) {
            state.transfers = None;
        }
        if state.warm_transfer.as_ref().is_some_and(|c| Arc::ptr_eq(&c.connection, dead)) {
            state.warm_transfer = None;
        }
        if state.browsing.as_ref().is_some_and(|c| Arc::ptr_eq(c, dead)) {
            state.browsing = None;
        }
    }

    /// Snapshot of already-verified credentials for opening non-interactive helper connections.
    pub(super) async fn helper_snapshot(&self) -> Option<HelperSnapshot> {
        self.state.lock().await.helper_snapshot()
    }

    pub(super) fn take_helper_permits(&self, max: usize) -> Vec<OwnedSemaphorePermit> {
        let mut permits = Vec::with_capacity(max);
        while permits.len() < max {
            match self.helper_permits.clone().try_acquire_owned() {
                Ok(permit) => permits.push(permit),
                Err(_) => break,
            }
        }
        permits
    }

    /// Opens a single non-interactive helper SSH connection using already-verified credentials.
    /// Returns `None` if anything fails, as transfers can do with fewer connections.
    pub(super) async fn connect_helper(
        &self,
        settings: &Settings,
        mut remembered: Remembered,
        mut trusted: Option<PublicKey>,
    ) -> Option<Arc<Connection>> {
        let suspicions = self.suspicions.load(Ordering::Relaxed);
        log_in_silently(settings, &mut remembered, &mut trusted, suspicions).await.map(Arc::new)
    }

    async fn still_works(&self, connection: &Connection) -> bool {
        connection.still_works(self.suspicions.load(Ordering::Relaxed)).await
    }
}

#[async_trait]
impl Connector for SftpConnector {
    fn has_bulk(&self) -> bool {
        true
    }

    fn supports_symlinks(&self) -> bool {
        true
    }

    async fn open(&self, purpose: Purpose) -> Result<Box<dyn Remote>> {
        loop {
            let (connection, from_cache, edit_snapshot) = {
                let mut state = self.core.state.lock().await;
                let purpose = match state.remembered.one_time_code {
                    true => Purpose::Browsing,
                    false => purpose,
                };
                if purpose != Purpose::Browsing {
                    if state.warm_transfer.is_none()
                        && let Some(mut warming) = state.warming.clone()
                    {
                        drop(state);
                        let _ = warming.wait_for(|is_done| *is_done).await;
                        continue;
                    }
                    if let Some(channel) = state.warm_transfer.take() {
                        if self.core.still_works(&channel.connection).await && !channel.is_closed()
                        {
                            return Ok(Box::new(SftpRemote::from_channel(
                                channel,
                                Some(self.core.clone()),
                                EditRoute::Untried,
                            )));
                        }
                        if state
                            .transfers
                            .as_ref()
                            .is_some_and(|c| Arc::ptr_eq(c, &channel.connection))
                        {
                            state.transfers = None;
                        }
                    }
                }
                let mut cached = state.connection(purpose).clone();
                if let Some(connection) = &cached
                    && !self.core.still_works(connection).await
                {
                    tracing::debug!(?purpose, "the SSH connection no longer works, replacing it");
                    *state.connection(purpose) = None;
                    cached = None;
                }
                let from_cache = cached.is_some();
                let connection = match cached {
                    Some(connection) => connection,
                    None => {
                        let connection = Arc::new(self.core.connect(&mut state).await?);
                        if !state.is_disconnected {
                            *state.connection(purpose) = Some(connection.clone());
                        }
                        connection
                    }
                };
                if purpose == Purpose::Browsing {
                    self.core.maybe_prewarm_transfers(&mut state);
                }
                let edit = (from_cache && purpose == Purpose::Edits)
                    .then(|| state.helper_snapshot())
                    .flatten();
                (connection, from_cache, edit)
            };
            match SftpRemote::open(connection.clone(), self.core.clone(), edit_snapshot).await {
                Err(error) if error.is_transient() && from_cache => {
                    tracing::debug!(?purpose, "the SSH connection no longer works, replacing it");
                    self.core.drop_connection(&connection).await;
                }
                result => return Ok(Box::new(result?)),
            }
        }
    }

    async fn hash(
        &self,
        path: &RemotePath,
        algorithm: HashAlgorithm,
        metadata: &Metadata,
    ) -> Result<Option<String>> {
        let connection = {
            let state = self.core.state.lock().await;
            let open = [&state.browsing, &state.transfers].into_iter().flatten();
            open.filter(|connection| !connection.is_closed()).next().cloned()
        };
        // It was just used to look up the file.
        let Some(connection) = connection else { return Ok(None) };
        hash::hash(&connection, path, algorithm, metadata).await
    }

    async fn prepare_sudo(&self) -> Result<SudoRequest> {
        SudoRequest::new(&self.core).await
    }

    async fn open_bulk(&self) -> Result<Option<Arc<dyn BulkRemote>>> {
        match bulk::SftpBulk::open(self.core.clone()).await {
            Ok(Some(bulk)) => Ok(Some(Arc::new(bulk))),
            Ok(None) => Ok(None),
            Err(error) if error.kind == ErrorKind::Server => {
                tracing::debug!(%error, "couldn't open bulk SFTP pool, falling back");
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    fn has_ready_transfer(&self) -> bool {
        let Ok(state) = self.core.state.try_lock() else { return false };
        !state.is_disconnected && state.warm_transfer.as_ref().is_some_and(|ch| !ch.is_closed())
    }

    fn prewarm_transfer(&self) {
        if self.core.stop.is_cancelled() {
            return;
        }
        let Ok(mut state) = self.core.state.try_lock() else { return };
        if state.is_disconnected || state.warm_transfer.is_some() || state.warming.is_some() {
            return;
        }
        let Some(conn) = state.transfers.clone().filter(|c| !c.is_closed()) else {
            return;
        };
        let (tx, rx) = watch::channel(false);
        state.warming = Some(rx);
        let core = self.core.clone();
        tokio::spawn(async move {
            let channel = tokio::select! {
                biased;
                () = core.stop.cancelled() => None,
                res = deadline(CONNECT, text_later!("starting SFTP"), SftpChannel::open(conn.clone(), &core)) => {
                    res.ok()
                }
            };
            let mut state = core.state.lock().await;
            if !state.is_disconnected
                && !core.stop.is_cancelled()
                && state.transfers.as_ref().is_some_and(|c| Arc::ptr_eq(c, &conn))
                && state.warm_transfer.is_none()
                && let Some(channel) = channel
            {
                state.warm_transfer = Some(channel);
            }
            state.warming = None;
            let _ = tx.send(true);
        });
    }

    fn suspect(&self) {
        self.core.suspicions.fetch_add(1, Ordering::Relaxed);
        self.core.way.lock().unwrap().suspect();
    }

    async fn disconnect(&self) {
        self.core.stop.cancel();
        self.core.sudo_sessions.cancel();
        let mut state = self.core.state.lock().await;
        state.is_disconnected = true;
        // Others may still need the servers on the way, but we do not.
        state.settings = None;
        *self.core.way.lock().unwrap() = Way::Direct;
        state.browsing = None;
        state.transfers = None;
        state.warm_transfer = None;
        state.warming = None;
    }
}

impl State {
    fn helper_snapshot(&self) -> Option<HelperSnapshot> {
        if self.is_disconnected || self.remembered.one_time_code || self.remembered.sk_key {
            return None;
        }
        Some((self.settings.clone()?, self.remembered.clone(), self.trusted.clone()))
    }

    fn connection(&mut self, purpose: Purpose) -> &mut Option<Arc<Connection>> {
        match purpose {
            Purpose::Browsing => &mut self.browsing,
            // These share the bandwidth, but do not wait in line for a turn.
            Purpose::Transfers | Purpose::Edits | Purpose::Drive => &mut self.transfers,
        }
    }
}

/// Saving can take several leases. Try at most one extra login per edit channel.
enum EditRoute {
    Untried,
    Shared,
    Dedicated { _permit: OwnedSemaphorePermit },
}

struct SftpRemote {
    channel: SftpChannel,
    // Only normal sessions can open extra channels for striped transfers.
    core: Option<Arc<ConnectorCore>>,
    edit_route: EditRoute,
}

async fn open_sftp_stream(connection: &Connection) -> Result<russh::ChannelStream<client::Msg>> {
    let ssh = |error: russh::Error| match error {
        russh::Error::ChannelOpenFailure(reason) => Error::new(
            ErrorKind::Server,
            text!(
                "the server refused to open another channel ({reason})",
                reason = format!("{reason:?}")
            ),
        ),
        error => Error::lost(text!("couldn't start SFTP: {error}")),
    };
    let started = Instant::now();
    let channel = connection.handle.channel_open_session().await.map_err(ssh)?;
    connection.record_rtt(started.elapsed());
    // Pipeline SSH_FXP_INIT behind the subsystem request, saving 1 RTT. If the server does not
    // offer SFTP, the channel closes and init() fails with Unsupported.
    channel.request_subsystem(false, "sftp").await.map_err(ssh)?;
    Ok(channel.into_stream())
}

impl SftpRemote {
    pub(super) fn from_channel(
        channel: SftpChannel,
        core: Option<Arc<ConnectorCore>>,
        edit_route: EditRoute,
    ) -> Self {
        Self { channel, core, edit_route }
    }

    async fn open(
        connection: Arc<Connection>,
        core: Arc<ConnectorCore>,
        edit_snapshot: Option<HelperSnapshot>,
    ) -> Result<Self> {
        deadline(CONNECT, text_later!("starting SFTP"), async {
            let started = Instant::now();
            // Wait for SSH admission first. If the server refuses another channel,
            // the session must queue the edit with the transfers.
            let stream = open_sftp_stream(&connection).await?;
            let mut route = EditRoute::Untried;
            if let Some(snapshot) = edit_snapshot
                && let Some(rtt) = connection.rtt()
                && started.elapsed() > (rtt * 4).max(Duration::from_millis(250))
            {
                // Even SFTP initialization takes several round trips. Avoid queuing
                // them behind more download data if admission was already slow.
                if let Some(remote) = Self::edit_helper(&core, Some(snapshot)).await {
                    return Ok(remote);
                }
                route = EditRoute::Shared;
            }
            let channel = if connection.is_openssh {
                SftpChannel::init_pipelined(stream, connection, &core)
            } else {
                SftpChannel::init_stream(stream, connection, Some(&core)).await?
            };
            Ok(Self::from_channel(channel, Some(core), route))
        })
        .await
    }

    async fn edit_helper(
        core: &Arc<ConnectorCore>,
        snapshot: Option<HelperSnapshot>,
    ) -> Option<Self> {
        let permit = core.helper_permits.clone().try_acquire_owned().ok()?;
        let (settings, remembered, trusted) = snapshot?;
        let open = async {
            let helper = core.connect_helper(&settings, remembered, trusted).await?;
            let channel = SftpChannel::open(helper, core).await.ok()?;
            let route = EditRoute::Dedicated { _permit: permit };
            Some(Self::from_channel(channel, Some(core.clone()), route))
        };
        tokio::time::timeout(Duration::from_secs(1), open).await.ok()?
    }

    fn raw_metadata(&self) -> &RawSftpSession {
        self.channel.raw.set_timeout(METADATA_REPLY);
        &self.channel.raw
    }

    fn error(&self, path: &RemotePath, error: SftpError) -> Error {
        if let Some(init_err) = self.channel.init_error() {
            self.channel.mark_closed();
            return init_err;
        }
        let translated = translate(&self.channel.connection, path, error);
        if translated.is_transient() {
            self.channel.mark_closed();
        }
        translated
    }

    async fn fail(&self, path: &RemotePath, error: SftpError) -> Error {
        self.channel.resolve_error(path, error).await
    }

    async fn set(&mut self, path: &RemotePath, attributes: FileAttributes) -> Result<()> {
        self.raw_metadata()
            .setstat(sftp_path(path), attributes)
            .await
            .map(drop)
            .map_err(|e| self.error(path, e))
    }

    async fn posix_rename(&self, from: &RemotePath, to: &RemotePath) -> Result<bool> {
        self.channel.ensure_init().await?;
        if !self.channel.features().posix_rename {
            return Ok(false);
        }
        self.raw_metadata()
            .posix_rename(sftp_path(from), sftp_path(to))
            .await
            .map(|_| true)
            .map_err(|e| self.error(from, e))
    }
}

pub(super) fn translate(connection: &Connection, path: &RemotePath, error: SftpError) -> Error {
    let kind = match &error {
        SftpError::Status(status) => match status.status_code {
            StatusCode::NoSuchFile => ErrorKind::NotFound,
            StatusCode::PermissionDenied => ErrorKind::PermissionDenied,
            StatusCode::OpUnsupported => ErrorKind::Unsupported,
            StatusCode::NoConnection | StatusCode::ConnectionLost => ErrorKind::ConnectionLost,
            _ => ErrorKind::Server,
        },
        SftpError::Timeout => ErrorKind::TimedOut,
        // Whatever ended the channel, it cannot be used again.
        SftpError::IO(_) | SftpError::UnexpectedBehavior(_) => ErrorKind::ConnectionLost,
        SftpError::Limited(_) | SftpError::UnexpectedPacket => {
            match connection.handle.is_closed() {
                true => ErrorKind::ConnectionLost,
                false => ErrorKind::Server,
            }
        }
    };
    let message = match (&kind, &error) {
        (ErrorKind::NotFound, _) => text!("no such file or folder"),
        (ErrorKind::PermissionDenied, _) => text!("permission denied"),
        (ErrorKind::ConnectionLost, _) => text!("the connection was lost ({error})"),
        (ErrorKind::TimedOut, _) => text!("the server stopped responding"),
        (_, SftpError::Status(status)) => status.error_message.clone(),
        _ => error.to_string(),
    };
    Error::new(kind, format!("{path}: {message}"))
}

pub(super) fn sftp_path(path: &RemotePath) -> SftpString {
    path.as_bytes().into()
}

pub(super) fn metadata(attributes: &FileAttributes) -> Metadata {
    Metadata {
        kind: match attributes.permissions {
            None => EntryKind::Other,
            Some(_) => match attributes.file_type() {
                FileType::Dir => EntryKind::Directory,
                FileType::File => EntryKind::File,
                FileType::Symlink => EntryKind::Symlink,
                FileType::Other => EntryKind::Other,
            },
        },
        size: attributes.size,
        modified: attributes
            .mtime
            .map(|seconds| std::time::UNIX_EPOCH + Duration::from_secs(seconds.into())),
        modified_rounded: false,
        listed: None,
        mode: attributes.permissions.map(|mode| mode & 0o7777),
        owner: attributes.uid.zip(attributes.gid),
        revision: None,
    }
}

#[async_trait]
impl Remote for SftpRemote {
    async fn prioritize_edit(&mut self) {
        // A separate channel still queues every reply behind megabytes of read-ahead
        // on the same TCP stream. Keep the granted channel until a helper is ready.
        let Some(core) = &self.core else { return };
        if !matches!(self.edit_route, EditRoute::Untried) {
            return;
        }
        let snapshot = match core.state.try_lock() {
            Ok(state) => state.helper_snapshot(),
            Err(_) => return,
        };
        match Self::edit_helper(core, snapshot).await {
            Some(remote) => *self = remote,
            None => self.edit_route = EditRoute::Shared,
        }
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities { unconfirmed_tail: WRITE_WINDOW_BYTES as u64, ..Default::default() }
    }

    async fn ping(&mut self) -> Result<()> {
        deadline(PING, text_later!("checking the connection"), async {
            match self.raw_metadata().realpath(".").await {
                Ok(_) => Ok(()),
                Err(e) => Err(self.fail(&".".into(), e).await),
            }
        })
        .await
    }

    async fn ready(&mut self) -> Result<()> {
        self.channel.ensure_init().await
    }

    fn recycle(self: Box<Self>) {
        if matches!(self.edit_route, EditRoute::Dedicated { .. }) {
            return;
        }
        if let Some(core) = self.core {
            core.recycle_transfer_channel(self.channel);
        }
    }

    async fn home(&mut self) -> Result<RemotePath> {
        self.resolve(&".".into()).await
    }

    async fn list(&mut self, dir: &RemotePath) -> Result<Vec<Entry>> {
        let mut entries = Vec::new();
        self.list_stream(dir, &mut |batch| entries.extend(batch)).await?;
        Ok(entries)
    }

    async fn list_stream(
        &mut self,
        dir: &RemotePath,
        on_batch: &mut (dyn FnMut(Vec<Entry>) + Send),
    ) -> Result<()> {
        let handle = match self.channel.take_preopened_dir(dir) {
            Some(handle) => handle,
            None => match self.raw_metadata().opendir(sftp_path(dir)).await {
                Ok(opened) => opened.handle,
                Err(e) => return Err(self.fail(dir, e).await),
            },
        };
        let raw = self.channel.raw.clone();
        let next_readdir = || {
            let raw = raw.clone();
            let h = handle.clone();
            async move { raw.readdir(h).await }
        };
        let mut inflight = FuturesOrdered::new();
        for _ in 0..4 {
            inflight.push_back(next_readdir());
        }
        let mut target_pipeline = 4usize;
        let mut failed = None;
        while let Some(res) = inflight.next().await {
            match res {
                Ok(name) => {
                    let count = name.files.len();
                    let batch: Vec<Entry> = name
                        .files
                        .into_iter()
                        .map(|f| Entry {
                            name: f.filename.into_bytes(),
                            metadata: metadata(&f.attrs),
                        })
                        .collect();
                    if !batch.is_empty() {
                        on_batch(batch);
                    }
                    if count >= 32 {
                        target_pipeline = 12;
                        while inflight.len() < target_pipeline {
                            inflight.push_back(next_readdir());
                        }
                    } else if inflight.len() <= 1 {
                        while inflight.len() < target_pipeline {
                            inflight.push_back(next_readdir());
                        }
                    }
                }
                Err(SftpError::Status(s)) if s.status_code == StatusCode::Eof => break,
                Err(error) => {
                    failed = Some(self.error(dir, error));
                    break;
                }
            }
        }
        drop(inflight);
        if !close_handle_nowait(&self.channel.raw, handle) {
            self.channel.mark_closed();
        }
        match failed {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    async fn stat(&mut self, path: &RemotePath) -> Result<Metadata> {
        match self.raw_metadata().lstat(sftp_path(path)).await {
            Ok(attributes) => Ok(metadata(&attributes.attrs)),
            Err(e) => Err(self.fail(path, e).await),
        }
    }

    async fn follow(&mut self, path: &RemotePath) -> Result<Metadata> {
        match self.raw_metadata().stat(sftp_path(path)).await {
            Ok(attributes) => Ok(metadata(&attributes.attrs)),
            Err(e) => Err(self.fail(path, e).await),
        }
    }

    async fn follow_for_download(
        &mut self,
        path: &RemotePath,
        selected: Option<EntryKind>,
        preopen_dir: bool,
    ) -> Result<Metadata> {
        let want_opendir = preopen_dir && selected != Some(EntryKind::File);
        if !want_opendir {
            return self.follow(path).await;
        }
        // Pipeline STAT + OPENDIR in the same RTT so folder downloads save a full round trip.
        // For files (and FIFOs), POSIX `opendir` fails harmlessly with ENOTDIR without blocking.
        let raw = self.raw_metadata();
        let (stat_res, opendir_res) =
            tokio::join!(raw.stat(sftp_path(path)), raw.opendir(sftp_path(path)));
        let found = match stat_res {
            Ok(attrs) => metadata(&attrs.attrs),
            Err(error) => {
                if let Ok(opened) = opendir_res {
                    let _ = close_handle_nowait(&self.channel.raw, opened.handle);
                }
                return Err(self.fail(path, error).await);
            }
        };
        match (found.kind, opendir_res) {
            (EntryKind::Directory, Ok(opened)) => {
                self.channel.store_preopened_dir(path.clone(), opened.handle);
            }
            (_, Ok(opened)) => {
                let _ = close_handle_nowait(&self.channel.raw, opened.handle);
            }
            _ => {}
        }
        Ok(found)
    }

    async fn resolve(&mut self, path: &RemotePath) -> Result<RemotePath> {
        let name = match self.raw_metadata().realpath(sftp_path(path)).await {
            Ok(name) => name,
            Err(e) => return Err(self.fail(path, e).await),
        };
        let Some(first) = name.files.into_iter().next() else {
            return Err(self.error(path, SftpError::UnexpectedBehavior("no file".into())));
        };
        let mut resolved = RemotePath::new(first.filename.into_bytes());
        // Win32-OpenSSH can canonicalize the spelling without following the final link.
        // READLINK returns either a relative name or an SFTP absolute path (/C:/...).
        if self.channel.connection.is_windows_openssh && path.file_name().is_some() {
            let mut followed = 0;
            while self.stat(&resolved).await?.kind == EntryKind::Symlink {
                if followed == 40 {
                    return Err(Error::new(
                        ErrorKind::InvalidInput,
                        text!("{path}: too many links that lead to each other"),
                    ));
                }
                followed += 1;
                let reply = match self.raw_metadata().readlink(sftp_path(&resolved)).await {
                    Ok(reply) => reply,
                    Err(e) => return Err(self.fail(&resolved, e).await),
                };
                let Some(link) = reply.files.into_iter().next() else {
                    return Err(
                        self.error(&resolved, SftpError::UnexpectedBehavior("no link".into()))
                    );
                };
                let target = link.filename.into_bytes();
                resolved = if target.starts_with(b"/") {
                    RemotePath::new(target)
                } else {
                    resolved.parent().join(target)
                }
                .normalized();
            }
        }
        Ok(resolved)
    }

    async fn space(&mut self, folder: &RemotePath) -> Result<Option<Space>> {
        self.channel.ensure_init().await?;
        if !self.channel.features().statvfs {
            return Ok(None);
        }
        let found = self
            .raw_metadata()
            .statvfs(sftp_path(folder))
            .await
            .map_err(|e| self.error(folder, e))?;
        let unit = if found.fragment_size > 0 { found.fragment_size } else { found.block_size };
        Ok(Some(Space {
            total: found.blocks.saturating_mul(unit),
            available: found.blocks_avail.saturating_mul(unit),
        }))
    }

    async fn make_dir(&mut self, path: &RemotePath) -> Result<()> {
        match self.raw_metadata().mkdir(sftp_path(path), FileAttributes::empty()).await {
            Ok(_) => Ok(()),
            Err(error) => Err(self.or_already_exists(path, error).await),
        }
    }

    async fn symlink(&mut self, path: &RemotePath, target: &[u8]) -> Result<()> {
        // OpenSSH sends the target first, reversing the field order in the SFTP v3 draft.
        match self.raw_metadata().symlink(target, sftp_path(path)).await {
            Ok(_) => Ok(()),
            Err(error) => Err(self.or_already_exists(path, error).await),
        }
    }

    async fn remove_file(&mut self, path: &RemotePath) -> Result<()> {
        self.raw_metadata().remove(sftp_path(path)).await.map(drop).map_err(|e| self.error(path, e))
    }

    async fn remove_dir(&mut self, path: &RemotePath) -> Result<()> {
        match self.raw_metadata().rmdir(sftp_path(path)).await {
            Ok(_) => Ok(()),
            Err(error) => Err(self.or_not_empty(path, error).await),
        }
    }

    async fn rename(&mut self, from: &RemotePath, to: &RemotePath, replace: bool) -> Result<()> {
        if replace {
            return match self.replace_at_once(from, to).await? {
                true => Ok(()),
                false => replace_with_backup(self, from, to).await,
            };
        }
        let error = match self.raw_metadata().rename(sftp_path(from), sftp_path(to)).await {
            Ok(_) => return Ok(()),
            Err(error) => self.or_already_exists(to, error).await,
        };
        if error.kind != ErrorKind::AlreadyExists {
            return Err(error.context(text!("cannot rename {from}")));
        }
        if only_changes_case(self, from, to).await? {
            // It is in its own way, and only this does not mind.
            if self.posix_rename(from, to).await? {
                return Ok(());
            }
        }
        Err(error)
    }

    async fn replace_at_once(&mut self, from: &RemotePath, to: &RemotePath) -> Result<bool> {
        if self.posix_rename(from, to).await? {
            return Ok(true);
        }
        match self.stat(to).await {
            Ok(_) => Ok(false),
            Err(error) if error.kind == ErrorKind::NotFound => {
                self.rename(from, to, false).await.map(|()| true)
            }
            Err(error) => Err(error),
        }
    }

    async fn set_mode(&mut self, path: &RemotePath, mode: u32) -> Result<()> {
        self.set(path, FileAttributes { permissions: Some(mode), ..FileAttributes::empty() }).await
    }

    async fn set_owner(&mut self, path: &RemotePath, (uid, gid): (u32, u32)) -> Result<()> {
        let owner = FileAttributes { uid: Some(uid), gid: Some(gid), ..FileAttributes::empty() };
        self.set(path, owner).await
    }

    async fn read(&mut self, path: &RemotePath, offset: u64) -> Result<Box<dyn RemoteReader>> {
        self.open_reader(path, offset, None).await.map(|reader| Box::new(reader) as _)
    }

    async fn read_sized(
        &mut self,
        path: &RemotePath,
        offset: u64,
        size: Option<u64>,
    ) -> Result<Box<dyn RemoteReader>> {
        if let Some(total) = size
            && self.should_use_multi_conn(total.saturating_sub(offset))
            && let Some(striped) = self.open_striped_reader(path, offset, total).await?
        {
            return Ok(Box::new(striped));
        }
        self.open_reader(path, offset, size).await.map(|reader| Box::new(reader) as _)
    }

    async fn write(&mut self, path: &RemotePath, offset: u64) -> Result<Box<dyn RemoteWriter>> {
        let truncate = if offset == 0 { OpenFlags::TRUNCATE } else { OpenFlags::empty() };
        self.open_writer(path, OpenFlags::WRITE | OpenFlags::CREATE | truncate, offset)
            .await
            .map(|writer| Box::new(writer) as _)
    }

    async fn write_sized(
        &mut self,
        path: &RemotePath,
        offset: u64,
        size: u64,
    ) -> Result<Box<dyn RemoteWriter>> {
        if size.saturating_sub(offset) >= STRIPE_MIN_SIZE
            && let Some(striped) = self.open_striped_writer(path, offset, size).await?
        {
            return Ok(Box::new(striped));
        }
        self.write(path, offset).await
    }

    async fn write_new_small(
        &mut self,
        path: &RemotePath,
        data: &[u8],
        direct_sent: &AtomicU64,
    ) -> Result<Option<Metadata>> {
        // Atomically create the file only if nothing exists at `path`. On a freshly opened
        // OpenSSH channel, this pipelines right behind `SSH_FXP_INIT` + `limits`.
        let flags = OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE;
        let handle =
            match self.raw_metadata().open(sftp_path(path), flags, FileAttributes::empty()).await {
                Ok(opened) => opened.handle,
                Err(error) => {
                    let err = self.fail(path, error).await;
                    if err.is_transient()
                        || matches!(
                            err.kind,
                            ErrorKind::PermissionDenied
                                | ErrorKind::NotFound
                                | ErrorKind::Unsupported
                        )
                    {
                        return Err(err);
                    }
                    // Something already exists at `path` (regular file, folder, or symlink); fall
                    // back to the full upload path so `prepare` produces the exact error or follows
                    // a dangling symlink.
                    return Ok(None);
                }
            };
        self.channel.ensure_init().await?;
        let features = self.channel.features();
        self.channel.raw.set_timeout(DATA_REPLY);
        direct_sent.store(data.len().max(1) as u64, Ordering::Relaxed);

        let chunk_len = features.max_write_len(handle.as_bytes().len(), WRITE_SIZE as usize);
        let mut acks = Vec::with_capacity(data.len().div_ceil(chunk_len.max(1)));
        let mut offset = 0u64;
        for chunk in data.chunks(chunk_len) {
            match self.channel.raw.write_nowait(handle.as_bytes(), offset, chunk) {
                Ok(pending) => {
                    acks.push(pending);
                    offset += chunk.len() as u64;
                }
                Err(error) => {
                    let err = self.error(path, error);
                    let _ = close_handle_nowait(&self.channel.raw, handle);
                    if !err.is_transient() {
                        let _ = tokio::time::timeout(
                            Duration::from_secs(5),
                            self.channel.raw.remove(sftp_path(path)),
                        )
                        .await;
                    }
                    return Err(err);
                }
            }
        }

        if features.fifo_pipeline {
            // Verified single-threaded OpenSSH `sftp-server`: pipeline WRITE + FSTAT + CLOSE on
            // the same channel so data, final metadata, and close durability complete in 1 RTT.
            let raw_stat = self.channel.raw.clone();
            let h_stat = handle.clone();
            let mut fstat_fut = Box::pin(async move { raw_stat.fstat(h_stat).await });
            let fstat_first = poll_once(&mut fstat_fut);

            let raw_close = self.channel.raw.clone();
            let mut close_fut = Box::pin(async move { raw_close.close(handle).await });
            let close_first = poll_once(&mut close_fut);

            let mut first_err: Option<Error> = None;
            for ack in acks {
                if let Err(error) = ack.await {
                    let err = self.error(path, error);
                    first_err.get_or_insert(err);
                }
            }
            let fstat_res = match fstat_first {
                Some(res) => res,
                None => fstat_fut.await,
            };
            let close_res = match close_first {
                Some(res) => res,
                None => close_fut.await,
            };
            if let Err(error) = close_res {
                let err = self.error(path, error);
                first_err.get_or_insert(err);
            }
            if let Some(err) = first_err {
                if !err.is_transient() {
                    let _ = tokio::time::timeout(
                        Duration::from_secs(5),
                        self.channel.raw.remove(sftp_path(path)),
                    )
                    .await;
                }
                return Err(err);
            }
            let attrs = match fstat_res {
                Ok(attrs) => metadata(&attrs.attrs),
                Err(error) => return Err(self.error(path, error)),
            };
            return Ok(Some(attrs));
        }

        // Non-OpenSSH servers may dispatch packets concurrently: wait for WRITEs before FSTAT and
        // CLOSE.
        for ack in acks {
            if let Err(error) = ack.await {
                let err = self.error(path, error);
                let _ =
                    tokio::time::timeout(Duration::from_secs(5), self.channel.raw.close(handle))
                        .await;
                if !err.is_transient() {
                    let _ = tokio::time::timeout(
                        Duration::from_secs(5),
                        self.channel.raw.remove(sftp_path(path)),
                    )
                    .await;
                }
                return Err(err);
            }
        }
        let fstat_res = self.channel.raw.fstat(handle.clone()).await;
        let close_res = self.channel.raw.close(handle).await;
        if let Err(error) = close_res {
            let err = self.error(path, error);
            if !err.is_transient() {
                let _ = tokio::time::timeout(
                    Duration::from_secs(5),
                    self.channel.raw.remove(sftp_path(path)),
                )
                .await;
            }
            return Err(err);
        }
        let attrs = fstat_res.map_err(|e| self.error(path, e))?.attrs;
        Ok(Some(metadata(&attrs)))
    }
}

impl SftpRemote {
    /// SFTP version 3 has no "already exists" status, only a generic failure.
    async fn or_already_exists(&mut self, path: &RemotePath, error: SftpError) -> Error {
        let error = self.error(path, error);
        match error.kind == ErrorKind::Server && self.stat(path).await.is_ok() {
            true => Error::already_exists(path),
            false => error,
        }
    }

    /// SFTP version 3 has no "directory not empty" status, only a generic failure.
    async fn or_not_empty(&mut self, path: &RemotePath, error: SftpError) -> Error {
        let error = self.error(path, error);
        if error.kind == ErrorKind::Server
            && self.list(path).await.is_ok_and(|entries| {
                entries.iter().any(|e| !matches!(e.name.as_slice(), b"" | b"." | b".."))
            })
        {
            return Error::not_empty(path);
        }
        error
    }

    async fn open_reader(
        &mut self,
        path: &RemotePath,
        at: u64,
        expected_size: Option<u64>,
    ) -> Result<SftpReader> {
        let handle = match self
            .raw_metadata()
            .open(sftp_path(path), OpenFlags::READ, FileAttributes::empty())
            .await
        {
            Ok(opened) => opened.handle,
            Err(e) => return Err(self.fail(path, e).await),
        };
        self.channel.ensure_init().await?;
        self.channel.raw.set_timeout(DATA_REPLY);
        let max_read_len = self.channel.features().max_read_len();
        Ok(SftpReader {
            raw: self.channel.raw.clone(),
            connection: self.channel.connection.clone(),
            path: path.clone(),
            handle: Some(handle),
            pending: VecDeque::with_capacity(if expected_size.is_some() {
                READS_IN_FLIGHT
            } else {
                16
            }),
            buffer: Vec::new(),
            pos: 0,
            next_offset: at,
            max_read_len,
            // Probe the server's actual per-READ reply size before filling the pipeline: OpenSSH
            // advertises `limits.read_len = 261120` as an upper bound while returning smaller
            // chunks per read, so assuming `max_read_len` upfront would discard speculative reads.
            chunk_len: None,
            pipeline_ready: false,
            expected_size,
            eof_probed: false,
            eof: false,
        })
    }

    fn should_use_multi_conn(&self, remaining: u64) -> bool {
        if remaining < MULTI_CONN_MIN_SIZE {
            return false;
        }
        if self.channel.connection.is_windows_openssh {
            remaining >= MULTI_CONN_WINDOWS_LOCAL_MIN_SIZE
                || self.channel.connection.rtt().is_some_and(|rtt| rtt >= Duration::from_millis(40))
        } else {
            self.channel.connection.rtt().is_some_and(|rtt| rtt >= MULTI_CONN_MIN_RTT)
        }
    }

    fn preferred_write_chunk(&self) -> usize {
        if self.channel.connection.is_windows_openssh {
            WIN_OPENSSH_WRITE_SIZE
        } else {
            WRITE_SIZE as usize
        }
    }

    async fn open_writer(
        &mut self,
        path: &RemotePath,
        flags: OpenFlags,
        at: u64,
    ) -> Result<SftpWriter> {
        let handle =
            match self.raw_metadata().open(sftp_path(path), flags, FileAttributes::empty()).await {
                Ok(opened) => opened.handle,
                Err(e) => return Err(self.fail(path, e).await),
            };
        self.channel.ensure_init().await?;
        let features = self.channel.features();
        self.channel.raw.set_timeout(DATA_REPLY);
        let max_write_len =
            features.max_write_len(handle.as_bytes().len(), self.preferred_write_chunk());
        let max_in_flight = (WRITE_WINDOW_BYTES / max_write_len).clamp(16, 64);
        Ok(SftpWriter {
            raw: self.channel.raw.clone(),
            connection: self.channel.connection.clone(),
            path: path.clone(),
            handle: Some(handle),
            offset: at,
            max_write_len,
            max_in_flight,
            fifo_pipeline: features.fifo_pipeline,
            pending: VecDeque::with_capacity(max_in_flight),
            confirmed: Arc::new(AtomicU64::new(at)),
        })
    }

    /// Opens a work-stealing SFTP download striped across the primary SSH connection and up to
    /// [`MULTI_CONN_HELPERS`] extra SSH connections on high-RTT links (or large files against
    /// Win32-OpenSSH), delivering bytes in exact sequential order. Returns `Ok(None)` when helpers
    /// are unavailable so the caller falls back cleanly to single-connection `SftpReader`.
    ///
    /// `total` may be outdated. It only decides how much is requested in parallel. Like any other
    /// reader, this one goes on until the server says that the file ends.
    async fn open_striped_reader(
        &mut self,
        path: &RemotePath,
        offset: u64,
        total: u64,
    ) -> Result<Option<StripedSftpReader>> {
        let Some(core) = &self.core else { return Ok(None) };
        let Some(snapshot) = core.helper_snapshot().await else { return Ok(None) };
        let helper_permits = core.take_helper_permits(MULTI_CONN_HELPERS);
        if helper_permits.is_empty() {
            return Ok(None);
        }

        let cancel = CancellationToken::new();
        // Start connecting helper SSH sessions right away so their handshakes overlap with opening
        // on the already-open primary SFTP channel.
        let helper_connects = connect_helpers(core, &snapshot, helper_permits, &cancel);

        // Reuse the already-initialized primary SFTP channel instead of opening another one.
        let primary = self.channel.raw.clone();
        primary.set_timeout(METADATA_REPLY);
        let primary_handle =
            match primary.open(sftp_path(path), OpenFlags::READ, FileAttributes::empty()).await {
                Ok(opened) => opened.handle,
                Err(error) => {
                    cancel.cancel();
                    return Err(self.error(path, error));
                }
            };
        if let Err(error) = self.channel.ensure_init().await {
            cancel.cancel();
            let _ = close_handle_nowait(&primary, primary_handle);
            return Err(error);
        }
        let features = self.channel.features();
        let limits_res = features.limits;
        primary.set_timeout(DATA_REPLY);

        let read_cap = features.max_read_len();
        let remaining = total.saturating_sub(offset);
        let probe_len = remaining.min(u64::from(read_cap)) as u32;
        let (tx, rx) = mpsc::unbounded_channel();

        // When the server advertised its `read_len` limit (OpenSSH), start the full pipeline at
        // chunk 0 immediately without spending an extra RTT probing chunk 0 first.
        let (first, start_idx, chunk_size, total) = if limits_res.and_then(|l| l.read_len).is_some()
        {
            (Vec::new(), 0u64, probe_len, total)
        } else {
            let (first, current) = tokio::join!(
                read_chunk_exact(&primary, &primary_handle, offset, probe_len),
                primary.fstat(primary_handle.clone()),
            );
            let first = match first {
                Ok(data) => data,
                Err(error) => {
                    cancel.cancel();
                    let _ = close_handle_nowait(&primary, primary_handle);
                    return Err(self.error(path, error));
                }
            };
            if first.len() < probe_len as usize {
                cancel.cancel();
                let _ = close_handle_nowait(&primary, primary_handle);
                return Ok(Some(StripedSftpReader {
                    rx,
                    reorder: BTreeMap::new(),
                    expected_idx: 1,
                    chunk_size: probe_len,
                    current: first,
                    pos: 0,
                    eof: true,
                    cancel,
                    workers: Vec::new(),
                    path: path.clone(),
                }));
            }
            let total =
                current.ok().and_then(|found| found.attrs.size).map_or(total, |n| n.max(total));
            (first, 1u64, probe_len, total)
        };

        let whole_chunks = total.saturating_sub(offset) / u64::from(chunk_size);
        let in_flight_limit = (STRIPE_READ_INFLIGHT_BYTES / chunk_size as usize).clamp(16, 128);
        let lookahead_chunks =
            (STRIPE_READ_LOOKAHEAD_BYTES / chunk_size as usize).max(in_flight_limit * 2);

        let dispatch = Arc::new(ReadDispatch {
            next_chunk: AtomicU64::new(start_idx),
            base_offset: offset,
            whole_chunks,
            eof_at: AtomicU64::new(u64::MAX),
            chunk_size,
            lookahead: Arc::new(Semaphore::new(lookahead_chunks)),
            tx,
            cancel: cancel.clone(),
            path: path.clone(),
        });

        let primary_worker = tokio::spawn(run_read_worker(
            primary,
            primary_handle,
            dispatch.clone(),
            in_flight_limit,
            self.channel.connection.clone(),
            None,
            false,
        ));

        let helper_path = path.clone();
        let helper_group = tokio::spawn(async move {
            let tasks = helper_connects.into_iter().map(|connect_task| {
                let dispatch = dispatch.clone();
                let path = helper_path.clone();
                async move {
                    let (conn, permit) = tokio::select! {
                        biased;
                        () = dispatch.cancel.cancelled() => return,
                        joined = connect_task => match joined.ok().flatten() {
                            Some(pair) => pair,
                            None => return,
                        },
                    };
                    let Some((raw, handle)) = open_helper_sftp_file(
                        &conn,
                        &path,
                        OpenFlags::READ,
                        limits_res,
                        &dispatch.cancel,
                        false,
                    )
                    .await
                    else {
                        return;
                    };
                    run_read_worker(
                        raw,
                        handle,
                        dispatch,
                        in_flight_limit,
                        conn,
                        Some(permit),
                        true,
                    )
                    .await;
                }
            });
            join_all(tasks).await;
        });

        Ok(Some(StripedSftpReader {
            rx,
            reorder: BTreeMap::new(),
            expected_idx: start_idx,
            chunk_size,
            current: first,
            pos: 0,
            eof: false,
            cancel,
            workers: vec![primary_worker, helper_group],
            path: path.clone(),
        }))
    }

    /// Opens multiple SFTP channels (and, on high-RTT or large Win32-OpenSSH uploads, extra SSH
    /// connections) for a large upload. Reuses the primary SFTP channel as lane 0 so uploading
    /// begins immediately while extra channels and helper connections join asynchronously.
    async fn open_striped_writer(
        &mut self,
        path: &RemotePath,
        offset: u64,
        size: u64,
    ) -> Result<Option<StripedSftpWriter>> {
        let Some(core) = &self.core else { return Ok(None) };
        self.channel.ensure_init().await?;
        let features = self.channel.features();
        if self.channel.connection.striping.load(Ordering::Relaxed) == STRIPE_UNSUPPORTED
            || !features.posix_rename
            || !features.hardlink
        {
            self.channel.connection.striping.store(STRIPE_UNSUPPORTED, Ordering::Relaxed);
            return Ok(None);
        }

        let remaining = size.saturating_sub(offset);
        let is_win = self.channel.connection.is_windows_openssh;
        let win_high_rtt =
            self.channel.connection.rtt().is_some_and(|rtt| rtt >= Duration::from_millis(40));
        let want_multi_conn = self.should_use_multi_conn(remaining);

        let helper_plan = if want_multi_conn {
            core.helper_snapshot().await.and_then(|snapshot| {
                let permits = core.take_helper_permits(MULTI_CONN_HELPERS);
                (!permits.is_empty()).then_some((snapshot, permits))
            })
        } else {
            None
        };

        // On Win32-OpenSSH, each SFTP channel spawns a separate `sftp-server.exe` process and
        // contends on Windows NTFS locks when writing interleaved offsets to the same file.
        // At low RTT a single lane per connection already saturates the pipe without extra spawns;
        // at high RTT extra primary lanes bridge the helper handshake window.
        let (extra_primary_target, lanes_per_helper) = if is_win {
            match (helper_plan.is_some(), win_high_rtt) {
                (true, false) => (0, 1),
                (true, true) => (2, 1),
                (false, true) => (STRIPE_LANES - 1, 1),
                (false, false) => (0, 1),
            }
        } else {
            let primary_total =
                if helper_plan.is_some() { MULTI_CONN_WRITE_LANES_PER_CONN } else { STRIPE_LANES };
            (primary_total.saturating_sub(1), MULTI_CONN_WRITE_LANES_PER_CONN)
        };

        let mut primary_permits = Vec::with_capacity(extra_primary_target);
        while primary_permits.len() < extra_primary_target {
            match self.channel.connection.stripe_permits.clone().try_acquire_owned() {
                Ok(permit) => primary_permits.push(permit),
                Err(_) => break,
            }
        }
        if helper_plan.is_none() && primary_permits.is_empty() {
            return Ok(None);
        }

        self.channel.connection.striping.store(STRIPE_SUPPORTED, Ordering::Relaxed);
        let cancel = CancellationToken::new();
        let limits_res = features.limits;
        let fifo_pipeline = features.fifo_pipeline;
        let (created_tx, created_rx) = watch::channel(false);
        let (new_lanes_tx, new_lanes_rx) = mpsc::unbounded_channel();

        // Kick off background helper SSH connects immediately so they overlap with `primary.open`.
        let helper_connects = helper_plan.map_or_else(Vec::new, |(snapshot, permits)| {
            connect_helpers(core, &snapshot, permits, &cancel)
        });

        // Reuse the already-initialized primary SFTP channel as lane 0 and create/truncate the
        // remote file before extra lanes open it with `OpenFlags::WRITE`.
        let primary = self.channel.raw.clone();
        primary.set_timeout(METADATA_REPLY);
        let truncate = if offset == 0 { OpenFlags::TRUNCATE } else { OpenFlags::empty() };
        let flags = OpenFlags::WRITE | OpenFlags::CREATE | truncate;
        let primary_handle =
            match primary.open(sftp_path(path), flags, FileAttributes::empty()).await {
                Ok(opened) => opened.handle,
                Err(error) => {
                    cancel.cancel();
                    return Err(self.error(path, error));
                }
            };
        primary.set_timeout(DATA_REPLY);
        let _ = created_tx.send(true);

        let lane0 = WriteLane::new(
            primary,
            primary_handle,
            limits_res,
            self.channel.connection.clone(),
            None,
            None,
            false,
        );

        let bg_path = path.clone();
        let bg_conn = self.channel.connection.clone();
        let bg_cancel = cancel.clone();
        let bg_tx = new_lanes_tx;
        let helper_group = tokio::spawn(async move {
            let primary_tasks = primary_permits.into_iter().map(|permit| {
                let conn = bg_conn.clone();
                let path = bg_path.clone();
                let cancel = bg_cancel.clone();
                let tx = bg_tx.clone();
                let mut created = created_rx.clone();
                async move {
                    let ready = tokio::select! {
                        biased;
                        () = cancel.cancelled() => false,
                        res = created.wait_for(|v| *v) => res.is_ok(),
                    };
                    if !ready {
                        return;
                    }
                    let Some((raw, handle)) = open_helper_sftp_file(
                        &conn,
                        &path,
                        OpenFlags::WRITE,
                        limits_res,
                        &cancel,
                        true,
                    )
                    .await
                    else {
                        return;
                    };
                    let lane =
                        WriteLane::new(raw, handle, limits_res, conn, Some(permit), None, true);
                    if let Err(mpsc::error::SendError(lane)) = tx.send(lane) {
                        lane.close_now().await;
                    }
                }
            });

            let helper_tasks = helper_connects.into_iter().map(|connect_task| {
                let path = bg_path.clone();
                let cancel = bg_cancel.clone();
                let tx = bg_tx.clone();
                let mut created = created_rx.clone();
                async move {
                    let (conn, permit) = tokio::select! {
                        biased;
                        () = cancel.cancelled() => return,
                        joined = connect_task => match joined.ok().flatten() {
                            Some(pair) => pair,
                            None => return,
                        },
                    };
                    let ready = tokio::select! {
                        biased;
                        () = cancel.cancelled() => false,
                        res = created.wait_for(|v| *v) => res.is_ok(),
                    };
                    if !ready {
                        return;
                    }
                    let holder = Arc::new((conn.clone(), permit));
                    let lane_tasks = (0..lanes_per_helper).map(|_| {
                        let conn = conn.clone();
                        let holder = holder.clone();
                        let path = path.clone();
                        let cancel = cancel.clone();
                        let tx = tx.clone();
                        async move {
                            let Some((raw, handle)) = open_helper_sftp_file(
                                &conn,
                                &path,
                                OpenFlags::WRITE,
                                limits_res,
                                &cancel,
                                true,
                            )
                            .await
                            else {
                                return;
                            };
                            let lane = WriteLane::new(
                                raw,
                                handle,
                                limits_res,
                                conn,
                                None,
                                Some(holder),
                                true,
                            );
                            if let Err(mpsc::error::SendError(lane)) = tx.send(lane) {
                                lane.close_now().await;
                            }
                        }
                    });
                    join_all(lane_tasks).await;
                }
            });

            tokio::join!(join_all(primary_tasks), join_all(helper_tasks));
        });

        let acks = Arc::new(StdMutex::new(AckTracker::new(offset)));
        let confirmed = acks.lock().unwrap().published.clone();
        Ok(Some(StripedSftpWriter {
            lanes: vec![lane0],
            new_lanes: new_lanes_rx,
            next_lane: 0,
            offset,
            acks,
            confirmed,
            fifo_pipeline,
            path: path.clone(),
            cancel,
            helper_group: Some(helper_group),
        }))
    }
}

/// Opens a dedicated SFTP channel and file handle on `connection`, pipelining `SSH_FXP_INIT` and
/// `SSH_FXP_OPEN` in one round trip on OpenSSH servers. When `close_on_cancel` is true (uploads),
/// an already-sent `OPEN` is cleanly closed before returning so Windows servers release file locks
/// before the caller renames the temporary file.
async fn open_helper_sftp_file(
    connection: &Connection,
    path: &RemotePath,
    flags: OpenFlags,
    limits: Option<SftpLimits>,
    cancel: &CancellationToken,
    close_on_cancel: bool,
) -> Option<(Arc<RawSftpSession>, SftpHandle)> {
    let channel = tokio::select! {
        biased;
        () = cancel.cancelled() => return None,
        res = connection.handle.channel_open_session() => res.ok()?,
    };
    if cancel.is_cancelled() {
        return None;
    }
    tokio::select! {
        biased;
        () = cancel.cancelled() => return None,
        res = channel.request_subsystem(false, "sftp") => res.ok()?,
    };
    if cancel.is_cancelled() {
        return None;
    }
    let config = SftpConfig { request_timeout_secs: METADATA_REPLY, ..Default::default() };
    let mut raw = RawSftpSession::new_with_config(channel.into_stream(), config);
    if let Some(limits) = limits {
        raw.set_limits(limits);
    }
    let raw = Arc::new(raw);
    let opened = if connection.is_openssh {
        let raw_init = raw.clone();
        let mut init_fut = Box::pin(async move { raw_init.init().await });
        let init_first = poll_once(&mut init_fut);
        let raw_open = raw.clone();
        let sftp_p = sftp_path(path);
        let mut open_fut =
            Box::pin(async move { raw_open.open(sftp_p, flags, FileAttributes::empty()).await });
        let open_first = poll_once(&mut open_fut);
        let wait_both = async {
            let init_res = match init_first {
                Some(res) => res,
                None => init_fut.await,
            };
            let open_res = match open_first {
                Some(res) => res,
                None => open_fut.await,
            };
            (init_res, open_res)
        };
        let (init_res, open_res) = if close_on_cancel {
            match tokio::time::timeout(Duration::from_secs(METADATA_REPLY), wait_both).await {
                Ok(pair) => pair,
                Err(_) => {
                    let _ = raw.close_session();
                    return None;
                }
            }
        } else {
            tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    let _ = raw.close_session();
                    return None;
                }
                pair = wait_both => pair,
            }
        };
        if init_res.is_err() {
            let _ = raw.close_session();
            return None;
        }
        match open_res {
            Ok(opened) => opened,
            Err(_) => {
                let _ = raw.close_session();
                return None;
            }
        }
    } else {
        let init_ok = tokio::select! {
            biased;
            () = cancel.cancelled() => false,
            res = raw.init() => res.is_ok(),
        };
        if !init_ok || cancel.is_cancelled() {
            let _ = raw.close_session();
            return None;
        }
        let open_res = if close_on_cancel {
            raw.open(sftp_path(path), flags, FileAttributes::empty()).await.ok()
        } else {
            tokio::select! {
                biased;
                () = cancel.cancelled() => None,
                res = raw.open(sftp_path(path), flags, FileAttributes::empty()) => res.ok(),
            }
        };
        match open_res {
            Some(opened) => opened,
            None => {
                let _ = raw.close_session();
                return None;
            }
        }
    };
    if cancel.is_cancelled() {
        if close_on_cancel {
            let _ = tokio::time::timeout(Duration::from_secs(5), raw.close(opened.handle)).await;
        } else {
            let _ = close_handle_nowait(&raw, opened.handle);
        }
        let _ = raw.close_session();
        return None;
    }
    raw.set_timeout(DATA_REPLY);
    Some((raw, opened.handle))
}

async fn read_chunk_exact(
    session: &RawSftpSession,
    handle: &SftpHandle,
    start: u64,
    want: u32,
) -> Result<Vec<u8>, SftpError> {
    let mut data = match session.read(handle.clone(), start, want).await {
        Ok(pkt) => pkt.data,
        Err(SftpError::Status(status)) if status.status_code == StatusCode::Eof => {
            return Ok(Vec::new());
        }
        Err(error) => return Err(error),
    };
    if data.is_empty() || data.len() >= want as usize {
        return Ok(data);
    }
    while data.len() < want as usize {
        let offset = start + data.len() as u64;
        let rem = (want as usize - data.len()) as u32;
        match session.read(handle.clone(), offset, rem).await {
            Ok(pkt) if !pkt.data.is_empty() => data.extend_from_slice(&pkt.data),
            Ok(_) => break,
            Err(SftpError::Status(status)) if status.status_code == StatusCode::Eof => break,
            Err(error) => return Err(error),
        }
    }
    Ok(data)
}

type ReadMessage = Result<(u64, Vec<u8>, OwnedSemaphorePermit), Error>;

struct ReadDispatch {
    next_chunk: AtomicU64,
    base_offset: u64,
    /// Chunks that lie entirely within the expected size, which workers read in parallel. Whoever
    /// claims the one after them reads on from there until the end, one chunk at a time.
    whole_chunks: u64,
    /// Earliest chunk index known to have returned a short read or EOF, so workers stop issuing
    /// speculative reads past EOF if a file shrank.
    eof_at: AtomicU64,
    chunk_size: u32,
    lookahead: Arc<Semaphore>,
    tx: mpsc::UnboundedSender<ReadMessage>,
    cancel: CancellationToken,
    path: RemotePath,
}

impl ReadDispatch {
    /// Reads chunk `idx`, which is shorter than the others only if the file ends there.
    async fn read(
        &self,
        session: Arc<RawSftpSession>,
        handle: SftpHandle,
        idx: u64,
        permit: Option<OwnedSemaphorePermit>,
    ) -> (u64, Result<Vec<u8>, SftpError>, OwnedSemaphorePermit) {
        let permit = match permit {
            Some(permit) => permit,
            // Every earlier chunk has its permit already, so this cannot be what they wait for.
            None => self.lookahead.clone().acquire_owned().await.expect("never closed"),
        };
        let start = self.base_offset.saturating_add(idx.saturating_mul(self.chunk_size.into()));
        let data = read_chunk_exact(&session, &handle, start, self.chunk_size).await;
        (idx, data, permit)
    }
}

async fn run_read_worker(
    session: Arc<RawSftpSession>,
    handle: SftpHandle,
    dispatch: Arc<ReadDispatch>,
    in_flight_limit: usize,
    connection: Arc<Connection>,
    _helper_permit: Option<OwnedSemaphorePermit>,
    close_session: bool,
) {
    let mut inflight = FuturesUnordered::new();
    let mut all_claimed = false;

    let read = |idx, permit| dispatch.read(session.clone(), handle.clone(), idx, permit);
    let push_chunk = |permit: OwnedSemaphorePermit,
                      inflight: &mut FuturesUnordered<_>,
                      all_claimed: &mut bool| {
        let idx = dispatch.next_chunk.fetch_add(1, Ordering::Relaxed);
        if idx > dispatch.whole_chunks || idx >= dispatch.eof_at.load(Ordering::Relaxed) {
            *all_claimed = true;
            return;
        }
        inflight.push(read(idx, Some(permit)));
    };

    loop {
        if dispatch.cancel.is_cancelled() {
            break;
        }
        while !all_claimed && inflight.len() < in_flight_limit {
            let Ok(permit) = dispatch.lookahead.clone().try_acquire_owned() else {
                break;
            };
            push_chunk(permit, &mut inflight, &mut all_claimed);
        }
        if inflight.is_empty() {
            if all_claimed {
                break;
            }
            tokio::select! {
                biased;
                () = dispatch.cancel.cancelled() => break,
                permit = dispatch.lookahead.clone().acquire_owned() => {
                    let Ok(permit) = permit else { break };
                    push_chunk(permit, &mut inflight, &mut all_claimed);
                }
            }
            continue;
        }
        tokio::select! {
            biased;
            () = dispatch.cancel.cancelled() => break,
            Some((idx, res, permit)) = inflight.next() => {
                match res {
                    Ok(data) => {
                        let has_ended = data.len() < dispatch.chunk_size as usize;
                        if has_ended {
                            dispatch.eof_at.fetch_min(idx, Ordering::Relaxed);
                        }
                        if dispatch.tx.send(Ok((idx, data, permit))).is_err() {
                            break;
                        }
                        if idx >= dispatch.whole_chunks && !has_ended {
                            // The file has grown.
                            inflight.push(read(idx + 1, None));
                        }
                    }
                    Err(error) => {
                        let translated = translate(&connection, &dispatch.path, error);
                        let _ = dispatch.tx.send(Err(translated));
                        dispatch.cancel.cancel();
                        break;
                    }
                }
            }
            permit = dispatch.lookahead.clone().acquire_owned(), if !all_claimed && inflight.len() < in_flight_limit => {
                let Ok(permit) = permit else { break };
                push_chunk(permit, &mut inflight, &mut all_claimed);
            }
        }
    }

    drop(inflight);
    if close_session {
        if !dispatch.cancel.is_cancelled() {
            let _ = session.close(handle).await;
        }
        let _ = session.close_session();
    } else {
        let _ = close_handle_nowait(&session, handle);
    }
}

struct StripedSftpReader {
    rx: mpsc::UnboundedReceiver<ReadMessage>,
    reorder: BTreeMap<u64, (Vec<u8>, OwnedSemaphorePermit)>,
    expected_idx: u64,
    chunk_size: u32,
    current: Vec<u8>,
    pos: usize,
    eof: bool,
    cancel: CancellationToken,
    workers: Vec<tokio::task::JoinHandle<()>>,
    path: RemotePath,
}

impl Drop for StripedSftpReader {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[async_trait]
impl RemoteReader for StripedSftpReader {
    async fn finish(mut self: Box<Self>) -> Result<()> {
        self.cancel.cancel();
        for worker in self.workers.drain(..) {
            let _ = worker.await;
        }
        Ok(())
    }

    fn explain(&self, error: io::Error) -> Error {
        Error::from_io(&self.path, error)
    }
}

impl AsyncRead for StripedSftpReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let this = self.get_mut();
        if this.pos == this.current.len() {
            if this.eof {
                return Poll::Ready(Ok(()));
            }
            while !this.reorder.contains_key(&this.expected_idx) {
                match this.rx.poll_recv(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Some(Ok((idx, data, permit)))) => {
                        this.reorder.insert(idx, (data, permit));
                    }
                    Poll::Ready(Some(Err(error))) => {
                        this.cancel.cancel();
                        return Poll::Ready(Err(io::Error::other(error)));
                    }
                    Poll::Ready(None) => {
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            text!("download workers stopped unexpectedly"),
                        )));
                    }
                }
            }
            let (data, _permit) = this.reorder.remove(&this.expected_idx).expect("checked present");
            this.expected_idx += 1;
            // What comes after a short chunk was read later, when the file may have grown again.
            this.eof = data.len() < this.chunk_size as usize;
            this.current = data;
            this.pos = 0;
            if this.current.is_empty() {
                return Poll::Ready(Ok(()));
            }
        }

        let len = buf.remaining().min(this.current.len() - this.pos);
        buf.put_slice(&this.current[this.pos..this.pos + len]);
        this.pos += len;
        Poll::Ready(Ok(()))
    }
}

struct InFlightWrite {
    start: u64,
    end: u64,
    ack: PendingWrite,
}

type HelperHolder = Arc<(Arc<Connection>, OwnedSemaphorePermit)>;

struct WriteLane {
    session: Arc<RawSftpSession>,
    handle: Option<SftpHandle>,
    pending: VecDeque<InFlightWrite>,
    max_write_len: usize,
    max_in_flight: usize,
    connection: Arc<Connection>,
    _permit: Option<OwnedSemaphorePermit>,
    _helper: Option<HelperHolder>,
    close_session: bool,
}

impl WriteLane {
    fn new(
        session: Arc<RawSftpSession>,
        handle: SftpHandle,
        limits: Option<SftpLimits>,
        connection: Arc<Connection>,
        permit: Option<OwnedSemaphorePermit>,
        helper: Option<HelperHolder>,
        close_session: bool,
    ) -> Self {
        let overhead = SFTP_WRITE_OVERHEAD + handle.as_bytes().len();
        let packet_cap = limits
            .and_then(|l| l.packet_len)
            .map_or(256 * 1024, |n| n.min(u32::MAX as u64) as usize)
            .saturating_sub(overhead);
        let write_cap = limits
            .and_then(|l| l.write_len)
            .map_or(usize::MAX, |n| n.min(usize::MAX as u64) as usize);
        let preferred =
            if connection.is_windows_openssh { WIN_OPENSSH_WRITE_SIZE } else { LANE_WRITE_SIZE };
        let max_write_len = preferred.min(packet_cap).min(write_cap).max(1);
        let max_in_flight = (WRITE_WINDOW_BYTES / max_write_len).clamp(16, 64);
        Self {
            session,
            handle: Some(handle),
            pending: VecDeque::with_capacity(max_in_flight),
            max_write_len,
            max_in_flight,
            connection,
            _permit: permit,
            _helper: helper,
            close_session,
        }
    }

    async fn close_now(mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = tokio::time::timeout(Duration::from_secs(5), self.session.close(handle)).await;
        }
        if self.close_session {
            let _ = self.session.close_session();
        }
    }
}

impl Drop for WriteLane {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = close_handle_nowait(&self.session, handle);
        }
        if self.close_session {
            let _ = self.session.close_session();
        }
    }
}

struct AckTracker {
    confirmed: u64,
    acked_ranges: BTreeMap<u64, u64>,
    published: Arc<AtomicU64>,
}

impl AckTracker {
    fn new(offset: u64) -> Self {
        Self {
            confirmed: offset,
            acked_ranges: BTreeMap::new(),
            published: Arc::new(AtomicU64::new(offset)),
        }
    }

    fn record(&mut self, start: u64, end: u64) {
        if start <= self.confirmed {
            if end > self.confirmed {
                self.confirmed = end;
            }
            while self.acked_ranges.first_key_value().is_some_and(|(&s, _)| s <= self.confirmed) {
                let (_, range_end) = self.acked_ranges.pop_first().expect("checked non-empty");
                self.confirmed = self.confirmed.max(range_end);
            }
            self.published.store(self.confirmed, Ordering::Relaxed);
        } else {
            self.acked_ranges.entry(start).and_modify(|e| *e = (*e).max(end)).or_insert(end);
        }
    }
}

struct StripedSftpWriter {
    lanes: Vec<WriteLane>,
    new_lanes: mpsc::UnboundedReceiver<WriteLane>,
    next_lane: usize,
    offset: u64,
    acks: Arc<StdMutex<AckTracker>>,
    confirmed: Arc<AtomicU64>,
    fifo_pipeline: bool,
    path: RemotePath,
    cancel: CancellationToken,
    helper_group: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for StripedSftpWriter {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.new_lanes.close();
        while let Ok(lane) = self.new_lanes.try_recv() {
            drop(lane);
        }
    }
}

impl StripedSftpWriter {
    fn absorb_ready_lanes(&mut self) {
        while let Ok(lane) = self.new_lanes.try_recv() {
            self.lanes.push(lane);
        }
    }

    fn poll_acks(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
        let mut completed = Vec::new();
        for lane in &mut self.lanes {
            while let Some(front) = lane.pending.front_mut() {
                match Pin::new(&mut front.ack).poll(cx) {
                    Poll::Pending => break,
                    Poll::Ready(Ok(_)) => {
                        let done = lane.pending.pop_front().expect("checked front");
                        completed.push((done.start, done.end));
                    }
                    Poll::Ready(Err(error)) => {
                        lane.pending.pop_front();
                        let translated = translate(&lane.connection, &self.path, error);
                        return Err(io::Error::other(translated));
                    }
                }
            }
        }
        if !completed.is_empty() {
            let mut acks = self.acks.lock().unwrap();
            for (start, end) in completed {
                acks.record(start, end);
            }
        }
        Ok(())
    }
}

#[async_trait]
impl RemoteWriter for StripedSftpWriter {
    async fn finish(mut self: Box<Self>) -> Result<()> {
        self.cancel.cancel();
        let path = self.path.clone();
        let acks = self.acks.clone();
        let fifo_pipeline = self.fifo_pipeline;
        let lanes = std::mem::take(&mut self.lanes);
        let helper_group = self.helper_group.take();
        let finish_lane = |mut lane: WriteLane| {
            let path = path.clone();
            let acks = acks.clone();
            async move {
                let conn = lane.connection.clone();
                if fifo_pipeline && let Some(handle) = lane.handle.take() {
                    let raw = lane.session.clone();
                    let mut close_fut = Box::pin(async move { raw.close(handle).await });
                    let close_first = poll_once(&mut close_fut);
                    let mut first_err: Option<Error> = None;
                    while let Some(write) = lane.pending.pop_front() {
                        match write.ack.await {
                            Ok(_) => acks.lock().unwrap().record(write.start, write.end),
                            Err(e) => {
                                first_err.get_or_insert_with(|| translate(&conn, &path, e));
                            }
                        }
                    }
                    let close_res = match close_first {
                        Some(res) => res,
                        None => close_fut.await,
                    };
                    if let Err(e) = close_res {
                        first_err.get_or_insert_with(|| translate(&conn, &path, e));
                    }
                    if lane.close_session {
                        let _ = lane.session.close_session();
                    }
                    if let Some(err) = first_err {
                        return Err(err);
                    }
                    return Ok::<(), Error>(());
                }
                while let Some(write) = lane.pending.pop_front() {
                    write.ack.await.map_err(|e| translate(&conn, &path, e))?;
                    acks.lock().unwrap().record(write.start, write.end);
                }
                if let Some(handle) = lane.handle.take() {
                    lane.session.close(handle).await.map_err(|e| translate(&conn, &path, e))?;
                }
                if lane.close_session {
                    let _ = lane.session.close_session();
                }
                Ok::<(), Error>(())
            }
        };
        let close_unused = async {
            if let Some(group) = helper_group {
                let _ = group.await;
            }
            self.new_lanes.close();
            let mut unused = Vec::new();
            while let Ok(lane) = self.new_lanes.try_recv() {
                unused.push(lane);
            }
            join_all(unused.into_iter().map(WriteLane::close_now)).await;
        };
        let (active_res, ()) =
            tokio::join!(try_join_all(lanes.into_iter().map(finish_lane)), close_unused,);
        active_res?;
        Ok(())
    }

    fn explain(&self, error: io::Error) -> Error {
        Error::from_io(&self.path, error)
    }

    fn confirmed_counter(&self) -> Option<Arc<AtomicU64>> {
        Some(self.confirmed.clone())
    }
}

impl AsyncWrite for StripedSftpWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let this = self.get_mut();
        this.absorb_ready_lanes();
        this.poll_acks(cx)?;

        let count = this.lanes.len();
        let mut chosen = (0..count)
            .map(|i| (this.next_lane + i) % count)
            .filter(|&idx| this.lanes[idx].pending.len() < this.lanes[idx].max_in_flight)
            .min_by_key(|&idx| this.lanes[idx].pending.len());
        if chosen.is_none()
            && let Poll::Ready(Some(lane)) = this.new_lanes.poll_recv(cx)
        {
            this.lanes.push(lane);
            chosen = Some(this.lanes.len() - 1);
        }
        let Some(idx) = chosen else {
            return Poll::Pending;
        };

        let lane = &mut this.lanes[idx];
        let Some(handle) = lane.handle.as_ref() else {
            return Poll::Ready(Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed")));
        };
        let len = buf.len().min(lane.max_write_len);
        let start = this.offset;
        let end = start + len as u64;
        let ack = lane
            .session
            .write_nowait(handle.as_bytes(), start, &buf[..len])
            .map_err(|e| io::Error::other(translate(&lane.connection, &this.path, e)))?;
        lane.pending.push_back(InFlightWrite { start, end, ack });
        this.offset = end;
        this.next_lane = (idx + 1) % this.lanes.len();
        Poll::Ready(Ok(len))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        this.poll_acks(cx)?;
        if this.lanes.iter().any(|lane| !lane.pending.is_empty()) {
            Poll::Pending
        } else {
            Poll::Ready(Ok(()))
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_flush(cx)
    }
}

type ReadFuture = Pin<
    Box<dyn Future<Output = std::result::Result<russh_sftp::protocol::Data, SftpError>> + Send>,
>;

enum ReadSlot {
    Pending(ReadFuture),
    Ready(std::result::Result<russh_sftp::protocol::Data, SftpError>),
}

struct PendingRead {
    offset: u64,
    len: u32,
    slot: ReadSlot,
}

struct SftpReader {
    raw: Arc<RawSftpSession>,
    connection: Arc<Connection>,
    path: RemotePath,
    handle: Option<SftpHandle>,
    pending: VecDeque<PendingRead>,
    buffer: Vec<u8>,
    pos: usize,
    next_offset: u64,
    max_read_len: u32,
    chunk_len: Option<u32>,
    pipeline_ready: bool,
    expected_size: Option<u64>,
    eof_probed: bool,
    eof: bool,
}

impl SftpReader {
    fn push_read(&mut self, handle: &SftpHandle, offset: u64, len: u32) {
        let raw = self.raw.clone();
        let handle = handle.clone();
        let mut fut: ReadFuture = Box::pin(async move { raw.read(handle, offset, len).await });
        // Poll once with a no-op waker so `SSH_FXP_READ` is written to the channel immediately
        // without registering our task's waker on non-front slots (which would wake the reader on
        // every out-of-front packet write and reply). `poll_read` polls the front slot with the
        // real context when it actually needs its reply.
        let mut noop = Context::from_waker(Waker::noop());
        let slot = match fut.as_mut().poll(&mut noop) {
            Poll::Ready(res) => ReadSlot::Ready(res),
            Poll::Pending => ReadSlot::Pending(fut),
        };
        self.pending.push_back(PendingRead { offset, len, slot });
    }

    fn enqueue_reads(&mut self) {
        if self.eof {
            return;
        }
        let Some(handle) = self.handle.clone() else { return };

        // Single-chunk known-size read: pipeline data read + 1-byte EOF probe in one round trip.
        if self.pending.is_empty()
            && !self.eof_probed
            && let Some(total) = self.expected_size
        {
            if self.next_offset >= total {
                let len = self.max_read_len.clamp(1, 4096);
                let offset = self.next_offset;
                self.push_read(&handle, offset, len);
                self.next_offset = offset.saturating_add(u64::from(len));
                self.eof_probed = true;
                return;
            }
            let remaining = total - self.next_offset;
            let cap = self.chunk_len.unwrap_or(self.max_read_len).max(1);
            if remaining <= u64::from(cap) {
                let offset = self.next_offset;
                self.push_read(&handle, offset, remaining as u32);
                self.push_read(&handle, total, 1);
                self.next_offset = total.saturating_add(1);
                self.eof_probed = true;
                return;
            }
        }

        let len = self.chunk_len.unwrap_or(self.max_read_len).max(1);
        let target = if self.pipeline_ready { READS_IN_FLIGHT } else { 1 };
        while self.pending.len() < target {
            if let Some(total) = self.expected_size
                && !self.eof_probed
            {
                if self.next_offset >= total {
                    self.push_read(&handle, total, 1);
                    self.next_offset = total.saturating_add(1);
                    self.eof_probed = true;
                    break;
                }
                let remaining = total - self.next_offset;
                if remaining <= u64::from(len) {
                    let offset = self.next_offset;
                    self.push_read(&handle, offset, remaining as u32);
                    self.next_offset = total;
                    continue;
                }
            }
            let offset = self.next_offset;
            self.push_read(&handle, offset, len);
            self.next_offset = offset.saturating_add(u64::from(len));
        }
    }
}

impl Drop for SftpReader {
    fn drop(&mut self) {
        self.pending.clear();
        if let Some(handle) = self.handle.take() {
            let _ = close_handle_nowait(&self.raw, handle);
        }
    }
}

#[async_trait]
impl RemoteReader for SftpReader {
    async fn finish(mut self: Box<Self>) -> Result<()> {
        self.pending.clear();
        let Some(handle) = self.handle.take() else { return Ok(()) };
        // Windows denies deletes and renames until the server has processed CLOSE.
        if self.eof && !self.connection.is_windows_openssh {
            // The server already confirmed EOF; send CLOSE in FIFO order without blocking a round trip.
            let _ = close_handle_nowait(&self.raw, handle);
            return Ok(());
        }
        self.raw
            .close(handle)
            .await
            .map(drop)
            .map_err(|e| translate(&self.connection, &self.path, e))
    }

    /// Nothing arrives that was not asked for, and late answers are told apart by their number.
    async fn abandon(mut self: Box<Self>) -> bool {
        self.pending.clear();
        match self.handle.take() {
            Some(handle) => self.raw.close(handle).await.is_ok(),
            None => !self.connection.is_closed(),
        }
    }

    fn explain(&self, error: io::Error) -> Error {
        Error::from_io(&self.path, error)
    }
}

impl AsyncRead for SftpReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let this = self.get_mut();
        if this.pos == this.buffer.len() {
            if this.eof {
                return Poll::Ready(Ok(()));
            }
            this.enqueue_reads();

            let front = this.pending.front_mut().expect("read request is queued");
            let result = match &mut front.slot {
                ReadSlot::Pending(fut) => match fut.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(res) => res,
                },
                ReadSlot::Ready(_) => {
                    let popped = this.pending.pop_front().expect("checked front");
                    let ReadSlot::Ready(res) = popped.slot else { unreachable!() };
                    return finish_sftp_read(this, buf, popped.offset, popped.len, res);
                }
            };
            let popped = this.pending.pop_front().expect("checked front");
            return finish_sftp_read(this, buf, popped.offset, popped.len, result);
        }

        let len = buf.remaining().min(this.buffer.len() - this.pos);
        buf.put_slice(&this.buffer[this.pos..this.pos + len]);
        this.pos += len;
        Poll::Ready(Ok(()))
    }
}

fn finish_sftp_read(
    this: &mut SftpReader,
    buf: &mut ReadBuf<'_>,
    offset: u64,
    requested_len: u32,
    result: std::result::Result<russh_sftp::protocol::Data, SftpError>,
) -> Poll<io::Result<()>> {
    match result {
        Ok(pkt) if pkt.data.is_empty() => {
            this.pending.clear();
            this.eof = true;
            return Poll::Ready(Ok(()));
        }
        Ok(pkt) => {
            let data = pkt.data;
            let got = data.len();
            let was_probing = this.chunk_len.is_none();
            if got < requested_len as usize {
                // The server returned fewer bytes than requested: either its per-read chunk cap
                // is smaller than `requested_len` or the file ended early. Record the observed
                // chunk size when it looks like a server cap, discard speculative reads beyond
                // the gap, and resume cleanly from `offset + got`.
                if got >= 1024 {
                    this.chunk_len = Some(got as u32);
                }
                this.pending.clear();
                this.next_offset = offset + got as u64;
                if !was_probing {
                    this.expected_size = None;
                }
                this.eof_probed = false;
            } else if was_probing && requested_len == this.max_read_len {
                // Only cache a full-sized chunk cap from an actual `max_read_len` probe; a
                // 1-byte read for a tiny file must not lock `chunk_len` to 1 if the file grows.
                this.chunk_len = Some(got as u32);
            }
            this.pipeline_ready = true;
            if this.expected_size.is_some_and(|total| offset.saturating_add(got as u64) > total) {
                // The file grew past the expected size; switch to open-ended streaming and
                // re-probe if we haven't learned a substantial chunk size yet.
                this.expected_size = None;
                this.eof_probed = false;
                if this.chunk_len.is_none() {
                    this.pipeline_ready = false;
                }
            }
            this.buffer = data;
            this.pos = 0;
            // Keep the pipeline saturated while returning this chunk (unless EOF probe is pending).
            if this.expected_size.is_none() || !this.eof_probed {
                this.enqueue_reads();
            }
        }
        Err(SftpError::Status(status)) if status.status_code == StatusCode::Eof => {
            this.pending.clear();
            this.eof = true;
            return Poll::Ready(Ok(()));
        }
        Err(error) => {
            this.pending.clear();
            this.next_offset = offset;
            let translated = translate(&this.connection, &this.path, error);
            return Poll::Ready(Err(io::Error::other(translated)));
        }
    }

    let len = buf.remaining().min(this.buffer.len() - this.pos);
    buf.put_slice(&this.buffer[this.pos..this.pos + len]);
    this.pos += len;
    Poll::Ready(Ok(()))
}

struct SftpWriter {
    raw: Arc<RawSftpSession>,
    connection: Arc<Connection>,
    path: RemotePath,
    handle: Option<SftpHandle>,
    offset: u64,
    max_write_len: usize,
    max_in_flight: usize,
    fifo_pipeline: bool,
    pending: VecDeque<(u64, PendingWrite)>,
    confirmed: Arc<AtomicU64>,
}

impl SftpWriter {
    fn poll_acks(&mut self, cx: &mut Context<'_>) -> io::Result<()> {
        while let Some((_, ack)) = self.pending.front_mut() {
            match Pin::new(ack).poll(cx) {
                Poll::Pending => break,
                Poll::Ready(Ok(_)) => {
                    let (end, _) = self.pending.pop_front().expect("checked front");
                    self.confirmed.store(end, Ordering::Relaxed);
                }
                Poll::Ready(Err(error)) => {
                    self.pending.pop_front();
                    let translated = translate(&self.connection, &self.path, error);
                    return Err(io::Error::other(translated));
                }
            }
        }
        Ok(())
    }
}

impl Drop for SftpWriter {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = close_handle_nowait(&self.raw, handle);
        }
    }
}

#[async_trait]
impl RemoteWriter for SftpWriter {
    async fn finish(mut self: Box<Self>) -> Result<()> {
        if self.fifo_pipeline
            && let Some(handle) = self.handle.take()
        {
            let raw = self.raw.clone();
            let mut close_fut = Box::pin(async move { raw.close(handle).await });
            let close_first = poll_once(&mut close_fut);
            let mut first_err: Option<Error> = None;
            while let Some((end, ack)) = self.pending.pop_front() {
                match ack.await {
                    Ok(_) => self.confirmed.store(end, Ordering::Relaxed),
                    Err(e) => {
                        first_err.get_or_insert_with(|| translate(&self.connection, &self.path, e));
                    }
                }
            }
            let close_res = match close_first {
                Some(res) => res,
                None => close_fut.await,
            };
            if let Err(e) = close_res {
                first_err.get_or_insert_with(|| translate(&self.connection, &self.path, e));
            }
            return match first_err {
                Some(err) => Err(err),
                None => Ok(()),
            };
        }
        while let Some((end, ack)) = self.pending.pop_front() {
            ack.await.map_err(|e| translate(&self.connection, &self.path, e))?;
            self.confirmed.store(end, Ordering::Relaxed);
        }
        if let Some(handle) = self.handle.take() {
            self.raw.close(handle).await.map_err(|e| translate(&self.connection, &self.path, e))?;
        }
        Ok(())
    }

    fn explain(&self, error: io::Error) -> Error {
        Error::from_io(&self.path, error)
    }

    fn confirmed_counter(&self) -> Option<Arc<AtomicU64>> {
        Some(self.confirmed.clone())
    }
}

impl AsyncWrite for SftpWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let this = self.get_mut();
        this.poll_acks(cx)?;
        if this.pending.len() >= this.max_in_flight {
            return Poll::Pending;
        }
        let Some(handle) = this.handle.as_ref() else {
            return Poll::Ready(Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed")));
        };
        let len = buf.len().min(this.max_write_len);
        let start = this.offset;
        let end = start + len as u64;
        let ack = this
            .raw
            .write_nowait(handle.as_bytes(), start, &buf[..len])
            .map_err(|e| io::Error::other(translate(&this.connection, &this.path, e)))?;
        this.pending.push_back((end, ack));
        this.offset = end;
        Poll::Ready(Ok(len))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        this.poll_acks(cx)?;
        if this.pending.is_empty() { Poll::Ready(Ok(())) } else { Poll::Pending }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_flush(cx)
    }
}
