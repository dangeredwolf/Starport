//! Finding files and changing them. Servers only know handles, one for each file, and what is in which
//! folder. Following paths and links is up to us.

use std::{collections::VecDeque, sync::Arc};

use futures_util::{StreamExt, stream};
use nfs3_types::nfs3::{
    CREATE3args, FSSTAT3args, GETATTR3args, LINK3args, LOOKUP3args, MKDIR3args, Nfs3Option,
    READDIR3args, READDIRPLUS3args, READLINK3args, REMOVE3args, RENAME3args, RMDIR3args,
    SETATTR3args, SYMLINK3args, cookieverf3, createhow3, diropargs3, fattr3, ftype3, nfs_fh3,
    nfsstat3, post_op_attr, sattr3, symlinkdata3,
};
use starport_text::text;
use tokio::time::Duration;

use super::{
    data::{Contents, Contents3, Reader, Writer, fetch_small, store_small},
    rpc::{Answer, Channel, Question, Refusal},
    shares::Shares,
};
use crate::{
    Entry, EntryKind, Error, ErrorKind, Metadata, Onto, RemotePath, Result, Space,
    remote::{differs_in_case, is_same_entry, is_upload_temporary, temporary_name},
};

/// As systems do, before they suspect that links lead in circles.
pub(super) const MOST_LINKS: usize = 40;
/// How much of a folder to ask for at once: names alone, and with everything about them.
pub(super) const NAMES: u32 = 32 * 1024;
pub(super) const LISTING: u32 = 128 * 1024;
/// How many files to look up at once where a listing did not say enough.
pub(super) const LOOKUPS: usize = 32;
/// Servers use these as they are. Others get them from what a user has set for new files.
pub(super) const NEW_FILE: u32 = 0o644;
pub(super) const NEW_FOLDER: u32 = 0o755;

/// What there is at the end of a path. All links have been followed, except where the last one is what
/// was asked for.
pub(super) struct Place {
    pub path: RemotePath,
    pub found: Found,
}

pub(super) enum Found {
    /// Only leads to shares, and exists in our imagination only.
    MadeUp,
    Thing(nfs_fh3, Box<fattr3>),
    /// Nothing, but this is the folder where it would be.
    Nothing(nfs_fh3),
}

/// One connection's view of the files. Any number of things may be done with it at once.
pub(super) struct Files {
    shares: Arc<Shares>,
    channel: Arc<Channel>,
}

impl Files {
    pub fn new(shares: Arc<Shares>, channel: Channel) -> Self {
        Self { shares, channel: Arc::new(channel) }
    }

    pub fn is_open(&self) -> bool {
        self.channel.is_open()
    }

    pub async fn ping(&self) -> Result<()> {
        self.channel.check(nfs3_types::nfs3::PROGRAM, nfs3_types::nfs3::VERSION).await
    }

    pub fn home(&self) -> RemotePath {
        self.shares.home()
    }

    async fn ask<Q: Question>(&self, path: &RemotePath, question: &Q) -> Result<Q::Answer> {
        self.channel.ask(question).await.map_err(|e| explain(path, self.channel.uid(), e))
    }

    fn absolute(&self, path: &RemotePath) -> RemotePath {
        match path.as_bytes() {
            [b'/', ..] => path.clone(),
            b"." => self.home(),
            relative => self.home().join(relative),
        }
    }

    // Finding

    async fn look_up(
        &self,
        path: &RemotePath,
        folder: &nfs_fh3,
        name: &[u8],
    ) -> Result<Option<(nfs_fh3, fattr3)>> {
        let what = diropargs3 { dir: folder.clone(), name: name.into() };
        let found = match self.channel.ask(&LOOKUP3args { what }).await {
            Err(Refusal::Status(nfsstat3::NFS3ERR_NOENT)) => return Ok(None),
            found => found.map_err(|e| explain(path, self.channel.uid(), e))?,
        };
        let attributes = match found.obj_attributes {
            Nfs3Option::Some(attributes) => attributes,
            Nfs3Option::None => self.attributes(path, &found.object).await?,
        };
        Ok(Some((found.object, attributes)))
    }

