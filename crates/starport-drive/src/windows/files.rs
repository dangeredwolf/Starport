//! What Windows wants from a file system, in terms of a [`Volume`].

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
    },
    time::Duration,
};

use starport_core::{RemotePath, Space};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{
    codes::{self, Code},
    names::{self, Names},
    winfsp::{FileInfo, Files, Listing, News, Opened, Place},
};
use crate::{
    Answer, Status, lock,
    nodes::{Kind, NodeId, ROOT},
    steps::{DEADLINE, PATIENCE},
    volume::{Attributes, Changes, Creation, UNKNOWN_SPACE, Volume},
};

/// How long to wait before asking again for what takes longer.
const PAUSE: Duration = Duration::from_millis(100);
/// How much to read at once.
const PIECE: usize = 1024 * 1024;
/// Folders whose names are kept in a form that is fast to search.
const FOLDERS: usize = 500;

/// The files of a volume, by the numbers and names that Windows uses.
pub struct Tree {
    volume: Arc<Volume>,
    open: Mutex<OpenFiles>,
    /// With what [`Volume::names`] says about when that was.
    names: Mutex<HashMap<NodeId, (u64, Arc<Names>)>>,
    /// What somebody has last got to see of a folder, who may still be looking at it.
    shown: Mutex<HashMap<NodeId, Vec<Entry>>>,
    /// From here on, nobody gets an answer any more.
    pub leaving: CancellationToken,
    /// The driver has stopped by itself.
    pub has_ended: AtomicBool,
}

#[derive(Default)]
struct OpenFiles {
    last: u64,
    all: HashMap<u64, Arc<OpenFile>>,
}

struct OpenFile {
    id: NodeId,
    is_folder: bool,
    /// A link that is not followed. There is nothing in it. Otherwise, whoever deletes a folder with
    /// everything in it would go on where its links lead.
    is_link_itself: bool,
    /// Nobody uses it any more, even if it is not closed yet.
    is_finished: AtomicBool,
    /// Whether the server should get it once it is closed.
    is_written: AtomicBool,
    /// What is in a folder, for as long as somebody goes through it.
    entries: Mutex<Arc<Vec<Entry>>>,
    /// Where they are, most likely.
    at: AtomicUsize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    name: Vec<u16>,
    info: FileInfo,
}

fn describe(attributes: &Attributes) -> FileInfo {
    let is_folder = attributes.kind == Kind::Folder;
    let kind = if is_folder { codes::FOLDER } else { codes::NORMAL };
    let modified = codes::file_time(attributes.modified);
    let size = if attributes.kind == Kind::File { attributes.size } else { 0 };
    FileInfo {
        // Whoever deletes a folder has to know which of those in it are elsewhere.
        attributes: if attributes.is_link { kind & !codes::NORMAL | codes::LINK } else { kind },
        reparse_tag: if attributes.is_link { codes::SYMLINK } else { 0 },
        allocated: size.next_multiple_of(4096),
        size,
        created: modified,
        accessed: modified,
        modified,
        changed: modified,
        index: attributes.id,
        ..FileInfo::default()
    }
}

fn is_folder(attributes: &Attributes) -> bool {
    attributes.kind == Kind::Folder && !attributes.is_link
}

fn join(folder: &[u16], name: &[u16]) -> Vec<u16> {
    let mut path = folder.to_vec();
    if path.last() != Some(&u16::from(b'\\')) {
        path.push(u16::from(b'\\'));
    }
    path.extend_from_slice(name);
    path
}

/// The folder in which something is, and its name.
fn split(path: &[u16]) -> Option<(&[u16], &[u16])> {
    let end = path.iter().rposition(|letter| *letter == u16::from(b'\\'))?;
    let name = &path[end + 1..];
    (!name.is_empty()).then(|| (&path[..end.max(1)], name))
}

