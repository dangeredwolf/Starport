//! Talks to the server: one connection at a time, signed requests, and errors in plain words.

use std::{
    collections::{HashMap, VecDeque},
    fmt,
    pin::Pin,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
    },
    time::{Duration, Instant, SystemTime},
};

use hyper::{
    HeaderMap, Method, Response, StatusCode, Uri,
    body::{Body, Bytes, Incoming},
    header::{CONTENT_LENGTH, DATE, HOST, HeaderName, HeaderValue, USER_AGENT},
};
use starport_text::text;
use tokio::sync::{Semaphore, oneshot};

use super::{
    S3Target,
    sign::{self, Credentials, UNSIGNED},
    xml::{self, Fault},
};
use crate::{
    Error, ErrorKind, Interaction, RemotePath, Result,
    error::deadline,
    http::{
        Endpoint, Feed, Line, PAUSES, Payload, REPLY, Refusal, Source, USER, Unanswered, date,
        encode, read_all,
    },
};

/// A bucket and what is in it. Without a bucket, the list of them.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Place {
    pub bucket: Option<String>,
    /// Empty for the bucket itself. Folders end with a slash.
    pub key: Vec<u8>,
}

impl Place {
    pub fn new(path: &RemotePath) -> Self {
        let bytes = path.as_bytes();
        // Paths without a slash in front start at the list of buckets as well.
        let bytes =
            bytes.strip_prefix(b".").filter(|b| b.is_empty() || b[0] == b'/').unwrap_or(bytes);
        let bytes = bytes.strip_prefix(b"/").unwrap_or(bytes);
        let (bucket, key) = match bytes.iter().position(|b| *b == b'/') {
            Some(at) => (&bytes[..at], &bytes[at + 1..]),
            None => (bytes, &[][..]),
        };
        let bucket = String::from_utf8_lossy(bucket).into_owned();
        Self { bucket: Some(bucket).filter(|name| !name.is_empty()), key: key.to_vec() }
    }

    /// What the keys of everything in this folder start with.
    pub fn as_folder(&self) -> Self {
        let mut folder = self.clone();
        if !folder.key.is_empty() {
            folder.key.push(b'/');
        }
        folder
    }

    pub fn with_key(&self, key: impl Into<Vec<u8>>) -> Self {
        Self { bucket: self.bucket.clone(), key: key.into() }
    }
}

impl fmt::Display for Place {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(bucket) = &self.bucket else { return f.write_str(&text!("the list of buckets")) };
        match self.key.is_empty() {
            true => write!(f, "/{bucket}"),
            false => write!(f, "/{bucket}/{}", String::from_utf8_lossy(&self.key)),
        }
    }
}

#[derive(Clone)]
pub struct Request {
    pub method: Method,
    pub place: Place,
    pub query: Vec<(&'static str, String)>,
    pub headers: HeaderMap,
    pub contents: Bytes,
    /// How long the server may take to begin its answer, and to go on with it.
    pub patience: Duration,
}

impl Request {
    pub fn new(method: Method, place: &Place) -> Self {
        Self {
            method,
            place: place.clone(),
            query: vec![],
            headers: HeaderMap::new(),
            contents: Bytes::new(),
            patience: REPLY,
        }
    }

    pub fn query(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.query.push((name, value.into()));
        self
    }

    pub fn header(mut self, name: &'static str, value: impl AsRef<[u8]>) -> Self {
        // All of them are lowercase names, and values that a server gave us or that are ASCII.
        if let Ok(value) = HeaderValue::from_bytes(value.as_ref()) {
            self.headers.insert(HeaderName::from_static(name), value);
        }
        self
    }
}

const MAX_IDLE_LINES: usize = 32;
/// Drop pooled keep-alive sockets after this idle age so dead connections don't accumulate.
const IDLE_TTL: Duration = Duration::from_secs(60);
/// Shared concurrency cap across all concurrent large-file transfers in a session.
pub(super) const MAX_LARGE_WORKERS: usize = 8;
const THROTTLE_MIN: usize = 2;
const THROTTLE_MAX: usize = 32;

/// Whether the server enforces `If-None-Match` / `If-Match` on writes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Conditions {
    /// Assumed supported (send conditions), not yet proven enforced.
    #[default]
    Unverified,
    /// Server returned 412 when repeating a conditional PUT on a key we just wrote.
    Verified,
    /// Server returned 400/501 or silently ignored `If-None-Match: *` (e.g. Garage).
    Unsupported,
}

struct Throttle {
    limit: AtomicUsize,
    streak: AtomicUsize,
}

impl Default for Throttle {
    fn default() -> Self {
        Self { limit: AtomicUsize::new(THROTTLE_MAX), streak: AtomicUsize::new(0) }
    }
}

