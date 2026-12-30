//! What can be done over one connection. Many things at once, as every answer says what it is for.

use std::{collections::HashMap, future::Future, pin::pin, sync::Arc, time::Duration};

use async_trait::async_trait;
use smb2::{
    DownloadCheckpoint, ErrorKind as Reason, FileInfo, FileVersion, RenameOptions, Tree,
    WriteCheckpoint,
    client::{Connection, stream::resume_file_download},
    types::SessionId,
};
use starport_text::{fill, localize, text, text_later};
use tokio::sync::Mutex;

use super::{
    Shared,
    client::Client,
    stream::{Reader, UploadCheckpoint, Writer},
    translate,
};
use crate::{
    BulkRemote, Capabilities, Entry, EntryKind, Error, ErrorKind, Metadata, Onto, Remote,
    RemotePath, RemoteReader, RemoteWriter, Result, Space, Staged, error::deadline,
    session::sanitize_entries,
};

const PING: Duration = Duration::from_secs(5);
/// Read and written in one round trip.
const SMALL_FILE_LIMIT: u64 = 256 * 1024;
const BULK_CONCURRENCY: usize = 64;

pub(super) struct Server {
    shared: Arc<Shared>,
    connection: Connection,
    session: SessionId,
    state: Mutex<State>,
}

struct State {
    client: Client,
    shares: HashMap<String, Arc<Tree>>,
}

/// Where something is inside of a share.
struct Place {
    connection: Connection,
    share: Arc<Tree>,
    /// Empty for the share itself.
    path: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        // It may be perfectly fine, and then the server notices that it was closed. Not if it is
        // gone because the network is.
        self.shared.abandon(self.session);
    }
}

impl Server {
    pub fn new(shared: Arc<Shared>, client: Client) -> Self {
        Self {
            shared,
            connection: client.connection().clone(),
            session: client.session_id(),
            state: Mutex::new(State { client, shares: HashMap::new() }),
        }
    }

    /// `None` is the list of shares.
    async fn place(&self, path: &RemotePath) -> Result<Option<Place>> {
        let Some((share, rest)) = split(path)? else { return Ok(None) };
        let mut state = self.state.lock().await;
        let State { client, shares } = &mut *state;
        let tree = match shares.get(share) {
            Some(tree) => tree.clone(),
            None => {
                let tree = client.connect_share(share).await.map_err(|error| {
                    if error.kind() == Reason::NotFound {
                        let host = &self.shared.target.host;
                        return Error::new(
                            ErrorKind::NotFound,
                            text!("{host} does not have a share called {share}"),
                        );
                    }
                    translate(format!("/{share}"), &error)
                })?;
                let tree = Arc::new(tree);
                shares.insert(share.to_owned(), tree.clone());
                tree
            }
        };
        let fail = |error| translate(path, &error);
        // Folders of a distributed file system may be somewhere else entirely. This is free for
        // shares that are not part of one.
        let (tree, path) = match client.resolve_dfs_link(&tree, &rest).await.map_err(fail)? {
            Some(link) => (Arc::new(link.tree), link.path),
            None => (tree, rest),
        };
        let connection = client.connection_for(&tree).map_err(fail)?;
        Ok(Some(Place { connection, share: tree, path }))
    }

    /// Like [`place`](Self::place), for what can only be done to something in a share.
    async fn inside(&self, path: &RemotePath, refusal: &str) -> Result<Place> {
        match self.place(path).await? {
            Some(place) if !place.path.is_empty() => Ok(place),
            _ => Err(not_for_shares(path, refusal)),
        }
    }

    /// Links of a distributed file system look like ordinary folders, but lead to the top of another
    /// share, which nobody meant to empty.
    async fn check_removable(&self, path: &RemotePath) -> Result<()> {
        self.inside(path, NOT_DELETED).await.map(drop)
    }

    async fn answers(&self) -> bool {
        self.ping().await.is_ok()
    }

    async fn ping(&self) -> Result<()> {
        deadline(PING, text_later!("checking the connection"), async {
            let mut state = self.state.lock().await;
            let State { client, shares } = &mut *state;
            let host = &self.shared.target.host;
            let answer = match shares.values().next() {
                Some(share) => client.stat(share, "").await.map(drop),
                None => client.list_shares().await.map(drop),
            };
            match answer.map_err(|error| translate(host, &error)) {
                // Any answer will do.
                Err(error) if !error.is_transient() => Ok(()),
                result => result,
            }
        })
        .await
    }

