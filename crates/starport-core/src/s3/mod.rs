//! Amazon S3, and the many other services and servers that speak its protocol.
//!
//! Buckets are the folders at the top. There are no real folders inside of them, only files whose
//! names contain slashes. A folder exists as long as there is something in it, or an empty file that
//! stands for the folder itself.

mod bulk;
mod download;
mod http;
mod objects;
mod sign;
mod upload;
mod xml;

use std::{path::Path, sync::Arc, time::Duration};

use async_trait::async_trait;
use hyper::{HeaderMap, Method, Response, StatusCode, body::Incoming};
use tokio::sync::Mutex;

use crate::{
    BulkRemote, Capabilities, Connector, DirectDownload, Entry, EntryKind, Error, ErrorKind,
    Existing, Expect, Interaction, Metadata, Progress, Purpose, Remote, RemotePath, RemoteReader,
    RemoteWriter, Result, Secret, Session, Staged, Trail,
    http::{Reader, Refusal, revision},
    password,
    route::Route,
};
use http::{Client, Place, Request, Shared};
use objects::{Copied, Head, for_each};
use sign::Credentials;
use starport_text::{fill, localize, text, text_later};
use upload::Multipart;
use xml::{Listing, Object};

const SECRET_TRIES: usize = 3;
/// More than this is not allowed.
const LONGEST_LINK: Duration = Duration::from_secs(7 * 24 * 60 * 60);

#[derive(Debug, Clone)]
pub struct S3Target {
    /// Without any bucket in it, for example `s3.amazonaws.com`.
    pub host: String,
    pub port: Option<u16>,
    /// Without one, only what is open to everyone can be seen.
    pub access_key: Option<String>,
    /// Usually not needed, as servers say so if they expect another one.
    pub region: Option<String>,
    /// Without encryption, files are readable by anyone on the network. The secret key is not, as it
    /// is only used to sign requests.
    pub encrypted: bool,
}

pub(super) struct ConnectorInner {
    pub(super) shared: Arc<Shared>,
    interaction: Arc<dyn Interaction>,
    /// Kept before it is known to be right, so that a failure to connect does not mean asking again.
    secret: Mutex<Option<Secret>>,
    /// The bucket that the user wants to see, if it is known. The key may be for nothing else.
    bucket: std::sync::Mutex<Option<Place>>,
}

pub struct S3Connector {
    inner: Arc<ConnectorInner>,
}

impl S3Connector {
    pub fn new(target: S3Target, interaction: Arc<dyn Interaction>) -> Result<Self> {
        Self::through(Route::default(), target, interaction)
    }

    pub fn through(
        route: Route,
        target: S3Target,
        interaction: Arc<dyn Interaction>,
    ) -> Result<Self> {
        let shared = Arc::new(Shared::new(target, route)?);
        let inner = Arc::new(ConnectorInner {
            shared,
            interaction,
            secret: Mutex::default(),
            bucket: Default::default(),
        });
        Ok(Self { inner })
    }
}

impl ConnectorInner {
    /// Returns a `Client` ready to issue requests. When `eager_login` is false (for data
    /// transfers), credentials are fetched once without a speculative `GET /` probe and verified on
    /// the first real request via [`run_authenticated`](Self::run_authenticated).
    pub(super) async fn prepare_client(&self, eager_login: bool) -> Result<Client> {
        if self.shared.credentials.get().is_some() {
            let mut client = Client::from_pool(self.shared.clone()).await;
            if !self.shared.is_introduced() {
                client.introduce(&*self.interaction).await?;
            }
            return Ok(client);
        }
        let mut secret = self.secret.lock().await;
        if self.shared.credentials.get().is_some() {
            drop(secret);
            let mut client = Client::from_pool(self.shared.clone()).await;
            if !self.shared.is_introduced() {
                client.introduce(&*self.interaction).await?;
            }
            return Ok(client);
        }
        let mut client = Client::from_pool(self.shared.clone()).await;
        if !self.shared.is_introduced() {
            client.introduce(&*self.interaction).await?;
        }
        if self.shared.target.access_key.is_none() {
            let _ = self.shared.credentials.set(None);
            return Ok(client);
        }
        if eager_login {
            self.log_in_from(&mut client, &mut secret, 0).await?;
            let _ = self.shared.credentials.set(client.credentials.clone());
            return Ok(client);
        }
        let access_key = self.shared.target.access_key.clone().expect("checked");
        let value = match &*secret {
            Some(value) => value.clone(),
            None => {
                let (host, port) = (&self.shared.target.host, self.shared.endpoint.port());
                let value =
                    password::ask(&*self.interaction, &access_key, host, port, false).await?;
                *secret = Some(value.clone());
                value
            }
        };
        client.credentials = Some(Credentials { access_key, secret_key: value });
        Ok(client)
    }

