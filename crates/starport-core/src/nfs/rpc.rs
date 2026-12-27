//! Remote procedure calls over TCP. Any number can be under way on one connection, which is what
//! makes NFS fast over anything but the shortest cable.

use std::{
    collections::HashMap,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::Duration,
};

use bytes::Buf;
use nfs3_types::{
    mount, nfs3 as nfs,
    nfs3::{NFS_PROGRAM, Nfs3Result, nfsstat3},
    rpc::{
        RPC_VERSION_2, RecordBuf, accept_stat_data, auth_stat, call_body, msg_body, opaque_auth,
        rejected_reply, reply_body, rpc_msg,
    },
    xdr_codec::{Decoder, Encoded, Encoder, Pack, Unpack, Void},
};
use starport_text::text;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, BufReader},
    net::{
        TcpSocket, TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::{mpsc, oneshot},
    task::AbortHandle,
    time::Instant,
};

use super::Identity;
use crate::{Error, ErrorKind, Result};

/// How long a connection may be silent while we wait for an answer. Not how long the answer may
/// take, as there may be megabytes ahead of it on a slow link.
pub(super) const SILENCE: Duration = Duration::from_secs(20);
/// What was written has to reach the disk first, which may be asleep.
pub(super) const SLOW_SILENCE: Duration = Duration::from_secs(120);
/// For a single answer that never comes while others do.
const LONGEST: Duration = Duration::from_secs(300);
/// Far more than we ever ask for.
const LARGEST_REPLY: usize = 8 * 1024 * 1024;
/// What to wait when the server says that it is busy, for example getting a file from a tape.
pub(super) const BUSY: [Duration; 4] = [
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];

/// Many servers only trust clients that call from one of these ports, which used to mean that an
/// administrator was behind it. The kernels of others use the same range.
const RESERVED_PORTS: std::ops::RangeInclusive<u16> = 665..=1023;

pub(super) struct Channel {
    outbox: mpsc::UnboundedSender<Encoded>,
    shared: Arc<Shared>,
    credential: opaque_auth<'static>,
    uid: u32,
    /// Whether it comes from one of the [`RESERVED_PORTS`].
    pub is_reserved: bool,
    tasks: [AbortHandle; 2],
}

struct Shared {
    state: Mutex<State>,
}

struct State {
    next: u32,
    waiting: HashMap<u32, oneshot::Sender<(Decoder, Instant)>>,
    /// When data last moved, in either direction.
    active: Instant,
    /// Why there will be no more answers.
    ended: Option<String>,
}

impl Shared {
    fn touch(&self) {
        self.state.lock().unwrap().active = Instant::now();
    }

    fn end(&self, reason: String) {
        let mut state = self.state.lock().unwrap();
        state.ended.get_or_insert(reason);
        state.waiting.clear();
    }

    fn ended(&self) -> Error {
        let state = self.state.lock().unwrap();
        let reason = state.ended.clone().unwrap_or_else(|| text!("the connection was closed"));
        Error::lost(text!("the connection was lost ({reason})"))
    }
}

impl Drop for Channel {
    fn drop(&mut self) {
        self.tasks.iter().for_each(AbortHandle::abort);
    }
}

/// Forgets the question if nobody waits for the answer any more.
struct Waiting<'a> {
    shared: &'a Shared,
    id: u32,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.shared.state.lock().unwrap().waiting.remove(&self.id);
    }
}

