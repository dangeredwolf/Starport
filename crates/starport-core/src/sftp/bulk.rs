//! Multiplexed SFTP worker pool for fast bulk transfers of many small files and folders.
//!
//! Instead of dedicating one SFTP channel to one file at a time (1–4 files in flight), this pool
//! multiplexes dozens of concurrent SFTP operations over each `RawSftpSession` channel (bounded by
//! the server's `limits@openssh.com` handle limit) and, for larger batches, expands across
//! background helper SSH connections.

mod slots;

use std::{
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use futures_util::{
    StreamExt,
    future::{join_all, try_join_all},
    stream::FuturesOrdered,
};
use russh_sftp::{
    client::{Config as SftpConfig, RawSftpSession, error::Error as SftpError},
    protocol::{FileAttributes, FileType, OpenFlags, SftpHandle, StatusCode},
};
use starport_text::{text, text_later};
use tokio::sync::{Mutex, Notify, OwnedSemaphorePermit, watch};
use tokio_util::sync::CancellationToken;

use self::slots::{Channel, Load, Need, Slot, Slots};
use super::{
    Connection, ConnectorCore, DATA_REPLY, MULTI_CONN_HELPERS, PreopenedDir, SFTP_READ_OVERHEAD,
    SFTP_WRITE_OVERHEAD, ServerFeatures, SessionGuard, SftpChannel, close_handle_nowait, metadata,
    poll_once, sftp_path, translate,
};
use crate::{
    BulkRemote, DirPin, Entry, Error, ErrorKind, Metadata, Onto, PendingDir, RemotePath, Result,
    error::deadline, remote::temporary_name, session::sanitize_entries,
};

/// Files up to this size fit in a single OpenSSH SFTP read/write packet (256 KiB) and are
/// transferred through the multiplexed small-file pipeline.
const SMALL_FILE_LIMIT: u64 = 256 * 1024;
/// SFTP channels opened on the primary transfer SSH connection, leaving headroom within OpenSSH's
/// default `MaxSessions 10` for concurrent edits and large-file transfers.
const PRIMARY_CHANNELS: usize = 4;
/// SFTP channels opened on each background helper SSH connection.
const HELPER_CHANNELS: usize = 4;
/// Start connecting background helper SSH sessions once this many bulk file ops have begun, so
/// small and medium folders (up to ~500 files, which saturate the primary connection's 4 channels
/// in a single wave) never waste SSH handshakes while very large folders still scale across
/// multiple TCP streams and server `sftp-server` processes.
const HELPER_TRIGGER_OPS: usize = 512;
/// Conservative per-channel open-handle limit when the server does not advertise `limits`.
const DEFAULT_HANDLES_PER_CHANNEL: usize = 32;
/// Upper bound per channel when the server advertises `open_handles`. 128 × 16 KiB matches
/// OpenSSH's 2 MiB per-channel window and allows 3–4 channels to hold 384–512 files in flight.
const MAX_HANDLES_PER_CHANNEL: usize = 128;
/// Concurrent handleless metadata/remove operations allowed per channel.
const STATELESS_OPS_PER_CHANNEL: usize = 256;
/// Initial and steady-state pipelined `SSH_FXP_READDIR` requests for streaming directory listing.
const READDIR_INITIAL: usize = 4;
const READDIR_PIPELINE: usize = 12;
/// Default read/write packet payload size when the server does not advertise `limits`.
const DEFAULT_CHUNK_LEN: usize = 32 * 1024;
/// Maximum in-flight small-file tasks exposed to callers; actual concurrency is paced by the
/// live channels' handle semaphores so helper channels are saturated as soon as they join.
const MAX_BULK_CONCURRENCY: usize = 1536;
/// Deadline for individual metadata or small-file network steps.
const STEP: Duration = Duration::from_secs(30);
const TIDY: Duration = Duration::from_secs(5);

/// Keeps a helper SSH connection and its session-wide helper permit alive while any channel on it
/// is still in the pool.
struct HelperGuard {
    _connection: Arc<Connection>,
    _permit: OwnedSemaphorePermit,
}

fn handles_for_features(features: ServerFeatures) -> usize {
    features
        .limits
        .and_then(|l| l.open_handles)
        .map(|h| (h.saturating_sub(8) as usize).clamp(4, MAX_HANDLES_PER_CHANNEL))
        .unwrap_or(DEFAULT_HANDLES_PER_CHANNEL)
}

struct BulkChannel {
    raw: Arc<RawSftpSession>,
    guard: Arc<SessionGuard>,
    connection: Arc<Connection>,
    features: watch::Receiver<Option<ServerFeatures>>,
    init: watch::Receiver<Option<Result<()>>>,
    preopened_dir: StdMutex<Option<PreopenedDir>>,
    load: Load,
    dead: AtomicBool,
    _helper: Option<Arc<HelperGuard>>,
}

impl Channel for BulkChannel {
    fn is_live(&self) -> bool {
        !self.dead.load(Ordering::Relaxed)
            && !self.connection.is_closed()
            && self.init_error().is_none()
    }

    fn is_ready(&self) -> bool {
        self.init.borrow().is_some()
    }

    fn load(&self) -> &Load {
        &self.load
    }
}

impl BulkChannel {
    fn from_sftp(channel: SftpChannel, helper: Option<Arc<HelperGuard>>) -> Arc<Self> {
        let preopened = channel.preopened_dir.lock().unwrap().take();
        let features_val = channel.features();
        let raw = channel.raw.clone();
        let guard = channel.guard.clone();
        let connection = channel.connection.clone();
        let features = channel.features.clone();
        let init = channel.init.clone();
        drop(channel);
        raw.set_timeout(DATA_REPLY);
        let handles_per_channel = handles_for_features(features_val);
        Arc::new(Self {
            raw,
            guard,
            connection,
            features,
            init,
            preopened_dir: StdMutex::new(preopened),
            load: Load::new(handles_per_channel, STATELESS_OPS_PER_CHANNEL),
            dead: AtomicBool::new(false),
            _helper: helper,
        })
    }

    fn features(&self) -> ServerFeatures {
        self.features
            .borrow()
            .unwrap_or_else(|| ServerFeatures::default_for(SftpConfig::default().max_packet_len))
    }

    fn init_error(&self) -> Option<Error> {
        match self.init.borrow().as_ref() {
            Some(Err(err)) => Some(err.clone()),
            _ => None,
        }
    }

    async fn ensure_init(&self) -> Result<()> {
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

    fn max_read_len(&self) -> u32 {
        let features = self.features();
        let default_packet = SftpConfig::default().max_packet_len as usize;
        let packet_cap = features
            .limits
            .and_then(|l| l.packet_len)
            .map_or(default_packet, |n| n.min(default_packet as u64) as usize);
        features
            .limits
            .and_then(|l| l.read_len)
            .map(|n| n.min(packet_cap.saturating_sub(SFTP_READ_OVERHEAD) as u64) as u32)
            .unwrap_or(DEFAULT_CHUNK_LEN as u32)
            .max(1)
    }

    fn max_write_len(&self) -> usize {
        let features = self.features();
        let default_packet = SftpConfig::default().max_packet_len as usize;
        let packet_cap = features
            .limits
            .and_then(|l| l.packet_len)
            .map_or(default_packet, |n| n.min(default_packet as u64) as usize);
        features
            .limits
            .and_then(|l| l.write_len)
            .map(|n| n.min(packet_cap.saturating_sub(SFTP_WRITE_OVERHEAD + 64) as u64) as usize)
            .unwrap_or(DEFAULT_CHUNK_LEN)
            .max(1)
    }

    fn has_preopened_dir(&self, path: &RemotePath) -> bool {
        self.preopened_dir.lock().unwrap().as_ref().is_some_and(|dir| &dir.path == path)
    }

    fn take_preopened_dir(&self, path: &RemotePath) -> Option<SftpHandle> {
        let mut slot = self.preopened_dir.lock().unwrap();
        if slot.as_ref().is_some_and(|dir| &dir.path == path) {
            return slot.take().map(|dir| dir.handle);
        }
        None
    }

    fn error(&self, path: &RemotePath, error: SftpError) -> Error {
        if let Some(init_err) = self.init_error() {
            return init_err;
        }
        translate(&self.connection, path, error)
    }

    /// Only tidies up, so it does not matter whether it works.
    async fn close_quietly(&self, handle: SftpHandle) {
        let _ = tokio::time::timeout(TIDY, self.raw.close(handle)).await;
    }

    /// Like [`close_quietly`](Self::close_quietly).
    async fn remove_quietly(&self, path: &RemotePath) {
        let _ = tokio::time::timeout(TIDY, self.raw.remove(sftp_path(path))).await;
    }
}

/// A temporary file, which is deleted if nobody gets to say what became of it because this was cancelled.
struct Leftover(Option<(Arc<BulkChannel>, RemotePath)>);

impl Drop for Leftover {
    fn drop(&mut self) {
        if let Some((channel, path)) = self.0.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(async move { channel.remove_quietly(&path).await });
        }
    }
}

impl Drop for BulkChannel {
    fn drop(&mut self) {
        if let Some(old) = self.preopened_dir.get_mut().unwrap().take() {
            let _ = close_handle_nowait(&self.raw, old.handle);
        }
    }
}

struct SftpDirPin {
    channel: Arc<BulkChannel>,
    confirmed: AtomicBool,
    notify: Notify,
}

pub(super) struct SftpBulk {
    core: Arc<ConnectorCore>,
    slots: Arc<Slots<BulkChannel>>,
    reconnect_lock: Mutex<()>,
    ops_started: AtomicUsize,
    next_mkdir_channel: AtomicUsize,
    helpers_spawned: Arc<AtomicBool>,
    crowded: watch::Receiver<Option<bool>>,
    cancel: CancellationToken,
}

impl Drop for SftpBulk {
    fn drop(&mut self) {
        self.cancel.cancel();
        let mut recycled = None;
        {
            let mut guard = self.slots.channels.write().unwrap();
            for ch in guard.drain(..) {
                if recycled.is_none()
                    && ch._helper.is_none()
                    && ch.is_live()
                    && ch.load.in_flight_count() == 0
                {
                    let preopened = ch.preopened_dir.lock().unwrap().take();
                    recycled = Some(SftpChannel::from_parts(
                        ch.raw.clone(),
                        ch.guard.clone(),
                        ch.connection.clone(),
                        ch.features.clone(),
                        ch.init.clone(),
                        preopened,
                    ));
                }
            }
        }
        if let Some(channel) = recycled {
            self.core.recycle_transfer_channel(channel);
        }
    }
}

fn spawn_limits_watcher(
    core: &Arc<ConnectorCore>,
    slots: &Arc<Slots<BulkChannel>>,
    cancel: &CancellationToken,
) {
    if core.features.borrow().is_some_and(|f| f.limits.is_some()) {
        return;
    }
    let mut rx = core.features.subscribe();
    let slots = slots.clone();
    let cancel = cancel.clone();
    tokio::spawn(async move {
        loop {
            let updated = tokio::select! {
                biased;
                () = cancel.cancelled() => return,
                res = rx.changed() => res.is_ok(),
            };
            if !updated {
                return;
            }
            let Some(features) = *rx.borrow() else { continue };
            if features.limits.is_none() {
                continue;
            }
            let cap = handles_for_features(features);
            let mut upgraded = false;
            {
                let pool = slots.channels.read().unwrap();
                for ch in pool.iter() {
                    upgraded |= ch.load.upgrade_handles(cap);
                }
            }
            if upgraded {
                slots.wake_all();
            }
            return;
        }
    });
}

/// If the server caps sessions below our target, leaves one session slot free for concurrent edits and
/// large-file leases when possible. If only 1 channel fit at all (e.g. `MaxSessions 1`), returns that
/// the pool is crowded, so large files run after it drops. `already_open` channels are not in `opened`.
fn leave_headroom<C>(opened: &mut Vec<C>, already_open: usize) -> bool {
    let count = already_open + opened.len();
    if count > 1 && count < PRIMARY_CHANNELS {
        opened.pop();
    }
    count <= 1
}

impl SftpBulk {
    pub(super) async fn open(core: Arc<ConnectorCore>) -> Result<Option<Self>> {
        let (connection, warm) = core.open_transfer_for_bulk().await?;
        let cancel = CancellationToken::new();
        let (slots, crowded) = if let Some(channel) = warm {
            let first = BulkChannel::from_sftp(channel, None);
            let slots = Arc::new(Slots::new(vec![first], MAX_BULK_CONCURRENCY));
            spawn_limits_watcher(&core, &slots, &cancel);
            let (crowded_tx, crowded_rx) = watch::channel(None);
            let core_bg = core.clone();
            let conn_bg = connection.clone();
            let slots_bg = slots.clone();
            let cancel_bg = cancel.clone();
            tokio::spawn(async move {
                let mut extra = tokio::select! {
                    biased;
                    () = cancel_bg.cancelled() => {
                        let _ = crowded_tx.send(Some(false));
                        return;
                    }
                    opened = open_channels(&core_bg, conn_bg.clone(), PRIMARY_CHANNELS - 1, None) => {
                        opened
                    }
                };
                if cancel_bg.is_cancelled() || conn_bg.is_closed() {
                    let _ = crowded_tx.send(Some(false));
                    return;
                }
                let crowded = leave_headroom(&mut extra, 1);
                if !extra.is_empty() {
                    let mut pool = slots_bg.channels.write().unwrap();
                    if !cancel_bg.is_cancelled()
                        && pool.iter().any(|c| c.is_live() && Arc::ptr_eq(&c.connection, &conn_bg))
                    {
                        pool.extend(extra);
                    }
                    drop(pool);
                    slots_bg.wake_all();
                }
                let _ = crowded_tx.send(Some(crowded));
            });
            (slots, crowded_rx)
        } else {
            let mut channels = open_channels(&core, connection, PRIMARY_CHANNELS, None).await;
            if channels.is_empty() {
                return Ok(None);
            }
            let (_, crowded_rx) = watch::channel(Some(leave_headroom(&mut channels, 0)));
            let slots = Arc::new(Slots::new(channels, MAX_BULK_CONCURRENCY));
            spawn_limits_watcher(&core, &slots, &cancel);
            (slots, crowded_rx)
        };
        Ok(Some(Self {
            core,
            slots,
            reconnect_lock: Mutex::new(()),
            ops_started: AtomicUsize::new(0),
            next_mkdir_channel: AtomicUsize::new(0),
            helpers_spawned: Arc::new(AtomicBool::new(false)),
            crowded,
            cancel,
        }))
    }

    /// Triggers background helper SSH connections once enough files are in flight so large folder
    /// transfers scale across multiple TCP connections and server `sftp-server` processes.
    fn maybe_spawn_helpers(&self) {
        let count = self.ops_started.fetch_add(1, Ordering::Relaxed) + 1;
        if count < HELPER_TRIGGER_OPS
            || self.slots.window() < 64
            || self.helpers_spawned.swap(true, Ordering::AcqRel)
        {
            return;
        }
        let core = self.core.clone();
        let slots = self.slots.clone();
        let cancel = self.cancel.clone();
        let helpers_spawned = self.helpers_spawned.clone();
        tokio::spawn(async move {
            let Some((settings, remembered, trusted)) = core.helper_snapshot().await else {
                return;
            };
            let permits = core.take_helper_permits(MULTI_CONN_HELPERS);
            if permits.is_empty() {
                helpers_spawned.store(false, Ordering::Release);
                return;
            }
            let tasks = permits.into_iter().map(|permit| {
                let core = core.clone();
                let settings = settings.clone();
                let remembered = remembered.clone();
                let trusted = trusted.clone();
                let slots = slots.clone();
                let cancel = cancel.clone();
                async move {
                    let conn = tokio::select! {
                        biased;
                        () = cancel.cancelled() => return,
                        conn = core.connect_helper(&settings, remembered, trusted) => {
                            let Some(conn) = conn else { return };
                            conn
                        }
                    };
                    if cancel.is_cancelled() {
                        return;
                    }
                    let guard =
                        Arc::new(HelperGuard { _connection: conn.clone(), _permit: permit });
                    let opened = tokio::select! {
                        biased;
                        () = cancel.cancelled() => return,
                        opened = open_channels(&core, conn, HELPER_CHANNELS, Some(guard)) => opened,
                    };
                    if opened.is_empty() || cancel.is_cancelled() {
                        return;
                    }
                    {
                        let mut pool = slots.channels.write().unwrap();
                        if !cancel.is_cancelled() {
                            pool.extend(opened);
                        }
                    }
                    slots.wake_all();
                }
            });
            join_all(tasks).await;
        });
    }

    async fn acquire_slot(&self, need: Need) -> Result<Slot<BulkChannel>> {
        loop {
            if let Some(slot) = self.slots.acquire(need).await {
                return Ok(slot);
            }
            self.reconnect().await?;
        }
    }

    async fn reconnect(&self) -> Result<()> {
        let _guard = self.reconnect_lock.lock().await;
        // Drop dead channels first so helper permits are released and dead connections are evicted.
        let mut evicted: Vec<Arc<Connection>> = Vec::new();
        {
            let mut pool = self.slots.channels.write().unwrap();
            pool.retain(|ch| {
                if ch.is_live() {
                    true
                } else {
                    if !evicted.iter().any(|c| Arc::ptr_eq(c, &ch.connection)) {
                        evicted.push(ch.connection.clone());
                    }
                    false
                }
            });
            if !evicted.is_empty() {
                // The connection may have closed without an operation noticing. Those still waiting
                // for its channels must find out even if reconnecting fails or is cancelled.
                self.slots.wake_all();
            }
            if !pool.is_empty() {
                return Ok(());
            }
        }
        for dead in evicted {
            self.core.drop_connection(&dead).await;
        }
        let connection = self.core.open_transfer_connection().await?;
        let fresh = open_channels(&self.core, connection, PRIMARY_CHANNELS, None).await;
        if fresh.is_empty() {
            return Err(Error::lost(text!("couldn't reopen SFTP channels")));
        }
        {
            let mut pool = self.slots.channels.write().unwrap();
            *pool = fresh;
        }
        self.helpers_spawned.store(false, Ordering::Release);
        self.slots.wake_all();
        Ok(())
    }

    fn mark_connection_dead(&self, failed: &BulkChannel) {
        let mut any = mark_connection_dead_in(&self.slots, &self.core, &failed.connection);
        if !failed.dead.swap(true, Ordering::Relaxed) {
            let _ = failed.raw.close_session();
            self.core.suspicions.fetch_add(1, Ordering::Relaxed);
            self.slots.wake_all();
            any = true;
        }
        if any {
            self.slots.shrink_window();
        }
    }

    fn handle_error(&self, channel: &BulkChannel, path: &RemotePath, error: SftpError) -> Error {
        let err = channel.error(path, error);
        if err.is_transient() {
            self.mark_connection_dead(channel);
        }
        err
    }

    fn handle_timeout(&self, channel: &BulkChannel, error: Error) -> Error {
        if error.is_transient() {
            self.mark_connection_dead(channel);
        }
        error
    }

    /// Writes `data` to an already-open handle, pipelining all chunks in parallel, and closes it.
    async fn write_and_close(
        &self,
        channel: &BulkChannel,
        path: &RemotePath,
        handle: SftpHandle,
        data: &[u8],
    ) -> Result<()> {
        channel.ensure_init().await?;
        let fifo = channel.features().fifo_pipeline;
        if fifo {
            // Verified single-threaded OpenSSH `sftp-server`: queue WRITE chunks and CLOSE in one
            // flight so both data durability and handle closure complete in a single RTT.
            return deadline(STEP, text_later!("uploading"), async {
                let mut acks = Vec::new();
                if !data.is_empty() {
                    let chunk_len = channel.max_write_len().max(1);
                    acks.reserve(data.len().div_ceil(chunk_len));
                    let mut offset = 0u64;
                    for chunk in data.chunks(chunk_len) {
                        match channel.raw.write_nowait(handle.as_bytes(), offset, chunk) {
                            Ok(pending) => {
                                acks.push(pending);
                                offset += chunk.len() as u64;
                            }
                            Err(e) => {
                                let err = self.handle_error(channel, path, e);
                                channel.close_quietly(handle).await;
                                return Err(err);
                            }
                        }
                    }
                }
                let raw = channel.raw.clone();
                let mut close_fut = Box::pin(async move { raw.close(handle).await });
                let close_first = poll_once(&mut close_fut);
                let mut first_err: Option<Error> = None;
                for ack in acks {
                    if let Err(e) = ack.await {
                        let err = self.handle_error(channel, path, e);
                        first_err.get_or_insert(err);
                    }
                }
                let close_res = match close_first {
                    Some(res) => res,
                    None => close_fut.await,
                };
                if let Err(e) = close_res {
                    let err = self.handle_error(channel, path, e);
                    first_err.get_or_insert(err);
                }
                match first_err {
                    Some(err) => Err(err),
                    None => Ok(()),
                }
            })
            .await
            .map_err(|e| self.handle_timeout(channel, e));
        }

        let write_result = deadline(STEP, text_later!("uploading"), async {
            if !data.is_empty() {
                let chunk_len = channel.max_write_len().max(1);
                let mut acks = Vec::with_capacity(data.len().div_ceil(chunk_len));
                let mut offset = 0u64;
                for chunk in data.chunks(chunk_len) {
                    let pending = channel
                        .raw
                        .write_nowait(handle.as_bytes(), offset, chunk)
                        .map_err(|e| self.handle_error(channel, path, e))?;
                    acks.push(pending);
                    offset += chunk.len() as u64;
                }
                for ack in acks {
                    ack.await.map_err(|e| self.handle_error(channel, path, e))?;
                }
            }
            Ok(())
        })
        .await;
        if let Err(error) = write_result {
            channel.close_quietly(handle).await;
            return Err(self.handle_timeout(channel, error));
        }
        deadline(STEP, text_later!("finishing the upload"), async {
            channel.raw.close(handle).await.map_err(|e| self.handle_error(channel, path, e))?;
            Ok(())
        })
        .await
        .map_err(|e| self.handle_timeout(channel, e))
    }

    /// Acquires a slot preferring `pin`'s FIFO channel while its parent `mkdir` is still in flight.
    async fn acquire_for_write(&self, pin: Option<&DirPin>) -> Result<Slot<BulkChannel>> {
        if let Some(pin) = pin.and_then(|p| p.downcast_ref::<SftpDirPin>()) {
            while !pin.confirmed.load(Ordering::Acquire) {
                if let Some(slot) = self.slots.try_acquire_on(&pin.channel, Need::Handle) {
                    return Ok(slot);
                }
                if !pin.channel.is_live() {
                    break;
                }
                let notified = pin.notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if pin.confirmed.load(Ordering::Acquire) {
                    break;
                }
                tokio::select! {
                    biased;
                    () = notified => {}
                    slot = self.slots.acquire_on(&pin.channel, Need::Handle) => {
                        if let Some(slot) = slot {
                            return Ok(slot);
                        }
                        break;
                    }
                }
            }
        }
        self.acquire_slot(Need::Handle).await
    }

    /// The same for a file that was just created under its real name.
    async fn write_new(
        &self,
        channel: &BulkChannel,
        path: &RemotePath,
        handle: SftpHandle,
        data: &[u8],
    ) -> Result<()> {
        let result = self.write_and_close(channel, path, handle, data).await;
        if result.as_ref().is_err_and(|error| !error.is_transient()) {
            // Half a file is worse than none.
            channel.remove_quietly(path).await;
        }
        result
    }
}

async fn open_channels(
    core: &Arc<ConnectorCore>,
    connection: Arc<Connection>,
    target: usize,
    helper: Option<Arc<HelperGuard>>,
) -> Vec<Arc<BulkChannel>> {
    let opened = join_all((0..target).map(|_| {
        let conn = connection.clone();
        let core = core.clone();
        let helper = helper.clone();
        async move {
            let started = std::time::Instant::now();
            let channel = conn.handle.channel_open_session().await.ok()?;
            conn.record_rtt(started.elapsed());
            channel.request_subsystem(false, "sftp").await.ok()?;
            let sftp = if conn.is_openssh {
                SftpChannel::init_pipelined(channel.into_stream(), conn, &core)
            } else {
                tokio::time::timeout(
                    STEP,
                    SftpChannel::init_stream(channel.into_stream(), conn, Some(&core)),
                )
                .await
                .ok()?
                .ok()?
            };
            Some(BulkChannel::from_sftp(sftp, helper))
        }
    }))
    .await;

    opened.into_iter().flatten().collect()
}

#[async_trait]
impl BulkRemote for SftpBulk {
    fn concurrency(&self) -> usize {
        MAX_BULK_CONCURRENCY
    }

    fn small_file_limit(&self) -> u64 {
        SMALL_FILE_LIMIT
    }

    async fn is_crowded(&self) -> bool {
        let mut rx = self.crowded.clone();
        rx.wait_for(Option::is_some).await.ok().and_then(|v| *v).unwrap_or(false)
    }

    async fn list_stream(
        &self,
        dir: &RemotePath,
        on_batch: &mut (dyn FnMut(Vec<Entry>) + Send),
    ) -> Result<()> {
        let preopened_ch = {
            let pool = self.slots.channels.read().unwrap();
            pool.iter().find(|ch| ch.is_live() && ch.has_preopened_dir(dir)).cloned()
        };
        let (slot, preopened_handle) = if let Some(ch) = preopened_ch {
            match self.slots.acquire_on(&ch, Need::Listing).await {
                Some(slot) => {
                    let handle = slot.channel.take_preopened_dir(dir);
                    (slot, handle)
                }
                None => (self.acquire_slot(Need::Listing).await?, None),
            }
        } else {
            (self.acquire_slot(Need::Listing).await?, None)
        };
        let ch = &slot.channel;
        let handle = match preopened_handle {
            Some(handle) => handle,
            None => {
                deadline(STEP, text_later!("opening a folder"), async {
                    ch.raw.opendir(sftp_path(dir)).await.map_err(|e| self.handle_error(ch, dir, e))
                })
                .await
                .map_err(|e| self.handle_timeout(ch, e))?
                .handle
            }
        };

        let mut emit = |name: russh_sftp::protocol::Name| {
            let mut batch: Vec<Entry> = name
                .files
                .into_iter()
                .map(|f| Entry { name: f.filename.into_bytes(), metadata: metadata(&f.attrs) })
                .collect();
            sanitize_entries(&mut batch);
            if !batch.is_empty() {
                on_batch(batch);
            }
        };

        // `READDIR_INITIAL` requests at once are enough for a small folder to take one round trip.
        // `FuturesOrdered` yields replies in request order, so the first EOF is authoritative.
        let next_readdir = || {
            let raw = ch.raw.clone();
            let h = handle.clone();
            async move { raw.readdir(h).await }
        };
        let mut inflight = FuturesOrdered::new();
        for _ in 0..READDIR_INITIAL {
            inflight.push_back(next_readdir());
        }

        let mut target_pipeline = READDIR_INITIAL;
        let mut failed: Option<Error> = None;
        while let Some(res) = tokio::time::timeout(STEP, inflight.next())
            .await
            .unwrap_or(Some(Err(SftpError::Timeout)))
        {
            match res {
                Ok(name) => {
                    let count = name.files.len();
                    emit(name);
                    if count >= 32 {
                        target_pipeline = READDIR_PIPELINE;
                        while inflight.len() < target_pipeline {
                            inflight.push_back(next_readdir());
                        }
                    } else if inflight.len() <= 1 {
                        while inflight.len() < target_pipeline {
                            inflight.push_back(next_readdir());
                        }
                    }
                }
                Err(SftpError::Status(s)) if s.status_code == StatusCode::Eof => {
                    break;
                }
                Err(error) => {
                    failed = Some(self.handle_error(ch, dir, error));
                    break;
                }
            }
        }
        drop(inflight);
        if failed.is_none() {
            if !close_handle_nowait(&ch.raw, handle) {
                self.mark_connection_dead(ch);
            }
        } else {
            ch.close_quietly(handle).await;
        }
        match failed {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    async fn stat(&self, path: &RemotePath) -> Result<Metadata> {
        let slot = self.acquire_slot(Need::Stateless).await?;
        let ch = &slot.channel;
        let attrs = deadline(STEP, text_later!("looking up a file"), async {
            ch.raw.lstat(sftp_path(path)).await.map_err(|e| self.handle_error(ch, path, e))
        })
        .await
        .map_err(|e| self.handle_timeout(ch, e))?
        .attrs;
        Ok(metadata(&attrs))
    }

    async fn follow(&self, path: &RemotePath) -> Result<Metadata> {
        let slot = self.acquire_slot(Need::Stateless).await?;
        let ch = &slot.channel;
        let attrs = deadline(STEP, text_later!("looking up a file"), async {
            ch.raw.stat(sftp_path(path)).await.map_err(|e| self.handle_error(ch, path, e))
        })
        .await
        .map_err(|e| self.handle_timeout(ch, e))?
        .attrs;
        Ok(metadata(&attrs))
    }

    async fn read_small(&self, path: &RemotePath, expected_size: Option<u64>) -> Result<Vec<u8>> {
        if expected_size.is_some_and(|size| size > SMALL_FILE_LIMIT) {
            return Err(too_large(path));
        }
        self.maybe_spawn_helpers();
        let slot = self.acquire_slot(Need::Handle).await?;
        let ch = &slot.channel;

        let handle = deadline(STEP, text_later!("opening the file"), async {
            ch.raw
                .open(sftp_path(path), OpenFlags::READ, FileAttributes::empty())
                .await
                .map_err(|e| self.handle_error(ch, path, e))
        })
        .await
        .map_err(|e| self.handle_timeout(ch, e))?
        .handle;
        ch.ensure_init().await?;

        let chunk = u64::from(ch.max_read_len().max(1));
        let read_result: Result<Vec<u8>> = deadline(STEP, text_later!("downloading"), async {
            match expected_size {
                Some(size) if size < chunk => {
                    // Request 1 extra byte so we also detect files that grew between listing and
                    // opening without adding an extra EOF round trip. If it was empty, there is no
                    // telling how much there is now.
                    let want = if size == 0 { chunk.min(4096) } else { size + 1 };
                    match ch.raw.read(handle.clone(), 0, want as u32).await {
                        Ok(pkt) if pkt.data.len() as u64 == size => Ok(pkt.data),
                        Ok(pkt) if pkt.data.is_empty() => Ok(Vec::new()),
                        Ok(pkt) => {
                            let mut data = pkt.data;
                            read_rest(ch, &handle, path, &mut data, chunk).await?;
                            Ok(data)
                        }
                        Err(SftpError::Status(s)) if s.status_code == StatusCode::Eof => {
                            Ok(Vec::new())
                        }
                        Err(e) => Err(self.handle_error(ch, path, e)),
                    }
                }
                Some(size) => {
                    // All chunks at once, which takes one round trip. Again, this asks for 1 extra byte.
                    let want = size + 1;
                    let mut offsets = Vec::new();
                    let mut off = 0u64;
                    while off < want {
                        let len = (want - off).min(chunk) as u32;
                        offsets.push((off, len));
                        off += u64::from(len);
                    }
                    let reads = offsets.iter().map(|&(off, len)| {
                        let raw = ch.raw.clone();
                        let h = handle.clone();
                        async move {
                            match raw.read(h, off, len).await {
                                Ok(pkt) => Ok(Some(pkt.data)),
                                Err(SftpError::Status(s)) if s.status_code == StatusCode::Eof => {
                                    Ok(None)
                                }
                                Err(e) => Err(e),
                            }
                        }
                    });
                    let parts =
                        try_join_all(reads).await.map_err(|e| self.handle_error(ch, path, e))?;
                    let mut data = Vec::with_capacity(want as usize);
                    for ((_, expected_len), part) in offsets.into_iter().zip(parts) {
                        let bytes = part.unwrap_or_default();
                        data.extend_from_slice(&bytes);
                        if bytes.len() < expected_len as usize {
                            break;
                        }
                    }
                    // Exactly the extra byte is missing if the file is still what was listed.
                    if data.len() as u64 != size {
                        read_rest(ch, &handle, path, &mut data, chunk).await?;
                    }
                    Ok(data)
                }
                None => {
                    let mut data = Vec::new();
                    read_rest(ch, &handle, path, &mut data, chunk).await?;
                    Ok(data)
                }
            }
        })
        .await;

        match read_result {
            Ok(data) => {
                // A move can delete the source on another channel as soon as this returns.
                // On Windows that fails while the read handle is still open.
                if ch.connection.is_windows_openssh {
                    deadline(STEP, text_later!("finishing the download"), async {
                        ch.raw.close(handle).await.map_err(|e| self.handle_error(ch, path, e))
                    })
                    .await
                    .map_err(|e| self.handle_timeout(ch, e))?;
                } else if !close_handle_nowait(&ch.raw, handle) {
                    self.mark_connection_dead(ch);
                }
                drop(slot);
                self.slots.grow_window();
                Ok(data)
            }
            Err(error) => {
                ch.close_quietly(handle).await;
                Err(self.handle_timeout(ch, error))
            }
        }
    }

    async fn make_dir(&self, path: &RemotePath) -> Result<()> {
        let slot = self.acquire_slot(Need::Stateless).await?;
        let ch = &slot.channel;
        deadline(STEP, text_later!("creating a folder"), async {
            match ch.raw.mkdir(sftp_path(path), FileAttributes::empty()).await {
                Ok(_) => Ok(()),
                Err(error) => {
                    let err = self.handle_error(ch, path, error);
                    if err.kind == ErrorKind::Server && ch.raw.lstat(sftp_path(path)).await.is_ok()
                    {
                        return Err(Error::already_exists(path));
                    }
                    Err(err)
                }
            }
        })
        .await
        .map_err(|e| self.handle_timeout(ch, e))
    }

    fn queue_make_dir(&self, path: &RemotePath, parent: Option<&DirPin>) -> Option<PendingDir> {
        if !self.core.features.borrow().is_some_and(|f| f.fifo_pipeline) {
            return None;
        }
        let ch = parent
            .and_then(|p| p.downcast_ref::<SftpDirPin>())
            .filter(|p| p.channel.is_live())
            .map(|p| p.channel.clone())
            .or_else(|| {
                let pool = self.slots.channels.read().unwrap();
                let live: Vec<_> = pool.iter().filter(|c| c.is_live()).cloned().collect();
                if live.is_empty() {
                    return None;
                }
                let idx = self.next_mkdir_channel.fetch_add(1, Ordering::Relaxed) % live.len();
                Some(live[idx].clone())
            })?;

        let raw = ch.raw.clone();
        let sftp_p = sftp_path(path);
        let mut mkdir_fut =
            Box::pin(async move { raw.mkdir(sftp_p, FileAttributes::empty()).await });
        // Synchronously enqueue SSH_FXP_MKDIR onto `ch.raw`'s FIFO write queue before returning,
        // so child `mkdir` and `open` requests on the same channel arrive strictly behind it.
        let first = poll_once(&mut mkdir_fut);

        let pin = Arc::new(SftpDirPin {
            channel: ch.clone(),
            confirmed: AtomicBool::new(false),
            notify: Notify::new(),
        });
        let pin_done = pin.clone();
        let slots = self.slots.clone();
        let core = self.core.clone();
        let path_owned = path.clone();

        let done = Box::pin(async move {
            let res = deadline(STEP, text_later!("creating a folder"), async {
                let outcome = match first {
                    Some(res) => res,
                    None => mkdir_fut.await,
                };
                match outcome {
                    Ok(_) => Ok(()),
                    Err(error) => {
                        let err = ch.error(&path_owned, error);
                        if err.kind == ErrorKind::Server
                            && ch.raw.lstat(sftp_path(&path_owned)).await.is_ok()
                        {
                            return Err(Error::already_exists(&path_owned));
                        }
                        Err(err)
                    }
                }
            })
            .await;
            if let Err(ref err) = res
                && err.is_transient()
                && (mark_connection_dead_in(&slots, &core, &ch.connection)
                    || !ch.dead.swap(true, Ordering::Relaxed))
            {
                let _ = ch.raw.close_session();
                slots.wake_all();
                slots.shrink_window();
            }
            pin_done.confirmed.store(true, Ordering::Release);
            pin_done.notify.notify_waiters();
            res
        });

        Some(PendingDir { pin, done })
    }

    async fn write_small(&self, path: &RemotePath, data: &[u8], onto: Onto) -> Result<bool> {
        self.write_small_pinned(path, data, onto, None).await
    }

    async fn write_small_pinned(
        &self,
        path: &RemotePath,
        data: &[u8],
        onto: Onto,
        pin: Option<&DirPin>,
    ) -> Result<bool> {
        self.maybe_spawn_helpers();
        let slot = self.acquire_for_write(pin).await?;
        let ch = &slot.channel;

        if onto == Onto::FreshFolder {
            let flags = OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNCATE;
            let handle = deadline(STEP, text_later!("opening the file"), async {
                ch.raw
                    .open(sftp_path(path), flags, FileAttributes::empty())
                    .await
                    .map_err(|e| self.handle_error(ch, path, e))
            })
            .await
            .map_err(|e| self.handle_timeout(ch, e))?
            .handle;
            self.write_new(ch, path, handle, data).await?;
            self.slots.grow_window();
            return Ok(true);
        }

        // The folder was there before. Most files in it are new all the same, and creating them only if
        // they do not exist takes the same round trips as in a new folder.
        let excl_flags = OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE;
        let open_res = deadline(STEP, text_later!("opening the file"), async {
            match ch.raw.open(sftp_path(path), excl_flags, FileAttributes::empty()).await {
                Ok(opened) => Ok(Some(opened.handle)),
                Err(error) => {
                    let err = self.handle_error(ch, path, error);
                    if err.is_transient()
                        || matches!(err.kind, ErrorKind::PermissionDenied | ErrorKind::NotFound)
                    {
                        Err(err)
                    } else {
                        Ok(None)
                    }
                }
            }
        })
        .await
        .map_err(|e| self.handle_timeout(ch, e))?;

        if let Some(handle) = open_res {
            self.write_new(ch, path, handle, data).await?;
            self.slots.grow_window();
            return Ok(true);
        }

        // Something already exists at `path`. If it is a plain regular file on a server with
        // `posix-rename`, replace it atomically on this multiplexed channel while keeping its mode.
        ch.ensure_init().await?;
        if onto == Onto::Nothing || !ch.features().posix_rename {
            return Ok(false);
        }
        let attrs = deadline(STEP, text_later!("looking up the file"), async {
            match ch.raw.lstat(sftp_path(path)).await {
                Ok(attrs) => Ok(Some(attrs.attrs)),
                Err(SftpError::Status(s)) if s.status_code == StatusCode::NoSuchFile => Ok(None),
                Err(e) => Err(self.handle_error(ch, path, e)),
            }
        })
        .await
        .map_err(|e| self.handle_timeout(ch, e))?;

        let Some(original) = attrs else {
            return Ok(false);
        };
        if original.file_type() != FileType::File {
            // Symlinks or directories fall back to the full upload path.
            return Ok(false);
        }

        let temp = path.sibling(temporary_name(path, "upload"));
        let mode = original.permissions.map(|m| m & 0o7777);
        let mut leftover = Leftover(Some((slot.channel.clone(), temp.clone())));
        let temp_attrs = FileAttributes { permissions: mode, ..FileAttributes::empty() };
        let temp_flags = OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNCATE;
        let temp_open = deadline(STEP, text_later!("preparing the upload"), async {
            match ch.raw.open(sftp_path(&temp), temp_flags, temp_attrs).await {
                Ok(opened) => Ok(Some(opened.handle)),
                Err(error) => {
                    let err = self.handle_error(ch, &temp, error);
                    if err.is_transient() {
                        Err(err)
                    } else {
                        // E.g. read-only parent folder: let `upload` overwrite in place.
                        Ok(None)
                    }
                }
            }
        })
        .await
        .map_err(|e| self.handle_timeout(ch, e))?;

        let Some(handle) = temp_open else {
            leftover.0 = None;
            return Ok(false);
        };

        let mut open_handle = Some(handle);
        let finish_temp = async {
            let h = open_handle.as_ref().expect("open").clone();
            // Check owner/mode match and reproduce permissions if needed (umask may have masked mode).
            if let Some(target_mode) = mode {
                let current = deadline(STEP, text_later!("preparing the upload"), async {
                    ch.raw.fstat(h.clone()).await.map_err(|e| self.handle_error(ch, &temp, e))
                })
                .await
                .map_err(|e| self.handle_timeout(ch, e))?
                .attrs;
                let owner_differs = original
                    .uid
                    .zip(original.gid)
                    .is_some_and(|orig_owner| current.uid.zip(current.gid) != Some(orig_owner));
                if owner_differs {
                    return Ok(false);
                }
                if current.permissions.map(|m| m & 0o7777) != Some(target_mode) {
                    let set = deadline(STEP, text_later!("preparing the upload"), async {
                        ch.raw
                            .fsetstat(
                                h.clone(),
                                FileAttributes {
                                    permissions: Some(target_mode),
                                    ..FileAttributes::empty()
                                },
                            )
                            .await
                            .map_err(|e| self.handle_error(ch, &temp, e))
                    })
                    .await
                    .map_err(|e| self.handle_timeout(ch, e));
                    if let Err(err) = set {
                        if err.is_transient() {
                            return Err(err);
                        }
                        return Ok(false);
                    }
                }
            }
            let h = open_handle.take().expect("open");
            self.write_and_close(ch, &temp, h, data).await?;
            deadline(STEP, text_later!("replacing the file"), async {
                ch.raw
                    .posix_rename(sftp_path(&temp), sftp_path(path))
                    .await
                    .map_err(|e| self.handle_error(ch, path, e))?;
                Ok(true)
            })
            .await
            .map_err(|e| self.handle_timeout(ch, e))
        };

        let result = finish_temp.await;
        if !matches!(result, Ok(true)) {
            if let Some(h) = open_handle.take() {
                ch.close_quietly(h).await;
            }
            ch.remove_quietly(&temp).await;
        }
        leftover.0 = None;
        result
    }

    async fn remove_file(&self, path: &RemotePath) -> Result<()> {
        self.maybe_spawn_helpers();
        let slot = self.acquire_slot(Need::Stateless).await?;
        let ch = &slot.channel;
        deadline(STEP, text_later!("deleting a file"), async {
            ch.raw.remove(sftp_path(path)).await.map_err(|e| self.handle_error(ch, path, e))?;
            Ok(())
        })
        .await
        .map_err(|e| self.handle_timeout(ch, e))
    }

    async fn remove_dir(&self, path: &RemotePath) -> Result<()> {
        let slot = self.acquire_slot(Need::Stateless).await?;
        let ch = &slot.channel;
        deadline(STEP, text_later!("deleting a folder"), async {
            match ch.raw.rmdir(sftp_path(path)).await {
                Ok(_) => Ok(()),
                Err(error) => {
                    let err = self.handle_error(ch, path, error);
                    if err.kind == ErrorKind::Server {
                        let mut non_empty = false;
                        if let Ok(opened) = ch.raw.opendir(sftp_path(path)).await {
                            if let Ok(name) = ch.raw.readdir(opened.handle.clone()).await {
                                non_empty = name
                                    .files
                                    .iter()
                                    .any(|f| !matches!(f.filename.as_bytes(), b"" | b"." | b".."));
                            }
                            let _ = ch.raw.close(opened.handle).await;
                        }
                        if non_empty {
                            return Err(Error::not_empty(path));
                        }
                    }
                    Err(err)
                }
            }
        })
        .await
        .map_err(|e| self.handle_timeout(ch, e))
    }
}

/// Marks every channel sharing `connection` as dead so retries never waste attempts on dead
/// sibling channels of the same dropped SSH connection.
fn mark_connection_dead_in(
    slots: &Slots<BulkChannel>,
    core: &ConnectorCore,
    connection: &Arc<Connection>,
) -> bool {
    let mut any = false;
    {
        let pool = slots.channels.read().unwrap();
        for ch in pool.iter() {
            if Arc::ptr_eq(&ch.connection, connection) && !ch.dead.swap(true, Ordering::Relaxed) {
                let _ = ch.raw.close_session();
                any = true;
            }
        }
    }
    if any {
        core.suspicions.fetch_add(1, Ordering::Relaxed);
        slots.wake_all();
    }
    any
}

fn too_large(path: &RemotePath) -> Error {
    Error::new(
        ErrorKind::TooLarge,
        text!("{path} is larger than {limit} bytes", limit = SMALL_FILE_LIMIT),
    )
}

/// Appends everything after `data` up to the end of the file, unless that makes it too large.
async fn read_rest(
    ch: &BulkChannel,
    handle: &SftpHandle,
    path: &RemotePath,
    data: &mut Vec<u8>,
    chunk: u64,
) -> Result<()> {
    loop {
        let len = data.len() as u64;
        if len > SMALL_FILE_LIMIT {
            return Err(too_large(path));
        }
        // One byte more than allowed is enough to know.
        let want = (SMALL_FILE_LIMIT + 1 - len).min(chunk) as u32;
        match ch.raw.read(handle.clone(), len, want).await {
            Ok(pkt) if pkt.data.is_empty() => return Ok(()),
            Ok(pkt) => data.extend_from_slice(&pkt.data),
            Err(SftpError::Status(s)) if s.status_code == StatusCode::Eof => return Ok(()),
            Err(e) => return Err(ch.error(path, e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_slot_stays_free_unless_there_is_only_one() {
        // How many channels fit, how many of them to keep, and whether that is crowded.
        for (fit, kept, is_crowded) in [(1, 1, true), (2, 1, false), (3, 2, false), (4, 4, false)] {
            for already_open in [0, 1] {
                let mut opened = vec![(); fit - already_open];
                assert_eq!(leave_headroom(&mut opened, already_open), is_crowded, "{fit}");
                assert_eq!(opened.len() + already_open, kept, "{fit}, {already_open} open");
            }
        }
    }
}
