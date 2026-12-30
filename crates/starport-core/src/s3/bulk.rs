//! Pooled parallel operations for S3 folder uploads, downloads, listings and deletes.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
};

use async_trait::async_trait;
use hyper::{
    Method,
    body::Bytes,
    header::{CONTENT_LENGTH, CONTENT_TYPE, HeaderValue},
};
use starport_text::text;
use tokio::sync::Semaphore;

use super::{
    CREATE_BUCKET, ConnectorInner, DELETE_BUCKET,
    http::{Client, Place, Request, read_bytes},
    listing_entries, not_for_buckets,
    xml::Listing,
};
use crate::{
    BulkRemote, Entry, EntryKind, Error, ErrorKind, Metadata, Onto, RemotePath, Result,
    http::REPLY, session::sanitize_entries,
};

// Dropping an unsafe key silently would make a partial folder copy look complete.
fn check_names(dir: &RemotePath, batch: &mut Vec<Entry>) -> Result<()> {
    let count = batch.len();
    sanitize_entries(batch);
    if batch.len() != count {
        return Err(Error::new(
            ErrorKind::Unsupported,
            text!("{dir} contains object keys that cannot be represented as file names"),
        ));
    }
    Ok(())
}

/// Target concurrency for small-file folder transfers on S3.
pub(super) const BULK_CONCURRENCY: usize = 32;
/// Files up to 1 MiB use `read_small` / `write_small` in memory (bounded by `SMALL_MEM_BUDGET_KIB`).
const SMALL_FILE_LIMIT: u64 = 1 << 20;
/// Connections to pre-warm in the background when opening a bulk worker.
pub(super) const BULK_PREWARM: usize = 32;

/// Minimum fresh-folder files in a single bulk upload before spending a probe PUT to verify
/// whether the server enforces `If-None-Match: *`. Tiny 1–3 file folders never benefit from it.
const CONDITION_PROBE_THRESHOLD: usize = 4;

pub(super) struct S3Bulk {
    inner: Arc<ConnectorInner>,
    /// Folder prefixes verified absent when reserved/created in this bulk transfer.
    fresh_roots: Mutex<Vec<Place>>,
    /// Fresh-folder files stored so far in this bulk transfer.
    fresh_puts: AtomicUsize,
    /// Transfer-scoped directory listings captured during this download's initial probe.
    cached_listings: Mutex<HashMap<Place, Listing>>,
    /// Caps in-flight requests dynamically when the server signals 503 SlowDown.
    in_flight: Semaphore,
}

impl S3Bulk {
    pub(super) async fn open(inner: Arc<ConnectorInner>) -> Result<Self> {
        if !inner.shared.is_introduced() {
            let client = inner.prepare_client(false).await?;
            client.return_to_pool();
        }
        inner.shared.prewarm(BULK_PREWARM);
        Ok(Self::with_cached_listings(inner, HashMap::new()))
    }

    pub(super) fn with_cached_listings(
        inner: Arc<ConnectorInner>,
        cached_listings: HashMap<Place, Listing>,
    ) -> Self {
        Self {
            inner,
            fresh_roots: Mutex::default(),
            fresh_puts: AtomicUsize::new(0),
            cached_listings: Mutex::new(cached_listings),
            in_flight: Semaphore::new(BULK_CONCURRENCY),
        }
    }

    fn is_under_fresh_root(&self, place: &Place) -> bool {
        let roots = self.fresh_roots.lock().unwrap();
        roots.iter().any(|root| {
            root.bucket == place.bucket
                && (place.key == root.key || place.key.starts_with(&root.key))
        })
    }

    async fn take_client(&self) -> Result<Client> {
        self.inner.prepare_client(false).await
    }

