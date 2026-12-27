//! What is in files. Many pieces are asked for or sent at once, so that it does not matter how far away
//! the server is.

use std::{
    io,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    task::{Context, Poll, ready},
    time::Duration,
};

use async_trait::async_trait;
use bytes::{Buf, Bytes, BytesMut};
use futures_util::{Stream, future::BoxFuture, stream::FuturesOrdered};
use nfs3_types::{
    nfs3::{COMMIT3args, READ3args, WRITE3args, nfs_fh3, stable_how},
    xdr_codec::Opaque,
};
use starport_text::text;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf},
    time::Instant,
};

use super::{
    files::{explain, restarted, stuck},
    rpc::{Channel, Question},
};
use crate::{Error, ErrorKind, RemotePath, RemoteReader, RemoteWriter, Result};

/// While answers take less than this, more could be under way.
const PROMPT: Duration = Duration::from_millis(500);
/// Everything else on the way to the server has to wait for that long.
const SLUGGISH: Duration = Duration::from_secs(2);
const SMALLEST_CHUNK: u32 = 32 * 1024;
const FIRST_CHUNK: u32 = 64 * 1024;
const FIRST_COUNT: usize = 4;
/// Enough for a gigabit across an ocean.
const MOST_IN_FLIGHT: u32 = 8 * 1024 * 1024;
/// How often to have the server write what it got to its disk. An upload that is interrupted continues
/// from there.
const COMMIT_INTERVAL: Duration = Duration::from_secs(3);

/// How much to have under way at once. Too little wastes a fast connection, too much blocks a slow one.
struct Pace {
    chunk: u32,
    count: usize,
    largest: u32,
}

impl Pace {
    fn new(largest: u32) -> Self {
        Self { chunk: FIRST_CHUNK.min(largest), count: FIRST_COUNT, largest }
    }

    fn adapt(&mut self, took: Duration) {
        if took < PROMPT {
            if self.chunk < self.largest {
                self.chunk = (self.chunk * 2).min(self.largest);
            } else if self.count < (MOST_IN_FLIGHT / self.largest) as usize {
                self.count += 1;
            }
        } else if took > SLUGGISH {
            if self.count > 2 {
                self.count = (self.count / 2).max(2);
            } else {
                self.chunk = (self.chunk / 2).max(SMALLEST_CHUNK.min(self.largest));
            }
        }
    }
}

/// A file that can be read and written, in whichever version of the protocol. Errors say which one it is.
#[async_trait]
pub(super) trait Contents: Send + Sync {
    /// May return less than was asked for.
    async fn read(&self, offset: u64, count: u32) -> Result<Read>;
    /// May write less than all of it.
    async fn write(&self, offset: u64, data: Bytes, is_stable: bool) -> Result<Written>;
    /// Has the server write everything that it got so far to its disk. Returns its verifier.
    async fn commit(&self) -> Result<u64>;
    /// It is not needed any more. Dropping it does the same, but nobody knows when.
    async fn close(self: Arc<Self>) {}
}

pub(super) struct Read {
    pub data: Opaque<'static>,
    pub is_end: bool,
    /// How long the answer took to arrive.
    pub took: Duration,
}

pub(super) struct Written {
    pub count: usize,
    /// If it is not on the disk yet. The server may still lose it if it is restarted, and then this
    /// changes.
    pub verifier: Option<u64>,
    pub took: Duration,
}

/// Nothing has to be opened in version 3.
pub(super) struct Contents3 {
    pub channel: Arc<Channel>,
    pub path: RemotePath,
    pub file: nfs_fh3,
}

impl Contents3 {
    async fn ask<Q: Question>(&self, question: &Q) -> Result<(Q::Answer, Duration)> {
        let answer = self.channel.ask_timed(question).await;
        answer.map_err(|refusal| explain(&self.path, self.channel.uid(), refusal))
    }
}

#[async_trait]
impl Contents for Contents3 {
    async fn read(&self, offset: u64, count: u32) -> Result<Read> {
        let (answer, took) =
            self.ask(&READ3args { file: self.file.clone(), offset, count }).await?;
        Ok(Read { data: answer.data, is_end: answer.eof, took })
    }

