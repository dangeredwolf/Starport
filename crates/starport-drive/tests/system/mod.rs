//! The other side of NFS: what macOS does, in a form that tests can use anywhere.
#![allow(dead_code)]

use std::{fs, os::unix::fs::MetadataExt, time::Duration};

use starport_drive::Drive;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
};

pub const IS_FOLDER: u32 = 21;
pub const TOO_SMALL: u32 = 10_005;
pub const LATER: u32 = 10_008;
pub const MISSING: u32 = 2;
pub const EXISTS: u32 = 17;
pub const REFUSED: u32 = 13;
pub const NOT_EMPTY: u32 = 66;
pub const STALE: u32 = 70;
pub const UNSUPPORTED: u32 = 10_004;

pub type Handle = Vec<u8>;

pub struct System {
    pub socket: std::path::PathBuf,
    pub root: Handle,
    pub user: u32,
}

#[derive(Default)]
pub struct Message(Vec<u8>);

impl Message {
    pub fn u32(mut self, value: u32) -> Self {
        self.0.extend(value.to_be_bytes());
        self
    }
    pub fn u64(mut self, value: u64) -> Self {
        self.0.extend(value.to_be_bytes());
        self
    }
    pub fn bytes(mut self, bytes: &[u8]) -> Self {
        self = self.u32(bytes.len() as u32);
        self.0.extend(bytes);
        self.0.resize(self.0.len().next_multiple_of(4), 0);
        self
    }
    /// The mode and the size of a file, if they should be different.
    pub fn changes(self, mode: Option<u32>, size: Option<u64>) -> Self {
        let with_mode = match mode {
            Some(mode) => self.u32(1).u32(mode),
            None => self.u32(0),
        };
        let with_size = match size {
            Some(size) => with_mode.u32(0).u32(0).u32(1).u64(size),
            None => with_mode.u32(0).u32(0).u32(0),
        };
        with_size.u32(0).u32(0)
    }
}

pub struct Reply(Vec<u8>, usize);

