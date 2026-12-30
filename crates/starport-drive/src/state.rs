//! What is known about the files on a drive: what the server says, and what is different here.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
    time::{Duration, SystemTime},
};

use starport_client::FileItem;
use starport_core::{EntryKind, Metadata, RemotePath, is_temporary_name};
use tokio::time::Instant;

use crate::{
    drafts::{self, Draft},
    names,
    nodes::{Kind, NodeId, Nodes, ROOT, SERVER},
    reads::Version,
};

/// Folders to remember before letting go of some.
const FOLDERS: usize = 4000;

pub struct State {
    pub nodes: Nodes,
    /// Those that have been looked at, and those that only exist here.
    pub folders: HashMap<RemotePath, Folder>,
    pub drafts: HashMap<RemotePath, Arc<Draft>>,
    /// Files that are elsewhere on the server than they appear to be.
    aliases: HashMap<RemotePath, Alias>,
    /// Times that apps expect files to have, as long as the server has the same version.
    shown: HashMap<RemotePath, (Version, SystemTime)>,
    pub links: HashMap<RemotePath, (Instant, Vec<u8>)>,
    /// What links lead to. Only for systems that want to know no more than that, see
    /// [`Options::follows_links`](crate::Options::follows_links).
    behind: Option<HashMap<RemotePath, Behind>>,
    /// Counts everything that happens.
    clock: u64,
    /// How often something was moved.
    pub moves: u64,
    root: RemotePath,
    started: SystemTime,
    /// Macs have their own idea of names, see [`names`].
    pub is_mac: bool,
    /// Open file handles on Linux, by node number.
    pub open: HashMap<NodeId, usize>,
}

pub struct Folder {
    items: BTreeMap<Vec<u8>, FileItem>,
    /// When the server was last asked. `None` if it has to be asked again.
    pub checked: Option<Instant>,
    used: Instant,
    /// Counts what was changed by us, which a listing that is on its way may not know about.
    pub changes: u64,
    /// The system looks at this to find out whether something is different.
    generation: u64,
    /// The server does not have this folder.
    pub is_local: bool,
    /// What [`Client::changes`](starport_client::Client::changes) said. If that is not up to date, somebody
    /// has changed something in our own windows.
    pub heard: u64,
}

/// Something that was moved to where the server should have nothing. It goes by a temporary name there,
/// next to where it was. That way, it is not lost if it never comes back.
pub struct Alias {
    pub server: RemotePath,
    item: FileItem,
}

/// What is at the other end of a link.
struct Behind {
    /// `None` if it has to be looked at again.
    checked: Option<Instant>,
    /// `None` if it leads nowhere.
    item: Option<FileItem>,
}

/// Something in a folder, as apps see it.
#[derive(Clone)]
pub struct Seen {
    /// Of what is behind it, for a link that is followed.
    pub kind: Kind,
    pub is_link: bool,
    /// Some servers do not say.
    pub size: Option<u64>,
    pub modified: SystemTime,
    pub mode: u32,
    pub draft: Option<Arc<Draft>>,
    /// Which one the server has.
    pub version: Option<Version>,
}

impl Seen {
    /// Whether it has to be treated as a folder when it is moved or deleted. A link to one is not.
    pub fn is_folder(&self) -> bool {
        self.kind == Kind::Folder && !self.is_link
    }

    /// Tells a file from a folder of the same name, which there can be on S3.
    pub fn entry_kind(&self) -> EntryKind {
        if self.is_folder() { EntryKind::Directory } else { EntryKind::File }
    }
}

impl Folder {
    fn new(is_local: bool) -> Self {
        let now = Instant::now();
        Self {
            items: BTreeMap::new(),
            checked: Some(now),
            used: now,
            changes: 0,
            generation: 0,
            is_local,
            heard: 0,
        }
    }
}

pub fn item(name: &[u8], metadata: &Metadata) -> FileItem {
    let metadata = metadata.clone();
    FileItem {
        raw_name: name.into(),
        name: String::from_utf8_lossy(name).into_owned(),
        kind: metadata.kind,
        size: metadata.size,
        modified: metadata.modified,
        mode: metadata.mode,
    }
}

fn version(item: &FileItem) -> Version {
    Version { size: item.size.unwrap_or(0), modified: item.modified }
}

fn name(path: &RemotePath) -> Vec<u8> {
    path.file_name().unwrap_or_default().into()
}