    /// Limits active requests according to the adaptive 503 SlowDown throttle.
    async fn acquire_slot(&self) -> tokio::sync::SemaphorePermit<'_> {
        let cap = self.inner.shared.concurrency_cap(BULK_CONCURRENCY);
        let weight = (BULK_CONCURRENCY / cap).clamp(1, BULK_CONCURRENCY) as u32;
        self.in_flight.acquire_many(weight).await.expect("never closed")
    }

    /// Checks whether either an object at `place` or any key under `place/` already exists.
    /// Uses a single delimited `ListObjectsV2` with `prefix = key` (without trailing slash), which
    /// reports both an exact object `key` (in `Contents`) and any prefix `key/` (collapsed into one
    /// `CommonPrefixes` entry) in 1 RTT. Falls back to exact `HEAD` + `sample` only if truncated.
    async fn exists(&self, place: &Place) -> Result<bool> {
        let folder = place.as_folder();
        let mut client = self.take_client().await?;
        let listing = self.inner.page(&mut client, place, false, None, None).await?;
        if listing.files.iter().any(|f| f.key == place.key || f.key == folder.key)
            || listing.folders.contains(&folder.key)
        {
            client.return_to_pool();
            return Ok(true);
        }
        if listing.next.is_none() {
            client.return_to_pool();
            return Ok(false);
        }
        // Rare case: >1000 keys share `place.key` as a prefix. Fall back to exact probes.
        let found_file = self.inner.look_refusal(&mut client, place).await?.is_some();
        if found_file {
            client.return_to_pool();
            return Ok(true);
        }
        let dir_listing = self.inner.page(&mut client, &folder, true, Some(2), None).await?;
        client.return_to_pool();
        Ok(!dir_listing.files.is_empty())
    }

    async fn put_dir_marker(&self, place: &Place) -> Result<()> {
        let folder = place.as_folder();
        let mut client = self.take_client().await?;
        let request =
            Request::new(Method::PUT, &folder).header("content-type", "application/x-directory");
        self.inner.call(&mut client, &request).await?;
        client.return_to_pool();
        Ok(())
    }
}

#[async_trait]
impl BulkRemote for S3Bulk {
    fn concurrency(&self) -> usize {
        BULK_CONCURRENCY
    }

    fn small_file_limit(&self) -> u64 {
        SMALL_FILE_LIMIT
    }

    fn is_object_storage(&self, _path: &RemotePath) -> bool {
        true
    }

    async fn reserve_dir(&self, path: &RemotePath) -> Result<()> {
        let place = Place::new(path);
        if place.key.is_empty() {
            return match self.stat(path).await {
                Ok(_) => Err(Error::already_exists(path)),
                Err(error) if error.is_transient() => Err(error),
                Err(_) => Err(not_for_buckets(path, CREATE_BUCKET)),
            };
        }
        if self.exists(&place).await? {
            return Err(Error::already_exists(path));
        }
        self.fresh_roots.lock().unwrap().push(place.as_folder());
        Ok(())
    }

    async fn list_stream(
        &self,
        dir: &RemotePath,
        on_batch: &mut (dyn FnMut(Vec<Entry>) + Send),
    ) -> Result<()> {
        let _slot = self.acquire_slot().await;
        let place = Place::new(dir);
        if place.bucket.is_none() {
            let mut client = self.take_client().await?;
            let result = self
                .inner
                .list_buckets_stream(&mut client, &mut |mut batch| {
                    sanitize_entries(&mut batch);
                    if !batch.is_empty() {
                        on_batch(batch);
                    }
                })
                .await;
            if result.is_ok() {
                client.return_to_pool();
            }
            return result;
        }
        let folder = place.as_folder();
        let mut next = None;
        if let Some(mut cached) = self.cached_listings.lock().unwrap().remove(&folder) {
            next = cached.next.take();
            let mut batch = listing_entries(&folder, &cached);
            check_names(dir, &mut batch)?;
            if !batch.is_empty() {
                on_batch(batch);
            }
            if next.is_none() {
                return Ok(());
            }
        }
        let mut client = self.take_client().await?;
        loop {
            let mut listing =
                self.inner.page(&mut client, &folder, false, None, next.clone()).await?;
            if next.is_some() && next == listing.next {
                return Err(Error::new(
                    ErrorKind::Server,
                    text!("the server repeated a listing page"),
                ));
            }
            next = listing.next.take();
            let mut batch = listing_entries(&folder, &listing);
            check_names(dir, &mut batch)?;
            if !batch.is_empty() {
                on_batch(batch);
            }
            if next.is_none() {
                client.return_to_pool();
                return Ok(());
            }
        }
    }

