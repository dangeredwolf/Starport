//! One SSH connection: getting to the server, making sure that it is the right one, and logging in. The same for
//! the servers with the files and for those on the way there.

use std::{
    borrow::Cow,
    io,
    path::PathBuf,
    pin::Pin,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use async_trait::async_trait;
use russh::{
    Channel, ChannelOpenFailure, Disconnect, Preferred,
    client::{self, DisconnectReason, Handle},
    keys::{Algorithm, EcdsaCurve, HashAlg, PublicKey, PublicKeyOrCertificate},
};
use starport_text::text;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf},
    sync::{Semaphore, mpsc},
};
use tokio_util::sync::{CancellationToken, DropGuard};

use super::{
    CONNECT, KEEPALIVE, LOGIN_CONNECTIONS, PING, SSH_CHANNEL_BUFFER, SSH_MAX_PACKET_SIZE,
    SSH_WINDOW_SIZE, STRIPE_LANES, STRIPE_UNKNOWN, TCP_READ_BUFFER,
    auth::{self, Attempt, Remembered, Step},
    config::Settings,
    known_hosts::{self, KnownHosts, Verdict},
    outbox::Outbox,
};
use crate::{
    Error, ErrorKind, Interaction, Result, Secret, SecretRequest, TrustDecision, TrustQuestion,
    error::deadline,
    route::{MOST_LANES, Way},
};

/// Somebody connected to a port that we asked the server to listen on.
pub(crate) struct Arrival {
    pub address: String,
    pub port: u32,
    pub channel: Channel<client::Msg>,
    /// Dropping it turns them away.
    pub reply: client::ChannelOpenHandle,
}

pub(crate) type Arrivals = mpsc::UnboundedSender<Arrival>;

/// Where it went wrong, so that nobody looks for the problem on the wrong server.
pub(crate) enum Failure {
    /// On the way there, which the message says already.
    Before(Error),
    Here(Error),
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Self::Here(error)
    }
}

impl From<Failure> for Error {
    fn from(failure: Failure) -> Self {
        let (Failure::Before(error) | Failure::Here(error)) = failure;
        error
    }
}

/// Client SSH identification string sent per RFC 4253 §4.2.
const CLIENT_SSH_ID: &str = concat!("SSH-2.0-Starport_", env!("CARGO_PKG_VERSION"));
const CLIENT_BANNER: &[u8] =
    concat!("SSH-2.0-Starport_", env!("CARGO_PKG_VERSION"), "\r\n").as_bytes();
const SSH_ID_MAX_PRE_BANNER_LINES: usize = 20;
const SSH_ID_MAX_PEEK_BYTES: usize = 4096;
/// More host keys than this at once are not a server that got new ones.
const HOST_KEYS_MAX: usize = 16;

/// The server is who it should be, but does not know who we are.
struct Greeted {
    handle: Handle<Client>,
    is_openssh: bool,
    is_windows_openssh: bool,
    ended: CancellationToken,
}

pub(crate) struct Connection {
    pub(super) handle: Handle<Client>,
    pub(super) is_openssh: bool,
    pub(super) is_windows_openssh: bool,
    /// The value of `ConnectorCore::suspicions` when this was last known to work.
    verified: AtomicU64,
    /// Measured round-trip time in milliseconds (`u64::MAX` until measured).
    rtt_ms: AtomicU64,
    /// Caps extra SFTP channels opened for striped uploads on this SSH connection.
    pub(super) stripe_permits: Arc<Semaphore>,
    /// Cached `STRIPE_*` verdict for whether this server supports POSIX multi-handle uploads.
    pub(super) striping: AtomicU8,
    /// How it got there.
    way: Way,
    ended: CancellationToken,
}

impl Connection {
    fn new(greeted: Greeted, way: &Way, verified: u64) -> Self {
        let Greeted { handle, is_openssh, is_windows_openssh, ended } = greeted;
        Self {
            handle,
            is_openssh,
            is_windows_openssh,
            verified: AtomicU64::new(verified),
            rtt_ms: AtomicU64::new(u64::MAX),
            stripe_permits: Arc::new(Semaphore::new(STRIPE_LANES)),
            striping: AtomicU8::new(STRIPE_UNKNOWN),
            way: way.clone(),
            ended,
        }
    }

    pub(super) fn record_rtt(&self, sample: Duration) {
        let ms = u64::try_from(sample.as_millis()).unwrap_or(u64::MAX - 1);
        self.rtt_ms.fetch_min(ms, Ordering::Relaxed);
    }

