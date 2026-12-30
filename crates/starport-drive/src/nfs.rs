//! The part of NFS that a Mac needs to use a volume, see RFC 1813 and RFC 5531.
//!
//! Mount information can include the root handle. Keep the socket in a private directory so another
//! user on this Mac cannot connect even with that handle.

use std::{
    os::unix::fs::PermissionsExt,
    sync::Arc,
    time::{Duration, SystemTime},
};

use starport_client::detach;
use starport_core::Space;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::{OwnedSemaphorePermit, Semaphore, mpsc},
    time::Instant,
};

use crate::{
    nodes::{Kind, NodeId, ROOT},
    steps::{DEADLINE, PATIENCE},
    volume::{Answer, Attributes, Changes, Creation, Status, Volume},
    xdr::{Garbage, Read, Reader, Writer},
};

const PROGRAM: u32 = 100_003;
const VERSION: u32 = 3;
/// How much is read or written at once.
pub const CHUNK: u32 = 128 * 1024;
/// Anything longer than this is not from the system.
const LONGEST: usize = 1024 * 1024;
/// How many questions of one connection are looked at or have an answer on its way. The system asks fewer
/// at once. Anybody can connect and ask, so the rest is not even read until there is room.
const AT_ONCE: usize = 256;
/// If this changes, the system sends everything again that was not committed. But nothing gets lost here
/// for as long as we are the ones who answer.
const VERIFIER: u64 = 1;

pub struct Server {
    pub volume: Arc<Volume>,
    pub secret: [u8; 16],
}

impl Server {
    /// What the system needs to find the top folder.
    pub fn root(&self) -> Vec<u8> {
        self.handle(ROOT)
    }

    fn handle(&self, id: NodeId) -> Vec<u8> {
        [&self.secret[..], &id.to_be_bytes()].concat()
    }

    pub fn listen() -> std::io::Result<(tempfile::TempDir, UnixListener)> {
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let listener = UnixListener::bind(dir.path().join("nfs"))?;
        Ok((dir, listener))
    }

    pub async fn run(self: Arc<Self>, listener: UnixListener) {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let server = self.clone();
                    detach(async move {
                        tokio::select! {
                            () = server.volume.closing.cancelled() => {}
                            result = server.clone().serve(stream) => {
                                tracing::debug!(?result, "the system has hung up");
                            }
                        }
                    });
                }
                Err(error) => {
                    tracing::warn!(%error, "cannot accept a connection from the system");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    }

    async fn serve(self: Arc<Self>, stream: UnixStream) -> std::io::Result<()> {
        let (mut reader, mut writer) = stream.into_split();
        let (replies, mut outbox) = mpsc::unbounded_channel::<(Vec<u8>, OwnedSemaphorePermit)>();
        let room = Arc::new(Semaphore::new(AT_ONCE));
        detach(async move {
            // There is only room for another question once the answer is gone.
            while let Some((reply, _room)) = outbox.recv().await {
                let mark = (reply.len() as u32 | 1 << 31).to_be_bytes();
                let sent = async {
                    writer.write_all(&mark).await?;
                    writer.write_all(&reply).await
                };
                if sent.await.is_err() {
                    break;
                }
            }
        });
        loop {
            let taken = room.clone().acquire_owned().await.map_err(std::io::Error::other)?;
            let mut message = Vec::new();
            loop {
                let mark = reader.read_u32().await?;
                let (length, is_last) = ((mark & !(1 << 31)) as usize, mark >> 31 == 1);
                if message.len() + length > LONGEST {
                    return Err(std::io::ErrorKind::InvalidData.into());
                }
                let start = message.len();
                message.resize(start + length, 0);
                reader.read_exact(&mut message[start..]).await?;
                if is_last {
                    break;
                }
            }
            let (server, replies) = (self.clone(), replies.clone());
            detach(async move {
                let work = server.answer(&message);
                if let Ok(reply) = DEADLINE.scope(Instant::now() + PATIENCE, work).await {
                    let _ = replies.send((reply, taken));
                }
            });
        }
    }

