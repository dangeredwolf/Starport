//! Where the bytes of an upload come from: a file on this computer, or one on another server.

use std::{io, path::Path, time::SystemTime};

use starport_text::{text, text_later};
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt},
};

use super::{Activity, CHUNK, FINISH, Patience, Progress, STEP, StallTimer, look_up};
use crate::{
    EntryKind, Error, ErrorKind, Fingerprint, HashAlgorithm, Metadata, RemotePath, RemoteReader,
    Result, Session, Staged,
    error::deadline,
    hash::Hasher,
    session::{Lease, lease_both},
    tree::is_lasting,
};

type LocalVersion = (u64, Option<SystemTime>);

fn version(metadata: &std::fs::Metadata) -> LocalVersion {
    (metadata.len(), metadata.modified().ok())
}

fn fingerprint((size, modified): &LocalVersion) -> Fingerprint {
    Fingerprint { size: Some(*size), modified: *modified, modified_rounded: false, revision: None }
}

/// Fails if a file on a server is not the version that somebody has decided about any more. Asked before each
/// try, as one that was cut off may find another version the next time.
pub(crate) type SourceCheck<'a> = dyn Fn(&Metadata) -> Result<()> + Send + Sync + 'a;

pub(super) enum Source<'a> {
    Local(LocalSource<'a>),
    Server(ServerSource<'a>),
}

pub(super) struct LocalSource<'a> {
    path: &'a Path,
    file: File,
    version: LocalVersion,
}

pub(super) struct ServerSource<'a> {
    session: &'a Session,
    path: &'a RemotePath,
    /// From a listing. Used by the first attempt.
    known: Option<Metadata>,
    is_expected: Option<&'a SourceCheck<'a>>,
    version: Option<Fingerprint>,
    size: u64,
    /// What the reader has not delivered yet.
    left: u64,
    /// Protocol-specific file version, carried across retries.
    staged: Option<Staged>,
    lease: Option<Lease>,
    /// Present while the server is in the middle of sending the file.
    reader: Option<Box<dyn RemoteReader>>,
    /// The last error came from here, and says nothing about the server that the file goes to.
    has_failed: bool,
    /// The server does not say how large the file is.
    pub(super) lacks_size: bool,
}

impl<'a> LocalSource<'a> {
    pub(super) async fn open(local: &'a Path) -> Result<Self> {
        let cannot_read =
            |e| Error::local(text!("cannot read {local}", local = local.display()), e);
        let file = File::open(local).await.map_err(cannot_read)?;
        let version = version(&file.metadata().await.map_err(cannot_read)?);
        Ok(Self { path: local, file, version })
    }

    /// Fails if it is not the `known` version any more.
    pub(super) async fn open_version(local: &'a Path, known: &Fingerprint) -> Result<Self> {
        let source = Self::open(local).await?;
        let found = fingerprint(&source.version);
        match (found.size, found.modified) == (known.size, known.modified) {
            true => Ok(source),
            false => Err(source.changed()),
        }
    }

    fn changed(&self) -> Error {
        Error::new(
            ErrorKind::LocalChanged,
            text!("{path} changed while it was being uploaded", path = self.path.display()),
        )
    }
}

impl<'a> ServerSource<'a> {
    pub(super) fn new(
        session: &'a Session,
        path: &'a RemotePath,
        known: Option<Metadata>,
        is_expected: Option<&'a SourceCheck<'a>>,
    ) -> Self {
        Self {
            session,
            path,
            known: known.filter(|known| known.kind != EntryKind::Symlink && known.size.is_some()),
            is_expected,
            version: None,
            size: 0,
            left: 0,
            staged: None,
            lease: None,
            reader: None,
            has_failed: false,
            lacks_size: false,
        }
    }
}

fn cannot_read(error: io::Error) -> Error {
    Error::local(text!("cannot read the file being uploaded"), error)
}

