//! Against a server of version 4 in this process, which keeps its files in memory and can be told to
//! misbehave.

mod common;

use std::{
    collections::HashMap,
    fs,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use common::noise;
use nfs3_server::{
    memfs::{MemFs, MemFsConfig},
    tcp::{Builder, NFSTcp},
};
use starport_core::{
    Connector, ErrorKind, Expect, Onto, Purpose, Session,
    nfs::{NfsConnector, NfsTarget},
    upload,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

const OK: u32 = 0;
const NOENT: u32 = 2;
const EXIST: u32 = 17;
const NOTSUPP: u32 = 10004;
const DELAY: u32 = 10008;
const SAME: u32 = 10009;
const EXPIRED: u32 = 10011;
const MINOR_VERS_MISMATCH: u32 = 10021;
const NOT_SAME: u32 = 10027;
const TOO_MANY_OPS: u32 = 10070;

const FILE: u32 = 1;
const FOLDER: u32 = 2;

const OPEN: u32 = 18;

struct Manner {
    /// The minor version, of which it has only one.
    minor: u32,
    lease: Duration,
    most_operations: u32,
    /// Who new files belong to.
    creator: &'static str,
    /// How often to be too busy to create a file.
    busy: usize,
    /// How much to take of the next write.
    next_write: Option<usize>,
    /// What to say about the size of files once they are open.
    size_once_open: Option<u64>,
    /// Another server for all other versions.
    other: Option<u16>,
    /// Closes the connection instead of answering the next request for another version.
    drops_other: bool,
}

impl Default for Manner {
    fn default() -> Self {
        Self {
            minor: 0,
            lease: Duration::from_secs(60),
            most_operations: 16,
            creator: "1000",
            busy: 0,
            next_write: None,
            size_once_open: None,
            other: None,
            drops_other: false,
        }
    }
}

struct Node {
    kind: u32,
    folder: u64,
    name: Vec<u8>,
    data: Vec<u8>,
    mode: u32,
    owner: String,
}

struct State {
    manner: Manner,
    /// The root is 1.
    nodes: HashMap<u64, Node>,
    next: u64,
    /// When it last heard of the client.
    renewed: Instant,
    /// How many files it was asked to create.
    creations: usize,
    largest_compound: u32,
}

#[derive(Clone)]
struct Server {
    port: u16,
    state: Arc<Mutex<State>>,
}

struct Input<'a>(&'a [u8]);

impl<'a> Input<'a> {
    fn take(&mut self, length: usize) -> &'a [u8] {
        let (taken, rest) = self.0.split_at(length);
        self.0 = rest;
        taken
    }

    fn u32(&mut self) -> u32 {
        u32::from_be_bytes(self.take(4).try_into().unwrap())
    }

    fn u64(&mut self) -> u64 {
        u64::from_be_bytes(self.take(8).try_into().unwrap())
    }

    fn bytes(&mut self) -> &'a [u8] {
        let length = self.u32() as usize;
        let data = self.take(length);
        self.take(length.next_multiple_of(4) - length);
        data
    }

    /// Which attributes, by number.
    fn which(&mut self) -> u64 {
        let words: Vec<_> = (0..self.u32()).map(|_| u64::from(self.u32())).collect();
        words.first().unwrap_or(&0) | words.get(1).unwrap_or(&0) << 32
    }

    /// Attributes to set: size, mode and owner.
    fn change(&mut self) -> (Option<u64>, Option<u32>, Option<String>) {
        let which = self.which();
        let mut values = Input(self.bytes());
        let has = |number: u32| which & (1 << number) != 0;
        let size = has(4).then(|| values.u64());
        let mode = has(33).then(|| values.u32());
        let owner = has(36).then(|| String::from_utf8(values.bytes().into()).unwrap());
        (size, mode, owner)
    }
}

#[derive(Default)]
struct Output(Vec<u8>);

impl Output {
    fn u32(&mut self, value: u32) -> &mut Self {
        self.0.extend(value.to_be_bytes());
        self
    }

