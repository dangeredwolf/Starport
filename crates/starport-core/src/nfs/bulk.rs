//! Folders with many small files, all of them at once over one connection.

use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::Mutex;

use super::{Files, Server, shares::LARGEST_CHUNK};
use crate::{
    BulkRemote, Entry, Error, Metadata, Onto, RemotePath, Result, session::sanitize_entries,
};

/// Servers work on some of these at a time and let the rest wait, but it takes many to make up for the
/// distance.
const CONCURRENCY: usize = 128;

pub(super) struct NfsBulk {
    server: Arc<Server>,
    /// Replaced when it breaks, as this has to last for as long as the whole transfer.
    files: Mutex<Option<Arc<Files>>>,
}

impl NfsBulk {
    pub async fn open(server: Arc<Server>) -> Result<Self> {
        let files = Arc::new(server.files(None).await?);
        Ok(Self { server, files: Mutex::new(Some(files)) })
    }

    async fn files(&self) -> Result<Arc<Files>> {
        let mut current = self.files.lock().await;
        if let Some(files) = &*current
            && files.is_open()
        {
            return Ok(files.clone());
        }
        let files = Arc::new(self.server.files(None).await?);
        *current = Some(files.clone());
        Ok(files)
    }

    async fn settle<T>(&self, files: &Arc<Files>, result: Result<T>) -> Result<T> {
        if result.as_ref().is_err_and(Error::is_transient) {
            let mut current = self.files.lock().await;
            // Everything that was under way fails, but only the first is news.
            if current.as_ref().is_some_and(|current| Arc::ptr_eq(current, files)) {
                *current = None;
                self.server.forget();
            }
        }
        result
    }
}

#[async_trait]
impl BulkRemote for NfsBulk {
    fn concurrency(&self) -> usize {
        CONCURRENCY
    }

    fn small_file_limit(&self) -> u64 {
        LARGEST_CHUNK.into()
    }

    async fn list_stream(
        &self,
        dir: &RemotePath,
        on_batch: &mut (dyn FnMut(Vec<Entry>) + Send),
    ) -> Result<()> {
        let files = self.files().await?;
        let mut forward = |mut batch: Vec<Entry>| {
            sanitize_entries(&mut batch);
            if !batch.is_empty() {
                on_batch(batch);
            }
        };
        let result = files.list(dir, &mut forward).await;
        self.settle(&files, result).await
    }

    async fn stat(&self, path: &RemotePath) -> Result<Metadata> {
        let files = self.files().await?;
        let result = files.stat(path, false).await;
        self.settle(&files, result).await
    }

    async fn check_removable(&self, path: &RemotePath) -> Result<()> {
        let files = self.files().await?;
        let result = files.check_not_shared(path).await;
        self.settle(&files, result).await
    }

    async fn follow(&self, path: &RemotePath) -> Result<Metadata> {
        let files = self.files().await?;
        let result = files.stat(path, true).await;
        self.settle(&files, result).await
    }

    async fn read_small(&self, path: &RemotePath, _: Option<u64>) -> Result<Vec<u8>> {
        let files = self.files().await?;
        let result = files.read_small(path, self.small_file_limit()).await;
        self.settle(&files, result).await
    }

    async fn make_dir(&self, path: &RemotePath) -> Result<()> {
        let files = self.files().await?;
        let result = files.make_dir(path).await;
        self.settle(&files, result).await
    }

    async fn write_small(&self, path: &RemotePath, data: &[u8], onto: Onto) -> Result<bool> {
        let files = self.files().await?;
        let result = files.write_small(path, data, onto).await;
        self.settle(&files, result).await
    }

    async fn remove_file(&self, path: &RemotePath) -> Result<()> {
        let files = self.files().await?;
        let result = files.remove_file(path).await;
        self.settle(&files, result).await
    }

    async fn remove_dir(&self, path: &RemotePath) -> Result<()> {
        let files = self.files().await?;
        let result = files.remove_dir(path).await;
        self.settle(&files, result).await
    }
}