    /// Fails if it is not even a question.
    async fn answer(&self, message: &[u8]) -> Read<Vec<u8>> {
        let mut call = Reader(message);
        let number = call.u32()?;
        if call.u32()? != 0 {
            return Err(Garbage);
        }
        let [_, program, version, procedure] = [call.u32()?, call.u32()?, call.u32()?, call.u32()?];
        let (flavor, credentials) = (call.u32()?, call.bytes()?);
        let (_, _) = (call.u32()?, call.bytes()?);

        let mut reply = Writer::default();
        reply.u32(number).u32(1);
        if procedure != 0 && !self.is_allowed(flavor, credentials) {
            // Denied, because of who it is.
            reply.u32(1).u32(1).u32(5);
            return Ok(reply.0);
        }
        reply.u32(0).u32(0).u32(0);
        if program != PROGRAM {
            reply.u32(1);
        } else if version != VERSION {
            reply.u32(2).u32(VERSION).u32(VERSION);
        } else if procedure > 21 {
            reply.u32(3);
        } else {
            let mut result = Writer::default();
            match self.call(procedure, call, &mut result).await {
                Ok(()) => reply.u32(0).raw(&result.0),
                Err(Garbage) => reply.u32(4),
            };
        }
        Ok(reply.0)
    }

    /// The system says on whose behalf it asks.
    fn is_allowed(&self, flavor: u32, credentials: &[u8]) -> bool {
        let mut credentials = Reader(credentials);
        let mut user = || {
            credentials.u32()?;
            credentials.bytes()?;
            credentials.u32()
        };
        flavor == 1 && user().is_ok_and(|user| user == 0 || user == self.volume.options.owner.0)
    }

    fn id(&self, call: &mut Reader) -> Read<Answer<NodeId>> {
        let handle = call.bytes()?;
        let id = handle.strip_prefix(&self.secret[..]).and_then(|id| id.try_into().ok());
        Ok(id.map(NodeId::from_be_bytes).ok_or(Status::Stale))
    }

    fn known(&self, id: Answer<NodeId>) -> Option<Attributes> {
        self.volume.known_attributes(id.ok()?).ok().flatten()
    }