impl State {
    pub fn new(root: RemotePath, follows_links: bool) -> Self {
        Self {
            nodes: Nodes::new(root.clone()),
            folders: HashMap::new(),
            drafts: HashMap::new(),
            aliases: HashMap::new(),
            shown: HashMap::new(),
            links: HashMap::new(),
            behind: follows_links.then(HashMap::new),
            clock: 0,
            moves: 0,
            root,
            started: SystemTime::now(),
            is_mac: cfg!(target_os = "macos"),
            open: HashMap::new(),
        }
    }

    pub fn detached_path(id: NodeId) -> RemotePath {
        RemotePath::new(b"\0").join(id.to_string().as_bytes())
    }

    pub fn is_detached(path: &RemotePath) -> bool {
        path.is_inside(&RemotePath::new(b"\0"))
    }

    pub fn is_held(&self, path: &RemotePath) -> bool {
        names::is_held(path, &self.root, self.is_mac)
    }

    /// Where the server has something, or would have it. `None` if it should not.
    pub fn place(&self, path: &RemotePath) -> Option<RemotePath> {
        if Self::is_detached(path) {
            return None;
        }
        for above in path.ancestry().iter().rev() {
            if let Some(alias) = self.aliases.get(above) {
                return path.rebased(above, &alias.server);
            }
        }
        if !self.is_held(path) {
            return Some(path.clone());
        }
        // Somebody else may have left such things there, so there is nothing to hide.
        let held = path.ancestry().into_iter().find(|above| self.is_held(above))?;
        self.listed(&held).map(|_| path.clone())
    }

    /// Where the server has something, as far as we know.
    pub fn existing(&self, path: &RemotePath) -> Option<RemotePath> {
        if let Some(alias) = self.aliases.get(path) {
            return Some(alias.server.clone());
        }
        let is_there = self.listed(path).is_some();
        is_there.then(|| self.place(path)).flatten()
    }

    fn is_listed(&self, folder: &RemotePath, name: &[u8]) -> bool {
        self.folders.get(folder).is_some_and(|folder| folder.items.contains_key(name))
    }

    fn listed(&self, path: &RemotePath) -> Option<&FileItem> {
        self.folders.get(&path.parent())?.items.get(path.file_name()?)
    }

    pub fn seen(&self, path: &RemotePath) -> Option<Seen> {
        if *path == self.root || path.file_name().is_none() {
            return Some(self.folder_seen(None));
        }
        let itself = self.known(path);
        let is_link = itself.is_some_and(|item| item.kind == EntryKind::Symlink);
        let item = if is_link { self.behind(path).or(itself) } else { itself };
        let version = item.map(version);
        if let Some(draft) = self.drafts.get(path) {
            let state = draft.state();
            let mode = state.mode.or(item.and_then(|item| item.mode)).unwrap_or(0o644);
            return Some(Seen {
                kind: Kind::File,
                is_link,
                size: Some(state.size),
                modified: state.modified,
                mode: mode & 0o777 | 0o600,
                draft: Some(draft.clone()),
                version,
            });
        }
        if self.folders.get(path).is_some_and(|folder| folder.is_local) {
            return Some(self.folder_seen(None));
        }
        let item = item?;
        let kind = match item.kind {
            EntryKind::Directory => {
                return Some(Seen { is_link, ..self.folder_seen(Some(item)) });
            }
            EntryKind::File => Kind::File,
            // Whatever it leads to, unless that is known. Otherwise, whoever deletes a folder would also
            // delete what is in others to which it only has links.
            EntryKind::Symlink => Kind::Link,
            EntryKind::Other => return None,
        };
        let shown = self.shown.get(path).filter(|(known, _)| Some(*known) == version);
        let modified = shown.map(|(_, modified)| *modified).or(item.modified);
        Some(Seen {
            kind,
            is_link,
            size: item.size,
            modified: modified.unwrap_or(self.started),
            mode: item.mode.unwrap_or(0o644) & 0o777 | 0o600,
            draft: None,
            version,
        })
    }

    fn folder_seen(&self, item: Option<&FileItem>) -> Seen {
        Seen {
            kind: Kind::Folder,
            is_link: false,
            size: Some(4096),
            modified: item.and_then(|item| item.modified).unwrap_or(self.started),
            mode: item.and_then(|item| item.mode).unwrap_or(0o755) & 0o777 | 0o700,
            draft: None,
            version: None,
        }
    }

