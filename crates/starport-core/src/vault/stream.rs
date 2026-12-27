//! Encrypts and decrypts files on their way.

use std::{
    collections::VecDeque,
    io,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    task::{Context, Poll, ready},
};

use async_trait::async_trait;
use starport_text::text;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use super::{
    crypt::{CHUNK, Header, random},
    tree::{Vault, damaged},
};
use crate::{Error, ErrorKind, RemotePath, RemoteReader, RemoteWriter, Result, Staged};

/// Of a file, as the user and as the server knows it.
#[derive(Clone)]
pub struct Place {
    pub vault: Arc<Vault>,
    pub path: RemotePath,
    pub contents: RemotePath,
}

impl Place {
    fn check_open(&self) -> io::Result<()> {
        self.vault.check_open().map_err(io::Error::other)
    }

    /// Ours arrive in one piece. What the protocol makes of the others is up to it.
    fn explain(&self, error: io::Error, inner: impl FnOnce(io::Error) -> Error) -> Error {
        let error = match error.downcast::<Error>() {
            Ok(error) => error,
            Err(error) => inner(error),
        };
        self.vault.explain(&self.path, error)
    }
}

pub struct Reader {
    inner: Box<dyn RemoteReader>,
    place: Place,
    /// `None` until it has arrived.
    header: Option<Arc<Header>>,
    /// The header may be that of an earlier version of the file.
    is_remembered: bool,
    /// Of the chunk that arrives next.
    number: u64,
    /// How much of that is not wanted.
    skip: usize,
    buffer: Vec<u8>,
    filled: usize,
    /// What was decrypted, and is yet to be handed out.
    ready: std::ops::Range<usize>,
    is_over: bool,
}

impl Reader {
    /// `inner` has to start at the beginning.
    pub fn new(inner: Box<dyn RemoteReader>, place: Place) -> Self {
        let buffer = vec![0; place.vault.keys.cipher().sealed_len()];
        Self {
            inner,
            place,
            header: None,
            is_remembered: false,
            number: 0,
            skip: 0,
            buffer,
            filled: 0,
            ready: 0..0,
            is_over: false,
        }
    }

    /// `inner` has to start with the chunk that `offset` is in.
    pub fn further_on(
        inner: Box<dyn RemoteReader>,
        place: Place,
        header: Arc<Header>,
        offset: u64,
    ) -> Self {
        Self {
            header: Some(header),
            is_remembered: true,
            number: offset / CHUNK as u64,
            skip: (offset % CHUNK as u64) as usize,
            ..Self::new(inner, place)
        }
    }

    fn damaged(&self) -> io::Error {
        let error = damaged(&self.place.path);
        if !self.is_remembered {
            return io::Error::other(error);
        }
        // With the current header, it may well work.
        self.place.vault.forget_header(&self.place.contents);
        io::Error::other(Error { kind: ErrorKind::ConnectionLost, ..error })
    }

    /// Makes sense of what is in the buffer.
    fn open(&mut self) -> io::Result<()> {
        let sealed = &mut self.buffer[..std::mem::take(&mut self.filled)];
        let vault = &self.place.vault;
        let Some(header) = &self.header else {
            let Ok(header) = vault.keys.open_header(sealed) else { return Err(self.damaged()) };
            let header = Arc::new(header);
            vault.keep_header(&self.place.contents, &header);
            self.header = Some(header);
            return Ok(());
        };
        let Ok(chunk) = vault.keys.open(header, self.number, sealed) else {
            return Err(self.damaged());
        };
        let start = vault.keys.cipher().nonce_len();
        let end = start + chunk.len();
        self.ready = (start + std::mem::take(&mut self.skip)).min(end)..end;
        self.number += 1;
        Ok(())
    }
}

impl AsyncRead for Reader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            // Also for what was decrypted before.
            this.place.check_open()?;
            if !this.ready.is_empty() {
                let length = this.ready.len().min(out.remaining());
                out.put_slice(&this.buffer[this.ready.start..][..length]);
                this.ready.start += length;
                return Poll::Ready(Ok(()));
            }
            if this.is_over || out.remaining() == 0 {
                return Poll::Ready(Ok(()));
            }
            let wanted = match this.header {
                None => this.place.vault.keys.cipher().header_len(),
                Some(_) => this.buffer.len(),
            };
            let mut buffer = ReadBuf::new(&mut this.buffer[this.filled..wanted]);
            ready!(Pin::new(&mut *this.inner).poll_read(cx, &mut buffer))?;
            let read = buffer.filled().len();
            this.filled += read;
            this.is_over = read == 0;
            // An empty file without a header was never written to.
            if this.filled == wanted || (this.is_over && this.filled > 0) {
                this.open()?;
            }
        }
    }
}

#[async_trait]
impl RemoteReader for Reader {
    async fn finish(self: Box<Self>) -> Result<()> {
        let place = self.place;
        self.inner.finish().await.map_err(|error| place.vault.explain(&place.path, error))
    }

    async fn abandon(self: Box<Self>) -> bool {
        self.inner.abandon().await
    }

    fn explain(&self, error: io::Error) -> Error {
        self.place.explain(error, |error| self.inner.explain(error))
    }
}

