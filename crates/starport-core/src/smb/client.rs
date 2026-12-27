//! What the library has for a server. It insists on making its connections itself, so for those that go through
//! something else, this takes its place.

use std::{io, sync::Arc};

use async_trait::async_trait;
use smb2::{
    ClientConfig, Error, FileDownload, FileInfo, Result, ShareListOptions, SmbClient, Tree,
    client::{
        Connection, DfsLink, Session, shares::list_shares_with, stream::resume_file_download,
    },
    rpc::srvsvc::ShareInfo,
    transport::{ReceiveProgress, TransportReceive, TransportSend},
    types::SessionId,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, ReadHalf, WriteHalf},
    sync::Mutex,
};

use crate::route::Socket;

pub(super) enum Client {
    Direct(Box<SmbClient>),
    /// Knows nothing of folders that are on other servers, as those would be looked for directly.
    Through(Connection),
}

impl Client {
    pub async fn connect(config: ClientConfig) -> Result<Self> {
        SmbClient::connect(config).await.map(Box::new).map(Self::Direct)
    }

    /// Logs in to `host` at the other end of `stream`. Where `config` says to connect to makes no difference.
    pub async fn through(stream: Socket, host: &str, config: ClientConfig) -> Result<Self> {
        let (sender, receiver) = transport(stream);
        let mut connection = Connection::from_transport(Box::new(sender), Box::new(receiver), host);
        connection.set_compression_requested(config.compression);
        connection.set_require_encryption(config.require_encryption);
        connection.set_response_timeout(config.response_timeout);
        connection.negotiate().await?;
        if let Some(previous) = config.previous_session_id {
            connection.set_previous_session_id(previous);
        }
        let ClientConfig { username, password, domain, .. } = &config;
        Session::setup(&mut connection, username, password, domain).await?;
        Ok(Self::Through(connection))
    }

    pub fn connection(&self) -> &Connection {
        match self {
            Self::Direct(client) => client.connection(),
            Self::Through(connection) => connection,
        }
    }

    pub fn session_id(&self) -> SessionId {
        match self {
            Self::Direct(client) => client.session_id(),
            Self::Through(connection) => connection.session_id(),
        }
    }

    pub async fn connect_share(&mut self, name: &str) -> Result<Tree> {
        match self {
            Self::Direct(client) => client.connect_share(name).await,
            Self::Through(connection) => Tree::connect(connection, name).await,
        }
    }

    pub async fn list_shares(&mut self) -> Result<Vec<ShareInfo>> {
        let options = ShareListOptions::new();
        match self {
            Self::Direct(client) => client.list_shares_with(options).await,
            Self::Through(connection) => list_shares_with(connection, options).await,
        }
    }

    pub async fn resolve_dfs_link(&mut self, tree: &Tree, path: &str) -> Result<Option<DfsLink>> {
        match self {
            Self::Direct(client) => client.resolve_dfs_link(tree, path).await,
            Self::Through(_) => Ok(None),
        }
    }

    pub fn connection_for(&self, tree: &Tree) -> Result<Connection> {
        match self {
            Self::Direct(client) => client.connection_for(tree),
            Self::Through(connection) => Ok(connection.clone()),
        }
    }

    pub async fn stat(&mut self, tree: &Tree, path: &str) -> Result<FileInfo> {
        match self {
            Self::Direct(client) => client.stat(&mut tree.clone(), path).await,
            Self::Through(connection) => tree.stat(connection, path).await,
        }
    }

    pub async fn open_file_download(
        &mut self,
        tree: &Arc<Tree>,
        path: &str,
    ) -> Result<FileDownload<'static>> {
        let connection = match self {
            Self::Direct(client) => return client.open_file_download(tree, path).await,
            Self::Through(connection) => connection,
        };
        // Only going on with a download gives one that can be kept. What it compares comes from opening the file,
        // and some servers say something else about its times when asked in another way.
        let first = tree.download(connection, path).await?.checkpoint();
        let start = first.expect("it was opened by its path");
        resume_file_download(tree.clone(), connection.clone(), &start).await
    }
}