    /// Confirms lazily acquired credentials on success or runs the full login/retry flow if the
    /// server rejected them before confirmation. Returns `Ok(Some(value))` when done, `Ok(None)`
    /// when credentials changed and the caller should retry once, or `Err(refusal)`.
    async fn confirm_or_reauth<T>(
        &self,
        client: &mut Client,
        first: Result<T, Refusal>,
    ) -> Result<Option<T>, Refusal> {
        if self.shared.credentials.get().is_some() {
            return first.map(Some);
        }
        match first {
            Ok(value) => {
                let _ = self.shared.credentials.set(client.credentials.clone());
                Ok(Some(value))
            }
            Err(refusal)
                if matches!(
                    refusal.error.kind,
                    ErrorKind::AuthenticationFailed | ErrorKind::PermissionDenied
                ) || (!self.shared.target.encrypted
                    && refusal.status == Some(StatusCode::BAD_REQUEST)
                    && refusal.code.is_empty()) =>
            {
                let before = client.credentials.as_ref().map(|c| c.secret_key.as_bytes().to_vec());
                {
                    let mut secret = self.secret.lock().await;
                    if let Some(confirmed) = self.shared.credentials.get() {
                        client.credentials = confirmed.clone();
                    } else {
                        if refusal.code == "InvalidAccessKeyId" {
                            *secret = None;
                            return Err(Error::new(
                                ErrorKind::AuthenticationFailed,
                                text!(
                                    "{host} does not know the access key {access_key}",
                                    host = self.shared.target.host,
                                    access_key = self
                                        .shared
                                        .target
                                        .access_key
                                        .as_deref()
                                        .unwrap_or_default()
                                ),
                            )
                            .into());
                        }
                        let start_attempt = if refusal.error.kind == ErrorKind::AuthenticationFailed
                        {
                            *secret = None;
                            1
                        } else {
                            0
                        };
                        self.log_in_from(client, &mut secret, start_attempt).await?;
                        let _ = self.shared.credentials.set(client.credentials.clone());
                    }
                }
                let after = client.credentials.as_ref().map(|c| c.secret_key.as_bytes().to_vec());
                if after != before { Ok(None) } else { Err(refusal) }
            }
            Err(refusal) => Err(refusal),
        }
    }

    pub(super) async fn fetch(
        &self,
        client: &mut Client,
        request: &Request,
    ) -> Result<Response<Incoming>, Refusal> {
        let first = client.fetch(request).await;
        match self.confirm_or_reauth(client, first).await? {
            Some(v) => Ok(v),
            None => client.fetch(request).await,
        }
    }

    pub(super) async fn call(
        &self,
        client: &mut Client,
        request: &Request,
    ) -> Result<(HeaderMap, String), Refusal> {
        let first = client.call(request).await;
        match self.confirm_or_reauth(client, first).await? {
            Some(v) => Ok(v),
            None => client.call(request).await,
        }
    }

    pub(super) async fn look_refusal(
        &self,
        client: &mut Client,
        place: &Place,
    ) -> Result<Option<Head>, Refusal> {
        let first = client.look_refusal(place).await;
        match self.confirm_or_reauth(client, first).await? {
            Some(v) => Ok(v),
            None => client.look_refusal(place).await,
        }
    }

    pub(super) async fn page(
        &self,
        client: &mut Client,
        folder: &Place,
        flat: bool,
        limit: Option<u32>,
        next: Option<String>,
    ) -> Result<Listing, Refusal> {
        let first = client.page(folder, flat, limit, next.clone()).await;
        match self.confirm_or_reauth(client, first).await? {
            Some(v) => Ok(v),
            None => client.page(folder, flat, limit, next).await,
        }
    }

