//! Where the files and folders of a vault are on the server.
//!
//! Each folder has an ID, and what is in it is in a folder whose name is made from that ID. All of these are
//! next to each other in `d`, so the server cannot tell which folder is in which other one. In there:
//!
//! - `NAME.c9r` is a file with that encrypted name,
//! - `NAME.c9r/dir.c9r` has the ID of a folder,
//! - `NAME.c9r/symlink.c9r` has the encrypted target of a link,
//! - `HASH.c9s/` stands for a name that is too long, which is in `name.c9s` in there. If it is that of a
//!   file, that is in `contents.c9r`. For folders and links it is as above.
//! - `dirid.c9r` has the ID of the folder itself, to recover from lost files. Nothing else needs it.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
    time::{Duration, Instant, SystemTime},
};

use async_trait::async_trait;
use data_encoding::{BASE32, BASE64URL};
use sha1::{Digest, Sha1};
use starport_text::text;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{
    DECRYPTED,
    config::{Opened, new_id},
    crypt::{Header, Keys, Tampered},
};
use crate::{
    BulkRemote, Entry, EntryKind, Error, ErrorKind, Expect, Metadata, Onto, Remote, RemotePath,
    Result,
};

const FOLDER: &str = "dir.c9r";
const LINK: &str = "symlink.c9r";
const CONTENTS: &str = "contents.c9r";
const LONG_NAME: &str = "name.c9s";
const BACKUP_ID: &str = "dirid.c9r";
const SHORT: &str = ".c9r";
const LONG: &str = ".c9s";
/// These files only have an ID, a name, or where a link leads.
const SMALL: u64 = 64 * 1024;
/// Somebody else may replace a folder with another one of the same name. That gets a new ID, and this is for
/// how long we may go on using the old one.
const REMEMBER: Duration = Duration::from_secs(20);
/// How many files to remember the beginning of.
const HEADERS: usize = 1024;
/// As on Linux.
const LINKS_IN_A_ROW: usize = 40;
/// What systems leave in folders that they have looked at.
const LITTER: [&str; 3] = [".DS_Store", "Thumbs.db", "desktop.ini"];
/// Where devices from Synology keep previews and the like, next to whatever they are of.
const SYNOLOGY: &str = "@eaDir";

/// The few things that vaults need of a server, however it is talked to. All of them are about what is really
/// there.
#[async_trait]
pub trait Raw: Send {
    fn is_object_storage(&self, path: &RemotePath) -> bool;
    async fn list(&mut self, dir: &RemotePath) -> Result<Vec<Entry>>;
    async fn stat(&mut self, path: &RemotePath) -> Result<Metadata>;
    /// Only for small files.
    async fn get(&mut self, path: &RemotePath) -> Result<Vec<u8>>;
    /// The same. Replaces what is there.
    async fn put(&mut self, path: &RemotePath, data: &[u8]) -> Result<()>;
    async fn make_dir(&mut self, path: &RemotePath) -> Result<()>;
    async fn remove_file(&mut self, path: &RemotePath) -> Result<()>;
    async fn remove_dir(&mut self, path: &RemotePath) -> Result<()>;
}

/// Some servers also list the folder and the one that it is in.
fn without_itself(mut entries: Vec<Entry>) -> Vec<Entry> {
    entries.retain(|entry| !matches!(entry.name.as_slice(), b"." | b".."));
    entries
}

/// One thing after another.
pub struct Single<'a>(pub &'a mut dyn Remote);

/// Many at once, each with one of these.
#[derive(Clone)]
pub struct Many(pub Arc<dyn BulkRemote>);

