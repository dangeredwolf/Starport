//! What a server looks like once vaults are open.

use std::{
    path::Path,
    sync::{Arc, atomic::AtomicU64},
    time::Duration,
};

use async_trait::async_trait;
use starport_text::text;

use super::{
    Parts, Vaults,
    bulk::VaultBulk,
    contents_of,
    crypt::CHUNK,
    split,
    stream::{Place, Progress, Reader, Writer},
    tree::{Node, Raw, Single, Spot, Vault, found, whole_vault},
    vault_of,
};
use crate::{
    BulkRemote, Capabilities, Connector as Protocol, Entry, EntryKind, Error, ErrorKind, Existing,
    Expect, Fingerprint, HashAlgorithm, Metadata, Progress as Transferred, Purpose, Remote,
    RemotePath, RemoteReader, RemoteWriter, Result, Session, Space, Staged, Trail,
    remote::{DirectDownload, replace_with_backup},
};

/// Lets everybody else use vaults like any other folder.
pub(crate) struct Connector {
    inner: Arc<dyn Protocol>,
    vaults: Arc<Vaults>,
}

impl Connector {
    pub fn new(inner: Arc<dyn Protocol>, vaults: Arc<Vaults>) -> Self {
        Self { inner, vaults }
    }
}

#[async_trait]
impl Protocol for Connector {
    fn supports_symlinks(&self) -> bool {
        self.inner.supports_symlinks()
    }
    fn supports_links(&self) -> bool {
        self.inner.supports_links()
    }
    async fn open(&self, purpose: Purpose) -> Result<Box<dyn Remote>> {
        let inner = self.inner.open(purpose).await?;
        Ok(Box::new(VaultRemote { inner, vaults: self.vaults.clone() }))
    }
    async fn prepare_sudo(&self) -> Result<crate::sftp::SudoRequest> {
        self.inner.prepare_sudo().await
    }
    async fn open_bulk(&self) -> Result<Option<Arc<dyn BulkRemote>>> {
        let inner = self.inner.open_bulk().await?;
        Ok(inner.map(|inner| Arc::new(VaultBulk::new(inner, self.vaults.clone())) as _))
    }
    #[allow(clippy::too_many_arguments)]
    async fn download_direct(
        &self,
        session: &Session,
        remote: &RemotePath,
        selected: Option<EntryKind>,
        local: &Path,
        existing: Existing,
        sync_to_disk: bool,
        trail: Option<&Trail>,
        progress: &(dyn Fn(Transferred) + Send + Sync),
    ) -> Result<DirectDownload> {
        // The protocol knows nothing of vaults, and must not be asked for what is in one.
        if vault_of(remote).is_some() {
            return Ok(DirectDownload::Fallback);
        }
        let direct = self
            .inner
            .download_direct(
                session,
                remote,
                selected,
                local,
                existing,
                sync_to_disk,
                trail,
                progress,
            )
            .await?;
        Ok(match direct {
            DirectDownload::Directory(Some(bulk)) => {
                DirectDownload::Directory(Some(Arc::new(VaultBulk::new(bulk, self.vaults.clone()))))
            }
            other => other,
        })
    }
    async fn upload_direct(
        &self,
        session: &Session,
        local: &Path,
        remote: &RemotePath,
        expect: Expect,
        trail: Option<&Trail>,
        progress: &(dyn Fn(Transferred) + Send + Sync),
    ) -> Result<bool> {
        // This would store the file as it is, without encrypting it.
        if vault_of(remote).is_some() {
            return Ok(false);
        }
        self.inner.upload_direct(session, local, remote, expect, trail, progress).await
    }
    async fn hash(
        &self,
        path: &RemotePath,
        algorithm: HashAlgorithm,
        metadata: &Metadata,
    ) -> Result<Option<String>> {
        // The server only has what is encrypted.
        if vault_of(path).is_some() {
            return Ok(None);
        }
        self.inner.hash(path, algorithm, metadata).await
    }
    async fn discard_pieces(&self, target: &RemotePath, id: &str) -> Result<()> {
        self.inner.discard_pieces(target, id).await
    }
    fn has_bulk(&self) -> bool {
        self.inner.has_bulk()
    }
    fn shares_idle(&self) -> bool {
        self.inner.shares_idle()
    }
    fn has_ready_transfer(&self) -> bool {
        self.inner.has_ready_transfer()
    }
    fn prewarm_transfer(&self) {
        self.inner.prewarm_transfer();
    }
    fn head_for(&self, folder: &RemotePath) {
        match split(folder) {
            Some((vault, _)) => self.inner.head_for(&vault),
            None => self.inner.head_for(folder),
        }
    }
    fn suspect(&self) {
        self.inner.suspect();
    }
    async fn disconnect(&self) {
        self.inner.disconnect().await;
    }
}