    /// What is in a folder that has been looked at.
    pub fn names(&self, folder: &RemotePath) -> BTreeSet<Vec<u8>> {
        let listed = self.folders.get(folder).into_iter().flat_map(|folder| folder.items.keys());
        let local = self.folders.iter().filter(|(_, folder)| folder.is_local).map(|(path, _)| path);
        let own = self.drafts.keys().chain(self.aliases.keys()).chain(local);
        let own = own.filter(|path| *path != folder && path.parent() == *folder);
        let all = listed.cloned().chain(own.map(name));
        let mut all: BTreeSet<_> = all
            .filter(|name| !is_temporary_name(name) && !(self.is_mac && names::is_deleted(name)))
            .collect();
        if !self.is_mac {
            return all;
        }
        // The system deletes these along with the file that they are about. Whoever deletes everything in
        // a folder would then stumble over those that are gone already.
        let is_about_another = |name: &Vec<u8>| {
            let subject = name.strip_prefix(b"._");
            subject.is_some_and(|subject| all.contains(subject) && !self.is_listed(folder, name))
        };
        let companions: Vec<_> =
            all.iter().filter(|name| is_about_another(name)).cloned().collect();
        for name in companions {
            all.remove(&name);
        }
        all
    }

    /// How something is spelled that may be there.
    pub fn spelled(&self, folder: &RemotePath, name: &[u8]) -> Vec<u8> {
        if !self.is_mac || name.is_ascii() || self.seen(&folder.join(name)).is_some() {
            return name.into();
        }
        let same = self.names(folder).into_iter().find(|other| names::is_same(other, name));
        same.unwrap_or_else(|| name.into())
    }

    pub fn generation(&self, folder: &RemotePath) -> u64 {
        self.folders.get(folder).map_or(0, |folder| folder.generation)
    }

    pub fn use_folder(&mut self, path: &RemotePath) -> Option<&mut Folder> {
        let folder = self.folders.get_mut(path)?;
        folder.used = Instant::now();
        Some(folder)
    }

    /// Takes over what the server says.
    pub fn adopt(&mut self, path: &RemotePath, items: &[FileItem], checked: Instant, heard: u64) {
        self.clock += 1;
        let clock = self.clock;
        let items: BTreeMap<_, _> =
            items.iter().map(|item| (item.raw_name.clone(), item.clone())).collect();
        let folder = self.folders.entry(path.clone()).or_insert_with(|| Folder::new(false));
        folder.checked = Some(checked);
        folder.is_local = false;
        folder.heard = heard;
        if folder.items == items && folder.generation != 0 {
            return;
        }
        let before = std::mem::replace(&mut folder.items, items);
        folder.generation = clock;
        if let Some(behind) = &mut self.behind {
            // It may be another link now.
            let is_same = |name: &[u8]| before.get(name) == folder.items.get(name);
            behind
                .retain(|link, _| link.parent() != *path || link.file_name().is_some_and(is_same));
        }
        // Somebody else has changed these in the meantime. Nothing of ours is in them.
        let outdated = |(other, draft): (&RemotePath, &Arc<Draft>)| {
            let state = draft.state();
            let is_outdated = other.parent() == *path
                && !state.is_dirty
                && state.base.is_some_and(|base| {
                    let known =
                        Version { size: base.size.unwrap_or(state.size), modified: base.modified };
                    let listed = self.listed(other);
                    let is_link = listed.is_some_and(|item| item.kind == EntryKind::Symlink);
                    let item = if is_link { self.behind(other) } else { listed };
                    // Where a link leads to may not have been looked at yet.
                    item.map_or(!is_link, |item| !known.is_listed(item))
                });
            is_outdated.then(|| other.clone())
        };
        let outdated: Vec<_> = self.drafts.iter().filter_map(outdated).collect();
        for path in outdated {
            self.drop_draft_unless(&path, |state| state.is_dirty);
        }
        self.tidy();
    }

    fn tidy(&mut self) {
        if self.folders.len() <= FOLDERS {
            return;
        }
        let mut ages: Vec<_> = self.folders.values().map(|folder| folder.used).collect();
        ages.sort_unstable();
        let limit = ages[FOLDERS / 4];
        let is_mac = self.is_mac;
        self.folders.retain(|path, folder| {
            // See `place`.
            let has_held = || folder.items.keys().any(|name| names::is_held_name(name, is_mac));
            folder.used > limit || folder.is_local || *path == self.root || has_held()
        });
    }

