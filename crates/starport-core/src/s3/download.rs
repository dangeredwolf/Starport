//! Single-round-trip and parallel range downloads for S3.

use std::{
    collections::{HashMap, VecDeque},
    io,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, SystemTime},
};

use futures_util::{FutureExt, future::join_all};
use hyper::{
    Method, Response, StatusCode,
    body::{Body, Incoming},
    header::{CONTENT_LENGTH, CONTENT_RANGE, ETAG, LAST_MODIFIED},
};
use starport_text::text;
use tokio::sync::OwnedSemaphorePermit;
use tokio_util::sync::CancellationToken;

use super::{
    ConnectorInner,
    bulk::{BULK_PREWARM, S3Bulk},
    http::{Client, MAX_LARGE_WORKERS, Place, Request, read_bytes},
    xml::Listing,
};
use crate::{
    BulkRemote, DirectDownload, EntryKind, Error, ErrorKind, Existing, Progress, RemotePath,
    Result, Session, Trail,
    error::deadline,
    http::{REPLY, date},
    transfer::{PartFile, Patience, commit_download, stage_download},
};

const MIB: u64 = 1 << 20;
/// Range size for chunked parallel downloads. Also used for the initial probing `GET`.
const RANGE_CHUNK: u64 = 8 * MIB;
/// Maximum concurrent range requests for a single large file (bounded by `Shared::large_slots`).
const MAX_WORKERS: usize = MAX_LARGE_WORKERS;
/// Read buffer per worker (8 * 512 KiB = 4 MiB maximum buffered RAM).
const BUF_SIZE: usize = 512 * 1024;
/// Body stall deadline per frame.
const STALL: Duration = Duration::from_secs(30);

/// Parses `Content-Range: bytes START-END/TOTAL`.
fn parse_content_range(value: &str) -> Option<(u64, u64, u64)> {
    let rest = value.trim().strip_prefix("bytes ")?;
    let (range, total) = rest.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let (start, end, total) = (start.parse().ok()?, end.parse().ok()?, total.parse().ok()?);
    (start <= end && end < total).then_some((start, end, total))
}

fn strong_etag(headers: &hyper::HeaderMap) -> Option<String> {
    headers.get(ETAG)?.to_str().ok().filter(|tag| !tag.starts_with("W/")).map(ToOwned::to_owned)
}

fn last_modified(headers: &hyper::HeaderMap) -> Option<SystemTime> {
    headers.get(LAST_MODIFIED)?.to_str().ok().and_then(date)
}

fn content_length(headers: &hyper::HeaderMap) -> Option<u64> {
    headers.get(CONTENT_LENGTH)?.to_str().ok()?.parse().ok()
}

#[cfg(unix)]
fn write_all_at(file: &std::fs::File, mut data: &[u8], mut offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    while !data.is_empty() {
        let written = file.write_at(data, offset)?;
        if written == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "failed to write whole buffer"));
        }
        data = &data[written..];
        offset += written as u64;
    }
    Ok(())
}

#[cfg(windows)]
fn write_all_at(file: &std::fs::File, mut data: &[u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !data.is_empty() {
        let written = file.seek_write(data, offset)?;
        if written == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "failed to write whole buffer"));
        }
        data = &data[written..];
        offset += written as u64;
    }
    Ok(())
}

/// Downloads a single object in one round trip (small files) or parallel `Range` requests with
/// `If-Match` (large files), or probes a directory and caches its first listing page.
#[allow(clippy::too_many_arguments)]
pub(super) async fn download_direct(
    inner: &Arc<ConnectorInner>,
    session: &Session,
    remote: &RemotePath,
    selected: Option<EntryKind>,
    local: &Path,
    existing: Existing,
    sync_to_disk: bool,
    trail: Option<&Trail>,
    progress: &(dyn Fn(Progress) + Send + Sync),
) -> Result<DirectDownload> {
    let place = Place::new(remote);
    if place.key.is_empty() {
        return Ok(DirectDownload::Fallback);
    }
    if selected == Some(EntryKind::Directory) {
        return probe_directory(inner, session, remote, &place).await;
    }

    let mut patience = Patience::new(session);
    loop {
        let result = attempt_download(
            inner,
            session,
            remote,
            &place,
            selected,
            local,
            existing,
            sync_to_disk,
            trail,
            progress,
        )
        .await;
        match result {
            Ok(outcome) => return Ok(outcome),
            Err(error) => {
                session.note(&error);
                patience.after(error, 0).await?;
            }
        }
    }
}