impl Tree {
    pub fn new(volume: Arc<Volume>) -> Self {
        Self {
            volume,
            open: Mutex::default(),
            names: Mutex::default(),
            shown: Mutex::default(),
            leaving: CancellationToken::new(),
            has_ended: false.into(),
        }
    }

    /// Asks until there is an answer. Unlike Macs, Windows only asks once.
    fn wait<T, F: Future<Output = Answer<T>>>(&self, ask: impl Fn() -> F) -> Result<T, Code> {
        let asked = async {
            loop {
                match DEADLINE.scope(Instant::now() + PATIENCE, ask()).await {
                    Err(Status::Later) => tokio::time::sleep(PAUSE).await,
                    answer => return answer.map_err(codes::of),
                }
            }
        };
        starport_client::wait(async {
            tokio::select! {
                biased;
                () = self.leaving.cancelled() => Err(codes::UNREACHABLE),
                () = self.volume.closing.cancelled() => Err(codes::UNREACHABLE),
                answer = asked => answer,
            }
        })
    }

    fn names(&self, folder: NodeId) -> Answer<Arc<Names>> {
        let mut all = lock(&self.names);
        let known = all.get(&folder);
        match self.volume.names(folder, known.map(|(since, _)| *since))? {
            Some((since, names)) => {
                if all.len() >= FOLDERS {
                    all.clear();
                }
                let names = Arc::new(Names::new(&names));
                all.insert(folder, (since, names.clone()));
                Ok(names)
            }
            None => known.map(|(_, names)| names.clone()).ok_or(Status::Stale),
        }
    }

    /// Looks for something in a folder. Also returns how it is really spelled.
    async fn child(&self, folder: NodeId, name: &[u16]) -> Answer<(NodeId, Vec<u16>)> {
        let attributes = self.volume.attributes(folder).await?;
        if attributes.kind != Kind::Folder {
            return Err(Status::NotAFolder);
        }
        self.volume.look_into(folder).await?;
        let known = self.names(folder)?.find(name).cloned();
        let id = match known {
            Some(name) => self.volume.lookup(folder, &name).await?,
            None => {
                let wanted = names::on_server(name).ok_or(Status::NotFound)?;
                if matches!(&wanted[..], b"." | b"..") {
                    return Err(Status::NotFound);
                }
                match self.volume.lookup(folder, &wanted).await {
                    // The server may have been asked just now, and have it by a similar name.
                    Err(Status::NotFound) => match self.names(folder)?.find(name).cloned() {
                        Some(name) => self.volume.lookup(folder, &name).await?,
                        None => return Err(Status::NotFound),
                    },
                    result => result?,
                }
            }
        };
        let (_, spelled) = self.volume.whereabouts(id)?;
        let shown = self.names(folder)?.shown(&spelled).cloned();
        Ok((id, shown.unwrap_or_else(|| name.into())))
    }

    /// Follows a path from the root.
    fn resolve(&self, path: &[u16]) -> Result<(NodeId, Vec<u16>), Code> {
        let mut at = (ROOT, vec![u16::from(b'\\')]);
        let steps = path.split(|letter| *letter == u16::from(b'\\'));
        let mut steps = steps.filter(|name| !name.is_empty()).peekable();
        while let Some(name) = steps.next() {
            let found = self.wait(|| self.child(at.0, name));
            let (id, shown) = found.map_err(|code| match steps.peek() {
                Some(_) if code == codes::NOT_FOUND => codes::PATH_NOT_FOUND,
                _ if code == codes::of(Status::NotAFolder) => codes::PATH_NOT_FOUND,
                _ => code,
            })?;
            at = (id, join(&at.1, &shown));
        }
        Ok(at)
    }

    /// The path of something that has been found before.
    fn path(&self, id: NodeId) -> Answer<Vec<u16>> {
        let mut route = Vec::new();
        let mut at = id;
        while at != ROOT {
            let (folder, name) = self.volume.whereabouts(at)?;
            route.push(self.names(folder)?.shown(&name).cloned().ok_or(Status::Stale)?);
            at = folder;
        }
        let root = vec![u16::from(b'\\')];
        Ok(route.iter().rev().fold(root, |path, name| join(&path, name)))
    }

