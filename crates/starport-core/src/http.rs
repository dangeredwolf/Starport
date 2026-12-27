//! What S3 and WebDAV have in common: one HTTP connection at a time, and files that go over it.

use std::{
    fmt::{self, Write as _},
    io,
    ops::Range,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll, ready},
    time::{Duration, SystemTime},
};

use async_trait::async_trait;
use futures_util::future::BoxFuture;
use hyper::{
    Method, StatusCode,
    body::{Body, Bytes, Frame, Incoming, SizeHint},
    client::conn::http1::{SendRequest, handshake},
    header::{HOST, HeaderValue},
};
use hyper_util::rt::TokioIo;
use sha2::{Digest, Sha256};
use starport_text::text;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::mpsc,
};
use tokio_util::sync::PollSender;

use crate::{
    Error, ErrorKind, Interaction, RemotePath, RemoteReader, RemoteWriter, Result,
    error::deadline,
    route::{Dialer, Route},
    tls::{self, Refusal as DistrustedCertificate, Verifier},
};

const CONNECT: Duration = Duration::from_secs(15);
/// Until the server begins to answer, or goes on with it.
pub const REPLY: Duration = Duration::from_secs(20);
/// Busy servers say so, and expect to be asked again.
pub const PAUSES: [Duration; 2] = [Duration::from_millis(300), Duration::from_millis(1200)];
/// S3 lists folders by pages. WebDAV does not, so this has room for some hundred thousand files.
const LONGEST_ANSWER: usize = 128 << 20;
pub const USER: &str = concat!("Starport/", env!("CARGO_PKG_VERSION"));

/// How to reach a server, shared by all connections to it.
pub struct Endpoint {
    /// For people.
    protocol: &'static str,
    port: u16,
    pub route: Route,
    /// `None` when encryption is off, so unencrypted sessions don't initialize the TLS stack.
    tls: Option<(Arc<rustls::ClientConfig>, Arc<Verifier>)>,
    /// A host whose certificate the user has yet to be asked about, because it came up at a time
    /// when that was not possible.
    distrusted: Mutex<Option<String>>,
}

impl Endpoint {
    pub fn new(
        protocol: &'static str,
        port: Option<u16>,
        encrypted: bool,
        route: Route,
    ) -> Result<Self> {
        let tls = encrypted
            .then(tls::config)
            .transpose()?
            .map(|(config, verifier)| (Arc::new(config), verifier));
        let port = port.unwrap_or(if encrypted { 443 } else { 80 });
        Ok(Self { protocol, port, route, tls, distrusted: Mutex::default() })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// With the port, unless that is the usual one.
    pub fn authority(&self, host: &str) -> String {
        let host = if host.contains(':') { format!("[{host}]") } else { host.to_owned() };
        match self.port {
            443 if self.tls.is_some() => host,
            80 if self.tls.is_none() => host,
            port => format!("{host}:{port}"),
        }
    }

    pub fn host_header(&self, host: &str) -> Result<HeaderValue> {
        let value = self.authority(host);
        HeaderValue::from_str(&value)
            .map_err(|_| Error::new(ErrorKind::InvalidInput, text!("{value} is not a host name")))
    }

    async fn dial(&self, dialer: &Dialer, host: &str) -> Result<SendRequest<Payload>, Unconnected> {
        let what = text!("connecting to {host}");
        let connecting = deadline(CONNECT, &what, async {
            let stream = dialer.connect(host, self.port).await?;
            let Some((tls, _)) = &self.tls else {
                return Ok(Ok(greet(stream).await?));
            };
            match tls::connect(tls.clone(), host, stream).await {
                Ok(stream) => Ok(Ok(greet(stream).await?)),
                Err(error) => Ok(Err(error)),
            }
        });
        let error = match connecting.await? {
            Ok(sender) => return Ok(sender),
            Err(error) => error,
        };
        if let Some(certificate) = DistrustedCertificate::behind(&error) {
            return Err(Unconnected::Distrusted(certificate.clone()));
        }
        // What TLS itself complains about, as opposed to a connection that broke.
        let is_lost = error.kind() != io::ErrorKind::InvalidData;
        Err(Unconnected::Failed(match is_lost {
            true => Error::lost(text!("lost the connection to {host}: {error}")),
            false => Error::new(
                ErrorKind::Unsupported,
                text!(
                    "couldn't set up encryption with {host} ({error}). If it does not support \
                     HTTPS, choose {protocol} without encryption; your files will be readable by others \
                     on the network",
                    protocol = self.protocol
                ),
            ),
        }))
    }
}

async fn greet(
    stream: impl AsyncRead + AsyncWrite + Send + Unpin + 'static,
) -> Result<SendRequest<Payload>> {
    let (sender, connection) = handshake(TokioIo::new(stream))
        .await
        .map_err(|e| Error::lost(text!("the connection failed: {error}", error = e)))?;
    // Ends when the sender is dropped.
    tokio::spawn(async move {
        if let Err(error) = connection.await {
            tracing::debug!(%error, "a connection ended");
        }
    });
    Ok(sender)
}

enum Unconnected {
    /// Up to the user.
    Distrusted(DistrustedCertificate),
    Failed(Error),
}

impl From<Error> for Unconnected {
    fn from(error: Error) -> Self {
        Self::Failed(error)
    }
}

/// One connection, replaced as needed: servers close them after a while, or after every answer, and
/// not everything has to be on the same host.
pub struct Line {
    endpoint: Arc<Endpoint>,
    open: Option<(String, SendRequest<Payload>)>,
}

impl Line {
    pub fn new(endpoint: Arc<Endpoint>) -> Self {
        Self { endpoint, open: None }
    }