impl Channel {
    pub async fn open(address: SocketAddr, identity: &Identity) -> io::Result<Self> {
        let (stream, is_reserved) = dial(address).await?;
        let _ = stream.set_nodelay(true);
        let credential = identity.credential().map_err(io::Error::other)?;
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                next: rand::random(),
                waiting: HashMap::new(),
                active: Instant::now(),
                ended: None,
            }),
        });
        let (reader, writer) = stream.into_split();
        let (outbox, letters) = mpsc::unbounded_channel();
        let receiving = shared.clone();
        let sending = shared.clone();
        let tasks = [
            tokio::spawn(async move {
                if let Err(error) = receive(reader, &receiving).await {
                    receiving.end(error.to_string());
                }
            })
            .abort_handle(),
            tokio::spawn(async move {
                if let Err(error) = send(writer, letters, &sending).await {
                    sending.end(error.to_string());
                }
            })
            .abort_handle(),
        ];
        Ok(Self { outbox, shared, credential, uid: identity.uid, is_reserved, tasks })
    }

    pub fn is_open(&self) -> bool {
        self.shared.state.lock().unwrap().ended.is_none()
    }

    pub fn uid(&self) -> u32 {
        self.uid
    }

    /// Also returns how long the answer took to arrive.
    pub async fn call<A: Pack, R: Unpack>(
        &self,
        (program, version, procedure): (u32, u32, u32),
        arguments: &A,
        silence: Duration,
    ) -> Result<(R, Duration)> {
        let asked = Instant::now();
        let (sender, mut answer) = oneshot::channel();
        let id = {
            let mut state = self.shared.state.lock().unwrap();
            if state.ended.is_some() {
                drop(state);
                return Err(self.shared.ended());
            }
            if state.waiting.is_empty() {
                // It was silent because there was nothing to say.
                state.active = asked;
            }
            state.next = state.next.wrapping_add(1);
            let id = state.next;
            state.waiting.insert(id, sender);
            id
        };
        let _waiting = Waiting { shared: &self.shared, id };
        let call = rpc_msg {
            xid: id,
            body: msg_body::CALL(call_body {
                rpcvers: RPC_VERSION_2,
                prog: program,
                vers: version,
                proc: procedure,
                cred: self.credential.borrow(),
                verf: opaque_auth::default(),
            }),
        };
        let encode = || {
            let mut record = Encoder::new(call.packed_size() + arguments.packed_size());
            call.pack(&mut record)?;
            arguments.pack(&mut record)?;
            record.finish_record()
        };
        let record = encode().map_err(|e| Error::new(ErrorKind::InvalidInput, e.to_string()))?;
        if self.outbox.send(record).is_err() {
            return Err(self.shared.ended());
        }
        let (reply, arrived) = loop {
            let active = self.shared.state.lock().unwrap().active;
            let limit = (active + silence).min(asked + LONGEST);
            match tokio::time::timeout_at(limit, &mut answer).await {
                Ok(Ok(answer)) => break answer,
                Ok(Err(_)) => return Err(self.shared.ended()),
                Err(_) => {}
            }
            let active = self.shared.state.lock().unwrap().active;
            if active + silence <= Instant::now() || asked + LONGEST <= Instant::now() {
                self.shared.end(text!("it stopped responding"));
                return Err(Error::new(
                    ErrorKind::TimedOut,
                    text!("the server stopped responding"),
                ));
            }
        };
        Ok((read_reply(reply)?, arrived.saturating_duration_since(asked)))
    }

    /// Whether the server has this program at all.
    pub async fn check(&self, program: u32, version: u32) -> Result<()> {
        self.call::<_, Void>((program, version, 0), &Void, SILENCE).await.map(drop)
    }

    /// Asks the service that knows what shares there are.
    pub async fn ask_mount<A: Pack, R: Unpack>(
        &self,
        procedure: mount::MOUNT_PROGRAM,
        arguments: &A,
    ) -> Result<R> {
        let program = (mount::PROGRAM, mount::VERSION, procedure as u32);
        Ok(self.call(program, arguments, SILENCE).await?.0)
    }

    pub async fn ask<Q: Question>(&self, question: &Q) -> Answer<Q::Answer> {
        self.ask_timed(question).await.map(|(answer, _)| answer)
    }

    /// Also returns how long the answer took to arrive.
    pub async fn ask_timed<Q: Question>(&self, question: &Q) -> Answer<(Q::Answer, Duration)> {
        let program = (nfs::PROGRAM, nfs::VERSION, Q::PROCEDURE as u32);
        let silence = match Q::PROCEDURE {
            NFS_PROGRAM::NFSPROC3_COMMIT | NFS_PROGRAM::NFSPROC3_WRITE => SLOW_SILENCE,
            _ => SILENCE,
        };
        let mut pauses = BUSY.into_iter();
        loop {
            let (answer, took) = self
                .call::<Q, Nfs3Result<Q::Answer, Q::Refusal>>(program, question, silence)
                .await
                .map_err(Refusal::Failed)?;
            match answer {
                Nfs3Result::Ok(answer) => return Ok((answer, took)),
                // Nothing was done yet, so this may be repeated whatever it was.
                Nfs3Result::Err((nfsstat3::NFS3ERR_JUKEBOX, _))
                    if let Some(pause) = pauses.next() =>
                {
                    tokio::time::sleep(pause).await;
                }
                Nfs3Result::Err((status, _)) => return Err(Refusal::Status(status)),
            }
        }
    }
}

