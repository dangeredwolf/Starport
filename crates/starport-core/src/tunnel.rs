//! Ports that lead through an SSH server, without any files being involved.
//!
//! A [`Tunnel`] keeps one connection to the server and carries any number of [`Forward`]s. Its ports on this
//! computer stay open while the connection is being replaced, so that other programs can wait for that.

use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use russh::ChannelOpenFailure;
use starport_text::{text, text_later};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, copy_bidirectional_with_sizes},
    net::{TcpListener, TcpStream},
    sync::{mpsc, watch},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;

use crate::{
    Error, ErrorKind, Interaction, Result,
    error::deadline,
    route,
    sftp::{
        SshTarget,
        auth::Remembered,
        config::{self, Settings},
        connection::{Arrival, Arrivals, Connection, SilentInteraction, log_in},
    },
};

const STEP: Duration = Duration::from_secs(15);
/// How long somebody who connects to a port may have to wait for the tunnel to come back.
const PATIENCE: Duration = Duration::from_secs(15);
const FIRST_PAUSE: Duration = Duration::from_secs(1);
const LONGEST_PAUSE: Duration = Duration::from_secs(30);
/// A connection that did not even last this long says nothing about the next.
const STEADY: Duration = Duration::from_secs(30);
/// How many automatic ports to try, if they turn out to be taken on another address.
const MOST_UNFIT: usize = 20;
/// Read at once, in each direction.
const PIECE: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ForwardKind {
    /// A port on this computer leads to a host that the SSH server can reach.
    #[default]
    Local,
    /// A port on the SSH server leads to a host that this computer can reach.
    Remote,
    /// A port on this computer is a SOCKS proxy, where other programs say for each connection where it goes.
    Dynamic,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Forward {
    pub kind: ForwardKind,
    /// The address to listen on. If it is empty or `localhost`, only the same computer can connect, by any of the
    /// addresses that it has for itself.
    pub listen_host: String,
    /// 0 for any that is free.
    pub listen_port: u16,
    /// Where it leads. Not for [`ForwardKind::Dynamic`].
    pub host: String,
    pub port: u16,
    /// The user has agreed to let other computers connect. Without that, addresses that allow it are refused.
    pub is_exposed: bool,
}

impl Forward {
    /// From what somebody has typed: a port to listen on, or an address like `127.0.0.1:5433`, and where it leads,
    /// like `database.internal:5432`. With nothing to listen on, it is any port that is free.
    pub fn parse(kind: ForwardKind, listen: &str, destination: &str) -> Result<Self> {
        let invalid = |message| Error::new(ErrorKind::InvalidInput, message);
        let number = |text: &str| {
            let is_number = !text.is_empty() && text.bytes().all(|digit| digit.is_ascii_digit());
            let port = is_number.then(|| text.parse::<u16>().ok()).flatten();
            port.ok_or_else(|| invalid(text!("{port} is not a port", port = quoted(text))))
        };
        let (listen, destination) = (listen.trim(), destination.trim());
        let (listen_host, listen_port) = match split_port(listen) {
            Some((host, port)) => (host, number(port)?),
            None if listen.is_empty() => ("", 0),
            None => ("", number(listen)?),
        };
        let mut forward =
            Self { kind, listen_host: listen_host.into(), listen_port, ..Self::default() };
        if kind != ForwardKind::Dynamic {
            let (host, port) = split_port(destination).ok_or_else(|| {
                invalid(text!(
                    "Enter where the tunnel leads as a host and a port, like example.com:80."
                ))
            })?;
            (forward.host, forward.port) = (host.into(), number(port)?);
        }
        Ok(forward)
    }

    /// What [`parse`](Self::parse) reads as the first text.
    pub fn listen_text(&self) -> String {
        match (self.listen_host.as_str(), self.listen_port) {
            ("", 0) => String::new(),
            ("", port) => port.to_string(),
            (host, port) => join_port(host, port),
        }
    }

    /// What [`parse`](Self::parse) reads as the second text.
    pub fn destination_text(&self) -> String {
        match self.kind {
            ForwardKind::Dynamic => String::new(),
            _ => join_port(&self.host, self.port),
        }
    }

    /// Whether `listen_host` lets other computers connect.
    pub fn is_open_to_others(&self) -> bool {
        match self.listen_host.as_str() {
            "" | "localhost" => false,
            host => !host.parse::<IpAddr>().is_ok_and(|address| address.is_loopback()),
        }
    }

    pub fn validate(&self) -> Result<()> {
        let invalid = |message| Err(Error::new(ErrorKind::InvalidInput, message));
        if self.kind != ForwardKind::Remote && self.addresses().is_none() {
            let host = &self.listen_host;
            return invalid(text!("{host} is not an address to listen on. Use one like 127.0.0.1"));
        }
        if self.is_open_to_others() && !self.is_exposed {
            return invalid(text!(
                "listening on {host} lets other computers use the tunnel, which has to be allowed first",
                host = self.listen_host
            ));
        }
        if self.kind != ForwardKind::Dynamic {
            let is_name = |c: char| !c.is_whitespace() && !c.is_control();
            if self.host.is_empty() || !self.host.chars().all(is_name) {
                return invalid(text!("the tunnel needs a host to lead to"));
            }
            if self.port == 0 {
                return invalid(text!("the tunnel needs a port to lead to"));
            }
        }
        Ok(())
    }

    /// On this computer.
    fn addresses(&self) -> Option<Vec<IpAddr>> {
        Some(match self.listen_host.as_str() {
            // Which of them other programs take that for is up to them.
            "" | "localhost" => vec![Ipv4Addr::LOCALHOST.into(), Ipv6Addr::LOCALHOST.into()],
            "*" => vec![Ipv4Addr::UNSPECIFIED.into()],
            host => vec![host.parse().ok()?],
        })
    }

    /// On the server, where this is also what it calls it when somebody connects.
    fn remote_host(&self) -> &str {
        match self.listen_host.as_str() {
            "" => "localhost",
            host => host,
        }
    }

    /// All of these have the same port.
    async fn listen(&self) -> Result<Vec<TcpListener>> {
        let addresses = self.addresses().expect("validated");
        // Those that are free on one address only. They are kept until the end, not to be given the same again.
        let mut unfit = Vec::new();
        loop {
            let mut port = self.listen_port;
            let mut listeners = Vec::new();
            let mut problem = None;
            for address in &addresses {
                let address = SocketAddr::new(*address, port);
                match TcpListener::bind(address).await {
                    Ok(listener) => {
                        port = listener.local_addr().map_or(port, |address| address.port());
                        listeners.push(listener);
                    }
                    Err(error) => {
                        let is_taken = error.kind() == io::ErrorKind::AddrInUse;
                        // Not every computer has IPv6.
                        if listeners.is_empty() || is_taken {
                            problem = Some((address, error));
                            break;
                        }
                    }
                }
            }
            match problem {
                None => return Ok(listeners),
                Some(_)
                    if self.listen_port == 0
                        && !listeners.is_empty()
                        && unfit.len() < MOST_UNFIT =>
                {
                    unfit.append(&mut listeners);
                }
                Some((address, error)) => return Err(self.cannot_listen(address, error)),
            }
        }
    }

    fn cannot_listen(&self, address: SocketAddr, error: io::Error) -> Error {
        match error.kind() {
            io::ErrorKind::AddrInUse => Error::new(
                ErrorKind::AlreadyExists,
                text!("another program is using port {port}", port = self.listen_port),
            ),
            io::ErrorKind::PermissionDenied => Error::new(
                ErrorKind::PermissionDenied,
                text!(
                    "you are not allowed to use port {port}. Choose one above 1023",
                    port = self.listen_port
                ),
            ),
            _ => Error::local(text!("cannot listen on {address}"), error),
        }
    }
}

fn quoted(text: &str) -> String {
    format!("“{text}”")
}

/// IPv6 addresses come in brackets, or it would not be clear where they end.
fn split_port(text: &str) -> Option<(&str, &str)> {
    let (host, port) = text.rsplit_once(':')?;
    match host.strip_prefix('[') {
        Some(host) => Some((host.strip_suffix(']')?, port)),
        None => (!host.contains(':')).then_some((host, port)),
    }
}

pub fn join_port(host: &str, port: u16) -> String {
    match host.contains(':') {
        true => format!("[{host}]:{port}"),
        false => format!("{host}:{port}"),
    }
}

#[derive(Debug, Clone)]
pub enum TunnelStatus {
    /// The user may have to answer something.
    Connecting,
    Connected,
    /// The connection could not be made, or was lost. It tries again by itself.
    Waiting(Error),
    /// It takes the user to go on from here.
    Failed(Error),
    Stopped,
}

#[derive(Debug, Clone)]
pub struct TunnelState {
    pub status: TunnelStatus,
    /// Of each [`Forward`], the port that it listens on. 0 as long as nobody knows.
    pub ports: Vec<u16>,
    /// The tunnel works, but the last one to use it did not get anywhere, for this reason.
    pub problem: Option<Error>,
}

/// Goes on until it is stopped or dropped.
pub struct Tunnel {
    shared: Arc<Shared>,
    done: watch::Receiver<bool>,
}

struct Shared {
    /// What the user calls the server.
    name: String,
    forwards: Vec<Forward>,
    state: watch::Sender<TunnelState>,
    /// The connection to use, if there is one.
    current: watch::Sender<Option<Arc<Connection>>>,
    /// Counts reasons to doubt that it still works.
    suspicions: watch::Sender<u64>,
    stop: CancellationToken,
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        self.shared.stop.cancel();
    }
}