    async fn write(&self, offset: u64, data: Bytes, is_stable: bool) -> Result<Written> {
        let question = WRITE3args {
            file: self.file.clone(),
            offset,
            count: data.len() as u32,
            stable: if is_stable { stable_how::FILE_SYNC } else { stable_how::UNSTABLE },
            data: Opaque::from_bytes(data),
        };
        let (answer, took) = self.ask(&question).await?;
        let is_unstable = answer.committed == stable_how::UNSTABLE;
        let verifier = is_unstable.then(|| u64::from_be_bytes(answer.verf.0));
        Ok(Written { count: answer.count as usize, verifier, took })
    }

    async fn commit(&self) -> Result<u64> {
        let question = COMMIT3args { file: self.file.clone(), offset: 0, count: 0 };
        Ok(u64::from_be_bytes(self.ask(&question).await?.0.verf.0))
    }
}

struct Piece {
    data: Vec<Opaque<'static>>,
    is_last: bool,
    took: Duration,
}

async fn fetch(
    file: Arc<dyn Contents>,
    path: RemotePath,
    mut offset: u64,
    mut count: u32,
) -> Result<Piece> {
    let mut piece = Piece { data: vec![], is_last: false, took: Duration::ZERO };
    while count > 0 && !piece.is_last {
        let answer = file.read(offset, count).await?;
        // Servers may return less than what was asked for.
        let length = answer.data.len() as u32;
        if length > count {
            let message = text!("the server returned more than was asked for");
            return Err(Error::new(ErrorKind::Server, message).context(path));
        }
        offset += u64::from(length);
        count -= length;
        piece.is_last = answer.is_end || length == 0;
        piece.took = piece.took.max(answer.took);
        piece.data.push(answer.data);
    }
    Ok(piece)
}

pub(super) struct Reader {
    file: Arc<dyn Contents>,
    path: RemotePath,
    next: u64,
    /// How large the file was. Not where it ends, as others may be writing to it.
    size: u64,
    pace: Pace,
    asked: FuturesOrdered<BoxFuture<'static, Result<Piece>>>,
    arrived: std::vec::IntoIter<Opaque<'static>>,
    current: Opaque<'static>,
    position: usize,
    is_over: bool,
}

impl Reader {
    pub fn new(
        file: Arc<dyn Contents>,
        path: RemotePath,
        offset: u64,
        size: u64,
        largest: u32,
    ) -> Self {
        Self {
            file,
            path,
            next: offset,
            size,
            pace: Pace::new(largest),
            asked: FuturesOrdered::new(),
            arrived: vec![].into_iter(),
            current: Opaque::owned(vec![]),
            position: 0,
            is_over: false,
        }
    }
}

impl AsyncRead for Reader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        while buffer.remaining() > 0 {
            let rest = &this.current[this.position..];
            if !rest.is_empty() {
                let length = rest.len().min(buffer.remaining());
                buffer.put_slice(&rest[..length]);
                this.position += length;
                return Poll::Ready(Ok(()));
            }
            if let Some(next) = this.arrived.next() {
                (this.current, this.position) = (next, 0);
                continue;
            }
            if this.is_over {
                break;
            }
            while this.asked.len() < this.pace.count
                && (this.next < this.size || this.asked.is_empty())
            {
                let chunk = this.pace.chunk;
                let piece = fetch(this.file.clone(), this.path.clone(), this.next, chunk);
                this.asked.push_back(Box::pin(piece));
                this.next += u64::from(chunk);
            }
            match ready!(Pin::new(&mut this.asked).poll_next(cx)) {
                Some(Ok(piece)) => {
                    this.pace.adapt(piece.took);
                    this.is_over = piece.is_last;
                    this.arrived = piece.data.into_iter();
                }
                Some(Err(error)) => return Poll::Ready(Err(io::Error::other(error))),
                None => break,
            }
        }
        Poll::Ready(Ok(()))
    }
}

#[async_trait]
impl RemoteReader for Reader {
    async fn finish(self: Box<Self>) -> Result<()> {
        // Every piece was either complete or an error.
        let Self { file, asked, .. } = *self;
        drop(asked);
        file.close().await;
        Ok(())
    }

    fn explain(&self, error: io::Error) -> Error {
        Error::from_io(&self.path, error)
    }
}