    async fn call(&self, procedure: u32, mut call: Reader<'_>, reply: &mut Writer) -> Read<()> {
        let volume = &self.volume;
        if procedure == 0 {
            return Ok(());
        }
        let id = self.id(&mut call)?;
        match procedure {
            // GETATTR
            1 => {
                let result = with(id, |id| volume.attributes(id)).await;
                reply.u32(code(&result));
                if let Ok(attributes) = result {
                    self.attributes(reply, &attributes);
                }
            }
            // SETATTR
            2 => {
                let changes = changes(&mut call)?;
                let before = self.known(id);
                let result = with(id, |id| volume.change(id, changes)).await;
                reply.u32(code(&result));
                self.difference(reply, before, id);
            }
            // LOOKUP
            3 => {
                let name = call.bytes()?;
                let result = with(id, |id| volume.lookup(id, name)).await;
                // Without them, the system asks again right away.
                let result = match result {
                    Ok(found) => {
                        volume.attributes(found).await.map(|attributes| (found, attributes))
                    }
                    Err(status) => Err(status),
                };
                reply.u32(code(&result));
                if let Ok((found, attributes)) = result {
                    reply.bytes(&self.handle(found));
                    self.maybe(reply, Some(attributes));
                }
                self.maybe(reply, self.known(id));
            }
            // ACCESS
            4 => {
                let wanted = call.u32()?;
                let result = with(id, |id| volume.attributes(id)).await;
                reply.u32(code(&result));
                let may_run = result.as_ref().is_ok_and(|attributes| {
                    attributes.kind != Kind::File || attributes.mode & 0o111 != 0
                });
                self.maybe(reply, result.as_ref().ok().cloned());
                if result.is_ok() {
                    // Only the server knows, and it will say so.
                    reply.u32(if may_run { wanted } else { wanted & !0x20 });
                }
            }
            // READLINK
            5 => {
                let result = with(id, |id| volume.target(id)).await;
                reply.u32(code(&result));
                self.maybe(reply, self.known(id));
                if let Ok(target) = result {
                    reply.bytes(&target);
                }
            }
            // READ
            6 => {
                let (offset, count) = (call.u64()?, call.u32()?.min(CHUNK));
                let result = with(id, |id| volume.read(id, offset, count.into())).await;
                reply.u32(code(&result));
                self.maybe(reply, self.known(id));
                if let Ok((data, is_end)) = result {
                    reply.u32(data.len() as u32).flag(is_end).bytes(&data);
                }
            }
            // WRITE
            7 => {
                let (offset, _, stable) = (call.u64()?, call.u32()?, call.u32()?);
                let data = call.bytes()?;
                let before = self.known(id);
                let result = match id {
                    Ok(id) if offset.checked_add(data.len() as u64).is_some() => {
                        volume.write(id, offset, data, stable != 0).await
                    }
                    Ok(_) => Err(Status::TooLarge),
                    Err(status) => Err(status),
                };
                reply.u32(code(&result));
                self.difference(reply, before, id);
                if result.is_ok() {
                    reply.u32(data.len() as u32).u32(stable).u64(VERIFIER);
                }
            }
            // CREATE, MKDIR and SYMLINK
            8..=10 => {
                let name = call.bytes()?;
                let before = self.known(id);
                let result = match id {
                    Ok(id) => match procedure {
                        9 => volume.make_folder(id, name, changes(&mut call)?.mode).await,
                        10 => {
                            let _attributes = changes(&mut call)?;
                            volume.symlink(id, name, call.bytes()?).await
                        }
                        _ => {
                            let how = match call.u32()? {
                                0 => Creation::Any(changes(&mut call)?),
                                1 => Creation::New(changes(&mut call)?),
                                _ => Creation::Exclusive(call.array()?),
                            };
                            volume.create(id, name, how).await
                        }
                    },
                    Err(status) => Err(status),
                };
                reply.u32(code(&result));
                if let Ok(created) = result {
                    reply.flag(true).bytes(&self.handle(created));
                    self.maybe(reply, self.known(Ok(created)));
                }
                self.difference(reply, before, id);
            }
            // MKNOD
            11 => {
                reply.u32(code::<()>(&Err(Status::Unsupported)));
                self.difference(reply, None, id);
            }
            // REMOVE and RMDIR
            12 | 13 => {
                let name = call.bytes()?;
                let before = self.known(id);
                let result = with(id, |id| volume.remove(id, name, procedure == 13)).await;
                reply.u32(code(&result));
                self.difference(reply, before, id);
            }
            // RENAME
            14 => {
                let from = call.bytes()?;
                let (other, to) = (self.id(&mut call)?, call.bytes()?);
                let before = (self.known(id), self.known(other));
                let result = match (id, other) {
                    (Ok(id), Ok(other)) => volume.rename((id, from), (other, to)).await,
                    (Err(status), _) | (_, Err(status)) => Err(status),
                };
                reply.u32(code(&result));
                self.difference(reply, before.0, id);
                self.difference(reply, before.1, other);
            }
            // LINK
            15 => {
                let folder = self.id(&mut call)?;
                reply.u32(code::<()>(&Err(Status::Unsupported)));
                self.maybe(reply, self.known(id));
                self.difference(reply, None, folder);
            }
            // READDIR and READDIRPLUS
            16 | 17 => {
                let (after, _, first) = (call.u64()?, call.u64()?, call.u32()?);
                let limit = if procedure == 17 { call.u32()? } else { first };
                self.list(id, after, limit.min(CHUNK) as usize, procedure == 17, reply).await;
            }
            // FSSTAT
            18 => {
                reply.u32(code(&id));
                self.maybe(reply, self.known(id));
                if id.is_ok() {
                    let Space { total, available } = volume.space().await;
                    reply.u64(total).u64(available).u64(available);
                    reply.u64(1 << 32).u64(1 << 31).u64(1 << 31).u32(0);
                }
            }
            // FSINFO
            19 => {
                reply.u32(code(&id));
                self.maybe(reply, self.known(id));
                if id.is_ok() {
                    reply.u32(CHUNK).u32(CHUNK).u32(4096).u32(CHUNK).u32(CHUNK).u32(4096);
                    // Homogeneous, can set times, and possibly FSF3_SYMLINK.
                    let properties =
                        if volume.client.session().supports_symlinks() { 0x1a } else { 0x18 };
                    reply.u32(CHUNK).u64(i64::MAX as u64).u32(1).u32(0).u32(properties);
                }
            }
            // PATHCONF
            20 => {
                reply.u32(code(&id));
                self.maybe(reply, self.known(id));
                if id.is_ok() {
                    reply.u32(1).u32(255).flag(true).flag(true).flag(false).flag(true);
                }
            }
            // COMMIT
            _ => {
                let before = self.known(id);
                let result = with(id, |id| volume.commit(id)).await;
                reply.u32(code(&result));
                self.difference(reply, before, id);
                if result.is_ok() {
                    reply.u64(VERIFIER);
                }
            }
        }
        Ok(())
    }