async fn probe_directory(
    inner: &Arc<ConnectorInner>,
    session: &Session,
    remote: &RemotePath,
    place: &Place,
) -> Result<DirectDownload> {
    let folder = place.as_folder();
    let mut patience = Patience::new(session);
    loop {
        let attempt = async {
            let client = inner.prepare_client(false).await?;
            fetch_and_cache_directory(inner, client, &folder).await
        };
        match attempt.await {
            Ok(None) => return Err(Error::not_found(remote)),
            Ok(Some(bulk)) => return Ok(DirectDownload::Directory(Some(bulk))),
            Err(error) => {
                session.note(&error);
                patience.after(error, 0).await?;
            }
        }
    }
}

/// Lists `folder` with `delimiter="/"` on `client` while concurrently fetching a flat listing on
/// a second connection so all subdirectories (when the tree fits in one 1,000-key page) are cached
/// inside a transfer-scoped [`S3Bulk`] that cannot leak to any other operation.
async fn fetch_and_cache_directory(
    inner: &Arc<ConnectorInner>,
    mut client: Client,
    folder: &Place,
) -> Result<Option<Arc<dyn BulkRemote>>> {
    inner.shared.prewarm(BULK_PREWARM);
    let root_fut = async {
        let listing = inner.page(&mut client, folder, false, None, None).await?;
        client.return_to_pool();
        Ok::<_, Error>(listing)
    };
    let flat_fut = async {
        let Ok(mut flat_client) = inner.prepare_client(false).await else { return None };
        let res = inner.page(&mut flat_client, folder, true, None, None).await.ok();
        if res.is_some() {
            flat_client.return_to_pool();
        }
        res
    };
    let (root_res, flat_opt) = tokio::join!(root_fut, flat_fut);
    let root = root_res?;
    if root.files.is_empty() && root.folders.is_empty() {
        return Ok(None);
    }
    let mut cached = HashMap::new();
    if let Some(flat) = flat_opt
        && flat.next.is_none()
    {
        cache_flat_subdirs(&mut cached, folder, flat);
    }
    cached.insert(folder.clone(), root);
    Ok(Some(Arc::new(S3Bulk::with_cached_listings(inner.clone(), cached))))
}

/// Groups a complete (non-truncated) flat listing under `root_folder` into per-subdirectory
/// `Listing`s so `find_remote` skips subdirectory listing round trips.
fn cache_flat_subdirs(cached: &mut HashMap<Place, Listing>, root_folder: &Place, flat: Listing) {
    let prefix = &root_folder.key[..];
    let mut by_dir: HashMap<Vec<u8>, Listing> = HashMap::new();
    for obj in flat.files {
        let Some(rel) = obj.key.strip_prefix(prefix) else { continue };
        if rel.is_empty() {
            continue;
        }
        // Empty folder marker ending in '/'.
        if rel.ends_with(b"/") {
            let dir_key = obj.key.clone();
            by_dir.entry(dir_key.clone()).or_default();
            register_subdir_ancestors(&mut by_dir, prefix, &dir_key);
            continue;
        }
        // Only cache objects inside subdirectories (root itself uses the delimited listing).
        let Some(slash) = rel.iter().rposition(|b| *b == b'/') else { continue };
        let parent_len = prefix.len() + slash + 1;
        let parent_key = obj.key[..parent_len].to_vec();
        by_dir.entry(parent_key.clone()).or_default().files.push(obj);
        register_subdir_ancestors(&mut by_dir, prefix, &parent_key);
    }
    for (dir_key, mut listing) in by_dir {
        listing.folders.sort();
        listing.folders.dedup();
        cached.insert(root_folder.with_key(dir_key), listing);
    }
}

