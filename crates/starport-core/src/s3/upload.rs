//! Storing files. Small ones in one go, and larger ones in parts that need not be sent again if the
//! connection drops.

use std::{
    collections::VecDeque,
    io,
    path::Path,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering::SeqCst},
    },
    time::{Duration, Instant, SystemTime},
};

use futures_util::{
    FutureExt,
    future::{BoxFuture, join_all},
};
use hyper::{
    HeaderMap, Method,
    body::{Body, Bytes},
    header::{CONTENT_LENGTH, ETAG},
};
use starport_text::text;
use tokio::{runtime::Handle, sync::mpsc};
use tokio_util::sync::CancellationToken;

use super::{
    ConnectorInner,
    http::{Client, MAX_LARGE_WORKERS, Place, Request, Shared},
    objects::Head,
    xml,
};
use crate::{
    Error, ErrorKind, Expect, Fingerprint, Part, Progress, RemotePath, Result, Session, Trail,
    error::deadline,
    http::{REPLY, Refusal, Source, Writer, feed},
    transfer::{CHECKPOINT, Patience},
    tree::is_lasting,
};

const MIB: u64 = 1 << 20;
/// What is sent again at most after losing the connection.
const PART: u64 = 16 * MIB;
/// Part size for parallel multipart uploads of local files.
const PARALLEL_PART: u64 = 8 * MIB;
/// Maximum concurrent part uploads for a single large file (bounded by `Shared::large_slots`).
const MAX_UPLOAD_WORKERS: usize = MAX_LARGE_WORKERS;
/// Chunk size streamed per worker (8 * 2 * 512 KiB = 8 MiB maximum buffered RAM).
const STREAM_CHUNK: usize = 512 * 1024;
/// Those that must not replace the wrong version go in parts much earlier. That way, all of the
/// file is there already when we look at the original a last time.
const DIRECT: u64 = MIB;
/// Putting many parts together may take a while.
const COMPLETING: Duration = Duration::from_secs(170);

/// Longer parts for longer files, as there is a pause after each.
fn part_size(size: u64) -> u64 {
    (size / 100).clamp(PART, 4 * PART).max(size.div_ceil(Multipart::MOST_PARTS))
}

fn parallel_part_size(size: u64) -> u64 {
    (size / 100).clamp(PARALLEL_PART, 4 * PART).max(size.div_ceil(Multipart::MOST_PARTS))
}

/// An upload in parts. Until it is complete, nobody sees any of it, but it is paid for. So the
/// server is told to forget it when this is dropped.
pub struct Multipart {
    shared: Arc<Shared>,
    place: Place,
    id: String,
    part: u64,
    /// One for each part (`None` until that part has been confirmed).
    tags: Mutex<Vec<Option<String>>>,
    confirmed: Arc<AtomicU64>,
    /// It may be complete, although we never heard of it.
    completing: AtomicBool,
    /// The server does not know it any more, one way or the other.
    is_gone: AtomicBool,
    /// Somebody may want to go on with it after the app has ended.
    kept: Option<KeptParts>,
}

struct KeptParts {
    trail: Trail,
    target: RemotePath,
    /// Of the file on this computer.
    version: String,
    saved: Mutex<Instant>,
}

impl Multipart {
    pub const MOST_PARTS: u64 = 10_000;

    pub async fn begin(
        client: &mut Client,
        place: &Place,
        headers: HeaderMap,
        part: u64,
    ) -> Result<Self> {
        Self::begin_with_slots(client, place, headers, part, 0).await
    }

    async fn begin_with_slots(
        client: &mut Client,
        place: &Place,
        headers: HeaderMap,
        part: u64,
        slots: usize,
    ) -> Result<Self> {
        let mut request = Request::new(Method::POST, place).query("uploads", "");
        request.headers = headers;
        let (_, answer) = client.call(&request).await?;
        Ok(Self {
            shared: client.shared.clone(),
            place: place.clone(),
            id: xml::upload_id(&answer)?,
            part,
            tags: Mutex::new(vec![None; slots]),
            confirmed: Arc::default(),
            completing: AtomicBool::new(false),
            is_gone: AtomicBool::new(false),
            kept: None,
        })
    }

    /// Goes on with what an earlier try has left, if it was of the same file. Everything else is of no
    /// use any more.
    async fn restore(
        client: &mut Client,
        place: &Place,
        trail: &Trail,
        kept: Option<KeptParts>,
        part: u64,
        file_size: u64,
    ) -> Option<Self> {
        let Part::Pieces { target, version, id, size, tags } = trail.part()? else {
            return None;
        };
        let count = usize::try_from(file_size.div_ceil(part)).ok()?;
        let kept = kept.filter(|kept| {
            target == kept.target && version == kept.version && size == part && tags.len() == count
        });
        let Some(kept) = kept else {
            let place = Place::new(&target);
            let request = Request::new(Method::DELETE, &place).query("uploadId", &*id);
            match client.call(&request).await {
                Err(Refusal { error, .. }) if error.kind != ErrorKind::NotFound => {
                    tracing::warn!(%error, "left an unfinished upload behind");
                }
                _ => trail.forget(),
            }
            return None;
        };
        let length = |index: usize| part.min(file_size - index as u64 * part);
        let confirmed: u64 =
            tags.iter().enumerate().filter(|(_, tag)| tag.is_some()).map(|(i, _)| length(i)).sum();
        Some(Self {
            shared: client.shared.clone(),
            place: place.clone(),
            id,
            part,
            tags: Mutex::new(tags),
            confirmed: Arc::new(confirmed.into()),
            completing: AtomicBool::new(true),
            is_gone: AtomicBool::new(false),
            kept: Some(kept),
        })
    }