impl Tunnel {
    /// Fails right away if something is wrong with the forwards themselves, such as a port that is taken.
    /// Everything else is to be found in the [`state`](Self::state). `interaction` is asked until the first
    /// connection works. Later ones have to do with those answers, as nobody may be there to give others.
    pub async fn start(
        target: SshTarget,
        forwards: Vec<Forward>,
        interaction: Arc<dyn Interaction>,
    ) -> Result<Self> {
        if forwards.is_empty() {
            return Err(Error::new(ErrorKind::InvalidInput, text!("the tunnel leads nowhere")));
        }
        for forward in &forwards {
            forward.validate()?;
        }
        let mut listeners = Vec::new();
        let mut ports = Vec::new();
        for (index, forward) in forwards.iter().enumerate() {
            if forward.kind == ForwardKind::Remote {
                ports.push(forward.listen_port);
                continue;
            }
            let opened = forward.listen().await?;
            let address = opened.first().and_then(|listener| listener.local_addr().ok());
            ports.push(address.map_or(forward.listen_port, |address| address.port()));
            listeners.extend(opened.into_iter().map(|listener| (index, listener)));
        }
        let state = TunnelState { status: TunnelStatus::Connecting, ports, problem: None };
        let shared = Arc::new(Shared {
            name: target.host.clone(),
            forwards,
            state: watch::Sender::new(state),
            current: watch::Sender::new(None),
            suspicions: watch::Sender::new(0),
            stop: CancellationToken::new(),
        });
        let (finished, done) = watch::channel(false);
        let running = shared.clone();
        tokio::spawn(async move {
            // Dropping these closes their ports, and all connections that came in there.
            let mut tasks = JoinSet::new();
            for (index, listener) in listeners {
                tasks.spawn(running.clone().serve(index, listener));
            }
            let run = running.run(&target, &*interaction);
            let end = match running.stop.run_until_cancelled(run).await {
                None => TunnelStatus::Stopped,
                Some(error) => TunnelStatus::Failed(error),
            };
            running.current.send_replace(None);
            tasks.shutdown().await;
            running.state.send_modify(|state| state.status = end);
            finished.send_replace(true);
        });
        Ok(Self { shared, done })
    }