impl Source<'_> {
    pub(super) fn size(&self) -> u64 {
        match self {
            Self::Local(local) => local.version.0,
            Self::Server(server) => server.size,
        }
    }

    /// The version that is being read, if any later one can be told from it.
    pub(super) fn version(&self) -> Option<String> {
        let version = match self {
            Self::Local(local) => Some(fingerprint(&local.version)),
            Self::Server(server) => server.version,
        };
        version.filter(is_lasting).map(|version| version.to_string())
    }

    /// Whether this is the version that an earlier try was about. On a server, that is found out once
    /// it is looked up.
    pub(super) fn recall(&mut self, version: &str) -> bool {
        let Ok(version) = version.parse::<Fingerprint>() else { return false };
        match self {
            Self::Local(local) => fingerprint(&local.version) == version,
            Self::Server(server) => {
                let Some(size) = version.size else { return false };
                (server.version, server.size) = (Some(version), size);
                true
            }
        }
    }

    /// The connection for `session`, which the file goes to. Also makes the one that it comes from.
    pub(super) async fn connect(&mut self, session: &Session) -> Result<Lease> {
        match self {
            Self::Local(_) => session.transfer_lease().await,
            Self::Server(server) => {
                (server.reader, server.lease, server.has_failed) = (None, None, false);
                let (lease, target) = lease_both(server.session, session).await?;
                server.lease = Some(lease);
                Ok(target)
            }
        }
    }

    /// Lets go of the connection, and says whether the last error was its fault.
    pub(super) fn disconnect(&mut self) -> bool {
        match self {
            Self::Local(_) => false,
            Self::Server(server) => {
                let lease = server.lease.take();
                // The rest of the file is still on its way, so nobody else can use the connection.
                if server.reader.take().is_none()
                    && let Some(lease) = lease
                {
                    lease.release();
                }
                std::mem::take(&mut server.has_failed)
            }
        }
    }

    /// An editor may have saved again while we were reading. By path, because many editors replace
    /// the file rather than rewrite it.
    pub(super) async fn check(&mut self) -> Result<()> {
        let Self::Local(local) = self else { return Ok(()) };
        match tokio::fs::metadata(local.path).await {
            Ok(now) if version(&now) == local.version => Ok(()),
            _ => Err(local.changed()),
        }
    }

    /// Returns whether the file is still the one that was sent before. If not, that has to start over.
    pub(super) async fn prepare(&mut self) -> Result<bool> {
        match self {
            Self::Local(_) => self.check().await.map(|()| true),
            Self::Server(server) => {
                let result = server.look_up().await;
                server.note(result)
            }
        }
    }

    /// To be called before reading.
    pub(super) async fn open(&mut self, position: u64) -> Result<()> {
        match self {
            Self::Local(local) => {
                local.file.seek(io::SeekFrom::Start(position)).await.map_err(cannot_read)?;
                Ok(())
            }
            Self::Server(server) => {
                let result = server.open(position).await;
                server.note(result)
            }
        }
    }

    /// Reads a small local file into memory if it is within `limit` and has not changed.
    /// Returns `Ok(None)` for remote sources or files larger than `limit`.
    pub(super) async fn read_small(&mut self, limit: u64) -> Result<Option<Vec<u8>>> {
        let Self::Local(local) = self else { return Ok(None) };
        let size = local.version.0;
        if size > limit {
            return Ok(None);
        }
        local.file.seek(io::SeekFrom::Start(0)).await.map_err(cannot_read)?;
        let mut data = Vec::with_capacity(size as usize);
        local.file.read_to_end(&mut data).await.map_err(cannot_read)?;
        self.check().await?;
        if data.len() as u64 != size {
            let Self::Local(local) = self else { unreachable!() };
            return Err(Error::new(
                ErrorKind::LocalChanged,
                text!("{path} changed while it was being uploaded", path = local.path.display()),
            ));
        }
        Ok(Some(data))
    }

    /// Nothing is left once this returns 0.
    pub(super) async fn read(
        &mut self,
        buffer: &mut [u8],
        stall: &mut StallTimer<'_>,
    ) -> Result<usize> {
        match self {
            Self::Local(local) => local.file.read(buffer).await.map_err(cannot_read),
            Self::Server(server) => {
                let result = server.read(buffer, stall).await;
                server.note(result)
            }
        }
    }
}

