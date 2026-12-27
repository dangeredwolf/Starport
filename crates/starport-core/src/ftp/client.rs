//! Minimal async FTP/FTPS wire client (RFC 959, 2428, 3659, 4217).
//!
//! Speaks raw bytes on the wire so non-UTF-8 file names pass through unchanged, without pulling in
//! a regex engine.

use std::{
    collections::HashMap,
    fmt, io,
    net::{Ipv4Addr, SocketAddr},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf},
    net::TcpStream,
    sync::Mutex,
};

use crate::{
    Error,
    route::{Dialer, Socket},
    tls,
};

/// Upper bound on one control-channel reply line, to keep a broken server from exhausting memory.
const MAX_LINE: usize = 64 << 10;
/// Upper bound on a multi-line control reply (such as `FEAT` or a long login banner).
const MAX_RESPONSE: usize = 1 << 20;
/// How long to wait for a peer to close its TLS upload socket after our `close_notify`.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub struct Response {
    pub code: u16,
    pub body: Vec<u8>,
}

#[derive(Debug)]
pub enum FtpError {
    UnexpectedResponse(Response),
    ConnectionError(io::Error),
    SecureError(io::Error),
    /// The server was fine, but there is no way to it for the data.
    NoRoute(Error),
    BadResponse,
}

impl fmt::Display for FtpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnexpectedResponse(response) => write!(
                f,
                "unexpected response {}: {}",
                response.code,
                String::from_utf8_lossy(&response.body).trim()
            ),
            Self::ConnectionError(error) | Self::SecureError(error) => error.fmt(f),
            Self::NoRoute(error) => error.fmt(f),
            Self::BadResponse => f.write_str("malformed FTP response"),
        }
    }
}

pub enum Stream {
    Plain(Socket),
    Tls(Box<tls::BufferedTlsStream>),
}

impl Stream {
    fn peer_addr(&self) -> io::Result<SocketAddr> {
        let socket = match self {
            Self::Plain(stream) => stream,
            Self::Tls(stream) => stream.get_ref().0.get_ref(),
        };
        socket.tcp().ok_or(io::ErrorKind::NotConnected)?.peer_addr()
    }

    fn is_tls(&self) -> bool {
        matches!(self, Self::Tls(_))
    }

    fn into_plain(self) -> Option<Socket> {
        match self {
            Self::Plain(stream) => Some(stream),
            Self::Tls(_) => None,
        }
    }
}

impl AsyncRead for Stream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Plain(stream) => Pin::new(stream).poll_read(cx, buf),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut *self {
            Self::Plain(stream) => Pin::new(stream).poll_write(cx, buf),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        match &mut *self {
            Self::Plain(stream) => Pin::new(stream).poll_write_vectored(cx, bufs),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_write_vectored(cx, bufs),
        }
    }

    fn is_write_vectored(&self) -> bool {
        match self {
            Self::Plain(stream) => stream.is_write_vectored(),
            Self::Tls(stream) => stream.is_write_vectored(),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Plain(stream) => Pin::new(stream).poll_flush(cx),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_shutdown(cx),
        }
    }
}

struct Control {
    reader: BufReader<Stream>,
    poisoned: bool,
    logged_in: bool,
    restart: Option<u64>,
}

impl Control {
    fn new(stream: Stream) -> Self {
        Self { reader: BufReader::new(stream), poisoned: false, logged_in: false, restart: None }
    }

