//! What can be done with the files in a bucket.

use std::{collections::VecDeque, sync::Mutex, time::Duration};

use futures_util::future::{BoxFuture, join_all};
use hyper::{
    HeaderMap, Method, StatusCode,
    header::{CONTENT_LENGTH, CONTENT_TYPE, ETAG, HeaderValue, LAST_MODIFIED},
};
use starport_text::text;

use super::{
    http::{Client, Place, Request, Shared},
    upload::Multipart,
    xml::{self, Listing},
};
use crate::{
    EntryKind, Error, ErrorKind, Fingerprint, Metadata, Result,
    http::{Refusal, date, encode, revision},
};

/// The server does all the work, and some say nothing until they are done.
const COPYING: Duration = Duration::from_secs(300);
/// Copied in parts of this size beyond it, to notice whether there is progress. Amazon allows five
/// times as much at once.
const COPY_AT_ONCE: u64 = 1 << 30;
/// Only if there is nothing in its place.
const IF_NEW: (&str, &str) = ("if-none-match", "*");
/// For things that have to be done with every file in a folder.
const WORKERS: usize = 8;

/// Repeated when a file is replaced, as they would be lost otherwise.
const KEPT: [&str; 11] = [
    "cache-control",
    "content-disposition",
    "content-encoding",
    "content-language",
    "content-type",
    "expires",
    "x-amz-server-side-encryption",
    "x-amz-server-side-encryption-aws-kms-key-id",
    "x-amz-server-side-encryption-bucket-key-enabled",
    "x-amz-storage-class",
    "x-amz-website-redirect-location",
];

/// What the server says about a file.
#[derive(Debug, Clone)]
pub struct Head(HeaderMap);

impl Head {
    fn text(&self, name: impl hyper::header::AsHeaderName) -> Option<&str> {
        self.0.get(name)?.to_str().ok()
    }

    pub fn size(&self) -> Option<u64> {
        self.text(CONTENT_LENGTH)?.parse().ok()
    }

    /// Identifies this version of the file, for use in a condition.
    pub fn tag(&self) -> Option<&str> {
        // Some proxies turn them into weak ones, which never meet a condition.
        self.text(ETAG).filter(|tag| !tag.starts_with("W/"))
    }

    /// Whether this is the version that the server gave this `ETag` when it was stored.
    fn has_tag(&self, tag: &str) -> bool {
        // Not every server puts quotes around them everywhere.
        let bare = |tag: &str| tag.trim_start_matches("W/").trim_matches('"').to_owned();
        self.text(ETAG).is_some_and(|own| bare(own) == bare(tag))
    }

    /// Not given for the usual one.
    fn storage_class(&self) -> Option<String> {
        self.text("x-amz-storage-class").filter(|class| *class != "STANDARD").map(Into::into)
    }

    pub fn metadata(&self) -> Metadata {
        Metadata {
            size: self.size(),
            modified: self.text(LAST_MODIFIED).and_then(date),
            revision: self.text(ETAG).map(revision),
            ..Metadata::new(EntryKind::File)
        }
    }

    /// What it takes to notice that somebody else has saved this.
    fn version(&self, place: &Place) -> Fingerprint {
        let mut version = self.metadata().fingerprint();
        // Where these are real folders, deleting what is in one changes its date.
        if place.key.ends_with(b"/") && version.size == Some(0) {
            version.modified = None;
        }
        version
    }

    fn kept(&self) -> HeaderMap {
        let is_kept = |name: &str| KEPT.contains(&name) || name.starts_with("x-amz-meta-");
        let kept = self.0.iter().filter(|(name, _)| is_kept(name.as_str()));
        kept.map(|(name, value)| (name.clone(), value.clone())).collect()
    }
}

/// A file that was copied, with what it takes to recognize both the original and the copy.
pub struct Copied {
    pub from: Place,
    pub to: Place,
    original: Fingerprint,
    /// The `ETag` of the copy, if the server gave one.
    tag: Option<String>,
}

impl Client {
    /// `None` if there is no such file, although there may be a folder by that name.
    pub async fn look_refusal(&mut self, place: &Place) -> Result<Option<Head>, Refusal> {
        match self.fetch(&Request::new(Method::HEAD, place)).await {
            Ok(response) => Ok(Some(Head(response.into_parts().0.headers))),
            Err(refusal) if refusal.error.kind == ErrorKind::NotFound => Ok(None),
            Err(refusal) => Err(refusal),
        }
    }

    /// `None` if there is no such file, although there may be a folder by that name.
    pub async fn look(&mut self, place: &Place) -> Result<Option<Head>> {
        self.look_refusal(place).await.map_err(Into::into)
    }