pub(super) type Answer<T> = Result<T, Refusal>;

#[derive(Debug)]
pub(super) enum Refusal {
    /// The server's reason.
    Status(nfsstat3),
    /// There was no proper answer.
    Failed(Error),
}

pub(super) trait Question: Pack {
    const PROCEDURE: NFS_PROGRAM;
    type Answer: Unpack;
    type Refusal: Unpack;
}

macro_rules! questions {
    ($($question:ty: $procedure:ident, $answer:ty, $refusal:ty;)+) => {$(
        impl Question for $question {
            const PROCEDURE: NFS_PROGRAM = NFS_PROGRAM::$procedure;
            type Answer = $answer;
            type Refusal = $refusal;
        }
    )+};
}

questions! {
    nfs::GETATTR3args: NFSPROC3_GETATTR, nfs::GETATTR3resok, Void;
    nfs::SETATTR3args: NFSPROC3_SETATTR, nfs::SETATTR3resok, nfs::SETATTR3resfail;
    nfs::LOOKUP3args<'_>: NFSPROC3_LOOKUP, nfs::LOOKUP3resok, nfs::LOOKUP3resfail;
    nfs::READLINK3args: NFSPROC3_READLINK, nfs::READLINK3resok<'static>, nfs::READLINK3resfail;
    nfs::READ3args: NFSPROC3_READ, nfs::READ3resok<'static>, nfs::READ3resfail;
    nfs::WRITE3args<'_>: NFSPROC3_WRITE, nfs::WRITE3resok, nfs::WRITE3resfail;
    nfs::CREATE3args<'_>: NFSPROC3_CREATE, nfs::CREATE3resok, nfs::CREATE3resfail;
    nfs::MKDIR3args<'_>: NFSPROC3_MKDIR, nfs::MKDIR3resok, nfs::MKDIR3resfail;
    nfs::SYMLINK3args<'_>: NFSPROC3_SYMLINK, nfs::SYMLINK3resok, nfs::SYMLINK3resfail;
    nfs::REMOVE3args<'_>: NFSPROC3_REMOVE, nfs::REMOVE3resok, nfs::REMOVE3resfail;
    nfs::RMDIR3args<'_>: NFSPROC3_RMDIR, nfs::RMDIR3resok, nfs::RMDIR3resfail;
    nfs::RENAME3args<'_, '_>: NFSPROC3_RENAME, nfs::RENAME3resok, nfs::RENAME3resfail;
    nfs::LINK3args<'_>: NFSPROC3_LINK, nfs::LINK3resok, nfs::LINK3resfail;
    nfs::READDIR3args: NFSPROC3_READDIR, nfs::READDIR3resok<'static>, nfs::READDIR3resfail;
    nfs::READDIRPLUS3args:
        NFSPROC3_READDIRPLUS, nfs::READDIRPLUS3resok<'static>, nfs::READDIRPLUS3resfail;
    nfs::FSSTAT3args: NFSPROC3_FSSTAT, nfs::FSSTAT3resok, nfs::FSSTAT3resfail;
    nfs::FSINFO3args: NFSPROC3_FSINFO, nfs::FSINFO3resok, nfs::FSINFO3resfail;
    nfs::COMMIT3args: NFSPROC3_COMMIT, nfs::COMMIT3resok, nfs::COMMIT3resfail;
}

