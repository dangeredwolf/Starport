//! Finding files and changing them. Like in version 3, following links is up to us, but a request can go
//! down several folders at once.

use std::{collections::VecDeque, sync::Arc, time::SystemTime};

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::{
    StreamExt, TryStreamExt,
    future::{BoxFuture, ready},
    stream,
};
use starport_text::text;
use tokio::time::Duration;

use super::{
    super::{
        data::{Contents, Read, Reader, Writer, Written, fetch_small, grew, store_small},
        files::{
            LISTING, LOOKUPS, MOST_LINKS, NAMES, NEW_FILE, NEW_FOLDER, only_leads_to_shares, parts,
            without_trailing_dot,
        },
    },
    client::{Answer, Client, Line, Opened, Refusal, needs_kerberos, nonsense},
    wire::{
        self, Access, Attributes, Change, Done, Handle, How, KERBEROS, Op, StateId, Status, Which,
        kind,
    },
};
use crate::{
    Entry, EntryKind, Error, ErrorKind, Metadata, Onto, Purpose, RemotePath, Result, Space,
    remote::{differs_in_case, is_same_entry, is_upload_temporary, temporary_name},
};

/// How many folders to go down at once. Servers do not take more than 16 steps in one request, and some
/// take fewer.
const DEPTH: usize = 6;
/// How deep the folders that only lead to shares may be.
const MOST_ABOVE: usize = 16;
/// In what a folder allows, looking up what is in it.
const LOOKUP: u32 = 2;

#[derive(Debug, Clone)]
pub struct Node {
    pub handle: Handle,
    pub attributes: Arc<Attributes>,
    /// Whether another share or file system begins here. Not every server says so, see
    /// [`Files::is_shared`].
    is_share: bool,
}

/// What there is at the end of a path. All links have been followed, except where the last one is what
/// was asked for.
struct Place {
    path: RemotePath,
    /// Which folder it is in, except for the root.
    folder: Option<Node>,
    /// `None` if there is nothing, but could be.
    node: Option<Node>,
}

/// One connection's view of the files. Any number of things may be done with it at once.
pub struct Files {
    line: Arc<Line>,
}

impl Files {
    pub async fn open(client: &Arc<Client>, purpose: Option<Purpose>) -> Result<Self> {
        let is_urgent = matches!(purpose, Some(Purpose::Browsing | Purpose::Edits));
        Ok(Self { line: client.connect(is_urgent).await? })
    }

    pub fn is_open(&self) -> bool {
        self.line.channel.is_open()
    }

    pub async fn ping(&self) -> Result<()> {
        self.line.channel.check(wire::PROGRAM, wire::VERSION).await
    }

    fn client(&self) -> &Client {
        &self.line.client
    }

    fn explain(&self, path: &RemotePath, refusal: Refusal) -> Error {
        explain(path, self.line.channel.uid(), refusal)
    }