    async fn attributes(&self, path: &RemotePath, handle: &nfs_fh3) -> Result<fattr3> {
        let question = GETATTR3args { object: handle.clone() };
        Ok(self.ask(path, &question).await?.obj_attributes)
    }

    /// Follows `path` to its end. `follow` is about the last part of it. Fails if anything before that
    /// is missing. When `use_cache` is false, walks from the deepest share root without relying on
    /// cached intermediate folder handles.
    pub async fn find(&self, path: &RemotePath, follow: bool, use_cache: bool) -> Result<Place> {
        let mut links = 0;
        let mut rest = parts(self.absolute(path).as_bytes());
        let mut here = RemotePath::from("/");
        'again: loop {
            // Everything up to `here` is known to have no links in it.
            let mut whole = here.clone();
            for part in rest.iter().take_while(|part| *part != b"..") {
                whole = whole.join(part);
            }
            self.shares.reveal(&whole).await?;
            // Begin as far down as we have been before. What is at the end is always looked up.
            let is_all = !rest.iter().any(|part| part == b"..");
            let known = whole.ancestry().into_iter().rev().find_map(|folder| {
                if !folder.is_inside(&here) {
                    return None;
                }
                if self.shares.is_share(&folder) {
                    return Some((folder, None));
                }
                if !use_cache || (is_all && folder == whole) {
                    return None;
                }
                self.shares.folder(&folder).map(|handle| (folder, Some(handle)))
            });
            // `None` while there are only shares further down.
            let mut at = None;
            if let Some((folder, handle)) = known {
                let skipped = parts(&folder.as_bytes()[here.as_bytes().len()..]).len();
                rest.drain(..skipped);
                at = Some(match handle {
                    Some(handle) => handle,
                    None => self.shares.root(&folder).await?.handle,
                });
                here = folder;
            } else if self.shares.share_of(&here).is_some() {
                // Came here by a link or `..`, so it has to be looked up like anything else.
                rest = parts(here.as_bytes()).into_iter().chain(rest).collect();
                here = "/".into();
                continue 'again;
            }

            while let Some(part) = rest.pop_front() {
                if part == b".." {
                    here = here.parent();
                    // Start over from the top, now without this.
                    rest = parts(here.as_bytes()).into_iter().chain(rest).collect();
                    here = "/".into();
                    continue 'again;
                }
                let next = here.join(&part);
                if self.shares.is_share(&next) {
                    at = Some(self.shares.root(&next).await?.handle);
                    here = next;
                    continue;
                }
                let Some(folder) = &at else {
                    if self.shares.leads_to_shares(&next) {
                        here = next;
                        continue;
                    }
                    return Err(Error::not_found(&next));
                };
                let is_last = rest.is_empty();
                let Some((handle, attributes)) = self.look_up(&next, folder, &part).await? else {
                    return match is_last {
                        true => Ok(Place { path: next, found: Found::Nothing(folder.clone()) }),
                        false => Err(Error::not_found(&next)),
                    };
                };
                if attributes.type_ == ftype3::NF3LNK && (follow || !is_last) {
                    links += 1;
                    if links > MOST_LINKS {
                        return Err(Error::new(
                            ErrorKind::Server,
                            text!("{path}: these links lead in circles"),
                        ));
                    }
                    let answer = self.ask(&next, &READLINK3args { symlink: handle }).await?;
                    let target = answer.data.as_ref();
                    // Links know nothing of shares, but neither do we: these are the server's paths.
                    let start = if target.starts_with(b"/") { &b"/"[..] } else { here.as_bytes() };
                    rest = parts(start).into_iter().chain(parts(target)).chain(rest).collect();
                    here = "/".into();
                    continue 'again;
                }
                if attributes.type_ == ftype3::NF3DIR {
                    self.shares.note_folder(next.clone(), handle.clone());
                }
                if is_last {
                    let found = Found::Thing(handle, Box::new(attributes));
                    return Ok(Place { path: next, found });
                }
                at = Some(handle);
                here = next;
            }
            return Ok(match at {
                Some(handle) => {
                    let attributes = self.attributes(&here, &handle).await?;
                    Place { path: here, found: Found::Thing(handle, Box::new(attributes)) }
                }
                None => Place { path: here, found: Found::MadeUp },
            });
        }
    }

    /// What is there, if it is not one of the folders that we made up.
    async fn find_thing(
        &self,
        path: &RemotePath,
        use_cache: bool,
    ) -> Result<(RemotePath, nfs_fh3, fattr3)> {
        let place = self.find(path, true, use_cache).await?;
        match place.found {
            Found::Thing(handle, attributes) => Ok((place.path, handle, *attributes)),
            Found::Nothing(_) => Err(Error::not_found(path)),
            Found::MadeUp => Err(only_leads_to_shares(path)),
        }
    }

    fn is_protected(&self, resolved: &RemotePath) -> bool {
        self.shares.is_share(resolved) || self.shares.leads_to_shares(resolved)
    }

    /// The folder that something is in, or will be, and its name there. Resolves the parent from
    /// the export root and guards the resolved parent + final name without following a final symlink.
    async fn find_folder(&self, path: &RemotePath) -> Result<(RemotePath, nfs_fh3, Vec<u8>)> {
        let name = path.file_name().ok_or_else(|| {
            Error::new(ErrorKind::InvalidInput, text!("{path} is not the name of anything"))
        })?;
        let parent = self.absolute(path).parent();
        let place = self.find(&parent, true, false).await?;
        if self.is_protected(&place.path.join(name)) {
            return Err(only_leads_to_shares(path));
        }
        match place.found {
            Found::Thing(handle, _) => Ok((place.path, handle, name.to_vec())),
            Found::Nothing(_) => Err(Error::not_found(&parent)),
            Found::MadeUp => Err(only_leads_to_shares(path)),
        }
    }

    /// Shares are up to whoever runs the server.
    pub async fn check_removable(&self, path: &RemotePath) -> Result<()> {
        let place = self.find(path, false, false).await?;
        match place.found {
            Found::MadeUp => Err(only_leads_to_shares(path)),
            Found::Nothing(_) => Err(Error::not_found(path)),
            Found::Thing(_, _) if self.is_protected(&place.path) => Err(only_leads_to_shares(path)),
            Found::Thing(_, _) => Ok(()),
        }
    }

    pub async fn stat(&self, path: &RemotePath, follow: bool) -> Result<Metadata> {
        match self.find(path, follow, true).await?.found {
            Found::Thing(_, attributes) => Ok(metadata(&attributes)),
            Found::MadeUp => Ok(Metadata::new(EntryKind::Directory)),
            Found::Nothing(_) => Err(Error::not_found(path)),
        }
    }

    pub async fn resolve(&self, path: &RemotePath) -> Result<RemotePath> {
        Ok(self.find(path, true, true).await?.path)
    }

    pub async fn space(&self, folder: &RemotePath) -> Result<Option<Space>> {
        let fsroot = match self.find(folder, true, true).await?.found {
            Found::Thing(handle, _) => handle,
            // Each share may be on another disk.
            Found::MadeUp => return Ok(None),
            Found::Nothing(_) => return Err(Error::not_found(folder)),
        };
        let found = self.ask(folder, &FSSTAT3args { fsroot }).await?;
        Ok(Some(Space { total: found.tbytes, available: found.abytes }))
    }

    // Listing

    pub async fn list(
        &self,
        path: &RemotePath,
        on_batch: &mut (dyn FnMut(Vec<Entry>) + Send),
    ) -> Result<()> {
        let place = self.find(path, true, true).await?;
        let folder = match place.found {
            Found::Thing(handle, _) => handle,
            Found::MadeUp => {
                on_batch(self.shares.made_up_folder(&place.path)?);
                return Ok(());
            }
            Found::Nothing(_) => return Err(Error::not_found(path)),
        };
        let mut cookie = 0;
        let mut verifier = cookieverf3::default();
        let mut has_details = true;
        loop {
            let page = if has_details {
                let question = READDIRPLUS3args {
                    dir: folder.clone(),
                    cookie,
                    cookieverf: verifier,
                    dircount: NAMES,
                    maxcount: LISTING,
                };
                match self.channel.ask(&question).await {
                    Err(Refusal::Status(nfsstat3::NFS3ERR_NOTSUPP)) if cookie == 0 => {
                        has_details = false;
                        continue;
                    }
                    answer => answer.map(|page| {
                        let entry = |entry: nfs3_types::nfs3::entryplus3| Listed {
                            name: entry.name.0.into_bytes().into(),
                            cookie: entry.cookie,
                            attributes: entry.name_attributes,
                            handle: match entry.name_handle {
                                Nfs3Option::Some(handle) => Some(handle),
                                Nfs3Option::None => None,
                            },
                        };
                        let entries = page.reply.entries.into_inner().into_iter().map(entry);
                        (page.cookieverf, page.reply.eof, entries.collect::<Vec<_>>())
                    }),
                }
            } else {
                let question = READDIR3args {
                    dir: folder.clone(),
                    cookie,
                    cookieverf: verifier,
                    count: NAMES,
                };
                self.channel.ask(&question).await.map(|page| {
                    let entry = |entry: nfs3_types::nfs3::entry3| Listed {
                        name: entry.name.0.into_bytes().into(),
                        cookie: entry.cookie,
                        attributes: Nfs3Option::None,
                        handle: None,
                    };
                    let entries = page.reply.entries.into_inner().into_iter().map(entry);
                    (page.cookieverf, page.reply.eof, entries.collect())
                })
            };
            let (next, is_end, listed) = page.map_err(|e| explain(path, self.channel.uid(), e))?;
            verifier = next;
            match listed.last() {
                Some(last) if is_end || last.cookie != cookie => cookie = last.cookie,
                None if is_end => {}
                _ => {
                    return Err(Error::new(
                        ErrorKind::Server,
                        text!("{path}: the server does not get to the end of this folder"),
                    ));
                }
            }
            let batch = self.describe(&place.path, &folder, listed).await?;
            if !batch.is_empty() {
                on_batch(batch);
            }
            if is_end {
                return Ok(());
            }
        }
    }

    /// Adds what the listing left out.
    async fn describe(
        &self,
        path: &RemotePath,
        folder: &nfs_fh3,
        listed: Vec<Listed>,
    ) -> Result<Vec<Entry>> {
        let listed = listed.into_iter().filter(|entry| !matches!(&entry.name[..], b"." | b".."));
        let describe = |entry: Listed| async move {
            let Listed { name, attributes, handle, .. } = entry;
            let attributes = match attributes {
                Nfs3Option::Some(attributes) => {
                    if attributes.type_ == ftype3::NF3DIR
                        && let Some(handle) = handle
                    {
                        let child = path.join(&name);
                        if !self.shares.is_share(&child) {
                            self.shares.note_folder(child, handle);
                        }
                    }
                    attributes
                }
                Nfs3Option::None => match self.look_up(path, folder, &name).await {
                    Ok(Some((_, attributes))) => attributes,
                    // Deleted in the meantime.
                    Ok(None) => return Ok(None),
                    Err(error) if error.is_transient() => return Err(error),
                    // It is there, but that is all we get to know.
                    Err(_) => {
                        let metadata = Metadata::new(EntryKind::Other);
                        return Ok(Some(Entry { name, metadata }));
                    }
                },
            };
            Ok(Some(Entry { name, metadata: metadata(&attributes) }))
        };
        let mut entries = vec![];
        let mut described = stream::iter(listed.map(describe)).buffered(LOOKUPS);
        while let Some(entry) = described.next().await {
            entries.extend(entry?);
        }
        Ok(entries)
    }

    // Changing

    pub async fn make_dir(&self, path: &RemotePath) -> Result<()> {
        let path = &without_trailing_dot(path);
        let absolute = self.absolute(path);
        let Some(name) = absolute.file_name() else {
            return match self.is_protected(&absolute) {
                true => Err(Error::already_exists(path)),
                false => Err(Error::new(
                    ErrorKind::InvalidInput,
                    text!("{path} is not the name of anything"),
                )),
            };
        };
        let parent = absolute.parent();
        let place = self.find(&parent, true, false).await?;
        let target = place.path.join(name);
        // Those are there already, even if nobody can see them on the server.
        if self.is_protected(&target) {
            return Err(Error::already_exists(path));
        }
        let dir = match place.found {
            Found::Thing(handle, _) => handle,
            Found::Nothing(_) => return Err(Error::not_found(&parent)),
            Found::MadeUp => return Err(only_leads_to_shares(path)),
        };
        let attributes = sattr3 { mode: Nfs3Option::Some(NEW_FOLDER), ..sattr3::default() };
        let where_ = diropargs3 { dir, name: name.into() };
        let made = self.ask(path, &MKDIR3args { where_, attributes }).await?;
        if let Nfs3Option::Some(handle) = made.obj {
            self.shares.note_folder(target, handle);
        }
        Ok(())
    }

    pub async fn symlink(&self, path: &RemotePath, target: &[u8]) -> Result<()> {
        let (_, dir, name) = self.find_folder(path).await?;
        let where_ = diropargs3 { dir, name: name.as_slice().into() };
        let symlink = symlinkdata3 {
            symlink_attributes: sattr3 { mode: Nfs3Option::Some(0o777), ..Default::default() },
            symlink_data: target.into(),
        };
        self.ask(path, &SYMLINK3args { where_, symlink }).await.map(drop)
    }

    pub async fn remove_file(&self, path: &RemotePath) -> Result<()> {
        let (_, dir, name) = self.find_folder(path).await?;
        self.ask(path, &REMOVE3args { object: diropargs3 { dir, name: name.as_slice().into() } })
            .await
            .map(drop)
    }

    pub async fn remove_dir(&self, path: &RemotePath) -> Result<()> {
        let (folder, dir, name) = self.find_folder(path).await?;
        self.shares.forget_folder(&folder.join(&name));
        self.ask(path, &RMDIR3args { object: diropargs3 { dir, name: name.as_slice().into() } })
            .await
            .map(drop)
    }

    pub async fn rename(&self, from: &RemotePath, to: &RemotePath, replace: bool) -> Result<()> {
        let (from_folder, from_dir, from_name) = self.find_folder(from).await?;
        let (to_folder, to_dir, to_name) = self.find_folder(to).await?;
        let source = || diropargs3 { dir: from_dir.clone(), name: from_name.as_slice().into() };
        let target = || diropargs3 { dir: to_dir.clone(), name: to_name.as_slice().into() };
        if !replace {
            // Servers replace without asking. For upload temporaries Starport controls, LINK refuses
            // to overwrite if something appears at the last moment. Ordinary user moves stay atomic
            // with checked RENAME so a concurrent replacement of `from` is never unlinked.
            if is_upload_temporary(&from_name) {
                let Some((file, attributes)) = self.look_up(from, &from_dir, &from_name).await?
                else {
                    return Err(Error::not_found(from));
                };
                if attributes.type_ == ftype3::NF3REG {
                    match self.channel.ask(&LINK3args { file, link: target() }).await {
                        Ok(_) => {
                            return match self.channel.ask(&REMOVE3args { object: source() }).await {
                                Ok(_) | Err(Refusal::Status(nfsstat3::NFS3ERR_NOENT)) => Ok(()),
                                Err(error) => Err(explain(from, self.channel.uid(), error)),
                            };
                        }
                        Err(Refusal::Status(nfsstat3::NFS3ERR_EXIST)) => {
                            return Err(Error::already_exists(to));
                        }
                        Err(Refusal::Failed(error)) if error.is_transient() => return Err(error),
                        // Not every file system has those.
                        Err(_) => {}
                    }
                }
            }
            if self.look_up(to, &to_dir, &to_name).await?.is_some()
                && !self.only_changes_case(from, to).await?
            {
                return Err(Error::already_exists(to));
            }
        }
        self.shares.forget_folder(&from_folder.join(&from_name));
        self.shares.forget_folder(&to_folder.join(&to_name));
        self.ask(from, &RENAME3args { from: source(), to: target() }).await.map(drop)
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

    async fn set(&self, path: &RemotePath, new_attributes: sattr3) -> Result<()> {
        let (_, object, _) = self.find_thing(path, false).await?;
        let question = SETATTR3args { object, new_attributes, guard: Nfs3Option::None };
        self.ask(path, &question).await.map(drop)
    }

    pub async fn set_mode(&self, path: &RemotePath, mode: u32) -> Result<()> {
        self.set(path, sattr3 { mode: Nfs3Option::Some(mode & 0o7777), ..sattr3::default() }).await
    }

    pub async fn set_owner(&self, path: &RemotePath, (uid, gid): (u32, u32)) -> Result<()> {
        let (uid, gid) = (Nfs3Option::Some(uid), Nfs3Option::Some(gid));
        self.set(path, sattr3 { uid, gid, ..sattr3::default() }).await
    }

    // What is in files

    /// The most that may be read and written at once.
    async fn limits(&self, path: &RemotePath) -> Result<(u32, u32)> {
        let share = self.shares.share_of(path).ok_or_else(|| only_leads_to_shares(path))?;
        let root = self.shares.root(&share).await?;
        Ok((root.largest_read, root.largest_write))
    }

    pub async fn read(&self, path: &RemotePath, offset: u64) -> Result<Reader> {
        let (real, handle, attributes) = self.find_thing(path, true).await?;
        check_file(path, &attributes)?;
        let (largest, _) = self.limits(&real).await?;
        let file = self.contents(path, handle);
        Ok(Reader::new(file, path.clone(), offset, attributes.size, largest))
    }

    pub async fn write(&self, path: &RemotePath, offset: u64) -> Result<Writer> {
        let absolute = self.absolute(path);
        if self.shares.share_of(&absolute).is_none()
            && self.shares.leads_to_shares(&absolute.parent())
        {
            return Err(only_leads_to_shares(path));
        }
        let place = self.find(path, true, false).await?;
        let handle = match place.found {
            Found::MadeUp => return Err(only_leads_to_shares(path)),
            Found::Nothing(_) if offset > 0 => return Err(Error::not_found(path)),
            Found::Nothing(folder) => {
                let name = place.path.file_name().unwrap_or_default();
                let how = sattr3 {
                    mode: Nfs3Option::Some(NEW_FILE),
                    size: Nfs3Option::Some(0),
                    ..sattr3::default()
                };
                self.create(path, &folder, name, createhow3::UNCHECKED(how))
                    .await
                    .map_err(|e| explain(path, self.channel.uid(), e))?
            }
            Found::Thing(object, attributes) => {
                check_file(path, &attributes)?;
                if offset == 0 && attributes.size > 0 {
                    let size = Nfs3Option::Some(0);
                    let new_attributes = sattr3 { size, ..sattr3::default() };
                    let guard = Nfs3Option::None;
                    let empty = SETATTR3args { object: object.clone(), new_attributes, guard };
                    self.ask(path, &empty).await?;
                }
                object
            }
        };
        let (_, largest) = self.limits(&place.path).await?;
        Ok(Writer::new(self.contents(path, handle), path.clone(), offset, largest))
    }

    fn contents(&self, path: &RemotePath, file: nfs_fh3) -> Arc<dyn Contents> {
        Arc::new(Contents3 { channel: self.channel.clone(), path: path.clone(), file })
    }

    async fn create(
        &self,
        path: &RemotePath,
        folder: &nfs_fh3,
        name: &[u8],
        how: createhow3,
    ) -> Answer<nfs_fh3> {
        let where_ = diropargs3 { dir: folder.clone(), name: name.into() };
        match self.channel.ask(&CREATE3args { where_, how }).await?.obj {
            Nfs3Option::Some(handle) => Ok(handle),
            // Servers do not have to say.
            Nfs3Option::None => match self.look_up(path, folder, name).await {
                Ok(Some((handle, _))) => Ok(handle),
                Ok(None) => Err(Refusal::Status(nfsstat3::NFS3ERR_NOENT)),
                Err(error) => Err(Refusal::Failed(error)),
            },
        }
    }

    // Small files, in as few steps as possible

    pub async fn read_small(&self, path: &RemotePath, limit: u64) -> Result<Vec<u8>> {
        let (real, handle, attributes) = self.find_thing(path, true).await?;
        check_file(path, &attributes)?;
        if attributes.size > limit {
            return Err(Error::new(
                ErrorKind::RemoteChanged,
                text!("{path} grew beyond the small-file limit"),
            ));
        }
        let (largest, _) = self.limits(&real).await?;
        let file = self.contents(path, handle);
        fetch_small(file, path, attributes.size, limit, largest).await
    }

    /// `false` if this takes more care, see [`BulkRemote::write_small`](crate::BulkRemote::write_small).
    pub async fn write_small(&self, path: &RemotePath, data: &[u8], onto: Onto) -> Result<bool> {
        let fail = |error| explain(path, self.channel.uid(), error);
        let (folder, dir, name) = self.find_folder(path).await?;
        let new = |mode| sattr3 { mode: Nfs3Option::Some(mode), ..sattr3::default() };
        let how = match onto {
            // If it is there, we have been here before and were interrupted.
            Onto::FreshFolder => {
                createhow3::UNCHECKED(sattr3 { size: Nfs3Option::Some(0), ..new(NEW_FILE) })
            }
            Onto::Anything | Onto::Nothing => createhow3::GUARDED(new(NEW_FILE)),
        };
        match self.create(path, &dir, &name, how).await {
            Ok(file) => {
                let stored = self.store(path, &folder, file, data).await;
                if stored.as_ref().is_err_and(|error| !error.is_transient()) {
                    // Half a file is worse than none.
                    let _ = self
                        .channel
                        .ask(&REMOVE3args {
                            object: diropargs3 { dir: dir.clone(), name: name.as_slice().into() },
                        })
                        .await;
                }
                return stored.map(|()| true);
            }
            Err(Refusal::Status(nfsstat3::NFS3ERR_EXIST)) if onto == Onto::Nothing => {
                return Ok(false);
            }
            Err(Refusal::Status(nfsstat3::NFS3ERR_EXIST)) => {}
            Err(error) => return Err(fail(error)),
        }

        let original = match self.look_up(path, &dir, &name).await? {
            Some((_, attributes)) if attributes.type_ == ftype3::NF3REG => attributes,
            _ => return Ok(false),
        };
        let temporary = folder.join(temporary_name(path, "upload"));
        let temporary_name = temporary.file_name().unwrap_or_default();
        // Nobody may read it who couldn't read the original.
        let how = createhow3::GUARDED(new(original.mode & 0o7777));
        let file = match self.create(&temporary, &dir, temporary_name, how).await {
            Ok(file) => file,
            Err(Refusal::Failed(error)) if error.is_transient() => return Err(error),
            Err(_) => return Ok(false),
        };
        let replace = async {
            let created = self.attributes(&temporary, &file).await?;
            if (created.uid, created.gid, created.mode & 0o7777)
                != (original.uid, original.gid, original.mode & 0o7777)
            {
                return Ok(false);
            }
            self.store(path, &folder, file, data).await?;
            let from = diropargs3 { dir: dir.clone(), name: temporary_name.into() };
            let to = diropargs3 { dir: dir.clone(), name: name.as_slice().into() };
            self.ask(path, &RENAME3args { from, to }).await?;
            Ok(true)
        };
        let replaced = replace.await;
        if !matches!(replaced, Ok(true)) {
            let _ = self
                .channel
                .ask(&REMOVE3args { object: diropargs3 { dir, name: temporary_name.into() } })
                .await;
        }
        replaced
    }

    async fn store(
        &self,
        path: &RemotePath,
        folder: &RemotePath,
        file: nfs_fh3,
        data: &[u8],
    ) -> Result<()> {
        let (_, largest) = self.limits(folder).await?;
        store_small(self.contents(path, file), path.clone(), data, largest).await
    }
}