    fn u64(&mut self, value: u64) -> &mut Self {
        self.0.extend(value.to_be_bytes());
        self
    }

    fn bytes(&mut self, data: &[u8]) -> &mut Self {
        self.u32(data.len() as u32);
        self.0.extend(data);
        self.0.resize(self.0.len().next_multiple_of(4), 0);
        self
    }

    fn which(&mut self, which: u64) -> &mut Self {
        self.u32(2).u32(which as u32).u32((which >> 32) as u32)
    }

    /// How a folder was before and after.
    fn change(&mut self) -> &mut Self {
        self.u32(0).u64(0).u64(0)
    }
}

impl State {
    fn child(&self, folder: u64, name: &[u8]) -> Option<u64> {
        let is_it = |node: &Node| node.folder == folder && node.name == name;
        self.nodes.iter().find(|(_, node)| is_it(node)).map(|(id, _)| *id)
    }

    fn add(&mut self, folder: u64, name: &[u8], kind: u32) -> u64 {
        let id = self.next;
        self.next += 1;
        let owner = self.manner.creator.into();
        let node = Node { kind, folder, name: name.into(), data: vec![], mode: 0o644, owner };
        self.nodes.insert(id, node);
        id
    }

    fn find(&self, path: &str) -> Option<u64> {
        let mut parts = path.split('/').filter(|part| !part.is_empty());
        parts.try_fold(1, |at, name| self.child(at, name.as_bytes()))
    }

    fn attributes(&self, id: u64, asked: u64, is_open: bool, out: &mut Output) {
        let node = &self.nodes[&id];
        let mut values = Output::default();
        let mut which = 0u64;
        for number in (0..64).filter(|number| asked & (1 << number) != 0) {
            match number {
                1 => values.u32(node.kind),
                4 => {
                    let lie = self.manner.size_once_open.filter(|_| is_open);
                    values.u64(lie.unwrap_or(node.data.len() as u64))
                }
                8 => values.u64(1).u64(1),
                10 => values.u32(self.manner.lease.as_secs() as u32),
                19 => values.bytes(&id.to_be_bytes()),
                30 | 31 => values.u64(256 * 1024),
                33 => values.u32(node.mode),
                36 => values.bytes(node.owner.as_bytes()),
                37 => values.bytes(b"users@example.org"),
                53 => values.u64(1_000_000_000).u32(0),
                _ => continue,
            };
            which |= 1 << number;
        }
        out.which(which).bytes(&values.0);
    }

    fn compound(&mut self, input: &mut Input<'_>) -> Vec<u8> {
        input.bytes();
        let minor = input.u32();
        let count = input.u32();
        self.largest_compound = self.largest_compound.max(count);
        let (mut current, mut saved, mut is_open) = (0, 0, false);
        let mut results = Output::default();
        let (mut status, mut done) = (OK, 0);
        if minor != self.manner.minor {
            status = MINOR_VERS_MISMATCH;
        } else {
            for _ in 0..count {
                let number = input.u32();
                let mut out = Output::default();
                status = if number == 53 && count > self.manner.most_operations {
                    TOO_MANY_OPS
                } else {
                    self.operate(number, input, (&mut current, &mut saved, &mut is_open), &mut out)
                };
                done += 1;
                results.u32(number).u32(status);
                if status != OK {
                    break;
                }
                results.0.extend(out.0);
            }
        }
        let mut reply = Output::default();
        reply.u32(status).bytes(b"").u32(done);
        reply.0.extend(results.0);
        reply.0
    }