    fn check_usable(&self) -> Result<(), FtpError> {
        if self.poisoned {
            return Err(FtpError::ConnectionError(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "control connection left in an unknown state",
            )));
        }
        Ok(())
    }

    async fn send(&mut self, command: &[u8]) -> Result<(), FtpError> {
        self.check_usable()?;
        let stream = self.reader.get_mut();
        stream.write_all(command).await.map_err(FtpError::ConnectionError)?;
        stream.write_all(b"\r\n").await.map_err(FtpError::ConnectionError)?;
        stream.flush().await.map_err(FtpError::ConnectionError)?;
        Ok(())
    }

    async fn read_line(&mut self, out: &mut Vec<u8>) -> Result<usize, FtpError> {
        let start = out.len();
        loop {
            let available = self.reader.fill_buf().await.map_err(FtpError::ConnectionError)?;
            if available.is_empty() {
                if out.len() == start {
                    return Err(FtpError::ConnectionError(io::Error::from(
                        io::ErrorKind::UnexpectedEof,
                    )));
                }
                return Ok(out.len() - start);
            }
            if let Some(pos) = available.iter().position(|b| *b == b'\n') {
                let take = pos + 1;
                if (out.len() - start) + take > MAX_LINE {
                    self.poisoned = true;
                    return Err(FtpError::BadResponse);
                }
                out.extend_from_slice(&available[..take]);
                self.reader.consume(take);
                return Ok(out.len() - start);
            }
            let len = available.len();
            if (out.len() - start) + len > MAX_LINE {
                self.poisoned = true;
                return Err(FtpError::BadResponse);
            }
            out.extend_from_slice(available);
            self.reader.consume(len);
        }
    }

    async fn read_response(&mut self, expected: &[u16]) -> Result<Response, FtpError> {
        self.read_bounded_response(expected, MAX_RESPONSE).await
    }

    async fn read_bounded_response(
        &mut self,
        expected: &[u16],
        limit: usize,
    ) -> Result<Response, FtpError> {
        self.check_usable()?;
        let mut body = Vec::new();
        self.read_line(&mut body).await?;
        let Some(code) = parse_code(&body) else {
            self.poisoned = true;
            return Err(FtpError::BadResponse);
        };
        if body.get(3) == Some(&b'-') {
            let prefix = [body[0], body[1], body[2]];
            loop {
                let line_start = body.len();
                self.read_line(&mut body).await?;
                if body.len() > limit {
                    self.poisoned = true;
                    return Err(FtpError::BadResponse);
                }
                let line = &body[line_start..];
                if line.len() >= 3
                    && line[..3] == prefix
                    && matches!(line.get(3), None | Some(b' ' | b'\r' | b'\n'))
                {
                    break;
                }
            }
        }
        // vsftpd terminates its worker on OOPS (for example when it fails
        // to bind a passive port). Report it before optional commands can
        // mistake it for an unsupported feature. During login it usually
        // means a permanent configuration error, so keep the server reply.
        if code == 500 && body.starts_with(b"500 OOPS:") {
            self.poisoned = true;
            if self.logged_in {
                return Err(FtpError::ConnectionError(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    String::from_utf8_lossy(&body).trim().to_owned(),
                )));
            }
        }
        let response = Response { code, body };
        if expected.contains(&code) {
            Ok(response)
        } else {
            Err(FtpError::UnexpectedResponse(response))
        }
    }

    /// For servers known to accept pipelining. Even when the first command
    /// is refused, consume the second reply before returning the refusal.
    async fn pair(
        &mut self,
        first: &[u8],
        code: u16,
        second: &[u8],
        next: u16,
        limit: usize,
    ) -> Result<Response, FtpError> {
        self.send(&[first, b"\r\n", second].concat()).await?;
        let result = self.read_response(&[code]).await;
        if let Err(error) = &result
            && !matches!(error, FtpError::UnexpectedResponse(_))
        {
            return result;
        }
        let response = self.read_bounded_response(&[next], limit).await;
        if let Err(error) = &response
            && !matches!(error, FtpError::UnexpectedResponse(_))
        {
            return response;
        }
        result?;
        response
    }

    async fn command(&mut self, command: &[u8], expected: &[u16]) -> Result<Response, FtpError> {
        self.send(command).await?;
        self.read_response(expected).await
    }
}

fn parse_code(line: &[u8]) -> Option<u16> {
    if line.len() < 3 || !line[..3].iter().all(u8::is_ascii_digit) {
        return None;
    }
    let d0 = u16::from(line[0] - b'0');
    let d1 = u16::from(line[1] - b'0');
    let d2 = u16::from(line[2] - b'0');
    Some(d0 * 100 + d1 * 10 + d2)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Download,
    Upload,
}

pub struct FtpClient {
    control: Arc<Mutex<Control>>,
    pending_transfer: Arc<AtomicBool>,
    tls: Option<(Arc<rustls::ClientConfig>, String)>,
    /// Of the control connection. Data connections may have to resume them.
    sessions: Option<Arc<tls::OwnSessions>>,
    extended_passive: bool,
    pub pure_ftpd: bool,
    vsftpd: bool,
    connect_timeout: Duration,
    /// How to reach this host, if not directly. Data goes the same way.
    detour: Option<(Dialer, String)>,
}

