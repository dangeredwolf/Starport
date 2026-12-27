//! How version 4 of NFS looks on the wire, as far as we need it (RFC 7530 and 8881).
//!
//! There is one procedure that matters, which takes a list of operations. These work on a "current" file
//! that the ones before have chosen, and the first that fails ends it. Names are bytes, although the
//! specification would like them to be UTF-8: servers have files from before anybody cared.

use std::fmt;

use bytes::Bytes;
use nfs3_types::xdr_codec::{Decoder, Encoder, Error, Opaque, Pack, Result, Unpack};

pub const PROGRAM: u32 = 100_003;
pub const VERSION: u32 = 4;
pub const COMPOUND: (u32, u32, u32) = (PROGRAM, VERSION, 1);

/// What the server calls a file.
pub type Handle = Bytes;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Status(pub u32);

macro_rules! statuses {
    ($($name:ident = $number:literal,)+) => {
        #[allow(dead_code)]
        impl Status {
            $(pub const $name: Self = Self($number);)+

            fn name(self) -> Option<&'static str> {
                match self.0 {
                    $($number => Some(concat!("NFS4ERR_", stringify!($name))),)+
                    _ => None,
                }
            }
        }
    };
}

statuses! {
    OK = 0,
    PERM = 1,
    NOENT = 2,
    IO = 5,
    NXIO = 6,
    ACCESS = 13,
    EXIST = 17,
    XDEV = 18,
    NOTDIR = 20,
    ISDIR = 21,
    INVAL = 22,
    FBIG = 27,
    NOSPC = 28,
    ROFS = 30,
    MLINK = 31,
    NAMETOOLONG = 63,
    NOTEMPTY = 66,
    DQUOT = 69,
    STALE = 70,
    BADHANDLE = 10001,
    BAD_COOKIE = 10003,
    NOTSUPP = 10004,
    TOOSMALL = 10005,
    SERVERFAULT = 10006,
    BADTYPE = 10007,
    DELAY = 10008,
    SAME = 10009,
    DENIED = 10010,
    EXPIRED = 10011,
    LOCKED = 10012,
    GRACE = 10013,
    FHEXPIRED = 10014,
    SHARE_DENIED = 10015,
    WRONGSEC = 10016,
    CLID_INUSE = 10017,
    RESOURCE = 10018,
    MOVED = 10019,
    NOFILEHANDLE = 10020,
    MINOR_VERS_MISMATCH = 10021,
    STALE_CLIENTID = 10022,
    STALE_STATEID = 10023,
    OLD_STATEID = 10024,
    BAD_STATEID = 10025,
    BAD_SEQID = 10026,
    NOT_SAME = 10027,
    SYMLINK = 10029,
    LEASE_MOVED = 10031,
    ATTRNOTSUPP = 10032,
    NO_GRACE = 10033,
    RECLAIM_BAD = 10034,
    RECLAIM_CONFLICT = 10035,
    BADXDR = 10036,
    OPENMODE = 10038,
    BADOWNER = 10039,
    BADCHAR = 10040,
    BADNAME = 10041,
    OP_ILLEGAL = 10044,
    FILE_OPEN = 10046,
    ADMIN_REVOKED = 10047,
    CB_PATH_DOWN = 10048,
    BADSESSION = 10052,
    BADSLOT = 10053,
    COMPLETE_ALREADY = 10054,
    CONN_NOT_BOUND_TO_SESSION = 10055,
    SEQ_MISORDERED = 10063,
    REQ_TOO_BIG = 10065,
    REP_TOO_BIG = 10066,
    RETRY_UNCACHED_REP = 10068,
    TOO_MANY_OPS = 10070,
    CLIENTID_BUSY = 10074,
    SEQ_FALSE_RETRY = 10076,
    BAD_HIGH_SLOT = 10077,
    DEADSESSION = 10078,
    WRONG_TYPE = 10083,
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.name() {
            Some(name) => f.write_str(name),
            None => write!(f, "NFS4ERR {}", self.0),
        }
    }
}

impl fmt::Debug for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// What the server calls our having a file open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StateId {
    sequence: u32,
    other: (u32, u64),
}

impl StateId {
    /// For what does not need the file to be open.
    pub const ANONYMOUS: Self = Self { sequence: 0, other: (0, 0) };
}