    pub(super) async fn list_buckets_stream(
        &self,
        client: &mut Client,
        on_batch: &mut (dyn FnMut(Vec<Entry>) + Send),
    ) -> Result<()> {
        let mut next = None;
        loop {
            let is_anonymous = client.credentials.is_none();
            let first = list_buckets(client, next.clone()).await;
            let (buckets, more) = match self.confirm_or_reauth(client, first).await {
                Ok(Some(v)) => Ok(v),
                Ok(None) => list_buckets(client, next.clone()).await,
                Err(refusal) => Err(refusal),
            }
            .map_err(|refusal| {
                if is_anonymous && refusal.status.is_some() {
                    return Error::new(
                        ErrorKind::PermissionDenied,
                        text!(
                            "seeing the list of buckets takes an access key. Without one, enter \
                         the name of a public bucket to go there directly"
                        ),
                    );
                }
                match refusal.error.kind {
                    ErrorKind::PermissionDenied => refusal.error.context(text!(
                        "this access key may not list the buckets. Enter the name of the \
                         bucket to go there directly"
                    )),
                    _ => refusal.error,
                }
            })?;
            let batch: Vec<Entry> = buckets
                .into_iter()
                .map(|bucket| Entry {
                    name: bucket.name.into(),
                    metadata: Metadata {
                        modified: bucket.created,
                        ..Metadata::new(EntryKind::Directory)
                    },
                })
                .collect();
            if !batch.is_empty() {
                on_batch(batch);
            }
            next = more;
            if next.is_none() {
                return Ok(());
            }
        }
    }

    /// Finds credentials that the server accepts.
    async fn log_in_from(
        &self,
        client: &mut Client,
        secret: &mut Option<Secret>,
        start_attempt: usize,
    ) -> Result<()> {
        let target = &self.shared.target;
        let refused = |message: String| Err(Error::new(ErrorKind::AuthenticationFailed, message));
        let Some(access_key) = &target.access_key else { return Ok(()) };
        let everything = Place { bucket: None, key: vec![] };
        let mut is_unclear = false;
        for attempt in start_attempt..SECRET_TRIES {
            let value = match &*secret {
                Some(value) => value.clone(),
                None => {
                    let (port, retry) = (self.shared.endpoint.port(), attempt > 0);
                    password::ask(&*self.interaction, access_key, &target.host, port, retry).await?
                }
            };
            *secret = Some(value.clone());
            let access_key = access_key.clone();
            client.credentials = Some(Credentials { access_key, secret_key: value });
            let Err(mut refusal) = visit(client, &everything).await else { return Ok(()) };
            is_unclear = false;
            match refusal.error.kind {
                ErrorKind::AuthenticationFailed => {}
                // Having to know the bucket is common, as keys are often made for just one.
                ErrorKind::PermissionDenied => {
                    if is_known(client, &everything, &refusal).await? {
                        return Ok(());
                    }
                    // Some look at what the key is for before they look at the signature, such as
                    // Cloudflare R2. Then only the bucket can tell.
                    let bucket = self.bucket.lock().unwrap().clone();
                    match bucket {
                        None => is_unclear = true,
                        Some(bucket) => {
                            let Err(other) = visit(client, &bucket).await else { return Ok(()) };
                            if other.status.is_none() || other.error.is_transient() {
                                return Err(other.error);
                            }
                            if other.error.kind != ErrorKind::AuthenticationFailed
                                && is_known(client, &bucket, &other).await?
                            {
                                return Ok(());
                            }
                            refusal = other;
                        }
                    }
                }
                // Not everyone has a list of buckets.
                ErrorKind::NotFound | ErrorKind::Unsupported if refusal.status.is_some() => {
                    return Ok(());
                }
                // All that a server can say about a request that it expects to be encrypted.
                ErrorKind::Server
                    if !target.encrypted
                        && refusal.status == Some(StatusCode::BAD_REQUEST)
                        && refusal.code.is_empty() =>
                {
                    return Err(Error::new(
                        ErrorKind::Server,
                        text!(
                            "{host} did not understand the request. It may only support HTTPS",
                            host = target.host
                        ),
                    ));
                }
                _ => return Err(refusal.error),
            }
            *secret = None;
            if refusal.code == "InvalidAccessKeyId" {
                // No secret would help.
                return refused(text!(
                    "{host} does not know the access key {access_key}",
                    host = target.host,
                    access_key = target.access_key.as_deref().unwrap_or_default()
                ));
            }
        }
        let host = &target.host;
        refused(match is_unclear {
            true => text!(
                "{host} did not accept the secret key for {access_key}. If the key is only for \
                     certain buckets, enter the name of one of them"
            ),
            false => text!("{host} did not accept the secret key for {access_key}"),
        })
    }
}