fn read_reply<R: Unpack>(mut reply: Decoder) -> Result<R> {
    let unreadable = |e: nfs3_types::xdr_codec::Error| {
        Error::new(
            ErrorKind::Server,
            text!("the server's answer makes no sense ({error})", error = e),
        )
    };
    let unsupported = |what: String| Err(Error::new(ErrorKind::Unsupported, what));
    match msg_body::unpack(&mut reply).map_err(unreadable)? {
        msg_body::REPLY(reply_body::MSG_ACCEPTED(accepted)) => match accepted.reply_data {
            accept_stat_data::SUCCESS => R::unpack(&mut reply).map_err(unreadable),
            accept_stat_data::PROG_MISMATCH { low, high } => unsupported(text!(
                "the server speaks another version of this protocol ({low} to {high})"
            )),
            accept_stat_data::PROG_UNAVAIL | accept_stat_data::PROC_UNAVAIL => {
                unsupported(text!("the server does not support this"))
            }
            accept_stat_data::GARBAGE_ARGS | accept_stat_data::SYSTEM_ERR => Err(Error::new(
                ErrorKind::Server,
                text!("the server couldn't process the request"),
            )),
        },
        msg_body::REPLY(reply_body::MSG_DENIED(rejected_reply::AUTH_ERROR(
            auth_stat::AUTH_TOOWEAK,
        ))) => Err(Error::new(
            ErrorKind::PermissionDenied,
            text!("the server needs a Kerberos login, which Starport does not yet support"),
        )),
        msg_body::REPLY(reply_body::MSG_DENIED(reason)) => Err(Error::new(
            ErrorKind::PermissionDenied,
            text!(
                "the server does not accept this kind of login ({reason})",
                reason = format!("{reason:?}")
            ),
        )),
        msg_body::CALL(_) => {
            Err(Error::new(ErrorKind::Server, text!("the server asked instead of answering")))
        }
    }
}

async fn receive(reader: OwnedReadHalf, shared: &Shared) -> io::Result<()> {
    let mut reader = BufReader::with_capacity(64 * 1024, reader);
    loop {
        let mut record = RecordBuf::new(LARGEST_REPLY);
        while !record.is_complete() {
            let mut marker = [0; 4];
            reader.read_exact(&mut marker).await.map_err(|error| match error.kind() {
                io::ErrorKind::UnexpectedEof => io::Error::other(text!("the server closed it")),
                _ => error,
            })?;
            record.start_fragment(marker)?;
            while let Some(mut space) = record.buf_mut() {
                if reader.read_buf(&mut space).await? == 0 {
                    return Err(io::Error::other(text!("the server closed it")));
                }
                shared.touch();
            }
        }
        let mut reply = record.into_decoder();
        let id = u32::unpack(&mut reply).map_err(io::Error::other)?;
        let waiting = shared.state.lock().unwrap().waiting.remove(&id);
        // Nobody may be waiting any more, which is fine.
        if let Some(waiting) = waiting {
            let _ = waiting.send((reply, Instant::now()));
        }
    }
}

async fn send(
    mut writer: OwnedWriteHalf,
    mut letters: mpsc::UnboundedReceiver<Encoded>,
    shared: &Shared,
) -> io::Result<()> {
    while let Some(mut record) = letters.recv().await {
        while record.has_remaining() {
            writer.write_buf(&mut record).await?;
            shared.touch();
        }
    }
    Ok(())
}

/// Connects, from a reserved port if the system lets us have one. Returns whether it did.
async fn dial(address: SocketAddr) -> io::Result<(TcpStream, bool)> {
    for _ in 0..16 {
        let (socket, any) = match address {
            SocketAddr::V4(_) => (TcpSocket::new_v4()?, IpAddr::from(Ipv4Addr::UNSPECIFIED)),
            SocketAddr::V6(_) => (TcpSocket::new_v6()?, IpAddr::from(Ipv6Addr::UNSPECIFIED)),
        };
        let port = rand::random_range(RESERVED_PORTS);
        match socket.bind((any, port).into()) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AddrInUse => continue,
            // Only for administrators, on this system.
            Err(_) => break,
        }
        match socket.connect(address).await {
            Ok(stream) => return Ok((stream, true)),
            // The server may remember the port from a connection that has just ended.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::AddrInUse | io::ErrorKind::AddrNotAvailable
                ) => {}
            Err(error) => return Err(error),
        }
    }
    Ok((TcpStream::connect(address).await?, false))
}