    /// How `name` is shown in `at`, advancing `at` to the child folder when `has_more` components follow.
    fn shown_step(&self, at: &mut Option<NodeId>, name: &[u8], has_more: bool) -> Option<Vec<u16>> {
        // Only matters if there are others with a similar name.
        let known = (*at).and_then(|folder| {
            let _ = self.wait(|| self.volume.look_into(folder));
            self.names(folder).ok()?.shown(name).cloned()
        });
        let shown = known.or_else(|| names::shown(name, 0));
        if has_more {
            *at = if shown.is_some() {
                (*at).and_then(|folder| {
                    let id = self.wait(|| self.volume.lookup(folder, name)).ok()?;
                    self.attributes(id)
                        .ok()
                        .filter(|attributes| attributes.kind == Kind::Folder)
                        .map(|_| id)
                })
            } else {
                None
            };
        }
        shown
    }

    /// The path of something on the server, whether it is there or not.
    pub fn path_of(&self, path: &RemotePath) -> Option<Vec<u16>> {
        let root = &self.volume.root;
        if !path.is_inside(root) {
            return None;
        }
        let mut at = Some(ROOT);
        let mut result = vec![u16::from(b'\\')];
        let below = &path.as_bytes()[root.as_bytes().len()..];
        let mut steps =
            below.split(|byte| *byte == b'/').filter(|name| !name.is_empty()).peekable();
        while let Some(name) = steps.next() {
            let shown = self.shown_step(&mut at, name, steps.peek().is_some())?;
            result = join(&result, &shown);
        }
        Some(result)
    }

    fn attributes(&self, id: NodeId) -> Result<Attributes, Code> {
        match self.volume.known_attributes(id) {
            Ok(Some(known)) => Ok(known),
            Err(status) => Err(codes::of(status)),
            Ok(None) => self.wait(|| self.volume.attributes(id)),
        }
    }

    fn opened(&self, id: NodeId, path: Vec<u16>, itself: bool) -> Result<Opened, Code> {
        let attributes = self.wait(|| self.volume.attributes(id))?;
        let file = OpenFile {
            id,
            is_folder: attributes.kind == Kind::Folder,
            is_link_itself: itself && attributes.is_link,
            is_finished: false.into(),
            is_written: false.into(),
            entries: Mutex::default(),
            at: AtomicUsize::new(0),
        };
        let mut open = lock(&self.open);
        open.last += 1;
        let number = open.last;
        open.all.insert(number, Arc::new(file));
        Ok(Opened { file: number, info: describe(&attributes), path })
    }

    fn file(&self, file: u64) -> Result<Arc<OpenFile>, Code> {
        lock(&self.open).all.get(&file).cloned().ok_or(codes::INTERNAL)
    }

    /// Whether an app still has a file open. Looking at folders does not count, as Explorer never stops.
    pub fn is_in_use(&self) -> bool {
        lock(&self.open).all.values().any(|file| !file.is_folder && !file.is_finished.load(Relaxed))
    }

    /// Nobody will close them any more.
    pub async fn close_all(&self) {
        let open = std::mem::take(&mut lock(&self.open).all);
        for file in open.into_values() {
            self.commit(&file).await;
        }
    }

    async fn commit(&self, file: &OpenFile) {
        if file.is_written.swap(false, Relaxed)
            && let Err(status) = self.volume.commit(file.id).await
            && status != Status::Stale
        {
            tracing::warn!(?status, "a file may not survive a crash");
        }
    }

    async fn remove(&self, id: NodeId, is_folder: bool) -> Answer<()> {
        let (folder, name) = self.volume.whereabouts(id)?;
        self.volume.remove(folder, &name, is_folder).await
    }