    pub fn host(&self) -> Option<&str> {
        self.open.as_ref().map(|(host, _)| host.as_str())
    }

    pub fn close(&mut self) {
        self.open = None;
    }

    /// Connects, leaving it to the user whether to trust a certificate that the system does not. If
    /// there is a host that [`ready`](Self::ready) couldn't ask about, it goes there instead.
    pub async fn introduce(&mut self, host: &str, interaction: &dyn Interaction) -> Result<()> {
        let distrusted = self.endpoint.distrusted.lock().unwrap().clone();
        let result = self.ask_for(distrusted.as_deref().unwrap_or(host), interaction).await;
        // Whatever came of it. A host that the user rejects must not get in the way of the others.
        let mut current = self.endpoint.distrusted.lock().unwrap();
        if *current == distrusted {
            *current = None;
        }
        result
    }

    async fn ask_for(&mut self, host: &str, interaction: &dyn Interaction) -> Result<()> {
        loop {
            let dialer = self.endpoint.route.prepare(interaction).await?;
            match self.endpoint.dial(&dialer, host).await {
                Ok(sender) => {
                    self.open = Some((host.to_owned(), sender));
                    return Ok(());
                }
                Err(Unconnected::Failed(error)) => return Err(error),
                Err(Unconnected::Distrusted(certificate)) => {
                    let (_, verifier) = self.endpoint.tls.as_ref().expect("TLS enabled");
                    verifier.ask(certificate, host, interaction).await?;
                }
            }
        }
    }

    /// Ready to send something to this host.
    pub async fn ready(&mut self, host: &str) -> Result<&mut SendRequest<Payload>> {
        // Ready once the previous answer was read to its end, which takes no time if it was. Fails
        // if the server has hung up.
        let is_ready = match &mut self.open {
            Some((current, sender)) if current == host => {
                let ready = tokio::time::timeout(Duration::from_secs(1), sender.ready()).await;
                matches!(ready, Ok(Ok(())))
            }
            _ => false,
        };
        if !is_ready {
            self.open = None;
            let dialer = self.endpoint.route.prepare_silently().await?;
            let sender =
                self.endpoint.dial(&dialer, host).await.map_err(
                    |unconnected| match unconnected {
                        Unconnected::Failed(error) => error,
                        // There may be a deadline running, so this is not the time for questions. As it is
                        // taken for a lost connection, the next one starts by asking.
                        Unconnected::Distrusted(_) => {
                            *self.endpoint.distrusted.lock().unwrap() = Some(host.to_owned());
                            Error::lost(text!("{host} has a new certificate, which is not trusted"))
                        }
                    },
                )?;
            self.open = Some((host.to_owned(), sender));
        }
        Ok(&mut self.open.as_mut().expect("just connected").1)
    }