impl ServerSource<'_> {
    fn note<T>(&mut self, result: Result<T>) -> Result<T> {
        if let Err(error) = &result {
            self.has_failed = true;
            if error.is_transient() {
                self.reader = None;
                if let Some(lease) = self.lease.take() {
                    return lease.settle(result);
                }
            }
        }
        result
    }

    async fn look_up(&mut self) -> Result<bool> {
        let lease = self.lease.as_mut().expect("connected");
        let found = match self.known.take() {
            Some(known) => known,
            None => look_up(&mut **lease, self.path).await?,
        };
        if found.kind == EntryKind::Directory {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                text!("{path} is a folder", path = self.path),
            ));
        }
        if let Some(is_expected) = self.is_expected {
            is_expected(&found)?;
        }
        let Some(size) = found.size else {
            self.lacks_size = true;
            return Err(Error::new(
                ErrorKind::Unsupported,
                text!("the server does not say how large {path} is", path = self.path),
            ));
        };
        let is_same = self.version.replace(found.fingerprint()) == Some(found.fingerprint());
        if !is_same {
            self.size = size;
            self.staged = None;
        }
        Ok(is_same)
    }

    async fn open(&mut self, position: u64) -> Result<()> {
        self.left = self.size.saturating_sub(position);
        if self.left == 0 && position > 0 {
            return Ok(());
        }
        let lease = self.lease.as_mut().expect("connected");
        let open = lease.read_resumable(self.path, position, Some(self.size), &mut self.staged);
        match deadline(STEP, text_later!("opening the file"), open).await {
            Ok(reader) => {
                self.reader = Some(reader);
                Ok(())
            }
            Err(error) if position > 0 && error.kind == ErrorKind::RemoteChanged => {
                // Even if size and date are the same. The next attempt starts over.
                (self.version, self.staged) = (None, None);
                Err(Error::lost(error.message))
            }
            Err(error) => Err(error),
        }
    }

    async fn read(&mut self, buffer: &mut [u8], stall: &mut StallTimer<'_>) -> Result<usize> {
        let Some(reader) = &mut self.reader else { return Ok(0) };
        // The time that the other server took does not count.
        stall.poke();
        let mut excess = [0];
        let buffer = match self.left {
            0 => &mut excess[..],
            left => {
                let most = usize::try_from(left).unwrap_or(usize::MAX).min(buffer.len());
                &mut buffer[..most]
            }
        };
        let read = stall
            .run(text_later!("downloading"), async {
                reader.read(buffer).await.map_err(|e| reader.explain(e))
            })
            .await?;
        match (self.left, read) {
            (0, 0) => {
                let reader = self.reader.take().expect("just used");
                deadline(FINISH, text_later!("finishing the download"), reader.finish()).await?;
                Ok(0)
            }
            (0, _) => Err(Error::new(
                ErrorKind::LocalChanged,
                text!("{path} changed while it was being copied", path = self.path),
            )),
            (left, 0) => Err(Error::lost(text!(
                "the server stopped after {left} of {size} bytes",
                left = self.size - left,
                size = self.size
            ))),
            (left, read) => {
                self.left = left - read as u64;
                Ok(read)
            }
        }
    }
}

/// Reads a file on a server to its end, and returns the hash of it, in lower case. None of it is kept.
/// Fails with `Unsupported` if the server does not say how large the file is, as nobody would notice then if
/// some of it was missing.
pub(crate) async fn digest(
    session: &Session,
    path: &RemotePath,
    algorithm: HashAlgorithm,
    progress: impl Fn(Progress) + Send + Sync,
) -> Result<String> {
    session.enter(path).await?;
    let mut source = Source::Server(ServerSource::new(session, path, None, None));
    let mut patience = Patience::new(session);
    let mut hash = Hasher::new(algorithm);
    let mut position = 0;
    let mut buffer = vec![0; CHUNK];
    let activity = Activity::default();
    loop {
        let attempt = async {
            let Source::Server(server) = &mut source else { unreachable!() };
            server.lease = Some(session.transfer_lease().await?);
            if !source.prepare().await? {
                (hash, position) = (Hasher::new(algorithm), 0);
            }
            let size = source.size();
            source.open(position).await?;
            let mut stall = StallTimer::new(&activity);
            loop {
                let read = source.read(&mut buffer, &mut stall).await?;
                if read == 0 {
                    return Ok(());
                }
                hash.update(&buffer[..read]);
                position += read as u64;
                progress(Progress { transferred: position, total: Some(size) });
            }
        };
        let result = attempt.await;
        source.disconnect();
        match result {
            Ok(()) => return Ok(hash.finish()),
            Err(error) => patience.after(error, position).await?,
        }
    }
}