impl StateId {
    fn pack(&self, out: &mut Encoder) -> Result<()> {
        self.sequence.pack(out)?;
        self.other.0.pack(out)?;
        self.other.1.pack(out)
    }

    fn unpack(input: &mut Decoder) -> Result<Self> {
        Ok(Self {
            sequence: u32::unpack(input)?,
            other: (u32::unpack(input)?, u64::unpack(input)?),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionId(u64, u64);

impl SessionId {
    fn pack(&self, out: &mut Encoder) -> Result<()> {
        self.0.pack(out)?;
        self.1.pack(out)
    }

    fn unpack(input: &mut Decoder) -> Result<Self> {
        Ok(Self(u64::unpack(input)?, u64::unpack(input)?))
    }
}

pub mod kind {
    pub const FILE: u32 = 1;
    pub const FOLDER: u32 = 2;
    pub const LINK: u32 = 5;
}

mod attribute {
    pub const KIND: u32 = 1;
    pub const SIZE: u32 = 4;
    pub const FSID: u32 = 8;
    pub const LEASE: u32 = 10;
    pub const ERROR: u32 = 11;
    pub const HANDLE: u32 = 19;
    pub const LOCATIONS: u32 = 24;
    pub const LARGEST_READ: u32 = 30;
    pub const LARGEST_WRITE: u32 = 31;
    pub const MODE: u32 = 33;
    pub const OWNER: u32 = 36;
    pub const GROUP: u32 = 37;
    pub const SPACE_AVAILABLE: u32 = 42;
    pub const SPACE_TOTAL: u32 = 44;
    pub const MODIFIED: u32 = 53;
}

/// Which attributes something is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Which(u64);

impl Which {
    const fn new(numbers: &[u32]) -> Self {
        let (mut bits, mut at) = (0, 0);
        while at < numbers.len() {
            bits |= 1 << numbers[at];
            at += 1;
        }
        Self(bits)
    }

    pub const LEASE: Self = Self::new(&[attribute::LEASE]);
    pub const ERROR: Self = Self::new(&[attribute::ERROR]);
    /// About the file system that something is on.
    pub const SPACE: Self = Self::new(&[attribute::SPACE_AVAILABLE, attribute::SPACE_TOTAL]);
    /// All that there is to know about a file.
    pub const FILE: Self = Self(
        Self::LISTED.0 & !(1 << attribute::ERROR)
            | Self::new(&[attribute::LOCATIONS, attribute::LARGEST_READ, attribute::LARGEST_WRITE])
                .0,
    );
    /// With `ERROR`, one bad file does not spoil the whole folder.
    pub const LISTED: Self = Self::new(&[
        attribute::KIND,
        attribute::SIZE,
        attribute::FSID,
        attribute::ERROR,
        attribute::HANDLE,
        attribute::MODE,
        attribute::OWNER,
        attribute::GROUP,
        attribute::MODIFIED,
    ]);

    /// Also where shares are, which nobody needs to know about each file.
    pub const SHARED: Self = Self(Self::LISTED.0 | 1 << attribute::LOCATIONS);

    fn pack(self, out: &mut Encoder) -> Result<()> {
        2u32.pack(out)?;
        (self.0 as u32).pack(out)?;
        ((self.0 >> 32) as u32).pack(out)
    }

    fn unpack(input: &mut Decoder) -> Result<Self> {
        let mut bits = 0;
        for word in 0..u32::unpack(input)? {
            let value = u64::from(u32::unpack(input)?);
            match word {
                0 => bits |= value,
                1 => bits |= value << 32,
                // Never asked for.
                _ if value != 0 => return Err(Error::InvalidEnumValue(value as u32)),
                _ => {}
            }
        }
        Ok(Self(bits))
    }
}

/// Of a file, as far as the server told us.
#[derive(Debug, Clone, Default)]
pub struct Attributes {
    pub kind: u32,
    pub size: u64,
    /// Changes where one share is in another.
    pub fsid: (u64, u64),
    pub lease: Option<u32>,
    /// Why there are none.
    pub error: Option<Status>,
    pub handle: Option<Handle>,
    /// Where the share that it is in begins, one folder after the other.
    pub share: Option<Vec<Bytes>>,
    pub largest_read: Option<u64>,
    pub largest_write: Option<u64>,
    pub mode: Option<u32>,
    /// Text, which may or may not be a number.
    pub owner: Bytes,
    pub group: Bytes,
    /// For this user, on the whole file system.
    pub space_available: Option<u64>,
    pub space_total: Option<u64>,
    pub modified: Option<(i64, u32)>,
}

impl Attributes {
    /// Whether `other`, which is in this folder, is in another share or on another file system.
    pub fn is_elsewhere(&self, other: &Self) -> bool {
        self.fsid != other.fsid
            || self
                .share
                .as_ref()
                .zip(other.share.as_ref())
                .is_some_and(|(this, that)| this != that)
    }

    fn unpack(input: &mut Decoder) -> Result<Self> {
        let which = Which::unpack(input)?;
        let length = u32::unpack(input)? as usize;
        let rest = input.remaining().checked_sub(length).ok_or(Error::InvalidLength(length))?;
        let mut found = Self::default();
        for number in (0..64).filter(|number| which.0 & (1 << number) != 0) {
            match number {
                attribute::KIND => found.kind = u32::unpack(input)?,
                attribute::SIZE => found.size = u64::unpack(input)?,
                attribute::FSID => found.fsid = (u64::unpack(input)?, u64::unpack(input)?),
                attribute::LEASE => found.lease = Some(u32::unpack(input)?),
                attribute::ERROR => {
                    found.error = Some(Status(u32::unpack(input)?)).filter(|e| *e != Status::OK);
                }
                attribute::HANDLE => found.handle = Some(bytes(input)?),
                attribute::LOCATIONS => {
                    found.share = Some(unpack_path(input)?);
                    for _ in 0..u32::unpack(input)? {
                        let (_servers, _path) = (unpack_path(input)?, unpack_path(input)?);
                    }
                }
                attribute::LARGEST_READ => found.largest_read = Some(u64::unpack(input)?),
                attribute::LARGEST_WRITE => found.largest_write = Some(u64::unpack(input)?),
                attribute::MODE => found.mode = Some(u32::unpack(input)?),
                attribute::OWNER => found.owner = bytes(input)?,
                attribute::GROUP => found.group = bytes(input)?,
                attribute::SPACE_AVAILABLE => found.space_available = Some(u64::unpack(input)?),
                attribute::SPACE_TOTAL => found.space_total = Some(u64::unpack(input)?),
                attribute::MODIFIED => {
                    found.modified = Some((u64::unpack(input)? as i64, u32::unpack(input)?));
                }
                unknown => return Err(Error::InvalidEnumValue(unknown)),
            }
        }
        // With the locations, servers describe even what is on others, but there is nothing else to say.
        if which.0 & (1 << attribute::LOCATIONS) != 0 && which.0 & (1 << attribute::KIND) == 0 {
            found.error.get_or_insert(Status::MOVED);
        }
        match input.remaining() == rest {
            true => Ok(found),
            false => Err(Error::InvalidLength(length)),
        }
    }
}

/// Attributes to set.
#[derive(Debug, Clone, Copy, Default)]
pub struct Change {
    pub size: Option<u64>,
    pub mode: Option<u32>,
    pub owner: Option<(u32, u32)>,
}

impl Change {
    fn pack(&self, out: &mut Encoder) -> Result<()> {
        let mut which = 0;
        let mut values = Encoder::new(64);
        if let Some(size) = self.size {
            which |= 1 << attribute::SIZE;
            size.pack(&mut values)?;
        }
        if let Some(mode) = self.mode {
            which |= 1 << attribute::MODE;
            mode.pack(&mut values)?;
        }
        if let Some((user, group)) = self.owner {
            which |= 1 << attribute::OWNER | 1 << attribute::GROUP;
            pack_bytes(user.to_string().as_bytes(), &mut values)?;
            pack_bytes(group.to_string().as_bytes(), &mut values)?;
        }
        Which(which).pack(out)?;
        (values.len() as u32).pack(out)?;
        // Again, as the length has to come first.
        if let Some(size) = self.size {
            size.pack(out)?;
        }
        if let Some(mode) = self.mode {
            mode.pack(out)?;
        }
        if let Some((user, group)) = self.owner {
            pack_bytes(user.to_string().as_bytes(), out)?;
            pack_bytes(group.to_string().as_bytes(), out)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Read = 1,
    Write = 2,
}

/// What may be there already when a file is opened.
#[derive(Debug, Clone, Copy)]
pub enum How {
    /// It has to be.
    Existing,
    /// Maybe an older file, which is emptied.
    Emptied { mode: u32 },
    /// Nothing.
    New { mode: u32 },
}

#[derive(Debug, Clone, Copy)]
pub enum Claim<'a> {
    /// By this name in the current folder.
    Named(&'a [u8]),
    /// The current file. Not in version 4.0.
    Current,
    /// The current file, which we had open before the server was restarted.
    Previous,
}

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub largest_request: u32,
    pub largest_response: u32,
    pub most_operations: u32,
    pub most_requests: u32,
}

impl Limits {
    fn pack(&self, out: &mut Encoder) -> Result<()> {
        let largest_kept = 2048u32.min(self.largest_response);
        for value in [
            0,
            self.largest_request,
            self.largest_response,
            largest_kept,
            self.most_operations,
            self.most_requests,
            // About other kinds of networks.
            0,
        ] {
            value.pack(out)?;
        }
        Ok(())
    }

    fn unpack(input: &mut Decoder) -> Result<Self> {
        let _padding = u32::unpack(input)?;
        let largest_request = u32::unpack(input)?;
        let largest_response = u32::unpack(input)?;
        let _largest_kept = u32::unpack(input)?;
        let most_operations = u32::unpack(input)?;
        let most_requests = u32::unpack(input)?;
        for _ in 0..u32::unpack(input)? {
            u32::unpack(input)?;
        }
        Ok(Self { largest_request, largest_response, most_operations, most_requests })
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Sequence {
    pub session: SessionId,
    pub number: u32,
    pub slot: u32,
    pub highest: u32,
}

/// What can be asked for. Most of it is about the current file.
#[derive(Debug, Clone)]
pub enum Op<'a> {
    // Choosing the current file
    Root,
    Use(Handle),
    Lookup(&'a [u8]),
    /// So that there can be two.
    Save,

    // Finding out
    Allows(u32),
    Attributes(Which),
    Handle,
    /// Fails unless it is a folder, or if it is one.
    IsFolder(bool),
    List {
        cookie: u64,
        verifier: u64,
        names: u32,
        all: u32,
        which: Which,
    },
    ReadLink,
    Flavors(&'a [u8]),

    // Changing
    Set(StateId, Change),
    MakeFolder(&'a [u8], Change),
    MakeLink(&'a [u8], &'a [u8], Change),
    Remove(&'a [u8]),
    /// From the saved folder to the current one.
    Rename(&'a [u8], &'a [u8]),
    /// The saved file, into the current folder.
    Link(&'a [u8]),

    // What is in files
    Open {
        sequence: u32,
        access: Access,
        /// Version 4.1 can be told that we do not want a delegation. In 4.0, not being reachable for
        /// callbacks says the same.
        declines_delegation: bool,
        client: u64,
        owner: u64,
        how: How,
        claim: Claim<'a>,
    },
    ConfirmOpen {
        state: StateId,
        sequence: u32,
    },
    Close {
        sequence: u32,
        state: StateId,
    },
    /// Gives back what we did not ask for.
    ReturnDelegation(StateId),
    Read {
        state: StateId,
        offset: u64,
        count: u32,
    },
    Write {
        state: StateId,
        offset: u64,
        is_stable: bool,
        data: Bytes,
    },
    Commit,

    // Who we are
    SetClient {
        verifier: u64,
        id: &'a [u8],
    },
    ConfirmClient {
        id: u64,
        verifier: u64,
    },
    Renew(u64),
    ExchangeId {
        verifier: u64,
        id: &'a [u8],
    },
    CreateSession {
        client: u64,
        number: u32,
        limits: Limits,
    },
    BindConnection(SessionId),
    ReclaimComplete,
    DestroySession(SessionId),
    DestroyClient(u64),
}

/// For the callbacks that we do not take, so it is never used.
const CALLBACK_PROGRAM: u32 = 0x4000_0000;

impl Op<'_> {
    fn pack(&self, out: &mut Encoder) -> Result<()> {
        match self {
            Self::Allows(what) => (3u32, *what).put(out),
            Self::Close { sequence, state } => {
                (4u32, *sequence).put(out)?;
                state.pack(out)
            }
            Self::Commit => {
                5u32.pack(out)?;
                0u64.pack(out)?;
                0u32.pack(out)
            }
            Self::MakeFolder(name, change) => {
                (6u32, kind::FOLDER).put(out)?;
                pack_bytes(name, out)?;
                change.pack(out)
            }
            Self::MakeLink(name, target, change) => {
                (6u32, kind::LINK).put(out)?;
                pack_bytes(target, out)?;
                pack_bytes(name, out)?;
                change.pack(out)
            }
            Self::ReturnDelegation(state) => {
                8u32.pack(out)?;
                state.pack(out)
            }
            Self::Attributes(which) => {
                9u32.pack(out)?;
                which.pack(out)
            }
            Self::Handle => 10u32.pack(out),
            Self::Link(name) => {
                11u32.pack(out)?;
                pack_bytes(name, out)
            }
            Self::Lookup(name) => {
                15u32.pack(out)?;
                pack_bytes(name, out)
            }
            Self::IsFolder(is_wanted) => {
                (if *is_wanted { 37u32 } else { 17 }).pack(out)?;
                Which::new(&[attribute::KIND]).pack(out)?;
                (4u32, kind::FOLDER).put(out)
            }
            Self::Open { sequence, access, declines_delegation, client, owner, how, claim } => {
                (18u32, *sequence).put(out)?;
                let wish = if *declines_delegation { 0x0400 } else { 0 };
                (*access as u32 | wish, 0u32).put(out)?;
                client.pack(out)?;
                pack_bytes(&owner.to_be_bytes(), out)?;
                match how {
                    How::Existing => 0u32.pack(out)?,
                    How::Emptied { mode } => {
                        (1u32, 0u32).put(out)?;
                        Change { size: Some(0), mode: Some(*mode), owner: None }.pack(out)?;
                    }
                    How::New { mode } => {
                        (1u32, 1u32).put(out)?;
                        Change { mode: Some(*mode), ..Change::default() }.pack(out)?;
                    }
                }
                match claim {
                    Claim::Named(name) => {
                        0u32.pack(out)?;
                        pack_bytes(name, out)
                    }
                    Claim::Previous => (1u32, 0u32).put(out),
                    Claim::Current => 4u32.pack(out),
                }
            }
            Self::ConfirmOpen { state, sequence } => {
                20u32.pack(out)?;
                state.pack(out)?;
                sequence.pack(out)
            }
            Self::Use(handle) => {
                22u32.pack(out)?;
                pack_bytes(handle, out)
            }
            Self::Root => 24u32.pack(out),
            Self::Read { state, offset, count } => {
                25u32.pack(out)?;
                state.pack(out)?;
                offset.pack(out)?;
                count.pack(out)
            }
            Self::List { cookie, verifier, names, all, which } => {
                26u32.pack(out)?;
                cookie.pack(out)?;
                verifier.pack(out)?;
                (*names, *all).put(out)?;
                which.pack(out)
            }
            Self::ReadLink => 27u32.pack(out),
            Self::Remove(name) => {
                28u32.pack(out)?;
                pack_bytes(name, out)
            }
            Self::Rename(from, to) => {
                29u32.pack(out)?;
                pack_bytes(from, out)?;
                pack_bytes(to, out)
            }
            Self::Renew(client) => {
                30u32.pack(out)?;
                client.pack(out)
            }
            Self::Save => 32u32.pack(out),
            Self::Flavors(name) => {
                33u32.pack(out)?;
                pack_bytes(name, out)
            }
            Self::Set(state, change) => {
                34u32.pack(out)?;
                state.pack(out)?;
                change.pack(out)
            }
            Self::SetClient { verifier, id } => {
                35u32.pack(out)?;
                verifier.pack(out)?;
                pack_bytes(id, out)?;
                CALLBACK_PROGRAM.pack(out)?;
                pack_bytes(b"tcp", out)?;
                // Nowhere, so that there are no callbacks.
                pack_bytes(b"0.0.0.0.0.0", out)?;
                0u32.pack(out)
            }
            Self::ConfirmClient { id, verifier } => {
                36u32.pack(out)?;
                id.pack(out)?;
                verifier.pack(out)
            }
            Self::Write { state, offset, is_stable, data } => {
                38u32.pack(out)?;
                state.pack(out)?;
                offset.pack(out)?;
                (if *is_stable { 2u32 } else { 0 }).pack(out)?;
                Opaque::from_bytes(data.clone()).pack(out)
            }
            Self::BindConnection(session) => {
                41u32.pack(out)?;
                session.pack(out)?;
                // For requests only, and as usual.
                (1u32, 0u32).put(out)
            }
            Self::ExchangeId { verifier, id } => {
                42u32.pack(out)?;
                verifier.pack(out)?;
                pack_bytes(id, out)?;
                // Not about pNFS, not protected, and nothing about what we are.
                (0x0001_0000u32, 0u32).put(out)?;
                0u32.pack(out)
            }
            Self::CreateSession { client, number, limits } => {
                43u32.pack(out)?;
                client.pack(out)?;
                (*number, 0u32).put(out)?;
                limits.pack(out)?;
                // For callbacks. There are none, but servers insist on some room for them.
                Limits {
                    largest_request: 4096,
                    largest_response: 4096,
                    most_operations: 8,
                    most_requests: 1,
                }
                .pack(out)?;
                CALLBACK_PROGRAM.pack(out)?;
                // One way to log in for these, which is without.
                (1u32, 0u32).put(out)
            }
            Self::DestroySession(session) => {
                44u32.pack(out)?;
                session.pack(out)
            }
            Self::DestroyClient(client) => {
                57u32.pack(out)?;
                client.pack(out)
            }
            Self::ReclaimComplete => (58u32, 0u32).put(out),
        }
    }
}

trait Put {
    fn put(self, out: &mut Encoder) -> Result<()>;
}

impl Put for (u32, u32) {
    fn put(self, out: &mut Encoder) -> Result<()> {
        self.0.pack(out)?;
        self.1.pack(out)
    }
}

fn pack_bytes(data: &[u8], out: &mut Encoder) -> Result<()> {
    Opaque::borrowed(data).pack(out)
}

fn bytes(input: &mut Decoder) -> Result<Bytes> {
    Ok(Opaque::unpack(input)?.into_bytes())
}

/// A list of operations.
pub struct Request<'a> {
    pub minor: u32,
    pub sequence: Option<Sequence>,
    pub ops: &'a [Op<'a>],
}

impl Pack for Request<'_> {
    /// Only decides how much space there is to begin with.
    fn packed_size(&self) -> usize {
        512
    }

    fn pack(&self, out: &mut Encoder) -> Result<()> {
        pack_bytes(b"", out)?;
        self.minor.pack(out)?;
        (self.ops.len() as u32 + u32::from(self.sequence.is_some())).pack(out)?;
        if let Some(sequence) = &self.sequence {
            53u32.pack(out)?;
            sequence.session.pack(out)?;
            (sequence.number, sequence.slot).put(out)?;
            sequence.highest.pack(out)?;
            // Not asking the server to remember the answer.
            false.pack(out)?;
        }
        self.ops.iter().try_for_each(|op| op.pack(out))
    }
}

#[derive(Debug)]
pub struct Listed {
    pub cookie: u64,
    pub name: Bytes,
    pub attributes: Attributes,
}

/// What became of an operation that succeeded.
#[derive(Debug)]
pub enum Done {
    /// There is nothing more to say.
    Plain,
    Allowed(u32),
    Attributes(Box<Attributes>),
    Handle(Handle),
    Page {
        verifier: u64,
        entries: Vec<Listed>,
        is_end: bool,
    },
    Target(Bytes),
    Flavors(Vec<u32>),
    Opened {
        state: StateId,
        needs_confirmation: bool,
        delegation: Option<StateId>,
    },
    State(StateId),
    Data {
        is_end: bool,
        data: Opaque<'static>,
    },
    Written {
        count: u32,
        is_stable: bool,
        verifier: u64,
    },
    Committed(u64),
    Client {
        id: u64,
        verifier: u64,
    },
    Exchanged {
        client: u64,
        number: u32,
    },
    Session {
        id: SessionId,
        limits: Limits,
    },
    /// The highest slot that we should use.
    Sequence(u32),
}

#[derive(Debug)]
pub struct Reply {
    pub status: Status,
    /// Up to the one that failed, if any did.
    pub done: Vec<Done>,
}

impl Unpack for Reply {
    fn unpack(input: &mut Decoder) -> Result<Self> {
        let status = Status(u32::unpack(input)?);
        let _tag = bytes(input)?;
        let count = u32::unpack(input)?;
        let mut done = vec![];
        for _ in 0..count {
            let operation = u32::unpack(input)?;
            let result = Status(u32::unpack(input)?);
            if result != Status::OK {
                // Always the last one, so whatever else there is does not matter.
                return Ok(Self { status: result, done });
            }
            done.push(Done::unpack(operation, input)?);
        }
        Ok(Self { status, done })
    }
}

impl Done {
    fn unpack(operation: u32, input: &mut Decoder) -> Result<Self> {
        Ok(match operation {
            3 => {
                let _known = u32::unpack(input)?;
                Self::Allowed(u32::unpack(input)?)
            }
            4 | 20 => Self::State(StateId::unpack(input)?),
            5 => Self::Committed(u64::unpack(input)?),
            6 => {
                skip_change(input)?;
                Which::unpack(input)?;
                Self::Plain
            }
            9 => Self::Attributes(Box::new(Attributes::unpack(input)?)),
            10 => Self::Handle(bytes(input)?),
            11 | 28 => {
                skip_change(input)?;
                Self::Plain
            }
            // DELEGRETURN, LOOKUP, NVERIFY, PUTFH, PUTROOTFH, RENEW, SAVEFH, SETCLIENTID_CONFIRM, VERIFY,
            // DESTROY_SESSION, DESTROY_CLIENTID, RECLAIM_COMPLETE
            8 | 15 | 17 | 22 | 24 | 30 | 32 | 36 | 37 | 44 | 57 | 58 => Self::Plain,
            18 => {
                let state = StateId::unpack(input)?;
                skip_change(input)?;
                let flags = u32::unpack(input)?;
                Which::unpack(input)?;
                Self::Opened {
                    state,
                    needs_confirmation: flags & 2 != 0,
                    delegation: unpack_delegation(input)?,
                }
            }
            25 => Self::Data { is_end: bool::unpack(input)?, data: Opaque::unpack(input)? },
            26 => {
                let verifier = u64::unpack(input)?;
                let mut entries = vec![];
                while bool::unpack(input)? {
                    entries.push(Listed {
                        cookie: u64::unpack(input)?,
                        name: bytes(input)?,
                        attributes: Attributes::unpack(input)?,
                    });
                }
                Self::Page { verifier, entries, is_end: bool::unpack(input)? }
            }
            27 => Self::Target(bytes(input)?),
            29 => {
                skip_change(input)?;
                skip_change(input)?;
                Self::Plain
            }
            33 => {
                let mut flavors = vec![];
                for _ in 0..u32::unpack(input)? {
                    let flavor = u32::unpack(input)?;
                    if flavor == KERBEROS {
                        bytes(input)?;
                        u64::unpack(input)?;
                    }
                    flavors.push(flavor);
                }
                Self::Flavors(flavors)
            }
            34 => {
                Which::unpack(input)?;
                Self::Plain
            }
            35 => Self::Client { id: u64::unpack(input)?, verifier: u64::unpack(input)? },
            38 => Self::Written {
                count: u32::unpack(input)?,
                is_stable: u32::unpack(input)? != 0,
                verifier: u64::unpack(input)?,
            },
            41 => {
                SessionId::unpack(input)?;
                u64::unpack(input)?;
                Self::Plain
            }
            42 => {
                let client = u64::unpack(input)?;
                let number = u32::unpack(input)?;
                let _flags = u32::unpack(input)?;
                // We asked for no protection, so there cannot be any here.
                match u32::unpack(input)? {
                    0 => {}
                    protection => return Err(Error::InvalidEnumValue(protection)),
                }
                let _minor = u64::unpack(input)?;
                let (_major, _scope) = (bytes(input)?, bytes(input)?);
                for _ in 0..u32::unpack(input)? {
                    let (_domain, _name) = (bytes(input)?, bytes(input)?);
                    let _date = (u64::unpack(input)?, u32::unpack(input)?);
                }
                Self::Exchanged { client, number }
            }
            43 => {
                let id = SessionId::unpack(input)?;
                let _number_and_flags = u64::unpack(input)?;
                let limits = Limits::unpack(input)?;
                Limits::unpack(input)?;
                Self::Session { id, limits }
            }
            53 => {
                SessionId::unpack(input)?;
                let _number_and_slot = u64::unpack(input)?;
                let _highest = u32::unpack(input)?;
                let target = u32::unpack(input)?;
                let _flags = u32::unpack(input)?;
                Self::Sequence(target)
            }
            unknown => return Err(Error::InvalidEnumValue(unknown)),
        })
    }
}

/// RPCSEC_GSS, in a list of ways to log in.
pub const KERBEROS: u32 = 6;

fn unpack_path(input: &mut Decoder) -> Result<Vec<Bytes>> {
    (0..u32::unpack(input)?).map(|_| bytes(input)).collect()
}

/// How a folder was before and after, for those that keep copies.
fn skip_change(input: &mut Decoder) -> Result<()> {
    bool::unpack(input)?;
    u64::unpack(input)?;
    u64::unpack(input)?;
    Ok(())
}

fn unpack_delegation(input: &mut Decoder) -> Result<Option<StateId>> {
    let kind = u32::unpack(input)?;
    match kind {
        0 => return Ok(None),
        1 | 2 => {}
        3 => {
            // Why there is none. Two of the reasons come with more.
            if matches!(u32::unpack(input)?, 1 | 2) {
                bool::unpack(input)?;
            }
            return Ok(None);
        }
        unknown => return Err(Error::InvalidEnumValue(unknown)),
    }
    let state = StateId::unpack(input)?;
    let _is_recalled = bool::unpack(input)?;
    if kind == 2 {
        let _limit = (u32::unpack(input)?, u64::unpack(input)?);
    }
    // Who may open it without asking.
    for _ in 0..3 {
        u32::unpack(input)?;
    }
    bytes(input)?;
    Ok(Some(state))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packed(pack: impl FnOnce(&mut Encoder) -> Result<()>) -> Vec<u8> {
        use bytes::Buf;
        let mut out = Encoder::new(64);
        pack(&mut out).unwrap();
        let mut record = out.finish_record().unwrap();
        // Without the marker in front.
        record.copy_to_bytes(record.remaining()).slice(4..).to_vec()
    }

    #[test]
    fn requests_are_lists_of_operations() {
        let ops = [Op::Root, Op::Lookup(b"caf\xe9")];
        let request = Request { minor: 0, sequence: None, ops: &ops };
        let expected = [
            &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2][..],
            &[0, 0, 0, 24, 0, 0, 0, 15, 0, 0, 0, 4],
            b"caf\xe9",
        ];
        assert_eq!(packed(|out| request.pack(out)), expected.concat());
    }

    #[test]
    fn owners_are_sent_as_numbers() {
        let change = Change { size: None, mode: Some(0o640), owner: Some((1000, 5)) };
        let expected = [
            &[0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0x32, 0, 0, 0, 20][..],
            &[0, 0, 1, 0o240, 0, 0, 0, 4],
            b"1000",
            &[0, 0, 0, 1, b'5', 0, 0, 0],
        ];
        assert_eq!(packed(|out| change.pack(out)), expected.concat());
    }

    #[test]
    fn answers_end_where_something_failed() {
        let answer = packed(|out| {
            for number in [Status::NOENT.0, 0, 3, 24, 0, 27, 0] {
                number.pack(out)?;
            }
            pack_bytes(b"\xff", out)?;
            (15u32, Status::NOENT.0).put(out)
        });
        let reply = Reply::unpack(&mut Decoder::copying(answer)).unwrap();
        assert_eq!(reply.status, Status::NOENT);
        assert!(
            matches!(&reply.done[..], [Done::Plain, Done::Target(target)] if **target == *b"\xff")
        );
    }

    #[test]
    fn space_is_that_of_the_file_system() {
        // Numbers 42 and 44, both in the second word.
        assert_eq!(packed(|out| Which::SPACE.pack(out))[4..], [0, 0, 0, 0, 0, 0, 0x14, 0]);
        let answer = packed(|out| {
            Which::SPACE.pack(out)?;
            16u32.pack(out)?;
            3u64.pack(out)?;
            10u64.pack(out)
        });
        let found = Attributes::unpack(&mut Decoder::copying(answer)).unwrap();
        assert_eq!((found.space_available, found.space_total), (Some(3), Some(10)));
    }

    #[test]
    fn attributes_have_to_be_as_long_as_they_say() {
        let attributes = |length: u32| {
            let answer = packed(|out| {
                Which::new(&[attribute::SIZE, attribute::OWNER]).pack(out)?;
                length.pack(out)?;
                7u64.pack(out)?;
                pack_bytes(b"alice@example.com", out)
            });
            Attributes::unpack(&mut Decoder::copying(answer))
        };
        let found = attributes(32).unwrap();
        assert_eq!((found.size, &found.owner[..]), (7, &b"alice@example.com"[..]));
        assert!(attributes(28).is_err());
        assert!(attributes(4000).is_err());
    }
}