    /// Any answer at all shows that the server is there.
    pub async fn ping(&mut self, host: &str) -> Result<()> {
        let mut message = hyper::Request::new(Payload::Whole(Bytes::new()));
        *message.method_mut() = Method::HEAD;
        message.headers_mut().insert(HOST, self.endpoint.host_header(host)?);
        let answer = self.ready(host).await?.send_request(message).await;
        answer
            .map(drop)
            .map_err(|e| Error::lost(text!("the connection was lost ({error})", error = e)))
    }
}

/// Why no answer began.
pub struct Unanswered {
    pub error: Error,
    /// Otherwise the server cannot have done anything yet.
    pub was_sent: bool,
}

impl From<Error> for Unanswered {
    fn from(error: Error) -> Self {
        Self { error, was_sent: true }
    }
}

/// Why there is no useful answer.
#[derive(Debug)]
pub struct Refusal {
    /// `None` if there was no answer at all.
    pub status: Option<StatusCode>,
    /// What S3 calls the problem. WebDAV has no such thing, so it is empty there.
    pub code: String,
    pub error: Error,
}

impl From<Error> for Refusal {
    fn from(error: Error) -> Self {
        Self { status: None, code: String::new(), error }
    }
}

impl From<Refusal> for Error {
    fn from(refusal: Refusal) -> Self {
        refusal.error
    }
}

/// Percent-encodes everything but letters, digits and `-._~`, and slashes only if told to. S3
/// servers repeat this to check the signature, so it has to be exactly this.
pub fn encode(bytes: &[u8], keep_slashes: bool) -> String {
    let mut text = String::with_capacity(bytes.len());
    for byte in bytes {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                text.push(char::from(*byte));
            }
            b'/' if keep_slashes => text.push('/'),
            _ => write!(text, "%{byte:02X}").expect("memory is enough"),
        }
    }
    text
}

/// The date format of HTTP, as in `Last-Modified`.
pub fn date(text: &str) -> Option<SystemTime> {
    jiff::fmt::rfc2822::parse(text.trim()).ok()?.timestamp().try_into().ok()
}

/// Tells versions of a file apart by their `ETag`.
pub fn revision(tag: &str) -> u64 {
    let digest = Sha256::digest(tag.trim_start_matches("W/").trim_matches('"'));
    u64::from_be_bytes(digest[..8].try_into().expect("eight bytes"))
}

/// The whole answer to a question about `subject`.
pub async fn read_all(
    mut body: Incoming,
    patience: Duration,
    subject: &(dyn fmt::Display + Sync),
) -> Result<String> {
    let mut answer = Vec::new();
    let lost = |problem: &dyn fmt::Display| {
        Error::lost(text!("{subject}: the connection was lost ({problem})"))
    };
    loop {
        // A deadline for each piece, so that size does not matter but silence does.
        let piece = deadline(patience, "answering", async {
            Ok(std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await)
        });
        let Some(piece) = piece.await? else { break };
        if let Ok(data) = piece.map_err(|e| lost(&e))?.into_data() {
            answer.extend_from_slice(&data);
        }
        if answer.len() > LONGEST_ANSWER {
            return Err(lost(&text!("the answer never ends")));
        }
    }
    Ok(String::from_utf8(answer).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into()))
}

/// Where the contents of an upload come from, one part after the other.
pub type Source = Arc<Mutex<mpsc::Receiver<Bytes>>>;

const PIECES_WAITING: usize = 4;

/// Connects a [`Writer`] with the requests that it feeds.
pub fn feed() -> (mpsc::Sender<Bytes>, Source) {
    let (sender, receiver) = mpsc::channel(PIECES_WAITING);
    (sender, Arc::new(Mutex::new(receiver)))
}

pub enum Payload {
    Whole(Bytes),
    Stream(Feed),
}

pub struct Feed {
    pub source: Source,
    pub left: u64,
    pub sent: Option<Arc<AtomicU64>>,
}