    async fn ask(&self, path: &RemotePath, ops: &[Op<'_>]) -> Result<Vec<Done>> {
        self.line.ask(ops).await.map_err(|refusal| self.explain(path, refusal))
    }

    // Finding

    /// Where to start: the folder with all of the shares in it, or the only one.
    pub async fn home(&self) -> Result<RemotePath> {
        if let Some(home) = self.client().home() {
            return Ok(home);
        }
        let mut home = RemotePath::from("/");
        let mut here = home.clone();
        for _ in 0..MOST_ABOVE {
            let place = match self.find_at(&here, &here, true, false).await {
                Ok(place) => place,
                Err(error) if error.is_transient() => return Err(error),
                Err(_) => break,
            };
            let Some(node) = place.node.filter(|node| node.attributes.kind == kind::FOLDER) else {
                break;
            };
            if node.is_share {
                home = here.clone();
            }
            // Longer ones are not on the way to anything.
            let first = match self.page(&here, &node.handle, (0, 0), (NAMES, Which::SHARED)).await {
                Ok(page) => page,
                Err(error) if error.is_transient() => return Err(error),
                Err(_) => break,
            };
            let [only] = &first.entries[..] else {
                if first.entries.iter().any(|entry| leads_elsewhere(entry, &node)) {
                    home = here;
                }
                break;
            };
            if !first.is_end || !is_folder(&only.attributes) {
                break;
            }
            here = here.join(&only.name);
        }
        self.client().note_home(home.clone());
        Ok(home)
    }

    async fn absolute(&self, path: &RemotePath) -> Result<RemotePath> {
        Ok(match path.as_bytes() {
            [b'/', ..] => path.clone(),
            b"." => self.home().await?,
            relative => self.home().await?.join(relative),
        })
    }

    /// Follows `path` to its end. `follow` is about the last part of it. Fails if anything before that
    /// is missing. When `use_cache` is false, walks from the root without relying on where folders were
    /// before.
    async fn find(&self, path: &RemotePath, follow: bool, use_cache: bool) -> Result<Place> {
        self.find_at(path, &self.absolute(path).await?, follow, use_cache).await
    }

    async fn find_at(
        &self,
        path: &RemotePath,
        absolute: &RemotePath,
        follow: bool,
        mut use_cache: bool,
    ) -> Result<Place> {
        loop {
            match self.walk(path, absolute, follow, use_cache).await {
                // Folders may have been replaced by others since.
                Err(Lost::Stale(_)) if use_cache => {
                    self.client().forget_folder(&"/".into());
                    use_cache = false;
                }
                Err(Lost::Stale(error) | Lost::Other(error)) => return Err(error),
                Ok(place) => return Ok(place),
            }
        }
    }

    async fn walk(
        &self,
        path: &RemotePath,
        absolute: &RemotePath,
        follow: bool,
        use_cache: bool,
    ) -> Result<Place, Lost> {
        let mut links = 0;
        let mut rest = parts(absolute.as_bytes());
        // There are no links in this. `at` is `None` as long as we have not been there.
        let mut here = RemotePath::from("/");
        let mut at: Option<Node> = None;
        let mut above: Option<Node> = None;
        'on: loop {
            if at.is_none() && use_cache {
                // Begin as far down as we have been before. What is at the end is always looked up.
                let known = (1..=rest.iter().take_while(|part| *part != b"..").count())
                    .rev()
                    .filter(|count| *count < rest.len())
                    .find_map(|count| {
                        let folder = rest.iter().take(count).fold(here.clone(), |p, n| p.join(n));
                        Some((count, self.client().folder(&folder)?, folder))
                    });
                if let Some((count, node, folder)) = known {
                    rest.drain(..count);
                    (here, at, above) = (folder, Some(node), None);
                }
            }
            if rest.front().is_some_and(|part| part == b"..") {
                rest.pop_front();
                // Start over from the top, now without this.
                rest = parts(here.parent().as_bytes()).into_iter().chain(rest).collect();
                (here, at, above) = ("/".into(), None, None);
                continue;
            }
            if rest.is_empty()
                && let Some(node) = at
            {
                return Ok(Place { path: here, folder: above, node: Some(node) });
            }

            // Getting to where we begin takes one or two steps, and each folder another two. The first
            // request may have no room for any.
            let most = self.line.term(None).await?.most_operations();
            let depth = match &at {
                Some(_) => (most.saturating_sub(1) / 2).clamp(1, DEPTH),
                None => (most.saturating_sub(2) / 2).min(DEPTH),
            };
            let names: Vec<_> =
                rest.iter().take_while(|part| *part != b"..").take(depth).cloned().collect();
            let mut ops = match &at {
                Some(node) => vec![Op::Use(node.handle.clone())],
                None => vec![Op::Root, Op::Attributes(Which::FILE)],
            };
            for name in &names {
                ops.extend([Op::Lookup(name), Op::Attributes(Which::FILE)]);
            }
            let (done, refused) = match self.line.ask(&ops).await {
                Ok(done) => (done, None),
                Err(Refusal::Status(status, done)) => (done, Some(status)),
                Err(refusal) => return Err(self.explain(path, refusal).into()),
            };
            let is_named = done.len().is_multiple_of(2) == at.is_some();
            let mut found = done.into_iter().filter_map(|done| match done {
                Done::Attributes(attributes) => Some(*attributes),
                _ => None,
            });
            if at.is_none() {
                match found.next() {
                    Some(attributes) => at = Some(node(&here, attributes, None)?),
                    None => {
                        let status = refused.ok_or_else(nonsense)?;
                        return Err(self.refused(&here, None, status, true).await);
                    }
                }
                if names.is_empty() {
                    continue;
                }
            }
            for (name, attributes) in names.iter().zip(found) {
                let folder = at.clone().ok_or_else(nonsense)?;
                let next = here.join(name);
                let node = node(&next, attributes, Some(&folder))?;
                rest.pop_front();
                if node.attributes.kind == kind::LINK && (follow || !rest.is_empty()) {
                    links += 1;
                    if links > MOST_LINKS {
                        return Err(Error::new(
                            ErrorKind::Server,
                            text!("{path}: these links lead in circles"),
                        )
                        .into());
                    }
                    let ops = [Op::Use(node.handle.clone()), Op::ReadLink];
                    let done = self.ask(&next, &ops).await?;
                    let Some(Done::Target(target)) = done.into_iter().nth(1) else {
                        return Err(nonsense().into());
                    };
                    rest = parts(&target).into_iter().chain(rest).collect();
                    if target.starts_with(b"/") {
                        // We go by the server's paths, and can only hope that its links do as well.
                        (here, at, above) = ("/".into(), None, None);
                    }
                    continue 'on;
                }
                if node.attributes.kind == kind::FOLDER {
                    self.client().note_folder(next.clone(), node.clone());
                }
                (here, above, at) = (next, Some(folder), Some(node));
            }
            if let Some(status) = refused {
                let folder = at.ok_or_else(nonsense)?;
                let next = rest.front().map(|name| here.join(name)).unwrap_or(here);
                if status == Status::NOENT {
                    return match rest.len() {
                        1 => Ok(Place { path: next, folder: Some(folder), node: None }),
                        _ => Err(Error::not_found(&next).into()),
                    };
                }
                return Err(self.refused(&next, Some((&folder, &rest)), status, is_named).await);
            }
        }
    }

    /// Finds out why the server does not let us get to `path`, which is the first part of `rest`.
    /// `was_found` is whether it only complained once we were there.
    async fn refused(
        &self,
        path: &RemotePath,
        from: Option<(&Node, &VecDeque<Vec<u8>>)>,
        status: Status,
        was_found: bool,
    ) -> Lost {
        let host = &self.client().host;
        let error = self.explain(path, Refusal::Status(status, vec![]));
        match status {
            Status::STALE | Status::BADHANDLE | Status::FHEXPIRED => return Lost::Stale(error),
            Status::WRONGSEC => {
                if let Some((folder, rest)) = from
                    && let Some(name) = rest.front()
                    && let Ok(done) =
                        self.line.ask(&[Op::Use(folder.handle.clone()), Op::Flavors(name)]).await
                    && let Some(Done::Flavors(flavors)) = done.last()
                    && !flavors.contains(&KERBEROS)
                {
                    return Lost::Other(error);
                }
                return Lost::Other(needs_kerberos(path));
            }
            Status::PERM | Status::ACCESS => {}
            _ => return Lost::Other(error),
        }
        // Files say who may use them, and shares which devices.
        let is_allowed = async {
            let Some((folder, _)) = from.filter(|_| !was_found) else { return true };
            let ops = [Op::Use(folder.handle.clone()), Op::Allows(LOOKUP)];
            matches!(self.line.ask(&ops).await.as_deref(), Ok([_, Done::Allowed(what)]) if what & LOOKUP != 0)
        };
        if !is_allowed.await {
            return Lost::Other(error);
        }
        let reason = super::super::shares::not_shared(host, self.line.channel.is_reserved);
        Lost::Other(Error::new(ErrorKind::PermissionDenied, format!("{path}: {reason}")))
    }

    async fn find_thing(&self, path: &RemotePath, use_cache: bool) -> Result<(Place, Node)> {
        let mut place = self.find(path, true, use_cache).await?;
        let node = place.node.take().ok_or_else(|| Error::not_found(path))?;
        Ok((place, node))
    }