    async fn list_shares(&self) -> Result<Vec<Entry>> {
        let mut state = self.state.lock().await;
        let shares = state.client.list_shares().await;
        let shares = shares.map_err(|error| {
            let host = &self.shared.target.host;
            let error = translate(host, &error);
            if error.is_transient() {
                return error;
            }
            Error::new(
                error.kind,
                text!("{host} does not say which shares it has ({message}). If you know the name of one, \
                     go to it directly, for example to /files", message = error.message),
            )
        })?;
        let folder = Metadata::new(EntryKind::Directory);
        Ok(shares
            .into_iter()
            .map(|share| Entry { name: share.name.into_bytes(), metadata: folder.clone() })
            .collect())
    }

    async fn list_stream(
        &self,
        dir: &RemotePath,
        on_batch: &mut (dyn FnMut(Vec<Entry>) + Send),
    ) -> Result<()> {
        let Some(Place { connection, share, path }) = self.place(dir).await? else {
            on_batch(self.list_shares().await?);
            return Ok(());
        };
        let fail = |error| translate(dir, &error);
        let mut reader = share.open_directory_reader(connection, &path).await.map_err(fail)?;
        while let Some(batch) = reader.next_batch().await.map_err(fail)? {
            let entries = batch.into_iter().map(|entry| {
                let metadata =
                    metadata(entry.is_link(), entry.is_directory, entry.size, entry.modified);
                Entry { name: entry.name.into_bytes(), metadata }
            });
            on_batch(entries.filter(|e| !matches!(&e.name[..], b"." | b"..")).collect());
        }
        reader.close().await.map_err(fail)
    }

    async fn info(&self, path: &RemotePath) -> Result<Option<(Place, FileInfo)>> {
        let Some(mut place) = self.place(path).await? else { return Ok(None) };
        let info = place.share.stat(&mut place.connection, &place.path).await;
        let info = info.map_err(|error| translate(path, &error))?;
        Ok(Some((place, info)))
    }

    async fn stat(&self, path: &RemotePath) -> Result<Metadata> {
        Ok(match self.info(path).await? {
            Some((_, info)) => {
                metadata(info.is_link(), info.is_directory, info.size, info.modified)
            }
            None => Metadata::new(EntryKind::Directory),
        })
    }

    /// Each share may be on another disk, so there is no answer for the list of them.
    async fn space(&self, folder: &RemotePath) -> Result<Option<Space>> {
        let Some(mut place) = self.place(folder).await? else { return Ok(None) };
        let found = place.share.fs_info(&mut place.connection).await;
        let found = found.map_err(|error| translate(folder, &error))?;
        Ok(Some(Space { total: found.total_bytes, available: found.free_bytes }))
    }

    async fn make_dir(&self, path: &RemotePath) -> Result<()> {
        let mut place = match self.place(path).await {
            Ok(Some(place)) => place,
            Ok(None) => return Err(Error::already_exists(path)),
            // Of the shares, this one is missing.
            Err(error) if error.kind == ErrorKind::NotFound => {
                return Err(match split(path)? {
                    Some((_, rest)) if rest.is_empty() => not_for_shares(path, NOT_CREATED),
                    _ => error,
                });
            }
            Err(error) => return Err(error),
        };
        if place.path.is_empty() {
            return Err(Error::already_exists(path));
        }
        let made = place.share.create_directory(&mut place.connection, &place.path).await;
        made.map_err(|error| translate(path, &error))
    }

    async fn remove_file(&self, path: &RemotePath) -> Result<()> {
        let place = self.inside(path, NOT_DELETED).await?;
        let removed = self.undisturbed(async || {
            let mut connection = place.connection.clone();
            match place.share.delete_file(&mut connection, &place.path).await {
                // Links to folders count as folders, but must not be mistaken for one.
                Err(error) if error.kind() == Reason::IsADirectory => {
                    let info = place.share.stat(&mut connection, &place.path).await?;
                    match info.is_link() {
                        true => place.share.delete_link(&mut connection, &place.path).await,
                        false => Err(error),
                    }
                }
                result => result,
            }
        });
        removed.await.map_err(|error| translate(path, &error))
    }

    async fn remove_dir(&self, path: &RemotePath) -> Result<()> {
        let mut place = self.inside(path, NOT_DELETED).await?;
        let removed = place.share.delete_directory(&mut place.connection, &place.path).await;
        removed.map_err(|error| translate(path, &error))
    }