    async fn entries(&self, folder: NodeId, is_new: bool) -> Answer<Vec<Entry>> {
        // Without the first number, it does not have to be as fresh.
        let found = self.volume.entries(folder, if is_new { 0 } else { 1 }).await?;
        let names = self.names(folder)?;
        let mut entries = Vec::with_capacity(found.len());
        for entry in found {
            let Some(name) = names.shown(&entry.name) else { continue };
            let attributes = match entry.attributes {
                Some(attributes) => attributes,
                None => match self.volume.attributes(entry.id).await {
                    Ok(attributes) => attributes,
                    Err(Status::Later) => return Err(Status::Later),
                    Err(_) => continue,
                },
            };
            entries.push(Entry { name: name.clone(), info: describe(&attributes) });
        }
        entries.sort_by_cached_key(|entry| names::fold(&entry.name));
        Ok(entries)
    }

    /// What a folder contains, with itself and the one above, as there always was.
    fn all_entries(&self, file: &OpenFile) -> Result<Vec<Entry>, Code> {
        let folder = file.id;
        let mut entries = Vec::new();
        if !file.is_link_itself {
            entries = self.wait(|| self.entries(folder, true))?;
            let mut shown = lock(&self.shown);
            if shown.len() >= FOLDERS {
                shown.clear();
            }
            shown.insert(folder, entries.clone());
        }
        if folder == ROOT {
            return Ok(entries);
        }
        let (above, _) = self.volume.whereabouts(folder).map_err(codes::of)?;
        let dots = [(".", folder), ("..", above)].map(|(name, id)| {
            let info = self.attributes(id).map(|attributes| describe(&attributes));
            info.map(|info| Entry { name: name.encode_utf16().collect(), info })
        });
        dots.into_iter().chain(entries.into_iter().map(Ok)).collect()
    }

    /// What is different about a folder since somebody has looked at it.
    pub async fn news(&self, folder: &RemotePath) -> Vec<(Vec<u16>, News)> {
        let Some(id) = self.volume.known_id(folder) else { return Vec::new() };
        if !lock(&self.shown).contains_key(&id) {
            return Vec::new();
        }
        let Ok(path) = self.path(id) else { return Vec::new() };
        let Ok(now) = self.entries(id, false).await else { return Vec::new() };
        let Some(before) = lock(&self.shown).insert(id, now.clone()) else { return Vec::new() };
        differences(&before, &now)
            .into_iter()
            .map(|(name, news)| (join(&path, name), news))
            .collect()
    }
}

fn differences<'a>(before: &'a [Entry], now: &'a [Entry]) -> Vec<(&'a [u16], News)> {
    let is_folder = |entry: &Entry| entry.info.attributes & codes::FOLDER != 0;
    let by_name = |entries: &'a [Entry]| -> HashMap<&'a [u16], &'a Entry> {
        entries.iter().map(|entry| (&entry.name[..], entry)).collect()
    };
    let (known, current) = (by_name(before), by_name(now));
    let is_same_kind = |a: &Entry, b: &Entry| is_folder(a) == is_folder(b);
    let gone = before.iter().filter(|entry| {
        current.get(&entry.name[..]).is_none_or(|other| !is_same_kind(entry, other))
    });
    let mut news: Vec<_> = gone
        .map(|entry| (&entry.name[..], News::Removed { is_folder: is_folder(entry) }))
        .collect();
    news.extend(now.iter().filter_map(|entry| match known.get(&entry.name[..]) {
        Some(other) if is_same_kind(entry, other) => {
            let what = |info: &FileInfo| (info.size, info.modified, info.attributes);
            let is_same = what(&entry.info) == what(&other.info);
            (!is_same).then_some((&entry.name[..], News::Changed))
        }
        _ => Some((&entry.name[..], News::Added { is_folder: is_folder(entry) })),
    }));
    news
}

impl Files for Tree {
    fn space(&self) -> Space {
        self.wait(|| async { Ok(self.volume.space().await) }).unwrap_or(UNKNOWN_SPACE)
    }