    fn keep(mut self, kept: Option<KeptParts>) -> Self {
        self.kept = kept;
        self.save();
        self
    }

    fn save(&self) {
        let Some(kept) = &self.kept else { return };
        *kept.saved.lock().unwrap() = Instant::now();
        kept.trail.keep(Part::Pieces {
            target: kept.target.clone(),
            version: kept.version.clone(),
            id: self.id.clone(),
            size: self.part,
            tags: self.tags.lock().unwrap().clone(),
        });
    }

    /// The server has it all, or has forgotten about it.
    fn gone(&self) {
        self.is_gone.store(true, SeqCst);
        if let Some(kept) = &self.kept {
            kept.trail.forget();
        }
    }

    fn will_go_on(&self) -> bool {
        self.kept.as_ref().is_some_and(|kept| kept.trail.will_go_on())
    }

    pub fn next_part(&self) -> Request {
        let number = self.tags.lock().unwrap().len() + 1;
        self.part_request(number)
    }

    fn part_request(&self, number: usize) -> Request {
        Request::new(Method::PUT, &self.place)
            .query("partNumber", number.to_string())
            .query("uploadId", &*self.id)
    }

    pub fn stored(&self, tag: String, length: u64) {
        self.tags.lock().unwrap().push(Some(tag));
        self.confirmed.fetch_add(length, SeqCst);
    }

    fn store_part(&self, number: usize, tag: String, length: u64) {
        let mut tags = self.tags.lock().unwrap();
        if tags[number - 1].replace(tag).is_none() {
            self.confirmed.fetch_add(length, SeqCst);
        }
        drop(tags);
        // There can be thousands of them.
        if self.kept.as_ref().is_some_and(|k| k.saved.lock().unwrap().elapsed() >= CHECKPOINT) {
            self.save();
        }
    }

    fn incomplete_parts(&self) -> VecDeque<usize> {
        self.tags
            .lock()
            .unwrap()
            .iter()
            .enumerate()
            .filter_map(|(idx, tag)| tag.is_none().then_some(idx + 1))
            .collect()
    }

    fn was_completing(&self) -> bool {
        self.completing.load(SeqCst)
    }

    fn completion(&self, condition: Option<Condition>) -> Request {
        let mut request = Request::new(Method::POST, &self.place).query("uploadId", &*self.id);
        if let Some((name, value)) = condition {
            request = request.header(name, value);
        }
        let tags: Vec<String> = self
            .tags
            .lock()
            .unwrap()
            .iter()
            .map(|tag| tag.clone().expect("all parts confirmed before complete"))
            .collect();
        request.contents = xml::parts(&tags).into();
        request.patience = COMPLETING;
        request
    }

    /// Sends `CompleteMultipartUpload` without assuming a `NoSuchUpload` reply means ours
    /// succeeded solely by size (callers with the local file verify contents instead).
    async fn complete_checked(
        &self,
        client: &mut Client,
        condition: Option<Condition>,
    ) -> Result<Option<String>, Refusal> {
        let request = self.completion(condition);
        self.completing.store(true, SeqCst);
        self.save();
        match client.call(&request).await {
            Ok((_, answer)) => {
                self.gone();
                Ok(xml::stored(&answer, "CompleteMultipartUploadResult")?)
            }
            Err(refusal) => {
                if refusal.code == "NoSuchUpload" {
                    self.gone();
                }
                Err(refusal)
            }
        }
    }

    /// Makes a file of the parts, in one step. Returns its `ETag` if the server gives one.
    pub async fn complete(
        &self,
        client: &mut Client,
        condition: Option<Condition>,
    ) -> Result<Option<String>, Refusal> {
        let request = self.completion(condition);
        let was_tried = self.completing.swap(true, SeqCst);
        match client.call(&request).await {
            Ok((_, answer)) => {
                self.gone();
                Ok(xml::stored(&answer, "CompleteMultipartUploadResult")?)
            }
            Err(refusal) if refusal.code == "NoSuchUpload" => {
                self.is_gone.store(true, SeqCst);
                // An earlier try may have worked, but the connection dropped before we heard.
                let size = Some(self.confirmed.load(SeqCst));
                if was_tried && client.look(&self.place).await?.is_some_and(|h| h.size() == size) {
                    return Ok(None);
                }
                Err(forgotten(&self.place).into())
            }
            Err(refusal) => Err(refusal),
        }
    }
    /// Tells the server to discard the unfinished multipart upload right away.
    pub async fn abort(&self, client: &mut Client) {
        if self.is_gone.swap(true, SeqCst) {
            return;
        }
        let request = Request::new(Method::DELETE, &self.place).query("uploadId", &*self.id);
        if let Err(Refusal { error, .. }) = client.call(&request).await
            && error.kind != ErrorKind::NotFound
        {
            tracing::warn!(%error, "left an unfinished upload behind");
        } else if let Some(kept) = &self.kept {
            kept.trail.forget();
        }
    }
}

/// Starting over helps, unlike with other things that do not exist.
fn forgotten(place: &Place) -> Error {
    Error::lost(text!("{place}: the server gave up on the upload"))
}

