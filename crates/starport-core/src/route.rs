//! How connections get to where they go: directly, through SSH servers on the way, or through a program.
//!
//! Every protocol gets its connections from here. A [`Way`] that leads through something else never turns into
//! a direct one: if it does not work, there is no connection.

use std::{
    io,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
    task::{Context, Poll},
};

use futures_util::future::BoxFuture;
use russh::{ChannelOpenFailure, ChannelStream, client::Msg};
use starport_text::text;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
};

use crate::{
    Error, ErrorKind, Interaction, Result,
    sftp::{
        SshTarget, config,
        connection::{Connection, SilentInteraction},
        gateway::Gateway,
        proxy::{Process, ProxyCommand},
    },
};

/// Connections to a server on the way, for SFTP. That is what it takes for browsing, transfers, and the
/// additional ones for large files not to share the bandwidth of a single one.
pub(crate) const MOST_LANES: usize = 2 + crate::sftp::MULTI_CONN_HELPERS;
/// For other protocols, which have connections by the dozen.
const FEW_LANES: usize = 2;

/// The SSH servers to go through to one that has nothing to do with SSH itself. The default is a direct
/// connection.
#[derive(Clone, Default)]
pub struct Route(Option<Arc<Through>>);

struct Through {
    jumps: Vec<SshTarget>,
    gateway: tokio::sync::Mutex<Option<Arc<Gateway>>>,
    /// The same, for those who cannot wait.
    current: Mutex<Option<Arc<Gateway>>>,
    /// Nothing is kept for later anymore.
    is_released: AtomicBool,
}

impl Route {
    /// Through these, one after the other. Without any, this is a direct connection.
    pub fn through(jumps: Vec<SshTarget>) -> Self {
        if jumps.is_empty() {
            return Self(None);
        }
        let (gateway, current, is_released) = Default::default();
        Self(Some(Arc::new(Through { jumps, gateway, current, is_released })))
    }

    pub(crate) fn is_direct(&self) -> bool {
        self.0.is_none()
    }

    /// Connects to those on the way, and asks the user whatever that takes. So no deadline should be running.
    pub(crate) async fn prepare(&self, interaction: &dyn Interaction) -> Result<Dialer> {
        let Some(through) = &self.0 else { return Ok(Dialer::Direct) };
        let gateway = {
            let mut gateway = through.gateway.lock().await;
            match &*gateway {
                Some(gateway) => gateway.clone(),
                None => {
                    let found = config::gateway(&through.jumps).await?;
                    if !through.is_released.load(SeqCst) {
                        *through.current.lock().unwrap() = Some(found.clone());
                        *gateway = Some(found.clone());
                    }
                    found
                }
            }
        };
        Way::Through(gateway).prepare(FEW_LANES, interaction).await
    }

    /// For when there is no time for questions. If there are any, the connection counts as lost, and the next one
    /// starts by asking.
    pub(crate) async fn prepare_silently(&self) -> Result<Dialer> {
        self.prepare(&SilentInteraction).await.map_err(|error| match error.is_transient() {
            true => error,
            false => Error::lost(error.message),
        })
    }

    pub(crate) fn suspect(&self) {
        if let Some(through) = &self.0
            && let Some(gateway) = &*through.current.lock().unwrap()
        {
            gateway.suspect();
        }
    }

    /// Lets go of the servers on the way. They stay connected for as long as anybody else needs them.
    pub(crate) async fn release(&self) {
        if let Some(through) = &self.0 {
            through.is_released.store(true, SeqCst);
            *through.gateway.lock().await = None;
            *through.current.lock().unwrap() = None;
        }
    }
}

/// How to get to an SSH server.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) enum Way {
    #[default]
    Direct,
    Through(Arc<Gateway>),
    Command(Arc<ProxyCommand>),
}

impl Way {
    /// See [`Route::prepare`]. `lanes` is how many connections to have at most to the last one on the way.
    pub fn prepare<'a>(
        &'a self,
        lanes: usize,
        interaction: &'a dyn Interaction,
    ) -> BoxFuture<'a, Result<Dialer>> {
        // Each on the way has a way of its own.
        Box::pin(async move {
            Ok(match self {
                Self::Direct => Dialer::Direct,
                Self::Through(gateway) => {
                    let connection = gateway.open(lanes, interaction).await?;
                    Dialer::Through(gateway.clone(), connection)
                }
                Self::Command(command) => {
                    command.ask(interaction).await?;
                    Dialer::Command(command.clone())
                }
            })
        })
    }

    /// If there are any doubts about those on the way, finds out about them.
    pub fn check(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if let Self::Through(gateway) = self {
                gateway.check().await;
            }
        })
    }

    /// Something suggested that existing connections are dead.
    pub fn suspect(&self) {
        if let Self::Through(gateway) = self {
            gateway.suspect();
        }
    }
}