    pub(super) fn rtt(&self) -> Option<Duration> {
        let ms = self.rtt_ms.load(Ordering::Relaxed);
        (ms != u64::MAX).then(|| Duration::from_millis(ms))
    }

    pub(super) fn is_closed(&self) -> bool {
        self.handle.is_closed()
    }

    /// Checks if anything happened that raises doubts, which `suspicions` counts.
    pub(crate) async fn still_works(&self, suspicions: u64) -> bool {
        if self.verified.load(Ordering::Relaxed) != suspicions {
            let ping = tokio::time::timeout(PING, self.handle.send_ping());
            // If it is not this one, it may be one on the way, and that should not take as long again.
            let (ping, ()) = tokio::join!(ping, self.way.check());
            if !matches!(ping, Ok(Ok(()))) {
                return false;
            }
            self.verified.store(suspicions, Ordering::Relaxed);
        }
        !self.is_closed()
    }

    /// Waits until it is gone, for whatever reason.
    pub(crate) async fn ended(&self) {
        self.ended.cancelled().await;
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        // Say goodbye if the connection still works. russh ends the session either way.
        let _ = futures_util::FutureExt::now_or_never(self.handle.disconnect(
            Disconnect::ByApplication,
            "",
            "",
        ));
    }
}

/// Used where nobody can be asked, such as for background helper connections, so they never prompt the user for secrets or trust.
pub(crate) struct SilentInteraction;

#[async_trait]
impl Interaction for SilentInteraction {
    async fn secret(&self, _: SecretRequest) -> Option<Secret> {
        None
    }

    async fn trust(&self, _: TrustQuestion) -> TrustDecision {
        TrustDecision::Reject
    }
}

/// Connects and logs in, asking the user whatever it takes. `remembered` and `trusted` are what was learned the
/// last time, and what is learned now.
pub(crate) async fn log_in(
    settings: &Settings,
    remembered: &mut Remembered,
    trusted: &mut Option<PublicKey>,
    interaction: &dyn Interaction,
    suspicions: u64,
    arrivals: Option<&Arrivals>,
) -> Result<Connection, Failure> {
    let mut attempt = Attempt::default();
    for _ in 0..LOGIN_CONNECTIONS {
        let mut greeted = handshake(settings, trusted, interaction, arrivals).await?;
        let handle = &mut greeted.handle;
        let step =
            auth::authenticate(handle, settings, remembered, &mut attempt, interaction).await?;
        match step {
            Step::Authenticated => {
                interaction.accepted();
                return Ok(Connection::new(greeted, &settings.way, suspicions));
            }
            Step::Dropped => tracing::debug!("connection dropped during login, reconnecting"),
        }
    }
    let host = &settings.hostname;
    Err(Error::lost(format!("{host} keeps closing the connection during login")).into())
}

/// The same with what is known already, or not at all.
pub(super) async fn log_in_silently(
    settings: &Settings,
    remembered: &mut Remembered,
    trusted: &mut Option<PublicKey>,
    suspicions: u64,
) -> Option<Connection> {
    let silent = &SilentInteraction;
    let mut greeted = handshake(settings, trusted, silent, None).await.ok()?;
    let mut attempt = Attempt::default();
    let step =
        auth::authenticate(&mut greeted.handle, settings, remembered, &mut attempt, silent).await;
    match step.ok()? {
        Step::Authenticated => Some(Connection::new(greeted, &settings.way, suspicions)),
        Step::Dropped => None,
    }
}