    fn operate(
        &mut self,
        number: u32,
        input: &mut Input<'_>,
        (current, saved, is_open): (&mut u64, &mut u64, &mut bool),
        out: &mut Output,
    ) -> u32 {
        let is_forgotten = self.renewed.elapsed() > self.manner.lease;
        match number {
            // CLOSE
            4 => {
                input.u32();
                out.0.extend(input.take(16));
            }
            // COMMIT
            5 => {
                input.take(12);
                out.u64(7);
            }
            // GETATTR
            9 => {
                let which = input.which();
                self.attributes(*current, which, *is_open, out);
            }
            // GETFH
            10 => drop(out.bytes(&current.to_be_bytes())),
            // LOOKUP
            15 => match self.child(*current, input.bytes()) {
                Some(id) => *current = id,
                None => return NOENT,
            },
            // NVERIFY and VERIFY, which are only used to ask for folders
            17 | 37 => {
                input.which();
                input.bytes();
                match (self.nodes[current].kind == FOLDER, number) {
                    (true, 17) => return SAME,
                    (false, 37) => return NOT_SAME,
                    _ => {}
                }
            }
            OPEN => return self.open(input, current, is_open, out),
            // PUTFH
            22 => *current = u64::from_be_bytes(input.bytes().try_into().unwrap()),
            // PUTROOTFH
            24 => *current = 1,
            // READ
            25 => {
                input.take(16);
                let (offset, count) = (input.u64() as usize, input.u32() as usize);
                let data = &self.nodes[current].data;
                let end = (offset + count).min(data.len());
                let start = offset.min(end);
                out.u32((end == data.len()).into()).bytes(&data[start..end]);
            }
            // REMOVE
            28 => match self.child(*current, input.bytes()) {
                Some(id) => {
                    self.nodes.remove(&id);
                    out.change();
                }
                None => return NOENT,
            },
            // RENAME
            29 => {
                let (from, to) = (input.bytes(), input.bytes());
                let Some(id) = self.child(*saved, from) else { return NOENT };
                if let Some(old) = self.child(*current, to) {
                    self.nodes.remove(&old);
                }
                let node = self.nodes.get_mut(&id).unwrap();
                (node.folder, node.name) = (*current, to.into());
                out.change().change();
            }
            // RENEW
            30 => {
                input.u64();
                if is_forgotten {
                    return EXPIRED;
                }
                self.renewed = Instant::now();
            }
            // SAVEFH
            32 => *saved = *current,
            // SETATTR
            34 => {
                input.take(16);
                let (size, mode, owner) = input.change();
                let node = self.nodes.get_mut(current).unwrap();
                if let Some(size) = size {
                    node.data.resize(size as usize, 0);
                }
                node.mode = mode.unwrap_or(node.mode);
                node.owner = owner.unwrap_or(std::mem::take(&mut node.owner));
                out.which(0);
            }
            // SETCLIENTID
            35 => {
                input.u64();
                input.bytes();
                input.u32();
                input.bytes();
                input.bytes();
                input.u32();
                self.renewed = Instant::now();
                out.u64(1).u64(1);
            }
            // SETCLIENTID_CONFIRM
            36 => drop(input.take(16)),
            // WRITE
            38 => {
                input.take(16);
                let (offset, _stable) = (input.u64() as usize, input.u32());
                let data = input.bytes();
                if is_forgotten {
                    return EXPIRED;
                }
                let count = self.manner.next_write.take().unwrap_or(data.len()).min(data.len());
                let node = self.nodes.get_mut(current).unwrap();
                node.data.resize(node.data.len().max(offset + count), 0);
                node.data[offset..offset + count].copy_from_slice(&data[..count]);
                out.u32(count as u32).u32(2).u64(7);
            }
            // EXCHANGE_ID
            42 => {
                input.u64();
                input.bytes();
                input.take(12);
                self.renewed = Instant::now();
                out.u64(1).u32(1).u32(0).u32(0).u64(0).bytes(b"").bytes(b"").u32(0);
            }
            // CREATE_SESSION
            43 => {
                input.take(16);
                for channel in 0..2 {
                    input.take(24);
                    let extra = input.u32() as usize;
                    input.take(extra * 4);
                    if channel == 0 {
                        out.u64(1).u64(1).u64(0);
                    }
                    out.u32(0).u32(1 << 20).u32(1 << 20).u32(2048);
                    out.u32(self.manner.most_operations).u32(16).u32(0);
                }
                input.take(12);
            }
            // DESTROY_SESSION
            44 => drop(input.take(16)),
            // SEQUENCE
            53 => {
                let session = input.take(16);
                let (number, slot) = (input.u32(), input.u32());
                input.take(8);
                self.renewed = Instant::now();
                out.0.extend(session);
                out.u32(number).u32(slot).u32(15).u32(15).u32(0);
            }
            // DESTROY_CLIENTID
            57 => drop(input.u64()),
            // RECLAIM_COMPLETE
            58 => drop(input.u32()),
            _ => return NOTSUPP,
        }
        OK
    }