impl FtpClient {
    pub async fn connect_plain(
        stream: Socket,
        connect_timeout: Duration,
    ) -> Result<Self, FtpError> {
        let mut control = Control::new(Stream::Plain(stream));
        let greeting = control.read_response(&[220]).await?;
        let pure_ftpd = greeting.body.starts_with(b"220---------- Welcome to Pure-FTPd ");
        Ok(Self {
            control: Arc::new(Mutex::new(control)),
            pending_transfer: Arc::new(AtomicBool::new(false)),
            tls: None,
            sessions: None,
            extended_passive: false,
            pure_ftpd,
            vsftpd: greeting.body.starts_with(b"220 (vsFTPd "),
            connect_timeout,
            detour: None,
        })
    }

    pub async fn connect_implicit_tls(
        stream: Socket,
        (tls, sessions): (Arc<rustls::ClientConfig>, Arc<tls::OwnSessions>),
        host: &str,
        connect_timeout: Duration,
    ) -> Result<Self, FtpError> {
        let secured =
            tls::connect(tls.clone(), host, stream).await.map_err(FtpError::SecureError)?;
        let mut control = Control::new(Stream::Tls(Box::new(secured)));
        let greeting = control.read_response(&[220]).await?;
        let pure_ftpd = greeting.body.starts_with(b"220---------- Welcome to Pure-FTPd ");
        // Most implicit FTPS servers expect encrypted data channels (`PROT P`), while a few
        // reject `PBSZ`/`PROT` before login; ignore protocol refusals here.
        for cmd in [b"PBSZ 0".as_slice(), b"PROT P".as_slice()] {
            match control.command(cmd, &[200]).await {
                Ok(_) | Err(FtpError::UnexpectedResponse(_)) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(Self {
            control: Arc::new(Mutex::new(control)),
            pending_transfer: Arc::new(AtomicBool::new(false)),
            tls: Some((tls, host.to_owned())),
            sessions: Some(sessions),
            extended_passive: false,
            pure_ftpd,
            vsftpd: greeting.body.starts_with(b"220 (vsFTPd "),
            connect_timeout,
            detour: None,
        })
    }

    pub async fn upgrade_tls(
        mut self,
        (tls, sessions): (Arc<rustls::ClientConfig>, Arc<tls::OwnSessions>),
        host: &str,
    ) -> Result<Self, FtpError> {
        {
            let mut cc = self.control.lock().await;
            cc.command(b"AUTH TLS", &[234]).await?;
        }
        let control =
            Arc::try_unwrap(self.control).map_err(|_| FtpError::BadResponse)?.into_inner();
        let plain = control.reader.into_inner().into_plain().ok_or(FtpError::BadResponse)?;
        let secured =
            tls::connect(tls.clone(), host, plain).await.map_err(FtpError::SecureError)?;
        let mut control = Control::new(Stream::Tls(Box::new(secured)));
        if self.vsftpd || self.pure_ftpd {
            control.pair(b"PBSZ 0", 200, b"PROT P", 200, MAX_RESPONSE).await?;
        } else {
            control.command(b"PBSZ 0", &[200]).await?;
            control.command(b"PROT P", &[200]).await?;
        }
        self.control = Arc::new(Mutex::new(control));
        self.tls = Some((tls, host.to_owned()));
        self.sessions = Some(sessions);
        Ok(self)
    }

    pub fn set_dialer(&mut self, dialer: Dialer, host: &str) {
        self.detour = (!matches!(dialer, Dialer::Direct)).then(|| (dialer, host.to_owned()));
    }

    /// Whether the next data connection can show that it belongs to this control connection.
    pub fn can_resume(&self) -> bool {
        self.sessions.as_ref().is_none_or(|sessions| sessions.can_resume())
    }

    pub fn set_extended_passive(&mut self, enabled: bool) {
        self.extended_passive = enabled;
    }

    async fn lock_control(&self) -> Result<tokio::sync::MutexGuard<'_, Control>, FtpError> {
        let mut cc = self.control.lock().await;
        if self.pending_transfer.load(Ordering::Acquire) {
            cc.poisoned = true;
            return Err(FtpError::ConnectionError(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "previous data transfer did not finish",
            )));
        }
        Ok(cc)
    }