    /// The folder that something is in, or will be, and its name there. Does not follow a final
    /// symlink.
    async fn find_folder(&self, path: &RemotePath) -> Result<(RemotePath, Node, Vec<u8>)> {
        let name = path.file_name().ok_or_else(|| {
            Error::new(ErrorKind::InvalidInput, text!("{path} is not the name of anything"))
        })?;
        let parent = self.absolute(path).await?.parent();
        let place = self.find(&parent, true, false).await?;
        let folder = place.node.ok_or_else(|| Error::not_found(&parent))?;
        Ok((place.path, folder, name.to_vec()))
    }

    async fn look_up(&self, path: &RemotePath, folder: &Node, name: &[u8]) -> Result<Option<Node>> {
        let ops = [Op::Use(folder.handle.clone()), Op::Lookup(name), Op::Attributes(Which::FILE)];
        match self.line.ask(&ops).await {
            Err(Refusal::Status(Status::NOENT, _)) => Ok(None),
            Err(refusal) => Err(self.explain(path, refusal)),
            Ok(done) => match done.into_iter().nth(2) {
                Some(Done::Attributes(attributes)) => {
                    Ok(Some(node(path, *attributes, Some(folder))?))
                }
                _ => Err(nonsense()),
            },
        }
    }

    /// Whether there is nothing in a folder but the way to shares. The server does not say so, but it is
    /// the only kind that has nothing but folders on other file systems. Only asked once something was
    /// refused there.
    fn leads_to_shares<'a>(
        &'a self,
        path: &'a RemotePath,
        folder: &'a Node,
        depth: usize,
    ) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            // The beginning says enough.
            let Ok(page) = self.page(path, &folder.handle, (0, 0), (8 * 1024, Which::SHARED)).await
            else {
                return false;
            };
            for entry in &page.entries {
                if leads_elsewhere(entry, folder) {
                    continue;
                }
                // Some servers have one file system for all of what is above the shares.
                let Some(handle) = entry
                    .attributes
                    .handle
                    .clone()
                    .filter(|_| depth < MOST_ABOVE && entry.attributes.kind == kind::FOLDER)
                else {
                    return false;
                };
                let attributes = Arc::new(entry.attributes.clone());
                let inner = Node { handle, attributes, is_share: false };
                if !self.leads_to_shares(&path.join(&entry.name), &inner, depth + 1).await {
                    return false;
                }
            }
            !page.entries.is_empty()
        })
    }

    /// Why something in `folder` couldn't be changed.
    async fn not_changed(
        &self,
        path: &RemotePath,
        (at, folder): (&RemotePath, &Node),
        refusal: Refusal,
    ) -> Error {
        if let Refusal::Status(Status::ROFS | Status::PERM | Status::ACCESS, _) = &refusal
            && self.leads_to_shares(at, folder, 0).await
        {
            return only_leads_to_shares(path);
        }
        self.explain(path, refusal)
    }

    /// Shares are up to whoever runs the server.
    pub async fn check_removable(&self, path: &RemotePath) -> Result<()> {
        let place = self.find(path, false, false).await?;
        let node = place.node.ok_or_else(|| Error::not_found(path))?;
        if self.is_shared(place.folder.as_ref(), &node).await? {
            return Err(only_leads_to_shares(path));
        }
        if node.attributes.kind != kind::FOLDER {
            return Ok(());
        }
        let mut at = (0, 0);
        loop {
            let page = self.page(path, &node.handle, at, (LISTING, Which::SHARED)).await?;
            if page.entries.iter().any(|entry| leads_elsewhere(entry, &node)) {
                return Err(only_leads_to_shares(path));
            }
            match page.next {
                Some(next) if !page.is_end => at = next,
                _ => break,
            }
        }
        match self.leads_to_shares(&place.path, &node, 0).await {
            true => Err(only_leads_to_shares(path)),
            false => Ok(()),
        }
    }

    /// Whether a share begins at `node`, which is in `folder`.
    async fn is_shared(&self, folder: Option<&Node>, node: &Node) -> Result<bool> {
        let Some(folder) = folder.filter(|_| !node.is_share) else { return Ok(true) };
        if node.attributes.kind != kind::FOLDER || node.attributes.share.is_some() {
            return Ok(false);
        }
        // The server does not say. But it would not move anything from one share to another, and there is
        // no harm in asking it to do that with something that does not exist.
        let name = temporary_name(&"/".into(), "probe");
        let ops = [
            Op::Use(folder.handle.clone()),
            Op::Save,
            Op::Use(node.handle.clone()),
            Op::Rename(&name, &name),
        ];
        match self.line.ask(&ops).await {
            Err(Refusal::Status(Status::XDEV, _)) => Ok(true),
            Err(Refusal::Failed(error)) => Err(error),
            _ => Ok(false),
        }
    }

    /// Only whether it is a share, for one of many folders in one that is being deleted.
    pub async fn check_not_shared(&self, path: &RemotePath) -> Result<()> {
        let place = self.find(path, false, true).await?;
        let node = place.node.ok_or_else(|| Error::not_found(path))?;
        match self.is_shared(place.folder.as_ref(), &node).await? {
            true => Err(only_leads_to_shares(path)),
            false => Ok(()),
        }
    }

    pub async fn stat(&self, path: &RemotePath, follow: bool) -> Result<Metadata> {
        let node =
            self.find(path, follow, true).await?.node.ok_or_else(|| Error::not_found(path))?;
        Ok(metadata(&node.attributes))
    }

    pub async fn resolve(&self, path: &RemotePath) -> Result<RemotePath> {
        Ok(self.find(path, true, true).await?.path)
    }

    pub async fn space(&self, folder: &RemotePath) -> Result<Option<Space>> {
        let (_, node) = self.find_thing(folder, true).await?;
        let ops = [Op::Use(node.handle), Op::Attributes(Which::SPACE)];
        match self.ask(folder, &ops).await?.into_iter().nth(1) {
            Some(Done::Attributes(found)) => Ok(found
                .space_total
                .zip(found.space_available)
                .map(|(total, available)| Space { total, available })),
            _ => Err(nonsense()),
        }
    }

    // Listing

    async fn page(
        &self,
        path: &RemotePath,
        folder: &Handle,
        (cookie, verifier): (u64, u64),
        (size, which): (u32, Which),
    ) -> Result<Page> {
        let all = self.line.term(None).await?.largest_page(size);
        let names = NAMES.min(all);
        let list =
            |which| [Op::Use(folder.clone()), Op::List { cookie, verifier, names, all, which }];
        let mut has_details = true;
        let mut answer = self.line.ask(&list(which)).await;
        if which == Which::SHARED && matches!(answer, Err(Refusal::Status(..))) {
            // Ganesha does not say where shares are, which fails the whole listing.
            answer = self.line.ask(&list(Which::LISTED)).await;
        }
        if let Err(Refusal::Status(Status::WRONGSEC | Status::MOVED, _)) = &answer {
            // Neither if any of what is in there needs another login. Names alone are fine.
            has_details = false;
            answer = self.line.ask(&list(Which::ERROR)).await;
        }
        let done = answer.map_err(|refusal| self.explain(path, refusal))?;
        let Some(Done::Page { verifier, mut entries, is_end }) = done.into_iter().nth(1) else {
            return Err(nonsense());
        };
        let next = entries.last().map(|last| (last.cookie, verifier));
        if !is_end && next.is_none_or(|(next, _)| next == cookie) {
            return Err(Error::new(
                ErrorKind::Server,
                text!("{path}: the server does not get to the end of this folder"),
            ));
        }
        if !has_details {
            entries = self.describe(path, folder, entries).await?;
        }
        Ok(Page { entries, next, is_end })
    }

    /// Adds what the listing left out, one by one.
    async fn describe(
        &self,
        path: &RemotePath,
        folder: &Handle,
        entries: Vec<wire::Listed>,
    ) -> Result<Vec<wire::Listed>> {
        let describe = |mut entry: wire::Listed| async move {
            let ops =
                [Op::Use(folder.clone()), Op::Lookup(&entry.name), Op::Attributes(Which::FILE)];
            let found = self.line.ask(&ops).await;
            match found {
                Ok(done) => match done.into_iter().nth(2) {
                    Some(Done::Attributes(attributes)) => entry.attributes = *attributes,
                    _ => return Err(nonsense()),
                },
                // Deleted in the meantime.
                Err(Refusal::Status(Status::NOENT, _)) => return Ok(None),
                Err(Refusal::Status(status, _)) => entry.attributes.error = Some(status),
                Err(refusal) => return Err(self.explain(path, refusal)),
            }
            Ok(Some(entry))
        };
        let described = stream::iter(entries.into_iter().map(describe)).buffered(LOOKUPS);
        described.try_filter_map(|entry| ready(Ok(entry))).try_collect().await
    }

    pub async fn list(
        &self,
        path: &RemotePath,
        on_batch: &mut (dyn FnMut(Vec<Entry>) + Send),
    ) -> Result<()> {
        let (place, folder) = self.find_thing(path, true).await?;
        let mut at = (0, 0);
        loop {
            let page = self.page(path, &folder.handle, at, (LISTING, Which::LISTED)).await?;
            let mut batch = Vec::with_capacity(page.entries.len());
            for entry in page.entries {
                if matches!(&entry.name[..], b"." | b"..") {
                    continue;
                }
                let is_share = leads_elsewhere(&entry, &folder);
                let kind = entry.attributes.kind;
                batch.push(Entry {
                    name: entry.name.to_vec(),
                    metadata: match entry.attributes.error {
                        None => metadata(&entry.attributes),
                        // This can only be a share that we may not see.
                        Some(_) if is_share => Metadata::new(EntryKind::Directory),
                        // It is there, but that is all we get to know.
                        Some(_) => Metadata::new(EntryKind::Other),
                    },
                });
                // Where there is a share, some have the folder that is below it here.
                if kind == kind::FOLDER
                    && !is_share
                    && let Some(handle) = entry.attributes.handle.clone()
                {
                    let attributes = Arc::new(entry.attributes);
                    let node = Node { handle, attributes, is_share };
                    self.client().note_folder(place.path.join(&entry.name), node);
                }
            }
            if !batch.is_empty() {
                on_batch(batch);
            }
            match page.next {
                Some(next) if !page.is_end => at = next,
                _ => return Ok(()),
            }
        }
    }

    // Changing

    pub async fn make_dir(&self, path: &RemotePath) -> Result<()> {
        let path = &without_trailing_dot(path);
        if self.absolute(path).await?.as_bytes() == b"/" {
            return Err(Error::already_exists(path));
        }
        let (at, folder, name) = self.find_folder(path).await?;
        let change = Change { mode: Some(NEW_FOLDER), ..Change::default() };
        let ops = [Op::Use(folder.handle.clone()), Op::MakeFolder(&name, change)];
        match self.line.ask(&ops).await {
            Ok(_) => Ok(()),
            Err(refusal) => {
                // Some would rather say that nothing can be created there.
                if !matches!(&refusal, Refusal::Status(Status::EXIST, _) | Refusal::Failed(_))
                    && matches!(self.look_up(path, &folder, &name).await, Ok(Some(_)))
                {
                    return Err(Error::already_exists(path));
                }
                Err(self.not_changed(path, (&at, &folder), refusal).await)
            }
        }
    }

    pub async fn symlink(&self, path: &RemotePath, target: &[u8]) -> Result<()> {
        let (at, folder, name) = self.find_folder(path).await?;
        let change = Change { mode: Some(0o777), ..Change::default() };
        let ops = [Op::Use(folder.handle.clone()), Op::MakeLink(&name, target, change)];
        match self.line.ask(&ops).await {
            Ok(_) => Ok(()),
            Err(refusal) => Err(self.not_changed(path, (&at, &folder), refusal).await),
        }
    }

    pub async fn remove_file(&self, path: &RemotePath) -> Result<()> {
        let (at, folder, name) = self.find_folder(path).await?;
        let ops = [
            Op::Use(folder.handle.clone()),
            Op::Lookup(&name),
            // It would delete empty folders as well.
            Op::IsFolder(false),
            Op::Use(folder.handle.clone()),
            Op::Remove(&name),
        ];
        match self.line.ask(&ops).await {
            Ok(_) => Ok(()),
            Err(Refusal::Status(Status::SAME, _)) => {
                Err(self.explain(path, Refusal::Status(Status::ISDIR, vec![])))
            }
            Err(refusal) => Err(self.not_changed(path, (&at, &folder), refusal).await),
        }
    }

    pub async fn remove_dir(&self, path: &RemotePath) -> Result<()> {
        let (at, folder, name) = self.find_folder(path).await?;
        self.client().forget_folder(&at.join(&name));
        // Servers may well delete a share that is empty.
        if let Some(node) = self.look_up(path, &folder, &name).await?
            && self.is_shared(Some(&folder), &node).await?
        {
            return Err(only_leads_to_shares(path));
        }
        let ops = [
            Op::Use(folder.handle.clone()),
            Op::Lookup(&name),
            Op::IsFolder(true),
            Op::Use(folder.handle.clone()),
            Op::Remove(&name),
        ];
        match self.line.ask(&ops).await {
            Ok(_) => Ok(()),
            Err(Refusal::Status(Status::NOT_SAME, done)) => {
                Err(self.explain(path, Refusal::Status(Status::NOTDIR, done)))
            }
            Err(refusal) => Err(self.not_changed(path, (&at, &folder), refusal).await),
        }
    }

    pub async fn rename(&self, from: &RemotePath, to: &RemotePath, replace: bool) -> Result<()> {
        let (from_at, from_folder, from_name) = self.find_folder(from).await?;
        let (to_at, to_folder, to_name) = self.find_folder(to).await?;
        if !replace {
            // Servers replace without asking. As with version 3, LINK does not, but is only for files
            // that are ours alone.
            if is_upload_temporary(&from_name) {
                let Some(file) = self.look_up(from, &from_folder, &from_name).await? else {
                    return Err(Error::not_found(from));
                };
                if file.attributes.kind == kind::FILE {
                    let link = [
                        Op::Use(file.handle),
                        Op::Save,
                        Op::Use(to_folder.handle.clone()),
                        Op::Link(&to_name),
                    ];
                    match self.line.ask(&link).await {
                        Ok(_) => {
                            let folder = from_folder.handle.clone();
                            let remove = [Op::Use(folder), Op::Remove(&from_name)];
                            return match self.line.ask(&remove).await {
                                Ok(_) | Err(Refusal::Status(Status::NOENT, _)) => Ok(()),
                                // All of it is where it belongs, so nobody has to wait for this.
                                Err(Refusal::Status(Status::GRACE, _)) => {
                                    self.remove_later(from_folder.handle, from_name);
                                    Ok(())
                                }
                                Err(refusal) => Err(self.explain(from, refusal)),
                            };
                        }
                        Err(Refusal::Status(Status::EXIST, _)) => {
                            return Err(Error::already_exists(to));
                        }
                        Err(Refusal::Failed(error)) if error.is_transient() => return Err(error),
                        // Not every file system has those.
                        Err(_) => {}
                    }
                }
            }
            if self.look_up(to, &to_folder, &to_name).await?.is_some()
                && !self.only_changes_case(from, to).await?
            {
                return Err(Error::already_exists(to));
            }
        }
        self.client().forget_folder(&from_at.join(&from_name));
        self.client().forget_folder(&to_at.join(&to_name));
        // Ours are never shares.
        if !is_upload_temporary(&from_name) {
            let node = self.look_up(from, &from_folder, &from_name).await?;
            let node = node.ok_or_else(|| Error::not_found(from))?;
            if self.is_shared(Some(&from_folder), &node).await? {
                return Err(only_leads_to_shares(from));
            }
        }
        let ops = [
            Op::Use(from_folder.handle.clone()),
            Op::Save,
            Op::Use(to_folder.handle.clone()),
            Op::Rename(&from_name, &to_name),
        ];
        match self.line.ask(&ops).await {
            Ok(_) => Ok(()),
            Err(refusal) => {
                if let Refusal::Status(
                    Status::ROFS | Status::PERM | Status::ACCESS | Status::XDEV,
                    _,
                ) = &refusal
                    && self.leads_to_shares(&to_at, &to_folder, 0).await
                {
                    return Err(only_leads_to_shares(to));
                }
                Err(self.not_changed(from, (&from_at, &from_folder), refusal).await)
            }
        }
    }

    /// Like [`only_changes_case`](crate::remote::only_changes_case).
    async fn only_changes_case(&self, from: &RemotePath, to: &RemotePath) -> Result<bool> {
        if !differs_in_case(from, to) {
            return Ok(false);
        }
        let mut entries = Vec::new();
        self.list(&from.parent(), &mut |batch| entries.extend(batch)).await?;
        Ok(is_same_entry(&entries, from, to))
    }

    /// Removes the second name of a file that is done, once a server that was restarted lets us. Linux
    /// takes a minute and a half for that, and we wait for up to three.
    fn remove_later(&self, folder: Handle, name: Vec<u8>) {
        let line = self.line.clone();
        tokio::spawn(async move {
            for _ in 0..9 {
                match line.ask(&[Op::Use(folder.clone()), Op::Remove(&name)]).await {
                    Err(Refusal::Status(Status::GRACE, _)) => {}
                    Err(refusal) => {
                        return tracing::debug!(?refusal, "couldn't remove a temporary name");
                    }
                    Ok(_) => return,
                }
            }
        });
    }

    async fn set(&self, path: &RemotePath, change: Change) -> Result<()> {
        let (_, node) = self.find_thing(path, false).await?;
        let ops = [Op::Use(node.handle), Op::Set(StateId::ANONYMOUS, change)];
        self.ask(path, &ops).await.map(drop)
    }

    pub async fn set_mode(&self, path: &RemotePath, mode: u32) -> Result<()> {
        self.set(path, Change { mode: Some(mode & 0o7777), ..Change::default() }).await
    }

    /// Goes by what the server calls them, which does not have to be a number.
    pub async fn check_same_owner(&self, path: &RemotePath, other: &RemotePath) -> Result<()> {
        let (_, node) = self.find_thing(path, false).await?;
        let (_, original) = self.find_thing(other, false).await?;
        let (this, that) = (&node.attributes, &original.attributes);
        match (&this.owner, &this.group) == (&that.owner, &that.group) {
            true => Ok(()),
            false => Err(Error::new(
                ErrorKind::Unsupported,
                text!("{path} does not belong to the same user and group as {other}"),
            )),
        }
    }

    pub async fn set_owner(&self, path: &RemotePath, owner: (u32, u32)) -> Result<()> {
        self.set(path, Change { owner: Some(owner), ..Change::default() }).await
    }

    // What is in files

    async fn open_existing(
        &self,
        place: &Place,
        node: &Node,
        access: Access,
    ) -> Answer<(Opened, Arc<Attributes>)> {
        // Only folders can be the root.
        let folder = place.folder.as_ref().map_or(Bytes::new(), |folder| folder.handle.clone());
        let name = place.path.file_name().unwrap_or_default();
        let file = Some(node.handle.clone());
        match self.line.open(folder, name, file, How::Existing, access).await {
            Ok((opened, attributes)) => Ok((opened, attributes.into())),
            // Version 3 lets owners use their files whatever the permissions are, as programs may have
            // had them open before they changed them. That includes us, when an upload to a read-only
            // file is interrupted. This is the same thing here.
            Err(Refusal::Status(Status::ACCESS | Status::PERM, _))
                if number(&node.attributes.owner) == Some(self.line.channel.uid()) =>
            {
                let opened = Opened::anonymous(&self.line, node.handle.clone()).await;
                Ok((opened.map_err(Refusal::Failed)?, node.attributes.clone()))
            }
            Err(refusal) => Err(refusal),
        }
    }

    fn contents(&self, path: &RemotePath, opened: Opened) -> Arc<dyn Contents> {
        Arc::new(Contents4 { path: path.clone(), opened })
    }

    pub async fn read(&self, path: &RemotePath, offset: u64) -> Result<Reader> {
        let (file, attributes, largest) = self.open_to_read(path).await?;
        Ok(Reader::new(file, path.clone(), offset, attributes.size, largest))
    }

    async fn open_to_read(
        &self,
        path: &RemotePath,
    ) -> Result<(Arc<dyn Contents>, Arc<Attributes>, u32)> {
        let (place, node) = self.find_file(path).await?;
        let opened = self.open_existing(&place, &node, Access::Read).await;
        let (opened, attributes) = opened.map_err(|refusal| self.explain(path, refusal))?;
        let (largest, _) = opened.term.limits(&attributes);
        Ok((self.contents(path, opened), attributes, largest))
    }

    async fn find_file(&self, path: &RemotePath) -> Result<(Place, Node)> {
        let (place, node) = self.find_thing(path, true).await?;
        check_file(path, &node.attributes)?;
        Ok((place, node))
    }

    pub async fn write(&self, path: &RemotePath, offset: u64) -> Result<Writer> {
        let place = self.find(path, true, false).await?;
        let (opened, attributes) = match (&place.node, &place.folder) {
            (None, _) if offset > 0 => return Err(Error::not_found(path)),
            (None, None) => return Err(Error::not_found(path)),
            (None, Some(folder)) => {
                let name = place.path.file_name().unwrap_or_default();
                let how = How::Emptied { mode: NEW_FILE };
                let handle = folder.handle.clone();
                match self.line.open(handle, name, None, how, Access::Write).await {
                    Ok((opened, attributes)) => (opened, attributes.into()),
                    Err(refusal) => {
                        let at = place.path.parent();
                        return Err(self.not_changed(path, (&at, folder), refusal).await);
                    }
                }
            }
            (Some(node), _) => {
                check_file(path, &node.attributes)?;
                let opened = self.open_existing(&place, node, Access::Write).await;
                let (opened, attributes) = opened.map_err(|refusal| self.explain(path, refusal))?;
                if offset == 0 && attributes.size > 0 {
                    let empty = Change { size: Some(0), ..Change::default() };
                    let ops = [Op::Use(opened.file.clone()), Op::Set(opened.state, empty)];
                    self.ask(path, &ops).await?;
                }
                (opened, attributes)
            }
        };
        let (_, largest) = opened.term.limits(&attributes);
        Ok(Writer::new(self.contents(path, opened), path.clone(), offset, largest))
    }

    // Small files, in as few steps as possible

    pub async fn read_small(&self, path: &RemotePath, limit: u64) -> Result<Vec<u8>> {
        let (place, node) = self.find_file(path).await?;
        let size = node.attributes.size;
        if size > limit {
            return Err(Error::new(
                ErrorKind::RemoteChanged,
                text!("{path} grew beyond the small-file limit"),
            ));
        }
        let (largest, _) = self.line.term(None).await?.limits(&node.attributes);
        if size < largest.into() {
            // Without opening it, which servers do not have to accept. One more than there should be
            // shows whether that is all.
            let read = Op::Read { state: StateId::ANONYMOUS, offset: 0, count: size as u32 + 1 };
            match self.line.ask(&[Op::Use(node.handle.clone()), read]).await {
                Ok(done) => {
                    if let Some(Done::Data { is_end: true, data }) = done.into_iter().nth(1) {
                        return match data.len() as u64 > limit {
                            true => Err(grew(path)),
                            false => Ok(data.to_vec()),
                        };
                    }
                }
                Err(Refusal::Failed(error)) => return Err(error.context(path)),
                Err(refusal) => tracing::debug!(?refusal, "opening a small file instead"),
            }
        }
        let opened = self.open_existing(&place, &node, Access::Read).await;
        let (opened, attributes) = opened.map_err(|refusal| self.explain(path, refusal))?;
        let (largest, _) = opened.term.limits(&attributes);
        fetch_small(self.contents(path, opened), path, attributes.size, limit, largest).await
    }

    /// `false` if this takes more care, see [`BulkRemote::write_small`](crate::BulkRemote::write_small).
    pub async fn write_small(&self, path: &RemotePath, data: &[u8], onto: Onto) -> Result<bool> {
        let (at, folder, name) = self.find_folder(path).await?;
        let how = match onto {
            // If it is there, we have been here before and were interrupted.
            Onto::FreshFolder => How::Emptied { mode: NEW_FILE },
            Onto::Anything | Onto::Nothing => How::New { mode: NEW_FILE },
        };
        let handle = || folder.handle.clone();
        match self.line.open(handle(), &name, None, how, Access::Write).await {
            Ok((opened, attributes)) => {
                let stored = self.store(path, path, opened, &attributes, data).await;
                if stored.as_ref().is_err_and(|error| !error.is_transient()) {
                    // Half a file is worse than none.
                    let _ = self.line.ask(&[Op::Use(handle()), Op::Remove(&name)]).await;
                }
                return stored.map(|()| true);
            }
            Err(Refusal::Status(
                Status::EXIST | Status::SYMLINK | Status::WRONG_TYPE | Status::ISDIR,
                _,
            )) => {}
            Err(refusal) => return Err(self.not_changed(path, (&at, &folder), refusal).await),
        }
        if onto == Onto::Nothing {
            return Ok(false);
        }

        let original = match self.look_up(path, &folder, &name).await? {
            Some(node) if node.attributes.kind == kind::FILE => node.attributes,
            _ => return Ok(false),
        };
        // Without those, whoever is more careful can say what is wrong.
        let Some(mode) = original.mode.map(|mode| mode & 0o7777) else { return Ok(false) };
        let temporary = at.join(temporary_name(path, "upload"));
        let temporary_name = temporary.file_name().unwrap_or_default();
        // Nobody may read it who couldn't read the original.
        let how = How::New { mode };
        let (opened, created) =
            match self.line.open(handle(), temporary_name, None, how, Access::Write).await {
                Ok(opened) => opened,
                Err(Refusal::Failed(error)) if error.is_transient() => return Err(error),
                Err(_) => return Ok(false),
            };
        let replace = async {
            if (&created.owner, &created.group, created.mode.map(|mode| mode & 0o7777))
                != (&original.owner, &original.group, Some(mode))
            {
                return Ok(false);
            }
            self.store(path, &temporary, opened, &created, data).await?;
            let ops =
                [Op::Use(handle()), Op::Save, Op::Use(handle()), Op::Rename(temporary_name, &name)];
            self.ask(path, &ops).await?;
            Ok(true)
        };
        let replaced = replace.await;
        if !matches!(replaced, Ok(true)) {
            let _ = self.line.ask(&[Op::Use(handle()), Op::Remove(temporary_name)]).await;
        }
        replaced
    }

    /// `at` is where the file is for now, and `path` what it is about.
    async fn store(
        &self,
        path: &RemotePath,
        at: &RemotePath,
        opened: Opened,
        attributes: &Attributes,
        data: &[u8],
    ) -> Result<()> {
        let (_, largest) = opened.term.limits(attributes);
        if data.is_empty() {
            opened.close().await;
            return Ok(());
        }
        let file = opened.file.clone();
        if data.len() <= largest as usize {
            let written = opened.write_and_close(Bytes::copy_from_slice(data)).await;
            if written.map_err(|refusal| self.explain(path, refusal))? == data.len() {
                return Ok(());
            }
            // It took less than all of it, and has closed the file.
            let place = self.find(at, false, false).await?;
            let node = place.node.clone().filter(|node| node.handle == file);
            let node = node.ok_or_else(|| Error::not_found(path))?;
            let again = self.open_existing(&place, &node, Access::Write).await;
            let (again, _) = again.map_err(|refusal| self.explain(path, refusal))?;
            return store_small(self.contents(path, again), path.clone(), data, largest).await;
        }
        store_small(self.contents(path, opened), path.clone(), data, largest).await
    }
}