    pub fn state(&self) -> TunnelState {
        self.shared.state.borrow().clone()
    }

    /// Changes whenever the state does.
    pub fn watch(&self) -> watch::Receiver<TunnelState> {
        self.shared.state.subscribe()
    }

    /// Call when the computer wakes or changes networks. Whether the connection still works is found out right
    /// away then, and if there is none, it stops waiting before it tries again.
    pub fn network_changed(&self) {
        self.shared.suspicions.send_modify(|count| *count += 1);
    }

    /// Returns once its ports are free again.
    pub async fn stop(&self) {
        self.shared.stop.cancel();
        let _ = self.done.clone().wait_for(|done| *done).await;
    }
}

impl Shared {
    fn set(&self, status: TunnelStatus) {
        self.state.send_modify(|state| state.status = status);
    }

    fn note(&self, problem: Option<Error>) {
        self.state.send_if_modified(|state| {
            let is_new =
                problem.as_ref().map(|p| &p.message) != state.problem.as_ref().map(|p| &p.message);
            state.problem = problem;
            is_new
        });
    }

    /// Keeps it connected until that makes no sense anymore, for the reason that it returns.
    async fn run(self: &Arc<Self>, target: &SshTarget, interaction: &dyn Interaction) -> Error {
        let settings = loop {
            match config::resolve(target).await {
                Ok(settings) => break settings,
                Err(error) if error.is_transient() => tokio::time::sleep(FIRST_PAUSE).await,
                Err(error) => return error,
            }
        };
        let mut login = Login { settings, remembered: Default::default(), trusted: None };
        let mut was_connected = false;
        let mut pause = FIRST_PAUSE;
        let mut suspicions = self.suspicions.subscribe();
        loop {
            self.set(TunnelStatus::Connecting);
            let asked: &dyn Interaction =
                if was_connected { &SilentInteraction } else { interaction };
            suspicions.mark_unchanged();
            // Whoever came through the last one is gone along with it.
            let (arrivals, mut arrived) = mpsc::unbounded_channel();
            let problem = match self.connect(&mut login, &arrivals, asked).await {
                Ok(connection) => {
                    let since = tokio::time::Instant::now();
                    was_connected = true;
                    self.current.send_replace(Some(connection.clone()));
                    self.set(TunnelStatus::Connected);
                    let problem = self.attend(&connection, &mut arrived).await;
                    self.current.send_replace(None);
                    if since.elapsed() >= STEADY {
                        pause = FIRST_PAUSE;
                    }
                    problem
                }
                // The server may take a while to notice that the previous connection is gone, along with the
                // ports that it had there.
                Err(error) if error.is_transient() || was_connected && is_taken(&error) => error,
                Err(error) if was_connected && error.kind == ErrorKind::Cancelled => {
                    return Error::new(
                        ErrorKind::AuthenticationFailed,
                        text!("you have to log in to {name} again", name = self.name),
                    );
                }
                Err(error) => return error,
            };
            tracing::debug!(error = %problem, "the tunnel is down");
            self.set(TunnelStatus::Waiting(problem));
            tokio::select! {
                () = tokio::time::sleep(pause) => pause = (pause * 2).min(LONGEST_PAUSE),
                _ = suspicions.changed() => pause = FIRST_PAUSE,
            }
        }
    }