/// What all connections to a server have in common.
pub struct Shared {
    pub target: S3Target,
    /// Set once the server has let us in, `None` if that was without any.
    pub credentials: OnceLock<Option<Credentials>>,
    pub endpoint: Arc<Endpoint>,
    learned: Mutex<Learned>,
    /// True once at least one connection has passed certificate verification.
    introduced: AtomicBool,
    /// Reusable keep-alive HTTP/1.1 lines for bulk and parallel operations, with last-used time.
    idle_lines: Mutex<Vec<(Line, Instant)>>,
    /// In-flight pre-warmed lines that callers can await instead of opening duplicate sockets.
    warming_lines: Mutex<VecDeque<oneshot::Receiver<Option<Line>>>>,
    /// Shared cap on concurrent large-file range/part workers across the whole session.
    pub(super) large_slots: Arc<Semaphore>,
    /// Ensures the once-per-session `If-None-Match: *` enforcement probe runs only once.
    probing_conditions: AtomicBool,
    throttle: Throttle,
}

/// What can only be found out by asking.
#[derive(Default)]
struct Learned {
    region: Option<String>,
    /// Amazon has buckets elsewhere than where one asks.
    regions: HashMap<String, String>,
    /// How far the server's clock is ahead of ours, in seconds.
    clock: i64,
    /// Each bucket goes by a host name of its own instead of a path.
    has_bucket_hosts: bool,
    conditions: Conditions,
    /// Many that know conditions for storing files came to know them for deleting much later.
    lacks_delete_conditions: bool,
    /// The same for copies.
    lacks_copy_conditions: bool,
    lacks_access_lists: bool,
    /// Where the last connection went, as the next one probably will as well.
    host: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct Route {
    host: String,
    prefix: String,
    region: String,
}

/// Encoded, as it goes into addresses.
fn path_in(prefix: &str, place: &Place) -> String {
    format!("{prefix}{}", encode(&place.key, true))
}

/// Servers check that a request was meant for their region. Many have it in their name:
/// `s3.eu-central-1.example.com`. If this guess is wrong, they say so.
fn region_of(host: &str) -> &str {
    let labels: Vec<_> = host.split('.').collect();
    let is_address = host.contains(':') || host.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    match labels[..] {
        _ if is_address => DEFAULT_REGION,
        ["s3", "dualstack", region, "amazonaws", ..] => region,
        [first, "amazonaws", ..] => first.strip_prefix("s3-").unwrap_or(DEFAULT_REGION),
        ["s3" | "s3-fips", region, _, _, ..] => region,
        _ => DEFAULT_REGION,
    }
}

const DEFAULT_REGION: &str = "us-east-1";

/// The end of Amazon's host names, which are the same everywhere but for the region.
fn amazon(host: &str) -> Option<&'static str> {
    ["amazonaws.com", "amazonaws.com.cn"]
        .into_iter()
        .find(|domain| host.starts_with("s3") && host.ends_with(&format!(".{domain}")))
}

impl Shared {
    pub fn new(target: S3Target, route: crate::Route) -> Result<Self> {
        let endpoint = Arc::new(Endpoint::new("S3", target.port, target.encrypted, route)?);
        Ok(Self {
            target,
            credentials: OnceLock::new(),
            endpoint,
            learned: Mutex::default(),
            introduced: AtomicBool::new(false),
            idle_lines: Mutex::default(),
            warming_lines: Mutex::default(),
            large_slots: Arc::new(Semaphore::new(MAX_LARGE_WORKERS)),
            probing_conditions: AtomicBool::new(false),
            throttle: Throttle::default(),
        })
    }

    pub fn is_introduced(&self) -> bool {
        self.introduced.load(Relaxed)
    }

    pub fn mark_introduced(&self) {
        self.introduced.store(true, Relaxed);
    }

    /// Takes a fresh idle line if one is ready (dropping any past `IDLE_TTL`), otherwise awaits
    /// an in-flight pre-warmed line before falling back to a brand-new connection.
    pub async fn take_line_async(&self) -> Line {
        {
            let mut idle = self.idle_lines.lock().unwrap();
            let now = Instant::now();
            while let Some((line, returned_at)) = idle.pop() {
                if now.saturating_duration_since(returned_at) < IDLE_TTL {
                    return line;
                }
            }
        }
        loop {
            let rx = self.warming_lines.lock().unwrap().pop_front();
            let Some(rx) = rx else {
                return Line::new(self.endpoint.clone());
            };
            if let Ok(Some(line)) = rx.await {
                return line;
            }
        }
    }

