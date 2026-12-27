//! Files on their way in and out.

use std::{
    io,
    pin::Pin,
    sync::{
        Arc, Mutex as SyncMutex,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll, ready},
    time::Duration,
};

use async_trait::async_trait;
use futures_util::future::BoxFuture;
use smb2::{FileDownload, FileWriter, ReadAhead, WriteBehind, WriteCheckpoint};
use starport_text::text;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    time::Instant,
};

use super::translate;
use crate::{Error, RemotePath, RemoteReader, RemoteWriter, Result};

/// Small enough for a very slow connection to show some progress in time.
const SMALL_PIECE: u32 = 64 * 1024;
/// Less work, once the connection has turned out to be fast.
const LARGE_PIECE: u32 = 512 * 1024;
/// This much within [`FAST_TIME`] is fast.
const FAST_BYTES: u64 = 2 * 1024 * 1024;
const FAST_TIME: Duration = Duration::from_secs(2);
/// At most 16 MiB per stream. The adaptive window tops out at 4 MiB, which
/// leaves a fast link idle while the first answers make their way back.
const WINDOW: usize = 32;
const WIDE_TIME: Duration = Duration::from_millis(250);
/// When to first make sure that everything has arrived, as that is where to continue if the
/// connection is lost. It means waiting for the server's disk, so the time doubles until...
const FIRST_CHECKPOINT: Duration = Duration::from_secs(1);
/// ...it is this long.
const CHECKPOINTS: Duration = Duration::from_secs(8);

/// Count delivered reads and acknowledged writes, never bytes merely queued.
/// If a fast connection slows down, give pacing back to the adaptive window.
enum Pace {
    Starting { start: Instant, can_widen: bool },
    Wide { since: Instant, baseline: u64 },
    Settled,
}

#[derive(Debug, PartialEq)]
enum Change {
    LargerPieces,
    Widen,
    BackOff,
}

impl Pace {
    fn new(rtt: Option<Duration>) -> Self {
        // At 4 ms the adaptive 4 MiB already covers a GiB/s. A deeper
        // queue on a LAN just ties up more memory and delays other traffic.
        let can_widen = rtt.is_some_and(|delay| delay > Duration::from_millis(4));
        Self::Starting { start: Instant::now(), can_widen }
    }

    fn update(&mut self, delivered: u64, now: Instant) -> Option<Change> {
        match *self {
            Self::Starting { start, can_widen } if delivered >= FAST_BYTES => {
                let elapsed = now.duration_since(start);
                if can_widen && elapsed < WIDE_TIME {
                    *self = Self::Wide { since: now, baseline: delivered };
                    Some(Change::Widen)
                } else {
                    *self = Self::Settled;
                    (elapsed < FAST_TIME).then_some(Change::LargerPieces)
                }
            }
            Self::Wide { since, baseline }
                if now.duration_since(since) >= Duration::from_secs(1) =>
            {
                if delivered - baseline < 2 * FAST_BYTES {
                    *self = Self::Settled;
                    return Some(Change::BackOff);
                }
                *self = Self::Wide { since: now, baseline: delivered };
                None
            }
            _ => None,
        }
    }
}

pub(super) struct Reader {
    path: RemotePath,
    download: Download,
    pace: Pace,
    /// Server-negotiated maximum piece size; overrides must stay at or below this.
    max_piece: u32,
    piece: Vec<u8>,
    taken: usize,
}

type Piece = Option<smb2::Result<Vec<u8>>>;

enum Download {
    Waiting(BoxFuture<'static, (FileDownload<'static>, Piece)>),
    Done,
}

fn next(mut download: FileDownload<'static>) -> Download {
    Download::Waiting(Box::pin(async move {
        let piece = download.next_chunk().await;
        (download, piece)
    }))
}

fn capped_piece(desired: u32, max_piece: u32) -> u32 {
    desired.min(max_piece).max(1)
}

impl Reader {
    pub fn new(path: RemotePath, download: FileDownload<'static>, rtt: Option<Duration>) -> Self {
        let max_piece = download.chunk_size();
        let download = next(download.with_chunk_size(capped_piece(SMALL_PIECE, max_piece)));
        Self { path, download, pace: Pace::new(rtt), max_piece, piece: vec![], taken: 0 }
    }