/// Connects and verifies the server's identity, asking the user about unknown servers.
async fn handshake(
    settings: &Settings,
    trusted: &mut Option<PublicKey>,
    interaction: &dyn Interaction,
    arrivals: Option<&Arrivals>,
) -> Result<Greeted, Failure> {
    let host = &settings.hostname;
    let name = settings.host_key_alias.as_deref().unwrap_or(host);
    // An alias stands for the host whatever the port, as in OpenSSH.
    let port = if settings.host_key_alias.is_some() { 22 } else { settings.port };
    loop {
        // Those on the way may have questions of their own, so this has no deadline.
        let dialer =
            settings.way.prepare(MOST_LANES, interaction).await.map_err(Failure::Before)?;
        let known = Arc::new(KnownHosts::load(&settings.known_hosts(), name, port)?);
        let seen = Arc::new(StdMutex::new(None));
        let is_openssh = Arc::new(AtomicBool::new(false));
        let is_windows_openssh = Arc::new(AtomicBool::new(false));
        let ended = CancellationToken::new();
        let updates = settings.update_host_keys.then(|| HostKeyUpdates {
            files: settings.user_known_hosts.clone(),
            hashed: settings.hash_known_hosts,
            is_eligible: false,
        });
        let client = Client {
            known: known.clone(),
            updates,
            trusted: trusted.clone(),
            seen: seen.clone(),
            is_openssh: is_openssh.clone(),
            arrivals: arrivals.cloned(),
            _ended: ended.clone().drop_guard(),
        };

        let win_flag = is_windows_openssh.clone();
        let result = deadline(CONNECT, &text!("connecting to {host}"), async {
            let stream = dialer.connect(host, settings.port).await?;
            // Only reads are buffered, since russh already batches outgoing packets.
            let stream = BufReader::with_capacity(TCP_READ_BUFFER, stream);
            let (stream, win_openssh) = match exchange_banner(stream).await {
                Ok(pair) => pair,
                Err(error) => return Ok(Err(ClientError::Ssh(russh::Error::IO(error)))),
            };
            win_flag.store(win_openssh, Ordering::Relaxed);
            let config = Arc::new(client_config(&known, win_openssh));
            let stream = Outbox::new(stream);
            Ok(client::connect_stream(config, stream, client).await)
        })
        .await?;
        let error = match result {
            Ok(handle) => {
                let is_openssh = is_openssh.load(Ordering::Relaxed);
                let is_windows_openssh = is_windows_openssh.load(Ordering::Relaxed);
                return Ok(Greeted { handle, is_openssh, is_windows_openssh, ended });
            }
            Err(error) => error,
        };

        // The question is asked with no connection open, so the user can take their time.
        let refused = seen.lock().unwrap().take();
        let Some((key, verdict)) = refused else {
            let error = match error {
                ClientError::Ssh(russh::Error::NoCommonAlgo { kind, theirs, .. }) => Error::new(
                    ErrorKind::Unsupported,
                    text!(
                        "{host} only offers outdated {kind} algorithms: {theirs}",
                        kind = format!("{kind:?}"),
                        theirs = theirs.join(", ")
                    ),
                ),
                error => Error::lost(text!("the SSH handshake with {host} failed: {error}")),
            };
            return Err(error.into());
        };
        let algorithms = match verdict {
            Verdict::Known => return Err(Error::lost(error.to_string()).into()),
            Verdict::Changed { file, line } => {
                return Err(known_hosts::changed_key_error(host, &file, line).into());
            }
            Verdict::Revoked { file, line } => {
                return Err(Error::new(
                    ErrorKind::Untrusted,
                    text!(
                        "{host} identified itself with a key marked as revoked on line {line} of {file}",
                        file = file.display()
                    ),
                )
                .into());
            }
            Verdict::Unknown { .. } if settings.refuses_unknown_hosts => {
                return Err(Error::new(
                    ErrorKind::Untrusted,
                    text!(
                        "{host} is not a known host, and StrictHostKeyChecking in the SSH configuration refuses those"
                    ),
                )
                .into());
            }
            Verdict::Unknown { known } => known,
        };
        let decision = interaction
            .trust(TrustQuestion::UnknownHost {
                host: name.to_owned(),
                algorithm: key.algorithm().to_string(),
                fingerprint: key.fingerprint(HashAlg::Sha256).to_string(),
                known_algorithms: algorithms.iter().map(ToString::to_string).collect(),
            })
            .await;
        match decision {
            TrustDecision::Reject => {
                return Err(Error::new(
                    ErrorKind::Untrusted,
                    text!("the identity of {host} was not accepted"),
                )
                .into());
            }
            TrustDecision::Always => {
                if let Some(file) = settings.user_known_hosts.first()
                    && let Err(error) = known.remember(file, &key, settings.hash_known_hosts)
                {
                    tracing::warn!(%error, file = %file.display(), "couldn't save the host key");
                }
            }
            TrustDecision::Once => {}
        }
        *trusted = Some(key);
    }
}

/// Exchanges SSH identification strings before `russh::client::connect_stream` so we know whether
/// the peer is Win32-OpenSSH before sending `SSH_MSG_KEXINIT`, with zero extra round trips.
/// Every byte read from the server is replayed verbatim to `russh`, and `russh`'s duplicate client
/// banner write is absorbed so the wire bytes match RFC 4253 §4.2 identically.
struct BannerStream<S> {
    inner: S,
    read_prefix: Vec<u8>,
    read_pos: usize,
    skip_write: usize,
}