    /// Something in a folder is different, even if the server does not know yet.
    pub fn touch(&mut self, folder: &RemotePath) {
        self.clock += 1;
        if let Some(folder) = self.folders.get_mut(folder) {
            folder.changes += 1;
            folder.generation = self.clock;
        }
    }

    /// The server has this at `path` now, or nothing.
    pub fn put(&mut self, path: &RemotePath, item: Option<FileItem>) {
        self.touch(&path.parent());
        let is_link = self.known(path).is_some_and(|item| item.kind == EntryKind::Symlink);
        if let Some(behind) = &mut self.behind {
            match item {
                // Whoever writes to a link does not replace it.
                Some(item) if is_link && item.kind != EntryKind::Symlink => {
                    let found = Behind { checked: Some(Instant::now()), item: Some(item) };
                    behind.insert(path.clone(), found);
                    return;
                }
                _ => drop(behind.remove(path)),
            }
        }
        if let Some(alias) = self.aliases.get_mut(path) {
            match item {
                Some(item) => alias.item = item,
                None => drop(self.aliases.remove(path)),
            }
        } else if let Some(folder) = self.folders.get_mut(&path.parent()) {
            match item {
                Some(item) => folder.items.insert(name(path), item),
                None => folder.items.remove(&name(path)),
            };
        }
    }

    /// The server has to be asked again before anybody relies on what is known.
    pub fn outdate(&mut self, folder: &RemotePath) {
        if let Some(folder) = self.folders.get_mut(folder) {
            folder.checked = None;
        }
    }

    /// What the server has here, wherever that is.
    pub fn known(&self, path: &RemotePath) -> Option<&FileItem> {
        self.aliases.get(path).map(|alias| &alias.item).or_else(|| self.listed(path))
    }

    fn behind(&self, path: &RemotePath) -> Option<&FileItem> {
        self.behind.as_ref()?.get(path)?.item.as_ref()
    }

    /// How long ago somebody has looked at what is behind a link. `None` if this is not a link, or not one
    /// that is followed. If nobody ever has, that is as long ago as can be.
    pub fn age_behind(&self, path: &RemotePath) -> Option<Duration> {
        let behind = self.behind.as_ref()?;
        if self.known(path)?.kind != EntryKind::Symlink {
            return None;
        }
        let checked = behind.get(path).and_then(|behind| behind.checked);
        Some(checked.map_or(Duration::MAX, |checked| checked.elapsed()))
    }

    /// Whether anything is known about where a link leads.
    pub fn is_followed(&self, path: &RemotePath) -> bool {
        self.behind.as_ref().is_some_and(|behind| behind.contains_key(path))
    }

    /// `None` if there is nothing.
    pub fn put_behind(&mut self, path: &RemotePath, found: Option<&Metadata>) {
        let item = found.map(|metadata| item(&name(path), metadata));
        let Some(behind) = &mut self.behind else { return };
        let before = behind.insert(path.clone(), Behind { checked: Some(Instant::now()), item });
        if before.is_none_or(|before| before.item != behind[path].item) {
            self.touch(&path.parent());
        }
    }

    pub fn set_mode(&mut self, path: &RemotePath, mode: u32) {
        if let Some(item) = self.known(path).cloned() {
            self.put(path, Some(FileItem { mode: Some(mode), ..item }));
        }
    }

    /// Whether there is something in a folder of which the server does not know.
    pub fn has_own(&self, folder: &RemotePath) -> bool {
        let listed = self.folders.get(folder).map(|folder| &folder.items);
        let is_own = |name: &Vec<u8>| listed.is_none_or(|items| !items.contains_key(name));
        self.names(folder).iter().any(is_own)
    }

    /// A folder that was only here is on the server now.
    pub fn settle_folder(&mut self, path: &RemotePath) {
        if let Some(folder) = self.folders.get_mut(path) {
            folder.is_local = false;
            folder.checked = Some(Instant::now());
        }
        let now =
            Metadata { modified: Some(SystemTime::now()), ..Metadata::new(EntryKind::Directory) };
        self.put(path, Some(item(&name(path), &now)));
    }

    pub fn add_folder(&mut self, path: &RemotePath, is_local: bool, heard: u64) {
        self.touch(&path.parent());
        self.clock += 1;
        let folder = Folder { generation: self.clock, heard, ..Folder::new(is_local) };
        self.folders.insert(path.clone(), folder);
    }