impl Payload {
    pub fn len(&self) -> u64 {
        match self {
            Self::Whole(contents) => contents.len() as u64,
            Self::Stream(feed) => feed.left,
        }
    }
}

impl Body for Payload {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<io::Result<Frame<Bytes>>>> {
        let this = self.get_mut();
        if this.len() == 0 {
            return Poll::Ready(None);
        }
        let piece = match this {
            Self::Whole(contents) => std::mem::take(contents),
            Self::Stream(feed) => {
                let Some(piece) = ready!(feed.source.lock().unwrap().poll_recv(cx)) else {
                    // Without this, half a file could pass for a whole one.
                    let error = io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        text!("the upload ended early"),
                    );
                    return Poll::Ready(Some(Err(error)));
                };
                let len = piece.len() as u64;
                feed.left -= len;
                if let Some(sent) = &feed.sent {
                    sent.fetch_add(len, Ordering::Relaxed);
                }
                piece
            }
        };
        Poll::Ready(Some(Ok(Frame::data(piece))))
    }

    fn is_end_stream(&self) -> bool {
        self.len() == 0
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.len())
    }
}

/// Small enough for a very slow connection to show some progress in time.
const PIECE: usize = 64 * 1024;

/// Takes in a file of known size. What is written goes out right away through `source`, but the
/// very last piece only in `finish`. The server would store the file as soon as it has all of it.
pub struct Writer {
    path: RemotePath,
    size: u64,
    position: u64,
    /// Pieces do not reach across the boundaries of parts.
    part: u64,
    pieces: Option<PollSender<Bytes>>,
    last: Option<Bytes>,
    /// Does the talking. Gone once it is done.
    requests: Option<BoxFuture<'static, Result<()>>>,
    /// Whether `requests` has been polled at least once (deferred until body bytes are queued so
    /// headers and body go out together).
    started: bool,
    confirmed: Arc<AtomicU64>,
    direct_sent: Option<Arc<AtomicU64>>,
}

impl Writer {
    /// `range` is what of the file has yet to be written. `requests` stores it, taking it from
    /// where `pieces` leads.
    pub fn new(
        path: &RemotePath,
        range: Range<u64>,
        part: u64,
        pieces: mpsc::Sender<Bytes>,
        confirmed: Arc<AtomicU64>,
        requests: BoxFuture<'static, Result<()>>,
    ) -> Self {
        Self {
            path: path.clone(),
            size: range.end,
            position: range.start,
            part,
            pieces: Some(PollSender::new(pieces)),
            last: None,
            requests: Some(requests),
            started: false,
            confirmed,
            direct_sent: None,
        }
    }

    /// Marks this writer as streaming directly to the target path, sharing how many bytes went out
    /// on the wire.
    pub fn with_direct_sent(mut self, direct_sent: Arc<AtomicU64>) -> Self {
        self.direct_sent = Some(direct_sent);
        self
    }

    fn poll_requests(&mut self, cx: &mut Context<'_>) -> Poll<Result<()>> {
        let Some(requests) = &mut self.requests else {
            return Poll::Ready(Err(Error::lost(text!(
                "{path}: the upload has ended",
                path = self.path
            ))));
        };
        let result = ready!(requests.as_mut().poll(cx));
        self.requests = None;
        Poll::Ready(result)
    }

    fn poll_send(&mut self, cx: &mut Context<'_>, piece: impl FnOnce() -> Bytes) -> Poll<()> {
        if let Some(pieces) = &mut self.pieces
            && ready!(pieces.poll_reserve(cx)).is_ok()
        {
            let _ = pieces.send_item(piece());
        }
        // If nobody is there to receive it, the requests have failed and say why.
        Poll::Ready(())
    }

    fn source_changed(&self) -> Error {
        let message =
            text!("{path}: the file changed while it was being uploaded", path = self.path);
        Error::new(ErrorKind::LocalChanged, message)
    }
}