    /// One page of what is in a folder. If `flat`, also of what is in the folders there.
    pub async fn page(
        &mut self,
        folder: &Place,
        flat: bool,
        limit: Option<u32>,
        next: Option<String>,
    ) -> Result<Listing, Refusal> {
        let bucket = folder.with_key("");
        let prefix = String::from_utf8(folder.key.clone()).map_err(|_| {
            Error::new(ErrorKind::InvalidInput, text!("{folder}: S3 needs names to be UTF-8"))
        })?;
        let mut request = Request::new(Method::GET, &bucket)
            .query("list-type", "2")
            .query("encoding-type", "url")
            .query("prefix", prefix);
        if !flat {
            request = request.query("delimiter", "/");
        }
        if let Some(limit) = limit {
            request = request.query("max-keys", limit.to_string());
        }
        if let Some(next) = next {
            request = request.query("continuation-token", next);
        }
        Ok(xml::listing(&self.call(&request).await?.1)?)
    }

    /// Whether we may see what is in a bucket.
    pub async fn knock(&mut self, bucket: &Place) -> Result<(), Refusal> {
        self.page(bucket, true, Some(1), None).await.map(drop)
    }

    /// Everything in a folder, by pages. If `flat`, also what is in the folders there, but not the
    /// folders themselves.
    pub async fn contents(
        &mut self,
        folder: &Place,
        flat: bool,
        mut each: impl FnMut(Listing) + Send,
    ) -> Result<()> {
        let mut next: Option<String> = None;
        loop {
            let mut listing = self.page(folder, flat, None, next.clone()).await?;
            if next.is_some() && next == listing.next {
                return Err(Error::new(
                    ErrorKind::Server,
                    text!("the server repeated a listing page"),
                ));
            }
            next = listing.next.take();
            each(listing);
            if next.is_none() {
                return Ok(());
            }
        }
    }

    /// The first few keys in a folder, which has none if it does not exist. One may be that of the
    /// folder itself: empty folders are kept as empty files whose names end with a slash.
    pub async fn sample(&mut self, folder: &Place) -> Result<Vec<Vec<u8>>> {
        let listing = self.page(folder, true, Some(2), None).await?;
        Ok(listing.files.into_iter().map(|file| file.key).collect())
    }

    /// Succeeds as well if there is no such file.
    pub async fn delete(&mut self, place: &Place) -> Result<()> {
        match self.call(&Request::new(Method::DELETE, place)).await {
            Ok(_) => Ok(()),
            Err(refusal) if refusal.code == "NoSuchKey" => Ok(()),
            Err(refusal) => Err(refusal.into()),
        }
    }

    /// Whether everyone may read this file because of a permission of its own.
    async fn is_public(&mut self, place: &Place) -> Result<bool> {
        if !self.shared.has_access_lists() || self.credentials.is_none() {
            return Ok(false);
        }
        match self.call(&Request::new(Method::GET, place).query("acl", "")).await {
            Ok((_, answer)) => Ok(xml::is_public(&answer)),
            Err(Refusal { error, .. }) if error.is_transient() => Err(error),
            Err(Refusal { error, .. }) => {
                tracing::debug!(%error, "cannot tell who may read this");
                if matches!(error.kind, ErrorKind::Unsupported | ErrorKind::Server) {
                    self.shared.give_up_access_lists();
                }
                Ok(false)
            }
        }
    }

    /// What has to be said about a file when storing it. A new version replaces everything about
    /// the original, so this repeats what is worth keeping.
    pub async fn attributes(
        &mut self,
        place: &Place,
        original: Option<&Head>,
    ) -> Result<HeaderMap> {
        let mut headers = original.map(Head::kept).unwrap_or_default();
        let is_vague = headers
            .get(CONTENT_TYPE)
            .is_none_or(|value| value.as_bytes().ends_with(b"/octet-stream"));
        // Browsers go by this when they decide whether to show a file or to download it.
        let name = String::from_utf8_lossy(&place.key);
        if is_vague && let Some(kind) = mime_guess::from_path(&*name).first_raw() {
            headers.insert(CONTENT_TYPE, HeaderValue::from_static(kind));
        }
        if original.is_some() && self.is_public(place).await? {
            headers.insert("x-amz-acl", HeaderValue::from_static("public-read"));
        }
        Ok(headers)
    }

    /// Deletes the original of a copy, unless it is not what was copied any more.
    pub async fn delete_original(&mut self, copy: &Copied) -> Result<()> {
        self.delete_known(&copy.from, |head| head.version(&copy.from) == copy.original).await
    }