    pub fn put_line(&self, line: Line) {
        if line.host().is_none() {
            return;
        }
        let now = Instant::now();
        let mut idle = self.idle_lines.lock().unwrap();
        idle.retain(|(_, at)| now.saturating_duration_since(*at) < IDLE_TTL);
        if idle.len() < MAX_IDLE_LINES {
            idle.push((line, now));
        }
    }

    pub fn clear_idle(&self) {
        self.idle_lines.lock().unwrap().clear();
        self.warming_lines.lock().unwrap().clear();
        self.introduced.store(false, Relaxed);
    }

    /// Drops pooled idle sockets without clearing certificate introduction state.
    pub fn drop_idle_lines(&self) {
        self.idle_lines.lock().unwrap().clear();
    }

    pub fn note_throttled(&self) {
        self.throttle.streak.store(0, Relaxed);
        let _ = self.throttle.limit.try_update(Relaxed, Relaxed, |current| {
            let next = (current / 2).max(THROTTLE_MIN);
            (next != current).then_some(next)
        });
    }

    pub fn note_ok(&self) {
        let current = self.throttle.limit.load(Relaxed);
        if current >= THROTTLE_MAX {
            return;
        }
        let streak = self.throttle.streak.fetch_add(1, Relaxed) + 1;
        if streak >= 16 {
            self.throttle.streak.store(0, Relaxed);
            let _ = self.throttle.limit.try_update(Relaxed, Relaxed, |cur| {
                let next = (cur + 1).min(THROTTLE_MAX);
                (next != cur).then_some(next)
            });
        }
    }

    pub fn concurrency_cap(&self, wanted: usize) -> usize {
        wanted.min(self.throttle.limit.load(Relaxed)).max(1)
    }

    /// Opens keep-alive connections in the background up to `target` pooled + warming lines.
    /// Uses `Weak<Shared>` so tasks never keep the session alive after a transfer finishes, and
    /// staggers launches in small batches to avoid overflowing the server's accept backlog.
    pub fn prewarm(self: &Arc<Self>, target: usize) {
        if !self.is_introduced() {
            return;
        }
        let target = self.concurrency_cap(target).min(MAX_IDLE_LINES);
        let idle = self.idle_lines.lock().unwrap().len();
        let warming = self.warming_lines.lock().unwrap().len();
        let needed = target.saturating_sub(idle + warming);
        if needed == 0 {
            return;
        }
        let last = self.learned.lock().unwrap().host.clone();
        let host = last.unwrap_or_else(|| self.route(None).host);
        let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
        let mut senders = Vec::with_capacity(needed);
        {
            let mut queue = self.warming_lines.lock().unwrap();
            for _ in 0..needed {
                let (tx, rx) = oneshot::channel();
                queue.push_back(rx);
                senders.push(tx);
            }
        }
        for (index, tx) in senders.into_iter().enumerate() {
            let weak = Arc::downgrade(self);
            let host = host.clone();
            let delay = Duration::from_millis((index / 4) as u64);
            runtime.spawn(async move {
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                if tx.is_closed() {
                    return;
                }
                let Some(shared) = weak.upgrade() else { return };
                let mut line = Line::new(shared.endpoint.clone());
                let result = if line.ready(&host).await.is_ok() { Some(line) } else { None };
                let _ = tx.send(result);
            });
        }
    }

    fn route(&self, bucket: Option<&str>) -> Route {
        let learned = self.learned.lock().unwrap();
        let mut host = self.target.host.clone();
        let own = region_of(&host).to_owned();
        let region = bucket
            .and_then(|bucket| learned.regions.get(bucket))
            .or(self.target.region.as_ref())
            .or(learned.region.as_ref())
            .unwrap_or(&own)
            .clone();
        if let Some(domain) = amazon(&host)
            && region != own
        {
            host = format!("s3.{region}.{domain}");
        }
        let prefix = match bucket {
            Some(bucket) if learned.has_bucket_hosts => {
                host = format!("{bucket}.{host}");
                "/".to_owned()
            }
            Some(bucket) => format!("/{}/", encode(bucket.as_bytes(), false)),
            None => "/".to_owned(),
        };
        Route { host, prefix, region }
    }

    /// What time it is for the server.
    fn now(&self) -> SystemTime {
        let clock = self.learned.lock().unwrap().clock;
        let ahead = Duration::from_secs(clock.unsigned_abs());
        let now = SystemTime::now();
        if clock < 0 { now - ahead } else { now + ahead }
    }