    /// For apps that would be confused if a file got older or newer than when they wrote it.
    pub fn show(&mut self, path: &RemotePath, modified: SystemTime) {
        if let Some(item) = self.listed(path) {
            self.shown.insert(path.clone(), (version(item), modified));
        }
    }

    /// Goes back to what the server has.
    pub fn drop_draft(&mut self, path: &RemotePath) {
        self.drop_draft_unless(path, |_| false);
    }

    /// The same, but somebody may be writing to it right now. Returns whether it is gone.
    pub fn drop_draft_unless(
        &mut self,
        path: &RemotePath,
        is_needed: impl FnOnce(&drafts::State) -> bool,
    ) -> bool {
        let Some(draft) = self.drafts.get(path) else { return true };
        if !draft.remove_unless(is_needed) {
            return false;
        }
        self.drafts.remove(path);
        self.touch(&path.parent());
        true
    }

    /// Moves an open file out of its folder so existing handles keep using it while the name is free.
    pub fn detach(
        &mut self,
        folder: NodeId,
        name: &[u8],
        path: &RemotePath,
        hidden: Option<RemotePath>,
    ) -> Option<NodeId> {
        let id = self.nodes.detach(folder, name)?;
        let detached = Self::detached_path(id);
        let draft = self.drafts.remove(path);
        let item = self.known(path).cloned();
        self.forget(path);
        if let Some(draft) = draft {
            let mut inner = draft.state();
            inner.path = detached.clone();
            inner.base = None;
            drop(inner);
            draft.unsave();
            self.drafts.insert(detached.clone(), draft);
        }
        if let (Some(server), Some(item)) = (hidden, item) {
            self.aliases.insert(detached, Alias { server, item });
        }
        Some(id)
    }

    /// Nothing is there any more, on either side.
    pub fn forget(&mut self, path: &RemotePath) {
        self.put(path, None);
        self.drafts.retain(|other, draft| {
            let is_kept = !other.is_inside(path);
            if !is_kept {
                draft.remove();
            }
            is_kept
        });
        self.folders.retain(|other, _| !other.is_inside(path));
        self.aliases.retain(|other, _| !other.is_inside(path));
        self.shown.retain(|other, _| !other.is_inside(path));
        self.links.retain(|other, _| !other.is_inside(path));
        if let Some(behind) = &mut self.behind {
            behind.retain(|other, _| !other.is_inside(path));
        }
    }

    /// From now on, everything at `from` is at `to`. If the server has it by another name, that is
    /// `alias`.
    pub fn moved(&mut self, from: &RemotePath, to: &RemotePath, alias: Option<RemotePath>) {
        fn rekey<T>(map: &mut HashMap<RemotePath, T>, from: &RemotePath, to: &RemotePath) {
            let moved = map.extract_if(|path, _| path.is_inside(from)).collect::<Vec<_>>();
            map.extend(moved.into_iter().map(|(path, value)| {
                let path = path.rebased(from, to).unwrap_or(path);
                (path, value)
            }));
        }
        let known = self.aliases.remove(from);
        let item = known.map(|alias| alias.item).or_else(|| self.listed(from).cloned());
        let moved = self.behind.iter_mut().flat_map(|all| all.extract_if(|p, _| p.is_inside(from)));
        let moved: Vec<_> = moved.collect();
        self.moves += 1;
        self.forget(to);
        self.put(from, None);
        rekey(&mut self.drafts, from, to);
        rekey(&mut self.folders, from, to);
        rekey(&mut self.aliases, from, to);
        rekey(&mut self.shown, from, to);
        // Those that are relative lead elsewhere now.
        self.links.clear();
        for (path, draft) in &self.drafts {
            draft.state().path = path.clone();
        }
        if let Some(item) = item {
            let item = FileItem {
                raw_name: name(to),
                name: String::from_utf8_lossy(&name(to)).into_owned(),
                ..item
            };
            // What is in a folder that is elsewhere is there as well.
            match alias.filter(|server| self.place(to).as_ref() != Some(server)) {
                Some(server) => drop(self.aliases.insert(to.clone(), Alias { server, item })),
                None => self.put(to, Some(item)),
            }
        }
        // Nothing becomes something else by being moved. But it has to be looked at again soon.
        if let Some(behind) = &mut self.behind {
            behind.extend(moved.into_iter().filter_map(|(path, known)| {
                Some((path.rebased(from, to)?, Behind { checked: None, ..known }))
            }));
        }
        self.touch(&to.parent());
    }