struct VaultRemote {
    inner: Box<dyn Remote>,
    vaults: Arc<Vaults>,
}

impl VaultRemote {
    fn find(&self, path: &RemotePath) -> Result<Option<(Arc<Vault>, Parts)>> {
        self.vaults.find(path)
    }

    fn raw(&mut self) -> Single<'_> {
        Single(&mut *self.inner)
    }

    /// Something in a vault other than the top.
    async fn node(&mut self, vault: &Vault, mut parts: Parts) -> Result<Node> {
        match vault.locate(&mut self.raw(), &mut parts).await? {
            Spot::Node(node) => Ok(node),
            Spot::Top => Err(whole_vault()),
        }
    }

    /// The file that `path` leads to.
    async fn file(
        &mut self,
        vault: Arc<Vault>,
        path: &RemotePath,
        mut parts: Parts,
    ) -> Result<(Node, Place)> {
        let spot = vault.locate_target(&mut self.raw(), &mut parts, false).await;
        match spot.map_err(|error| vault.explain(path, error))? {
            Spot::Node(node) => {
                let place = Place { path: path.clone(), contents: node.contents(), vault };
                Ok((node, place))
            }
            Spot::Top => Err(Error::new(ErrorKind::InvalidInput, text!("{path} is a folder"))),
        }
    }

    async fn list_vault(
        &mut self,
        vault: &Vault,
        parts: &mut Parts,
        on_batch: &mut (dyn FnMut(Vec<Entry>) + Send),
    ) -> Result<()> {
        let mut raw = self.raw();
        let id = vault.folder(&mut raw, parts).await?;
        let entries = raw.list(&vault.inside(&id)).await?;
        vault.check_open()?;
        let (clear, unclear) = vault.read_listing(&id, entries);
        if !clear.is_empty() {
            on_batch(clear);
        }
        for unclear in unclear {
            let entry = vault.clear_up(&mut raw, &id, unclear).await?;
            vault.check_open()?;
            if let Some(entry) = entry {
                on_batch(vec![entry]);
            }
        }
        Ok(())
    }

    async fn open(
        &mut self,
        path: &RemotePath,
        offset: u64,
        size: Option<u64>,
        staged: &mut Option<Staged>,
    ) -> Result<Box<dyn RemoteReader>> {
        let Some((vault, parts)) = self.find(path)? else {
            return self.inner.read_resumable(path, offset, size, staged).await;
        };
        let explain = |error| vault.explain(path, error);
        let (_, place) = self.file(vault.clone(), path, parts).await?;
        let cipher = vault.keys.cipher();
        let size = size.map(|size| cipher.sealed_size(size));
        if offset == 0 {
            let inner = self.inner.read_resumable(&place.contents, 0, size, staged).await;
            return Ok(Box::new(Reader::new(inner.map_err(explain)?, place)));
        }
        let header = match vault.header(&place.contents) {
            Some(header) => header,
            None => self.read_header(&place).await.map_err(explain)?,
        };
        let start = cipher.place(offset / CHUNK as u64);
        let inner = self.inner.read_resumable(&place.contents, start, size, staged).await;
        Ok(Box::new(Reader::further_on(inner.map_err(explain)?, place, header, offset)))
    }

    /// Without it, nothing can be read from the middle of a file.
    async fn read_header(&mut self, place: &Place) -> Result<Arc<super::crypt::Header>> {
        use tokio::io::AsyncReadExt;
        let vault = &place.vault;
        let mut reader = self.inner.read(&place.contents, 0).await?;
        let mut header = vec![0; vault.keys.cipher().header_len()];
        reader.read_exact(&mut header).await.map_err(|error| reader.explain(error))?;
        let header = vault.keys.open_header(&header);
        let header = Arc::new(header.map_err(|_| super::tree::damaged(&place.path))?);
        vault.keep_header(&place.contents, &header);
        match reader.abandon().await {
            true => Ok(header),
            // The protocol has no way to stop. The next connection gets by without this.
            false => Err(Error::lost(text!("the file has to be opened again"))),
        }
    }

    async fn create(
        &mut self,
        path: &RemotePath,
        offset: u64,
        size: Option<u64>,
        staged: &mut Option<Staged>,
    ) -> Result<Box<dyn RemoteWriter>> {
        let Some((vault, parts)) = self.find(path)? else {
            return match size {
                Some(size) => self.inner.write_resumable(path, offset, size, staged).await,
                None => self.inner.write(path, offset).await,
            };
        };
        let explain = |error| vault.explain(path, error);
        let (node, place) = self.file(vault.clone(), path, parts).await?;
        let cipher = vault.keys.cipher();
        let tail = self.inner.capabilities().unconfirmed_tail;
        let earlier = staged.take().and_then(|staged| staged.downcast::<Progress>().ok());
        let progress = if offset == 0 {
            vault.make_room(&mut self.raw(), &node).await.map_err(explain)?;
            vault.forget_header(&place.contents);
            Progress::new(&vault)
        } else {
            if !offset.is_multiple_of(CHUNK as u64) && size != Some(offset) {
                return Err(Error::new(
                    ErrorKind::Unsupported,
                    text!("{path}: cannot write to the middle of an encrypted file"),
                ));
            }
            match earlier {
                Some(earlier) => earlier,
                None => {
                    let header = self.read_header(&place).await.map_err(explain)?;
                    Arc::new(Progress::of(header, Vec::new()))
                }
            }
        };
        let start = if offset == 0 { 0 } else { cipher.sealed_size(offset) };
        let inner = match size {
            Some(size) => {
                let size = cipher.sealed_size(size);
                let mut staged = progress.inner.lock().unwrap().take();
                let inner =
                    self.inner.write_resumable(&place.contents, start, size, &mut staged).await;
                *progress.inner.lock().unwrap() = staged;
                inner
            }
            None => self.inner.write(&place.contents, start).await,
        };
        *staged = Some(progress.clone());
        Ok(Box::new(Writer::new(inner.map_err(explain)?, place, progress, offset, tail)))
    }

    /// For files, links and folders. `kind` is what `from` is, if anybody knows.
    async fn move_within(
        &mut self,
        vault: &Vault,
        (from, from_path): (Parts, &RemotePath),
        (mut to, to_path): (Parts, &RemotePath),
        kind: Option<EntryKind>,
        replace: bool,
    ) -> Result<()> {
        let explain_from = |error| vault.explain(from_path, error);
        let explain = |error| vault.explain(to_path, error);
        let into_itself = || {
            Error::new(
                ErrorKind::InvalidInput,
                text!("{path} cannot be moved into itself", path = from_path),
            )
        };
        if to.len() > from.len() && to.starts_with(&from) {
            return Err(into_itself());
        }
        let source = self.node(vault, from).await.map_err(explain_from)?;
        let Spot::Node(target) = vault.locate(&mut self.raw(), &mut to).await.map_err(explain)?
        else {
            return Err(whole_vault());
        };
        if source.place == target.place {
            return Ok(());
        }
        // A link may lead back there. Nothing would lead to the folder any more.
        if vault.leads_through(&mut self.raw(), &to, &source).await.map_err(explain)? {
            return Err(into_itself());
        }
        let is_plain = !source.is_long() && !target.is_long();
        let kind = match kind {
            Some(kind) if is_plain => kind,
            _ => vault.look(&mut self.raw(), &source).await.map_err(explain_from)?.kind,
        };
        let is_file = !matches!(kind, EntryKind::Directory | EntryKind::Symlink);
        // On the server, files, folders and links are very different things that do not replace each other.
        let there = match is_plain && is_file && !replace {
            // It notices by itself.
            true => None,
            false => found(vault.look(&mut self.raw(), &target).await).map_err(explain)?,
        };
        match there.map(|there| there.kind) {
            None => {}
            Some(EntryKind::File) if replace && is_file => {}
            Some(EntryKind::Symlink) if replace => {
                vault.remove_file(&mut self.raw(), &target, to_path).await.map_err(explain)?;
            }
            Some(_) => return Err(Error::already_exists(to_path)),
        }
        vault.forget(&source);
        vault.forget(&target);
        if is_file {
            let mut raw = self.raw();
            vault.make_room(&mut raw, &target).await.map_err(explain)?;
            let (old, new) = (source.contents(), target.contents());
            if !replace {
                self.inner
                    .rename_entry(&old, EntryKind::File, &new, false)
                    .await
                    .map_err(explain)?;
            } else if !self.inner.replace_at_once(&old, &new).await.map_err(explain)? {
                // Under names that whoever cleans up later also knows.
                return Box::pin(replace_with_backup(self, from_path, to_path)).await;
            }
        } else if is_plain {
            let (old, new) = (&source.place, &target.place);
            let renaming = self.inner.rename_entry(old, EntryKind::Directory, new, false).await;
            return renaming.map_err(explain);
        } else {
            let mut raw = self.raw();
            if target.is_long() {
                vault.make_room(&mut raw, &target).await.map_err(explain)?;
            } else {
                raw.make_dir(&target.place).await.map_err(explain)?;
            }
            let (old, new) = (source.sign(kind), target.sign(kind));
            self.inner.rename_entry(&old, EntryKind::File, &new, false).await.map_err(explain)?;
        }
        vault.sweep(&mut self.raw(), &source, kind).await.map_err(explain_from)
    }

    async fn rename_any(
        &mut self,
        from: &RemotePath,
        kind: Option<EntryKind>,
        to: &RemotePath,
        replace: bool,
    ) -> Result<()> {
        match (self.find(from)?, self.find(to)?) {
            (None, None) => match kind {
                Some(kind) => self.inner.rename_entry(from, kind, to, replace).await,
                None => self.inner.rename(from, to, replace).await,
            },
            (Some((vault, from_parts)), Some((other, to_parts))) if Arc::ptr_eq(&vault, &other) => {
                self.move_within(&vault, (from_parts, from), (to_parts, to), kind, replace).await
            }
            _ => Err(Error::new(
                ErrorKind::Unsupported,
                text!("{from} would have to be encrypted or decrypted, so it can only be copied"),
            )),
        }
    }

    /// What has the permissions and the owner of something. A folder has two of these.
    async fn bearers(&mut self, vault: &Vault, mut parts: Parts) -> Result<Vec<RemotePath>> {
        let mut raw = self.raw();
        let node = match vault.locate_target(&mut raw, &mut parts, true).await? {
            Spot::Top => return Ok(vec![vault.inside("")]),
            Spot::Node(node) => node,
        };
        Ok(match vault.look(&mut raw, &node).await?.kind {
            EntryKind::Directory => {
                let id = vault.folder(&mut raw, &mut parts).await?;
                vec![vault.inside(&id), node.place]
            }
            _ => vec![node.contents()],
        })
    }
}