    /// Where anyone can download a file until `lifetime` is over. Without `credentials`, it has to
    /// be open to everyone, and stays that way. This does not ask the server, so it is only right if
    /// there has been a request for the same bucket.
    pub fn link(
        &self,
        place: &Place,
        credentials: Option<&Credentials>,
        lifetime: Duration,
    ) -> String {
        let Route { host, prefix, region } = self.route(place.bucket.as_deref());
        let path = path_in(&prefix, place);
        let host = self.endpoint.authority(&host);
        let scheme = if self.target.encrypted { "https" } else { "http" };
        let address = format!("{scheme}://{host}{path}");
        match credentials {
            Some(credentials) => {
                let now = self.now();
                let query = sign::presign(&path, &host, credentials, &region, now, lifetime);
                format!("{address}?{query}")
            }
            None => address,
        }
    }

    /// Whether the server refused because of something that we can do differently.
    fn learn(&self, request: &Request, headers: &HeaderMap, fault: &Fault) -> bool {
        let bucket = request.place.bucket.as_deref();
        let used = self.route(bucket);
        let mut learned = self.learned.lock().unwrap();
        let region = headers.get("x-amz-bucket-region").and_then(|value| value.to_str().ok());
        if let Some(region) = region.or(fault.region.as_deref())
            && region != used.region
            && region.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            tracing::debug!(region, ?bucket, "this is where it is");
            match bucket {
                Some(bucket) if amazon(&self.target.host).is_some() => {
                    learned.regions.insert(bucket.to_owned(), region.to_owned());
                }
                _ if self.target.region.is_none() => learned.region = Some(region.to_owned()),
                _ => return false,
            }
            return true;
        }
        if fault.code == "RequestTimeTooSkewed"
            && let Some(theirs) =
                headers.get(DATE).and_then(|value| value.to_str().ok()).and_then(date)
        {
            let seconds =
                |time| jiff::Timestamp::try_from(time).map_or(0, jiff::Timestamp::as_second);
            let clock = seconds(theirs) - seconds(SystemTime::now());
            let is_news = (clock - learned.clock).abs() > 60;
            learned.clock = clock;
            tracing::debug!(clock, "the server has a different time");
            return is_news;
        }
        // `PathStyleDomainForbidden` and `SecondLevelDomainForbidden`.
        if fault.code.ends_with("DomainForbidden") && bucket.is_some() {
            return !std::mem::replace(&mut learned.has_bucket_hosts, true);
        }
        false
    }

    /// Whether changes can be made to depend on what is there. Assumed until the server objects.
    pub fn has_conditions(&self) -> bool {
        self.learned.lock().unwrap().conditions != Conditions::Unsupported
    }

    /// Whether the server has been proven to enforce `If-None-Match: *` (by returning 412).
    pub fn conditions_verified(&self) -> bool {
        self.learned.lock().unwrap().conditions == Conditions::Verified
    }

    pub fn mark_conditions_verified(&self) {
        let mut learned = self.learned.lock().unwrap();
        if learned.conditions == Conditions::Unverified {
            learned.conditions = Conditions::Verified;
        }
    }

    /// Whether a refusal may mean that the server does not know conditions. Once it has shown that it
    /// does, there is no reason to do without.
    pub fn may_lack_conditions(&self, refusal: &Refusal) -> bool {
        /// All of these come with the same status, but are about something else.
        const UNRELATED: [&str; 16] = [
            "BadDigest",
            "EntityTooLarge",
            "EntityTooSmall",
            "ExpiredToken",
            "IncompleteBody",
            "InvalidBucketName",
            "InvalidDigest",
            "InvalidPart",
            "InvalidPartOrder",
            "InvalidStorageClass",
            "InvalidToken",
            "KeyTooLongError",
            "MalformedXML",
            "RequestTimeout",
            "TokenRefreshRequired",
            "XAmzContentSHA256Mismatch",
        ];
        !self.conditions_verified()
            && match refusal.status {
                Some(StatusCode::NOT_IMPLEMENTED) => true,
                Some(StatusCode::BAD_REQUEST) => !UNRELATED.contains(&refusal.code.as_str()),
                _ => false,
            }
    }

    pub fn try_begin_condition_probe(&self) -> bool {
        !self.probing_conditions.swap(true, Relaxed)
    }

    pub fn cancel_condition_probe(&self) {
        self.probing_conditions.store(false, Relaxed);
    }

    pub fn give_up_conditions(&self) {
        self.learned.lock().unwrap().conditions = Conditions::Unsupported;
    }

    /// Like [`has_conditions`](Self::has_conditions), but for deleting.
    pub fn has_delete_conditions(&self) -> bool {
        !self.learned.lock().unwrap().lacks_delete_conditions
    }

    pub fn give_up_delete_conditions(&self) {
        self.learned.lock().unwrap().lacks_delete_conditions = true;
    }

    /// Like [`has_conditions`](Self::has_conditions), but for what a copy may replace.
    pub fn has_copy_conditions(&self) -> bool {
        !self.learned.lock().unwrap().lacks_copy_conditions
    }

    pub fn give_up_copy_conditions(&self) {
        self.learned.lock().unwrap().lacks_copy_conditions = true;
    }

    pub fn has_access_lists(&self) -> bool {
        !self.learned.lock().unwrap().lacks_access_lists
    }

    pub fn give_up_access_lists(&self) {
        self.learned.lock().unwrap().lacks_access_lists = true;
    }
}