    /// Everything in a folder that the server does not have where it appears to be, from the top down.
    pub fn own(&self, folder: &RemotePath) -> (Vec<RemotePath>, Vec<(RemotePath, RemotePath)>) {
        let is_own = |path: &RemotePath| path.is_inside(folder);
        let folders = self.folders.iter().filter(|(path, folder)| folder.is_local && is_own(path));
        let mut folders: Vec<_> = folders.map(|(path, _)| path.clone()).collect();
        folders.sort_unstable();
        let aliases = self.aliases.iter().filter(|(path, _)| is_own(path));
        (folders, aliases.map(|(path, alias)| (path.clone(), alias.server.clone())).collect())
    }

    /// What the server has here, and where if it is elsewhere. For [`put_back`](Self::put_back).
    pub fn kept(&self, path: &RemotePath) -> Option<(FileItem, Option<RemotePath>)> {
        let server = self.aliases.get(path).map(|alias| alias.server.clone());
        self.known(path).map(|item| (item.clone(), server))
    }

    /// The server still has what it had before something from here was moved to `path`.
    pub fn put_back(&mut self, path: &RemotePath, (item, server): (FileItem, Option<RemotePath>)) {
        match server {
            Some(server) => {
                self.aliases.insert(path.clone(), Alias { server, item });
                self.touch(&path.parent());
            }
            None => self.put(path, Some(item)),
        }
    }

    /// The server has it where it appears to be.
    pub fn settle_alias(&mut self, path: &RemotePath) {
        if let Some(alias) = self.aliases.remove(path) {
            self.put(path, Some(alias.item));
        }
    }

    /// Where something is on the drive, as names from its root.
    pub fn route(&self, id: NodeId) -> Option<Vec<Vec<u8>>> {
        let (top, _) = self.nodes.depth(id)?;
        let path = self.nodes.path(id)?;
        let below: &RemotePath = if top == ROOT { &self.root } else { &"/".into() };
        let mut route = if top == SERVER { vec![names::OUTSIDE.to_vec()] } else { vec![] };
        route.extend(steps_below(&path, below));
        Some(route)
    }

    /// The same for something on the server.
    pub fn route_to(&self, target: &RemotePath) -> Option<Vec<Vec<u8>>> {
        // Only the drive may supply parent steps. A server's answer must never let
        // the kernel walk out of the mount, even when it starts with our root.
        if !target.as_bytes().starts_with(b"/") || target.as_bytes().contains(&0) {
            return None;
        }
        let target = target.normalized();
        if target.is_inside(&self.root) {
            return Some(steps_below(&target, &self.root));
        }
        let mut route = vec![names::OUTSIDE.to_vec()];
        route.extend(steps_below(&target, &"/".into()));
        Some(route)
    }
}