    async fn rename(&self, from: &RemotePath, to: &RemotePath, replace: bool) -> Result<()> {
        let source = self.inside(from, NOT_RENAMED).await?;
        let target = self.inside(to, NOT_RENAMED).await?;
        if !Arc::ptr_eq(&source.share, &target.share)
            && (source.share.server != target.share.server
                || source.share.share_name != target.share.share_name)
        {
            return Err(Error::new(
                ErrorKind::Unsupported,
                text!("{from} cannot be moved to {to}, as that is in another share"),
            ));
        }
        let options = RenameOptions::new().replace_if_exists(replace);
        let renamed = self.undisturbed(async || {
            let mut connection = source.connection.clone();
            source.share.rename_with(&mut connection, &source.path, &target.path, options).await
        });
        renamed.await.map_err(|error| {
            let what = if error.kind() == Reason::AlreadyExists { to } else { from };
            translate(what, &error)
        })
    }

    async fn read(
        &self,
        path: &RemotePath,
        offset: u64,
        staged: Option<&mut Option<Staged>>,
    ) -> Result<Reader> {
        let fail = |error| translate(path, &error);
        let Place { mut connection, share, path: inner } = self.inside(path, NOT_OPENED).await?;
        let download = if offset == 0 {
            let download = self
                .state
                .lock()
                .await
                .client
                .open_file_download(&share, &inner)
                .await
                .map_err(fail)?;
            if let Some(staged) = staged {
                *staged = download.checkpoint().map(|cp| Arc::new(cp.version) as Staged);
            }
            download
        } else if let Some(staged) = staged {
            // Continuing a download must validate against the version from the original open.
            let Some(version) =
                staged.as_ref().and_then(|s| s.downcast_ref::<FileVersion>()).copied()
            else {
                return Err(Error::new(
                    ErrorKind::RemoteChanged,
                    text!("{path}: cannot verify the file before resuming"),
                ));
            };
            if offset > version.size {
                return Err(Error::new(
                    ErrorKind::RemoteChanged,
                    text!("{path} was changed on the server in the meantime"),
                ));
            }
            let start = DownloadCheckpoint::new(inner, offset, version);
            resume_file_download(share, connection, &start).await.map_err(fail)?
        } else {
            // Fresh positioned read (e.g. `Session::stream`), not a resumed download.
            let found = share.stat_with_identity(&mut connection, &inner).await;
            let (info, identity) = found.map_err(fail)?;
            let version = FileVersion::new(info.size, info.modified, info.changed, identity);
            let start = DownloadCheckpoint::new(inner, offset, version);
            resume_file_download(share, connection, &start).await.map_err(fail)?
        };
        Ok(Reader::new(path.clone(), download, self.connection.estimated_rtt()))
    }

    async fn write(
        &self,
        path: &RemotePath,
        offset: u64,
        staged: Option<&mut Option<Staged>>,
    ) -> Result<Writer> {
        let place = self.inside(path, NOT_REPLACED).await?;
        let Place { connection, share, path: inner } = &place;
        if offset > 0 {
            let state = staged
                .and_then(|staged| staged.as_ref())
                .and_then(|staged| staged.clone().downcast::<UploadCheckpoint>().ok());
            let Some(state) = state else {
                return Err(Error::new(
                    ErrorKind::RemoteChanged,
                    text!("{path}: cannot verify the file before resuming"),
                ));
            };
            let Some(saved) = state.get().filter(|cp| cp.identity.is_some()) else {
                return Err(Error::new(
                    ErrorKind::RemoteChanged,
                    text!("{path}: cannot verify the file before resuming"),
                ));
            };
            if offset != saved.offset {
                return Err(Error::new(
                    ErrorKind::RemoteChanged,
                    text!("{path} was changed on the server in the meantime"),
                ));
            }
            let opened = self.undisturbed(async || {
                share.resume_file_writer(connection.clone(), inner, &saved).await
            });
            let writer = opened.await.map_err(|error| translate(path, &error))?;
            return Ok(Writer::new(
                path.clone(),
                writer,
                offset,
                state,
                connection.estimated_rtt(),
            ));
        }
        let opened = self.undisturbed(async || {
            match share.create_file_writer(connection.clone(), inner).await {
                // Replacing a hidden file takes saying that it is one. Changing it does not.
                Err(error) if error.kind() == Reason::AccessDenied => {
                    let mut stat = connection.clone();
                    let Ok((info, identity)) = share.stat_with_identity(&mut stat, inner).await
                    else {
                        return Err(error);
                    };
                    if info.is_directory {
                        return Err(error);
                    }
                    let start = WriteCheckpoint::new(0, identity);
                    let writer = share.resume_file_writer(connection.clone(), inner, &start).await;
                    writer.map_err(|_| error)
                }
                result => result,
            }
        });
        let writer = opened.await.map_err(|error| translate(path, &error))?;
        let initial = writer.identity().map(|id| WriteCheckpoint::new(0, Some(id)));
        let state = Arc::new(UploadCheckpoint::new(initial));
        if let Some(staged) = staged {
            *staged = Some(state.clone());
        }
        Ok(Writer::new(path.clone(), writer, 0, state, connection.estimated_rtt()))
    }