    fn find(&self, path: &[u16]) -> Result<u32, Code> {
        let (id, _) = self.resolve(path)?;
        // That it is a link must stay between us and those who list folders. Otherwise, the driver would
        // follow it by itself.
        Ok(match self.attributes(id)?.kind {
            Kind::Folder => codes::FOLDER,
            Kind::File | Kind::Link => codes::NORMAL,
        })
    }

    fn create(&self, path: &[u16], is_folder: bool) -> Result<Opened, Code> {
        let (folder, name) = split(path).ok_or(codes::NAME_TAKEN)?;
        let (folder, above) = self.resolve(folder)?;
        match self.wait(|| self.child(folder, name)) {
            Ok(_) => return Err(codes::NAME_TAKEN),
            Err(codes::NOT_FOUND) => {}
            Err(code) => return Err(code),
        }
        let on_server = names::on_server(name).ok_or(codes::INVALID_NAME)?;
        let id = match is_folder {
            true => self.wait(|| self.volume.make_folder(folder, &on_server, None))?,
            false => {
                let how = Creation::New(Changes::default());
                self.wait(|| self.volume.create(folder, &on_server, how))?
            }
        };
        self.opened(id, join(&above, name), false)
    }

    fn open(&self, path: &[u16], itself: bool) -> Result<Opened, Code> {
        let (id, path) = self.resolve(path)?;
        if !itself && self.attributes(id)?.kind == Kind::Link {
            // It leads nowhere.
            return Err(codes::NOT_FOUND);
        }
        self.opened(id, path, itself)
    }

    fn info(&self, file: u64) -> Result<FileInfo, Code> {
        self.attributes(self.file(file)?.id).map(|attributes| describe(&attributes))
    }

    fn finish(&self, file: u64, is_deleted: bool) {
        let Ok(file) = self.file(file) else { return };
        file.is_finished.store(true, Relaxed);
        if !is_deleted {
            starport_client::wait(self.commit(&file));
            return;
        }
        file.is_written.store(false, Relaxed);
        let Ok(attributes) = self.attributes(file.id) else { return };
        let is_folder = is_folder(&attributes);
        let result = self.wait(|| self.remove(file.id, is_folder));
        if let Err(code) = result
            && code != codes::NOT_FOUND
        {
            // The app does not get to know. At least it does not look as if it was gone.
            tracing::warn!("a file couldn't be deleted: {code:#x}");
            if let Ok((folder, _)) = self.volume.whereabouts(file.id) {
                if let Some(entries) = lock(&self.shown).get_mut(&folder) {
                    entries.retain(|entry| entry.info.index != file.id);
                }
                self.volume.look_at(folder);
            }
        }
    }

    fn close(&self, file: u64) {
        let file = lock(&self.open).all.remove(&file);
        if let Some(file) = file {
            // The system may have written something in the meantime.
            starport_client::wait(self.commit(&file));
        }
    }

    fn read(&self, file: u64, offset: u64, buffer: &mut [u8]) -> Result<usize, Code> {
        let id = self.file(file)?.id;
        let mut done = 0;
        while done < buffer.len() {
            let count = (buffer.len() - done).min(PIECE) as u64;
            let (data, is_end) = self.wait(|| self.volume.read(id, offset + done as u64, count))?;
            let length = data.len().min(buffer.len() - done);
            buffer[done..done + length].copy_from_slice(&data[..length]);
            done += length;
            if is_end || length == 0 {
                break;
            }
        }
        if done == 0 && !buffer.is_empty() { Err(codes::END_OF_FILE) } else { Ok(done) }
    }

    fn write(&self, file: u64, place: Place, data: &[u8]) -> Result<(usize, FileInfo), Code> {
        let file = self.file(file)?;
        let size = self.attributes(file.id)?.size;
        let (offset, data) = match place {
            Place::At(offset) => (offset, data),
            Place::End => (size, data),
            Place::Within(offset) => {
                let room = size.saturating_sub(offset).min(data.len() as u64);
                (offset, &data[..room as usize])
            }
        };
        if !data.is_empty() {
            self.wait(|| self.volume.write(file.id, offset, data, false))?;
            file.is_written.store(true, Relaxed);
        }
        Ok((data.len(), describe(&self.attributes(file.id)?)))
    }