/// The number, the nonce and the tag of a chunk.
type Sent = (u64, Vec<u8>, Vec<u8>);

/// What an upload needs to go on after the connection was lost.
pub struct Progress {
    pub header: Arc<Header>,
    /// The same, for the server.
    pub sealed_header: Vec<u8>,
    /// What the protocol keeps.
    pub inner: Mutex<Option<Staged>>,
    /// The nonce and the tag of each chunk that the server may have only a part of. The rest of such a
    /// chunk only fits if it is encrypted in the very same way again.
    sent: Mutex<VecDeque<Sent>>,
}

impl Progress {
    pub fn new(vault: &Vault) -> Arc<Self> {
        let (header, sealed_header) = vault.keys.new_header();
        Arc::new(Self::of(Arc::new(header), sealed_header))
    }

    pub fn of(header: Arc<Header>, sealed_header: Vec<u8>) -> Self {
        Self { header, sealed_header, inner: Mutex::default(), sent: Mutex::default() }
    }
}

pub struct Writer {
    inner: Box<dyn RemoteWriter>,
    place: Place,
    progress: Arc<Progress>,
    /// Whether the server may ask us to go on in the middle of a chunk.
    keeps_track: bool,
    /// Of the next chunk.
    number: u64,
    /// The next chunk, as far as there is anything of it.
    chunk: Vec<u8>,
    /// What is on its way to the server.
    sealed: Vec<u8>,
    sealed_sent: usize,
    /// How much of what comes next the server has already.
    skip: usize,
    /// Where the server is in the encrypted file.
    position: u64,
    /// How much at the end of that may not have arrived, if the protocol does not say.
    tail: u64,
    /// The size of the file and of the encrypted one, once everything is encrypted.
    end: Option<(u64, u64)>,
    confirmed: Arc<AtomicU64>,
    inner_confirmed: Option<Arc<AtomicU64>>,
    direct_sent: Option<Arc<AtomicU64>>,
    inner_direct_sent: Option<Arc<AtomicU64>>,
}

impl Writer {
    /// Starts at `offset`, which has to be where a chunk begins or the end of a file with `size` bytes. So
    /// does `inner`.
    pub fn new(
        inner: Box<dyn RemoteWriter>,
        place: Place,
        progress: Arc<Progress>,
        offset: u64,
        tail: u64,
    ) -> Self {
        let cipher = place.vault.keys.cipher();
        let position = if offset == 0 { 0 } else { cipher.sealed_size(offset) };
        let mut writer = Self {
            keeps_track: false,
            number: offset.div_ceil(CHUNK as u64),
            chunk: Vec::with_capacity(CHUNK),
            sealed: Vec::with_capacity(cipher.sealed_len()),
            sealed_sent: 0,
            skip: 0,
            position,
            tail,
            end: (!offset.is_multiple_of(CHUNK as u64)).then_some((offset, position)),
            confirmed: Arc::new(AtomicU64::new(offset)),
            inner_confirmed: inner.confirmed_counter(),
            direct_sent: None,
            inner_direct_sent: None,
            inner,
            place,
            progress,
        };
        if offset == 0 {
            writer.sealed.extend_from_slice(&writer.progress.sealed_header);
        }
        writer
    }

    /// For servers that take whole files. They say themselves where to go on.
    pub fn whole(inner: Box<dyn RemoteWriter>, place: Place, progress: Arc<Progress>) -> Self {
        let cipher = place.vault.keys.cipher();
        let counter = inner.confirmed_counter();
        let position = counter.as_ref().map_or(0, |counter| counter.load(Relaxed));
        let header_len = cipher.header_len() as u64;
        let number = position.saturating_sub(header_len) / cipher.sealed_len() as u64;
        // It is only done with the header if it has all of that.
        let has_header = position >= header_len;
        let start = if has_header { cipher.place(number) } else { 0 };
        let direct = inner.direct_sent_counter();
        let mut writer = Self {
            keeps_track: true,
            skip: (position - start) as usize,
            position,
            direct_sent: direct.as_ref().map(|_| Arc::default()),
            inner_direct_sent: direct,
            ..Self::new(inner, place, progress, number * CHUNK as u64, 0)
        };
        writer.sealed.clear();
        if !has_header {
            writer.sealed.extend_from_slice(&writer.progress.sealed_header);
            writer.skip_sent();
        }
        writer.count();
        writer
    }

    fn skip_sent(&mut self) {
        let skipped = self.skip.min(self.sealed.len());
        self.skip -= skipped;
        self.sealed_sent = skipped;
    }