/// Why a path does not lead anywhere.
enum Lost {
    /// Perhaps only because something was replaced since we were there.
    Stale(Error),
    Other(Error),
}

impl From<Error> for Lost {
    fn from(error: Error) -> Self {
        Self::Other(error)
    }
}

struct Page {
    entries: Vec<wire::Listed>,
    /// Where the next one begins.
    next: Option<(u64, u64)>,
    is_end: bool,
}

struct Contents4 {
    path: RemotePath,
    opened: Opened,
}

impl Contents4 {
    async fn ask(&self, op: Op<'_>) -> Result<(Done, Duration)> {
        let line = &self.opened.line;
        let answer = line.ask_timed(&[Op::Use(self.opened.file.clone()), op]).await;
        let (done, took) =
            answer.map_err(|refusal| explain(&self.path, line.channel.uid(), refusal))?;
        Ok((done.into_iter().nth(1).ok_or_else(nonsense)?, took))
    }
}

#[async_trait]
impl Contents for Contents4 {
    async fn read(&self, offset: u64, count: u32) -> Result<Read> {
        match self.ask(Op::Read { state: self.opened.state, offset, count }).await? {
            (Done::Data { is_end, data }, took) => Ok(Read { data, is_end, took }),
            _ => Err(nonsense()),
        }
    }