impl Drop for Multipart {
    fn drop(&mut self) {
        if self.is_gone.load(SeqCst) {
            return;
        }
        if self.will_go_on() {
            self.save();
            return;
        }
        let kept = self.kept.take();
        let Ok(runtime) = Handle::try_current() else { return };
        let request = Request::new(Method::DELETE, &self.place)
            .query("uploadId", std::mem::take(&mut self.id));
        let shared = self.shared.clone();
        runtime.spawn(async move {
            match Client::new(shared).call(&request).await {
                Err(Refusal { error, .. }) if error.kind != ErrorKind::NotFound => {
                    tracing::warn!(%error, "left an unfinished upload behind");
                }
                // Until then, somebody may have to do this later.
                _ => {
                    if let Some(kept) = kept {
                        kept.trail.forget();
                    }
                }
            }
        });
    }
}

/// A header that makes the server check for itself, which leaves no gap between looking and
/// replacing. Many do so, but some ignore it.
pub type Condition = (&'static str, String);

struct Terms {
    path: RemotePath,
    expect: Expect,
}

impl Terms {
    fn condition(&self, shared: &Shared, original: Option<&Head>) -> Option<Condition> {
        if !shared.has_conditions() {
            return None;
        }
        match self.expect {
            Expect::Anything => None,
            Expect::Absent => Some(("if-none-match", "*".to_owned())),
            Expect::Unchanged(_) => Some(("if-match", original?.tag()?.to_owned())),
        }
    }

    /// Says what a refusal to store the file means, given the condition.
    fn explain(&self, shared: &Shared, has_condition: bool, refusal: Refusal) -> Error {
        let may_lack_conditions = shared.may_lack_conditions(&refusal);
        let mut error = refusal.error;
        if !has_condition {
            return error;
        }
        if matches!(self.expect, Expect::Absent) && error.kind == ErrorKind::RemoteChanged {
            shared.mark_conditions_verified();
        }
        let path = &self.path;
        let is_unmet = error.kind == ErrorKind::RemoteChanged || refusal.code == "NoSuchKey";
        match self.expect {
            Expect::Absent if is_unmet => Error::already_exists(path),
            _ if is_unmet => Error::new(
                ErrorKind::RemoteChanged,
                text!("{path} was changed on the server in the meantime"),
            ),
            // Perhaps it does not know conditions. Without them, it is up to us to look first.
            _ if may_lack_conditions => {
                tracing::debug!(%error, "trying again without a condition");
                shared.give_up_conditions();
                error.kind = ErrorKind::ConnectionLost;
                error
            }
            _ => error,
        }
    }
}

pub async fn open(
    client: Arc<tokio::sync::Mutex<Client>>,
    path: &RemotePath,
    size: u64,
    expect: Expect,
    original: Option<Head>,
    staged: &mut Option<Arc<Multipart>>,
) -> Result<Writer> {
    let place = Place::new(path);
    let terms = Terms { path: path.clone(), expect };
    expect.check(path, original.as_ref().map(Head::metadata).as_ref())?;
    if staged.as_ref().is_some_and(|upload| upload.is_gone.load(SeqCst)) {
        *staged = None;
    }
    let (sender, source) = feed();
    let direct = if expect == Expect::Anything { PART } else { DIRECT };

    let (part, confirmed, requests): (_, _, BoxFuture<'static, _>) = if size <= direct {
        let mut client = client.clone().lock_owned().await;
        let mut request = Request::new(Method::PUT, &place);
        request.headers = client.attributes(&place, original.as_ref()).await?;
        let condition = terms.condition(&client.shared, original.as_ref());
        let has_condition = condition.is_some();
        if let Some((name, value)) = condition {
            request = request.header(name, value);
        }
        let confirmed = Arc::new(AtomicU64::new(0));
        let requests = {
            let confirmed = confirmed.clone();
            async move {
                match client.upload(&request, &source, size).await {
                    Ok(_) => {
                        confirmed.store(size, SeqCst);
                        Ok(())
                    }
                    Err(refusal) => Err(terms.explain(&client.shared, has_condition, refusal)),
                }
            }
        };
        (u64::MAX, confirmed, Box::pin(requests))
    } else {
        let mut client = client.clone().lock_owned().await;
        let upload = match staged {
            Some(upload) => upload.clone(),
            None => {
                let headers = client.attributes(&place, original.as_ref()).await?;
                let upload =
                    Multipart::begin(&mut client, &place, headers, part_size(size)).await?;
                staged.insert(Arc::new(upload)).clone()
            }
        };
        let (part, confirmed) = (upload.part, upload.confirmed.clone());
        (part, confirmed, Box::pin(send_parts(client, upload, source, size, terms)))
    };
    let start = confirmed.load(SeqCst);
    Ok(Writer::new(path, start..size, part, sender, confirmed, requests))
}

async fn send_parts(
    mut client: tokio::sync::OwnedMutexGuard<Client>,
    upload: Arc<Multipart>,
    source: Source,
    size: u64,
    terms: Terms,
) -> Result<()> {
    loop {
        let left = size - upload.confirmed.load(SeqCst);
        if left == 0 {
            break;
        }
        let length = left.min(upload.part);
        let headers = match client.upload(&upload.next_part(), &source, length).await {
            Ok(headers) => headers,
            Err(refusal) if refusal.code == "NoSuchUpload" => {
                upload.gone();
                return Err(forgotten(&upload.place));
            }
            Err(refusal) => return Err(refusal.into()),
        };
        let tag = headers.get(ETAG).and_then(|tag| tag.to_str().ok()).ok_or_else(|| {
            Error::new(
                ErrorKind::Server,
                text!("{path}: the server didn't confirm it", path = terms.path),
            )
        })?;
        upload.stored(tag.to_owned(), length);
    }
    let mut condition = None;
    if terms.expect != Expect::Anything {
        // Again, because a long upload leaves plenty of time for someone else to save.
        let current = client.look(&upload.place).await?;
        terms.expect.check(&terms.path, current.as_ref().map(Head::metadata).as_ref())?;
        condition = terms.condition(&client.shared, current.as_ref());
    }
    let has_condition = condition.is_some();
    let result = upload.complete(&mut client, condition).await;
    result.map(drop).map_err(|refusal| terms.explain(&client.shared, has_condition, refusal))
}

type LocalVersion = (u64, Option<SystemTime>);

fn local_version(meta: &std::fs::Metadata) -> LocalVersion {
    (meta.len(), meta.modified().ok())
}

fn check_local(path: &Path, expected: LocalVersion) -> Result<()> {
    match std::fs::metadata(path) {
        Ok(now) if local_version(&now) == expected => Ok(()),
        _ => Err(Error::new(
            ErrorKind::LocalChanged,
            text!("{path} changed while it was being uploaded", path = path.display()),
        )),
    }
}

#[cfg(unix)]
fn read_exact_at(file: &std::fs::File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    while !buf.is_empty() {
        let read = file.read_at(buf, offset)?;
        if read == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "file truncated"));
        }
        buf = &mut buf[read..];
        offset += read as u64;
    }
    Ok(())
}

