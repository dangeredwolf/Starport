//! Many files in vaults at once.

use std::sync::Arc;

use async_trait::async_trait;
use futures_util::{StreamExt, stream};

use super::{
    Parts, Vaults,
    tree::{Many, Node, Spot, Vault, damaged, whole_vault},
    vault_of,
};
use crate::{
    BulkRemote, DirPin, Entry, Error, Metadata, Onto, RemotePath, Result, remote::PendingDir,
};

/// How many folders to find out more about at the same time, for each that is listed.
const LOOKS: usize = 32;

pub struct VaultBulk {
    inner: Arc<dyn BulkRemote>,
    vaults: Arc<Vaults>,
}

impl VaultBulk {
    pub fn new(inner: Arc<dyn BulkRemote>, vaults: Arc<Vaults>) -> Self {
        Self { inner, vaults }
    }

    fn raw(&self) -> Many {
        Many(self.inner.clone())
    }

    async fn node(&self, vault: &Vault, mut parts: Parts) -> Result<Node> {
        match vault.locate(&mut self.raw(), &mut parts).await? {
            Spot::Node(node) => Ok(node),
            Spot::Top => Err(whole_vault()),
        }
    }

    async fn list_vault(
        &self,
        vault: &Vault,
        mut parts: Parts,
        on_batch: &mut (dyn FnMut(Vec<Entry>) + Send),
    ) -> Result<()> {
        let mut raw = self.raw();
        let id = &vault.folder(&mut raw, &mut parts).await?;
        let mut unclear = Vec::new();
        // Whatever takes more than its name to describe comes later.
        let mut handle = |entries| {
            if vault.check_open().is_err() {
                return;
            }
            let (clear, rest) = vault.read_listing(id, entries);
            unclear.extend(rest);
            if !clear.is_empty() {
                on_batch(clear);
            }
        };
        self.inner.list_stream(&vault.inside(id), &mut handle).await?;
        vault.check_open()?;
        let look = |unclear| {
            let mut raw = self.raw();
            async move { vault.clear_up(&mut raw, id, unclear).await }
        };
        let mut looks = stream::iter(unclear.into_iter().map(look)).buffer_unordered(LOOKS);
        while let Some(entry) = looks.next().await {
            vault.check_open()?;
            if let Some(entry) = entry? {
                on_batch(vec![entry]);
            }
        }
        Ok(())
    }

    async fn read_vault(
        &self,
        vault: &Vault,
        mut parts: Parts,
        path: &RemotePath,
        size: Option<u64>,
    ) -> Result<Vec<u8>> {
        let spot = vault.locate_target(&mut self.raw(), &mut parts, false).await?;
        let Spot::Node(node) = spot else { return Err(whole_vault()) };
        let size = size.map(|size| vault.keys.cipher().sealed_size(size));
        let sealed = self.inner.read_small(&node.contents(), size).await?;
        vault.check_open()?;
        vault.keys.open_all(sealed).map_err(|_| damaged(path))
    }
}

#[async_trait]
impl BulkRemote for VaultBulk {
    fn concurrency(&self) -> usize {
        self.inner.concurrency()
    }

    fn small_file_limit(&self) -> u64 {
        // Encrypted files are larger, in either kind of vault. This is far more than what that adds to one
        // of this size.
        let limit = self.inner.small_file_limit();
        limit.saturating_sub(limit / 256 + 256)
    }

    async fn is_crowded(&self) -> bool {
        self.inner.is_crowded().await
    }

    fn hides_links(&self) -> bool {
        self.inner.hides_links()
    }

    fn is_object_storage(&self, path: &RemotePath) -> bool {
        // Folders in a vault have IDs, so they do not come into being by themselves.
        vault_of(path).is_none() && self.inner.is_object_storage(path)
    }

    async fn reserve_dir(&self, path: &RemotePath) -> Result<()> {
        match vault_of(path) {
            Some(_) => self.make_dir(path).await,
            None => self.inner.reserve_dir(path).await,
        }
    }

    fn queue_make_dir(&self, path: &RemotePath, parent: Option<&DirPin>) -> Option<PendingDir> {
        // In a vault, it takes several steps that depend on each other.
        match vault_of(path) {
            Some(_) => None,
            None => self.inner.queue_make_dir(path, parent),
        }
    }