/// One connection, replaced as needed: servers close them after a while, or after every answer, and
/// buckets may be on different hosts.
pub struct Client {
    pub shared: Arc<Shared>,
    pub credentials: Option<Credentials>,
    line: Line,
}

impl Client {
    pub fn new(shared: Arc<Shared>) -> Self {
        let credentials = shared.credentials.get().cloned().flatten();
        let line = Line::new(shared.endpoint.clone());
        Self { shared, credentials, line }
    }

    pub async fn from_pool(shared: Arc<Shared>) -> Self {
        let credentials = shared.credentials.get().cloned().flatten();
        let line = shared.take_line_async().await;
        Self { shared, credentials, line }
    }

    pub fn return_to_pool(self) {
        self.shared.put_line(self.line);
    }

    pub fn close(&mut self) {
        self.line.close();
    }

    /// Connects, leaving it to the user whether to trust a certificate that the system does not.
    pub async fn introduce(&mut self, interaction: &dyn Interaction) -> Result<()> {
        let last = self.shared.learned.lock().unwrap().host.clone();
        let host = last.unwrap_or_else(|| self.shared.route(None).host);
        self.line.introduce(&host, interaction).await?;
        self.shared.mark_introduced();
        Ok(())
    }

    /// Any answer at all shows that the server is there.
    pub async fn ping(&mut self) -> Result<()> {
        let host = match self.line.host() {
            Some(host) => host.to_owned(),
            None => self.shared.route(None).host,
        };
        self.line.ping(&host).await
    }

    /// Sends a request and waits until the answer begins. There is no deadline for a stream, as
    /// how long that takes is up to whoever feeds it.
    async fn send(
        &mut self,
        request: &Request,
        payload: Payload,
    ) -> Result<Response<Incoming>, Unanswered> {
        let Route { host, prefix, region } = self.shared.route(request.place.bucket.as_deref());
        let path = path_in(&prefix, &request.place);
        // Without the slash if it is about the bucket itself. Some servers mind.
        let path = match request.place.key.is_empty() && path.len() > 1 {
            true => path.trim_end_matches('/').to_owned(),
            false => path,
        };
        let pairs: Vec<_> = request.query.iter().map(|(name, value)| (*name, &**value)).collect();
        let query = sign::query(&pairs);
        let mut headers = request.headers.clone();
        headers.insert(HOST, self.shared.endpoint.host_header(&host)?);
        if let Some(credentials) = &self.credentials {
            let contents = match &payload {
                Payload::Whole(contents) => sign::hash(contents),
                Payload::Stream(_) => UNSIGNED.to_owned(),
            };
            let now = self.shared.now();
            let method = &request.method;
            let headers = &mut headers;
            sign::sign(method, &path, &query, headers, &contents, credentials, &region, now);
        }
        // Not signed, as proxies are free to change them.
        headers.insert(USER_AGENT, HeaderValue::from_static(USER));
        if matches!(request.method, Method::PUT | Method::POST) {
            headers.insert(CONTENT_LENGTH, payload.len().into());
        }
        let address = if query.is_empty() { path } else { format!("{path}?{query}") };
        let limit = matches!(payload, Payload::Whole(_)).then_some(request.patience);
        let mut message = hyper::Request::new(payload);
        *message.method_mut() = request.method.clone();
        *message.uri_mut() = Uri::try_from(address)
            .map_err(|e| Error::new(ErrorKind::InvalidInput, format!("{}: {e}", request.place)))?;
        *message.headers_mut() = headers;

        let started = std::time::Instant::now();
        let was_open = self.line.host().is_some();
        let sender = match self.line.ready(&host).await {
            Ok(sender) => sender,
            Err(error) => {
                if error.is_transient() {
                    self.shared.introduced.store(false, Relaxed);
                }
                return Err(error.into());
            }
        };
        let ready_ms = started.elapsed().as_millis();
        self.shared.learned.lock().unwrap().host = Some(host.clone());
        let answer = async {
            Ok(sender.send_request(message).await.map_err(|e| Unanswered {
                was_sent: !e.is_canceled(),
                error: match e.is_parse() {
                    true => Error::new(
                        ErrorKind::Server,
                        text!("{host} is not an S3 server ({error})", error = e),
                    ),
                    false => Error::lost(text!(
                        "{place}: the connection was lost ({error})",
                        error = e,
                        place = request.place
                    )),
                },
            }))
        };
        let answer = match limit {
            Some(limit) => deadline(limit, "answering", answer).await,
            None => answer.await,
        };
        let answer = answer.map_err(Unanswered::from).flatten();
        tracing::debug!(
            method = %request.method,
            place = %request.place,
            query = %query,
            was_open,
            ready_ms,
            total_ms = started.elapsed().as_millis(),
            status = ?answer.as_ref().ok().map(|r| r.status().as_u16()),
            "s3 request"
        );
        if answer.is_err() {
            self.line.close();
        }
        answer
    }