fn steps_below(path: &RemotePath, folder: &RemotePath) -> Vec<Vec<u8>> {
    let rest = path.as_bytes().strip_prefix(folder.as_bytes()).unwrap_or(path.as_bytes());
    rest.split(|byte| *byte == b'/').filter(|name| !name.is_empty()).map(Into::into).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str, size: u64) -> FileItem {
        let metadata = Metadata { size: Some(size), ..Metadata::new(EntryKind::File) };
        item(name.as_bytes(), &metadata)
    }

    fn state(items: &[FileItem]) -> State {
        let mut state = State::new("/home".into(), false);
        state.is_mac = cfg!(unix);
        state.adopt(&"/home".into(), items, Instant::now(), 0);
        state
    }

    /// Names that this system keeps for itself.
    #[cfg(unix)]
    const PRIVATE: [&str; 3] = [".DS_Store", "._a", ".TemporaryItems"];
    #[cfg(windows)]
    const PRIVATE: [&str; 3] = ["desktop.ini", "Thumbs.db", "thumbs.db"];

    #[test]
    fn what_is_private_has_no_place_on_the_server_unless_it_is_there() {
        let [there, here, folder] = PRIVATE;
        let home = RemotePath::from("/home");
        let mut state = state(&[file(there, 1), file("a", 2)]);
        assert_eq!(state.place(&home.join(there)), Some(home.join(there)));
        assert_eq!(state.place(&home.join(here)), None);
        assert_eq!(state.place(&home.join("b")), Some(home.join("b")));

        let folder = home.join(folder);
        state.add_folder(&folder, true, 0);
        let (from, to) = (home.join("a"), folder.join("x"));
        state.moved(&from, &to, Some("/home/.a.starport-backup".into()));
        assert!(state.seen(&from).is_none());
        assert_eq!(state.seen(&to).unwrap().size, Some(2));
        assert_eq!(state.existing(&to), Some("/home/.a.starport-backup".into()));
        assert_eq!(state.names(&folder).len(), 1);
        state.moved(&to, &from, None);
        assert_eq!(state.existing(&from), Some(from.clone()));
        assert!(state.existing(&to).is_none() && state.seen(&to).is_none());
    }

    #[test]
    fn everything_that_changes_is_noticed() {
        let mut state = state(&[file("a", 2)]);
        let home = RemotePath::from("/home");
        let first = state.generation(&home);
        state.adopt(&home, &[file("a", 2)], Instant::now(), 0);
        assert_eq!(state.generation(&home), first, "nothing is new");
        state.adopt(&home, &[file("a", 3)], Instant::now(), 0);
        let second = state.generation(&home);
        state.put(&"/home/b".into(), Some(file("b", 1)));
        assert!(second > first && state.generation(&home) > second);
        assert_eq!(state.names(&home).len(), 2);
        state.forget(&"/home/a".into());
        assert_eq!(state.names(&home).len(), 1);
    }

    #[test]
    fn times_are_kept_until_the_server_has_something_else() {
        let mut state = state(&[file("a", 2)]);
        let (path, time) = (RemotePath::from("/home/a"), SystemTime::UNIX_EPOCH);
        state.show(&path, time);
        assert_eq!(state.seen(&path).unwrap().modified, time);
        state.adopt(&"/home".into(), &[file("a", 3)], Instant::now(), 0);
        assert_ne!(state.seen(&path).unwrap().modified, time);
    }

    #[test]
    fn a_link_looks_like_what_it_leads_to() {
        let mut state = State::new("/home".into(), true);
        let (home, link) = (RemotePath::from("/home"), RemotePath::from("/home/a"));
        let itself = item(b"a", &Metadata::new(EntryKind::Symlink));
        state.adopt(&home, std::slice::from_ref(&itself), Instant::now(), 0);
        assert_eq!(state.age_behind(&link), Some(Duration::MAX));
        assert_eq!(state.seen(&link).unwrap().kind, Kind::Link);

        state.put_behind(&link, Some(&Metadata::new(EntryKind::Directory)));
        let seen = state.seen(&link).unwrap();
        assert!(seen.is_link && seen.kind == Kind::Folder);
        state.moved(&link, &"/home/b".into(), None);
        let link = RemotePath::from("/home/b");
        assert_eq!(state.seen(&link).unwrap().kind, Kind::Folder);
        assert_eq!(state.age_behind(&link), Some(Duration::MAX), "it may be elsewhere now");

        // Writing to it does not replace it, unlike what somebody else does.
        state.put(&link, Some(file("b", 7)));
        let seen = state.seen(&link).unwrap();
        assert_eq!((seen.is_link, seen.kind, seen.size), (true, Kind::File, Some(7)));
        state.adopt(&home, &[file("b", 7)], Instant::now(), 0);
        assert!(!state.seen(&link).unwrap().is_link);
        state.adopt(&home, &[item(b"b", &Metadata::new(EntryKind::Symlink))], Instant::now(), 0);
        assert_eq!(state.seen(&link).unwrap().kind, Kind::Link, "this is another one");
    }

    #[test]
    fn links_find_their_way() {
        let state = state(&[]);
        let route = |path: &str| {
            let names = state.route_to(&path.into()).unwrap();
            String::from_utf8(names.join(&b'/')).unwrap()
        };
        assert_eq!(route("/home/a/b"), "a/b");
        assert_eq!(route("/etc/hosts"), ".server/etc/hosts");
        assert_eq!(route("/home2"), ".server/home2");
        assert_eq!(route("/home"), "");
        assert_eq!(route("/home/../../../../../.zshrc"), ".server/.zshrc");
        assert_eq!(route("/home/dir/../a"), "a");
        assert_eq!(state.route_to(&"../a".into()), None);
        assert_eq!(state.route_to(&"/home/..\0/a".into()), None);
    }
}