    async fn write_small_pinned(
        &self,
        path: &RemotePath,
        data: &[u8],
        onto: Onto,
        pin: Option<&DirPin>,
    ) -> Result<bool> {
        match vault_of(path) {
            Some(_) => self.write_small(path, data, onto).await,
            None => self.inner.write_small_pinned(path, data, onto, pin).await,
        }
    }

    async fn list_stream(
        &self,
        dir: &RemotePath,
        on_batch: &mut (dyn FnMut(Vec<Entry>) + Send),
    ) -> Result<()> {
        let Some((vault, parts)) = self.vaults.find(dir)? else {
            return self.inner.list_stream(dir, on_batch).await;
        };
        let result = self.list_vault(&vault, parts, on_batch).await;
        result.map_err(|error| vault.explain(dir, error))
    }

    async fn stat(&self, path: &RemotePath) -> Result<Metadata> {
        let Some((vault, mut parts)) = self.vaults.find(path)? else {
            return self.inner.stat(path).await;
        };
        let mut raw = self.raw();
        let look = async {
            let spot = vault.locate(&mut raw, &mut parts).await?;
            vault.look_at(&mut raw, &spot).await
        };
        look.await.map_err(|error| vault.explain(path, error))
    }

    async fn check_removable(&self, path: &RemotePath) -> Result<()> {
        match self.vaults.find(path)? {
            None => self.inner.check_removable(path).await,
            Some((_, parts)) if parts.is_empty() => Err(whole_vault()),
            Some(_) => Ok(()),
        }
    }

    async fn follow(&self, path: &RemotePath) -> Result<Metadata> {
        let Some((vault, mut parts)) = self.vaults.find(path)? else {
            return self.inner.follow(path).await;
        };
        let mut raw = self.raw();
        let look = async {
            let spot = vault.locate_target(&mut raw, &mut parts, true).await?;
            vault.look_at(&mut raw, &spot).await
        };
        look.await.map_err(|error| vault.explain(path, error))
    }

    async fn read_small(&self, path: &RemotePath, expected_size: Option<u64>) -> Result<Vec<u8>> {
        let Some((vault, parts)) = self.vaults.find(path)? else {
            return self.inner.read_small(path, expected_size).await;
        };
        let result = self.read_vault(&vault, parts, path, expected_size).await;
        result.map_err(|error| vault.explain(path, error))
    }

    async fn make_dir(&self, path: &RemotePath) -> Result<()> {
        let Some((vault, parts)) = self.vaults.find(path)? else {
            return self.inner.make_dir(path).await;
        };
        if parts.is_empty() {
            return Err(Error::already_exists(path));
        }
        let make = async {
            let node = self.node(&vault, parts).await?;
            vault.make_folder(&mut self.raw(), &node, path).await
        };
        make.await.map_err(|error| vault.explain(path, error))
    }

    async fn write_small(&self, path: &RemotePath, data: &[u8], onto: Onto) -> Result<bool> {
        let Some((vault, parts)) = self.vaults.find(path)? else {
            return self.inner.write_small(path, data, onto).await;
        };
        let write = async {
            let node = self.node(&vault, parts).await?;
            if node.is_long() {
                // What the server says about the folder that this is in says nothing about the file.
                if onto != Onto::FreshFolder {
                    return Ok(false);
                }
                vault.make_room(&mut self.raw(), &node).await?;
            }
            vault.forget_header(&node.contents());
            self.inner.write_small(&node.contents(), &vault.keys.seal_all(data), onto).await
        };
        write.await.map_err(|error| vault.explain(path, error))
    }

    async fn remove_file(&self, path: &RemotePath) -> Result<()> {
        let Some((vault, parts)) = self.vaults.find(path)? else {
            return self.inner.remove_file(path).await;
        };
        let remove = async {
            let node = self.node(&vault, parts).await?;
            vault.remove_file(&mut self.raw(), &node, path).await
        };
        remove.await.map_err(|error| vault.explain(path, error))
    }

    async fn remove_dir(&self, path: &RemotePath) -> Result<()> {
        let Some((vault, parts)) = self.vaults.find(path)? else {
            return self.inner.remove_dir(path).await;
        };
        let remove = async {
            let node = self.node(&vault, parts).await?;
            vault.remove_folder(&mut self.raw(), &node, path).await
        };
        remove.await.map_err(|error| vault.explain(path, error))
    }
}