    /// Sends a request that can be repeated, and does so if there is reason to.
    pub async fn fetch(&mut self, request: &Request) -> Result<Response<Incoming>, Refusal> {
        let mut pauses = PAUSES.into_iter();
        let mut lessons = 0;
        let mut was_used = self.line.host().is_some();
        let is_harmless = matches!(request.method, Method::GET | Method::HEAD);
        loop {
            let response = match self.send(request, Payload::Whole(request.contents.clone())).await
            {
                Ok(response) => response,
                // Servers hang up on idle connections, which may be just when we use them again.
                Err(Unanswered { error, was_sent })
                    if was_used
                        && (is_harmless || !was_sent)
                        && error.kind == ErrorKind::ConnectionLost =>
                {
                    // If one pooled idle line died, peers from the same burst may also be dead.
                    self.shared.drop_idle_lines();
                    was_used = false;
                    continue;
                }
                Err(Unanswered { error, .. }) => return Err(error.into()),
            };
            if response.status().is_success() {
                self.shared.note_ok();
                return Ok(response);
            }
            let (refusal, is_lesson) = self.refusal(request, response).await?;
            if is_throttled(&refusal) {
                self.shared.note_throttled();
            }
            if is_lesson && lessons < 3 {
                lessons += 1;
            } else if refusal.error.is_transient()
                && let Some(pause) = pauses.next()
            {
                tracing::debug!(error = %refusal.error, "asking again");
                tokio::time::sleep(pause).await;
            } else {
                return Err(refusal);
            }
        }
    }

    /// Like [`fetch`](Self::fetch), and reads the whole answer.
    pub async fn call(&mut self, request: &Request) -> Result<(HeaderMap, String), Refusal> {
        let (head, body) = self.fetch(request).await?.into_parts();
        let answer = read_all(body, request.patience, &request.place).await?;
        // Things that take long begin with “OK” before that is certain.
        if request.method != Method::GET
            && let Some(fault) = xml::fault(&answer)
        {
            return Err(explain(request, None, fault));
        }
        Ok((head.headers, answer))
    }

    /// Sends the next `length` bytes that come out of `source`, which is possible only once.
    pub async fn upload(
        &mut self,
        request: &Request,
        source: &Source,
        length: u64,
    ) -> Result<HeaderMap, Refusal> {
        let mut was_used = self.line.host().is_some();
        let response = loop {
            let payload =
                Payload::Stream(Feed { source: source.clone(), left: length, sent: None });
            match self.send(request, payload).await {
                Ok(response) => break response,
                Err(Unanswered { error, was_sent })
                    if was_used && !was_sent && error.kind == ErrorKind::ConnectionLost =>
                {
                    self.shared.drop_idle_lines();
                    was_used = false;
                    continue;
                }
                Err(unanswered) => return Err(unanswered.error.into()),
            }
        };
        if response.status().is_success() {
            self.shared.note_ok();
            let (head, body) = response.into_parts();
            read_all(body, request.patience, &request.place).await?;
            return Ok(head.headers);
        }
        let (mut refusal, is_lesson) = self.refusal(request, response).await?;
        if is_throttled(&refusal) {
            self.shared.note_throttled();
        }
        // Probably still in the middle of sending.
        self.line.close();
        if is_lesson {
            refusal.error.kind = ErrorKind::ConnectionLost;
        }
        Err(refusal)
    }

    /// Also says whether there is something to be learned from it, and so another try worth it.
    async fn refusal(
        &mut self,
        request: &Request,
        response: Response<Incoming>,
    ) -> Result<(Refusal, bool)> {
        let (head, body) = response.into_parts();
        let answer = read_all(body, request.patience, &request.place).await?;
        let fault = xml::fault(&answer).unwrap_or_default();
        let is_lesson = self.shared.learn(request, &head.headers, &fault);
        Ok((explain(request, Some(head.status), fault), is_lesson))
    }
}