/// Every message comes after its length, in as many bytes as this with a zero in front.
const PREFIX: usize = 4;
/// Nothing can be this long, going by that.
const TOO_LONG: usize = 1 << 24;

struct Sender(Mutex<WriteHalf<Socket>>);

struct Receiver {
    reader: Mutex<ReadHalf<Socket>>,
    /// An answer that is still arriving is not one that is overdue.
    progress: Arc<ReceiveProgress>,
}

fn transport(stream: Socket) -> (Sender, Receiver) {
    let (reader, writer) = tokio::io::split(stream);
    let progress = Arc::new(ReceiveProgress::new());
    (Sender(Mutex::new(writer)), Receiver { reader: Mutex::new(reader), progress })
}

fn invalid() -> Error {
    Error::Io(io::ErrorKind::InvalidData.into())
}

fn lost(error: io::Error) -> Error {
    match error.kind() {
        io::ErrorKind::UnexpectedEof => Error::Disconnected,
        _ => Error::Io(error),
    }
}

#[async_trait]
impl TransportSend for Sender {
    async fn send(&self, message: &[u8]) -> Result<()> {
        let length = u32::try_from(message.len()).map_err(|_| invalid())?;
        if message.len() >= TOO_LONG {
            return Err(invalid());
        }
        // Each piece would become a packet of its own.
        let mut frame = Vec::with_capacity(PREFIX + message.len());
        frame.extend(length.to_be_bytes());
        frame.extend(message);
        let mut writer = self.0.lock().await;
        writer.write_all(&frame).await.map_err(Error::Io)?;
        writer.flush().await.map_err(Error::Io)
    }
}

/// Ends what was begun, also if nobody waits for the rest anymore.
struct Arriving<'a>(&'a ReceiveProgress);

impl Drop for Arriving<'_> {
    fn drop(&mut self) {
        self.0.end_frame();
    }
}

#[async_trait]
impl TransportReceive for Receiver {
    async fn receive(&self) -> Result<Vec<u8>> {
        let mut reader = self.reader.lock().await;
        let mut prefix = [0; PREFIX];
        reader.read_exact(&mut prefix).await.map_err(lost)?;
        let length = u32::from_be_bytes(prefix) as usize;
        if length >= TOO_LONG {
            return Err(invalid());
        }
        self.progress.begin_frame(length);
        let _arriving = Arriving(&self.progress);
        let mut message = vec![0; length];
        let mut filled = 0;
        while filled < length {
            match reader.read(&mut message[filled..]).await.map_err(lost)? {
                0 => return Err(Error::Disconnected),
                count => {
                    filled += count;
                    self.progress.record(count);
                }
            }
        }
        Ok(message)
    }

    fn receive_progress(&self) -> Option<Arc<ReceiveProgress>> {
        Some(self.progress.clone())
    }
}

#[cfg(test)]
mod tests {
    use tokio::net::{TcpListener, TcpStream};

    use super::*;

    #[tokio::test]
    async fn messages_arrive_whole() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let near = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (mut far, _) = listener.accept().await.unwrap();
        let (sender, receiver) = transport(Socket::Tcp(near));

        sender.send(&[7; 300]).await.unwrap();
        let mut sent = [0; 304];
        far.read_exact(&mut sent).await.unwrap();
        assert_eq!((&sent[..4], &sent[4..]), (&[0, 0, 1, 44][..], &[7; 300][..]));
        assert!(sender.send(&vec![0; TOO_LONG]).await.is_err());

        far.write_all(&[0, 0, 0, 3, 1, 2]).await.unwrap();
        let rest = async {
            tokio::task::yield_now().await;
            far.write_all(&[3, 0, 0, 0, 0]).await.unwrap();
        };
        let (message, ()) = tokio::join!(receiver.receive(), rest);
        assert_eq!(message.unwrap(), [1, 2, 3]);
        assert!(receiver.receive().await.unwrap().is_empty());
        far.write_all(&[1, 0, 0, 0]).await.unwrap();
        assert!(matches!(receiver.receive().await, Err(Error::Io(_))), "not a message");
        far.write_all(&[0, 0, 0, 9, 1]).await.unwrap();
        drop(far);
        assert!(matches!(receiver.receive().await, Err(Error::Disconnected)));
    }
}