/// Ready to connect without asking anybody.
#[derive(Clone)]
pub(crate) enum Dialer {
    Direct,
    Through(Arc<Gateway>, Arc<Connection>),
    Command(Arc<ProxyCommand>),
}

impl Dialer {
    /// The last server on the way is the one to look up the name of the host, as nobody else may know it.
    pub async fn connect(&self, host: &str, port: u16) -> Result<Socket> {
        match self {
            Self::Direct => crate::tcp::connect(host, port).await.map(Socket::Tcp),
            Self::Command(command) => command.start().map(Box::new).map(Socket::Process),
            Self::Through(gateway, connection) => {
                // This may be given up on, for example because of a deadline. Then the one on the way may be
                // what does not answer.
                let mut doubt = Doubt(Some(gateway));
                let opened = connection.open_direct(host, port).await;
                let jump = &gateway.name();
                if matches!(opened, Err(russh::Error::ChannelOpenFailure(_))) {
                    doubt.0 = None;
                }
                let stream = opened.map_err(|error| unopened(jump, host, port, error))?;
                doubt.0 = None;
                let connection = connection.clone();
                Ok(Socket::Channel(Box::new(Forwarded { stream, _connection: connection })))
            }
        }
    }
}

/// Why the server with this name does not lead there.
pub(crate) fn unopened(name: &str, host: &str, port: u16, error: russh::Error) -> Error {
    use ChannelOpenFailure::{AdministrativelyProhibited, UnknownChannelType};
    match error {
        russh::Error::ChannelOpenFailure(AdministrativelyProhibited | UnknownChannelType) => {
            Error::new(
                ErrorKind::Unsupported,
                text!("the SSH server {name} does not allow connections to {host}:{port}"),
            )
        }
        russh::Error::ChannelOpenFailure(_) => Error::new(
            ErrorKind::Unreachable,
            text!("the SSH server {name} cannot connect to {host}:{port}"),
        ),
        error => Error::lost(text!("the connection to the SSH server {name} was lost: {error}")),
    }
}

struct Doubt<'a>(Option<&'a Arc<Gateway>>);

impl Drop for Doubt<'_> {
    fn drop(&mut self) {
        if let Some(gateway) = self.0 {
            gateway.suspect();
        }
    }
}

/// A connection, whatever it goes through.
pub(crate) enum Socket {
    Tcp(TcpStream),
    Channel(Box<Forwarded>),
    Process(Box<Process>),
}

pub(crate) struct Forwarded {
    stream: ChannelStream<Msg>,
    /// Everything that goes through it keeps it alive.
    _connection: Arc<Connection>,
}

impl Socket {
    /// Unless something else is in between.
    pub fn tcp(&self) -> Option<&TcpStream> {
        match self {
            Self::Tcp(stream) => Some(stream),
            _ => None,
        }
    }
}

macro_rules! inner {
    ($socket:expr, $stream:ident => $call:expr) => {
        match &mut *$socket {
            Socket::Tcp(stream) => {
                let $stream = Pin::new(stream);
                $call
            }
            Socket::Channel(forwarded) => {
                let $stream = Pin::new(&mut forwarded.stream);
                $call
            }
            Socket::Process(process) => {
                let $stream = Pin::new(&mut **process);
                $call
            }
        }
    };
}

impl AsyncRead for Socket {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        inner!(self, stream => stream.poll_read(cx, buf))
    }
}

impl AsyncWrite for Socket {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        inner!(self, stream => stream.poll_write(cx, buf))
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        inner!(self, stream => stream.poll_write_vectored(cx, bufs))
    }

    fn is_write_vectored(&self) -> bool {
        self.tcp().is_some_and(AsyncWrite::is_write_vectored)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        inner!(self, stream => stream.poll_flush(cx))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        inner!(self, stream => stream.poll_shutdown(cx))
    }
}