/// Reads a whole small file, unless it is larger than that by now.
pub(super) async fn fetch_small(
    file: Arc<dyn Contents>,
    path: &RemotePath,
    size: u64,
    limit: u64,
    largest: u32,
) -> Result<Vec<u8>> {
    // It may have grown since somebody last looked.
    if size > limit {
        return Err(grew(path));
    }
    let reader = Reader::new(file, path.clone(), 0, size, largest);
    let mut data = Vec::with_capacity(size as usize);
    let mut limited = reader.take(limit.saturating_add(1));
    limited.read_to_end(&mut data).await.map_err(|e| Error::from_io(path, e))?;
    if data.len() as u64 > limit {
        return Err(grew(path));
    }
    Box::new(limited.into_inner()).finish().await?;
    Ok(data)
}

pub(super) fn grew(path: &RemotePath) -> Error {
    Error::new(ErrorKind::RemoteChanged, text!("{path} grew while it was being downloaded"))
}

struct Stored {
    end: u64,
    /// See [`Written::verifier`].
    verifier: Option<u64>,
    took: Duration,
}

async fn store(
    file: Arc<dyn Contents>,
    path: RemotePath,
    offset: u64,
    mut data: Bytes,
    is_stable: bool,
) -> Result<Stored> {
    let mut stored = Stored { end: offset, verifier: None, took: Duration::ZERO };
    while !data.is_empty() {
        let answer = file.write(stored.end, data.clone(), is_stable).await?;
        // Servers may take less than what they were given.
        let count = answer.count.min(data.len());
        if count == 0 {
            return Err(stuck(&path));
        }
        if let Some(verifier) = answer.verifier
            && stored.verifier.replace(verifier).is_some_and(|before| before != verifier)
        {
            return Err(restarted(&path));
        }
        data.advance(count);
        stored.end += count as u64;
        stored.took = stored.took.max(answer.took);
    }
    Ok(stored)
}

/// Writes a whole small file, and returns once it is on the disk.
pub(super) async fn store_small(
    file: Arc<dyn Contents>,
    path: RemotePath,
    data: &[u8],
    largest: u32,
) -> Result<()> {
    let mut writer = Writer::new(file, path, 0, largest);
    writer.buffer.extend_from_slice(data);
    writer.complete().await?;
    writer.file.close().await;
    Ok(())
}

pub(super) struct Writer {
    file: Arc<dyn Contents>,
    path: RemotePath,
    /// Where the next piece goes, which is still being collected in `buffer`.
    next: u64,
    buffer: BytesMut,
    pace: Pace,
    sent: FuturesOrdered<BoxFuture<'static, Result<Stored>>>,
    /// Up to where the server got everything.
    arrived: u64,
    /// Up to where it is also on the disk.
    confirmed: Arc<AtomicU64>,
    /// What the server has said since then. `None` if it has written everything right away.
    verifier: Option<u64>,
    commit: Option<(u64, BoxFuture<'static, Result<u64>>)>,
    last_commit: Instant,
}

impl Writer {
    pub fn new(file: Arc<dyn Contents>, path: RemotePath, offset: u64, largest: u32) -> Self {
        Self {
            file,
            path,
            next: offset,
            buffer: BytesMut::new(),
            pace: Pace::new(largest),
            sent: FuturesOrdered::new(),
            arrived: offset,
            confirmed: Arc::new(AtomicU64::new(offset)),
            verifier: None,
            commit: None,
            last_commit: Instant::now(),
        }
    }

    fn send(&mut self, is_stable: bool) {
        let length = self.buffer.len().min(self.pace.largest as usize);
        let data = self.buffer.split_to(length).freeze();
        let piece = store(self.file.clone(), self.path.clone(), self.next, data, is_stable);
        self.sent.push_back(Box::pin(piece));
        self.next += length as u64;
    }

    /// Checks that the server is still the one that got the rest.
    fn verify(&self, verifier: u64) -> Result<()> {
        match self.verifier {
            Some(before) if before != verifier => Err(restarted(&self.path)),
            _ => Ok(()),
        }
    }