/// Whether the server knows who we are, although it refused what we asked for. Some give the same
/// reason for that as for a wrong secret key. So see what they say to one that is certainly wrong.
async fn is_known(client: &mut Client, place: &Place, refusal: &Refusal) -> Result<bool> {
    let mut stranger = Client::new(client.shared.clone());
    stranger.credentials = client.credentials.clone().map(|mut credentials| {
        credentials.secret_key = Secret::new("not the secret key".into());
        credentials
    });
    match visit(&mut stranger, place).await {
        Err(other) if other.status.is_none() => Err(other.error),
        Err(other) => Ok((&other.code, other.status) != (&refusal.code, refusal.status)),
        Ok(_) => Ok(true),
    }
}

/// Asks for a bucket, or the list of them, just to see whether we may.
async fn visit(client: &mut Client, place: &Place) -> Result<(), Refusal> {
    match place.bucket {
        Some(_) => client.knock(place).await,
        None => list_buckets(client, None).await.map(drop),
    }
}

type Buckets = (Vec<xml::Bucket>, Option<String>);

async fn list_buckets(client: &mut Client, next: Option<String>) -> Result<Buckets, Refusal> {
    let mut request = Request::new(Method::GET, &Place { bucket: None, key: vec![] });
    if let Some(next) = next {
        request = request.query("continuation-token", next);
    }
    let (_, answer) = client.call(&request).await?;
    Ok(xml::buckets(&answer).map_err(|error| error.context(&client.shared.target.host))?)
}

#[async_trait]
impl Connector for S3Connector {
    fn supports_links(&self) -> bool {
        true
    }

    async fn open(&self, purpose: Purpose) -> Result<Box<dyn Remote>> {
        let eager = purpose == Purpose::Browsing;
        let client = self.inner.prepare_client(eager).await?;
        Ok(Box::new(S3Remote::new(client, self.inner.clone())))
    }

    async fn open_bulk(&self) -> Result<Option<Arc<dyn BulkRemote>>> {
        let bulk = bulk::S3Bulk::open(self.inner.clone()).await?;
        Ok(Some(Arc::new(bulk)))
    }

    async fn download_direct(
        &self,
        session: &Session,
        remote: &RemotePath,
        selected: Option<EntryKind>,
        local: &Path,
        existing: Existing,
        sync_to_disk: bool,
        trail: Option<&Trail>,
        progress: &(dyn Fn(Progress) + Send + Sync),
    ) -> Result<DirectDownload> {
        download::download_direct(
            &self.inner,
            session,
            remote,
            selected,
            local,
            existing,
            sync_to_disk,
            trail,
            progress,
        )
        .await
    }

    async fn upload_direct(
        &self,
        session: &Session,
        local: &Path,
        remote: &RemotePath,
        expect: Expect,
        trail: Option<&Trail>,
        progress: &(dyn Fn(Progress) + Send + Sync),
    ) -> Result<bool> {
        upload::upload_direct(&self.inner, session, local, remote, expect, trail, progress).await
    }

    async fn discard_pieces(&self, target: &RemotePath, id: &str) -> Result<()> {
        let mut client = self.inner.prepare_client(false).await?;
        let request = Request::new(Method::DELETE, &Place::new(target)).query("uploadId", id);
        client.call(&request).await?;
        client.return_to_pool();
        Ok(())
    }