impl AsyncWrite for Writer {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        // They cannot be done without the last piece. Defer polling on the very first write until
        // a body chunk is queued (or `finish` sends `last`) so headers and body go out together.
        if this.started
            && let Poll::Ready(result) = this.poll_requests(cx)
        {
            let early =
                || Error::lost(text!("{path}: the server stopped listening", path = this.path));
            return Poll::Ready(Err(io::Error::other(result.err().unwrap_or_else(early))));
        }
        let left = this.size - this.position;
        if left == 0 && !buf.is_empty() {
            return Poll::Ready(Err(io::Error::other(this.source_changed())));
        }
        let until_next_part = this.part - this.position % this.part;
        let most = left.min(until_next_part).min(PIECE as u64);
        let length = buf.len().min(most as usize);
        let piece = || Bytes::copy_from_slice(&buf[..length]);
        if length as u64 == left {
            this.last = Some(piece());
        } else {
            ready!(this.poll_send(cx, piece));
            if !this.started {
                this.started = true;
                if let Poll::Ready(result) = this.poll_requests(cx) {
                    let early = || {
                        Error::lost(text!("{path}: the server stopped listening", path = this.path))
                    };
                    return Poll::Ready(Err(io::Error::other(result.err().unwrap_or_else(early))));
                }
            }
        }
        this.position += length as u64;
        Poll::Ready(Ok(length))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[async_trait]
impl RemoteWriter for Writer {
    async fn finish(mut self: Box<Self>) -> Result<()> {
        if self.position < self.size {
            return Err(self.source_changed());
        }
        std::future::poll_fn(|cx| {
            if let Some(last) = self.last.clone()
                && self.poll_send(cx, || last).is_ready()
            {
                self.last = None;
                self.pieces = None;
            }
            self.poll_requests(cx)
        })
        .await
    }

    fn explain(&self, error: io::Error) -> Error {
        Error::from_io(&self.path, error)
    }

    fn confirmed_counter(&self) -> Option<Arc<AtomicU64>> {
        Some(self.confirmed.clone())
    }

    fn direct_sent_counter(&self) -> Option<Arc<AtomicU64>> {
        self.direct_sent.clone()
    }
}

/// The contents of a file, as they arrive.
pub struct Reader {
    /// `None` if there is nothing to read.
    body: Option<Incoming>,
    piece: Bytes,
    /// How much to leave out at the beginning.
    skip: u64,
    path: RemotePath,
}

impl Reader {
    pub fn new(path: &RemotePath, body: Option<Incoming>, skip: u64) -> Self {
        Self { body, piece: Bytes::new(), skip, path: path.clone() }
    }
}

#[async_trait]
impl RemoteReader for Reader {
    async fn finish(self: Box<Self>) -> Result<()> {
        // A file that ends too early is an error when reading already.
        Ok(())
    }

    fn explain(&self, error: io::Error) -> Error {
        Error::lost(text!("{path}: the connection was lost ({error})", path = self.path))
    }
}

impl AsyncRead for Reader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        while self.piece.is_empty() {
            let Some(body) = &mut self.body else { return Poll::Ready(Ok(())) };
            match ready!(Pin::new(body).poll_frame(cx)) {
                Some(Ok(frame)) => {
                    let mut piece = frame.into_data().unwrap_or_default();
                    let skipped = self.skip.min(piece.len() as u64);
                    self.skip -= skipped;
                    self.piece = piece.split_off(skipped as usize);
                }
                Some(Err(error)) => return Poll::Ready(Err(io::Error::other(error))),
                None => return Poll::Ready(Ok(())),
            }
        }
        let length = self.piece.len().min(buf.remaining());
        buf.put_slice(&self.piece.split_to(length));
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        let expected = SystemTime::UNIX_EPOCH + Duration::from_secs(784_111_777);
        assert_eq!(date("Sun, 06 Nov 1994 08:49:37 GMT"), Some(expected));
        assert_eq!(date("yesterday"), None);
    }

    #[test]
    fn hosts_are_named_with_their_port() {
        let authority = |port, encrypted, host| {
            Endpoint::new("S3", port, encrypted, Route::default()).unwrap().authority(host)
        };
        assert_eq!(authority(None, true, "example.com"), "example.com");
        assert_eq!(authority(Some(80), false, "example.com"), "example.com");
        assert_eq!(authority(Some(80), true, "example.com"), "example.com:80");
        assert_eq!(authority(Some(8080), false, "::1"), "[::1]:8080");
    }
}