    pub async fn login(&mut self, user: &str, password: &str) -> Result<(), FtpError> {
        let mut cc = self.lock_control().await?;
        let mut cmd = Vec::with_capacity(5 + user.len());
        cmd.extend_from_slice(b"USER ");
        cmd.extend_from_slice(user.as_bytes());
        let response = cc.command(&cmd, &[230, 331]).await?;
        if response.code == 331 {
            let mut cmd = Vec::with_capacity(5 + password.len());
            cmd.extend_from_slice(b"PASS ");
            cmd.extend_from_slice(password.as_bytes());
            cc.command(&cmd, &[230, 202]).await?;
        }
        cc.logged_in = true;
        Ok(())
    }

    pub async fn feat(&mut self) -> Result<HashMap<String, Option<String>>, FtpError> {
        let mut cc = self.lock_control().await?;
        let response = cc.command(b"FEAT", &[211]).await?;
        Ok(parse_feat(&response.body))
    }

    pub async fn opts(&mut self, name: &str, value: Option<&str>) -> Result<(), FtpError> {
        let mut cc = self.lock_control().await?;
        let cmd = match value {
            Some(value) => format!("OPTS {name} {value}"),
            None => format!("OPTS {name}"),
        };
        cc.command(cmd.as_bytes(), &[200]).await?;
        Ok(())
    }

    /// Binary mode is required. A server that refuses PWD can still handle
    /// absolute paths. On TYPE failure the caller discards the connection.
    pub async fn binary_and_home(&mut self) -> Result<Result<Vec<u8>, FtpError>, FtpError> {
        let mut cc = self.lock_control().await?;
        if self.vsftpd || self.pure_ftpd {
            cc.send(b"TYPE I\r\nPWD").await?;
            cc.read_response(&[200]).await?;
        } else {
            cc.command(b"TYPE I", &[200]).await?;
            cc.send(b"PWD").await?;
        }
        Ok(cc
            .read_response(&[257])
            .await
            .and_then(|response| parse_pwd(&response.body).ok_or(FtpError::BadResponse)))
    }

    pub async fn noop(&mut self) -> Result<(), FtpError> {
        let mut cc = self.lock_control().await?;
        cc.command(b"NOOP", &[200]).await?;
        Ok(())
    }

    pub async fn cwd(&mut self, path: &[u8]) -> Result<(), FtpError> {
        let mut cc = self.lock_control().await?;
        cc.command(&build_cmd(b"CWD", path), &[250]).await?;
        Ok(())
    }

    pub async fn mlst(&mut self, path: &[u8]) -> Result<Vec<u8>, FtpError> {
        let mut cc = self.lock_control().await?;
        let response = cc.command(&build_cmd(b"MLST", path), &[250]).await?;
        parse_mlst(&response.body).ok_or(FtpError::BadResponse)
    }

    /// Pure-FTPd filters line breaks from its control-channel listings. Do not
    /// try this on arbitrary servers: a filename could inject a control reply.
    pub async fn pure_status(&mut self, dir: &[u8]) -> Result<Response, FtpError> {
        let mut cc = self.lock_control().await?;
        cc.pair(&build_cmd(b"CWD", dir), 250, b"STAT -a", 213, super::LONGEST_LISTING).await
    }

    pub async fn mdtm(&mut self, path: &[u8]) -> Result<Response, FtpError> {
        let mut cc = self.lock_control().await?;
        cc.command(&build_cmd(b"MDTM", path), &[213]).await
    }

    pub async fn mkd(&mut self, path: &[u8]) -> Result<(), FtpError> {
        let mut cc = self.lock_control().await?;
        cc.command(&build_cmd(b"MKD", path), &[257]).await?;
        Ok(())
    }

    pub async fn dele(&mut self, path: &[u8]) -> Result<(), FtpError> {
        let mut cc = self.lock_control().await?;
        // Some servers (e.g. bftpd) reply with 200 instead of 250.
        cc.command(&build_cmd(b"DELE", path), &[250, 200]).await?;
        Ok(())
    }

    pub async fn rmd(&mut self, path: &[u8]) -> Result<(), FtpError> {
        let mut cc = self.lock_control().await?;
        cc.command(&build_cmd(b"RMD", path), &[250, 200]).await?;
        Ok(())
    }

    pub async fn rename(&mut self, from: &[u8], to: &[u8]) -> Result<(), FtpError> {
        let mut cc = self.lock_control().await?;
        cc.command(&build_cmd(b"RNFR", from), &[350]).await?;
        cc.command(&build_cmd(b"RNTO", to), &[250]).await?;
        Ok(())
    }