    fn head_for(&self, folder: &RemotePath) {
        let place = Place::new(folder).with_key("");
        if place.bucket.is_some() {
            *self.inner.bucket.lock().unwrap() = Some(place);
        }
    }

    fn suspect(&self) {
        self.inner.shared.endpoint.route.suspect();
        self.inner.shared.clear_idle();
    }

    async fn disconnect(&self) {
        self.inner.shared.clear_idle();
        self.inner.shared.endpoint.route.release().await;
    }
}

struct S3Remote {
    /// Shared only with the writer, which needs it for as long as it is there.
    client: Arc<Mutex<Client>>,
    inner: Arc<ConnectorInner>,
    /// The last file that was looked at, or the absence of one. Whoever goes on to read or replace
    /// it means just this version.
    seen: Option<(Place, Option<Head>)>,
}

impl S3Remote {
    fn new(client: Client, inner: Arc<ConnectorInner>) -> Self {
        Self { client: Arc::new(Mutex::new(client)), inner, seen: None }
    }

    fn take_seen(&mut self, place: &Place) -> Option<Option<Head>> {
        self.seen.take().filter(|(seen, _)| seen == place).map(|(_, head)| head)
    }

    /// Copies, then deletes the original. If anything cannot be copied, all of the original is still
    /// there. Others may be at work here too, so whatever they have saved in the meantime stays.
    async fn rename_selected(
        &mut self,
        from: &RemotePath,
        selected: Option<EntryKind>,
        to: &RemotePath,
        replace: bool,
    ) -> Result<()> {
        let (source, target) = (Place::new(from), Place::new(to));
        if source.key.is_empty() || target.key.is_empty() {
            return Err(not_for_buckets(
                if source.key.is_empty() { from } else { to },
                RENAME_BUCKET,
            ));
        }
        let original = match selected {
            Some(kind) => self.stat_entry(from, kind).await?,
            None => self.stat(from).await?,
        };
        let is_folder = original.kind == EntryKind::Directory;
        if !replace || is_folder {
            match self.stat(to).await {
                Ok(_) => return Err(Error::already_exists(to)),
                Err(error) if error.kind == ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        // The copy would be the original, and deleting that would leave nothing.
        if !is_folder && source == target {
            return Ok(());
        }
        let mut client = self.client.lock().await;
        if !is_folder {
            let copy = client.copy(&source, &target, !replace).await?;
            let Err(error) = client.delete_original(&copy).await else { return Ok(()) };
            // Only then is it certain that the original is still there.
            if error.kind == ErrorKind::RemoteChanged
                && !replace
                && undo(&mut client, &[copy], &[]).await.is_ok()
            {
                return Err(error);
            }
            return Err(error.context(text!("copied, but couldn't delete the original")));
        }

        let (source, target) = (source.as_folder(), target.as_folder());
        if target.bucket == source.bucket && target.key.starts_with(&source.key) {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                text!("{from} cannot be moved into itself"),
            ));
        }
        let mut objects = Vec::new();
        client.contents(&source, true, |listing| objects.extend(listing.files)).await?;
        let shared = client.shared.clone();
        let moved = |object: &Object| {
            let rest = object.key.strip_prefix(&source.key[..]).unwrap_or(&object.key);
            target.with_key([&target.key, rest].concat())
        };
        let tried = for_each(&shared, &objects, |client, object| {
            let (from, to) = (source.with_key(&*object.key), moved(object));
            Box::pin(async move { client.copy(&from, &to, true).await })
        });
        let (mut copies, mut unclear, mut failure) = (vec![], vec![], None);
        for (object, result) in tried.await {
            match result {
                Ok(copy) => copies.push(copy),
                Err(error) => {
                    if error.is_transient() {
                        unclear.push(moved(object));
                    }
                    failure.get_or_insert(error);
                }
            }
        }
        if let Some(error) = failure {
            return Err(match undo(&mut client, &copies, &unclear).await {
                Ok(()) => error,
                Err(_) => error.context(text!("some of {from} has been copied to {to}")),
            });
        }
        let deleted = for_each(&shared, &copies, |client, copy| {
            Box::pin(async move {
                match client.delete_original(copy).await {
                    // No reason to keep the others.
                    Err(error) if error.kind == ErrorKind::RemoteChanged => Ok(Some(error)),
                    result => result.map(|()| None),
                }
            })
        });
        let failure = deleted.await.into_iter().find_map(|(_, result)| result.unwrap_or_else(Some));
        match failure {
            None => Ok(()),
            Some(error) => Err(error
                .context(text!("everything is in {to} now, but some of it is still in {from}"))),
        }
    }
}