/// How `expect` looks to the server.
fn sealed_expect(vault: &Vault, expect: Expect) -> Expect {
    match expect {
        Expect::Unchanged(version) => {
            let size = version.size.map(|size| vault.keys.cipher().sealed_size(size));
            Expect::Unchanged(Fingerprint { size, ..version })
        }
        other => other,
    }
}

#[async_trait]
impl Remote for VaultRemote {
    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }

    async fn ping(&mut self) -> Result<()> {
        self.inner.ping().await
    }

    async fn ready(&mut self) -> Result<()> {
        self.inner.ready().await
    }

    fn recycle(self: Box<Self>) {
        self.inner.recycle();
    }

    fn reset_cached(&mut self) {
        self.inner.reset_cached();
    }

    async fn prioritize_edit(&mut self) {
        self.inner.prioritize_edit().await;
    }

    async fn home(&mut self) -> Result<RemotePath> {
        self.inner.home().await
    }

    async fn list(&mut self, dir: &RemotePath) -> Result<Vec<Entry>> {
        if self.find(dir)?.is_none() {
            return self.inner.list(dir).await;
        }
        let mut entries = Vec::new();
        self.list_stream(dir, &mut |batch| entries.extend(batch)).await?;
        Ok(entries)
    }

    async fn list_stream(
        &mut self,
        dir: &RemotePath,
        on_batch: &mut (dyn FnMut(Vec<Entry>) + Send),
    ) -> Result<()> {
        let Some((vault, mut parts)) = self.find(dir)? else {
            return self.inner.list_stream(dir, on_batch).await;
        };
        let result = self.list_vault(&vault, &mut parts, on_batch).await;
        result.map_err(|error| vault.explain(dir, error))
    }

    async fn stat(&mut self, path: &RemotePath) -> Result<Metadata> {
        let Some((vault, mut parts)) = self.find(path)? else { return self.inner.stat(path).await };
        let mut raw = self.raw();
        let look = async {
            let spot = vault.locate(&mut raw, &mut parts).await?;
            vault.look_at(&mut raw, &spot).await
        };
        look.await.map_err(|error| vault.explain(path, error))
    }

    async fn follow(&mut self, path: &RemotePath) -> Result<Metadata> {
        let Some((vault, mut parts)) = self.find(path)? else {
            return self.inner.follow(path).await;
        };
        let mut raw = self.raw();
        let look = async {
            let spot = vault.locate(&mut raw, &mut parts).await?;
            let metadata = vault.look_at(&mut raw, &spot).await?;
            if metadata.kind != EntryKind::Symlink {
                return Ok(metadata);
            }
            let spot = vault.locate_target(&mut raw, &mut parts, true).await?;
            vault.look_at(&mut raw, &spot).await
        };
        look.await.map_err(|error| vault.explain(path, error))
    }

    async fn stat_entry(&mut self, path: &RemotePath, kind: EntryKind) -> Result<Metadata> {
        match self.find(path)? {
            Some(_) => self.stat(path).await,
            None => self.inner.stat_entry(path, kind).await,
        }
    }

    async fn follow_for_download(
        &mut self,
        path: &RemotePath,
        selected: Option<EntryKind>,
        preopen_dir: bool,
    ) -> Result<Metadata> {
        if self.find(path)?.is_none() {
            return self.inner.follow_for_download(path, selected, preopen_dir).await;
        }
        match selected {
            Some(kind) => self.stat_entry(path, kind).await,
            None => self.follow(path).await,
        }
    }

    async fn resolve(&mut self, path: &RemotePath) -> Result<RemotePath> {
        let Some((vault, mut parts)) = self.find(path)? else {
            return self.inner.resolve(path).await;
        };
        let result = vault.locate_target(&mut self.raw(), &mut parts, true).await;
        match result.map_err(|error| vault.explain(path, error)) {
            // As with links on a server, these may lead to what is not there.
            Err(error) if error.kind != ErrorKind::NotFound => Err(error),
            _ => Ok(vault.path(&parts)),
        }
    }

    async fn space(&mut self, folder: &RemotePath) -> Result<Option<Space>> {
        match split(folder) {
            Some((vault, _)) => self.inner.space(&vault).await,
            None => self.inner.space(folder).await,
        }
    }

    async fn link(&mut self, path: &RemotePath, lifetime: Duration) -> Result<String> {
        if split(path).is_none() {
            return self.inner.link(path, lifetime).await;
        }
        Err(Error::new(
            ErrorKind::Unsupported,
            text!("{path} is encrypted, so nobody could do anything with a link to it"),
        ))
    }

    async fn make_dir(&mut self, path: &RemotePath) -> Result<()> {
        let Some((vault, parts)) = self.find(path)? else { return self.inner.make_dir(path).await };
        if parts.is_empty() {
            return Err(Error::already_exists(path));
        }
        let make = async {
            let node = self.node(&vault, parts).await?;
            vault.make_folder(&mut self.raw(), &node, path).await
        };
        make.await.map_err(|error| vault.explain(path, error))
    }

    async fn symlink(&mut self, path: &RemotePath, target: &[u8]) -> Result<()> {
        let Some((vault, parts)) = self.find(path)? else {
            return self.inner.symlink(path, target).await;
        };
        let target = std::str::from_utf8(target).map_err(|_| {
            Error::new(ErrorKind::InvalidInput, text!("invalid symbolic link target"))
        })?;
        // What is absolute here starts at the top of the vault for everybody else.
        let top = contents_of(&split(path).expect("in a vault").0).to_string();
        let target = match target.strip_prefix(&top) {
            Some("") => "/",
            Some(rest) if rest.starts_with('/') => rest,
            _ => target,
        };
        let make = async {
            let node = self.node(&vault, parts).await?;
            vault.make_link(&mut self.raw(), &node, path, target).await
        };
        make.await.map_err(|error| vault.explain(path, error))
    }

    async fn remove_file(&mut self, path: &RemotePath) -> Result<()> {
        let Some((vault, parts)) = self.find(path)? else {
            return self.inner.remove_file(path).await;
        };
        let remove = async {
            let node = self.node(&vault, parts).await?;
            vault.remove_file(&mut self.raw(), &node, path).await
        };
        remove.await.map_err(|error| vault.explain(path, error))
    }

    async fn remove_dir(&mut self, path: &RemotePath) -> Result<()> {
        let Some((vault, parts)) = self.find(path)? else {
            return self.inner.remove_dir(path).await;
        };
        let remove = async {
            let node = self.node(&vault, parts).await?;
            vault.remove_folder(&mut self.raw(), &node, path).await
        };
        remove.await.map_err(|error| vault.explain(path, error))
    }

    async fn check_removable(&mut self, path: &RemotePath) -> Result<()> {
        match self.find(path)? {
            None => self.inner.check_removable(path).await,
            Some((_, parts)) if parts.is_empty() => Err(whole_vault()),
            Some(_) => Ok(()),
        }
    }

    async fn rename(&mut self, from: &RemotePath, to: &RemotePath, replace: bool) -> Result<()> {
        self.rename_any(from, None, to, replace).await
    }

    async fn rename_entry(
        &mut self,
        from: &RemotePath,
        kind: EntryKind,
        to: &RemotePath,
        replace: bool,
    ) -> Result<()> {
        self.rename_any(from, Some(kind), to, replace).await
    }

    async fn set_mode(&mut self, path: &RemotePath, mode: u32) -> Result<()> {
        let Some((vault, parts)) = self.find(path)? else {
            return self.inner.set_mode(path, mode).await;
        };
        let set = async {
            for place in self.bearers(&vault, parts).await? {
                self.inner.set_mode(&place, mode).await?;
            }
            Ok(())
        };
        set.await.map_err(|error| vault.explain(path, error))
    }

    async fn set_owner(&mut self, path: &RemotePath, owner: (u32, u32)) -> Result<()> {
        let Some((vault, parts)) = self.find(path)? else {
            return self.inner.set_owner(path, owner).await;
        };
        let set = async {
            for place in self.bearers(&vault, parts).await? {
                self.inner.set_owner(&place, owner).await?;
            }
            Ok(())
        };
        set.await.map_err(|error| vault.explain(path, error))
    }

    async fn check_same_owner(&mut self, path: &RemotePath, other: &RemotePath) -> Result<()> {
        let mut places = Vec::new();
        for path in [path, other] {
            places.push(match self.find(path)? {
                None => path.clone(),
                Some((vault, parts)) => {
                    let bearers = self.bearers(&vault, parts).await;
                    let bearers = bearers.map_err(|error| vault.explain(path, error))?;
                    bearers.into_iter().next().expect("there always is one")
                }
            });
        }
        self.inner.check_same_owner(&places[0], &places[1]).await
    }

    async fn read(&mut self, path: &RemotePath, offset: u64) -> Result<Box<dyn RemoteReader>> {
        match split(path) {
            None => self.inner.read(path, offset).await,
            Some(_) => self.open(path, offset, None, &mut None).await,
        }
    }

    async fn read_sized(
        &mut self,
        path: &RemotePath,
        offset: u64,
        size: Option<u64>,
    ) -> Result<Box<dyn RemoteReader>> {
        match split(path) {
            None => self.inner.read_sized(path, offset, size).await,
            Some(_) => self.open(path, offset, size, &mut None).await,
        }
    }

    async fn read_resumable(
        &mut self,
        path: &RemotePath,
        offset: u64,
        size: Option<u64>,
        staged: &mut Option<Staged>,
    ) -> Result<Box<dyn RemoteReader>> {
        self.open(path, offset, size, staged).await
    }

    async fn write(&mut self, path: &RemotePath, offset: u64) -> Result<Box<dyn RemoteWriter>> {
        self.create(path, offset, None, &mut None).await
    }

    async fn write_sized(
        &mut self,
        path: &RemotePath,
        offset: u64,
        size: u64,
    ) -> Result<Box<dyn RemoteWriter>> {
        match split(path) {
            None => self.inner.write_sized(path, offset, size).await,
            Some(_) => self.create(path, offset, Some(size), &mut None).await,
        }
    }

    async fn write_resumable(
        &mut self,
        path: &RemotePath,
        offset: u64,
        size: u64,
        staged: &mut Option<Staged>,
    ) -> Result<Box<dyn RemoteWriter>> {
        self.create(path, offset, Some(size), staged).await
    }

    async fn store(
        &mut self,
        path: &RemotePath,
        size: u64,
        expect: Expect,
        staged: &mut Option<Staged>,
    ) -> Result<Box<dyn RemoteWriter>> {
        let Some((vault, parts)) = self.find(path)? else {
            return self.inner.store(path, size, expect, staged).await;
        };
        let explain = |error| vault.explain(path, error);
        let (node, place) = self.file(vault.clone(), path, parts).await?;
        vault.make_room(&mut self.raw(), &node).await.map_err(explain)?;
        vault.forget_header(&place.contents);
        let earlier = staged.take().and_then(|staged| staged.downcast::<Progress>().ok());
        let progress = earlier.unwrap_or_else(|| Progress::new(&vault));
        *staged = Some(progress.clone());
        let mut inner_staged = progress.inner.lock().unwrap().take();
        let size = vault.keys.cipher().sealed_size(size);
        let expect = sealed_expect(&vault, expect);
        let inner = self.inner.store(&place.contents, size, expect, &mut inner_staged).await;
        *progress.inner.lock().unwrap() = inner_staged;
        Ok(Box::new(Writer::whole(inner.map_err(explain)?, place, progress)))
    }

    async fn write_new_small(
        &mut self,
        path: &RemotePath,
        data: &[u8],
        direct_sent: &AtomicU64,
    ) -> Result<Option<Metadata>> {
        match self.find(path)? {
            Some(_) => Ok(None),
            None => self.inner.write_new_small(path, data, direct_sent).await,
        }
    }
}