    async fn connect(
        &self,
        login: &mut Login,
        arrivals: &Arrivals,
        interaction: &dyn Interaction,
    ) -> Result<Arc<Connection>> {
        let suspicions = *self.suspicions.borrow();
        if suspicions > 0 {
            login.settings.way.suspect();
        }
        let Login { settings, remembered, trusted } = login;
        let connection =
            log_in(settings, remembered, trusted, interaction, suspicions, Some(arrivals)).await?;
        for (index, forward) in self.forwards.iter().enumerate() {
            if forward.kind != ForwardKind::Remote {
                continue;
            }
            let host = forward.remote_host();
            // One that was free before is what others know by now. But the server may not have noticed yet that
            // the previous connection is gone.
            let previous = self.state.borrow().ports[index];
            let port = deadline(STEP, text_later!("opening a port"), async {
                let mut opened = connection.listen(host, previous).await;
                if opened.is_err() && previous != forward.listen_port {
                    opened = connection.listen(host, forward.listen_port).await;
                }
                Ok(opened)
            })
            .await?
            .map_err(|error| match error {
                russh::Error::RequestDenied => Error::new(
                    ErrorKind::PermissionDenied,
                    text!(
                        "{name} does not let you use its port {port}. It may be taken, or the server \
                         does not allow this",
                        name = self.name,
                        port = previous
                    ),
                ),
                error => Error::lost(error.to_string()),
            })?;
            self.state.send_modify(|state| state.ports[index] = port);
        }
        Ok(Arc::new(connection))
    }