pub fn is_throttled(refusal: &Refusal) -> bool {
    matches!(refusal.code.as_str(), "SlowDown" | "ServiceUnavailable")
        || matches!(
            refusal.status,
            Some(StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE)
        )
}

/// Reads an HTTP body into raw bytes, enforcing `patience` per frame and an optional byte `limit`.
pub async fn read_bytes(
    mut body: Incoming,
    patience: Duration,
    subject: &(dyn fmt::Display + Sync),
    limit: Option<usize>,
    hint: Option<usize>,
) -> Result<Vec<u8>> {
    let cap = hint.unwrap_or(0).min(limit.unwrap_or(usize::MAX));
    let mut out = Vec::with_capacity(cap);
    let lost = |problem: &dyn fmt::Display| {
        Error::lost(text!("{subject}: the connection was lost ({problem})"))
    };
    loop {
        let piece = deadline(patience, "answering", async {
            Ok(std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await)
        });
        let Some(piece) = piece.await? else { break };
        if let Ok(data) = piece.map_err(|e| lost(&e))?.into_data() {
            if let Some(limit) = limit
                && out.len().saturating_add(data.len()) > limit
            {
                return Err(Error::new(
                    ErrorKind::TooLarge,
                    text!("{subject} is larger than {limit} bytes"),
                ));
            }
            out.extend_from_slice(&data);
        }
    }
    Ok(out)
}

