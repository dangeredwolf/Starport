//! How much happens at once, and trying again when it fails.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use futures_util::{StreamExt, TryStreamExt, stream};
use tokio::sync::mpsc;

use crate::{
    BulkRemote, Metadata, RemotePath, Result, Session,
    transfer::{Patience, retry},
};

/// A short reply can be a changed source or a truncated response. Either way,
/// recheck the source and use the streaming transfer before saving anything.
pub(super) async fn read_exact_small(
    bulk: &dyn BulkRemote,
    path: &RemotePath,
    size: u64,
) -> Result<Vec<u8>> {
    let data = bulk.read_small(path, Some(size)).await?;
    if data.len() as u64 != size {
        return Err(crate::Error::new(
            crate::ErrorKind::RemoteChanged,
            starport_text::text!("{path} changed while it was being copied"),
        ));
    }
    Ok(data)
}

/// Caps concurrent blocking local filesystem reads/writes during bulk transfers so we saturate
/// SSDs without spinning up hundreds of OS threads.
pub(super) const LOCAL_DISK_CONCURRENCY: usize = 16;
/// Bounds total in-memory small-file buffers (in KiB) across all concurrent bulk tasks so memory
/// stays small even on mobile platforms.
pub(super) const SMALL_MEM_BUDGET_KIB: usize = 16 * 1024;
/// Concurrent directory listings when walking remote trees with a multiplexed bulk worker.
pub(super) const BULK_DIR_LIST_CONCURRENCY: usize = 16;
/// Concurrent remote `mkdir` calls when creating folders during bulk uploads.
pub(super) const BULK_MKDIR_CONCURRENCY: usize = 32;

/// Works through queued jobs while they are still being discovered, up to `concurrency` at a time.
pub(super) async fn work<J, F: Future<Output = Result<()>>>(
    concurrency: usize,
    mut jobs: mpsc::UnboundedReceiver<J>,
    copy: impl Fn(J) -> F,
) -> Result<()> {
    stream::poll_fn(|cx| jobs.poll_recv(cx))
        .map(Ok)
        .try_for_each_concurrent(concurrency.max(1), copy)
        .await
}

pub(super) fn budget_kib(size: u64) -> u32 {
    size.div_ceil(1024).clamp(1, SMALL_MEM_BUDGET_KIB as u64) as u32
}

/// Retries a bulk small-file operation while forgiving transient cuts as long as the tree as a
/// whole is still making forward progress (`progress` advances).
pub(super) async fn retry_bulk<T, F: Future<Output = Result<T>>>(
    session: &Session,
    progress: &AtomicU64,
    operation: impl Fn() -> F,
) -> Result<T> {
    let mut patience = Patience::new(session);
    loop {
        match operation().await {
            Ok(value) => return Ok(value),
            Err(error) => {
                session.note(&error);
                patience.after(error, progress.load(Relaxed)).await?;
            }
        }
    }
}

/// Describes what `path` leads to.
pub(super) async fn follow(
    session: &Session,
    bulk: Option<&dyn BulkRemote>,
    path: &RemotePath,
) -> Result<Metadata> {
    match bulk {
        Some(bulk) => retry(session, || bulk.follow(path)).await,
        None => retry(session, || session.follow(path)).await,
    }
}