    fn open(
        &mut self,
        input: &mut Input<'_>,
        current: &mut u64,
        is_open: &mut bool,
        out: &mut Output,
    ) -> u32 {
        input.take(20);
        input.bytes();
        // Whether to create it, and whether it may be there already.
        let how = (input.u32() == 1).then(|| (input.u32() == 1, input.change()));
        let existing = match input.u32() {
            0 => {
                let name = input.bytes();
                let existing = self.child(*current, name);
                if let Some((is_new, (size, mode, _))) = how {
                    self.creations += 1;
                    if self.manner.busy > 0 {
                        self.manner.busy -= 1;
                        return DELAY;
                    }
                    if is_new && existing.is_some() {
                        return EXIST;
                    }
                    let id = existing.unwrap_or_else(|| self.add(*current, name, FILE));
                    let node = self.nodes.get_mut(&id).unwrap();
                    if size == Some(0) {
                        node.data.clear();
                    }
                    node.mode = mode.unwrap_or(node.mode);
                    Some(id)
                } else {
                    existing
                }
            }
            4 => Some(*current),
            _ => return NOTSUPP,
        };
        let Some(id) = existing else { return NOENT };
        (*current, *is_open) = (id, true);
        self.renewed = Instant::now();
        // The state, nothing to confirm, and no delegation.
        out.u32(1).u32(1).u64(id).change().u32(0).which(0).u32(0);
        OK
    }
}

async fn read_record(stream: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    let mut record = vec![];
    loop {
        let marker = stream.read_u32().await?;
        let start = record.len();
        record.resize(start + (marker & 0x7fff_ffff) as usize, 0);
        stream.read_exact(&mut record[start..]).await?;
        if marker >> 31 == 1 {
            return Ok(record);
        }
    }
}

async fn write_record(stream: &mut TcpStream, record: &[u8]) -> std::io::Result<()> {
    let mut whole = (record.len() as u32 | 1 << 31).to_be_bytes().to_vec();
    whole.extend(record);
    stream.write_all(&whole).await
}