impl Reply {
    pub fn u32(&mut self) -> u32 {
        self.1 += 4;
        u32::from_be_bytes(self.0[self.1 - 4..self.1].try_into().unwrap())
    }
    pub fn u64(&mut self) -> u64 {
        (u64::from(self.u32()) << 32) | u64::from(self.u32())
    }
    pub fn bytes(&mut self) -> Vec<u8> {
        let length = self.u32() as usize;
        let start = self.1;
        self.1 += length.next_multiple_of(4);
        self.0[start..start + length].to_vec()
    }
    pub fn attributes(&mut self) -> Attributes {
        let (kind, mode) = (self.u32(), self.u32());
        self.1 += 12;
        let size = self.u64();
        self.1 += 8 + 8 + 8;
        let id = self.u64();
        self.1 += 8;
        let modified = (self.u32(), self.u32());
        self.1 += 8;
        Attributes { kind, mode, size, id, modified }
    }
    pub fn maybe(&mut self) -> Option<Attributes> {
        (self.u32() == 1).then(|| self.attributes())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Attributes {
    pub kind: u32,
    pub mode: u32,
    pub size: u64,
    pub id: u64,
    pub modified: (u32, u32),
}

impl System {
    pub async fn new(drive: &Drive) -> Self {
        let (socket, root) = drive.address().await;
        let user = fs::metadata(std::env::temp_dir()).unwrap().uid();
        Self { socket, root, user }
    }

    /// Asks again as long as it is told to, like the system does.
    pub async fn call(&self, procedure: u32, question: Message) -> (u32, Reply) {
        for _ in 0..200 {
            let mut reply = self.ask(procedure, &question).await.expect("an answer");
            let status = reply.u32();
            if status != LATER {
                return (status, reply);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("it was never the right time for {procedure}");
    }

    /// Always over a new connection, which is not how the system does it, but simpler. `None` if the
    /// answer is that we are not allowed to ask.
    pub async fn ask(&self, procedure: u32, question: &Message) -> Option<Reply> {
        let user = Message::default().u32(0).bytes(b"mac").u32(self.user).u32(20).u32(0);
        let call = Message::default().u32(7).u32(0).u32(2).u32(100_003).u32(3).u32(procedure);
        let mut call = call.u32(1).bytes(&user.0).u32(0).u32(0);
        call.0.extend(&question.0);
        let mut stream = UnixStream::connect(&self.socket).await.unwrap();
        // In two parts, which is allowed.
        let (first, second) = call.0.split_at(40);
        stream.write_u32(first.len() as u32).await.unwrap();
        stream.write_all(first).await.unwrap();
        stream.write_u32(second.len() as u32 | 1 << 31).await.unwrap();
        stream.write_all(second).await.unwrap();
        let started = std::time::Instant::now();
        let length = stream.read_u32().await.unwrap() & !(1 << 31);
        assert!(started.elapsed() < Duration::from_secs(5), "the system would have given up");
        let mut reply = vec![0; length as usize];
        stream.read_exact(&mut reply).await.unwrap();
        let mut reply = Reply(reply, 0);
        assert_eq!((reply.u32(), reply.u32()), (7, 1));
        if reply.u32() != 0 {
            return None;
        }
        assert_eq!((reply.u32(), reply.u32(), reply.u32()), (0, 0, 0));
        Some(reply)
    }

    pub async fn find(&self, folder: &Handle, name: &str) -> Result<(Handle, Attributes), u32> {
        let (status, mut reply) =
            self.call(3, Message::default().bytes(folder).bytes(name.as_bytes())).await;
        if status != 0 {
            return Err(status);
        }
        Ok((reply.bytes(), reply.maybe().unwrap()))
    }

    /// By a path from the root.
    pub async fn at(&self, path: &str) -> Handle {
        let mut at = self.root.clone();
        for name in path.split('/') {
            at = self.find(&at, name).await.unwrap_or_else(|code| panic!("{name}: {code}")).0;
        }
        at
    }

    pub async fn attributes(&self, file: &Handle) -> Result<Attributes, u32> {
        let (status, mut reply) = self.call(1, Message::default().bytes(file)).await;
        if status == 0 { Ok(reply.attributes()) } else { Err(status) }
    }

    /// In small portions.
    pub async fn list(&self, folder: &Handle) -> Vec<String> {
        let (mut names, mut after) = (Vec::new(), 0);
        loop {
            let question = Message::default().bytes(folder).u64(after).u64(0).u32(512).u32(1024);
            let (status, mut reply) = self.call(17, question).await;
            assert_eq!(status, 0);
            reply.maybe().unwrap();
            reply.u64();
            while reply.u32() == 1 {
                let id = reply.u64();
                names.push(String::from_utf8(reply.bytes()).unwrap());
                after = reply.u64();
                assert!(reply.maybe().is_none_or(|attributes| attributes.id == id));
                assert_eq!(reply.u32(), 1);
                reply.bytes();
            }
            if reply.u32() == 1 {
                break;
            }
        }
        assert_eq!(names[..2], [".", ".."]);
        let mut names = names.split_off(2);
        names.sort();
        names
    }

    pub async fn read(
        &self,
        file: &Handle,
        offset: u64,
        count: u32,
    ) -> Result<(Vec<u8>, bool), u32> {
        let question = Message::default().bytes(file).u64(offset).u32(count);
        let (status, mut reply) = self.call(6, question).await;
        if status != 0 {
            return Err(status);
        }
        reply.maybe();
        let (count, is_end) = (reply.u32(), reply.u32() == 1);
        let data = reply.bytes();
        assert_eq!(data.len(), count as usize);
        Ok((data, is_end))
    }

    pub async fn read_all(&self, file: &Handle) -> Vec<u8> {
        let mut all = Vec::new();
        loop {
            let (data, is_end) = self.read(file, all.len() as u64, 131_072).await.unwrap();
            all.extend(data);
            if is_end {
                return all;
            }
        }
    }

    pub async fn create(&self, folder: &Handle, name: &str, mode: u32) -> Result<Handle, u32> {
        let question = Message::default().bytes(folder).bytes(name.as_bytes());
        let (status, mut reply) = self.call(8, question.u32(1).changes(Some(mode), None)).await;
        if status != 0 {
            return Err(status);
        }
        assert_eq!(reply.u32(), 1);
        Ok(reply.bytes())
    }

    /// Fine with what is there already.
    pub async fn create_any(&self, folder: &Handle, name: &str) -> u32 {
        let question = Message::default().bytes(folder).bytes(name.as_bytes());
        self.call(8, question.u32(0).changes(None, None)).await.0
    }

    pub async fn write(&self, file: &Handle, offset: u64, data: &[u8]) -> u32 {
        let question = Message::default().bytes(file).u64(offset).u32(data.len() as u32).u32(0);
        self.call(7, question.bytes(data)).await.0
    }

    pub async fn close(&self, file: &Handle) {
        let (status, _) = self.call(21, Message::default().bytes(file).u64(0).u32(0)).await;
        assert_eq!(status, 0);
    }

    pub async fn change(&self, file: &Handle, mode: Option<u32>, size: Option<u64>) -> u32 {
        let question = Message::default().bytes(file).changes(mode, size).u32(0);
        self.call(2, question).await.0
    }

    /// Like copying something there.
    pub async fn save(&self, folder: &Handle, name: &str, content: &[u8]) -> Handle {
        let file = self.create(folder, name, 0o644).await.unwrap();
        for (index, chunk) in content.chunks(100_000).enumerate() {
            assert_eq!(self.write(&file, index as u64 * 100_000, chunk).await, 0);
        }
        self.close(&file).await;
        file
    }

    pub async fn make_folder(&self, folder: &Handle, name: &str) -> Result<Handle, u32> {
        let question = Message::default().bytes(folder).bytes(name.as_bytes());
        let (status, mut reply) = self.call(9, question.changes(Some(0o755), None)).await;
        if status != 0 {
            return Err(status);
        }
        assert_eq!(reply.u32(), 1);
        Ok(reply.bytes())
    }

    pub async fn symlink(&self, folder: &Handle, name: &str, target: &str) -> Result<Handle, u32> {
        let question = Message::default().bytes(folder).bytes(name.as_bytes()).changes(None, None);
        let (status, mut reply) = self.call(10, question.bytes(target.as_bytes())).await;
        if status != 0 {
            return Err(status);
        }
        assert_eq!(reply.u32(), 1);
        Ok(reply.bytes())
    }

    pub async fn remove(&self, folder: &Handle, name: &str) -> u32 {
        self.call(12, Message::default().bytes(folder).bytes(name.as_bytes())).await.0
    }

    pub async fn remove_folder(&self, folder: &Handle, name: &str) -> u32 {
        self.call(13, Message::default().bytes(folder).bytes(name.as_bytes())).await.0
    }

    pub async fn rename(&self, from: (&Handle, &str), to: (&Handle, &str)) -> u32 {
        let question = Message::default().bytes(from.0).bytes(from.1.as_bytes());
        self.call(14, question.bytes(to.0).bytes(to.1.as_bytes())).await.0
    }

    pub async fn target(&self, link: &Handle) -> String {
        let (status, mut reply) = self.call(5, Message::default().bytes(link)).await;
        assert_eq!(status, 0);
        reply.maybe();
        String::from_utf8(reply.bytes()).unwrap()
    }
}