/// Ensures every intermediate directory between `root_prefix` and `dir_key` records its direct
/// child prefix in `folders`.
fn register_subdir_ancestors(
    by_dir: &mut HashMap<Vec<u8>, Listing>,
    root_prefix: &[u8],
    dir_key: &[u8],
) {
    let mut child = dir_key;
    while child.len() > root_prefix.len() {
        let without_slash = &child[..child.len() - 1];
        let Some(slash) = without_slash.iter().rposition(|b| *b == b'/') else { break };
        let parent = &child[..=slash];
        if parent.len() <= root_prefix.len() {
            break;
        }
        by_dir.entry(parent.to_vec()).or_default().folders.push(child.to_vec());
        child = parent;
    }
}

#[allow(clippy::too_many_arguments)]
async fn attempt_download(
    inner: &Arc<ConnectorInner>,
    session: &Session,
    remote: &RemotePath,
    place: &Place,
    selected: Option<EntryKind>,
    local: &Path,
    existing: Existing,
    sync_to_disk: bool,
    trail: Option<&Trail>,
    progress: &(dyn Fn(Progress) + Send + Sync),
) -> Result<DirectDownload> {
    let base_permit = inner.shared.large_slots.clone().acquire_owned().await.expect("never closed");
    let mut client = inner.prepare_client(false).await?;
    let range_req =
        Request::new(Method::GET, place).header("range", format!("bytes=0-{}", RANGE_CHUNK - 1));
    let response = match inner.fetch(&mut client, &range_req).await {
        Ok(response) => response,
        Err(refusal) if refusal.error.kind == ErrorKind::NotFound => {
            drop(base_permit);
            if selected == Some(EntryKind::File) {
                client.return_to_pool();
                return Err(Error::not_found(remote));
            }
            let folder = place.as_folder();
            if let Some(bulk) = fetch_and_cache_directory(inner, client, &folder).await? {
                return Ok(DirectDownload::Directory(Some(bulk)));
            }
            return Err(Error::not_found(remote));
        }
        Err(refusal) if refusal.status == Some(StatusCode::RANGE_NOT_SATISFIABLE) => {
            // Usually a 0-byte object: fetch without Range.
            let plain = Request::new(Method::GET, place);
            inner.fetch(&mut client, &plain).await.map_err(Error::from)?
        }
        Err(refusal) => return Err(refusal.into()),
    };

    let status = response.status();
    let headers = response.headers().clone();
    let modified = last_modified(&headers);
    let etag = strong_etag(&headers);
    let content_range =
        headers.get(CONTENT_RANGE).and_then(|v| v.to_str().ok()).and_then(parse_content_range);
    let is_usable = match (status, content_range) {
        (StatusCode::OK, _) => true,
        // Without a strong ETag, there is no telling whether the other ranges are of the same version.
        (StatusCode::PARTIAL_CONTENT, Some((0, end, total))) => end + 1 == total || etag.is_some(),
        // Only a part of the object, and no telling which one or how much is missing.
        _ => false,
    };
    if !is_usable {
        // Fall back to a sequential download, which asks for all of it at once.
        drop(response);
        client.close();
        return Ok(DirectDownload::Fallback);
    }

    // We now know `remote` is a file, so check `Existing::Fail` and stage the PartFile.
    let (part, file) = stage_download(local, existing, trail)?;
    match (status, content_range) {
        (StatusCode::PARTIAL_CONTENT, Some((0, end, total))) if end + 1 == total => {
            // Entire object arrived in this single response (tiny & small files <= 8 MiB).
            let saved = save_single_response(
                client,
                response,
                place,
                part,
                file,
                local,
                modified,
                existing,
                sync_to_disk,
                Some(total),
                progress,
            )
            .await?;
            Ok(DirectDownload::Saved(saved))
        }
        (StatusCode::PARTIAL_CONTENT, Some((0, end, total)))
            if end + 1 < total && etag.is_some() =>
        {
            // Large file with a strong ETag: stream chunk 0 while workers fetch remaining ranges
            // in parallel with `If-Match: <etag>`.
            let etag = etag.expect("checked");
            // Keep the workers' nested futures out of the connector's Send obligations.
            let saved = download_parallel(
                inner,
                session,
                base_permit,
                client,
                response,
                place,
                part,
                file,
                local,
                modified,
                existing,
                sync_to_disk,
                total,
                end + 1,
                etag,
                progress,
            )
            .boxed()
            .await?;
            Ok(DirectDownload::Saved(saved))
        }
        _ => {
            // Only `200 OK` is left (server ignored Range or returned the full body, e.g. 0-byte
            // file).
            let expected = content_length(&headers);
            let saved = save_single_response(
                client,
                response,
                place,
                part,
                file,
                local,
                modified,
                existing,
                sync_to_disk,
                expected,
                progress,
            )
            .await?;
            Ok(DirectDownload::Saved(saved))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn save_single_response(
    mut client: Client,
    response: Response<Incoming>,
    place: &Place,
    part: PartFile,
    file: std::fs::File,
    local: &Path,
    modified: Option<SystemTime>,
    existing: Existing,
    sync_to_disk: bool,
    expected: Option<u64>,
    progress: &(dyn Fn(Progress) + Send + Sync),
) -> Result<PathBuf> {
    progress(Progress { transferred: 0, total: expected });
    // It is all on its way already, whatever there may be of it.
    part.begins(None);
    file.set_len(0).map_err(|e| Error::local(text!("cannot write the download"), e))?;
    let (_, mut body) = response.into_parts();
    if expected.is_some_and(|len| len <= BUF_SIZE as u64) {
        let hint = expected.map(|len| len as usize);
        let data = match read_bytes(body, REPLY, place, None, hint).await {
            Ok(data) => data,
            Err(error) => {
                client.close();
                return Err(error);
            }
        };
        if let Some(expected) = expected
            && data.len() as u64 != expected
        {
            client.close();
            return Err(Error::lost(text!(
                "the server stopped after {got} of {expected} bytes",
                got = data.len()
            )));
        }
        client.return_to_pool();
        let len = data.len() as u64;
        let local = local.to_owned();
        let saved = tokio::task::spawn_blocking(move || {
            write_all_at(&file, &data, 0)
                .map_err(|e| Error::local(text!("cannot write the download"), e))?;
            commit_download(part, file, &local, modified, existing, sync_to_disk)
        })
        .await
        .map_err(|e| Error::new(ErrorKind::LocalIo, e.to_string()))??;
        progress(Progress { transferred: len, total: Some(len) });
        return Ok(saved);
    }

    let file = Arc::new(file);
    let mut offset = 0u64;
    let mut buf = Vec::with_capacity(BUF_SIZE);
    loop {
        let piece = deadline(STALL, "downloading", async {
            Ok(std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await)
        });
        let frame = match piece.await {
            Ok(Some(Ok(frame))) => frame,
            Ok(Some(Err(error))) => {
                client.close();
                return Err(Error::lost(text!(
                    "{place}: the connection was lost ({error})",
                    error = error
                )));
            }
            Ok(None) => break,
            Err(error) => {
                client.close();
                return Err(error);
            }
        };
        if let Ok(data) = frame.into_data() {
            buf.extend_from_slice(&data);
            if buf.len() >= BUF_SIZE {
                let to_write = std::mem::replace(&mut buf, Vec::with_capacity(BUF_SIZE));
                let len = to_write.len() as u64;
                let write_offset = offset;
                let f = file.clone();
                tokio::task::spawn_blocking(move || write_all_at(&f, &to_write, write_offset))
                    .await
                    .map_err(|e| Error::new(ErrorKind::LocalIo, e.to_string()))?
                    .map_err(|e| Error::local(text!("cannot write the download"), e))?;
                offset += len;
                progress(Progress { transferred: offset, total: expected });
            }
        }
    }
    if !buf.is_empty() {
        let len = buf.len() as u64;
        let write_offset = offset;
        let f = file.clone();
        tokio::task::spawn_blocking(move || write_all_at(&f, &buf, write_offset))
            .await
            .map_err(|e| Error::new(ErrorKind::LocalIo, e.to_string()))?
            .map_err(|e| Error::local(text!("cannot write the download"), e))?;
        offset += len;
        progress(Progress { transferred: offset, total: expected });
    }
    if let Some(expected) = expected
        && offset != expected
    {
        client.close();
        return Err(Error::lost(text!("the server stopped after {offset} of {expected} bytes")));
    }
    client.return_to_pool();
    let file = Arc::try_unwrap(file).expect("sole owner");
    let local = local.to_owned();
    tokio::task::spawn_blocking(move || {
        commit_download(part, file, &local, modified, existing, sync_to_disk)
    })
    .await
    .map_err(|e| Error::new(ErrorKind::LocalIo, e.to_string()))?
}

#[allow(clippy::too_many_arguments)]
async fn download_parallel(
    inner: &Arc<ConnectorInner>,
    session: &Session,
    base_permit: OwnedSemaphorePermit,
    first_client: Client,
    first_response: Response<Incoming>,
    place: &Place,
    part: PartFile,
    file: std::fs::File,
    local: &Path,
    modified: Option<SystemTime>,
    existing: Existing,
    sync_to_disk: bool,
    total: u64,
    first_end: u64,
    etag: String,
    progress: &(dyn Fn(Progress) + Send + Sync),
) -> Result<PathBuf> {
    part.begins(Some(format!("etag:{etag}")));
    let left = part.left().map(|(_, ranges)| ranges).unwrap_or_default();
    let covered = left.iter().map(|(start, end)| end - start).sum();
    progress(Progress { transferred: covered, total: Some(total) });
    let file = tokio::task::spawn_blocking(move || -> Result<Arc<std::fs::File>> {
        file.set_len(total).map_err(|e| Error::local(text!("cannot write the download"), e))?;
        Ok(Arc::new(file))
    })
    .await
    .map_err(|e| Error::new(ErrorKind::LocalIo, e.to_string()))??;

    // Size subsequent ranges so very large files use ~1-2 ranges per worker instead of dozens.
    let worker_cap = inner.shared.concurrency_cap(MAX_WORKERS);
    let gaps = gaps(&left, total);
    // The response that we have already is of no use if there is nothing missing at the beginning.
    let first_end = match gaps.first() {
        Some((0, end)) => first_end.min(*end),
        _ => 0,
    };
    let remaining_bytes = total.saturating_sub(first_end + covered);
    let chunk_size = (remaining_bytes.div_ceil(worker_cap as u64)).clamp(RANGE_CHUNK, 32 * MIB);
    let mut ranges = VecDeque::new();
    for (start, gap_end) in gaps {
        let mut pos = start.max(first_end);
        while pos < gap_end {
            let end = (pos + chunk_size).min(gap_end);
            ranges.push_back((pos, end));
            pos = end;
        }
    }
    // Share the session-wide `large_slots` semaphore: worker 0 already owns `base_permit`, and
    // extra workers only spawn for spare permits so many large files never multiply concurrency.
    let max_extra = ranges.len().min(worker_cap.saturating_sub(1));
    let mut extra_permits = Vec::with_capacity(max_extra);
    for _ in 0..max_extra {
        match inner.shared.large_slots.clone().try_acquire_owned() {
            Ok(permit) => extra_permits.push(permit),
            Err(_) => break,
        }
    }
    if !extra_permits.is_empty() {
        inner.shared.prewarm(extra_permits.len());
    }
    let queue = Arc::new(Mutex::new(ranges));
    let written = Arc::new(AtomicU64::new(covered));
    let cancel = CancellationToken::new();
    let remote_changed = Arc::new(AtomicBool::new(false));

    let part_file = &part;
    let fetch_loop = |mut client: Option<Client>| {
        let inner = inner.clone();
        let file = file.clone();
        let queue = queue.clone();
        let written = written.clone();
        let cancel = cancel.clone();
        let remote_changed = remote_changed.clone();
        let etag = etag.clone();
        async move {
            let mut patience = Patience::new(session);
            loop {
                if cancel.is_cancelled() {
                    if let Some(c) = client {
                        c.return_to_pool();
                    }
                    return Ok(());
                }
                let next = queue.lock().unwrap().pop_front();
                let Some((mut start, end)) = next else {
                    if let Some(c) = client {
                        c.return_to_pool();
                    }
                    return Ok(());
                };
                while start < end {
                    if cancel.is_cancelled() {
                        return Ok(());
                    }
                    let mut active = match client.take() {
                        Some(c) => c,
                        None => match inner.prepare_client(false).await {
                            Ok(c) => c,
                            Err(error) => {
                                if !error.is_transient() {
                                    cancel.cancel();
                                    return Err(error);
                                }
                                patience
                                    .after(error, written.load(Relaxed))
                                    .await
                                    .inspect_err(|_| cancel.cancel())?;
                                continue;
                            }
                        },
                    };
                    let request = Request::new(Method::GET, place)
                        .header("range", format!("bytes={start}-{}", end - 1))
                        .header("if-match", &etag);
                    let response = match active.fetch(&request).await {
                        Ok(response) => response,
                        Err(refusal) if refusal.status == Some(StatusCode::PRECONDITION_FAILED) => {
                            active.return_to_pool();
                            remote_changed.store(true, Relaxed);
                            cancel.cancel();
                            return Err(Error::lost(text!("{place} was changed just now")));
                        }
                        Err(refusal) if refusal.error.is_transient() => {
                            active.close();
                            patience
                                .after(refusal.error, written.load(Relaxed))
                                .await
                                .inspect_err(|_| cancel.cancel())?;
                            continue;
                        }
                        Err(refusal) => {
                            cancel.cancel();
                            return Err(refusal.into());
                        }
                    };
                    let same_etag =
                        strong_etag(response.headers()).as_deref() == Some(etag.as_str());
                    if !same_etag {
                        active.close();
                        remote_changed.store(true, Relaxed);
                        cancel.cancel();
                        return Err(Error::lost(text!("{place} was changed just now")));
                    }
                    let valid_range = response.status() == StatusCode::PARTIAL_CONTENT
                        && response
                            .headers()
                            .get(CONTENT_RANGE)
                            .and_then(|v| v.to_str().ok())
                            .and_then(parse_content_range)
                            == Some((start, end - 1, total));
                    if !valid_range {
                        active.close();
                        cancel.cancel();
                        return Err(Error::new(
                            ErrorKind::Unsupported,
                            text!("{place}: the server cannot continue an interrupted download"),
                        ));
                    }
                    match write_range_body(
                        place,
                        response.into_body(),
                        &mut start,
                        end,
                        total,
                        &file,
                        part_file,
                        &written,
                        &cancel,
                        progress,
                    )
                    .await
                    {
                        Ok(true) => {
                            client = Some(active);
                        }
                        Ok(false) => {
                            active.close();
                            if cancel.is_cancelled() {
                                return Ok(());
                            }
                            let err = Error::lost(text!(
                                "the server stopped after {start} of {end} bytes"
                            ));
                            patience
                                .after(err, written.load(Relaxed))
                                .await
                                .inspect_err(|_| cancel.cancel())?;
                        }
                        Err(error) if error.is_transient() => {
                            active.close();
                            patience
                                .after(error, written.load(Relaxed))
                                .await
                                .inspect_err(|_| cancel.cancel())?;
                        }
                        Err(error) => {
                            active.close();
                            cancel.cancel();
                            return Err(error);
                        }
                    }
                }
            }
        }
    };

    // Worker 0 drains chunk 0 from the already-open response, then joins the range work queue.
    let worker0 = async {
        let _permit = base_permit;
        let mut c0 = first_client;
        let mut cursor = 0u64;
        if first_end == 0 {
            // The rest of it is still arriving.
            c0.close();
            return fetch_loop(None).await;
        }
        let drained = write_range_body(
            place,
            first_response.into_body(),
            &mut cursor,
            first_end,
            total,
            &file,
            part_file,
            &written,
            &cancel,
            progress,
        )
        .await;
        let reuse = match drained {
            Ok(true) => Some(c0),
            Ok(false) => {
                c0.close();
                if cancel.is_cancelled() {
                    return Ok(());
                }
                if cursor < first_end {
                    queue.lock().unwrap().push_front((cursor, first_end));
                }
                None
            }
            Err(error) if error.is_transient() => {
                c0.close();
                if cursor < first_end {
                    queue.lock().unwrap().push_front((cursor, first_end));
                }
                None
            }
            Err(error) => {
                c0.close();
                cancel.cancel();
                return Err(error);
            }
        };
        fetch_loop(reuse).await
    };

    let mut extra = Vec::with_capacity(extra_permits.len());
    for permit in extra_permits {
        let work = fetch_loop(None);
        extra.push(async move {
            let _permit = permit;
            work.await
        });
    }

    let (first_res, extra_res) = tokio::join!(worker0, join_all(extra));
    let result = extra_res.into_iter().fold(first_res, Result::and);
    if let Err(error) = result {
        part.ended(&Err::<(), _>(error.clone()));
        return Err(error);
    }
    if remote_changed.load(Relaxed) {
        return Err(Error::lost(text!("{place} was changed just now")));
    }
    let final_written = written.load(Relaxed);
    if final_written != total {
        return Err(Error::lost(text!(
            "the server stopped after {final_written} of {total} bytes"
        )));
    }

    let file = Arc::try_unwrap(file).expect("all workers finished");
    let local = local.to_owned();
    tokio::task::spawn_blocking(move || {
        commit_download(part, file, &local, modified, existing, sync_to_disk)
    })
    .await
    .map_err(|e| Error::new(ErrorKind::LocalIo, e.to_string()))?
}

/// What is missing of `total` bytes, given what is there, in order.
fn gaps(ranges: &[(u64, u64)], total: u64) -> Vec<(u64, u64)> {
    let mut gaps = Vec::new();
    let mut at = 0;
    for (start, end) in ranges.iter().copied().chain([(total, total)]) {
        if at < start {
            gaps.push((at, start));
        }
        at = at.max(end);
    }
    gaps
}

type PendingWrite = tokio::task::JoinHandle<(Result<Vec<u8>>, u64)>;

async fn flush_pending(
    pending: &mut Option<PendingWrite>,
    cursor: &mut u64,
    part: &PartFile,
    written: &AtomicU64,
    total: u64,
    progress: &(dyn Fn(Progress) + Send + Sync),
) -> Result<Option<Vec<u8>>> {
    let Some(handle) = pending.take() else { return Ok(None) };
    let (res, len) = handle.await.map_err(|e| Error::new(ErrorKind::LocalIo, e.to_string()))?;
    let mut recycled = res?;
    recycled.clear();
    part.wrote(*cursor, *cursor + len);
    *cursor += len;
    let now = written.fetch_add(len, Relaxed) + len;
    progress(Progress { transferred: now, total: Some(total) });
    Ok(Some(recycled))
}

#[allow(clippy::too_many_arguments)]
async fn write_range_body(
    place: &Place,
    mut body: Incoming,
    cursor: &mut u64,
    end: u64,
    total: u64,
    file: &Arc<std::fs::File>,
    part: &PartFile,
    written: &Arc<AtomicU64>,
    cancel: &CancellationToken,
    progress: &(dyn Fn(Progress) + Send + Sync),
) -> Result<bool> {
    let mut buf = Vec::with_capacity(BUF_SIZE);
    let mut pending: Option<PendingWrite> = None;
    let mut write_offset = *cursor;
    loop {
        if cancel.is_cancelled() {
            let _ = flush_pending(&mut pending, cursor, part, written, total, progress).await;
            return Ok(false);
        }
        let frame = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                let _ = flush_pending(&mut pending, cursor, part, written, total, progress).await;
                return Ok(false);
            }
            res = deadline(STALL, "downloading", async {
                Ok(std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await)
            }) => res,
        };
        let frame = match frame {
            Ok(Some(Ok(frame))) => frame,
            Ok(Some(Err(e))) => {
                let _ = flush_pending(&mut pending, cursor, part, written, total, progress).await;
                return Err(Error::lost(text!(
                    "{place}: the connection was lost ({error})",
                    error = e
                )));
            }
            Ok(None) => break,
            Err(error) => {
                let _ = flush_pending(&mut pending, cursor, part, written, total, progress).await;
                return Err(error);
            }
        };
        if let Ok(data) = frame.into_data() {
            let remaining = end.saturating_sub(write_offset + buf.len() as u64);
            if data.len() as u64 > remaining {
                let _ = flush_pending(&mut pending, cursor, part, written, total, progress).await;
                return Err(Error::lost(text!(
                    "{place}: the server sent more data than requested"
                )));
            }
            buf.extend_from_slice(&data);
            if buf.len() >= BUF_SIZE {
                let next_buf = flush_pending(&mut pending, cursor, part, written, total, progress)
                    .await?
                    .unwrap_or_else(|| Vec::with_capacity(BUF_SIZE));
                let to_write = std::mem::replace(&mut buf, next_buf);
                let len = to_write.len() as u64;
                let at = write_offset;
                write_offset += len;
                let f = file.clone();
                pending = Some(tokio::task::spawn_blocking(move || {
                    let res = write_all_at(&f, &to_write, at)
                        .map(|()| to_write)
                        .map_err(|e| Error::local(text!("cannot write the download"), e));
                    (res, len)
                }));
            }
        }
    }
    flush_pending(&mut pending, cursor, part, written, total, progress).await?;
    if !buf.is_empty() {
        let len = buf.len() as u64;
        let at = write_offset;
        let f = file.clone();
        tokio::task::spawn_blocking(move || write_all_at(&f, &buf, at))
            .await
            .map_err(|e| Error::new(ErrorKind::LocalIo, e.to_string()))?
            .map_err(|e| Error::local(text!("cannot write the download"), e))?;
        part.wrote(*cursor, *cursor + len);
        *cursor += len;
        let now = written.fetch_add(len, Relaxed) + len;
        progress(Progress { transferred: now, total: Some(total) });
    }
    Ok(*cursor == end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::s3::xml::Object;

    #[test]
    fn finds_what_is_missing() {
        assert_eq!(gaps(&[], 9), [(0, 9)]);
        assert_eq!(gaps(&[(0, 4), (6, 7)], 9), [(4, 6), (7, 9)]);
        assert_eq!(gaps(&[(2, 9)], 9), [(0, 2)]);
        assert_eq!(gaps(&[(0, 9)], 9), []);
    }

    #[test]
    fn parses_content_range_headers() {
        assert_eq!(parse_content_range("bytes 0-0/1"), Some((0, 0, 1)));
        assert_eq!(
            parse_content_range("bytes 0-8388607/33554432"),
            Some((0, 8_388_607, 33_554_432))
        );
        assert_eq!(parse_content_range("bytes */0"), None);
        assert_eq!(parse_content_range("bytes 10-5/20"), None);
        assert_eq!(parse_content_range("bytes 0-20/20"), None);
    }

    #[test]
    fn caches_nested_subdirectories_from_flat_listing() {
        let root = Place::new(&"/files/tree".into()).as_folder();
        let obj = |k: &str| Object {
            key: k.as_bytes().to_vec(),
            size: Some(4),
            modified: None,
            etag: None,
        };
        let flat = Listing {
            folders: vec![],
            files: vec![
                obj("tree/root.txt"),
                obj("tree/a/one.txt"),
                obj("tree/a/b/two.txt"),
                obj("tree/empty/"),
                obj("other/skip.txt"),
            ],
            next: None,
        };
        let mut cached = HashMap::new();
        cache_flat_subdirs(&mut cached, &root, flat);
        // Root itself is never overwritten by the flat listing.
        assert!(!cached.contains_key(&root));
        let a = cached.remove(&root.with_key("tree/a/")).unwrap();
        assert_eq!(a.files.len(), 1);
        assert_eq!(a.files[0].key, b"tree/a/one.txt");
        assert_eq!(a.folders, [b"tree/a/b/".to_vec()]);
        let b = cached.remove(&root.with_key("tree/a/b/")).unwrap();
        assert_eq!(b.files.len(), 1);
        assert_eq!(b.files[0].key, b"tree/a/b/two.txt");
        let empty = cached.remove(&root.with_key("tree/empty/")).unwrap();
        assert!(empty.files.is_empty() && empty.folders.is_empty());
    }
}