impl Server {
    async fn start(manner: Manner, files: &[(&str, &str, &[u8])]) -> Self {
        let mut state = State {
            manner,
            nodes: HashMap::new(),
            next: 1,
            renewed: Instant::now(),
            creations: 0,
            largest_compound: 0,
        };
        // In no folder, not even itself.
        state.add(0, b"", FOLDER);
        for (path, owner, data) in files {
            let mut at = 1;
            let mut parts = path.split('/').filter(|part| !part.is_empty()).peekable();
            while let Some(name) = parts.next() {
                let kind = if parts.peek().is_some() { FOLDER } else { FILE };
                let known = state.child(at, name.as_bytes());
                at = known.unwrap_or_else(|| state.add(at, name.as_bytes(), kind));
            }
            let node = state.nodes.get_mut(&at).unwrap();
            (node.owner, node.data) = ((*owner).into(), data.to_vec());
        }
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = Self { port, state: Arc::new(Mutex::new(state)) };
        let serving = server.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let server = serving.clone();
                tokio::spawn(async move { server.serve(stream).await });
            }
        });
        server
    }

    /// Until the connection ends.
    async fn serve(&self, mut stream: TcpStream) -> std::io::Result<()> {
        let mut upstream = None;
        loop {
            let record = read_record(&mut stream).await?;
            let mut input = Input(&record);
            let id = input.u32();
            let (_call, _rpc) = (input.u32(), input.u32());
            let (program, version, procedure) = (input.u32(), input.u32(), input.u32());
            for _ in 0..2 {
                input.u32();
                input.bytes();
            }
            let mut reply = Output::default();
            reply.u32(id).u32(1).u32(0).u32(0).u32(0);
            if (program, version) == (100_003, 4) {
                reply.u32(0);
                if procedure == 1 {
                    let answer = self.state.lock().unwrap().compound(&mut input);
                    reply.0.extend(answer);
                }
            } else {
                let (other, is_dropped) = {
                    let manner = &mut self.state.lock().unwrap().manner;
                    (manner.other, std::mem::take(&mut manner.drops_other))
                };
                if is_dropped {
                    return Ok(());
                }
                match other {
                    Some(port) => {
                        let upstream = match &mut upstream {
                            Some(upstream) => upstream,
                            none => none.insert(TcpStream::connect(("127.0.0.1", port)).await?),
                        };
                        write_record(upstream, &record).await?;
                        reply.0 = read_record(upstream).await?;
                    }
                    // Another version, or no such program.
                    None if program == 100_003 => drop(reply.u32(2).u32(4).u32(4)),
                    None => drop(reply.u32(1)),
                }
            }
            write_record(&mut stream, &reply.0).await?;
        }
    }

    fn connector(&self) -> NfsConnector {
        let target =
            NfsTarget { host: "127.0.0.1".into(), port: Some(self.port), ..Default::default() };
        NfsConnector::new(target)
    }

    fn data(&self, path: &str) -> Option<Vec<u8>> {
        let state = self.state.lock().unwrap();
        state.find(path).map(|id| state.nodes[&id].data.clone())
    }

    /// How many files and folders there are, besides the root.
    fn count(&self) -> usize {
        self.state.lock().unwrap().nodes.len() - 1
    }
}

/// Paths may lead elsewhere in the other version.
#[tokio::test]
async fn a_dropped_connection_does_not_change_the_version() {
    let mut config = MemFsConfig::default();
    config.add_file("/three", b"3".to_vec());
    let three = Builder::new().filesystem(MemFs::new(config).unwrap()).export_name("/");
    let three = three.bind((std::net::Ipv4Addr::LOCALHOST, 0).into()).await.unwrap();
    let manner = Manner { other: Some(three.get_listen_port()), ..Manner::default() };
    tokio::spawn(async move { three.handle_forever().await });
    let server = Server::start(manner, &[("/four", "1000", b"4")]).await;

    let connector = server.connector();
    let mut remote = connector.open(Purpose::Browsing).await.unwrap();
    remote.stat(&"/three".into()).await.unwrap();
    connector.suspect();
    server.state.lock().unwrap().manner.drops_other = true;
    let error = connector.open(Purpose::Browsing).await.err().expect("used another version");
    assert!(error.is_transient(), "{error}");
    let mut remote = connector.open(Purpose::Browsing).await.unwrap();
    remote.stat(&"/three".into()).await.unwrap();
    assert_eq!(remote.stat(&"/four".into()).await.unwrap_err().kind, ErrorKind::NotFound);
}

#[tokio::test]
async fn replacing_a_file_keeps_owners_that_have_names() {
    for (creator, is_same_file) in [("bob@example.org", true), ("alice@example.org", false)] {
        let manner = Manner { creator, ..Manner::default() };
        let server = Server::start(manner, &[("/file", "alice@example.org", b"old")]).await;
        let before = server.state.lock().unwrap().find("/file");
        let session = Session::new(server.connector(), 2);
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("file");
        fs::write(&local, "new contents").unwrap();
        upload(&session, &local, &"/file".into(), Expect::Anything, |_| {}).await.unwrap();
        assert_eq!(server.data("/file").unwrap(), b"new contents");
        assert_eq!(server.count(), 1, "left something behind");
        let state = server.state.lock().unwrap();
        let after = state.find("/file");
        assert_eq!(state.nodes[&after.unwrap()].owner, "alice@example.org");
        // In place only if it has to be.
        assert_eq!(before == after, is_same_file, "{creator}");
    }
}