    /// Until the connection is gone.
    async fn attend(
        self: &Arc<Self>,
        connection: &Arc<Connection>,
        arrived: &mut mpsc::UnboundedReceiver<Arrival>,
    ) -> Error {
        let mut suspicions = self.suspicions.subscribe();
        // Ends with this connection.
        let mut guests = JoinSet::new();
        loop {
            let count = *suspicions.borrow_and_update();
            tokio::select! {
                () = connection.ended() => {
                    return Error::lost(text!("the connection to {name} was lost", name = self.name));
                }
                _ = suspicions.changed() => {}
                works = connection.still_works(count) => {
                    if !works {
                        let name = &self.name;
                        return Error::lost(text!("the connection to {name} was lost"));
                    }
                    // Wait for something to happen.
                    tokio::select! {
                        () = connection.ended() => {}
                        _ = suspicions.changed() => {}
                        Some(arrival) = arrived.recv() => {
                            guests.spawn(self.clone().welcome(arrival));
                        }
                        Some(_) = guests.join_next() => {}
                    }
                }
            }
        }
    }

    /// Somebody connected to a port on the server.
    async fn welcome(self: Arc<Self>, arrival: Arrival) {
        let Arrival { address, port, channel, reply } = arrival;
        let ports = self.state.borrow().ports.clone();
        let mut fitting = self
            .forwards
            .iter()
            .zip(ports)
            .filter(|(forward, own)| forward.kind == ForwardKind::Remote && u32::from(*own) == port)
            .map(|(forward, _)| forward);
        // Only if there are several does the address matter. Servers differ in how they put it.
        let Some(first) = fitting.next() else {
            reply.reject(ChannelOpenFailure::AdministrativelyProhibited).await;
            return;
        };
        let forward = fitting.find(|forward| forward.remote_host() == address).unwrap_or(first);
        let connecting = crate::tcp::connect(&forward.host, forward.port);
        match deadline(STEP, text_later!("connecting"), connecting).await {
            Ok(mut stream) => {
                self.note(None);
                reply.accept().await;
                pass_on(&mut channel.into_stream(), &mut stream).await;
            }
            Err(error) => {
                self.note(Some(error));
                reply.reject(ChannelOpenFailure::ConnectFailed).await;
            }
        }
    }