struct Listed {
    name: Vec<u8>,
    cookie: u64,
    attributes: post_op_attr,
    handle: Option<nfs_fh3>,
}

pub(super) fn parts(path: &[u8]) -> VecDeque<Vec<u8>> {
    let parts = path.split(|byte| *byte == b'/');
    parts.filter(|part| !matches!(*part, b"" | b".")).map(<[u8]>::to_vec).collect()
}

pub(super) fn without_trailing_dot(path: &RemotePath) -> RemotePath {
    path.as_bytes().strip_suffix(b"/.").map_or_else(|| path.clone(), RemotePath::new)
}

fn check_file(path: &RemotePath, attributes: &fattr3) -> Result<()> {
    match attributes.type_ {
        ftype3::NF3REG => Ok(()),
        ftype3::NF3DIR => Err(Error::new(ErrorKind::InvalidInput, text!("{path} is a folder"))),
        _ => Err(Error::new(ErrorKind::Unsupported, text!("{path} is not a regular file"))),
    }
}

fn metadata(attributes: &fattr3) -> Metadata {
    let modified = &attributes.mtime;
    let since = Duration::from_secs(modified.seconds.into())
        + Duration::from_nanos(modified.nseconds.into());
    Metadata {
        size: Some(attributes.size),
        modified: std::time::SystemTime::UNIX_EPOCH.checked_add(since),
        mode: Some(attributes.mode & 0o7777),
        owner: Some((attributes.uid, attributes.gid)),
        ..Metadata::new(match attributes.type_ {
            ftype3::NF3REG => EntryKind::File,
            ftype3::NF3DIR => EntryKind::Directory,
            ftype3::NF3LNK => EntryKind::Symlink,
            _ => EntryKind::Other,
        })
    }
}

