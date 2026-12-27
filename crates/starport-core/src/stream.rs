use std::{
    io,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use async_trait::async_trait;
use starport_text::{text, text_later};
use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};

use crate::{
    EntryKind, Error, ErrorKind, Metadata, RemotePath, RemoteReader, Result, Session,
    error::deadline, session::Lease,
};

const STEP: Duration = Duration::from_secs(30);
/// No bytes for this long means that the connection is dead.
const STALL: Duration = Duration::from_secs(30);
/// After changing networks it probably is, so do not wait as long to find out.
const NETWORK_STALL: Duration = Duration::from_secs(3);

/// A file that is being read from some point on, by somebody who may not need all of it. Takes up a
/// connection until it is finished or abandoned.
pub struct Stream {
    lease: Lease,
    reader: Box<dyn RemoteReader>,
}

/// What there is to read from the end of a file on.
struct Nothing;

impl AsyncRead for Nothing {
    fn poll_read(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        _: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[async_trait]
impl RemoteReader for Nothing {
    async fn finish(self: Box<Self>) -> Result<()> {
        Ok(())
    }

    async fn abandon(self: Box<Self>) -> bool {
        true
    }

    fn explain(&self, error: io::Error) -> Error {
        Error::lost(error.to_string())
    }
}

impl Session {
    /// Starts reading at `offset`. Links are followed. Also returns what the server says about the file,
    /// to tell whether it is still the same one.
    pub async fn stream(&self, path: &RemotePath, offset: u64) -> Result<(Metadata, Stream)> {
        self.enter(path).await?;
        let mut lease = self.transfer_lease().await?;
        let opened = deadline(STEP, text_later!("opening the file"), async {
            let metadata = lease.follow(path).await?;
            if metadata.kind == EntryKind::Directory {
                return Err(Error::new(ErrorKind::InvalidInput, text!("{path} is a folder")));
            }
            // Some servers refuse to send nothing.
            if offset > 0 && metadata.size.is_some_and(|size| offset >= size) {
                return Ok((metadata, Box::new(Nothing) as Box<dyn RemoteReader>));
            }
            Ok((metadata, lease.read(path, offset).await?))
        })
        .await;
        match opened {
            Ok((metadata, reader)) => Ok((metadata, Stream { lease, reader })),
            Err(error) => lease.settle(Err(error)),
        }
    }
}

impl Stream {
    /// Returns 0 at the end of the file.
    pub async fn read(&mut self, buffer: &mut [u8]) -> Result<usize> {
        let limit = match self.lease.network.has_changed() {
            Ok(false) => STALL,
            _ => NETWORK_STALL,
        };
        deadline(limit, text_later!("downloading"), async {
            self.reader.read(buffer).await.map_err(|error| self.reader.explain(error))
        })
        .await
    }

    /// To be called at the end of the file.
    pub async fn finish(self) -> Result<()> {
        let result =
            deadline(STEP, text_later!("finishing the download"), self.reader.finish()).await;
        self.lease.settle(result)
    }

    /// To be called anywhere else.
    pub async fn abandon(self) {
        if tokio::time::timeout(STEP, self.reader.abandon()).await == Ok(true) {
            self.lease.release();
        }
    }
}