#[cfg(windows)]
fn read_exact_at(file: &std::fs::File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let read = file.seek_read(buf, offset)?;
        if read == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "file truncated"));
        }
        buf = &mut buf[read..];
        offset += read as u64;
    }
    Ok(())
}

/// Fast path for uploading a local file inside `upload_tree`:
/// - Small files (`<= direct`): single `HEAD` (for Garage / attributes) + `PUT` with whole-body
///   SHA-256 and `If-None-Match`/`If-Match`, without a post-PUT `HEAD` or folder-prefix `List`.
/// - Large files (`> direct`): parallel multipart upload across pooled connections with bounded
///   memory, full resume of incomplete parts, abort on cancel/local-change, and Garage-safe
///   conflict checks.
pub(super) async fn upload_direct(
    inner: &Arc<ConnectorInner>,
    session: &Session,
    local: &Path,
    remote: &RemotePath,
    expect: Expect,
    trail: Option<&Trail>,
    progress: &(dyn Fn(Progress) + Send + Sync),
) -> Result<bool> {
    let place = Place::new(remote);
    if place.key.is_empty() {
        return Err(Error::new(
            ErrorKind::Unsupported,
            text!("{remote}: files can only be stored inside of a bucket"),
        ));
    }
    let local_owned = local.to_owned();
    let (file, version) = tokio::task::spawn_blocking(move || -> Result<_> {
        let cannot_read =
            |e| Error::local(text!("cannot read {local}", local = local_owned.display()), e);
        let file = std::fs::File::open(&local_owned).map_err(cannot_read)?;
        let version = local_version(&file.metadata().map_err(cannot_read)?);
        Ok((Arc::new(file), version))
    })
    .await
    .map_err(|e| Error::new(ErrorKind::LocalIo, e.to_string()))??;
    let size = version.0;
    let direct = if expect == Expect::Anything { PART } else { DIRECT };
    let terms = Terms { path: remote.clone(), expect };

    if size <= direct {
        let is_again = trail.is_some_and(|trail| trail.is_again);
        upload_direct_small(
            inner, session, local, file, version, &place, &terms, is_again, progress,
        )
        .await?;
        // It may have been larger the last time.
        if let Some(Part::Pieces { target, id, .. }) = trail.and_then(Trail::part)
            && session.discard_pieces(&target, &id).await.is_ok()
        {
            trail.inspect(|trail| trail.forget());
        }
    } else {
        // Keep the workers' nested futures out of the connector's Send obligations.
        upload_direct_parallel(
            inner, session, local, file, version, &place, &terms, trail, progress,
        )
        .boxed()
        .await?;
    }
    Ok(true)
}

enum TargetState {
    Absent,
    /// Existing object at `place` (with `Head` when fetched via HEAD, and its known size).
    File(Option<Head>, Option<u64>),
    /// Same-named folder (`place/` prefix exists, no exact object `place`).
    Directory,
}

