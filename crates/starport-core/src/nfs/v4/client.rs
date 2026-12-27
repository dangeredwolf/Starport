//! What a server of version 4 knows about us, and for how long.
//!
//! It keeps track of who has which files open. For that we introduce ourselves, once for all connections,
//! and have to be heard of every now and then or it forgets us. It also does when it is restarted.

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed},
    },
    time::Duration,
};

use bytes::Bytes;
use starport_text::text;
use tokio::{
    sync::{Notify, oneshot},
    time::Instant,
};

use super::{
    super::{
        Identity,
        rpc::{BUSY, Channel, SILENCE, SLOW_SILENCE},
        shares::connect_to,
    },
    files::Node,
    slots::{MOST_SLOTS, Seat, Slots},
    wire::{
        self, Access, Claim, Done, Handle, How, Limits, Op, Reply, Request, Sequence, SessionId,
        StateId, Status, Which,
    },
};
use crate::{Error, ErrorKind, RemotePath, Result};

/// If the server does not say how long it remembers us.
const USUAL_LIFETIME: Duration = Duration::from_secs(60);
/// After it was restarted, a server waits for those who had files open before it lets anybody open others.
/// That takes a minute or two, which is longer than anybody here waits for a single answer. Whoever gets
/// an error after this long tries again, or tells the user.
const GRACE: Duration = Duration::from_secs(20);
const GRACE_PAUSE: Duration = Duration::from_secs(1);
/// How long to rely on a folder still being the same one, as with version 3.
const FRESH: Duration = Duration::from_secs(3);
const MOST_FOLDERS: usize = 20_000;
/// How long to keep a file open for whoever continues to write it.
const KEPT: Duration = Duration::from_secs(60);
const FAREWELL: Duration = Duration::from_secs(5);
/// Large enough for everything that we ask for.
const LARGEST_MESSAGE: u32 = 1024 * 1024 + 4096;
/// What requests and answers have in them besides data, at most.
const OVERHEAD: u32 = 4096;
const MOST_OPERATIONS: u32 = 16;

#[derive(Debug)]
pub enum Refusal {
    /// The server's reason, and what it did before that.
    Status(Status, Vec<Done>),
    /// It no longer knows us, and did nothing.
    Forgotten(Status),
    /// There was no proper answer.
    Failed(Error),
}

pub type Answer<T> = Result<T, Refusal>;

/// What the server has for us between when we introduce ourselves and when it forgets us.
pub struct Term {
    id: u64,
    lifetime: Duration,
    session: Option<Session>,
    /// Those that no file is open for. Each keeps count of what it opened and closed.
    owners: Mutex<Vec<Owner>>,
    next: AtomicU64,
    open: Mutex<HashMap<u64, Held>>,
}

/// Only in version 4.1.
struct Session {
    id: SessionId,
    limits: Limits,
    slots: Slots,
}

/// Who opens a file, as far as the server is concerned. If one opened the same file twice, that would be
/// one thing to close, so each has only one at a time.
struct Owner {
    name: u64,
    sequence: u32,
}

/// A file that the server has open for us.
struct Held {
    file: Handle,
    state: StateId,
    owner: Owner,
    access: Access,
    /// Since when nobody uses it, if the server couldn't be told.
    lost: Option<Instant>,
    /// Whether that is on purpose, for whoever goes on with it.
    is_kept: bool,
}

/// Whoever waits for something has the other end of this.
type Interest = oneshot::Sender<()>;

fn check_interest(interest: Option<&Interest>) -> Answer<()> {
    match interest.is_some_and(oneshot::Sender::is_closed) {
        true => Err(Refusal::Failed(Error::lost("nobody waits for this any more"))),
        false => Ok(()),
    }
}