    async fn list(
        &self,
        id: Answer<NodeId>,
        after: u64,
        limit: usize,
        with_attributes: bool,
        reply: &mut Writer,
    ) {
        let beginning = reply.0.len();
        // Its own number and that of the one above come first, and count as 1 and 2.
        let first = if after <= 2 { 0 } else { after };
        let result = with(id, |id| self.volume.entries(id, first)).await;
        reply.u32(code(&result));
        self.maybe(reply, self.known(id));
        let (Ok(folder), Ok(entries)) = (id, result) else { return };
        reply.u64(0);
        let above = crate::lock(&self.volume.state).nodes.parent(folder).unwrap_or(folder);
        let own = [(folder, &b"."[..], 1), (above, &b".."[..], 2)];
        let own = own.into_iter().filter(|(_, _, place)| *place > after);
        let own = own.map(|(id, name, place)| (id, name, place, self.known(Ok(id))));
        let rest = entries.iter();
        let rest =
            rest.map(|entry| (entry.id, &entry.name[..], entry.id, entry.attributes.clone()));
        let mut is_empty = true;
        for (id, name, place, attributes) in own.chain(rest) {
            let start = reply.0.len();
            reply.flag(true).u64(id).bytes(name).u64(place);
            if with_attributes {
                self.maybe(reply, attributes);
                reply.flag(true).bytes(&self.handle(id));
            }
            // Leaves room for the end.
            if reply.0.len() + 8 > limit {
                if is_empty {
                    // Otherwise, the system would ask for the same thing over and over.
                    reply.0.truncate(beginning);
                    reply.u32(code::<()>(&Err(Status::TooSmall)));
                    self.maybe(reply, self.known(Ok(folder)));
                    return;
                }
                reply.0.truncate(start);
                reply.flag(false).flag(false);
                return;
            }
            is_empty = false;
        }
        reply.flag(false).flag(true);
    }

    fn attributes(&self, reply: &mut Writer, attributes: &Attributes) {
        let (kind, links) = match attributes.kind {
            Kind::File => (1, 1),
            Kind::Folder => (2, 2),
            Kind::Link => (5, 1),
        };
        let (user, group) = self.volume.options.owner;
        reply.u32(kind).u32(attributes.mode).u32(links).u32(user).u32(group);
        reply.u64(attributes.size).u64(attributes.size.next_multiple_of(4096));
        reply.u32(0).u32(0).u64(1).u64(attributes.id);
        for _ in 0..3 {
            time(reply, attributes);
        }
    }

    fn maybe(&self, reply: &mut Writer, attributes: Option<Attributes>) {
        reply.flag(attributes.is_some());
        if let Some(attributes) = attributes {
            self.attributes(reply, &attributes);
        }
    }

    /// From this, the system can tell whether somebody else was here in the meantime.
    fn difference(&self, reply: &mut Writer, before: Option<Attributes>, id: Answer<NodeId>) {
        reply.flag(before.is_some());
        if let Some(before) = before {
            reply.u64(before.size);
            time(reply, &before);
            time(reply, &before);
        }
        self.maybe(reply, self.known(id));
    }
}

/// Does something with a file, unless the system came with a handle that is not one of ours.
async fn with<T, W: Future<Output = Answer<T>>>(
    id: Answer<NodeId>,
    work: impl FnOnce(NodeId) -> W,
) -> Answer<T> {
    work(id?).await
}

fn time(reply: &mut Writer, attributes: &Attributes) {
    let (seconds, fraction) = attributes.time();
    reply.u32(seconds.try_into().unwrap_or(u32::MAX)).u32(fraction);
}

fn changes(call: &mut Reader) -> Read<Changes> {
    let mode = call.option(Reader::u32)?;
    // Everything belongs to whoever uses the drive.
    call.option(Reader::u32)?;
    call.option(Reader::u32)?;
    let size = call.option(Reader::u64)?;
    let mut time = || {
        Ok(match call.u32()? {
            0 => None,
            1 => Some(SystemTime::now()),
            _ => {
                let (seconds, nanos) = (call.u32()?, call.u32()?.min(999_999_999));
                SystemTime::UNIX_EPOCH.checked_add(Duration::new(seconds.into(), nanos))
            }
        })
    };
    let (_accessed, modified) = (time()?, time()?);
    Ok(Changes { mode, size, modified })
}

fn code<T>(result: &Answer<T>) -> u32 {
    let Err(status) = result else { return 0 };
    match status {
        Status::NotFound => 2,
        Status::Io => 5,
        Status::Refused => 13,
        Status::Exists => 17,
        Status::Elsewhere => 18,
        Status::NotAFolder => 20,
        Status::IsAFolder => 21,
        Status::Invalid => 22,
        Status::TooLarge => 27,
        Status::Full => 28,
        Status::NotEmpty => 66,
        Status::Stale => 70,
        Status::Unsupported => 10_004,
        Status::TooSmall => 10_005,
        Status::Later => 10_008,
    }
}