#[tokio::test]
async fn nothing_is_created_once_nobody_waits_for_it() {
    for minor in [0, 1] {
        let manner = Manner { minor, busy: 1, ..Manner::default() };
        let server = Server::start(manner, &[]).await;
        let mut remote = server.connector().open(Purpose::Transfers).await.unwrap();
        let path = "/file".into();
        let write = remote.write(&path, 0);
        assert!(tokio::time::timeout(Duration::from_millis(150), write).await.is_err());
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(server.state.lock().unwrap().creations, 1, "4.{minor}");
        assert_eq!(server.count(), 0, "4.{minor}");
        // Whoever does wait gets it.
        server.state.lock().unwrap().manner.busy = 1;
        remote.write(&path, 0).await.unwrap().finish().await.unwrap();
        assert_eq!(server.count(), 1, "4.{minor}");
    }
}

#[tokio::test]
async fn short_leases_are_renewed_from_the_start() {
    let manner = Manner { lease: Duration::from_secs(3), ..Manner::default() };
    let server = Server::start(manner, &[]).await;
    let mut remote = server.connector().open(Purpose::Transfers).await.unwrap();
    let mut writer = remote.write(&"/file".into(), 0).await.unwrap();
    writer.write_all(b"one ").await.unwrap();
    writer.flush().await.unwrap();
    tokio::time::sleep(Duration::from_secs(5)).await;
    writer.write_all(b"two").await.unwrap();
    writer.finish().await.unwrap();
    assert_eq!(server.data("/file").unwrap(), b"one two");
}

#[tokio::test]
async fn small_files_may_have_grown_once_they_are_open() {
    let data = noise(256 * 1024);
    let manner = Manner { size_once_open: Some(4 << 30), ..Manner::default() };
    let server = Server::start(manner, &[("/file", "1000", &data)]).await;
    let bulk = server.connector().open_bulk().await.unwrap().unwrap();
    let error = bulk.read_small(&"/file".into(), None).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::RemoteChanged, "{error}");
    server.state.lock().unwrap().manner.size_once_open = None;
    assert!(bulk.read_small(&"/file".into(), None).await.unwrap() == data);
}

#[tokio::test]
async fn deep_paths_take_no_more_steps_than_the_server_allows() {
    let path = "/a/b/c/d/e/f/g/h";
    for most_operations in [6, 7, 8, 16] {
        let manner = Manner { minor: 1, most_operations, ..Manner::default() };
        let server = Server::start(manner, &[(path, "1000", b"deep")]).await;
        let mut remote = server.connector().open(Purpose::Browsing).await.unwrap();
        assert_eq!(remote.stat(&path.into()).await.unwrap().size, Some(4));
        let error = remote.stat(&"/a/b/c/d/e/x/y".into()).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::NotFound, "{error}");
        let largest = server.state.lock().unwrap().largest_compound;
        assert!(largest <= most_operations, "{largest} of {most_operations}");
    }
}

#[tokio::test]
async fn small_files_are_replaced_although_the_server_takes_less_at_once() {
    let server = Server::start(Manner::default(), &[("/file", "1000", b"old")]).await;
    let bulk = server.connector().open_bulk().await.unwrap().unwrap();
    for (path, onto) in [("/file", Onto::Anything), ("/new", Onto::Nothing)] {
        server.state.lock().unwrap().manner.next_write = Some(1);
        assert!(bulk.write_small(&path.into(), b"fresh", onto).await.unwrap());
        assert_eq!(server.data(path).unwrap(), b"fresh");
    }
    assert_eq!(server.count(), 2, "left something behind");
}