    /// Waits for the next piece. There is none at the end.
    fn poll_piece(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.taken == self.piece.len() {
            let Download::Waiting(waiting) = &mut self.download else { break };
            let (mut download, piece) = ready!(waiting.as_mut().poll(cx));
            self.download = Download::Done;
            let Some(piece) = piece else { break };
            self.piece = piece.map_err(|e| io::Error::other(translate(&self.path, &e)))?;
            self.taken = 0;
            if let Some(change) = self.pace.update(download.bytes_received(), Instant::now()) {
                download = download.with_chunk_size(capped_piece(LARGE_PIECE, self.max_piece));
                download = download.with_read_ahead(match change {
                    Change::Widen => ReadAhead::Fixed(WINDOW),
                    Change::LargerPieces | Change::BackOff => ReadAhead::Adaptive,
                });
            }
            self.download = next(download);
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncRead for Reader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        ready!(self.poll_piece(cx))?;
        let rest = &self.piece[self.taken..];
        let length = rest.len().min(buf.remaining());
        buf.put_slice(&rest[..length]);
        self.taken += length;
        Poll::Ready(Ok(()))
    }
}

#[async_trait]
impl RemoteReader for Reader {
    async fn finish(self: Box<Self>) -> Result<()> {
        match self.download {
            Download::Done => Ok(()),
            Download::Waiting(_) => {
                Err(Error::lost(text!("{path}: stopped before the end", path = self.path)))
            }
        }
    }

    fn explain(&self, error: io::Error) -> Error {
        explain(&self.path, error)
    }
}

/// Carries the last flushed [`WriteCheckpoint`] (including file identity) across upload retries.
#[derive(Default)]
pub(super) struct UploadCheckpoint(SyncMutex<Option<WriteCheckpoint>>);

impl UploadCheckpoint {
    pub fn new(checkpoint: Option<WriteCheckpoint>) -> Self {
        Self(SyncMutex::new(checkpoint))
    }

    pub fn get(&self) -> Option<WriteCheckpoint> {
        *self.0.lock().unwrap()
    }

    fn record(&self, checkpoint: WriteCheckpoint) {
        *self.0.lock().unwrap() = Some(checkpoint);
    }
}

pub(super) struct Writer {
    path: RemotePath,
    state: State,
    pace: Pace,
    max_piece: u32,
    piece: usize,
    /// Where the next byte goes.
    position: u64,
    /// Everything before this has been stored and tied to a verified file identity.
    confirmed: Arc<AtomicU64>,
    checkpoint_state: Arc<UploadCheckpoint>,
    has_identity: bool,
    checkpoint: Instant,
    interval: Duration,
}

enum State {
    Ready(Box<FileWriter>, Vec<u8>),
    Sending(BoxFuture<'static, (Box<FileWriter>, Vec<u8>, smb2::Result<()>)>),
    Failed,
}

impl Writer {
    pub fn new(
        path: RemotePath,
        writer: FileWriter,
        offset: u64,
        checkpoint_state: Arc<UploadCheckpoint>,
        rtt: Option<Duration>,
    ) -> Self {
        let has_identity = writer.identity().is_some();
        let max_piece = writer.chunk_size();
        let writer = writer.with_chunk_size(capped_piece(SMALL_PIECE, max_piece));
        let piece = writer.chunk_size() as usize;
        Self {
            path,
            state: State::Ready(Box::new(writer), Vec::new()),
            pace: Pace::new(rtt),
            max_piece,
            piece,
            position: offset,
            confirmed: Arc::new(AtomicU64::new(if has_identity { offset } else { 0 })),
            checkpoint_state,
            has_identity,
            checkpoint: Instant::now(),
            interval: FIRST_CHECKPOINT,
        }
    }