    async fn read_small(
        &self,
        path: &RemotePath,
        size: Option<u64>,
        limit: u64,
    ) -> Result<Vec<u8>> {
        let mut place = self.inside(path, NOT_OPENED).await?;
        let connection = &mut place.connection;
        let expected = size.unwrap_or(limit).min(limit);
        let too_large = |actual: u64| {
            Error::new(
                ErrorKind::TooLarge,
                text!("{path} is larger than the {limit}-byte bulk read limit ({actual} bytes)"),
            )
        };
        let read =
            match place.share.read_file_compound_sized(connection, &place.path, expected).await {
                // It grew since the listing, but still fits inside the bulk budget and a single
                // READ: retry once with the authoritative size instead of allocating unboundedly.
                Err(smb2::Error::FileTooLargeForSingleRead { size: actual, requested })
                    if actual <= limit && u64::from(requested) >= expected.max(1) =>
                {
                    place.share.read_file_compound_sized(connection, &place.path, actual).await
                }
                Err(smb2::Error::FileTooLargeForSingleRead { size: actual, .. }) => {
                    return Err(too_large(actual));
                }
                result => result,
            };
        read.map_err(|error| match error {
            smb2::Error::FileTooLargeForSingleRead { size: actual, .. } => too_large(actual),
            error => translate(path, &error),
        })
    }

    async fn write_small(&self, path: &RemotePath, data: &[u8], onto: Onto) -> Result<bool> {
        let mut place = self.inside(path, NOT_REPLACED).await?;
        let Place { connection, share, path: inner } = &mut place;
        let checked = |written: u64| {
            if written != data.len() as u64 {
                return Err(Error::new(ErrorKind::Server, text!("{path}: incomplete write")));
            }
            Ok(true)
        };
        if onto != Onto::FreshFolder {
            match share.write_file_compound_exclusive(connection, inner, data).await {
                Err(error) if error.kind() == Reason::AlreadyExists => {
                    if onto == Onto::Nothing {
                        return Ok(false);
                    }
                }
                result => {
                    return result.map_err(|error| translate(path, &error)).and_then(checked);
                }
            }
            let info = share.stat(connection, inner).await;
            let info = info.map_err(|error| translate(path, &error))?;
            if info.is_directory || info.is_link() {
                return Ok(false);
            }
        }
        // In place, as a new file would not have the permissions of the old one.
        match share.write_file_compound(connection, inner, data).await {
            // Hidden files and files that are in use take more effort.
            Err(error)
                if matches!(error.kind(), Reason::AccessDenied | Reason::SharingViolation) =>
            {
                Ok(false)
            }
            result => result.map_err(|error| translate(path, &error)).and_then(checked),
        }
    }

    /// Tries again if it was us who had the file open, over a connection that was lost.
    async fn undisturbed<T, F: Future<Output = smb2::Result<T>>>(
        &self,
        operation: impl Fn() -> F,
    ) -> smb2::Result<T> {
        match operation().await {
            Err(error)
                if error.kind() == Reason::SharingViolation
                    && self.shared.end_abandoned().await =>
            {
                operation().await
            }
            result => result,
        }
    }
}

pub(super) struct SmbRemote(pub Server);

#[async_trait]
impl Remote for SmbRemote {
    fn capabilities(&self) -> Capabilities {
        // Writers keep track of what has arrived.
        Capabilities::default()
    }

    async fn ping(&mut self) -> Result<()> {
        self.0.ping().await
    }

    async fn home(&mut self) -> Result<RemotePath> {
        Ok("/".into())
    }

    async fn list(&mut self, dir: &RemotePath) -> Result<Vec<Entry>> {
        let mut entries = Vec::new();
        self.0.list_stream(dir, &mut |batch| entries.extend(batch)).await?;
        Ok(entries)
    }