#[async_trait]
impl Raw for Single<'_> {
    fn is_object_storage(&self, _: &RemotePath) -> bool {
        self.0.capabilities().is_object_storage
    }
    async fn list(&mut self, dir: &RemotePath) -> Result<Vec<Entry>> {
        self.0.list(dir).await.map(without_itself)
    }
    async fn stat(&mut self, path: &RemotePath) -> Result<Metadata> {
        self.0.stat(path).await
    }
    async fn get(&mut self, path: &RemotePath) -> Result<Vec<u8>> {
        let mut reader = self.0.read(path, 0).await?;
        let mut data = Vec::new();
        let read = (&mut reader).take(SMALL + 1).read_to_end(&mut data).await;
        read.map_err(|error| reader.explain(error))?;
        if data.len() as u64 > SMALL {
            reader.abandon().await;
            // The connection may not be good for anything else.
            return Err(Error::lost(text!("{path} is larger than {limit} bytes", limit = SMALL)));
        }
        reader.finish().await?;
        Ok(data)
    }
    async fn put(&mut self, path: &RemotePath, data: &[u8]) -> Result<()> {
        let size = data.len() as u64;
        let mut writer = match self.0.capabilities().stores_whole_files {
            true => self.0.store(path, size, Expect::Anything, &mut None).await?,
            false => self.0.write_sized(path, 0, size).await?,
        };
        writer.write_all(data).await.map_err(|error| writer.explain(error))?;
        writer.finish().await
    }
    async fn make_dir(&mut self, path: &RemotePath) -> Result<()> {
        self.0.make_dir(path).await
    }
    async fn remove_file(&mut self, path: &RemotePath) -> Result<()> {
        self.0.remove_file(path).await
    }
    async fn remove_dir(&mut self, path: &RemotePath) -> Result<()> {
        self.0.remove_dir(path).await
    }
}

#[async_trait]
impl Raw for Many {
    fn is_object_storage(&self, path: &RemotePath) -> bool {
        self.0.is_object_storage(path)
    }
    async fn list(&mut self, dir: &RemotePath) -> Result<Vec<Entry>> {
        let mut entries = Vec::new();
        self.0.list_stream(dir, &mut |batch| entries.extend(batch)).await?;
        Ok(without_itself(entries))
    }
    async fn stat(&mut self, path: &RemotePath) -> Result<Metadata> {
        self.0.stat(path).await
    }
    async fn get(&mut self, path: &RemotePath) -> Result<Vec<u8>> {
        self.0.read_small(path, None).await
    }
    async fn put(&mut self, path: &RemotePath, data: &[u8]) -> Result<()> {
        match self.0.write_small(path, data, Onto::FreshFolder).await? {
            true => Ok(()),
            false => Err(Error::already_exists(path)),
        }
    }
    async fn make_dir(&mut self, path: &RemotePath) -> Result<()> {
        self.0.make_dir(path).await
    }
    async fn remove_file(&mut self, path: &RemotePath) -> Result<()> {
        self.0.remove_file(path).await
    }
    async fn remove_dir(&mut self, path: &RemotePath) -> Result<()> {
        self.0.remove_dir(path).await
    }
}

/// An open vault.
pub struct Vault {
    /// Where its files are.
    folder: RemotePath,
    pub keys: Keys,
    longest_name: usize,
    /// By where the server has them.
    known: Mutex<HashMap<RemotePath, Known>>,
    /// Long names by what stands for them. These cannot change.
    names: Mutex<HashMap<String, String>>,
    headers: Mutex<HashMap<RemotePath, Arc<Header>>>,
    /// Stays that way. Opening the vault again makes another one of these.
    is_locked: Arc<AtomicBool>,
}

#[derive(Clone)]
struct Known {
    what: What,
    since: Instant,
    /// Of the folder on the server, if a listing has said so.
    modified: Option<SystemTime>,
}

/// What a folder on the server that stands for something else is there for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum What {
    /// With its ID.
    Folder(String),
    /// With its target.
    Link(String),
    File,
}

impl What {
    pub fn kind(&self) -> EntryKind {
        match self {
            Self::Folder(_) => EntryKind::Directory,
            Self::Link(_) => EntryKind::Symlink,
            Self::File => EntryKind::File,
        }
    }
}

/// Something in a vault, which may or may not be there.
#[derive(Debug, Clone)]
pub struct Node {
    /// On the server.
    pub place: RemotePath,
    /// The whole encrypted name, if it is too long for a server.
    long: Option<String>,
}

impl Node {
    /// Where the file is, if this is one.
    pub fn contents(&self) -> RemotePath {
        match self.long {
            Some(_) => self.place.join(CONTENTS),
            None => self.place.clone(),
        }
    }

    pub fn is_long(&self) -> bool {
        self.long.is_some()
    }

    /// The file that says what this is.
    pub fn sign(&self, kind: EntryKind) -> RemotePath {
        match kind {
            EntryKind::Directory => self.place.join(FOLDER),
            EntryKind::Symlink => self.place.join(LINK),
            _ => self.contents(),
        }
    }
}

/// Where something in a vault is.
pub enum Spot {
    Top,
    Node(Node),
}