/// Checks in a single probe whether `place` is absent, an existing file, or a same-named folder.
async fn probe_upload_target(
    inner: &Arc<ConnectorInner>,
    client: &mut Client,
    place: &Place,
    expect: Expect,
) -> Result<TargetState> {
    let folder = place.as_folder();
    if inner.shared.is_introduced() {
        // Once TLS/auth is established, run HEAD and the 2-key folder probe concurrently so both
        // finish in a single round trip regardless of sibling count or Expect mode.
        let mut dir_client = inner.prepare_client(false).await?;
        let (head_res, dir_res) = tokio::join!(
            inner.look_refusal(client, place),
            inner.page(&mut dir_client, &folder, true, Some(2), None),
        );
        dir_client.return_to_pool();
        let head_err = match head_res {
            Ok(Some(head)) => {
                let size = head.size();
                return Ok(TargetState::File(Some(head), size));
            }
            Ok(None) => None,
            Err(refusal) if refusal.error.kind == ErrorKind::PermissionDenied => {
                Some(refusal.error)
            }
            Err(refusal) => return Err(refusal.into()),
        };
        return match dir_res {
            Ok(listing) if !listing.files.is_empty() => Ok(TargetState::Directory),
            Err(refusal) if refusal.error.is_transient() => Err(refusal.into()),
            _ => match head_err {
                Some(error) => Err(error),
                None => Ok(TargetState::Absent),
            },
        };
    }
    if expect == Expect::Absent {
        match inner.page(client, place, false, None, None).await {
            Ok(listing) => {
                if let Some(obj) = listing.files.iter().find(|f| f.key == place.key) {
                    return Ok(TargetState::File(None, obj.size));
                }
                if listing.folders.contains(&folder.key)
                    || listing.files.iter().any(|f| f.key == folder.key)
                {
                    return Ok(TargetState::Directory);
                }
                if listing.next.is_none() {
                    return Ok(TargetState::Absent);
                }
            }
            Err(refusal) if refusal.error.kind == ErrorKind::PermissionDenied => {
                // Keys without s3:ListBucket fall back to HEAD, matching S3Remote::stat.
                return match inner.look_refusal(client, place).await? {
                    Some(head) => {
                        let size = head.size();
                        Ok(TargetState::File(Some(head), size))
                    }
                    None => Ok(TargetState::Absent),
                };
            }
            Err(refusal) => return Err(refusal.into()),
        }
    }
    let head_err = match inner.look_refusal(client, place).await {
        Ok(Some(head)) => {
            let size = head.size();
            return Ok(TargetState::File(Some(head), size));
        }
        Ok(None) => None,
        Err(refusal) if refusal.error.kind == ErrorKind::PermissionDenied => Some(refusal.error),
        Err(refusal) => return Err(refusal.into()),
    };
    match inner.page(client, &folder, true, Some(2), None).await {
        Ok(listing) if !listing.files.is_empty() => Ok(TargetState::Directory),
        Err(refusal) if refusal.error.is_transient() => Err(refusal.into()),
        _ => match head_err {
            Some(error) => Err(error),
            None => Ok(TargetState::Absent),
        },
    }
}

fn is_a_folder(path: &RemotePath) -> Error {
    Error::new(ErrorKind::InvalidInput, text!("{path} is a folder"))
}

/// Streams `place` from the server and compares every byte against `file`, using bounded memory.
async fn remote_matches_file(
    client: &mut Client,
    place: &Place,
    file: Arc<std::fs::File>,
    size: u64,
) -> Result<bool> {
    let request = Request::new(Method::GET, place);
    let response = match client.fetch(&request).await {
        Ok(response) => response,
        Err(refusal) if refusal.error.kind == ErrorKind::NotFound => return Ok(false),
        Err(refusal) => return Err(refusal.into()),
    };
    let (head, mut body) = response.into_parts();
    let content_length = head
        .headers
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok());
    if content_length.is_some_and(|len| len != size) {
        client.close();
        return Ok(false);
    }
    let mut offset = 0u64;
    let mut pending = Vec::with_capacity(STREAM_CHUNK);
    loop {
        let piece = deadline(REPLY, "verifying the upload", async {
            Ok(std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await)
        });
        let Some(frame) = piece.await? else { break };
        let frame = frame.map_err(|e| {
            Error::lost(text!("{place}: the connection was lost ({error})", error = e))
        })?;
        let Ok(data) = frame.into_data() else { continue };
        if offset + pending.len() as u64 + data.len() as u64 > size {
            client.close();
            return Ok(false);
        }
        pending.extend_from_slice(&data);
        if pending.len() >= STREAM_CHUNK {
            let chunk = std::mem::replace(&mut pending, Vec::with_capacity(STREAM_CHUNK));
            let at = offset;
            offset += chunk.len() as u64;
            let f = file.clone();
            let same = tokio::task::spawn_blocking(move || -> io::Result<bool> {
                let mut local_buf = vec![0u8; chunk.len()];
                read_exact_at(&f, &mut local_buf, at)?;
                Ok(local_buf == chunk)
            })
            .await
            .map_err(|e| Error::new(ErrorKind::LocalIo, e.to_string()))?
            .map_err(|e| Error::local(text!("cannot read the local file"), e))?;
            if !same {
                client.close();
                return Ok(false);
            }
        }
    }
    if !pending.is_empty() {
        let at = offset;
        offset += pending.len() as u64;
        let f = file.clone();
        let same = tokio::task::spawn_blocking(move || -> io::Result<bool> {
            let mut local_buf = vec![0u8; pending.len()];
            read_exact_at(&f, &mut local_buf, at)?;
            Ok(local_buf == pending)
        })
        .await
        .map_err(|e| Error::new(ErrorKind::LocalIo, e.to_string()))?
        .map_err(|e| Error::local(text!("cannot read the local file"), e))?;
        if !same {
            client.close();
            return Ok(false);
        }
    }
    Ok(offset == size)
}