    /// Deletes a copy, unless somebody else has replaced it.
    pub async fn delete_copy(&mut self, copy: &Copied) -> Result<()> {
        let Some(tag) = &copy.tag else {
            return Err(Error::new(
                ErrorKind::Unsupported,
                text!("{place}: the server didn't confirm the copy", place = copy.to),
            ));
        };
        self.delete_known(&copy.to, |head| head.has_tag(tag)).await
    }

    /// Fails with `RemoteChanged` if there is something else by now. Succeeds if there is nothing.
    async fn delete_known(
        &mut self,
        place: &Place,
        is_known: impl Fn(&Head) -> bool + Send + Sync,
    ) -> Result<()> {
        let changed = || {
            Error::new(
                ErrorKind::RemoteChanged,
                text!("{path} was changed on the server in the meantime", path = place),
            )
        };
        loop {
            // Always, as some servers ignore the condition.
            let Some(head) = self.look(place).await? else { return Ok(()) };
            if !is_known(&head) {
                return Err(changed());
            }
            let tag = head.tag().filter(|_| self.shared.has_delete_conditions());
            let Some(tag) = tag else { return self.delete(place).await };
            let request = Request::new(Method::DELETE, place).header("if-match", tag);
            let Err(refusal) = self.call(&request).await else { return Ok(()) };
            let is_puzzled =
                matches!(
                    refusal.status,
                    Some(StatusCode::BAD_REQUEST | StatusCode::NOT_IMPLEMENTED)
                ) && matches!(refusal.error.kind, ErrorKind::Server | ErrorKind::Unsupported);
            match refusal.error.kind {
                _ if refusal.code == "NoSuchKey" => return Ok(()),
                // Also the answer to asking again if it was us who deleted it.
                ErrorKind::RemoteChanged => {
                    return match self.look(place).await? {
                        Some(_) => Err(changed()),
                        None => Ok(()),
                    };
                }
                _ if is_puzzled => {
                    tracing::debug!(error = %refusal.error, "deleting without a condition");
                    self.shared.give_up_delete_conditions();
                }
                _ => return Err(refusal.into()),
            }
        }
    }

    /// If `is_new`, fails with `AlreadyExists` rather than replace anything. Some servers ignore that, so
    /// look first.
    pub async fn copy(&mut self, from: &Place, to: &Place, is_new: bool) -> Result<Copied> {
        let gone = || Error::not_found(from);
        // Before copying. If somebody saves in between, the original does not pass for what was
        // copied, and stays.
        let head = self.look(from).await?.ok_or_else(gone)?;
        let tag = match head.size().is_some_and(|size| size > COPY_AT_ONCE) {
            true => self.copy_in_parts(from, to, &head, is_new).await?,
            false => self.copy_at_once(from, to, &head, is_new).await?,
        };
        let original = head.version(from);
        Ok(Copied { from: from.clone(), to: to.clone(), original, tag })
    }

    async fn copy_at_once(
        &mut self,
        from: &Place,
        to: &Place,
        head: &Head,
        is_new: bool,
    ) -> Result<Option<String>> {
        let mut request =
            Request::new(Method::PUT, to).header("x-amz-copy-source", copy_source(from));
        request.patience = COPYING;
        // CopyObject does not inherit the source encryption settings or website redirect.
        for name in [
            "x-amz-server-side-encryption",
            "x-amz-server-side-encryption-aws-kms-key-id",
            "x-amz-server-side-encryption-bucket-key-enabled",
            "x-amz-website-redirect-location",
        ] {
            if let Some(value) = head.0.get(name) {
                request = request.header(name, value.as_bytes());
            }
        }
        if let Some(class) = head.storage_class() {
            request = request.header("x-amz-storage-class", class);
        }
        if self.is_public(from).await? {
            request = request.header("x-amz-acl", "public-read");
        }
        loop {
            let has_condition = is_new && self.shared.has_copy_conditions();
            let result = match has_condition {
                true => self.call(&request.clone().header(IF_NEW.0, IF_NEW.1)).await,
                false => self.call(&request).await,
            };
            match result {
                Ok((_, answer)) => return xml::stored(&answer, "CopyObjectResult"),
                Err(refusal) if has_condition => self.explain_copy(to, refusal)?,
                Err(refusal) => return Err(refusal.into()),
            }
        }
    }