    fn seal(&mut self) -> io::Result<()> {
        self.place.check_open()?;
        let keys = &self.place.vault.keys;
        let (nonce_len, tag_len) = (keys.cipher().nonce_len(), keys.cipher().tag_len());
        let mut sent = self.progress.sent.lock().unwrap();
        // Whatever the server has only a part of was encrypted before.
        let before = match self.skip {
            0 => None,
            _ => {
                Some(sent.iter().find(|(number, ..)| *number == self.number).cloned().ok_or_else(
                    || io::Error::other(Error::lost(text!("the upload cannot be continued"))),
                )?)
            }
        };
        let nonce =
            before.as_ref().map_or_else(|| random::<16>()[..nonce_len].into(), |b| b.1.clone());
        self.sealed.clear();
        keys.seal(&self.progress.header, self.number, &nonce, &self.chunk, &mut self.sealed);
        let tag = self.sealed[self.sealed.len() - tag_len..].to_vec();
        match before {
            Some((_, _, known)) if known != tag => {
                // Sending any of this would give away something about both versions.
                self.sealed.clear();
                return Err(io::Error::other(Error::new(
                    ErrorKind::LocalChanged,
                    text!("{path} changed while it was being uploaded", path = self.place.path),
                )));
            }
            Some(_) => {}
            None if self.keeps_track => {
                sent.retain(|(number, ..)| *number < self.number);
                sent.push_back((self.number, nonce, tag));
            }
            None => {}
        }
        drop(sent);
        self.chunk.clear();
        self.number += 1;
        self.skip_sent();
        Ok(())
    }

    /// Translates what the server has.
    fn count(&mut self) {
        let cipher = self.place.vault.keys.cipher();
        let position = match &self.inner_confirmed {
            Some(counter) => counter.load(Relaxed),
            None => self.position.saturating_sub(self.tail),
        };
        let whole = |position: u64| match self.end {
            Some((size, sealed)) if position >= sealed => size,
            _ => {
                let body = position.saturating_sub(cipher.header_len() as u64);
                body / cipher.sealed_len() as u64 * CHUNK as u64
            }
        };
        let confirmed = whole(position);
        self.confirmed.store(confirmed, Relaxed);
        if self.keeps_track {
            let mut sent = self.progress.sent.lock().unwrap();
            while sent.front().is_some_and(|(number, ..)| (number + 1) * CHUNK as u64 <= confirmed)
            {
                sent.pop_front();
            }
        }
        if let (Some(ours), Some(theirs)) = (&self.direct_sent, &self.inner_direct_sent) {
            ours.store(cipher.open_size(theirs.load(Relaxed)), Relaxed);
        }
    }

    fn poll_send(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.place.check_open()?;
        while self.sealed_sent < self.sealed.len() {
            let data = &self.sealed[self.sealed_sent..];
            let result = ready!(Pin::new(&mut *self.inner).poll_write(cx, data));
            if let Ok(written) = result {
                self.sealed_sent += written;
                self.position += written as u64;
            }
            self.count();
            if result? == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
        }
        Poll::Ready(Ok(()))
    }

    async fn complete(&mut self) -> io::Result<()> {
        std::future::poll_fn(|cx| self.poll_send(cx)).await?;
        if !self.chunk.is_empty() {
            let size = self.number * CHUNK as u64 + self.chunk.len() as u64;
            self.seal()?;
            self.end = Some((size, self.place.vault.keys.cipher().sealed_size(size)));
            std::future::poll_fn(|cx| self.poll_send(cx)).await?;
        }
        Ok(())
    }
}

impl AsyncWrite for Writer {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        ready!(this.poll_send(cx))?;
        let length = data.len().min(CHUNK - this.chunk.len());
        this.chunk.extend_from_slice(&data[..length]);
        if this.chunk.len() == CHUNK {
            this.seal()?;
            // Whatever does not fit in right now is sent the next time.
            if let Poll::Ready(result) = this.poll_send(cx) {
                result?;
            }
        }
        Poll::Ready(Ok(length))
    }

    /// The last chunk stays here until it is whole.
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        ready!(this.poll_send(cx))?;
        let result = Pin::new(&mut *this.inner).poll_flush(cx);
        this.count();
        result
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_flush(cx)
    }
}

#[async_trait]
impl RemoteWriter for Writer {
    async fn finish(mut self: Box<Self>) -> Result<()> {
        if let Err(error) = self.complete().await {
            return Err(self.explain(error));
        }
        let Self { inner, place, confirmed, inner_confirmed, end, number, .. } = *self;
        let cipher = place.vault.keys.cipher();
        let (size, sealed) = end.unwrap_or_else(|| (number * CHUNK as u64, cipher.place(number)));
        let mut finishing = inner.finish();
        let result = std::future::poll_fn(|cx| {
            let result = finishing.as_mut().poll(cx);
            // This may be cut short, and then it matters how far it got.
            if let Some(counter) = &inner_confirmed {
                let position = counter.load(Relaxed);
                let body = position.saturating_sub(cipher.header_len() as u64);
                let whole = body / cipher.sealed_len() as u64 * CHUNK as u64;
                confirmed.store(if position >= sealed { size } else { whole }, Relaxed);
            }
            result
        });
        result.await.map_err(|error| place.vault.explain(&place.path, error))
    }

    fn explain(&self, error: io::Error) -> Error {
        self.place.explain(error, |error| self.inner.explain(error))
    }

    fn confirmed_counter(&self) -> Option<Arc<AtomicU64>> {
        Some(self.confirmed.clone())
    }

    fn direct_sent_counter(&self) -> Option<Arc<AtomicU64>> {
        self.direct_sent.clone()
    }
}