pub(super) fn listing_entries(folder: &Place, listing: &Listing) -> Vec<Entry> {
    let prefix = folder.key.as_slice();
    let mut batch = Vec::with_capacity(listing.folders.len() + listing.files.len());
    let folders = listing.folders.iter().filter_map(|key| {
        let name = key.strip_prefix(prefix)?;
        let name = name.strip_suffix(b"/").unwrap_or(name).to_vec();
        Some(Entry { name, metadata: Metadata::new(EntryKind::Directory) })
    });
    batch.extend(folders);
    let files = listing.files.iter().filter_map(|file| {
        // Nothing is left of the one that stands for the folder.
        let name = file.key.strip_prefix(prefix).filter(|name| !name.is_empty())?;
        let metadata = Metadata {
            size: file.size,
            modified: file.modified,
            revision: file.etag.as_deref().map(revision),
            ..Metadata::new(EntryKind::File)
        };
        Some(Entry { name: name.to_vec(), metadata })
    });
    batch.extend(files);
    batch
}

const CREATE_BUCKET: &str =
    text_later!("{path}: buckets can only be created where you manage your storage");
const DELETE_BUCKET: &str =
    text_later!("{path}: buckets can only be deleted where you manage your storage");
const RENAME_BUCKET: &str =
    text_later!("{path}: buckets can only be renamed where you manage your storage");

fn not_for_buckets(path: &RemotePath, text: &str) -> Error {
    let message = fill(localize(text), &[("path", path)]);
    Error::new(ErrorKind::Unsupported, message)
}

/// Deletes copies again, but nothing that somebody else has put in their place. Fails if there may be
/// some left. That includes those that are `unclear`, because the connection was lost before the
/// server could say whether it made them: they cannot be told from the work of others.
async fn undo(client: &mut Client, copies: &[Copied], unclear: &[Place]) -> Result<()> {
    let deleted = for_each(&client.shared, copies, |client, copy| {
        Box::pin(async move {
            match client.delete_copy(copy).await {
                // Not ours any more.
                Err(error) if error.kind == ErrorKind::RemoteChanged => Ok(None),
                // One that has to stay is no reason to leave the others.
                Err(error) if !error.is_transient() => Ok(Some(error)),
                result => result.map(|()| None),
            }
        })
    });
    if let Some(error) =
        deleted.await.into_iter().find_map(|(_, result)| result.unwrap_or_else(Some))
    {
        return Err(error);
    }
    for place in unclear {
        if client.look(place).await?.is_some() {
            return Err(Error::lost(text!("{place}: the server didn't confirm the copy")));
        }
    }
    Ok(())
}

#[async_trait]
impl Remote for S3Remote {
    fn capabilities(&self) -> Capabilities {
        Capabilities { is_object_storage: true, stores_whole_files: true, ..Default::default() }
    }

    async fn ping(&mut self) -> Result<()> {
        self.client.lock().await.ping().await
    }

    /// The list of buckets.
    async fn home(&mut self) -> Result<RemotePath> {
        Ok("/".into())
    }

    /// Folders that do not exist are empty, as they only come about by what is put in them. Deleting
    /// the last file in one would otherwise be followed by an error.
    async fn list(&mut self, dir: &RemotePath) -> Result<Vec<Entry>> {
        let mut entries = Vec::new();
        self.list_stream(dir, &mut |batch| entries.extend(batch)).await?;
        Ok(entries)
    }

    async fn list_stream(
        &mut self,
        dir: &RemotePath,
        on_batch: &mut (dyn FnMut(Vec<Entry>) + Send),
    ) -> Result<()> {
        let mut client = self.client.lock().await;
        let place = Place::new(dir);
        if place.bucket.is_none() {
            return self.inner.list_buckets_stream(&mut client, on_batch).await;
        }
        let folder = place.as_folder();
        client
            .contents(&folder, false, |listing| {
                let batch = listing_entries(&folder, &listing);
                if !batch.is_empty() {
                    on_batch(batch);
                }
            })
            .await
    }