    async fn copy_in_parts(
        &mut self,
        from: &Place,
        to: &Place,
        head: &Head,
        is_new: bool,
    ) -> Result<Option<String>> {
        let size = head.size().unwrap_or(0);
        let mut headers = self.attributes(from, Some(head)).await?;
        // Unlike everything else, the server does not copy these along with the parts.
        if let Some(tags) = self.tags(from, head).await? {
            headers.insert("x-amz-tagging", tags);
        }
        let part = COPY_AT_ONCE.max(size.div_ceil(Multipart::MOST_PARTS));
        let upload = Multipart::begin(self, to, headers, part).await?;
        let mut start = 0;
        while start < size {
            let end = (start + part).min(size);
            let mut request = upload
                .next_part()
                .header("x-amz-copy-source", copy_source(from))
                .header("x-amz-copy-source-range", format!("bytes={start}-{}", end - 1));
            request.patience = COPYING;
            if let Some(tag) = head.tag() {
                request = request.header("x-amz-copy-source-if-match", tag);
            }
            let (_, answer) = self.call(&request).await?;
            upload.stored(xml::copied_part(&answer)?, end - start);
            start = end;
        }
        loop {
            let has_condition = is_new && self.shared.has_copy_conditions();
            let condition = has_condition.then(|| (IF_NEW.0, IF_NEW.1.to_owned()));
            match upload.complete(self, condition).await {
                Ok(tag) => return Ok(tag),
                Err(refusal) if has_condition => self.explain_copy(to, refusal)?,
                Err(refusal) => return Err(refusal.into()),
            }
        }
    }

    /// Says what a refusal to make a copy means if it depended on there being nothing at `to`. Succeeds if
    /// the server only does not know such conditions, and it is worth trying again without.
    fn explain_copy(&self, to: &Place, refusal: Refusal) -> Result<()> {
        match (refusal.error.kind, refusal.status) {
            (ErrorKind::RemoteChanged, _) => Err(Error::already_exists(to)),
            (
                ErrorKind::Server | ErrorKind::Unsupported,
                Some(StatusCode::BAD_REQUEST | StatusCode::NOT_IMPLEMENTED),
            ) => {
                tracing::debug!(error = %refusal.error, "copying without a condition");
                self.shared.give_up_copy_conditions();
                Ok(())
            }
            _ => Err(refusal.into()),
        }
    }

    /// The tags of a file, in the form that they are given in when storing it.
    async fn tags(&mut self, place: &Place, head: &Head) -> Result<Option<HeaderValue>> {
        // Not all servers say how many there are, and those that do only if we may see them.
        let has_some = head.text("x-amz-tagging-count").is_some_and(|count| count != "0");
        let tags = match self.call(&Request::new(Method::GET, place).query("tagging", "")).await {
            Ok((_, answer)) => xml::tags(&answer),
            // Better not to move it than to lose them.
            Err(Refusal { error, .. }) if has_some || error.is_transient() => return Err(error),
            Err(Refusal { error, .. }) => {
                tracing::debug!(%error, "cannot tell whether there are tags");
                return Ok(None);
            }
        };
        if tags.is_empty() {
            return Ok(None);
        }
        let encoded = |text: &str| encode(text.as_bytes(), false);
        let tags: Vec<_> = tags
            .iter()
            .map(|(key, value)| format!("{}={}", encoded(key), encoded(value)))
            .collect();
        HeaderValue::try_from(tags.join("&"))
            .map(Some)
            .map_err(|error| Error::new(ErrorKind::InvalidInput, format!("{place}: {error}")))
    }
}

fn copy_source(place: &Place) -> String {
    let bucket = place.bucket.as_deref().unwrap_or_default();
    format!("/{}/{}", encode(bucket.as_bytes(), false), encode(&place.key, true))
}

/// Does something with each of many files, several at a time and each over a connection of its own.
/// Begins nothing new after a failure, but finishes what it has begun, as the server would do so
/// anyway. Returns what became of all that were tried, in the order in which that was known.
pub async fn for_each<'t, T: Sync, R: Send>(
    shared: &std::sync::Arc<Shared>,
    items: &'t [T],
    work: impl for<'a> Fn(&'a mut Client, &'a T) -> BoxFuture<'a, Result<R>> + Sync,
) -> Vec<(&'t T, Result<R>)> {
    let queue: Mutex<VecDeque<&T>> = Mutex::new(items.iter().collect());
    let results = Mutex::new(Vec::with_capacity(items.len()));
    let workers = (0..items.len().min(WORKERS)).map(|_| async {
        let mut client = Client::new(shared.clone());
        loop {
            // Taken in its own statement so that the lock is not held while working.
            let item = queue.lock().unwrap().pop_front();
            let Some(item) = item else { return };
            let result = work(&mut client, item).await;
            if result.is_err() {
                queue.lock().unwrap().clear();
            }
            results.lock().unwrap().push((item, result));
        }
    });
    join_all(workers).await;
    results.into_inner().unwrap()
}