impl Term {
    /// Asks once, and also returns how long the answer took to arrive.
    async fn call(
        &self,
        channel: &Channel,
        ops: &[Op<'_>],
        is_urgent: bool,
    ) -> Answer<(Vec<Done>, Duration)> {
        self.call_for(None, channel, ops, is_urgent).await
    }

    /// Does not send `ops` once the `interest` in them is gone, however long it took to get that far.
    async fn call_for(
        &self,
        interest: Option<&Interest>,
        channel: &Channel,
        ops: &[Op<'_>],
        is_urgent: bool,
    ) -> Answer<(Vec<Done>, Duration)> {
        let Some(session) = &self.session else {
            check_interest(interest)?;
            return call(channel, 0, ops).await;
        };
        let mut pauses = BUSY.into_iter();
        let mut is_bound = true;
        loop {
            let mut seat = session.slots.take(is_urgent).await;
            check_interest(interest)?;
            // Nothing but the number, to get past whatever became of the last one.
            let is_doubtful = seat.is_doubtful;
            let answer =
                session.call(channel, &mut seat, if is_doubtful { &[] } else { ops }).await;
            let status = match answer {
                Err(Refusal::Forgotten(status)) => status,
                Ok(_) | Err(Refusal::Status(..)) if is_doubtful => continue,
                answer => return answer,
            };
            match status {
                // It had seen it.
                Status::RETRY_UNCACHED_REP | Status::SEQ_FALSE_RETRY if is_doubtful => seat.count(),
                Status::BADSLOT | Status::BAD_HIGH_SLOT if seat.slot > 0 => {
                    seat.spare();
                    session.slots.limit(seat.slot);
                }
                Status::DELAY if let Some(pause) = pauses.next() => {
                    // A doubtful one stays that way.
                    if !is_doubtful {
                        seat.spare();
                    }
                    drop(seat);
                    tokio::time::sleep(pause).await;
                }
                Status::CONN_NOT_BOUND_TO_SESSION if is_bound => {
                    is_bound = false;
                    seat.spare();
                    call(channel, 1, &[Op::BindConnection(session.id)]).await?;
                }
                Status::DELAY => return Err(Refusal::Status(status, vec![])),
                status => return Err(Refusal::Forgotten(status)),
            }
        }
    }

    /// Whether the server still knows us. That also keeps it from forgetting us.
    async fn renew(&self, channel: &Channel) -> Answer<()> {
        let renew = [Op::Renew(self.id)];
        let ops = if self.session.is_some() { &[] } else { &renew[..] };
        match self.call(channel, ops, true).await {
            // About things that we do not have.
            Ok(_) | Err(Refusal::Status(Status::CB_PATH_DOWN | Status::LEASE_MOVED, _)) => Ok(()),
            Err(Refusal::Status(status, _)) => Err(Refusal::Forgotten(status)),
            Err(error) => Err(error),
        }
    }

    fn owner(&self) -> Owner {
        let known = self.owners.lock().unwrap().pop();
        known.unwrap_or_else(|| Owner { name: self.next.fetch_add(1, Relaxed), sequence: 0 })
    }

    /// Whether the server has counted what it refused with `status`, so that the owner can go on.
    fn counts(status: Status) -> bool {
        !matches!(
            status,
            Status::STALE_CLIENTID
                | Status::STALE_STATEID
                | Status::BAD_STATEID
                | Status::BAD_SEQID
                | Status::BADXDR
                | Status::RESOURCE
                | Status::NOFILEHANDLE
                | Status::MOVED
        )
    }

    /// Opens a file in the folder that `at` is, or `at` itself, and confirms it if necessary.
    async fn open(
        &self,
        interest: Option<&Interest>,
        channel: &Channel,
        at: Handle,
        (how, claim): (How, Claim<'_>),
        access: Access,
        is_urgent: bool,
    ) -> Answer<(u64, StateId, Handle, Box<wire::Attributes>)> {
        let mut owner = self.owner();
        let ops = [
            Op::Use(at),
            Op::Open {
                sequence: owner.sequence,
                access,
                declines_delegation: self.session.is_some(),
                client: self.id,
                owner: owner.name,
                how,
                claim,
            },
            Op::Handle,
            Op::Attributes(Which::FILE),
        ];
        let (done, refused) = match self.call_for(interest, channel, &ops, is_urgent).await {
            Ok((done, _)) => (done, None),
            Err(Refusal::Status(status, done)) if done.len() < 2 => {
                let is_counted = done.len() == 1 && Self::counts(status);
                owner.sequence = owner.sequence.wrapping_add(is_counted.into());
                if done.is_empty() || is_counted {
                    self.owners.lock().unwrap().push(owner);
                }
                return Err(Refusal::Status(status, done));
            }
            // It is open, so it has to be closed again.
            Err(Refusal::Status(status, done)) => (done, Some(status)),
            Err(error) => return Err(error),
        };
        owner.sequence = owner.sequence.wrapping_add(1);
        let mut done = done.into_iter().skip(1);
        let (
            Some(Done::Opened { mut state, needs_confirmation, delegation }),
            Some(Done::Handle(file)),
        ) = (done.next(), done.next())
        else {
            return Err(Refusal::Failed(nonsense()));
        };
        if needs_confirmation {
            let ops = [Op::Use(file.clone()), Op::ConfirmOpen { state, sequence: owner.sequence }];
            let (done, _) = self.call(channel, &ops, is_urgent).await?;
            let Some(Done::State(confirmed)) = done.into_iter().nth(1) else {
                return Err(Refusal::Failed(nonsense()));
            };
            state = confirmed;
            owner.sequence = owner.sequence.wrapping_add(1);
        }
        if let Some(delegation) = delegation {
            let ops = [Op::Use(file.clone()), Op::ReturnDelegation(delegation)];
            let _ = self.call(channel, &ops, is_urgent).await;
        }
        let key = self.next.fetch_add(1, Relaxed);
        let held = Held { file: file.clone(), state, owner, access, lost: None, is_kept: false };
        let attributes = match (refused, done.next()) {
            (None, Some(Done::Attributes(attributes))) => attributes,
            (status, _) => {
                self.close(channel, key, held).await;
                let status = status.map(|status| Refusal::Status(status, vec![]));
                return Err(status.unwrap_or_else(|| Refusal::Failed(nonsense())));
            }
        };
        self.open.lock().unwrap().insert(key, held);
        Ok((key, state, file, attributes))
    }

    async fn close(&self, channel: &Channel, key: u64, mut held: Held) {
        let mut pauses = BUSY.into_iter();
        loop {
            let ops = [
                Op::Use(held.file.clone()),
                Op::Close { sequence: held.owner.sequence, state: held.state },
            ];
            let status = match self.call(channel, &ops, false).await {
                Ok(_) => Status::OK,
                Err(Refusal::Status(status, done)) if done.len() == 1 => status,
                Err(Refusal::Failed(error)) if error.is_transient() => {
                    // Whoever connects next tries again.
                    held.lost.get_or_insert_with(Instant::now);
                    self.open.lock().unwrap().insert(key, held);
                    return;
                }
                Err(refusal) => {
                    tracing::debug!(?refusal, "couldn't close a file");
                    return;
                }
            };
            if Self::counts(status) {
                held.owner.sequence = held.owner.sequence.wrapping_add(1);
            }
            match status {
                Status::OK => return self.owners.lock().unwrap().push(held.owner),
                Status::DELAY if let Some(pause) = pauses.next() => {
                    tokio::time::sleep(pause).await;
                }
                status => {
                    tracing::debug!(%status, "couldn't close a file");
                    return;
                }
            }
        }
    }

    /// Closes what nobody uses any more. At the end, that is also what was kept.
    async fn sweep(&self, channel: &Channel, is_end: bool) {
        loop {
            let next = {
                let mut open = self.open.lock().unwrap();
                let is_old = |held: &Held| {
                    held.lost
                        .is_some_and(|since| is_end || !held.is_kept || since.elapsed() >= KEPT)
                };
                let key = open.iter().find(|(_, held)| is_old(held)).map(|(key, _)| *key);
                key.and_then(|key| Some((key, open.remove(&key)?)))
            };
            let Some((key, held)) = next else { return };
            self.close(channel, key, held).await;
            if !channel.is_open() {
                return;
            }
        }
    }

    /// The most that may be read and written at once.
    pub fn limits(&self, attributes: &wire::Attributes) -> (u32, u32) {
        let (request, response) = match &self.session {
            Some(session) => (session.limits.largest_request, session.limits.largest_response),
            None => (LARGEST_MESSAGE, LARGEST_MESSAGE),
        };
        let limit = |limit: Option<u64>, message: u32| {
            let limit = limit.filter(|limit| *limit > 0).unwrap_or(32 * 1024);
            let most = message.saturating_sub(OVERHEAD).min(super::super::shares::LARGEST_CHUNK);
            limit.min(most.into()).max(4096) as u32
        };
        (limit(attributes.largest_read, response), limit(attributes.largest_write, request))
    }

    /// The most steps in one request, besides the one that is added to each in a session.
    pub fn most_operations(&self) -> usize {
        let most = self.session.as_ref().map_or(MOST_OPERATIONS, |s| s.limits.most_operations);
        most.saturating_sub(1) as usize
    }

    /// The most that a listing may take up.
    pub fn largest_page(&self, wanted: u32) -> u32 {
        let session = self.session.as_ref();
        let most = session.map_or(wanted, |s| s.limits.largest_response.saturating_sub(OVERHEAD));
        wanted.min(most.max(4096))
    }
}

impl Session {
    async fn call(
        &self,
        channel: &Channel,
        seat: &mut Seat<'_>,
        ops: &[Op<'_>],
    ) -> Answer<(Vec<Done>, Duration)> {
        let sequence = Sequence {
            session: self.id,
            number: seat.number,
            slot: seat.slot,
            highest: seat.highest,
        };
        let request = Request { minor: 1, sequence: Some(sequence), ops };
        seat.risk();
        let (reply, took) = send(channel, &request).await?;
        let Reply { status, done } = reply;
        let mut done = done.into_iter();
        match done.next() {
            Some(Done::Sequence(target)) => {
                seat.count();
                self.slots.limit(target.saturating_add(1));
            }
            Some(_) => return Err(Refusal::Failed(nonsense())),
            None => return Err(Refusal::Forgotten(status)),
        }
        match status {
            Status::OK => Ok((done.collect(), took)),
            status => Err(Refusal::Status(status, done.collect())),
        }
    }
}

/// Asks without a session, which version 4.1 only allows to begin and end one.
async fn call(channel: &Channel, minor: u32, ops: &[Op<'_>]) -> Answer<(Vec<Done>, Duration)> {
    let (reply, took) = send(channel, &Request { minor, sequence: None, ops }).await?;
    match reply.status {
        Status::OK => Ok((reply.done, took)),
        status => Err(Refusal::Status(status, reply.done)),
    }
}

async fn send(channel: &Channel, request: &Request<'_>) -> Answer<(Reply, Duration)> {
    let is_slow = request
        .ops
        .iter()
        .any(|op| matches!(op, Op::Write { .. } | Op::Commit | Op::Close { .. } | Op::Set(..)));
    let silence = if is_slow { SLOW_SILENCE } else { SILENCE };
    channel.call(wire::COMPOUND, request, silence).await.map_err(Refusal::Failed)
}

pub fn nonsense() -> Error {
    Error::new(ErrorKind::Server, text!("the server answered something else than what was asked"))
}

/// How long to put up with a server that has no time for us.
pub struct Patience {
    pauses: std::array::IntoIter<Duration, 4>,
    since: Instant,
}

impl Patience {
    pub fn new() -> Self {
        Self { pauses: BUSY.into_iter(), since: Instant::now() }
    }

    /// Waits if it makes sense to ask again.
    pub async fn wait(&mut self, status: Status) -> bool {
        let pause = match status {
            Status::DELAY => self.pauses.next(),
            Status::GRACE => (self.since.elapsed() < GRACE).then_some(GRACE_PAUSE),
            _ => None,
        };
        if let Some(pause) = pause {
            tokio::time::sleep(pause).await;
        }
        pause.is_some()
    }
}

/// One server, for all connections to it.
pub struct Client {
    pub host: String,
    identity: Identity,
    address: SocketAddr,
    /// What we call ourselves. If we were restarted, it would be something else.
    name: String,
    verifier: u64,
    /// The minor version that worked, or is to be tried first.
    minor: AtomicU32,
    term: Mutex<Option<Arc<Term>>>,
    /// Told about each new `term`, which may be shorter than the last.
    introduced: Arc<Notify>,
    /// Held by whoever is introducing us.
    introducing: tokio::sync::Mutex<()>,
    lines: Mutex<Vec<Weak<Line>>>,
    /// The last connection, for saying goodbye.
    last: Mutex<Option<Arc<Channel>>>,
    /// Where folders are.
    folders: Mutex<HashMap<RemotePath, (Node, Instant)>>,
    home: Mutex<Option<RemotePath>>,
    is_kept_alive: AtomicBool,
}

impl Client {
    pub fn new(host: &str, address: SocketAddr, identity: Identity) -> Arc<Self> {
        Arc::new(Self {
            host: host.into(),
            identity,
            address,
            name: format!("starport {:032x}", rand::random::<u128>()),
            verifier: rand::random(),
            minor: AtomicU32::new(0),
            term: Mutex::default(),
            introduced: Arc::default(),
            introducing: tokio::sync::Mutex::default(),
            lines: Mutex::default(),
            last: Mutex::default(),
            folders: Mutex::default(),
            home: Mutex::default(),
            is_kept_alive: AtomicBool::new(false),
        })
    }

    /// Opens a connection, and makes sure that the server knows us.
    pub async fn connect(self: &Arc<Self>, is_urgent: bool) -> Result<Arc<Line>> {
        let channel = Arc::new(connect_to(&self.host, self.address, &self.identity).await?);
        let known = self.term.lock().unwrap().clone();
        match known {
            None => drop(self.introduce(&channel, None).await?),
            // If it was restarted, nobody has noticed yet.
            Some(term) => match term.renew(&channel).await {
                Ok(()) => {
                    let channel = channel.clone();
                    // What was open on connections that broke.
                    tokio::spawn(async move { term.sweep(&channel, false).await });
                }
                Err(Refusal::Failed(error)) => return Err(error),
                Err(_) => drop(self.introduce(&channel, Some(&term)).await?),
            },
        }
        let line = Arc::new(Line { client: self.clone(), channel, is_urgent });
        let mut lines = self.lines.lock().unwrap();
        lines.retain(|line| line.strong_count() > 0);
        lines.push(Arc::downgrade(&line));
        drop(lines);
        self.keep_alive();
        Ok(line)
    }

    /// The current term, or a new one if it is still `old`.
    async fn introduce(&self, channel: &Channel, old: Option<&Arc<Term>>) -> Result<Arc<Term>> {
        let _introducing = self.introducing.lock().await;
        let current = self.term.lock().unwrap().clone();
        if let Some(current) = current
            && old.is_none_or(|old| !Arc::ptr_eq(old, &current))
        {
            return Ok(current);
        }
        let mut minor = self.minor.load(Relaxed);
        let mut is_other = false;
        let term = loop {
            let result = match minor {
                0 => self.introduce_4_0(channel).await,
                _ => self.introduce_4_1(channel).await,
            };
            match result {
                Ok(term) => break term,
                // Servers without 4.0 should say the first. Not all do.
                Err(Refusal::Status(
                    Status::MINOR_VERS_MISMATCH | Status::NOTSUPP | Status::OP_ILLEGAL,
                    _,
                )) if !is_other => {
                    is_other = true;
                    minor = 1 - minor;
                }
                Err(refusal) => return Err(self.explain(refusal)),
            }
        };
        tracing::debug!(minor, lifetime = ?term.lifetime, "introduced ourselves");
        self.minor.store(minor, Relaxed);
        if let Some(old) = old {
            self.reclaim(channel, old, &term).await;
        }
        if minor > 0 {
            // Without this, the server would expect more of the same and not let us open anything.
            match term.call(channel, &[Op::ReclaimComplete], true).await {
                Ok(_) | Err(Refusal::Status(Status::COMPLETE_ALREADY | Status::NOTSUPP, _)) => {}
                Err(refusal) => return Err(self.explain(refusal)),
            }
        }
        let term = Arc::new(term);
        *self.term.lock().unwrap() = Some(term.clone());
        self.introduced.notify_one();
        Ok(term)
    }

    async fn introduce_4_0(&self, channel: &Channel) -> Answer<Term> {
        let mut patience = Patience::new();
        loop {
            let ask = async {
                let id = self.name.as_bytes();
                let ops = [Op::SetClient { verifier: self.verifier, id }];
                let (done, _) = call(channel, 0, &ops).await?;
                let Some(Done::Client { id, verifier }) = done.into_iter().next() else {
                    return Err(Refusal::Failed(nonsense()));
                };
                call(channel, 0, &[Op::ConfirmClient { id, verifier }]).await?;
                Ok(Term::new(id, None))
            };
            match ask.await {
                Err(Refusal::Status(status, _)) if patience.wait(status).await => {}
                term => return Ok(term?.with_lifetime(channel).await),
            }
        }
    }

    async fn introduce_4_1(&self, channel: &Channel) -> Answer<Term> {
        let mut patience = Patience::new();
        loop {
            let ask = async {
                let id = self.name.as_bytes();
                let ops = [Op::ExchangeId { verifier: self.verifier, id }];
                let (done, _) = call(channel, 1, &ops).await?;
                let Some(Done::Exchanged { client, number }) = done.into_iter().next() else {
                    return Err(Refusal::Failed(nonsense()));
                };
                let limits = Limits {
                    largest_request: LARGEST_MESSAGE,
                    largest_response: LARGEST_MESSAGE,
                    most_operations: MOST_OPERATIONS,
                    most_requests: MOST_SLOTS,
                };
                let ops = [Op::CreateSession { client, number, limits }];
                let (done, _) = call(channel, 1, &ops).await?;
                let Some(Done::Session { id, limits }) = done.into_iter().next() else {
                    return Err(Refusal::Failed(nonsense()));
                };
                tracing::debug!(?limits, "began a session");
                let slots = Slots::new(limits.most_requests);
                Ok(Term::new(client, Some(Session { id, limits, slots })))
            };
            match ask.await {
                Err(Refusal::Status(status, _)) if patience.wait(status).await => {}
                term => return Ok(term?.with_lifetime(channel).await),
            }
        }
    }

    /// Tells a server that was restarted what we were writing, while it still waits for that. Otherwise
    /// uploads couldn't go on before it has waited long enough.
    async fn reclaim(&self, channel: &Channel, old: &Term, new: &Term) {
        let held: Vec<_> = old.open.lock().unwrap().drain().map(|(_, held)| held).collect();
        for held in held.into_iter().filter(|held| held.access == Access::Write) {
            let which = (How::Existing, Claim::Previous);
            let opened = new.open(None, channel, held.file, which, held.access, true).await;
            match opened {
                Ok((key, ..)) => {
                    if let Some(held) = new.open.lock().unwrap().get_mut(&key) {
                        (held.lost, held.is_kept) = (Some(Instant::now()), true);
                    }
                }
                // It was not restarted, but just had not heard of us for too long.
                Err(Refusal::Status(status, _)) => {
                    tracing::debug!(%status, "couldn't reclaim a file");
                    if status == Status::NO_GRACE {
                        return;
                    }
                }
                Err(refusal) => {
                    tracing::debug!(?refusal, "couldn't reclaim files");
                    return;
                }
            }
        }
    }

    fn explain(&self, refusal: Refusal) -> Error {
        let host = &self.host;
        match refusal {
            Refusal::Failed(error) => error.context(host),
            Refusal::Status(Status::WRONGSEC, _) => needs_kerberos(host),
            Refusal::Status(Status::MINOR_VERS_MISMATCH, _) => Error::new(
                ErrorKind::Unsupported,
                text!("{host} accepts neither version 4.0 nor version 4.1 of NFS"),
            ),
            Refusal::Status(status @ (Status::DELAY | Status::GRACE), _) => {
                Error::new(ErrorKind::TimedOut, text!("{host} is too busy to let us in ({status})"))
            }
            Refusal::Status(status, _) | Refusal::Forgotten(status) => {
                Error::new(ErrorKind::Server, text!("{host} does not let us in ({status})"))
            }
        }
    }

    /// Makes sure that we are heard of while files are open.
    fn keep_alive(self: &Arc<Self>) {
        if self.is_kept_alive.swap(true, Relaxed) {
            return;
        }
        let (client, introduced) = (Arc::downgrade(self), self.introduced.clone());
        tokio::spawn(async move {
            loop {
                let pause = {
                    let Some(client) = client.upgrade() else { return };
                    let term = client.term.lock().unwrap();
                    let lifetime = term.as_ref().map_or(USUAL_LIFETIME, |term| term.lifetime);
                    (lifetime / 3).max(Duration::from_secs(1))
                };
                if tokio::time::timeout(pause, introduced.notified()).await.is_ok() {
                    // The new one may not last as long.
                    continue;
                }
                let Some(client) = client.upgrade() else { return };
                let term = client.term.lock().unwrap().clone();
                let Some(term) = term else { continue };
                if term.open.lock().unwrap().is_empty() {
                    continue;
                }
                // Not the line itself, which would then be ours to end.
                // Should it be the last all the same, then ending it takes this lock.
                let lines = client.lines.lock().unwrap().clone();
                let channel = lines.iter().find_map(|line| {
                    let line = line.upgrade()?;
                    line.channel.is_open().then(|| line.channel.clone())
                });
                let Some(channel) = channel else { continue };
                match term.renew(&channel).await {
                    Ok(()) => term.sweep(&channel, false).await,
                    Err(Refusal::Forgotten(status)) => {
                        tracing::debug!(%status, "the server forgot us");
                        let _ = client.introduce(&channel, Some(&term)).await;
                    }
                    Err(_) => {}
                }
            }
        });
    }

    /// If nothing is connected any more, tells the server that it can forget us. In version 4.0 it finds
    /// out by itself.
    pub async fn part(&self) {
        let _introducing = self.introducing.lock().await;
        let Some(channel) = self.last.lock().unwrap().take() else { return };
        if self.lines.lock().unwrap().iter().any(|line| line.strong_count() > 0) {
            return;
        }
        let term = self.term.lock().unwrap().clone();
        let Some(term) = term else { return };
        let Some(session) = &term.session else { return };
        let farewell = async {
            term.sweep(&channel, true).await;
            *self.term.lock().unwrap() = None;
            call(&channel, 1, &[Op::DestroySession(session.id)]).await?;
            call(&channel, 1, &[Op::DestroyClient(term.id)]).await
        };
        match tokio::time::timeout(FAREWELL, farewell).await {
            Ok(Ok(_)) => tracing::debug!("said goodbye"),
            Ok(Err(refusal)) => tracing::debug!(?refusal, "couldn't say goodbye"),
            Err(_) => tracing::debug!("couldn't say goodbye in time"),
        }
    }

    pub fn folder(&self, path: &RemotePath) -> Option<Node> {
        let folders = self.folders.lock().unwrap();
        folders.get(path).filter(|(_, since)| since.elapsed() < FRESH).map(|(at, _)| at.clone())
    }

    pub fn note_folder(&self, path: RemotePath, folder: Node) {
        let mut folders = self.folders.lock().unwrap();
        if folders.len() >= MOST_FOLDERS {
            folders.clear();
        }
        folders.insert(path, (folder, Instant::now()));
    }

    /// Something else may be there now.
    pub fn forget_folder(&self, path: &RemotePath) {
        self.folders.lock().unwrap().retain(|folder, _| !folder.is_inside(path));
    }

    /// The server may have been restarted. Whether it still knows us is found out by whoever connects
    /// next, as files that are open depend on that.
    pub fn forget(&self) {
        self.folders.lock().unwrap().clear();
        *self.home.lock().unwrap() = None;
    }

    pub fn home(&self) -> Option<RemotePath> {
        self.home.lock().unwrap().clone()
    }

    pub fn note_home(&self, home: RemotePath) {
        *self.home.lock().unwrap() = Some(home);
    }
}

impl Term {
    fn new(id: u64, session: Option<Session>) -> Self {
        Self {
            id,
            lifetime: USUAL_LIFETIME,
            session,
            owners: Mutex::default(),
            next: AtomicU64::new(1),
            open: Mutex::default(),
        }
    }

    async fn with_lifetime(mut self, channel: &Channel) -> Self {
        // Not knowing does no harm.
        if let Ok((done, _)) =
            self.call(channel, &[Op::Root, Op::Attributes(Which::LEASE)], true).await
            && let Some(Done::Attributes(attributes)) = done.into_iter().nth(1)
            && let Some(seconds) = attributes.lease
        {
            self.lifetime = Duration::from_secs(seconds.into());
        }
        self
    }
}

pub fn needs_kerberos(what: impl std::fmt::Display) -> Error {
    Error::new(
        ErrorKind::Unsupported,
        text!("{path} needs a Kerberos login, which Starport does not yet support", path = what),
    )
}

/// One connection. Any number of things may be done with it at once.
pub struct Line {
    pub client: Arc<Client>,
    pub channel: Arc<Channel>,
    is_urgent: bool,
}

impl Drop for Line {
    fn drop(&mut self) {
        let client = self.client.clone();
        let is_last = client.lines.lock().unwrap().iter().all(|line| line.strong_count() == 0);
        if is_last
            && self.channel.is_open()
            && client.minor.load(Relaxed) > 0
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            *client.last.lock().unwrap() = Some(self.channel.clone());
            runtime.spawn(async move { client.part().await });
        }
    }
}

impl Line {
    /// Asks once. If the server had forgotten us, we introduce ourselves again first.
    async fn once(&self, ops: &[Op<'_>]) -> Answer<(Vec<Done>, Duration)> {
        let mut forgotten: Option<(Arc<Term>, Status)> = None;
        for _ in 0..3 {
            let old = forgotten.as_ref().map(|(term, _)| term);
            let term = self.term(old).await.map_err(Refusal::Failed)?;
            match term.call(&self.channel, ops, self.is_urgent).await {
                Err(Refusal::Forgotten(status)) => forgotten = Some((term, status)),
                answer => return answer,
            }
        }
        let error = match forgotten {
            Some((_, status)) => {
                Error::lost(text!("the server keeps forgetting this connection ({status})"))
            }
            None => nonsense(),
        };
        Err(Refusal::Failed(error))
    }

    /// How things stand with the server, but not `old` any more.
    pub async fn term(&self, old: Option<&Arc<Term>>) -> Result<Arc<Term>> {
        if old.is_none()
            && let Some(term) = self.client.term.lock().unwrap().clone()
        {
            return Ok(term);
        }
        self.client.introduce(&self.channel, old).await
    }

    pub async fn ask(&self, ops: &[Op<'_>]) -> Answer<Vec<Done>> {
        self.ask_timed(ops).await.map(|(done, _)| done)
    }

    /// Also returns how long the answer took to arrive. What changes something has to come last, as all of
    /// it is repeated if the server is busy.
    pub async fn ask_timed(&self, ops: &[Op<'_>]) -> Answer<(Vec<Done>, Duration)> {
        let mut patience = Patience::new();
        loop {
            match self.once(ops).await {
                Err(Refusal::Status(status, _)) if patience.wait(status).await => {}
                answer => return answer,
            }
        }
    }

    /// Opens a file by its `name` in `folder`, or `file` if it is known to be there.
    ///
    /// Whoever asks may lose interest before the server has answered. The file is closed again then, and
    /// if it was not opened yet, nobody tries again.
    pub async fn open(
        self: &Arc<Self>,
        folder: Handle,
        name: &[u8],
        file: Option<Handle>,
        how: How,
        access: Access,
    ) -> Answer<(Opened, Box<wire::Attributes>)> {
        let (line, name) = (self.clone(), name.to_vec());
        let (interest, _interested) = oneshot::channel();
        let opening = tokio::spawn(async move {
            let mut patience = Patience::new();
            let mut old = None;
            let mut mistakes = 0;
            loop {
                let term = line.term(old.as_ref()).await.map_err(Refusal::Failed)?;
                old = None;
                let (at, claim) = match &file {
                    Some(file) if term.session.is_some() => (file, Claim::Current),
                    _ => (&folder, Claim::Named(&name)),
                };
                let how = (how, claim);
                let opened = term
                    .open(Some(&interest), &line.channel, at.clone(), how, access, line.is_urgent)
                    .await;
                let (status, done) = match opened {
                    Ok((key, state, file, attributes)) => {
                        let opened = Opened { line, term, key: Some(key), file, state };
                        return Ok((opened, attributes));
                    }
                    Err(Refusal::Forgotten(status)) => (status, None),
                    Err(Refusal::Status(status, done)) => (status, Some(done)),
                    Err(error) => return Err(error),
                };
                check_interest(Some(&interest))?;
                // Before anybody else may open files, those who had them open before may go on.
                if status == Status::GRACE
                    && access == Access::Write
                    && let Some(file) = &file
                    && let Some(kept) = line.adopt(&term, file)
                {
                    let ops = [Op::Use(file.clone()), Op::Attributes(Which::FILE)];
                    return match line.ask(&ops).await?.into_iter().nth(1) {
                        Some(Done::Attributes(attributes)) => Ok((kept, attributes)),
                        _ => Err(Refusal::Failed(nonsense())),
                    };
                }
                if patience.wait(status).await {
                    continue;
                }
                let is_forgotten = matches!(status, Status::STALE_CLIENTID | Status::EXPIRED);
                if done.is_none() || is_forgotten || status == Status::BAD_SEQID {
                    mistakes += 1;
                    if mistakes < 4 {
                        old = (status != Status::BAD_SEQID).then_some(term);
                        continue;
                    }
                }
                return Err(Refusal::Status(status, done.unwrap_or_default()));
            }
        });
        opening.await.unwrap_or_else(|error| Err(Refusal::Failed(Error::lost(error.to_string()))))
    }

    /// Goes on with a file that was open on a connection which has broken since.
    fn adopt(self: &Arc<Self>, term: &Arc<Term>, file: &Handle) -> Option<Opened> {
        let mut open = term.open.lock().unwrap();
        let (key, held) = open.iter_mut().find(|(_, held)| {
            held.lost.is_some() && held.access == Access::Write && held.file == file
        })?;
        (held.lost, held.is_kept) = (None, false);
        let (line, term) = (self.clone(), term.clone());
        Some(Opened { line, term, key: Some(*key), file: file.clone(), state: held.state })
    }
}

/// An open file, which is closed when it is dropped.
pub struct Opened {
    pub line: Arc<Line>,
    pub term: Arc<Term>,
    /// `None` if the server does not know that it is open.
    key: Option<u64>,
    pub file: Handle,
    pub state: StateId,
}

impl Opened {
    /// To be used without telling the server. Not every one accepts that.
    pub async fn anonymous(line: &Arc<Line>, file: Handle) -> Result<Self> {
        let term = line.term(None).await?;
        Ok(Self { line: line.clone(), term, key: None, file, state: StateId::ANONYMOUS })
    }

    fn take(&mut self) -> Option<(u64, Held)> {
        let key = self.key.take()?;
        Some((key, self.term.open.lock().unwrap().remove(&key)?))
    }

    /// Once this returns, others can be sure that we no longer have it open. Everything was stored
    /// before, so it does not matter whether it works.
    pub async fn close(mut self) {
        if let Some((key, held)) = self.take() {
            let (line, term) = (self.line.clone(), self.term.clone());
            // Goes on even if nobody waits for it.
            let closing = tokio::spawn(async move { term.close(&line.channel, key, held).await });
            let _ = closing.await;
        }
    }

    /// Writes all there is and closes it, in one step. Returns how much was written.
    pub async fn write_and_close(mut self, data: Bytes) -> Answer<usize> {
        let sequence = {
            let open = self.term.open.lock().unwrap();
            self.key.and_then(|key| open.get(&key)).map(|held| held.owner.sequence)
        };
        let write = Op::Write { state: self.state, offset: 0, is_stable: true, data };
        let mut ops = vec![Op::Use(self.file.clone()), write];
        ops.extend(sequence.map(|sequence| Op::Close { sequence, state: self.state }));
        let is_all = |done: &[Done]| match done.get(1) {
            Some(Done::Written { count, is_stable: true, .. }) => Some(*count as usize),
            _ => None,
        };
        match self.line.ask(&ops).await {
            Ok(done) => {
                let count = is_all(&done).ok_or_else(|| Refusal::Failed(nonsense()))?;
                if let Some((_, mut held)) = self.take() {
                    held.owner.sequence = held.owner.sequence.wrapping_add(1);
                    self.term.owners.lock().unwrap().push(held.owner);
                }
                Ok(count)
            }
            // Only closing it did not work.
            Err(Refusal::Status(status, done)) => match is_all(&done) {
                Some(count) => {
                    tracing::debug!(%status, "couldn't close a file");
                    Ok(count)
                }
                None => Err(Refusal::Status(status, done)),
            },
            Err(error) => Err(error),
        }
    }
}

impl Drop for Opened {
    fn drop(&mut self) {
        let Some((key, mut held)) = self.take() else { return };
        if self.line.channel.is_open()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let (line, term) = (self.line.clone(), self.term.clone());
            runtime.spawn(async move { term.close(&line.channel, key, held).await });
            return;
        }
        // Whoever connects next closes it, or goes on with it.
        held.lost = Some(Instant::now());
        self.term.open.lock().unwrap().insert(key, held);
    }
}