    async fn stat(&self, path: &RemotePath) -> Result<Metadata> {
        let _slot = self.acquire_slot().await;
        let place = Place::new(path);
        let mut client = self.take_client().await?;
        if place.key.is_empty() {
            if place.bucket.is_some() {
                self.inner.page(&mut client, &place, true, Some(2), None).await?;
            }
            client.return_to_pool();
            return Ok(Metadata::new(EntryKind::Directory));
        }
        let found = self.inner.look_refusal(&mut client, &place).await;
        let error = match found {
            Ok(Some(head)) => {
                client.return_to_pool();
                return Ok(head.metadata());
            }
            Ok(None) => Error::not_found(path),
            Err(refusal) if refusal.error.kind == ErrorKind::PermissionDenied => refusal.error,
            Err(refusal) => return Err(refusal.into()),
        };
        let folder = place.as_folder();
        match self.inner.page(&mut client, &folder, true, Some(2), None).await {
            Ok(listing) if !listing.files.is_empty() => {
                client.return_to_pool();
                Ok(Metadata::new(EntryKind::Directory))
            }
            Err(other) if other.error.is_transient() => Err(other.into()),
            _ => {
                client.return_to_pool();
                Err(error)
            }
        }
    }

    async fn check_removable(&self, path: &RemotePath) -> Result<()> {
        match Place::new(path).key.is_empty() {
            true => Err(not_for_buckets(path, DELETE_BUCKET)),
            false => Ok(()),
        }
    }

    async fn follow(&self, path: &RemotePath) -> Result<Metadata> {
        self.stat(path).await
    }