/// `None` for what is not there.
pub fn found<T>(result: Result<T>) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// It being there already is fine.
fn made(result: Result<()>) -> Result<()> {
    match result {
        Err(error) if error.kind == ErrorKind::AlreadyExists => Ok(()),
        result => result,
    }
}

fn is_gone(result: Result<()>) -> Result<()> {
    found(result).map(|_| ())
}

pub fn damaged(path: impl std::fmt::Display) -> Error {
    Error::new(
        ErrorKind::Server,
        text!("{path} cannot be decrypted, so it was damaged or somebody has tampered with it"),
    )
}

/// Something that cannot be done to a vault as a whole.
pub fn whole_vault() -> Error {
    Error::new(
        ErrorKind::Unsupported,
        text!("this stands for the whole vault. To move or delete that, do so with its folder"),
    )
}

impl Vault {
    pub fn new(folder: RemotePath, Opened { keys, longest_name }: Opened) -> Self {
        Self {
            folder,
            keys,
            longest_name,
            known: Mutex::default(),
            names: Mutex::default(),
            headers: Mutex::default(),
            is_locked: Arc::default(),
        }
    }

    pub fn lock(&self) {
        self.is_locked.store(true, SeqCst);
    }

    /// Locking either of them then locks both.
    pub fn lock_with(&mut self, other: &Self) {
        self.is_locked = other.is_locked.clone();
    }

    /// Fails once it was locked. For what goes on for longer, before handing out anything decrypted.
    pub fn check_open(&self) -> Result<()> {
        match self.is_locked.load(SeqCst) {
            true => Err(super::locked(&self.folder)),
            false => Ok(()),
        }
    }

    /// Where something in it is as far as everybody else is concerned.
    pub fn path(&self, parts: &[Vec<u8>]) -> RemotePath {
        parts.iter().fold(self.folder.join(DECRYPTED), |path, part| path.join(part))
    }

    /// Replaces places on the server in a message by what the user knows.
    pub fn explain(&self, path: &RemotePath, mut error: Error) -> Error {
        let hidden = format!("{}/", self.folder.join("d"));
        let is_hash = |text: &str| {
            // As in `AB/CDEFGHIJKLMNOPQRSTUVWXYZ234567`.
            let text = text.as_bytes();
            text.len() >= 33
                && text[2] == b'/'
                && BASE32.decode(&[&text[..2], &text[3..33]].concat()).is_ok()
        };
        let mut message = String::new();
        let mut rest = error.message.as_str();
        while let Some(start) = rest.find(&hidden) {
            let (before, place) = rest.split_at(start);
            message += before;
            if !is_hash(&place[hidden.len()..]) {
                message += &hidden;
                rest = &place[hidden.len()..];
                continue;
            }
            message += &path.to_string();
            // Encrypted names have none of these.
            let end = place.find([':', ' ', ',', ';', ')', '"', '\u{201d}']);
            rest = &place[end.unwrap_or(place.len())..];
        }
        message += rest;
        error.message = message;
        error
    }

    // Names

    /// What is in the folder with this ID.
    pub fn inside(&self, id: &str) -> RemotePath {
        let (first, rest) = self.keys.folder_place(id);
        self.folder.join("d").join(first).join(rest)
    }

    pub fn node(&self, folder: &str, name: &[u8]) -> Result<Node> {
        let name = std::str::from_utf8(name).map_err(|_| {
            let name = String::from_utf8_lossy(name).into_owned();
            Error::new(
                ErrorKind::InvalidInput,
                text!("{name}: names in a vault have to be valid Unicode"),
            )
        })?;
        let sealed = self.keys.seal_name(folder, name) + SHORT;
        let inside = self.inside(folder);
        if sealed.len() <= self.longest_name {
            return Ok(Node { place: inside.join(sealed), long: None });
        }
        Ok(Node { place: inside.join(shortened(&sealed)), long: Some(sealed) })
    }

    // What is where

    fn recall(&self, place: &RemotePath, modified: Option<SystemTime>) -> Option<What> {
        let mut cache = self.known.lock().unwrap();
        let known = cache.get(place)?;
        // A folder that replaces another one has a date of its own.
        if modified.is_some() && modified != known.modified {
            // clear_up calls identify without a timestamp. It must miss too.
            cache.remove(place);
            return None;
        }
        if modified.is_none() && known.since.elapsed() >= REMEMBER {
            return None;
        }
        Some(known.what.clone())
    }