    /// Sends what is large enough, or all of it, and takes note of what has arrived.
    fn advance(&mut self, cx: &mut Context<'_>, is_flush: bool) -> Result<()> {
        loop {
            let least = if is_flush { 1 } else { self.pace.chunk as usize };
            while self.buffer.len() >= least && self.sent.len() < self.pace.count {
                self.send(false);
            }
            // Nothing leaves before it is polled.
            let Poll::Ready(Some(stored)) = Pin::new(&mut self.sent).poll_next(cx) else { break };
            let stored = stored?;
            self.pace.adapt(stored.took);
            self.arrived = stored.end;
            match stored.verifier {
                Some(verifier) => {
                    self.verify(verifier)?;
                    self.verifier = Some(verifier);
                }
                None if self.verifier.is_none() => self.confirmed.store(self.arrived, Relaxed),
                None => {}
            }
        }
        if self.commit.is_none()
            && self.verifier.is_some()
            && self.arrived > self.confirmed.load(Relaxed)
            && self.last_commit.elapsed() >= COMMIT_INTERVAL
        {
            let file = self.file.clone();
            let commit = async move { file.commit().await };
            self.commit = Some((self.arrived, Box::pin(commit)));
        }
        if let Some((end, commit)) = &mut self.commit
            && let Poll::Ready(verifier) = commit.as_mut().poll(cx)
        {
            let end = *end;
            self.commit = None;
            self.last_commit = Instant::now();
            self.verify(verifier?)?;
            self.confirmed.store(end, Relaxed);
        }
        Ok(())
    }

    async fn complete(&mut self) -> Result<()> {
        let is_all = self.sent.is_empty() && self.arrived == self.confirmed.load(Relaxed);
        if is_all && self.buffer.len() <= self.pace.largest as usize {
            if self.buffer.is_empty() {
                return Ok(());
            }
            // One step instead of two.
            self.send(true);
        }
        std::future::poll_fn(|cx| self.poll_all(cx)).await?;
        if self.arrived > self.confirmed.load(Relaxed) {
            self.commit = None;
            let verifier = self.file.commit().await?;
            self.verify(verifier)?;
            self.confirmed.store(self.arrived, Relaxed);
        }
        Ok(())
    }

    fn poll_all(&mut self, cx: &mut Context<'_>) -> Poll<Result<()>> {
        self.advance(cx, true)?;
        match self.sent.is_empty() && self.buffer.is_empty() {
            true => Poll::Ready(Ok(())),
            false => Poll::Pending,
        }
    }
}

impl AsyncWrite for Writer {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        this.advance(cx, false).map_err(io::Error::other)?;
        let space = (this.pace.chunk as usize).saturating_sub(this.buffer.len());
        if space == 0 && !data.is_empty() {
            return Poll::Pending;
        }
        let length = space.min(data.len());
        this.buffer.extend_from_slice(&data[..length]);
        this.advance(cx, false).map_err(io::Error::other)?;
        Poll::Ready(Ok(length))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut().poll_all(cx).map_err(io::Error::other)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_flush(cx)
    }
}

#[async_trait]
impl RemoteWriter for Writer {
    async fn finish(mut self: Box<Self>) -> Result<()> {
        self.complete().await?;
        self.file.close().await;
        Ok(())
    }

    fn explain(&self, error: io::Error) -> Error {
        Error::from_io(&self.path, error)
    }

    fn confirmed_counter(&self) -> Option<Arc<AtomicU64>> {
        Some(self.confirmed.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_as_much_under_way_as_the_connection_takes() {
        let mut pace = Pace::new(256 * 1024);
        for _ in 0..100 {
            pace.adapt(Duration::from_millis(20));
        }
        assert_eq!(pace.chunk * pace.count as u32, MOST_IN_FLIGHT);
        pace.adapt(Duration::from_secs(1));
        assert_eq!(pace.chunk * pace.count as u32, MOST_IN_FLIGHT);
        for _ in 0..100 {
            pace.adapt(Duration::from_secs(5));
        }
        assert_eq!((pace.chunk, pace.count), (SMALLEST_CHUNK, 2));

        // Some servers take very little at once.
        let mut pace = Pace::new(8192);
        pace.adapt(Duration::from_secs(5));
        pace.adapt(Duration::from_secs(5));
        assert_eq!((pace.chunk, pace.count), (8192, 2));
    }
}