    pub async fn site(&mut self, arg: &[u8]) -> Result<(), FtpError> {
        let mut cc = self.lock_control().await?;
        cc.command(&build_cmd(b"SITE", arg), &[200, 250]).await?;
        Ok(())
    }

    pub async fn resume_transfer(&mut self, offset: u64) -> Result<(), FtpError> {
        let mut cc = self.lock_control().await?;
        cc.restart = (offset > 0).then_some(offset);
        Ok(())
    }

    /// On vsftpd the passive listener is independent of the current folder.
    pub async fn enter_for_listing(&mut self, dir: &[u8]) -> Result<Option<Response>, FtpError> {
        if self.vsftpd && self.extended_passive {
            let mut cc = self.lock_control().await?;
            return cc
                .pair(&build_cmd(b"CWD", dir), 250, b"EPSV", 229, MAX_RESPONSE)
                .await
                .map(Some);
        }
        self.cwd(dir).await?;
        Ok(None)
    }

    pub async fn open_data(
        &mut self,
        command: &[u8],
        direction: Direction,
        passive: Option<Response>,
    ) -> Result<TransferStream, FtpError> {
        let mut cc = self.lock_control().await?;
        let restart = cc.restart.take();
        let port = self.negotiate_passive(&mut cc, passive).await?;
        let timed_out = |_| FtpError::ConnectionError(io::ErrorKind::TimedOut.into());
        // Behind NAT, servers often announce an internal address; always dial the control peer.
        let socket = match &self.detour {
            None => {
                let peer = cc.reader.get_ref().peer_addr().map_err(FtpError::ConnectionError)?;
                let connecting = TcpStream::connect(SocketAddr::new(peer.ip(), port));
                let connected = tokio::time::timeout(self.connect_timeout, connecting).await;
                let tcp = connected.map_err(timed_out)?.map_err(FtpError::ConnectionError)?;
                let _ = tcp.set_nodelay(true);
                Socket::Tcp(tcp)
            }
            Some((dialer, host)) => {
                let connecting = dialer.connect(host, port);
                let connected = tokio::time::timeout(self.connect_timeout, connecting).await;
                connected.map_err(timed_out)?.map_err(FtpError::NoRoute)?
            }
        };

        if let Some(offset) = restart {
            cc.command(format!("REST {offset}").as_bytes(), &[350]).await?;
        }
        cc.send(command).await?;
        let data = match &self.tls {
            Some((config, host)) => {
                // The server can start TLS as soon as it accepts the command. Send
                // ClientHello while the preliminary reply is on its way. Never pass
                // file bytes until both have succeeded. A refusal cancels the handshake.
                let handshake =
                    async { Ok::<_, FtpError>(tls::connect(config.clone(), host, socket).await) };
                let (_, secured) = tokio::try_join!(cc.read_response(&[150, 125]), handshake)?;
                match secured {
                    Ok(secured) => Stream::Tls(Box::new(secured)),
                    Err(error) => {
                        // A further 425/426/522 may still arrive.
                        cc.poisoned = true;
                        return Err(FtpError::SecureError(error));
                    }
                }
            }
            None => {
                cc.read_response(&[150, 125]).await?;
                Stream::Plain(socket)
            }
        };

        self.pending_transfer.store(true, Ordering::Release);
        Ok(TransferStream {
            data: Some(data),
            control: Arc::clone(&self.control),
            pending: Arc::clone(&self.pending_transfer),
            direction,
        })
    }

    async fn negotiate_passive(
        &self,
        cc: &mut Control,
        passive: Option<Response>,
    ) -> Result<u16, FtpError> {
        if self.extended_passive {
            let response = match passive {
                Some(response) => response,
                None => cc.command(b"EPSV", &[229]).await?,
            };
            parse_epsv(&response.body).ok_or(FtpError::BadResponse)
        } else {
            let response = cc.command(b"PASV", &[227]).await?;
            let (_ip, port) = parse_pasv(&response.body).ok_or(FtpError::BadResponse)?;
            Ok(port)
        }
    }
}

pub struct TransferStream {
    data: Option<Stream>,
    control: Arc<Mutex<Control>>,
    pending: Arc<AtomicBool>,
    direction: Direction,
}