    fn remember(&self, place: &RemotePath, what: &What, modified: Option<SystemTime>) {
        let known = Known { what: what.clone(), since: Instant::now(), modified };
        self.known.lock().unwrap().insert(place.clone(), known);
    }

    pub fn forget(&self, node: &Node) {
        self.known.lock().unwrap().remove(&node.place);
        self.forget_header(&node.contents());
    }

    /// Finds out what a folder on the server stands for. A file is only ever there if the name is long.
    async fn identify(&self, raw: &mut impl Raw, node: &Node) -> Result<What> {
        if let Some(what) = self.recall(&node.place, None) {
            return Ok(what);
        }
        // Most of what has a long name is a file.
        if node.is_long() && found(raw.stat(&node.contents()).await)?.is_some() {
            return Ok(What::File);
        }
        let what = if let Some(id) = found(raw.get(&node.place.join(FOLDER)).await)? {
            let id = String::from_utf8(id).ok().filter(|id| !id.is_empty());
            // An empty one would lead back to the top.
            What::Folder(id.ok_or_else(|| damaged(&node.place))?)
        } else if let Some(link) = found(raw.get(&node.place.join(LINK)).await)? {
            let target = self.keys.open_all(link).map_err(|Tampered| damaged(&node.place))?;
            What::Link(String::from_utf8(target).map_err(|_| damaged(&node.place))?)
        } else {
            return Err(Error::not_found(&node.place));
        };
        self.remember(&node.place, &what, None);
        Ok(what)
    }