    /// Everybody who connects to a port on this computer.
    async fn serve(self: Arc<Self>, index: usize, listener: TcpListener) {
        let mut guests = JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => match accepted {
                    Ok((stream, _)) => {
                        guests.spawn(self.clone().guide(index, stream));
                    }
                    // Typically too many open files, which gets better as others leave.
                    Err(error) => {
                        tracing::debug!(%error, "cannot accept a connection");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                },
                Some(_) = guests.join_next() => {}
            }
        }
    }

    async fn guide(self: Arc<Self>, index: usize, mut stream: TcpStream) {
        let _ = stream.set_nodelay(true);
        let forward = &self.forwards[index];
        let is_proxy = forward.kind == ForwardKind::Dynamic;
        let (host, port) = if is_proxy {
            match tokio::time::timeout(STEP, socks::read_request(&mut stream)).await {
                Ok(Ok(destination)) => destination,
                _ => return,
            }
        } else {
            (forward.host.clone(), forward.port)
        };
        let opened = self.open(&host, port).await;
        if is_proxy {
            let answer = socks::answer(opened.as_ref().map(drop));
            if stream.write_all(&answer).await.is_err() {
                return;
            }
        }
        // Without an answer to give, all there is to do is hang up.
        if let Ok((mut channel, _connection)) = opened {
            pass_on(&mut channel, &mut stream).await;
        }
    }

    async fn open(
        &self,
        host: &str,
        port: u16,
    ) -> Result<(impl AsyncRead + AsyncWrite + Unpin + use<>, Arc<Connection>)> {
        let mut current = self.current.subscribe();
        let there = async { current.wait_for(Option::is_some).await.ok()?.clone() };
        let connection = tokio::time::timeout(PATIENCE, there).await.ok().flatten();
        let connection = connection
            .ok_or_else(|| Error::lost(text!("{name} is not connected", name = self.name)))?;
        // Goes on if it takes too long, as the server may still open it. Nobody would close that otherwise.
        let opening = tokio::spawn({
            let (connection, host) = (connection.clone(), host.to_owned());
            async move { connection.open_direct(&host, port).await }
        });
        let opened = deadline(STEP, text_later!("connecting"), async {
            let opened = opening.await.map_err(|error| Error::lost(error.to_string()))?;
            opened.map_err(|error| route::unopened(&self.name, host, port, error))
        })
        .await;
        match opened {
            Ok(channel) => {
                self.note(None);
                Ok((channel, connection))
            }
            Err(error) => {
                if error.kind == ErrorKind::TimedOut {
                    self.suspicions.send_modify(|count| *count += 1);
                }
                self.note(Some(error.clone()));
                Err(error)
            }
        }
    }
}

struct Login {
    settings: Settings,
    remembered: Remembered,
    trusted: Option<russh::keys::PublicKey>,
}

/// A port on the server.
fn is_taken(error: &Error) -> bool {
    error.kind == ErrorKind::PermissionDenied
}

/// Until both have nothing more to say, or one is gone.
async fn pass_on(
    one: &mut (impl AsyncRead + AsyncWrite + Unpin),
    other: &mut (impl AsyncRead + AsyncWrite + Unpin),
) {
    let _ = copy_bidirectional_with_sizes(one, other, PIECE, PIECE).await;
}

/// The little that it takes of RFC 1928.
mod socks {
    use super::*;

    const VERSION: u8 = 5;
    const NO_LOGIN: u8 = 0;
    const CONNECT: u8 = 1;

    fn invalid() -> io::Error {
        io::ErrorKind::InvalidData.into()
    }

    /// Where the connection is supposed to go. Names are left for the server to look up.
    pub async fn read_request(
        stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    ) -> io::Result<(String, u16)> {
        let [version, count] = read(stream).await?;
        if version != VERSION {
            return Err(invalid());
        }
        let mut ways = vec![0; count.into()];
        stream.read_exact(&mut ways).await?;
        if !ways.contains(&NO_LOGIN) {
            stream.write_all(&[VERSION, 0xFF]).await?;
            return Err(invalid());
        }
        stream.write_all(&[VERSION, NO_LOGIN]).await?;

        let [version, command, _, kind] = read(stream).await?;
        if version != VERSION {
            return Err(invalid());
        }
        let host = match kind {
            1 => IpAddr::from(read::<4>(stream).await?).to_string(),
            4 => IpAddr::from(read::<16>(stream).await?).to_string(),
            3 => {
                let [length] = read(stream).await?;
                let mut name = vec![0; length.into()];
                stream.read_exact(&mut name).await?;
                String::from_utf8(name).map_err(|_| invalid())?
            }
            _ => {
                stream.write_all(&reply(8)).await?;
                return Err(invalid());
            }
        };
        let port = u16::from_be_bytes(read(stream).await?);
        if command != CONNECT || host.is_empty() {
            stream.write_all(&reply(7)).await?;
            return Err(invalid());
        }
        Ok((host, port))
    }