pub(super) fn only_leads_to_shares(path: &RemotePath) -> Error {
    Error::new(
        ErrorKind::Unsupported,
        text!("{path}: what the server shares can only be changed on the server itself"),
    )
}

pub(super) fn stuck(path: &RemotePath) -> Error {
    Error::new(ErrorKind::Server, text!("{path}: the server does not take any more data"))
}

/// It told us that data had arrived which it had not written to the disk yet.
pub(super) fn restarted(path: &RemotePath) -> Error {
    Error::lost(text!("{path}: the server was restarted before everything was stored"))
}

pub(super) fn explain(path: &RemotePath, uid: u32, refusal: Refusal) -> Error {
    let status = match refusal {
        Refusal::Failed(error) => return error.context(path),
        Refusal::Status(status) => status,
    };
    let (kind, reason) = match status {
        nfsstat3::NFS3ERR_NOENT => (ErrorKind::NotFound, text!("no such file or folder")),
        nfsstat3::NFS3ERR_NOTDIR => (ErrorKind::NotFound, text!("not a folder")),
        nfsstat3::NFS3ERR_PERM | nfsstat3::NFS3ERR_ACCES => (
            ErrorKind::PermissionDenied,
            text!("the server does not allow this to user number {uid}"),
        ),
        nfsstat3::NFS3ERR_ROFS => (ErrorKind::PermissionDenied, text!("this share is read-only")),
        nfsstat3::NFS3ERR_EXIST => (ErrorKind::AlreadyExists, text!("already exists")),
        nfsstat3::NFS3ERR_NOTEMPTY => (ErrorKind::NotEmpty, text!("the folder is not empty")),
        nfsstat3::NFS3ERR_ISDIR => (ErrorKind::InvalidInput, text!("this is a folder")),
        nfsstat3::NFS3ERR_NAMETOOLONG => (ErrorKind::InvalidInput, text!("the name is too long")),
        nfsstat3::NFS3ERR_INVAL => {
            (ErrorKind::InvalidInput, text!("the server does not accept this"))
        }
        nfsstat3::NFS3ERR_XDEV => {
            (ErrorKind::Unsupported, text!("cannot be moved to another share, only copied"))
        }
        nfsstat3::NFS3ERR_NOTSUPP => {
            (ErrorKind::Unsupported, text!("the server does not support this"))
        }
        nfsstat3::NFS3ERR_FBIG => (ErrorKind::Server, text!("too large for the server")),
        nfsstat3::NFS3ERR_NOSPC => (ErrorKind::Server, text!("the server's disk is full 🫪")),
        nfsstat3::NFS3ERR_DQUOT => {
            (ErrorKind::Server, text!("there is no space left for you on the server"))
        }
        // Whatever we knew is no longer true, but may be found out anew.
        nfsstat3::NFS3ERR_STALE | nfsstat3::NFS3ERR_BADHANDLE | nfsstat3::NFS3ERR_BAD_COOKIE => {
            (ErrorKind::ConnectionLost, text!("this was replaced on the server"))
        }
        nfsstat3::NFS3ERR_JUKEBOX => (ErrorKind::TimedOut, text!("the server is too busy")),
        status => (ErrorKind::Server, text!("the server failed to do this ({status})")),
    };
    Error::new(kind, format!("{path}: {reason}"))
}