    /// Follows links on the way, but not `parts` itself if that is one. Where that then is, without any
    /// links on the way, is in `parts` afterwards.
    pub async fn locate(&self, raw: &mut impl Raw, parts: &mut Vec<Vec<u8>>) -> Result<Spot> {
        let mut links = 0;
        'again: loop {
            normalize(parts);
            let Some((name, above)) = parts.split_last() else { return Ok(Spot::Top) };
            let mut id = String::new();
            for (at, part) in above.iter().enumerate() {
                let node = self.node(&id, part)?;
                match self.identify(raw, &node).await {
                    Ok(What::Folder(inner)) => id = inner,
                    Ok(What::Link(target)) => {
                        links += 1;
                        if links > LINKS_IN_A_ROW {
                            return Err(endless(&self.path(parts)));
                        }
                        let rest = parts.split_off(at + 1);
                        parts.pop();
                        follow(parts, &target);
                        parts.extend(rest);
                        continue 'again;
                    }
                    Ok(What::File) => return Err(Error::not_found(self.path(parts))),
                    // Files with short names are not folders on the server, so there is nothing below.
                    Err(error) if error.is_transient() => return Err(error),
                    Err(error) => return Err(self.explain(&self.path(&parts[..=at]), error)),
                }
            }
            return self.node(&id, name).map(Spot::Node);
        }
    }

    /// Whether `parts`, without any links on the way, lead through `node`. That can be the case even if the
    /// paths that somebody has asked for do not look like it.
    pub async fn leads_through(
        &self,
        raw: &mut impl Raw,
        parts: &[Vec<u8>],
        node: &Node,
    ) -> Result<bool> {
        let above = parts.split_last().map_or(&[][..], |(_, above)| above);
        let mut id = String::new();
        for part in above {
            let folder = self.node(&id, part)?;
            if folder.place == node.place {
                return Ok(true);
            }
            match self.identify(raw, &folder).await? {
                What::Folder(inner) => id = inner,
                _ => return Err(Error::not_found(self.path(parts))),
            }
        }
        Ok(false)
    }

    /// Like [`locate`](Self::locate), and then also follows `parts` itself as far as that is known to be a
    /// link. If `thoroughly`, the server is asked.
    pub async fn locate_target(
        &self,
        raw: &mut impl Raw,
        parts: &mut Vec<Vec<u8>>,
        thoroughly: bool,
    ) -> Result<Spot> {
        for _ in 0..LINKS_IN_A_ROW {
            let node = match self.locate(raw, parts).await? {
                Spot::Top => return Ok(Spot::Top),
                Spot::Node(node) => node,
            };
            let what = match thoroughly {
                false => self.recall(&node.place, None),
                true if self.look(raw, &node).await?.kind == EntryKind::Symlink => {
                    Some(self.identify(raw, &node).await?)
                }
                true => None,
            };
            let Some(What::Link(target)) = what else { return Ok(Spot::Node(node)) };
            parts.pop();
            follow(parts, &target);
        }
        Err(endless(&self.path(parts)))
    }

    /// The ID of a folder. Links are followed.
    pub async fn folder(&self, raw: &mut impl Raw, parts: &mut Vec<Vec<u8>>) -> Result<String> {
        // As if it was on the way to something else.
        parts.push(b"x".to_vec());
        let spot = self.locate(raw, parts).await;
        parts.pop();
        spot?;
        let mut id = String::new();
        for part in parts.iter() {
            match self.identify(raw, &self.node(&id, part)?).await? {
                What::Folder(inner) => id = inner,
                _ => return Err(Error::not_found(self.path(parts))),
            }
        }
        Ok(id)
    }

    /// Describes something in the vault, without following it.
    pub async fn look(&self, raw: &mut impl Raw, node: &Node) -> Result<Metadata> {
        if node.is_long()
            && let Some(contents) = found(raw.stat(&node.contents()).await)?
        {
            return Ok(self.describe_file(contents));
        }
        let place = raw.stat(&node.place).await?;
        if !node.is_long() && place.kind != EntryKind::Directory {
            return Ok(self.describe_file(place));
        }
        let what = self.identify(raw, node).await?;
        Ok(Metadata { kind: what.kind(), size: None, ..place })
    }

    pub async fn look_at(&self, raw: &mut impl Raw, spot: &Spot) -> Result<Metadata> {
        match spot {
            Spot::Top => Ok(Metadata::new(EntryKind::Directory)),
            Spot::Node(node) => self.look(raw, node).await,
        }
    }

    fn describe_file(&self, metadata: Metadata) -> Metadata {
        let size = metadata.size.map(|size| self.keys.cipher().open_size(size));
        Metadata { kind: EntryKind::File, size, ..metadata }
    }

    // Listing

    /// Turns what the server lists in a folder into what is in there, as far as that is all it takes.
    pub fn read_listing(&self, id: &str, entries: Vec<Entry>) -> (Vec<Entry>, Vec<Unclear>) {
        let (mut clear, mut unclear) = (Vec::new(), Vec::new());
        let inside = self.inside(id);
        for entry in entries {
            let Ok(name) = std::str::from_utf8(&entry.name) else { continue };
            let place = inside.join(name);
            let is_folder = entry.metadata.kind == EntryKind::Directory;
            if name == BACKUP_ID {
                continue;
            } else if is_folder && name.ends_with(LONG) {
                unclear.push(Unclear { place, name: None, metadata: entry.metadata });
                continue;
            }
            let sealed = name.strip_suffix(SHORT);
            let Some(name) = sealed.and_then(|sealed| self.keys.open_name(id, sealed)) else {
                tracing::debug!(%place, "this does not belong in a vault");
                continue;
            };
            if !is_name(&name) {
                continue;
            }
            if !is_folder {
                let metadata = self.describe_file(entry.metadata);
                clear.push(Entry { name: name.into(), metadata });
            } else if let Some(what) = self.recall(&place, entry.metadata.modified) {
                let metadata = Metadata { kind: what.kind(), size: None, ..entry.metadata };
                clear.push(Entry { name: name.into(), metadata });
            } else {
                unclear.push(Unclear { place, name: Some(name), metadata: entry.metadata });
            }
        }
        (clear, unclear)
    }

    /// Asks the server about something that a listing does not tell enough about. `None` if there is nothing
    /// that can be made sense of.
    pub async fn clear_up(
        &self,
        raw: &mut impl Raw,
        id: &str,
        unclear: Unclear,
    ) -> Result<Option<Entry>> {
        let Unclear { place, name, metadata } = unclear;
        let described = async {
            let Some(name) = name else { return self.read_long(raw, id, &place).await };
            let node = Node { place: place.clone(), long: None };
            let what = self.identify(raw, &node).await?;
            self.remember(&place, &what, metadata.modified);
            let metadata = Metadata { kind: what.kind(), size: None, ..metadata };
            Ok(Some(Entry { name: name.into(), metadata }))
        };
        match described.await {
            Err(error) if error.is_transient() => Err(error),
            Err(error) => {
                tracing::warn!(%place, %error, "cannot make sense of something in a vault");
                Ok(None)
            }
            described => described,
        }
    }

    /// Describes something with a long name.
    async fn read_long(
        &self,
        raw: &mut impl Raw,
        id: &str,
        place: &RemotePath,
    ) -> Result<Option<Entry>> {
        let entries = raw.list(place).await?;
        let find = |name: &str| entries.iter().find(|entry| entry.name == name.as_bytes());
        let hash = String::from_utf8_lossy(place.file_name().unwrap_or_default()).into_owned();
        let known = self.names.lock().unwrap().get(&hash).cloned();
        let sealed = match known {
            Some(sealed) => sealed,
            None => {
                let sealed = String::from_utf8(raw.get(&place.join(LONG_NAME)).await?);
                let sealed = sealed.ok().filter(|sealed| shortened(sealed) == hash);
                let sealed = sealed.ok_or_else(|| damaged(place))?;
                self.names.lock().unwrap().insert(hash, sealed.clone());
                sealed
            }
        };
        let name = sealed.strip_suffix(SHORT).and_then(|sealed| self.keys.open_name(id, sealed));
        let name = name.filter(|name| is_name(name)).ok_or_else(|| damaged(place))?;
        let metadata = if let Some(contents) = find(CONTENTS) {
            self.describe_file(contents.metadata.clone())
        } else {
            let sign = [(FOLDER, EntryKind::Directory), (LINK, EntryKind::Symlink)]
                .into_iter()
                .find_map(|(name, kind)| Some((find(name)?, kind)));
            // Somebody may be in the middle of creating it.
            let Some((sign, kind)) = sign else { return Ok(None) };
            Metadata { kind, size: None, mode: None, ..sign.metadata.clone() }
        };
        Ok(Some(Entry { name: name.into(), metadata }))
    }

    // Changing things

    /// Creates the folder that something with a long name needs. Says whether there already was one.
    pub async fn make_room(&self, raw: &mut impl Raw, node: &Node) -> Result<bool> {
        let Some(sealed) = &node.long else { return Ok(false) };
        let was_there = match raw.make_dir(&node.place).await {
            Ok(()) => false,
            Err(error) if error.kind == ErrorKind::AlreadyExists => true,
            Err(error) => return Err(error),
        };
        // It may be there, but without a name, if somebody was interrupted.
        raw.put(&node.place.join(LONG_NAME), sealed.as_bytes()).await?;
        Ok(was_there)
    }

    /// Removes what is left of something once the file that says what it is, is gone.
    pub async fn sweep(&self, raw: &mut impl Raw, node: &Node, kind: EntryKind) -> Result<()> {
        self.forget(node);
        if node.is_long() {
            is_gone(raw.remove_file(&node.place.join(LONG_NAME)).await)?;
        } else if kind == EntryKind::File {
            return Ok(());
        }
        is_gone(raw.remove_dir(&node.place).await)
    }

    /// Fails if there is anything by that name.
    async fn claim(&self, raw: &mut impl Raw, node: &Node, path: &RemotePath) -> Result<()> {
        if found(self.look(raw, node).await)?.is_some() {
            return Err(Error::already_exists(path));
        }
        match node.is_long() {
            true => self.make_room(raw, node).await.map(drop),
            // What an interrupted attempt may have left does not count as being there.
            false => made(raw.make_dir(&node.place).await),
        }
    }

    pub async fn make_top(&self, raw: &mut impl Raw) -> Result<()> {
        made(raw.make_dir(&self.folder.join("d")).await)?;
        self.make_inside(raw, "").await
    }

    /// Creates the place for what is in a folder.
    async fn make_inside(&self, raw: &mut impl Raw, id: &str) -> Result<()> {
        let inside = self.inside(id);
        made(raw.make_dir(&inside.parent()).await)?;
        made(raw.make_dir(&inside).await)?;
        // What Cryptomator restores names from if other files get lost.
        raw.put(&inside.join(BACKUP_ID), &self.keys.seal_all(id.as_bytes())).await
    }

    pub async fn make_folder(
        &self,
        raw: &mut impl Raw,
        node: &Node,
        path: &RemotePath,
    ) -> Result<()> {
        self.claim(raw, node, path).await?;
        let id = new_id();
        // If this is interrupted, there is a folder too many that nothing leads to. The other way round,
        // there would be one that cannot be opened.
        self.make_inside(raw, &id).await?;
        raw.put(&node.place.join(FOLDER), id.as_bytes()).await?;
        self.remember(&node.place, &What::Folder(id), None);
        Ok(())
    }

    pub async fn make_link(
        &self,
        raw: &mut impl Raw,
        node: &Node,
        path: &RemotePath,
        target: &str,
    ) -> Result<()> {
        self.claim(raw, node, path).await?;
        raw.put(&node.place.join(LINK), &self.keys.seal_all(target.as_bytes())).await?;
        self.remember(&node.place, &What::Link(target.into()), None);
        Ok(())
    }

    /// Deletes a file or a link.
    pub async fn remove_file(
        &self,
        raw: &mut impl Raw,
        node: &Node,
        path: &RemotePath,
    ) -> Result<()> {
        let known = self.recall(&node.place, None).map(|what| what.kind());
        let kind = match known {
            Some(kind) => kind,
            None if node.is_long() => self.identify(raw, node).await?.kind(),
            // Deleting a missing object succeeds, including the bare key of a link.
            None if raw.is_object_storage(&node.place) => {
                let kind = self.look(raw, node).await?.kind;
                if kind == EntryKind::File {
                    raw.remove_file(&node.place).await?;
                }
                kind
            }
            // Nearly always. This saves asking first.
            None => match raw.remove_file(&node.place).await {
                Ok(()) => EntryKind::File,
                Err(error) if error.is_transient() => return Err(error),
                Err(error) => match self.look(raw, node).await?.kind {
                    EntryKind::File => return Err(error),
                    kind => kind,
                },
            },
        };
        if kind == EntryKind::Directory {
            return Err(Error::new(ErrorKind::InvalidInput, text!("{path} is a folder")));
        }
        if kind == EntryKind::Symlink || node.is_long() {
            raw.remove_file(&node.sign(kind)).await?;
        }
        self.sweep(raw, node, kind).await
    }

    /// Deletes a folder that has nothing in it.
    pub async fn remove_folder(
        &self,
        raw: &mut impl Raw,
        node: &Node,
        path: &RemotePath,
    ) -> Result<()> {
        // An old ID could be that of a folder which was moved elsewhere in the meantime.
        self.forget(node);
        let What::Folder(id) = self.identify(raw, node).await? else {
            return Err(Error::new(ErrorKind::InvalidInput, text!("{path} is not a folder")));
        };
        let inside = self.inside(&id);
        if let Some(entries) = found(raw.list(&inside).await)? {
            let is_litter = |entry: &Entry| {
                entry.metadata.kind == EntryKind::File
                    && (entry.name == BACKUP_ID.as_bytes()
                        || LITTER.iter().any(|name| entry.name == name.as_bytes()))
            };
            let (litter, rest): (Vec<_>, Vec<_>) = entries.iter().partition(|e| is_litter(e));
            let mut leftovers = Vec::new();
            for entry in &rest {
                let place = inside.join(&entry.name);
                if entry.metadata.kind != EntryKind::Directory {
                    break;
                }
                if entry.name == SYNOLOGY.as_bytes() {
                    leftovers.push(place);
                } else if is_abandoned(raw, &place).await? {
                    leftovers.push(place);
                } else {
                    break;
                }
            }
            if leftovers.len() < rest.len() {
                let (clear, unclear) = self.read_listing(&id, entries.clone());
                return Err(match clear.is_empty() && unclear.is_empty() {
                    true => Error::new(
                        ErrorKind::NotEmpty,
                        text!("{path} has files in it that cannot be decrypted"),
                    ),
                    false => Error::not_empty(path),
                });
            }
            for entry in litter {
                is_gone(raw.remove_file(&inside.join(&entry.name)).await)?;
            }
            for place in leftovers {
                match place.file_name() == Some(SYNOLOGY.as_bytes()) {
                    true => remove_all(raw, place).await?,
                    // Fails if there is something in it by now.
                    false => {
                        is_gone(raw.remove_file(&place.join(LONG_NAME)).await)?;
                        is_gone(raw.remove_dir(&place).await)?;
                    }
                }
            }
            is_gone(raw.remove_dir(&inside).await)?;
        }
        is_gone(raw.remove_file(&node.place.join(FOLDER)).await)?;
        self.sweep(raw, node, EntryKind::Directory).await
    }

    // How files begin, which is needed to read anything further on

    pub fn header(&self, contents: &RemotePath) -> Option<Arc<Header>> {
        self.headers.lock().unwrap().get(contents).cloned()
    }

    pub fn keep_header(&self, contents: &RemotePath, header: &Arc<Header>) {
        let mut headers = self.headers.lock().unwrap();
        if headers.len() >= HEADERS {
            headers.clear();
        }
        headers.insert(contents.clone(), header.clone());
    }

    pub fn forget_header(&self, contents: &RemotePath) {
        self.headers.lock().unwrap().remove(contents);
    }
}