impl TransferStream {
    pub async fn finish(mut self) -> Result<(), FtpError> {
        let Some(mut data) = self.data.take() else {
            return Ok(());
        };
        let is_tls = data.is_tls();
        // Close the write side so TLS streams send `close_notify` before the socket closes; the
        // server only sends the 226/250 completion reply once the data connection ends.
        let shutdown = data.shutdown().await;
        // After an upload over TLS the server may have sent TLS 1.3 session tickets we never read.
        // Dropping the socket with unread data can trigger a TCP RST that races `close_notify` and
        // causes a 426; wait briefly for the peer to close its side first.
        if shutdown.is_ok() && self.direction == Direction::Upload && is_tls {
            let mut scratch = [0u8; 1024];
            let _ = tokio::time::timeout(DRAIN_TIMEOUT, async {
                while matches!(data.read(&mut scratch).await, Ok(n) if n > 0) {}
            })
            .await;
        }
        drop(data);
        let reply = {
            let mut cc = self.control.lock().await;
            let result = cc.read_response(&[226, 250]).await;
            self.pending.store(false, Ordering::Release);
            result
        };
        if self.direction == Direction::Upload {
            shutdown.map_err(FtpError::ConnectionError)?;
        }
        reply.map(drop)
    }
}

impl AsyncRead for TransferStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.data.as_mut() {
            Some(data) => Pin::new(data).poll_read(cx, buf),
            None => Poll::Ready(Ok(())),
        }
    }
}

impl AsyncWrite for TransferStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.data.as_mut() {
            Some(data) => Pin::new(data).poll_write(cx, buf),
            None => Poll::Ready(Err(io::Error::from(io::ErrorKind::BrokenPipe))),
        }
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        match self.data.as_mut() {
            Some(data) => Pin::new(data).poll_write_vectored(cx, bufs),
            None => Poll::Ready(Err(io::Error::from(io::ErrorKind::BrokenPipe))),
        }
    }

    fn is_write_vectored(&self) -> bool {
        self.data.as_ref().is_some_and(AsyncWrite::is_write_vectored)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.data.as_mut() {
            Some(data) => Pin::new(data).poll_flush(cx),
            None => Poll::Ready(Ok(())),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.data.as_mut() {
            Some(data) => Pin::new(data).poll_shutdown(cx),
            None => Poll::Ready(Ok(())),
        }
    }
}

pub fn build_cmd(verb: &[u8], arg: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(verb.len() + 1 + arg.len());
    out.extend_from_slice(verb);
    out.push(b' ');
    out.extend_from_slice(arg);
    out
}

/// Parses RFC 2428 `229 Entering Extended Passive Mode (|||port|)` (with any ASCII delimiter).
fn parse_epsv(body: &[u8]) -> Option<u16> {
    let open = body.iter().position(|b| *b == b'(')?;
    let rest = &body[open + 1..];
    let delim = *rest.first()?;
    if rest.get(1) != Some(&delim) || rest.get(2) != Some(&delim) {
        return None;
    }
    let port_and_after = &rest[3..];
    let end = port_and_after.iter().position(|b| *b == delim)?;
    std::str::from_utf8(&port_and_after[..end]).ok()?.parse().ok()
}

/// Parses RFC 959 `227 Entering Passive Mode (h1,h2,h3,h4,p1,p2)`.
fn parse_pasv(body: &[u8]) -> Option<(Ipv4Addr, u16)> {
    let open = body.iter().position(|b| *b == b'(')?;
    let rest = &body[open + 1..];
    let close = rest.iter().position(|b| *b == b')')?;
    let inside = std::str::from_utf8(&rest[..close]).ok()?;
    let mut nums = inside.split(',').map(|s| s.trim().parse::<u8>().ok());
    let h1 = nums.next()??;
    let h2 = nums.next()??;
    let h3 = nums.next()??;
    let h4 = nums.next()??;
    let p1 = nums.next()??;
    let p2 = nums.next()??;
    if nums.next().is_some() {
        return None;
    }
    Some((Ipv4Addr::new(h1, h2, h3, h4), u16::from(p1) * 256 + u16::from(p2)))
}

/// Parses RFC 959 `257 "/path""with""quotes" ...` preserving raw bytes.
fn parse_pwd(body: &[u8]) -> Option<Vec<u8>> {
    let start = body.iter().position(|b| *b == b'"')? + 1;
    let mut path = Vec::new();
    let mut i = start;
    while i < body.len() {
        if body[i] == b'"' {
            if body.get(i + 1) == Some(&b'"') {
                path.push(b'"');
                i += 2;
                continue;
            }
            return Some(path);
        }
        path.push(body[i]);
        i += 1;
    }
    None
}