    async fn write(&self, offset: u64, data: Bytes, is_stable: bool) -> Result<Written> {
        let write = Op::Write { state: self.opened.state, offset, is_stable, data };
        match self.ask(write).await? {
            (Done::Written { count, is_stable, verifier }, took) => Ok(Written {
                count: count as usize,
                verifier: (!is_stable).then_some(verifier),
                took,
            }),
            _ => Err(nonsense()),
        }
    }

    async fn commit(&self) -> Result<u64> {
        match self.ask(Op::Commit).await? {
            (Done::Committed(verifier), _) => Ok(verifier),
            _ => Err(nonsense()),
        }
    }

    async fn close(self: Arc<Self>) {
        // Whatever else still needs it will close it later.
        if let Some(Self { opened, .. }) = Arc::into_inner(self) {
            opened.close().await;
        }
    }
}

fn node(path: &RemotePath, attributes: Attributes, folder: Option<&Node>) -> Result<Node> {
    if let Some(status) = attributes.error {
        // It has nothing to say about what is on another server.
        return Err(explain(path, 0, Refusal::Status(status, vec![])));
    }
    Ok(Node {
        handle: attributes.handle.clone().ok_or_else(nonsense)?,
        // Nobody can delete the root either.
        is_share: folder.is_none_or(|folder| folder.attributes.is_elsewhere(&attributes)),
        attributes: Arc::new(attributes),
    })
}