/// An entry on the server that may be a folder, a link, or something with a long name.
pub struct Unclear {
    place: RemotePath,
    /// Unless it is long.
    name: Option<String>,
    metadata: Metadata,
}

/// Whether this is what an interrupted attempt to create or delete something has left. Nothing shows it.
async fn is_abandoned(raw: &mut impl Raw, place: &RemotePath) -> Result<bool> {
    let name = place.file_name().unwrap_or_default();
    if !name.ends_with(SHORT.as_bytes()) && !name.ends_with(LONG.as_bytes()) {
        return Ok(false);
    }
    let entries = found(raw.list(place).await)?.unwrap_or_default();
    Ok(entries.iter().all(|entry| entry.name == LONG_NAME.as_bytes()))
}

/// Only for what nobody has put there.
async fn remove_all(raw: &mut impl Raw, folder: RemotePath) -> Result<()> {
    let mut folders = vec![folder];
    let mut next = 0;
    while let Some(folder) = folders.get(next).cloned() {
        next += 1;
        for entry in found(raw.list(&folder).await)?.unwrap_or_default() {
            let path = folder.join(&entry.name);
            match entry.metadata.kind {
                EntryKind::Directory => folders.push(path),
                _ => is_gone(raw.remove_file(&path).await)?,
            }
        }
    }
    for folder in folders.iter().rev() {
        is_gone(raw.remove_dir(folder).await)?;
    }
    Ok(())
}