async fn exchange_banner<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
) -> io::Result<(BannerStream<S>, bool)> {
    stream.write_all(CLIENT_BANNER).await?;
    stream.flush().await?;

    let mut read_prefix = Vec::with_capacity(64);
    let mut line_start = 0usize;
    let mut pre_banner_lines = 0usize;
    let mut tmp = [0u8; 256];
    let is_windows_openssh = 'scan: loop {
        while let Some(rel) = read_prefix[line_start..].iter().position(|&b| b == b'\n') {
            let end = line_start + rel;
            let line = read_prefix[line_start..end]
                .strip_suffix(b"\r")
                .unwrap_or(&read_prefix[line_start..end]);
            if line.starts_with(b"SSH-2.0-") || line.starts_with(b"SSH-1.99-") {
                break 'scan line.starts_with(b"SSH-2.0-OpenSSH_for_Windows");
            }
            line_start = end + 1;
            pre_banner_lines += 1;
            if pre_banner_lines > SSH_ID_MAX_PRE_BANNER_LINES {
                break 'scan false;
            }
        }
        if read_prefix.len() >= SSH_ID_MAX_PEEK_BYTES {
            break false;
        }
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            break false;
        }
        read_prefix.extend_from_slice(&tmp[..n]);
    };

    Ok((
        BannerStream { inner: stream, read_prefix, read_pos: 0, skip_write: CLIENT_BANNER.len() },
        is_windows_openssh,
    ))
}