    async fn list_stream(
        &mut self,
        dir: &RemotePath,
        on_batch: &mut (dyn FnMut(Vec<Entry>) + Send),
    ) -> Result<()> {
        self.0.list_stream(dir, on_batch).await
    }

    async fn stat(&mut self, path: &RemotePath) -> Result<Metadata> {
        self.0.stat(path).await
    }

    async fn resolve(&mut self, path: &RemotePath) -> Result<RemotePath> {
        // Where links lead is often only meaningful to the server.
        Ok(path.clone())
    }

    async fn space(&mut self, folder: &RemotePath) -> Result<Option<Space>> {
        self.0.space(folder).await
    }

    async fn make_dir(&mut self, path: &RemotePath) -> Result<()> {
        self.0.make_dir(path).await
    }

    async fn remove_file(&mut self, path: &RemotePath) -> Result<()> {
        self.0.remove_file(path).await
    }

    async fn remove_dir(&mut self, path: &RemotePath) -> Result<()> {
        self.0.remove_dir(path).await
    }

    async fn check_removable(&mut self, path: &RemotePath) -> Result<()> {
        self.0.check_removable(path).await
    }

    async fn rename(&mut self, from: &RemotePath, to: &RemotePath, replace: bool) -> Result<()> {
        self.0.rename(from, to, replace).await
    }

    async fn set_mode(&mut self, path: &RemotePath, _: u32) -> Result<()> {
        Err(no_unix_permissions(path))
    }

    async fn set_owner(&mut self, path: &RemotePath, _: (u32, u32)) -> Result<()> {
        Err(no_unix_permissions(path))
    }

    async fn read(&mut self, path: &RemotePath, offset: u64) -> Result<Box<dyn RemoteReader>> {
        Ok(Box::new(self.0.read(path, offset, None).await?))
    }

    async fn read_resumable(
        &mut self,
        path: &RemotePath,
        offset: u64,
        _size: Option<u64>,
        staged: &mut Option<Staged>,
    ) -> Result<Box<dyn RemoteReader>> {
        Ok(Box::new(self.0.read(path, offset, Some(staged)).await?))
    }

    async fn write(&mut self, path: &RemotePath, offset: u64) -> Result<Box<dyn RemoteWriter>> {
        Ok(Box::new(self.0.write(path, offset, None).await?))
    }

    async fn write_resumable(
        &mut self,
        path: &RemotePath,
        offset: u64,
        _size: u64,
        staged: &mut Option<Staged>,
    ) -> Result<Box<dyn RemoteWriter>> {
        Ok(Box::new(self.0.write(path, offset, Some(staged)).await?))
    }
}

/// For folders with many files. Everything goes over one connection, which is replaced when lost.
pub(super) struct Bulk {
    shared: Arc<Shared>,
    server: Mutex<Option<Arc<Server>>>,
    small_file_limit: u64,
}

impl Bulk {
    pub async fn open(shared: Arc<Shared>) -> Result<Self> {
        let server = shared.connect().await?;
        let small_file_limit = server.connection.compound_write_limit().min(SMALL_FILE_LIMIT);
        Ok(Self { shared, server: Mutex::new(Some(Arc::new(server))), small_file_limit })
    }

    async fn run<T>(&self, operation: impl AsyncFnOnce(&Server) -> Result<T>) -> Result<T> {
        let mut suspicions = self.shared.suspicions.subscribe();
        let server = {
            let mut current = self.server.lock().await;
            match &*current {
                Some(server) => server.clone(),
                None => current.insert(Arc::new(self.shared.connect().await?)).clone(),
            }
        };
        let mut operation = pin!(operation(&server));
        let result = loop {
            tokio::select! {
                result = &mut operation => break result,
                Ok(()) = suspicions.changed() => {
                    if !server.answers().await {
                        // Ends everything that waits for it.
                        server.connection.mark_dead();
                    }
                }
            }
        };
        if result.as_ref().is_err_and(Error::is_transient) {
            let mut current = self.server.lock().await;
            if current.as_ref().is_some_and(|current| Arc::ptr_eq(current, &server)) {
                *current = None;
            }
        }
        result
    }
}

#[async_trait]
impl BulkRemote for Bulk {
    fn concurrency(&self) -> usize {
        BULK_CONCURRENCY
    }

    fn small_file_limit(&self) -> u64 {
        self.small_file_limit
    }