#[allow(clippy::too_many_arguments)]
async fn upload_direct_small(
    inner: &Arc<ConnectorInner>,
    session: &Session,
    local: &Path,
    file: Arc<std::fs::File>,
    version: LocalVersion,
    place: &Place,
    terms: &Terms,
    mut interrupted: bool,
    progress: &(dyn Fn(Progress) + Send + Sync),
) -> Result<()> {
    let size = version.0;
    let local_owned = local.to_owned();
    let data = tokio::task::spawn_blocking(move || -> Result<Bytes> {
        let mut buf = vec![0u8; size as usize];
        if !buf.is_empty() {
            read_exact_at(&file, &mut buf, 0).map_err(|e| {
                if e.kind() == io::ErrorKind::UnexpectedEof {
                    Error::new(
                        ErrorKind::LocalChanged,
                        text!(
                            "{path} changed while it was being uploaded",
                            path = local_owned.display()
                        ),
                    )
                } else {
                    Error::local(text!("cannot read {local}", local = local_owned.display()), e)
                }
            })?;
        }
        check_local(&local_owned, version)?;
        Ok(Bytes::from(buf))
    })
    .await
    .map_err(|e| Error::new(ErrorKind::LocalIo, e.to_string()))??;

    let mut patience = Patience::new(session);
    loop {
        let attempt = async {
            let mut client = inner.prepare_client(false).await?;
            let original =
                match probe_upload_target(inner, &mut client, place, terms.expect).await? {
                    TargetState::Directory => {
                        client.return_to_pool();
                        return Err(is_a_folder(&terms.path));
                    }
                    TargetState::Absent => None,
                    TargetState::File(head, found_size) => {
                        let meta = head.as_ref().map(Head::metadata).unwrap_or_else(|| {
                            let mut m = crate::Metadata::new(crate::EntryKind::File);
                            m.size = found_size;
                            m
                        });
                        if let Err(error) = terms.expect.check(&terms.path, Some(&meta)) {
                            if interrupted
                                && matches!(
                                    error.kind,
                                    ErrorKind::AlreadyExists | ErrorKind::RemoteChanged
                                )
                                && found_size == Some(size)
                                && matches_remote(&mut client, place, &data).await?
                            {
                                client.return_to_pool();
                                return Ok(());
                            }
                            client.return_to_pool();
                            return Err(error);
                        }
                        head
                    }
                };
            if original.is_none()
                && let Err(error) = terms.expect.check(&terms.path, None)
            {
                client.return_to_pool();
                return Err(error);
            }
            let headers = client.attributes(place, original.as_ref()).await?;
            let condition = terms.condition(&client.shared, original.as_ref());
            let has_condition = condition.is_some();
            let mut request = Request::new(Method::PUT, place);
            request.headers = headers;
            request.contents = data.clone();
            if let Some((name, value)) = condition {
                request = request.header(name, value);
            }
            let res = inner.call(&mut client, &request).await;
            match res {
                Ok(_) => {
                    client.return_to_pool();
                    Ok(())
                }
                Err(refusal) => {
                    let clean_http = refusal.status.is_some();
                    let error = terms.explain(&client.shared, has_condition, refusal);
                    if interrupted
                        && matches!(error.kind, ErrorKind::AlreadyExists | ErrorKind::RemoteChanged)
                        && matches_remote(&mut client, place, &data).await?
                    {
                        client.return_to_pool();
                        return Ok(());
                    }
                    if clean_http {
                        client.return_to_pool();
                    }
                    Err(error)
                }
            }
        };
        match attempt.await {
            Ok(()) => {
                progress(Progress { transferred: size, total: Some(size) });
                return Ok(());
            }
            Err(error) => {
                session.note(&error);
                if error.is_transient() {
                    interrupted = true;
                }
                patience.after(error, 0).await?;
            }
        }
    }
}

/// Checks whether the server already holds `data` at `place` (after an unheard PUT).
async fn matches_remote(client: &mut Client, place: &Place, data: &[u8]) -> Result<bool> {
    let request = Request::new(Method::GET, place);
    let response = match client.fetch(&request).await {
        Ok(response) => response,
        Err(refusal) if refusal.error.kind == ErrorKind::NotFound => return Ok(false),
        Err(refusal) => return Err(refusal.into()),
    };
    let (_, body) = response.into_parts();
    match super::http::read_bytes(
        body,
        crate::http::REPLY,
        place,
        Some(data.len()),
        Some(data.len()),
    )
    .await
    {
        Ok(theirs) => Ok(theirs == data),
        Err(error) if error.kind == ErrorKind::TooLarge => Ok(false),
        Err(error) => Err(error),
    }
}