    async fn read<const N: usize>(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<[u8; N]> {
        let mut bytes = [0; N];
        stream.read_exact(&mut bytes).await?;
        Ok(bytes)
    }

    pub fn answer(result: Result<(), &Error>) -> [u8; 10] {
        reply(match result.map_err(|error| error.kind) {
            Ok(()) => 0,
            Err(ErrorKind::Unsupported) => 2,
            Err(ErrorKind::Unreachable) => 4,
            Err(_) => 1,
        })
    }

    fn reply(code: u8) -> [u8; 10] {
        [VERSION, code, 0, 1, 0, 0, 0, 0, 0, 0]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn others_only_get_in_with_consent() {
        let forward = |listen_host: &str, is_exposed| Forward {
            listen_host: listen_host.into(),
            host: "db".into(),
            port: 5432,
            is_exposed,
            ..Default::default()
        };
        for host in ["", "localhost", "127.0.0.1", "127.0.0.5", "::1"] {
            assert!(!forward(host, false).is_open_to_others(), "{host}");
            assert!(forward(host, false).validate().is_ok(), "{host}");
        }
        for host in ["0.0.0.0", "*", "::", "192.168.1.5"] {
            assert!(forward(host, false).validate().is_err(), "{host}");
            assert!(forward(host, true).validate().is_ok(), "{host}");
        }
        assert!(forward("example.com", true).validate().is_err());
        let remote = Forward { kind: ForwardKind::Remote, ..forward("example.com", false) };
        assert!(remote.validate().is_err());
        assert!(Forward { is_exposed: true, ..remote }.validate().is_ok());
        assert!(Forward { host: String::new(), ..forward("", false) }.validate().is_err());
        assert!(Forward { port: 0, ..forward("", false) }.validate().is_err());
    }

    #[tokio::test]
    async fn this_computer_goes_by_two_addresses() {
        let forward = Forward { host: "db".into(), port: 5432, ..Default::default() };
        let taken = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).await;
        let listeners = forward.listen().await.unwrap();
        let addresses: Vec<_> = listeners.iter().map(|l| l.local_addr().unwrap()).collect();
        assert!(addresses.iter().all(|address| address.port() == addresses[0].port()));
        let Ok(taken) = taken else { return };
        assert_eq!(addresses.len(), 2);
        assert!(addresses[0].is_ipv4() && addresses[1].is_ipv6());

        // Half of it would lead some programs to somebody else.
        let port = taken.local_addr().unwrap().port();
        let half = Forward { listen_port: port, listen_host: "localhost".into(), ..forward };
        assert_eq!(half.listen().await.unwrap_err().kind, ErrorKind::AlreadyExists);
        let one = Forward { listen_host: "127.0.0.1".into(), ..half };
        assert_eq!(one.listen().await.unwrap().len(), 1);
    }

    #[test]
    fn servers_are_asked_for_the_very_address() {
        let host = |listen_host: &str| {
            Forward { listen_host: listen_host.into(), ..Default::default() }
                .remote_host()
                .to_owned()
        };
        assert_eq!(host(""), "localhost");
        for same in ["localhost", "127.0.0.1", "127.0.0.2", "::1", "0.0.0.0", "*"] {
            assert_eq!(host(same), same);
        }
    }

    #[tokio::test]
    async fn reads_what_programs_ask_a_proxy_for() {
        let ask = async |request: &[u8]| {
            let (mut near, mut far) = tokio::io::duplex(1024);
            far.write_all(request).await.unwrap();
            socks::read_request(&mut near).await
        };
        let name = b"\x05\x02\x00\x02\x05\x01\x00\x03\x0bexample.com\x01\xbb";
        assert_eq!(ask(name).await.unwrap(), ("example.com".into(), 443));
        let address = b"\x05\x01\x00\x05\x01\x00\x01\x0a\x00\x00\x07\x00\x50";
        assert_eq!(ask(address).await.unwrap(), ("10.0.0.7".into(), 80));
        assert!(ask(b"\x04\x01\x00\x50\x0a\x00\x00\x01\x00").await.is_err(), "an old version");
        assert!(ask(b"\x05\x01\x02").await.is_err(), "wants to log in");
        assert!(ask(b"\x05\x01\x00\x05\x02\x00\x01\x0a\x00\x00\x07\x00\x50").await.is_err());
    }
}