impl<S: AsyncRead + Unpin> AsyncRead for BannerStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.read_pos < self.read_prefix.len() {
            let avail = self.read_prefix.len() - self.read_pos;
            let take = avail.min(buf.remaining());
            buf.put_slice(&self.read_prefix[self.read_pos..self.read_pos + take]);
            self.read_pos += take;
            if self.read_pos == self.read_prefix.len() {
                self.read_prefix = Vec::new();
                self.read_pos = 0;
            }
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for BannerStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.skip_write > 0 {
            let skip = buf.len().min(self.skip_write);
            let offset = CLIENT_BANNER.len() - self.skip_write;
            debug_assert_eq!(&buf[..skip], &CLIENT_BANNER[offset..offset + skip]);
            self.skip_write -= skip;
            return Poll::Ready(Ok(skip));
        }
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// SSH key exchange algorithms in preference order: post-quantum hybrids first (ML-KEM per
/// RFC 10042 / OpenSSH 9.9+, then Streamlined NTRU Prime for OpenSSH 9.0–9.8), falling back to
/// classical ECDH/DH only on hosts that do not support any post-quantum key exchange.
const PREFERRED_KEX: &[russh::kex::Name] = &[
    russh::kex::MLKEM768X25519_SHA256,
    russh::kex::MLKEM1024NISTP384_SHA384,
    russh::kex::MLKEM768NISTP256_SHA256,
    russh::kex::SNTRUP761X25519_SHA512,
    russh::kex::SNTRUP761X25519_SHA512_OPENSSH,
    russh::kex::CURVE25519,
    russh::kex::CURVE25519_PRE_RFC_8731,
    russh::kex::ECDH_SHA2_NISTP384,
    russh::kex::ECDH_SHA2_NISTP256,
    russh::kex::ECDH_SHA2_NISTP521,
    russh::kex::DH_GEX_SHA256,
    russh::kex::DH_G18_SHA512,
    russh::kex::DH_G17_SHA512,
    russh::kex::DH_G16_SHA512,
    russh::kex::DH_G15_SHA512,
    russh::kex::DH_G14_SHA256,
    russh::kex::EXTENSION_SUPPORT_AS_CLIENT,
    russh::kex::EXTENSION_OPENSSH_STRICT_KEX_AS_CLIENT,
];

/// Host key algorithms in preference order: post-quantum hybrid ML-DSA keys first, falling back to
/// classical Ed25519, ECDSA and RSA on hosts that do not offer them.
pub(super) const PREFERRED_HOST_KEYS: &[Algorithm] = &[
    Algorithm::MlDsa44Ed25519,
    Algorithm::MlDsa87P384,
    Algorithm::Ed25519,
    Algorithm::Ecdsa { curve: EcdsaCurve::NistP256 },
    Algorithm::Ecdsa { curve: EcdsaCurve::NistP384 },
    Algorithm::Ecdsa { curve: EcdsaCurve::NistP521 },
    Algorithm::Rsa { hash: Some(HashAlg::Sha512) },
    Algorithm::Rsa { hash: Some(HashAlg::Sha256) },
    Algorithm::Rsa { hash: None },
];

fn client_config(known: &KnownHosts, prefer_chacha: bool) -> client::Config {
    let mut keys = PREFERRED_HOST_KEYS.to_vec();
    let familiar = known.algorithms();
    // RSA keys are recorded as plain `ssh-rsa` but negotiated with a hash.
    let is_familiar = |a: &Algorithm| {
        familiar
            .iter()
            .any(|f| f == a || matches!((f, a), (Algorithm::Rsa { .. }, Algorithm::Rsa { .. })))
    };
    keys.sort_by_key(|algorithm| !is_familiar(algorithm));
    // Prefer 256-bit AEAD ciphers for 128-bit post-quantum symmetric security, with 128-bit and
    // CTR modes as fallback. Prefer ChaCha20-Poly1305 against Win32-OpenSSH whose LibreSSL build
    // lacks x86_64 AES-NI/GHASH assembly (~2× faster).
    let cipher = if prefer_chacha {
        Cow::Borrowed(
            &[
                russh::cipher::CHACHA20_POLY1305,
                russh::cipher::AES_256_GCM,
                russh::cipher::AES_128_GCM,
                russh::cipher::AES_256_CTR,
                russh::cipher::AES_192_CTR,
                russh::cipher::AES_128_CTR,
            ][..],
        )
    } else {
        Cow::Borrowed(
            &[
                russh::cipher::AES_256_GCM,
                russh::cipher::CHACHA20_POLY1305,
                russh::cipher::AES_128_GCM,
                russh::cipher::AES_256_CTR,
                russh::cipher::AES_192_CTR,
                russh::cipher::AES_128_CTR,
            ][..],
        )
    };
    let preferred = Preferred {
        kex: Cow::Borrowed(PREFERRED_KEX),
        key: Cow::Owned(keys),
        cipher,
        ..Preferred::default()
    };
    client::Config {
        client_id: russh::SshId::Standard(CLIENT_SSH_ID.into()),
        preferred,
        nodelay: true,
        window_size: SSH_WINDOW_SIZE,
        maximum_packet_size: SSH_MAX_PACKET_SIZE,
        channel_buffer_size: SSH_CHANNEL_BUFFER,
        keepalive_interval: Some(KEEPALIVE),
        keepalive_max: 2,
        ..Default::default()
    }
}

/// Where to record further keys of a host.
struct HostKeyUpdates {
    files: Vec<PathBuf>,
    hashed: bool,
    /// Whether the user's own files know the key that the host has identified itself with. If it is
    /// trusted for some other reason, that need not extend to its other keys.
    is_eligible: bool,
}

pub(crate) struct Client {
    known: Arc<KnownHosts>,
    /// If wanted.
    updates: Option<HostKeyUpdates>,
    trusted: Option<PublicKey>,
    seen: Arc<StdMutex<Option<(PublicKey, Verdict)>>>,
    is_openssh: Arc<AtomicBool>,
    /// Where connections go that others make to a port on the server. Without it, there are none.
    arrivals: Option<Arrivals>,
    _ended: DropGuard,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ClientError {
    #[error(transparent)]
    Ssh(#[from] russh::Error),
    /// The server's own words.
    #[error("the server closed the connection: {0}")]
    Disconnected(String),
}

impl client::Handler for Client {
    type Error = ClientError;

    async fn kex_done(
        &mut self,
        _shared_secret: Option<&[u8]>,
        names: &russh::Names,
        session: &mut russh::client::Session,
    ) -> Result<(), ClientError> {
        self.is_openssh
            .store(session.remote_sshid().starts_with(b"SSH-2.0-OpenSSH_"), Ordering::Relaxed);
        tracing::debug!(
            kex = names.kex.as_ref(),
            host_key = %names.key,
            c2s_cipher = names.client_cipher.as_ref(),
            s2c_cipher = names.server_cipher.as_ref(),
            strict_kex = names.strict_kex(),
            "ssh kex done"
        );
        Ok(())
    }

    async fn check_server_key(
        &mut self,
        key: &PublicKeyOrCertificate,
    ) -> Result<bool, ClientError> {
        let PublicKeyOrCertificate::PublicKey { key, .. } = key else {
            return Ok(false);
        };
        let verdict = self.known.check(key);
        let accepted = match verdict {
            Verdict::Known => true,
            Verdict::Unknown { .. } => {
                self.trusted.as_ref().is_some_and(|t| t.key_data() == key.key_data())
            }
            Verdict::Changed { .. } | Verdict::Revoked { .. } => false,
        };
        if let Some(updates) = &mut self.updates {
            updates.is_eligible = accepted && self.known.is_known_from(&updates.files, key);
        }
        if !accepted {
            *self.seen.lock().unwrap() = Some((key.clone(), verdict));
        }
        Ok(accepted)
    }

    /// A host that is known by an older type of key would be asked for that one forever. So, like
    /// OpenSSH, this also records the others, and the next connection uses the best of them.
    async fn openssh_ext_host_keys_announced(
        &mut self,
        keys: Vec<PublicKey>,
        session: &mut russh::client::Session,
    ) -> Result<(), ClientError> {
        let Some(updates) = self.updates.take_if(|updates| updates.is_eligible) else {
            return Ok(());
        };
        let missing = self.known.missing(keys);
        if missing.is_empty() || missing.len() > HOST_KEYS_MAX {
            return Ok(());
        }
        // Anybody can claim to have a key.
        let (sender, proof) = tokio::sync::oneshot::channel();
        session.request_hostkeys_prove(sender, missing.clone())?;
        let known = self.known.clone();
        tokio::spawn(async move {
            match proof.await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::warn!(%error, "the server didn't prove that it has its other host keys");
                    return;
                }
                // Disconnected before there was an answer.
                Err(_) => return,
            }
            let saved = tokio::task::spawn_blocking(move || {
                known.remember_more(&updates.files, missing, updates.hashed)
            });
            if let Ok(Err(error)) = saved.await {
                tracing::warn!(%error, "couldn't save further host keys");
            }
        });
        Ok(())
    }

    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        channel: Channel<client::Msg>,
        connected_address: &str,
        connected_port: u32,
        _: &str,
        _: u32,
        reply: client::ChannelOpenHandle,
        _: &mut client::Session,
    ) -> Result<(), ClientError> {
        // Whether this is one that somebody asked for is decided over there. Servers have no business
        // opening any others.
        match &self.arrivals {
            Some(arrivals) => {
                let (address, port) = (connected_address.to_owned(), connected_port);
                let _ = arrivals.send(Arrival { address, port, channel, reply });
            }
            None => reply.reject(ChannelOpenFailure::AdministrativelyProhibited).await,
        }
        Ok(())
    }