/// Whether an entry of `folder` is on another file system. If we may not know anything about it, then it
/// is one as well, because folders do not keep that from whoever may list them.
fn leads_elsewhere(entry: &wire::Listed, folder: &Node) -> bool {
    match entry.attributes.error {
        Some(status) => matches!(
            status,
            Status::PERM | Status::ACCESS | Status::WRONGSEC | Status::MOVED | Status::STALE
        ),
        None => folder.attributes.is_elsewhere(&entry.attributes),
    }
}

fn is_folder(attributes: &Attributes) -> bool {
    attributes.error.is_none() && attributes.kind == kind::FOLDER
}

/// Servers have names for users, but not for all of them, and some have only numbers.
fn number(name: &[u8]) -> Option<u32> {
    std::str::from_utf8(name).ok()?.parse().ok()
}

fn check_file(path: &RemotePath, attributes: &Attributes) -> Result<()> {
    match attributes.kind {
        kind::FILE => Ok(()),
        kind::FOLDER => Err(Error::new(ErrorKind::InvalidInput, text!("{path} is a folder"))),
        _ => Err(Error::new(ErrorKind::Unsupported, text!("{path} is not a regular file"))),
    }
}

fn metadata(attributes: &Attributes) -> Metadata {
    let modified = attributes.modified.and_then(|(seconds, nanoseconds)| {
        let whole = Duration::from_secs(seconds.unsigned_abs());
        let whole = match seconds < 0 {
            true => SystemTime::UNIX_EPOCH.checked_sub(whole),
            false => SystemTime::UNIX_EPOCH.checked_add(whole),
        };
        whole?.checked_add(Duration::from_nanos(nanoseconds.into()))
    });
    Metadata {
        size: Some(attributes.size),
        modified: crate::types::plausible(modified),
        mode: attributes.mode.map(|mode| mode & 0o7777),
        owner: number(&attributes.owner).zip(number(&attributes.group)),
        ..Metadata::new(match attributes.kind {
            kind::FILE => EntryKind::File,
            kind::FOLDER => EntryKind::Directory,
            kind::LINK => EntryKind::Symlink,
            _ => EntryKind::Other,
        })
    }
}