    /// Samba does.
    fn hides_links(&self) -> bool {
        true
    }

    async fn list_stream(
        &self,
        dir: &RemotePath,
        on_batch: &mut (dyn FnMut(Vec<Entry>) + Send),
    ) -> Result<()> {
        let mut on_batch = |mut batch: Vec<Entry>| {
            sanitize_entries(&mut batch);
            on_batch(batch);
        };
        self.run(async |server| server.list_stream(dir, &mut on_batch).await).await
    }

    async fn stat(&self, path: &RemotePath) -> Result<Metadata> {
        self.run(async |server| server.stat(path).await).await
    }

    async fn follow(&self, path: &RemotePath) -> Result<Metadata> {
        self.run(async |server| server.stat(path).await).await
    }

    async fn check_removable(&self, path: &RemotePath) -> Result<()> {
        self.run(async |server| server.check_removable(path).await).await
    }

    async fn read_small(&self, path: &RemotePath, size: Option<u64>) -> Result<Vec<u8>> {
        let limit = self.small_file_limit;
        self.run(async |server| server.read_small(path, size, limit).await).await
    }

    async fn make_dir(&self, path: &RemotePath) -> Result<()> {
        self.run(async |server| server.make_dir(path).await).await
    }

    async fn write_small(&self, path: &RemotePath, data: &[u8], onto: Onto) -> Result<bool> {
        self.run(async |server| server.write_small(path, data, onto).await).await
    }

    async fn remove_file(&self, path: &RemotePath) -> Result<()> {
        self.run(async |server| server.remove_file(path).await).await
    }

    async fn remove_dir(&self, path: &RemotePath) -> Result<()> {
        self.run(async |server| server.remove_dir(path).await).await
    }
}

/// The share and what follows, or `None` for the list of shares.
fn split(path: &RemotePath) -> Result<Option<(&str, String)>> {
    let invalid = |reason: String| Error::new(ErrorKind::InvalidInput, format!("{path}: {reason}"));
    let text = std::str::from_utf8(path.as_bytes())
        .map_err(|_| invalid(text!("SMB cannot handle names that are not Unicode")))?;
    let mut parts = text.split('/').filter(|part| !matches!(*part, "" | ".")).peekable();
    if text.split('/').any(|part| part == "..") {
        return Err(invalid(text!("not a complete path")));
    }
    let Some(share) = parts.next() else { return Ok(None) };
    Ok(Some((share, parts.collect::<Vec<_>>().join("/"))))
}

fn metadata(is_link: bool, is_dir: bool, size: u64, modified: smb2::pack::FileTime) -> Metadata {
    let kind = match (is_link, is_dir) {
        (true, _) => EntryKind::Symlink,
        (false, true) => EntryKind::Directory,
        (false, false) => EntryKind::File,
    };
    Metadata {
        size: (kind == EntryKind::File).then_some(size),
        modified: crate::types::plausible(modified.to_system_time()),
        ..Metadata::new(kind)
    }
}

const NOT_CREATED: &str =
    text_later!("{path} cannot be created. Shares are managed in the settings of the server");
const NOT_DELETED: &str =
    text_later!("{path} cannot be deleted. Shares are managed in the settings of the server");
const NOT_RENAMED: &str =
    text_later!("{path} cannot be renamed. Shares are managed in the settings of the server");
const NOT_OPENED: &str = text_later!(
    "{path} cannot be opened as a file. Shares are managed in the settings of the server"
);
const NOT_REPLACED: &str = text_later!(
    "{path} cannot be replaced by a file. Shares are managed in the settings of the server"
);

fn not_for_shares(path: &RemotePath, text: &str) -> Error {
    Error::new(ErrorKind::Unsupported, fill(localize(text), &[("path", path)]))
}

fn no_unix_permissions(path: &RemotePath) -> Error {
    Error::new(ErrorKind::Unsupported, text!("{path}: permissions cannot be changed over SMB"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shares_are_the_folders_at_the_top() {
        let parts = |path: &str| split(&path.into()).unwrap().map(|(a, b)| (a.to_owned(), b));
        assert_eq!(parts("/"), None);
        assert_eq!(parts("."), None);
        assert_eq!(parts("/files"), Some(("files".into(), "".into())));
        assert_eq!(parts("/files//a/./b c"), Some(("files".into(), "a/b c".into())));
        assert!(split(&"/files/../x".into()).is_err());
        assert!(split(&RemotePath::new(b"/files/caf\xe9".to_vec())).is_err());
    }
}