    async fn disconnected(
        &mut self,
        reason: DisconnectReason<ClientError>,
    ) -> Result<(), ClientError> {
        match reason {
            DisconnectReason::ReceivedDisconnect(info) => {
                Err(ClientError::Disconnected(info.message))
            }
            DisconnectReason::Error(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn banner_exchange_detects_win32_openssh_and_replays_bytes_verbatim() {
        for (wire, expected_win) in [
            (b"SSH-2.0-OpenSSH_for_Windows_10.4\r\nEXTRA".as_slice(), true),
            (b"welcome\r\nSSH-2.0-OpenSSH_for_Windows_9.5\nKEX".as_slice(), true),
            (b"SSH-2.0-OpenSSH_10.5\r\nKEX".as_slice(), false),
            (b"SSH-1.99-OpenSSH_3.9\r\n".as_slice(), false),
        ] {
            let (client, mut server) = tokio::io::duplex(256);
            let server_task = tokio::spawn(async move {
                server.write_all(wire).await.unwrap();
                let mut got = vec![0; CLIENT_BANNER.len() + 4];
                server.read_exact(&mut got).await.unwrap();
                got
            });

            let (mut wrapped, is_win) = exchange_banner(client).await.unwrap();
            assert_eq!(is_win, expected_win);
            // russh writes the same client banner once, which BannerStream absorbs, then real bytes
            // pass straight through.
            wrapped.write_all(CLIENT_BANNER).await.unwrap();
            wrapped.write_all(b"DATA").await.unwrap();
            wrapped.flush().await.unwrap();

            let mut replayed = vec![0; wire.len()];
            wrapped.read_exact(&mut replayed).await.unwrap();
            assert_eq!(replayed, wire);

            let server_saw = server_task.await.unwrap();
            assert_eq!(&server_saw[..CLIENT_BANNER.len()], CLIENT_BANNER);
            assert_eq!(&server_saw[CLIENT_BANNER.len()..], b"DATA");
        }
    }

    struct StubServer;

    impl russh::server::Handler for StubServer {
        type Error = russh::Error;
    }

    struct RecordingClient {
        negotiated: Arc<StdMutex<Option<russh::Names>>>,
    }

    impl client::Handler for RecordingClient {
        type Error = russh::Error;

        async fn check_server_key(
            &mut self,
            _: &PublicKeyOrCertificate,
        ) -> Result<bool, Self::Error> {
            Ok(true)
        }

        async fn kex_done(
            &mut self,
            _: Option<&[u8]>,
            names: &russh::Names,
            _: &mut russh::client::Session,
        ) -> Result<(), Self::Error> {
            *self.negotiated.lock().unwrap() = Some(names.clone());
            Ok(())
        }
    }

    fn test_ed25519_key(seed_byte: u8) -> russh::keys::PrivateKey {
        use russh::keys::ssh_key::private::{Ed25519Keypair, KeypairData};
        russh::keys::PrivateKey::new(
            KeypairData::Ed25519(Ed25519Keypair::from_seed(&[seed_byte; 32])),
            "",
        )
        .unwrap()
    }

    fn test_mldsa44_ed25519_key(seed_byte: u8) -> russh::keys::PrivateKey {
        use russh::keys::ssh_key::private::{KeypairData, MlDsa44Ed25519Keypair};
        let kp = MlDsa44Ed25519Keypair::from_seed(&[seed_byte; 64]).unwrap();
        russh::keys::PrivateKey::new(KeypairData::MlDsa44Ed25519(kp), "").unwrap()
    }

    fn test_mldsa87_p384_key(seed_byte: u8) -> russh::keys::PrivateKey {
        use russh::keys::ssh_key::private::{KeypairData, MlDsa87P384Keypair};
        let kp = MlDsa87P384Keypair::from_seed(&[seed_byte; 80]).unwrap();
        russh::keys::PrivateKey::new(KeypairData::MlDsa87P384(kp), "").unwrap()
    }

    async fn negotiate_ssh(
        server_kex: &'static [russh::kex::Name],
        server_keys: Vec<russh::keys::PrivateKey>,
        server_ciphers: &'static [russh::cipher::Name],
        known: &KnownHosts,
        prefer_chacha: bool,
    ) -> russh::Names {
        let server_preferred = Preferred {
            kex: Cow::Borrowed(server_kex),
            key: Cow::Borrowed(PREFERRED_HOST_KEYS),
            cipher: Cow::Borrowed(server_ciphers),
            ..Preferred::default()
        };
        let server_cfg = Arc::new(russh::server::Config {
            keys: server_keys,
            preferred: server_preferred,
            ..Default::default()
        });

        let (client_stream, server_stream) = tokio::io::duplex(256 * 1024);
        let server = tokio::spawn(async move {
            let _ = russh::server::run_stream(server_cfg, server_stream, StubServer).await;
        });

        let negotiated = Arc::new(StdMutex::new(None));
        let cfg = Arc::new(client_config(known, prefer_chacha));
        let handle = client::connect_stream(
            cfg,
            client_stream,
            RecordingClient { negotiated: negotiated.clone() },
        )
        .await
        .unwrap();
        let _ = handle.disconnect(Disconnect::ByApplication, "", "").await;
        let _ = server.await;
        negotiated.lock().unwrap().clone().expect("kex completed")
    }

    #[tokio::test]
    async fn negotiates_post_quantum_kex_and_falls_back_to_classical() {
        use russh::{cipher, kex};
        let empty = KnownHosts::load(&[], "host.test", 22).unwrap();
        let ciphers = &[cipher::AES_256_GCM];

        // Prefers every supported PQ hybrid over classical KEX.
        let pq_cases: &[(&[kex::Name], kex::Name)] = &[
            (
                &[
                    kex::CURVE25519,
                    kex::MLKEM768X25519_SHA256,
                    kex::EXTENSION_OPENSSH_STRICT_KEX_AS_SERVER,
                ],
                kex::MLKEM768X25519_SHA256,
            ),
            (&[kex::CURVE25519, kex::MLKEM1024NISTP384_SHA384], kex::MLKEM1024NISTP384_SHA384),
            (&[kex::CURVE25519, kex::MLKEM768NISTP256_SHA256], kex::MLKEM768NISTP256_SHA256),
            (&[kex::CURVE25519, kex::SNTRUP761X25519_SHA512], kex::SNTRUP761X25519_SHA512),
            (
                &[kex::CURVE25519, kex::SNTRUP761X25519_SHA512_OPENSSH],
                kex::SNTRUP761X25519_SHA512_OPENSSH,
            ),
        ];
        for &(offered, expected) in pq_cases {
            let names =
                negotiate_ssh(offered, vec![test_ed25519_key(1)], ciphers, &empty, false).await;
            assert_eq!(names.kex, expected, "offered {offered:?}");
        }

        // Strict KEX remains active with custom PREFERRED_KEX.
        let names = negotiate_ssh(
            &[kex::MLKEM768X25519_SHA256, kex::EXTENSION_OPENSSH_STRICT_KEX_AS_SERVER],
            vec![test_ed25519_key(1)],
            ciphers,
            &empty,
            false,
        )
        .await;
        assert!(names.strict_kex());

        // Falls back to classical KEX on hosts without PQ support.
        let classical_cases: &[(&[kex::Name], kex::Name)] = &[
            (&[kex::CURVE25519], kex::CURVE25519),
            (&[kex::ECDH_SHA2_NISTP256], kex::ECDH_SHA2_NISTP256),
            (&[kex::DH_G14_SHA256], kex::DH_G14_SHA256),
        ];
        for &(offered, expected) in classical_cases {
            let names =
                negotiate_ssh(offered, vec![test_ed25519_key(1)], ciphers, &empty, false).await;
            assert_eq!(names.kex, expected);
        }
    }

    #[tokio::test]
    async fn prefers_post_quantum_host_keys_and_respects_known_hosts() {
        use russh::{cipher, kex};
        let kexes = &[kex::MLKEM768X25519_SHA256];
        let ciphers = &[cipher::AES_256_GCM];
        let ed = test_ed25519_key(2);
        let mldsa44 = test_mldsa44_ed25519_key(3);
        let mldsa87 = test_mldsa87_p384_key(4);

        // Unknown host: prefers hybrid ML-DSA over Ed25519.
        let empty = KnownHosts::load(&[], "host.test", 22).unwrap();
        let names =
            negotiate_ssh(kexes, vec![ed.clone(), mldsa44.clone()], ciphers, &empty, false).await;
        assert_eq!(names.key, Algorithm::MlDsa44Ed25519);

        let names =
            negotiate_ssh(kexes, vec![ed.clone(), mldsa87.clone()], ciphers, &empty, false).await;
        assert_eq!(names.key, Algorithm::MlDsa87P384);

        // Classical-only host: falls back to Ed25519.
        let names = negotiate_ssh(kexes, vec![ed.clone()], ciphers, &empty, false).await;
        assert_eq!(names.key, Algorithm::Ed25519);

        // Already-known Ed25519 host: keeps requesting the familiar key to avoid false host-key prompts.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("known_hosts");
        let known = KnownHosts::load(&[], "host.test", 22).unwrap();
        known.remember(&file, ed.public_key(), false).unwrap();
        let known_ed = KnownHosts::load(std::slice::from_ref(&file), "host.test", 22).unwrap();
        let names =
            negotiate_ssh(kexes, vec![ed.clone(), mldsa44.clone()], ciphers, &known_ed, false)
                .await;
        assert_eq!(names.key, Algorithm::Ed25519);

        // When both keys are known, still prefers ML-DSA over Ed25519.
        known_ed.remember(&file, mldsa44.public_key(), false).unwrap();
        let known_both = KnownHosts::load(&[file], "host.test", 22).unwrap();
        let names = negotiate_ssh(kexes, vec![ed, mldsa44], ciphers, &known_both, false).await;
        assert_eq!(names.key, Algorithm::MlDsa44Ed25519);
    }

    #[tokio::test]
    async fn prefers_256_bit_ssh_ciphers_and_falls_back_to_128_bit() {
        use russh::{cipher, kex};
        let empty = KnownHosts::load(&[], "host.test", 22).unwrap();
        let kexes = &[kex::MLKEM768X25519_SHA256];
        let all = &[cipher::AES_128_GCM, cipher::AES_256_GCM, cipher::CHACHA20_POLY1305];

        let unix = negotiate_ssh(kexes, vec![test_ed25519_key(5)], all, &empty, false).await;
        assert_eq!(unix.client_cipher, cipher::AES_256_GCM);

        let win = negotiate_ssh(kexes, vec![test_ed25519_key(5)], all, &empty, true).await;
        assert_eq!(win.client_cipher, cipher::CHACHA20_POLY1305);

        let legacy =
            negotiate_ssh(kexes, vec![test_ed25519_key(5)], &[cipher::AES_128_GCM], &empty, false)
                .await;
        assert_eq!(legacy.client_cipher, cipher::AES_128_GCM);
    }
}