fn explain(path: &RemotePath, uid: u32, refusal: Refusal) -> Error {
    let status = match refusal {
        Refusal::Failed(error) => return error.context(path),
        Refusal::Status(status, _) | Refusal::Forgotten(status) => status,
    };
    let (kind, reason) = match status {
        Status::NOENT => (ErrorKind::NotFound, text!("no such file or folder")),
        Status::NOTDIR => (ErrorKind::NotFound, text!("not a folder")),
        Status::PERM | Status::ACCESS => (
            ErrorKind::PermissionDenied,
            text!("the server does not allow this to user number {uid}"),
        ),
        Status::ROFS => (ErrorKind::PermissionDenied, text!("this share is read-only")),
        Status::WRONGSEC => (
            ErrorKind::Unsupported,
            text!(
                "the server wants another kind of login, or encryption, which Starport does not support"
            ),
        ),
        Status::EXIST => (ErrorKind::AlreadyExists, text!("already exists")),
        Status::NOTEMPTY => (ErrorKind::NotEmpty, text!("the folder is not empty")),
        Status::ISDIR => (ErrorKind::InvalidInput, text!("this is a folder")),
        Status::NAMETOOLONG => (ErrorKind::InvalidInput, text!("the name is too long")),
        Status::BADNAME | Status::BADCHAR => {
            (ErrorKind::InvalidInput, text!("the server does not accept this name"))
        }
        Status::INVAL => (ErrorKind::InvalidInput, text!("the server does not accept this")),
        Status::BADOWNER => {
            (ErrorKind::InvalidInput, text!("the server does not know this user or group"))
        }
        Status::XDEV => {
            (ErrorKind::Unsupported, text!("cannot be moved to another share, only copied"))
        }
        Status::NOTSUPP | Status::ATTRNOTSUPP => {
            (ErrorKind::Unsupported, text!("the server does not support this"))
        }
        Status::MOVED => (
            ErrorKind::Unsupported,
            text!("this is on another server now, where Starport cannot follow"),
        ),
        Status::FBIG => (ErrorKind::Server, text!("too large for the server")),
        Status::NOSPC => (ErrorKind::Server, text!("the server's disk is full 🫪")),
        Status::DQUOT => (ErrorKind::Server, text!("there is no space left for you on the server")),
        Status::SHARE_DENIED | Status::LOCKED | Status::FILE_OPEN => {
            (ErrorKind::Server, text!("another program is using this"))
        }
        // Whatever we knew is no longer true, but may be found out anew.
        Status::STALE
        | Status::BADHANDLE
        | Status::FHEXPIRED
        | Status::BAD_COOKIE
        | Status::NOT_SAME => (ErrorKind::ConnectionLost, text!("this was replaced on the server")),
        Status::STALE_STATEID
        | Status::OLD_STATEID
        | Status::BAD_STATEID
        | Status::BAD_SEQID
        | Status::EXPIRED
        | Status::ADMIN_REVOKED
        | Status::STALE_CLIENTID
        | Status::BADSESSION
        | Status::DEADSESSION => {
            (ErrorKind::ConnectionLost, text!("the server forgot that this is open 💀"))
        }
        Status::GRACE => (
            ErrorKind::TimedOut,
            text!("the server was restarted, and does not open files for another minute or two"),
        ),
        Status::DELAY | Status::RESOURCE => (ErrorKind::TimedOut, text!("the server is too busy")),
        status => (ErrorKind::Server, text!("the server failed to do this ({status})")),
    };
    Error::new(kind, format!("{path}: {reason}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owners_are_only_known_by_number() {
        let owner = |owner: &'static [u8], group: &'static [u8]| {
            let (owner, group) = (Bytes::from_static(owner), Bytes::from_static(group));
            metadata(&Attributes { owner, group, ..Attributes::default() }).owner
        };
        assert_eq!(owner(b"1000", b"100"), Some((1000, 100)));
        assert_eq!(owner(b"alice@example.com", b"100"), None);
        assert_eq!(owner(b"1000", b"users@example.com"), None);
        assert_eq!(owner(b"99999999999", b"1"), None);
        assert_eq!(owner(b"\xff", b""), None);
    }

    #[test]
    fn files_may_be_from_before_1970() {
        let modified = |modified| {
            metadata(&Attributes { modified: Some(modified), ..Attributes::default() }).modified
        };
        let epoch = SystemTime::UNIX_EPOCH;
        assert_eq!(modified((1, 500_000_000)), Some(epoch + Duration::from_millis(1500)));
        assert_eq!(modified((-1, 500_000_000)), Some(epoch - Duration::from_millis(500)));
    }
}