    fn flush(&self, file: u64) -> Result<(), Code> {
        let file = self.file(file)?;
        if !file.is_folder {
            self.wait(|| self.volume.commit(file.id))?;
        }
        Ok(())
    }

    fn set_modified(&self, file: u64, modified: u64) -> Result<(), Code> {
        let id = self.file(file)?.id;
        // These ask for the time to stay what it is, no matter what else happens.
        if modified >= u64::MAX - 1 {
            return Ok(());
        }
        let modified = Some(codes::system_time(modified));
        let changes = Changes { modified, ..Changes::default() };
        self.wait(|| self.volume.change(id, changes))
    }

    fn resize(&self, file: u64, size: u64, only_shorter: bool) -> Result<(), Code> {
        let file = self.file(file)?;
        let before = self.attributes(file.id)?.size;
        if size == before || only_shorter && size > before {
            return Ok(());
        }
        let changes = Changes { size: Some(size), ..Changes::default() };
        self.wait(|| self.volume.change(file.id, changes))?;
        file.is_written.store(true, Relaxed);
        Ok(())
    }

    /// Only checks whether deletion is allowed, because the caller can still clear the flag before
    /// closing the handle. The actual removal happens in [`finish`](Self::finish).
    fn delete(&self, file: u64, is_wanted: bool) -> Result<(), Code> {
        let id = self.file(file)?.id;
        let attributes = match self.attributes(id) {
            Ok(attributes) => attributes,
            Err(codes::NOT_FOUND) if is_wanted => return Ok(()),
            Err(codes::NOT_FOUND) => return Err(codes::DELETED),
            Err(code) => return Err(code),
        };
        if !is_wanted {
            return Ok(());
        }
        if id == ROOT {
            return Err(codes::REFUSED);
        }
        if is_folder(&attributes) && !self.wait(|| self.entries(id, true))?.is_empty() {
            return Err(codes::of(Status::NotEmpty));
        }
        Ok(())
    }

    fn rename(&self, file: u64, to: &[u16], replaces: bool) -> Result<(), Code> {
        let id = self.file(file)?.id;
        let (folder, name) = split(to).ok_or(codes::REFUSED)?;
        let (folder, _) = self.resolve(folder)?;
        let new_name = || names::on_server(name).ok_or(codes::INVALID_NAME);
        let target = match self.wait(|| self.child(folder, name)) {
            // Only upper and lower case are different, unless another entry already has that name.
            Ok((other, _)) if other == id => {
                let wanted = new_name()?;
                match self.wait(|| self.volume.lookup(folder, &wanted)) {
                    Ok(existing) if existing != id => return Err(codes::NAME_TAKEN),
                    Ok(_) | Err(codes::NOT_FOUND) => wanted,
                    Err(code) => return Err(code),
                }
            }
            Ok(_) if !replaces => return Err(codes::NAME_TAKEN),
            Ok((other, _)) => {
                if self.attributes(other)?.kind == Kind::Folder {
                    return Err(codes::REFUSED);
                }
                self.volume.whereabouts(other).map_err(codes::of)?.1
            }
            Err(codes::NOT_FOUND) => new_name()?,
            Err(code) => return Err(code),
        };
        let (from, source) = self.volume.whereabouts(id).map_err(codes::of)?;
        self.wait(|| self.volume.rename((from, &source), (folder, &target)))
    }