#[allow(clippy::too_many_arguments)]
async fn upload_direct_parallel(
    inner: &Arc<ConnectorInner>,
    session: &Session,
    local: &Path,
    file: Arc<std::fs::File>,
    version: LocalVersion,
    place: &Place,
    terms: &Terms,
    trail: Option<&Trail>,
    progress: &(dyn Fn(Progress) + Send + Sync),
) -> Result<()> {
    let size = version.0;
    let part_size = parallel_part_size(size);
    let num_parts = usize::try_from(size.div_ceil(part_size)).unwrap_or(1);
    let mut staged: Option<Arc<Multipart>> = None;
    let mut original: Option<Head> = None;
    let mut checked_initial = false;
    let is_again = trail.is_some_and(|trail| trail.is_again);
    let fingerprint = Fingerprint {
        size: Some(size),
        modified: version.1,
        modified_rounded: false,
        revision: None,
    };
    let keep = || {
        trail.filter(|_| is_lasting(&fingerprint)).map(|trail| KeptParts {
            trail: trail.clone(),
            target: terms.path.clone(),
            version: fingerprint.to_string(),
            saved: Mutex::new(Instant::now()),
        })
    };
    let mut patience = Patience::new(session);

    loop {
        if staged.as_ref().is_some_and(|u| u.is_gone.load(SeqCst)) {
            staged = None;
        }

        let confirmed_before = staged.as_ref().map_or(0, |u| u.confirmed.load(SeqCst));
        let attempt = async {
            check_local(local, version)?;
            let mut client = inner.prepare_client(false).await?;
            if !checked_initial {
                match probe_upload_target(inner, &mut client, place, terms.expect).await? {
                    TargetState::Directory => {
                        client.return_to_pool();
                        return Err(is_a_folder(&terms.path));
                    }
                    TargetState::Absent => {
                        terms.expect.check(&terms.path, None)?;
                        original = None;
                    }
                    TargetState::File(head, found_size) => {
                        let meta = head.as_ref().map(Head::metadata).unwrap_or_else(|| {
                            let mut m = crate::Metadata::new(crate::EntryKind::File);
                            m.size = found_size;
                            m
                        });
                        if let Err(error) = terms.expect.check(&terms.path, Some(&meta)) {
                            // It may be ours, and the app ended before we heard.
                            if is_again
                                && found_size == Some(size)
                                && remote_matches_file(&mut client, place, file.clone(), size)
                                    .await?
                            {
                                client.return_to_pool();
                                return Ok(());
                            }
                            return Err(error);
                        }
                        original = head;
                    }
                }
                checked_initial = true;
                if let Some(trail) = trail {
                    let left =
                        Multipart::restore(&mut client, place, trail, keep(), part_size, size);
                    staged = left.await.map(Arc::new);
                }
            }
            let upload = match &staged {
                Some(upload) => upload.clone(),
                None => {
                    if num_parts > 1 {
                        let spare = num_parts
                            .min(inner.shared.concurrency_cap(MAX_UPLOAD_WORKERS))
                            .min(inner.shared.large_slots.available_permits())
                            .saturating_sub(1);
                        if spare > 0 {
                            inner.shared.prewarm(spare);
                        }
                    }
                    let headers = client.attributes(place, original.as_ref()).await?;
                    let u = Multipart::begin_with_slots(
                        &mut client,
                        place,
                        headers,
                        part_size,
                        num_parts,
                    )
                    .await?;
                    staged.insert(Arc::new(u.keep(keep()))).clone()
                }
            };

            let pending = upload.incomplete_parts();
            let base_confirmed = upload.confirmed.load(SeqCst);
            progress(Progress { transferred: base_confirmed, total: Some(size) });

            if !pending.is_empty() {
                // Acquire 1 guaranteed base permit from the session-wide `large_slots` semaphore
                // (preventing deadlocks), then grab spare permits for extra parallel workers.
                let base_permit =
                    inner.shared.large_slots.clone().acquire_owned().await.expect("never closed");
                let max_workers =
                    pending.len().min(inner.shared.concurrency_cap(MAX_UPLOAD_WORKERS));
                let mut extra_permits = Vec::with_capacity(max_workers.saturating_sub(1));
                for _ in 1..max_workers {
                    match inner.shared.large_slots.clone().try_acquire_owned() {
                        Ok(permit) => extra_permits.push(permit),
                        Err(_) => break,
                    }
                }
                if !extra_permits.is_empty() {
                    inner.shared.prewarm(extra_permits.len());
                }
                let queue = Arc::new(Mutex::new(pending));
                let sent_this_attempt = Arc::new(AtomicU64::new(0));
                let cancel = CancellationToken::new();

                let run_worker =
                    |mut client: Option<Client>, permit: tokio::sync::OwnedSemaphorePermit| {
                        let inner = inner.clone();
                        let file = file.clone();
                        let upload = upload.clone();
                        let queue = queue.clone();
                        let sent_this_attempt = sent_this_attempt.clone();
                        let cancel = cancel.clone();
                        async move {
                            let _permit = permit;
                            loop {
                                if cancel.is_cancelled() {
                                    if let Some(c) = client {
                                        c.return_to_pool();
                                    }
                                    return Ok(());
                                }
                                let number = queue.lock().unwrap().pop_front();
                                let Some(number) = number else {
                                    if let Some(c) = client {
                                        c.return_to_pool();
                                    }
                                    return Ok(());
                                };
                                let mut active = match client.take() {
                                    Some(c) => c,
                                    None => match inner.prepare_client(false).await {
                                        Ok(c) => c,
                                        Err(error) => {
                                            cancel.cancel();
                                            return Err(error);
                                        }
                                    },
                                };
                                let offset = (number as u64 - 1) * upload.part;
                                let length = upload.part.min(size - offset);
                                let request = upload.part_request(number);
                                let upload_res = stream_part(
                                    &mut active,
                                    &request,
                                    file.clone(),
                                    offset,
                                    length,
                                    local,
                                    base_confirmed,
                                    size,
                                    &sent_this_attempt,
                                    &cancel,
                                    progress,
                                )
                                .await;
                                match upload_res {
                                    Ok(headers) => {
                                        let tag = headers
                                            .get(ETAG)
                                            .and_then(|tag| tag.to_str().ok())
                                            .ok_or_else(|| {
                                                Error::new(
                                                    ErrorKind::Server,
                                                    text!(
                                                        "{path}: the server didn't confirm it",
                                                        path = terms.path
                                                    ),
                                                )
                                            })?;
                                        upload.store_part(number, tag.to_owned(), length);
                                        client = Some(active);
                                    }
                                    Err(refusal) if refusal.code == "NoSuchUpload" => {
                                        active.close();
                                        upload.gone();
                                        cancel.cancel();
                                        return Err(forgotten(&upload.place));
                                    }
                                    Err(refusal) => {
                                        active.close();
                                        cancel.cancel();
                                        return Err(refusal.into());
                                    }
                                }
                            }
                        }
                    };

                let mut workers = Vec::with_capacity(1 + extra_permits.len());
                workers.push(run_worker(Some(client), base_permit));
                for permit in extra_permits {
                    workers.push(run_worker(None, permit));
                }
                let results = join_all(workers).await;
                let mut first_error: Option<Error> = None;
                for res in results {
                    if let Err(error) = res {
                        let replace = first_error
                            .as_ref()
                            .is_none_or(|prev| prev.is_transient() && !error.is_transient());
                        if replace {
                            first_error = Some(error);
                        }
                    }
                }
                if let Some(error) = first_error {
                    return Err(error);
                }
                client = inner.prepare_client(false).await?;
            }

            check_local(local, version)?;
            let was_completing = upload.was_completing();
            let mut condition = None;
            if was_completing || terms.expect != Expect::Anything {
                let current = client.look(&upload.place).await?;
                // If a previous CompleteMultipartUpload reply was lost, check whether the object
                // now at the destination is provably ours (byte-for-byte), not merely same size.
                if was_completing
                    && current.as_ref().and_then(Head::size) == Some(size)
                    && remote_matches_file(&mut client, place, file.clone(), size).await?
                {
                    upload.gone();
                    client.return_to_pool();
                    return Ok(());
                }
                if terms.expect != Expect::Anything {
                    terms
                        .expect
                        .check(&terms.path, current.as_ref().map(Head::metadata).as_ref())?;
                    condition = terms.condition(&client.shared, current.as_ref());
                }
            }
            let has_condition = condition.is_some();
            match upload.complete_checked(&mut client, condition).await {
                Ok(_) => {
                    client.return_to_pool();
                    Ok(())
                }
                Err(refusal) if refusal.code == "NoSuchUpload" => {
                    if was_completing
                        && remote_matches_file(&mut client, place, file.clone(), size).await?
                    {
                        client.return_to_pool();
                        return Ok(());
                    }
                    Err(forgotten(&upload.place))
                }
                Err(refusal) => {
                    let clean_http = refusal.status.is_some();
                    let error = terms.explain(&client.shared, has_condition, refusal);
                    if was_completing
                        && matches!(error.kind, ErrorKind::AlreadyExists | ErrorKind::RemoteChanged)
                        && remote_matches_file(&mut client, place, file.clone(), size).await?
                    {
                        upload.gone();
                        client.return_to_pool();
                        return Ok(());
                    }
                    if clean_http {
                        client.return_to_pool();
                    }
                    Err(error)
                }
            }
        };

        match attempt.await {
            Ok(()) => {
                progress(Progress { transferred: size, total: Some(size) });
                return Ok(());
            }
            Err(error) => {
                session.note(&error);
                let now_confirmed =
                    staged.as_ref().map_or(confirmed_before, |u| u.confirmed.load(SeqCst));
                if let Err(fatal) = patience.after(error, now_confirmed).await {
                    if let Some(upload) = staged.take()
                        && !(fatal.is_transient() && upload.will_go_on())
                        && let Ok(mut client) = inner.prepare_client(false).await
                    {
                        upload.abort(&mut client).await;
                        client.return_to_pool();
                    }
                    return Err(fatal);
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_part(
    client: &mut Client,
    request: &Request,
    file: Arc<std::fs::File>,
    offset: u64,
    length: u64,
    local: &Path,
    base_confirmed: u64,
    total_size: u64,
    sent_this_attempt: &Arc<AtomicU64>,
    cancel: &CancellationToken,
    progress: &(dyn Fn(Progress) + Send + Sync),
) -> Result<HeaderMap, Refusal> {
    let (tx, rx) = mpsc::channel::<Bytes>(2);
    let source: Source = Arc::new(Mutex::new(rx));
    let local_display = local.display().to_string();

    let reader = async {
        let mut cursor = offset;
        let end = offset + length;
        while cursor < end {
            if cancel.is_cancelled() {
                return Ok(());
            }
            let chunk_len = usize::try_from((end - cursor).min(STREAM_CHUNK as u64)).unwrap();
            let f = file.clone();
            let read_at = cursor;
            let buf = tokio::task::spawn_blocking(move || -> io::Result<Vec<u8>> {
                let mut buf = vec![0u8; chunk_len];
                read_exact_at(&f, &mut buf, read_at)?;
                Ok(buf)
            })
            .await
            .map_err(|e| Error::new(ErrorKind::LocalIo, e.to_string()))?
            .map_err(|e| {
                if e.kind() == io::ErrorKind::UnexpectedEof {
                    Error::new(
                        ErrorKind::LocalChanged,
                        text!("{path} changed while it was being uploaded", path = local_display),
                    )
                } else {
                    Error::local(text!("cannot read {local}", local = local_display), e)
                }
            })?;
            cursor += chunk_len as u64;
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Ok(()),
                res = tx.send(Bytes::from(buf)) => {
                    if res.is_err() {
                        return Ok(());
                    }
                }
            }
            let sent = sent_this_attempt.fetch_add(chunk_len as u64, SeqCst) + chunk_len as u64;
            let transferred = (base_confirmed + sent).min(total_size);
            progress(Progress { transferred, total: Some(total_size) });
        }
        drop(tx);
        Ok::<(), Error>(())
    };

    let sender = async {
        // Move `source` in so dropping `sender` closes `rx` and unblocks `reader` immediately.
        let source = source;
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(Error::lost(text!("{place}: upload cancelled", place = request.place)).into()),
            res = client.upload(request, &source, length) => res,
        }
    };
    let (read_res, send_res) = tokio::join!(reader, sender);
    read_res?;
    send_res
}