    fn poll_sent(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let State::Sending(sending) = &mut self.state {
            let (writer, data, result) = ready!(sending.as_mut().poll(cx));
            self.state = State::Failed;
            result.map_err(|error| io::Error::other(translate(&self.path, &error)))?;
            self.state = State::Ready(writer, data);
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for Writer {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        ready!(self.poll_sent(cx))?;
        let State::Ready(mut writer, mut data) = std::mem::replace(&mut self.state, State::Failed)
        else {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        };
        if let Some(change) = self.pace.update(writer.bytes_written(), Instant::now()) {
            let policy = match change {
                Change::Widen => WriteBehind::Fixed(WINDOW),
                Change::LargerPieces | Change::BackOff => WriteBehind::Adaptive,
            };
            writer = Box::new(
                writer
                    .with_chunk_size(capped_piece(LARGE_PIECE, self.max_piece))
                    .with_write_behind(policy),
            );
            self.piece = writer.chunk_size() as usize;
        }
        data.clear();
        data.extend_from_slice(&buf[..buf.len().min(self.piece)]);
        let length = data.len();
        self.position += length as u64;
        // Answers arrive in any order, so only once there are none left to wait for is it certain
        // that nothing is missing in between.
        let checkpoint = (self.checkpoint.elapsed() >= self.interval).then(|| {
            self.checkpoint = Instant::now();
            self.interval = (self.interval * 2).min(CHECKPOINTS);
            (self.confirmed.clone(), self.checkpoint_state.clone())
        });
        self.state = State::Sending(Box::pin(async move {
            let result = async {
                writer.write_chunk(&data).await?;
                if let Some((confirmed, checkpoint_state)) = checkpoint {
                    let saved = writer.flush_checkpoint().await?;
                    // Only advance the resumable watermark when the server proved file identity;
                    // otherwise retries must restart from 0 rather than appending unverified data.
                    if saved.identity.is_some() {
                        let offset = saved.offset;
                        checkpoint_state.record(saved);
                        confirmed.store(offset, Ordering::Release);
                    }
                }
                Ok(())
            };
            let result = result.await;
            (writer, data, result)
        }));
        // Starts it. An error is reported by whatever comes next.
        if let Poll::Ready(Err(error)) = self.poll_sent(cx) {
            return Poll::Ready(Err(error));
        }
        Poll::Ready(Ok(length))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_sent(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_flush(cx)
    }
}

#[async_trait]
impl RemoteWriter for Writer {
    async fn finish(mut self: Box<Self>) -> Result<()> {
        let sent = std::future::poll_fn(|cx| self.poll_sent(cx)).await;
        sent.map_err(|error| self.explain(error))?;
        let State::Ready(writer, _) = self.state else {
            return Err(Error::lost(text!("{path}: the connection was lost", path = self.path)));
        };
        writer.finish().await.map_err(|error| translate(&self.path, &error))?;
        if self.has_identity {
            self.confirmed.store(self.position, Ordering::Release);
        }
        Ok(())
    }

    fn explain(&self, error: io::Error) -> Error {
        explain(&self.path, error)
    }

    fn confirmed_counter(&self) -> Option<Arc<AtomicU64>> {
        Some(self.confirmed.clone())
    }
}

fn explain(path: &RemotePath, error: io::Error) -> Error {
    match error.downcast::<Error>() {
        Ok(error) => error,
        Err(error) => Error::lost(text!("{path}: the connection was lost ({error})")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fast_lan_keeps_the_adaptive_window() {
        for rtt in [None, Some(Duration::from_millis(1))] {
            let mut pace = Pace::new(rtt);
            assert_eq!(pace.update(FAST_BYTES, Instant::now()), Some(Change::LargerPieces));
        }
    }

    #[test]
    fn a_slow_start_never_builds_a_large_queue() {
        let start = Instant::now();
        let mut pace = Pace::Starting { start, can_widen: true };
        assert_eq!(pace.update(FAST_BYTES - 1, start), None);
        assert_eq!(pace.update(FAST_BYTES, start + FAST_TIME), None);
        assert_eq!(pace.update(10 * FAST_BYTES, start + FAST_TIME), None);
        let mut moderate = Pace::Starting { start, can_widen: true };
        assert_eq!(moderate.update(FAST_BYTES, start + WIDE_TIME), Some(Change::LargerPieces));
    }

    #[test]
    fn a_stalled_window_reverts_to_adaptive_pacing() {
        let start = Instant::now();
        let mut pace = Pace::Starting { start, can_widen: true };
        assert_eq!(pace.update(FAST_BYTES, start), Some(Change::Widen));
        assert_eq!(pace.update(4 * FAST_BYTES, start + Duration::from_secs(1)), None);
        assert_eq!(
            pace.update(4 * FAST_BYTES + 1, start + Duration::from_secs(2)),
            Some(Change::BackOff)
        );
        assert_eq!(pace.update(20 * FAST_BYTES, start + Duration::from_secs(3)), None);
    }

    #[test]
    fn piece_size_never_exceeds_negotiated_limit() {
        assert_eq!(capped_piece(SMALL_PIECE, 65_536), 65_536);
        assert_eq!(capped_piece(LARGE_PIECE, 65_536), 65_536);
        assert_eq!(capped_piece(SMALL_PIECE, 32_768), 32_768);
        assert_eq!(capped_piece(LARGE_PIECE, 32_768), 32_768);
        assert_eq!(capped_piece(SMALL_PIECE, 1_048_576), SMALL_PIECE);
        assert_eq!(capped_piece(LARGE_PIECE, 1_048_576), LARGE_PIECE);
    }
}