fn explain(request: &Request, status: Option<StatusCode>, fault: Fault) -> Refusal {
    let kind = match fault.code.as_str() {
        "NoSuchKey" | "NoSuchBucket" | "NoSuchUpload" | "InvalidBucketName" => ErrorKind::NotFound,
        "InvalidAccessKeyId"
        | "SignatureDoesNotMatch"
        | "ExpiredToken"
        | "InvalidToken"
        | "Unauthorized" => ErrorKind::AuthenticationFailed,
        "PreconditionFailed" => ErrorKind::RemoteChanged,
        // Archived files have to be brought back before they can be read.
        "InvalidObjectState" | "NotImplemented" | "MethodNotAllowed" => ErrorKind::Unsupported,
        "KeyTooLongError" | "InvalidURI" => ErrorKind::InvalidInput,
        "SlowDown"
        | "ServiceUnavailable"
        | "InternalError"
        | "RequestTimeout"
        | "OperationAborted"
        | "ConditionalRequestConflict" => ErrorKind::ConnectionLost,
        _ => match status.map_or(0, |status| status.as_u16()) {
            401 => ErrorKind::AuthenticationFailed,
            403 => ErrorKind::PermissionDenied,
            404 => ErrorKind::NotFound,
            405 | 501 => ErrorKind::Unsupported,
            408 | 429 | 500 | 502..=504 => ErrorKind::ConnectionLost,
            412 => ErrorKind::RemoteChanged,
            _ => ErrorKind::Server,
        },
    };
    // Some answers have no room for a reason.
    let reason = match (&*fault.message, &*fault.code, kind) {
        ("", "", ErrorKind::NotFound) => text!("no such file or folder"),
        ("", "", ErrorKind::PermissionDenied) => text!("access denied"),
        ("", "", ErrorKind::Server) if str::from_utf8(&request.place.key).is_err() => {
            text!("S3 needs names to be UTF-8")
        }
        ("", "", _) => match status {
            Some(status) => text!("the server answered “{status}”"),
            None => text!("the server gave no reason"),
        },
        ("", code, _) => code.to_owned(),
        (message, ..) => message.to_owned(),
    };
    let error = Error::new(kind, format!("{}: {reason}", request.place));
    Refusal { status, code: fault.code, error }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shared(host: &str, region: Option<&str>) -> Shared {
        let target = S3Target {
            host: host.into(),
            port: None,
            access_key: None,
            region: region.map(Into::into),
            encrypted: true,
        };
        Shared::new(target, crate::Route::default()).unwrap()
    }

    fn route(shared: &Shared, bucket: &str) -> (String, String, String) {
        let Route { host, prefix, region } = shared.route(Some(bucket));
        (host, prefix, region)
    }

    fn refuse(shared: &Shared, bucket: &str, code: &str, region: Option<&str>) -> bool {
        let place = Place { bucket: Some(bucket.into()), key: vec![] };
        let fault = Fault { code: code.into(), region: region.map(Into::into), ..Fault::default() };
        shared.learn(&Request::new(Method::GET, &place), &HeaderMap::new(), &fault)
    }

    #[test]
    fn places() {
        let place = |path: &[u8]| {
            let place = Place::new(&RemotePath::new(path));
            (place.bucket.unwrap_or_default(), place.key)
        };
        assert_eq!(place(b"/"), (String::new(), vec![]));
        assert_eq!(place(b""), (String::new(), vec![]));
        assert_eq!(place(b"/photos"), ("photos".into(), vec![]));
        assert_eq!(place(b"photos/a"), ("photos".into(), b"a".to_vec()));
        assert_eq!(place(b"./photos/a"), ("photos".into(), b"a".to_vec()));
        assert_eq!(place(b"/photos/a//b/c\xe9"), ("photos".into(), b"a//b/c\xe9".to_vec()));
        assert_eq!(place(b"/.hidden/x"), (".hidden".into(), b"x".to_vec()));
    }

    #[test]
    fn regions_are_guessed_from_the_name() {
        for (host, region) in [
            ("s3.amazonaws.com", "us-east-1"),
            ("s3.eu-central-1.amazonaws.com", "eu-central-1"),
            ("s3-eu-west-1.amazonaws.com", "eu-west-1"),
            ("s3.dualstack.us-west-2.amazonaws.com", "us-west-2"),
            ("s3.cn-north-1.amazonaws.com.cn", "cn-north-1"),
            ("s3.us-west-004.backblazeb2.com", "us-west-004"),
            ("s3.fr-par.scw.cloud", "fr-par"),
            ("s3.wasabisys.com", "us-east-1"),
            ("0123abc.r2.cloudflarestorage.com", "us-east-1"),
            ("nyc3.digitaloceanspaces.com", "us-east-1"),
            ("localhost", "us-east-1"),
            ("192.168.1.20", "us-east-1"),
            ("fe80::1", "us-east-1"),
        ] {
            assert_eq!(region_of(host), region, "{host}");
        }
    }

    #[test]
    fn buckets_are_followed_to_where_they_are() {
        let to = |a: &str, b: &str, c: &str| (a.to_owned(), b.to_owned(), c.to_owned());
        let amazon = shared("s3.amazonaws.com", None);
        assert_eq!(route(&amazon, "a"), to("s3.amazonaws.com", "/a/", "us-east-1"));
        assert!(refuse(&amazon, "a", "PermanentRedirect", Some("eu-west-1")));
        assert_eq!(route(&amazon, "a"), to("s3.eu-west-1.amazonaws.com", "/a/", "eu-west-1"));
        assert_eq!(route(&amazon, "b"), to("s3.amazonaws.com", "/b/", "us-east-1"));
        // Nothing new, so there is no point in trying again.
        assert!(!refuse(&amazon, "a", "PermanentRedirect", Some("eu-west-1")));

        // Elsewhere there is one host for everything, and it has one region.
        let other = shared("garage.example.com", None);
        assert!(refuse(&other, "a", "AuthorizationHeaderMalformed", Some("garage")));
        assert_eq!(route(&other, "b"), to("garage.example.com", "/b/", "garage"));

        // Not into the address of the next request.
        assert!(!refuse(&amazon, "b", "PermanentRedirect", Some("evil.example.com/")));

        let fixed = shared("garage.example.com", Some("mine"));
        assert!(!refuse(&fixed, "a", "AuthorizationHeaderMalformed", Some("garage")));
        assert_eq!(route(&fixed, "a"), to("garage.example.com", "/a/", "mine"));
        let fixed = shared("s3.amazonaws.com", Some("eu-west-1"));
        assert_eq!(route(&fixed, "a"), to("s3.eu-west-1.amazonaws.com", "/a/", "eu-west-1"));
    }

    #[test]
    fn throttle_halves_on_slowdown_and_recovers_gradually() {
        let s = shared("localhost", None);
        assert_eq!(s.concurrency_cap(32), 32);
        s.note_throttled();
        assert_eq!(s.concurrency_cap(32), 16);
        for _ in 0..10 {
            s.note_throttled();
        }
        assert_eq!(s.concurrency_cap(32), THROTTLE_MIN);
        for _ in 0..16 {
            s.note_ok();
        }
        assert_eq!(s.concurrency_cap(32), THROTTLE_MIN + 1);
    }

    #[tokio::test]
    async fn expired_idle_lines_are_evicted_before_reuse() {
        let s = Arc::new(shared("localhost", None));
        let stale_at = Instant::now() - IDLE_TTL - Duration::from_secs(1);
        {
            let mut pool = s.idle_lines.lock().unwrap();
            pool.push((Line::new(s.endpoint.clone()), stale_at));
            pool.push((Line::new(s.endpoint.clone()), stale_at));
        }
        let line = s.take_line_async().await;
        assert!(line.host().is_none(), "expired idle lines must be discarded");
        assert!(s.idle_lines.lock().unwrap().is_empty(), "all expired lines should be evicted");
    }
}