    async fn read_small(&self, path: &RemotePath, _expected_size: Option<u64>) -> Result<Vec<u8>> {
        let _slot = self.acquire_slot().await;
        let place = Place::new(path);
        let mut client = self.take_client().await?;
        let request = Request::new(Method::GET, &place);
        let response = self.inner.fetch(&mut client, &request).await?;
        let (head, body) = response.into_parts();
        let content_length = head
            .headers
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok());
        if let Some(len) = content_length
            && len > SMALL_FILE_LIMIT
        {
            client.close();
            return Err(Error::new(
                ErrorKind::TooLarge,
                text!("{path} is larger than {limit} bytes", limit = SMALL_FILE_LIMIT),
            ));
        }
        let hint = content_length.and_then(|len| usize::try_from(len).ok());
        let data =
            match read_bytes(body, REPLY, &place, Some(SMALL_FILE_LIMIT as usize), hint).await {
                Ok(data) => data,
                Err(error) => {
                    client.close();
                    return Err(error);
                }
            };
        if let Some(expected) = content_length
            && data.len() as u64 != expected
        {
            client.close();
            return Err(Error::lost(text!(
                "the server stopped after {got} of {expected} bytes",
                got = data.len()
            )));
        }
        client.return_to_pool();
        Ok(data)
    }

    async fn make_dir(&self, path: &RemotePath) -> Result<()> {
        let place = Place::new(path);
        if place.key.is_empty() {
            return match self.stat(path).await {
                Ok(_) => Err(Error::already_exists(path)),
                Err(error) if error.is_transient() => Err(error),
                Err(_) => Err(not_for_buckets(path, CREATE_BUCKET)),
            };
        }
        let _slot = self.acquire_slot().await;
        if !self.is_under_fresh_root(&place) && self.exists(&place).await? {
            return Err(Error::already_exists(path));
        }
        self.put_dir_marker(&place).await
    }

    async fn write_small(&self, path: &RemotePath, data: &[u8], onto: Onto) -> Result<bool> {
        let _slot = self.acquire_slot().await;
        let place = Place::new(path);
        if place.key.is_empty() {
            return Err(Error::new(
                ErrorKind::Unsupported,
                text!("{path}: files can only be stored inside of a bucket"),
            ));
        }
        let mut client = self.take_client().await?;
        let is_fresh = self.is_under_fresh_root(&place);
        let mut checked_absent = false;
        let original = match onto {
            Onto::FreshFolder => None,
            // Only skip per-file HEAD after this session has proven the server enforces
            // `If-None-Match: *` with 412 (servers like Garage silently ignore it).
            Onto::Nothing if is_fresh && client.shared.conditions_verified() => None,
            Onto::Nothing => {
                let existing = self.inner.look_refusal(&mut client, &place).await?;
                if existing.is_some() {
                    client.return_to_pool();
                    return Ok(false);
                }
                checked_absent = true;
                None
            }
            Onto::Anything => self.inner.look_refusal(&mut client, &place).await?,
        };
        let headers = match &original {
            Some(head) => client.attributes(&place, Some(head)).await?,
            None => {
                let mut headers = hyper::HeaderMap::new();
                let name = String::from_utf8_lossy(&place.key);
                if let Some(kind) = mime_guess::from_path(&*name).first_raw() {
                    headers.insert(CONTENT_TYPE, HeaderValue::from_static(kind));
                }
                headers
            }
        };
        let contents = Bytes::copy_from_slice(data);
        loop {
            let use_condition = onto == Onto::Nothing && client.shared.has_conditions();
            if onto == Onto::Nothing && !use_condition && !checked_absent {
                if self.inner.look_refusal(&mut client, &place).await?.is_some() {
                    client.return_to_pool();
                    return Ok(false);
                }
                checked_absent = true;
            }
            let mut request = Request::new(Method::PUT, &place);
            request.headers = headers.clone();
            request.contents = contents.clone();
            if use_condition {
                request = request.header("if-none-match", "*");
            }
            match self.inner.call(&mut client, &request).await {
                Ok(_) => {
                    // Establish once per session whether `If-None-Match: *` is truly enforced by
                    // repeating the conditional PUT on a key we just stored ourselves (only once a
                    // transfer has enough fresh files that skipping later HEADs pays for the probe).
                    if onto == Onto::Nothing
                        && is_fresh
                        && use_condition
                        && !client.shared.conditions_verified()
                        && self.fresh_puts.fetch_add(1, Relaxed) + 1 >= CONDITION_PROBE_THRESHOLD
                        && client.shared.try_begin_condition_probe()
                    {
                        match self.inner.call(&mut client, &request).await {
                            Err(refusal) if refusal.error.kind == ErrorKind::RemoteChanged => {
                                client.shared.mark_conditions_verified();
                                client.return_to_pool();
                            }
                            Ok(_) => {
                                tracing::debug!(
                                    "server ignored If-None-Match: *; keeping per-file HEAD"
                                );
                                client.shared.give_up_conditions();
                                client.return_to_pool();
                            }
                            Err(refusal) if client.shared.may_lack_conditions(&refusal) => {
                                client.shared.give_up_conditions();
                                client.return_to_pool();
                            }
                            Err(refusal) => {
                                client.shared.cancel_condition_probe();
                                if refusal.status.is_some() {
                                    client.return_to_pool();
                                } else {
                                    client.close();
                                }
                            }
                        }
                        return Ok(true);
                    }
                    client.return_to_pool();
                    return Ok(true);
                }
                Err(refusal) if use_condition && refusal.error.kind == ErrorKind::RemoteChanged => {
                    client.return_to_pool();
                    return Ok(false);
                }
                Err(refusal) if use_condition && client.shared.may_lack_conditions(&refusal) => {
                    tracing::debug!(error = %refusal.error, "trying again without a condition");
                    client.shared.give_up_conditions();
                }
                Err(refusal) => return Err(refusal.into()),
            }
        }
    }

    async fn remove_file(&self, path: &RemotePath) -> Result<()> {
        let _slot = self.acquire_slot().await;
        let place = Place::new(path);
        if place.key.is_empty() {
            return Err(not_for_buckets(path, DELETE_BUCKET));
        }
        let mut client = self.take_client().await?;
        let request = Request::new(Method::DELETE, &place);
        match self.inner.call(&mut client, &request).await {
            Ok(_) => {
                client.return_to_pool();
                Ok(())
            }
            Err(refusal) if refusal.code == "NoSuchKey" => {
                client.return_to_pool();
                Ok(())
            }
            Err(refusal) => Err(refusal.into()),
        }
    }

    async fn remove_dir(&self, path: &RemotePath) -> Result<()> {
        let _slot = self.acquire_slot().await;
        self.check_removable(path).await?;
        let folder = Place::new(path).as_folder();
        let mut client = self.take_client().await?;
        let listing = self.inner.page(&mut client, &folder, true, Some(2), None).await?;
        if listing.files.iter().any(|file| file.key != folder.key) {
            client.return_to_pool();
            return Err(Error::not_empty(path));
        }
        if !listing.files.is_empty() {
            let request = Request::new(Method::DELETE, &folder);
            match self.inner.call(&mut client, &request).await {
                Ok(_) => {}
                Err(refusal) if refusal.code == "NoSuchKey" => {}
                Err(refusal) => return Err(refusal.into()),
            }
        }
        client.return_to_pool();
        Ok(())
    }
}