/// What stands for a name that is too long.
fn shortened(sealed: &str) -> String {
    BASE64URL.encode(&Sha1::digest(sealed)) + LONG
}

/// Others could have put anything there, given the password. It must not lead elsewhere.
fn is_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && !name.contains(['/', '\0'])
}

/// The target of a link is relative to where that is, or to the top of the vault.
fn follow(parts: &mut Vec<Vec<u8>>, target: &str) {
    if target.starts_with('/') {
        parts.clear();
    }
    parts.extend(target.split('/').map(|part| part.as_bytes().to_vec()));
}

/// There is no way out of a vault.
fn normalize(parts: &mut Vec<Vec<u8>>) {
    if !parts.iter().any(|part| matches!(part.as_slice(), b"" | b"." | b"..")) {
        return;
    }
    let mut result = Vec::with_capacity(parts.len());
    for part in parts.drain(..) {
        match part.as_slice() {
            b"" | b"." => {}
            b".." => drop(result.pop()),
            _ => result.push(part),
        }
    }
    *parts = result;
}

fn endless(path: &RemotePath) -> Error {
    Error::new(ErrorKind::InvalidInput, text!("{path}: too many links that lead to each other"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::crypt::Cipher;

    #[test]
    fn listing_a_folder_does_not_extend_its_identity() {
        let keys = Keys::new(zeroize::Zeroizing::new([0; 64]), Cipher::Gcm);
        let vault = Vault::new("/vault".into(), Opened { keys, longest_name: 220 });
        let node = vault.node("", b"x").unwrap();
        let old = What::Folder("old".into());
        let modified = SystemTime::UNIX_EPOCH;
        let list = |date| {
            let mut metadata = Metadata::new(EntryKind::Directory);
            metadata.modified = Some(date);
            let name = node.place.file_name().unwrap().to_vec();
            vault.read_listing("", vec![Entry { name, metadata }]).1
        };
        vault.remember(&node.place, &old, Some(modified));
        let since = vault.known.lock().unwrap()[&node.place].since;
        assert!(list(modified).is_empty());
        assert_eq!(vault.known.lock().unwrap()[&node.place].since, since);
        assert_eq!(list(modified + Duration::from_secs(1)).len(), 1);
        assert_eq!(vault.recall(&node.place, None), None);

        vault.remember(&node.place, &old, Some(modified));
        vault.known.lock().unwrap().get_mut(&node.place).unwrap().since -= REMEMBER;
        assert!(list(modified).is_empty());
        assert_eq!(vault.recall(&node.place, None), None);
    }
}
