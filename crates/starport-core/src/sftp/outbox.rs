//! Lets an SSH session listen while it still has a lot to send.

use std::{
    io,
    pin::Pin,
    task::{Context, Poll, ready},
};

use bytes::{Buf, BytesMut};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// As much as OpenSSH lets four channels have on their way.
const LIMIT: usize = 8 * 1024 * 1024;

/// Takes in what does not fit on the wire yet, and sends it while somebody waits for something to read.
///
/// `russh` sends everything it has before it reads again. With hundreds of small files on their way over a
/// slow connection that takes seconds, in which nobody hears of those that have arrived. So they are not
/// written down either, and would be sent again if the app was killed.
///
/// Both halves have to be used by the same task.
pub(super) struct Outbox<S> {
    inner: S,
    queue: BytesMut,
    is_flushed: bool,
}

impl<S: AsyncWrite + Unpin> Outbox<S> {
    pub(super) fn new(inner: S) -> Self {
        Self { inner, queue: BytesMut::new(), is_flushed: true }
    }

    /// Ready once nothing is left.
    fn poll_send(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while !self.queue.is_empty() {
            let sent = ready!(Pin::new(&mut self.inner).poll_write(cx, &self.queue))?;
            if sent == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            self.queue.advance(sent);
        }
        if !self.is_flushed {
            ready!(Pin::new(&mut self.inner).poll_flush(cx))?;
            self.is_flushed = true;
        }
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for Outbox<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let sent = self.poll_send(cx);
        match (Pin::new(&mut self.inner).poll_read(cx, buf), sent) {
            // What the other side had to say comes first, as it may be the reason.
            (Poll::Pending, Poll::Ready(Err(error))) => Poll::Ready(Err(error)),
            (read, _) => read,
        }
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Outbox<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if !self.queue.is_empty()
            && let Poll::Ready(Err(error)) = self.poll_send(cx)
        {
            return Poll::Ready(Err(error));
        }
        self.is_flushed = false;
        // Usually there is room, and no need for a copy.
        if self.queue.is_empty()
            && let Poll::Ready(sent) = Pin::new(&mut self.inner).poll_write(cx, buf)
        {
            return Poll::Ready(sent);
        }
        let taken = buf.len().min(LIMIT - self.queue.len());
        if taken == 0 && !buf.is_empty() {
            return Poll::Pending;
        }
        self.queue.extend_from_slice(&buf[..taken]);
        Poll::Ready(Ok(taken))
    }

    /// Does not wait for the rest, which is the whole point.
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.poll_send(cx) {
            Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
            _ => Poll::Ready(Ok(())),
        }
    }

    /// Nobody waits for replies any more. The connection may also be over because nothing gets through, so
    /// what is left is not waited for either.
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let _ = self.poll_send(cx);
        self.queue.clear();
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex, split};

    use super::*;

    #[tokio::test]
    async fn listens_while_there_is_something_left_to_send() {
        let (near, mut far) = duplex(1024);
        let (mut read, mut write) = split(Outbox::new(near));
        let data: Vec<u8> = (0..1_000_000).map(|i| (i % 251) as u8).collect();
        write.write_all(&data).await.unwrap();
        write.flush().await.unwrap();

        // The other side has only taken a little of it so far.
        far.write_all(b"got it").await.unwrap();
        let mut reply = [0; 6];
        read.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"got it");

        // The rest goes out while waiting for more to read.
        let mut arrived = vec![0; data.len()];
        tokio::select! {
            _ = read.read_u8() => panic!("nothing else was sent"),
            result = far.read_exact(&mut arrived) => { result.unwrap(); }
        }
        assert!(arrived == data, "all of it, in order");
    }

    #[tokio::test]
    async fn does_not_take_in_any_amount() {
        let (near, _far) = duplex(1024);
        let mut outbox = Outbox::new(near);
        let data = vec![0; LIMIT + 1_000_000];
        let all = tokio::time::timeout(Duration::from_millis(200), outbox.write_all(&data));
        assert!(all.await.is_err());
        assert_eq!(outbox.queue.len(), LIMIT);
    }

    #[tokio::test]
    async fn says_when_the_connection_is_gone_and_does_not_wait_to_close() {
        let (near, far) = duplex(1024);
        let mut outbox = Outbox::new(near);
        outbox.write_all(&[0; 5000]).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), outbox.shutdown()).await.unwrap().unwrap();

        let (near, mut other) = duplex(1024);
        let mut outbox = Outbox::new(near);
        outbox.write_all(&[0; 5000]).await.unwrap();
        other.write_all(b"bye").await.unwrap();
        drop((far, other));
        let mut last = [0; 3];
        outbox.read_exact(&mut last).await.unwrap();
        assert_eq!(&last, b"bye");
        assert!(outbox.write_all(&[0; 5000]).await.is_err());
    }
}