    async fn stat(&mut self, path: &RemotePath) -> Result<Metadata> {
        let place = Place::new(path);
        self.seen = None;
        let mut client = self.client.lock().await;
        if place.key.is_empty() {
            if place.bucket.is_some() {
                // Unlike asking for the bucket itself, this is answered with a reason if it fails.
                client.sample(&place).await?;
            }
            return Ok(Metadata::new(EntryKind::Directory));
        }
        let found = self.inner.look_refusal(&mut client, &place).await.map_err(Error::from);
        if let Ok(head) = &found {
            self.seen = Some((place.clone(), head.clone()));
        }
        let error = match found {
            Ok(Some(head)) => return Ok(head.metadata()),
            Ok(None) => Error::not_found(path),
            // Said of everything that one may not read, whether it exists or not.
            Err(error) if error.kind == ErrorKind::PermissionDenied => error,
            Err(error) => return Err(error),
        };
        match client.sample(&place.as_folder()).await {
            Ok(keys) if !keys.is_empty() => Ok(Metadata::new(EntryKind::Directory)),
            Err(other) if other.is_transient() => Err(other),
            _ => Err(error),
        }
    }

    async fn stat_entry(&mut self, path: &RemotePath, kind: EntryKind) -> Result<Metadata> {
        let place = Place::new(path);
        if place.key.is_empty() {
            return self.stat(path).await;
        }
        self.seen = None;
        let mut client = self.client.lock().await;
        if kind == EntryKind::Directory {
            return match client.sample(&place.as_folder()).await?.is_empty() {
                true => Err(Error::not_found(path)),
                false => Ok(Metadata::new(EntryKind::Directory)),
            };
        }
        let head = self.inner.look_refusal(&mut client, &place).await?;
        self.seen = Some((place, head.clone()));
        head.map(|head| head.metadata()).ok_or_else(|| Error::not_found(path))
    }

    async fn link(&mut self, path: &RemotePath, lifetime: Duration) -> Result<String> {
        if lifetime.is_zero() || lifetime > LONGEST_LINK {
            return Err(Error::new(ErrorKind::InvalidInput, text!("links work for up to 7 days")));
        }
        let place = Place::new(path);
        if place.key.is_empty() {
            return Err(Error::new(
                ErrorKind::Unsupported,
                text!("{path}: only files can have links"),
            ));
        }
        let mut client = self.client.lock().await;
        // Nobody would notice until the link is used if we may not read the file. This also finds out
        // where the bucket is, and what time it is there.
        if client.look(&place).await?.is_none() {
            return Err(Error::not_found(path));
        }
        Ok(client.shared.link(&place, client.credentials.as_ref(), lifetime))
    }

    async fn resolve(&mut self, path: &RemotePath) -> Result<RemotePath> {
        Ok(path.clone())
    }