    fn list(&self, file: u64, after: Option<&[u16]>, listing: &mut Listing) -> Result<(), Code> {
        let file = self.file(file)?;
        let mut entries = lock(&file.entries).clone();
        if after.is_none() || entries.is_empty() {
            entries = Arc::new(self.all_entries(&file)?);
            *lock(&file.entries) = entries.clone();
            file.at.store(0, Relaxed);
        }
        let mut at = match after {
            None => 0,
            Some(after) => {
                let likely = file.at.load(Relaxed);
                let is_last = |entry: &Entry| entry.name == after;
                match likely.checked_sub(1).and_then(|last| entries.get(last)) {
                    Some(entry) if is_last(entry) => likely,
                    _ => entries.iter().position(is_last).map_or(entries.len(), |last| last + 1),
                }
            }
        };
        while let Some(entry) = entries.get(at) {
            if !listing.add(&entry.name, &entry.info) {
                file.at.store(at, Relaxed);
                return Ok(());
            }
            at += 1;
        }
        file.at.store(at, Relaxed);
        listing.end();
        Ok(())
    }

    fn target(&self, file: u64) -> Result<Vec<u16>, Code> {
        let id = self.file(file)?.id;
        if !self.attributes(id)?.is_link {
            return Err(codes::NOT_A_LINK);
        }
        let target = self.wait(|| self.volume.target(id))?;
        let mut at = Some(self.volume.whereabouts(id).map_err(codes::of)?.0);
        let mut path = Vec::new();
        let mut steps =
            target.split(|byte| *byte == b'/').filter(|name| !name.is_empty()).peekable();
        while let Some(name) = steps.next() {
            if name == crate::names::OUTSIDE {
                // It leads out of what is on the drive, if anywhere.
                return Err(codes::NOT_A_LINK);
            }
            let shown = match name {
                b"." => None,
                b".." => {
                    at = at.and_then(|folder| {
                        self.volume.whereabouts(folder).ok().map(|(above, _)| above)
                    });
                    None
                }
                _ => self.shown_step(&mut at, name, steps.peek().is_some()),
            };
            if !path.is_empty() {
                path.push(u16::from(b'\\'));
            }
            path.extend(shown.unwrap_or_else(|| name.iter().map(|byte| (*byte).into()).collect()));
        }
        Ok(path)
    }

    fn ended(&self) {
        self.has_ended.store(true, Relaxed);
        self.volume.observer.status_changed();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, attributes: u32, size: u64) -> Entry {
        let info = FileInfo { attributes, size, ..FileInfo::default() };
        Entry { name: name.encode_utf16().collect(), info }
    }

    #[test]
    fn tells_what_is_different() {
        let before = [
            entry("a", codes::NORMAL, 1),
            entry("b", codes::NORMAL, 1),
            entry("c", codes::FOLDER, 0),
            entry("d", codes::NORMAL, 1),
        ];
        let now = [
            entry("a", codes::NORMAL, 1),
            entry("b", codes::NORMAL, 2),
            entry("d", codes::FOLDER, 0),
            entry("e", codes::NORMAL, 1),
        ];
        let news = differences(&before, &now);
        let news: Vec<_> =
            news.iter().map(|(name, news)| (String::from_utf16(name).unwrap(), *news)).collect();
        assert_eq!(
            news,
            [
                ("c".into(), News::Removed { is_folder: true }),
                ("d".into(), News::Removed { is_folder: false }),
                ("b".into(), News::Changed),
                ("d".into(), News::Added { is_folder: true }),
                ("e".into(), News::Added { is_folder: false }),
            ]
        );
    }

    #[test]
    fn paths_come_apart() {
        let utf16 = |text: &str| text.encode_utf16().collect::<Vec<_>>();
        let split = |path: &str| {
            let path = utf16(path);
            let (folder, name) = split(&path)?;
            Some((String::from_utf16(folder).unwrap(), String::from_utf16(name).unwrap()))
        };
        assert_eq!(split("\\"), None);
        assert_eq!(split("\\a"), Some(("\\".into(), "a".into())));
        assert_eq!(split("\\a\\b"), Some(("\\a".into(), "b".into())));
        assert_eq!(join(&utf16("\\"), &utf16("a")), utf16("\\a"));
        assert_eq!(join(&utf16("\\a"), &utf16("b")), utf16("\\a\\b"));
    }
}