/// Parses RFC 2389 `FEAT` response into uppercase feature names and optional parameter strings.
fn parse_feat(body: &[u8]) -> HashMap<String, Option<String>> {
    let mut lines: Vec<&[u8]> = body
        .split(|b| *b == b'\n')
        .map(|l| l.strip_suffix(b"\r").unwrap_or(l))
        .filter(|l| !l.is_empty())
        .collect();
    // Skip leading `211-...` and trailing `211 ...` lines.
    if lines.len() <= 2 {
        return HashMap::new();
    }
    lines.remove(0);
    lines.pop();
    let mut features = HashMap::new();
    for line in lines {
        let text = String::from_utf8_lossy(line);
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (key, value) = match trimmed.split_once(char::is_whitespace) {
            Some((k, v)) => (k, Some(v.trim().to_owned()).filter(|v| !v.is_empty())),
            None => (trimmed, None),
        };
        features.insert(key.to_ascii_uppercase(), value);
    }
    features
}

/// Extracts the fact line from an RFC 3659 `MLST` `250-` multi-line response.
fn parse_mlst(body: &[u8]) -> Option<Vec<u8>> {
    let lines: Vec<&[u8]> = body
        .split(|b| *b == b'\n')
        .map(|l| l.strip_suffix(b"\r").unwrap_or(l))
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() < 3 {
        return None;
    }
    // RFC 3659 section 7.2: the second line is the fact entry, indented by a single space.
    let entry = lines[1];
    Some(entry.strip_prefix(b" ").unwrap_or(entry).to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn refused_directory_consumes_the_passive_reply() {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket.write_all(b"220 (vsFTPd 3.0.5)\r\n").await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut line = String::new();
            socket.read_line(&mut line).await.unwrap();
            socket.read_line(&mut line).await.unwrap();
            assert_eq!(line, "CWD /gone\r\nEPSV\r\n");
            socket.write_all(b"550 Missing\r\n229 (|||1234|)\r\n").await.unwrap();
            line.clear();
            socket.read_line(&mut line).await.unwrap();
            assert_eq!(line, "NOOP\r\n");
            socket.write_all(b"200 OK\r\n").await.unwrap();
        });
        let stream = TcpStream::connect(addr).await.unwrap();
        let mut ftp =
            FtpClient::connect_plain(Socket::Tcp(stream), Duration::from_secs(5)).await.unwrap();
        ftp.set_extended_passive(true);
        let result = ftp.enter_for_listing(b"/gone").await;
        assert!(matches!(result, Err(FtpError::UnexpectedResponse(Response { code: 550, .. }))));
        ftp.noop().await.unwrap();
        server.await.unwrap();
    }

    #[test]
    fn parses_epsv_and_pasv() {
        assert_eq!(parse_epsv(b"229 Entering Extended Passive Mode (|||6446|)\r\n"), Some(6446));
        assert_eq!(parse_epsv(b"229 ok (###54321#)\r\n"), Some(54321));
        assert_eq!(parse_epsv(b"229 bad"), None);

        assert_eq!(
            parse_pasv(b"227 Entering Passive Mode (127,0,0,1,195,149).\r\n"),
            Some((Ipv4Addr::LOCALHOST, 195 * 256 + 149))
        );
        assert_eq!(parse_pasv(b"227 bad (1,2,3)"), None);
    }

    #[test]
    fn parses_pwd_with_escaped_quotes_and_raw_bytes() {
        assert_eq!(parse_pwd(b"257 \"/home/alice\" is where you are\r\n"), Some(b"/home/alice".to_vec()));
        assert_eq!(parse_pwd(b"257 \"/a\"\"b/caf\xe9\"\r\n"), Some(b"/a\"b/caf\xe9".to_vec()));
    }

    #[test]
    fn parses_feat_and_mlst() {
        let feat = parse_feat(b"211-Features:\r\n MLST type*;size*;\r\n UTF8\r\n EPSV\r\n211 End\r\n");
        assert_eq!(feat.get("MLST"), Some(&Some("type*;size*;".to_owned())));
        assert_eq!(feat.get("UTF8"), Some(&None));
        assert_eq!(feat.get("EPSV"), Some(&None));

        let mlst = parse_mlst(b"250-Listing /a\r\n type=file;size=5; /a\r\n250 End\r\n");
        assert_eq!(mlst, Some(b"type=file;size=5; /a".to_vec()));
    }
}