    async fn make_dir(&mut self, path: &RemotePath) -> Result<()> {
        let place = Place::new(path);
        let found = self.stat(path).await;
        match found {
            Ok(_) => return Err(Error::already_exists(path)),
            Err(error) if error.is_transient() => return Err(error),
            Err(_) if place.key.is_empty() => return Err(not_for_buckets(path, CREATE_BUCKET)),
            Err(error) if error.kind == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let request = Request::new(Method::PUT, &place.as_folder())
            .header("content-type", "application/x-directory");
        self.client.lock().await.call(&request).await?;
        Ok(())
    }

    async fn remove_file(&mut self, path: &RemotePath) -> Result<()> {
        let place = Place::new(path);
        if place.key.is_empty() {
            return Err(not_for_buckets(path, DELETE_BUCKET));
        }
        self.client.lock().await.delete(&place).await
    }

    async fn remove_dir(&mut self, path: &RemotePath) -> Result<()> {
        self.check_removable(path).await?;
        let folder = Place::new(path).as_folder();
        let mut client = self.client.lock().await;
        let keys = client.sample(&folder).await?;
        if keys.iter().any(|key| *key != folder.key) {
            return Err(Error::not_empty(path));
        }
        // Usually it is gone together with what was in it.
        if keys.is_empty() { Ok(()) } else { client.delete(&folder).await }
    }

    async fn check_removable(&mut self, path: &RemotePath) -> Result<()> {
        match Place::new(path).key.is_empty() {
            true => Err(not_for_buckets(path, DELETE_BUCKET)),
            false => Ok(()),
        }
    }

    async fn rename(&mut self, from: &RemotePath, to: &RemotePath, replace: bool) -> Result<()> {
        self.rename_selected(from, None, to, replace).await
    }

    async fn rename_entry(
        &mut self,
        from: &RemotePath,
        kind: EntryKind,
        to: &RemotePath,
        replace: bool,
    ) -> Result<()> {
        self.rename_selected(from, Some(kind), to, replace).await
    }

    async fn set_mode(&mut self, path: &RemotePath, _: u32) -> Result<()> {
        Err(Error::new(ErrorKind::Unsupported, text!("{path}: S3 has no such permissions")))
    }

    async fn set_owner(&mut self, path: &RemotePath, _: (u32, u32)) -> Result<()> {
        Err(Error::new(ErrorKind::Unsupported, text!("{path}: S3 cannot change owners")))
    }

    async fn read(&mut self, path: &RemotePath, offset: u64) -> Result<Box<dyn RemoteReader>> {
        self.read_sized(path, offset, None).await
    }

    async fn read_sized(
        &mut self,
        path: &RemotePath,
        offset: u64,
        size: Option<u64>,
    ) -> Result<Box<dyn RemoteReader>> {
        let place = Place::new(path);
        let seen = self.take_seen(&place).flatten();
        // Servers refuse to send nothing.
        if offset > 0 && size == Some(offset) {
            return Ok(Box::new(Reader::new(path, None, 0)));
        }
        let mut request = Request::new(Method::GET, &place);
        if offset > 0 {
            request = request.header("range", format!("bytes={offset}-"));
        }
        if let Some(tag) = seen.as_ref().and_then(Head::tag) {
            request = request.header("if-match", tag);
        }
        let response = {
            let mut client = self.client.lock().await;
            match self.inner.fetch(&mut client, &request).await {
                Ok(response) => response,
                Err(refusal) if refusal.status == Some(StatusCode::PRECONDITION_FAILED) => {
                    // Between looking at it and opening it. Looking again helps.
                    return Err(Error::lost(text!("{path} was changed just now")));
                }
                Err(refusal) => return Err(refusal.into()),
            }
        };
        if offset > 0 && response.status() != StatusCode::PARTIAL_CONTENT {
            return Err(Error::new(
                ErrorKind::Unsupported,
                text!("{path}: the server cannot continue an interrupted download"),
            ));
        }
        Ok(Box::new(Reader::new(path, Some(response.into_body()), 0)))
    }

    async fn write(&mut self, path: &RemotePath, _: u64) -> Result<Box<dyn RemoteWriter>> {
        Err(Error::new(ErrorKind::Unsupported, text!("{path}: S3 can only store whole files")))
    }

    async fn store(
        &mut self,
        path: &RemotePath,
        size: u64,
        expect: Expect,
        staged: &mut Option<Staged>,
    ) -> Result<Box<dyn RemoteWriter>> {
        let place = Place::new(path);
        if place.key.is_empty() {
            return Err(Error::new(
                ErrorKind::Unsupported,
                text!("{path}: files can only be stored inside of a bucket"),
            ));
        }
        let original = match self.take_seen(&place) {
            Some(seen) => seen,
            None => {
                let mut client = self.client.lock().await;
                self.inner.look_refusal(&mut client, &place).await?
            }
        };
        // Opening the writer can itself be interrupted. Keep the confirmed parts in the
        // transfer's hands until opening it returns.
        let mut multipart = staged.clone().and_then(|staged| staged.downcast::<Multipart>().ok());
        let client = self.client.clone();
        let writer = upload::open(client, path, size, expect, original, &mut multipart).await;
        *staged = multipart.map(|multipart| multipart as Staged);
        Ok(Box::new(writer?))
    }
}
