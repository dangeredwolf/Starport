use std::{
    any::Any,
    io,
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicU64},
    time::Duration,
};

use async_trait::async_trait;
use futures_util::future::BoxFuture;
use starport_text::text;
use tokio::io::{AsyncRead, AsyncWrite};

use crate::{
    Entry, EntryKind, Error, ErrorKind, Existing, Expect, HashAlgorithm, Metadata, Progress,
    RemotePath, Result, Session, Space, Trail,
};

/// What differs between protocols and matters to callers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Capabilities {
    /// Bytes at the end of an interrupted upload that may not have arrived in order. Resuming
    /// rewrites them.
    pub unconfirmed_tail: u64,
    /// Files are uploaded in one step, by [`Remote::store`] instead of [`Remote::write`]. Renaming
    /// may mean that the server copies everything, which takes as long as it takes.
    pub stores_whole_files: bool,
    /// The server has no file system, just files with long names. There can be a file and a folder
    /// of the same name. What it stores is always complete.
    pub is_object_storage: bool,
}

/// What has arrived so far of a file that is being stored whole. It belongs to the upload and not
/// to a connection, so that the next one can continue. Dropping it makes the server forget the
/// file, unless it was completed.
pub type Staged = Arc<dyn Any + Send + Sync>;

/// One connection's worth of a server's file system. Used by one task at a time.
#[async_trait]
pub trait Remote: Send {
    fn capabilities(&self) -> Capabilities;

    /// Cheap check that the server still answers.
    async fn ping(&mut self) -> Result<()>;

    /// Waits for any lazy protocol initialization to finish, surfacing protocol errors up front.
    async fn ready(&mut self) -> Result<()> {
        Ok(())
    }

    /// Returns a healthy idle channel to the connector for reuse by a bulk pool instead of
    /// closing it. Protocols without channel reuse simply drop `self`.
    fn recycle(self: Box<Self>) {}

    /// Clears any short-lived per-lease lookup cache before returning this connection to the pool.
    fn reset_cached(&mut self) {}

    /// Called before an edit when other transfers are active. Multiplexed protocols can
    /// move this lease off the busy transport while keeping it usable if that fails.
    async fn prioritize_edit(&mut self) {}

    /// Where relative paths start.
    async fn home(&mut self) -> Result<RemotePath>;

    async fn list(&mut self, dir: &RemotePath) -> Result<Vec<Entry>>;

    /// Lists `dir`, delivering entries in batches as the server sends them so transfers can begin
    /// before large folders finish listing.
    async fn list_stream(
        &mut self,
        dir: &RemotePath,
        on_batch: &mut (dyn FnMut(Vec<Entry>) + Send),
    ) -> Result<()> {
        let entries = self.list(dir).await?;
        if !entries.is_empty() {
            on_batch(entries);
        }
        Ok(())
    }

    /// Describes the path itself. A symlink is reported as a symlink.
    async fn stat(&mut self, path: &RemotePath) -> Result<Metadata>;

    /// Describes what `path` leads to, following symlinks where the protocol allows it.
    async fn follow(&mut self, path: &RemotePath) -> Result<Metadata> {
        let metadata = self.stat(path).await?;
        if metadata.kind != EntryKind::Symlink {
            return Ok(metadata);
        }
        let real = self.resolve(path).await?;
        if real == *path {
            return Ok(metadata);
        }
        self.stat(&real).await
    }

    /// Like [`stat`](Self::stat), for an entry selected from a listing. With
    /// [`Capabilities::is_object_storage`], `kind` distinguishes a file from a folder of the same
    /// name. Others only have one of them, and may say that it is something else by now.
    async fn stat_entry(&mut self, path: &RemotePath, _kind: EntryKind) -> Result<Metadata> {
        self.stat(path).await
    }

    /// Like [`follow`](Self::follow) / [`stat_entry`](Self::stat_entry), when preparing a download.
    /// Protocols that support pipelining may speculatively pre-open `path` as a directory in the
    /// same round trip when `preopen_dir` is set.
    async fn follow_for_download(
        &mut self,
        path: &RemotePath,
        selected: Option<EntryKind>,
        _preopen_dir: bool,
    ) -> Result<Metadata> {
        match selected {
            Some(kind) => self.stat_entry(path, kind).await,
            None => self.follow(path).await,
        }
    }

    /// Follows symlinks where the protocol allows it, otherwise returns the path unchanged.
    async fn resolve(&mut self, path: &RemotePath) -> Result<RemotePath>;

    /// How much fits where `folder` is. `None` if the server does not say.
    async fn space(&mut self, _folder: &RemotePath) -> Result<Option<Space>> {
        Ok(None)
    }

    /// An address where anyone can download a file until `lifetime` is over.
    async fn link(&mut self, path: &RemotePath, _lifetime: Duration) -> Result<String> {
        Err(Error::new(
            ErrorKind::Unsupported,
            text!("{path}: this server does not have links to files"),
        ))
    }

    async fn make_dir(&mut self, path: &RemotePath) -> Result<()>;

    /// Creates a symbolic link at `path` without replacing anything. The target is stored verbatim.
    async fn symlink(&mut self, path: &RemotePath, _target: &[u8]) -> Result<()> {
        Err(Error::new(ErrorKind::Unsupported, text!("{path}: cannot create symbolic links")))
    }

    async fn remove_file(&mut self, path: &RemotePath) -> Result<()>;
    async fn remove_dir(&mut self, path: &RemotePath) -> Result<()>;

    /// Fails for what cannot be deleted. Asked before deleting everything that is in it.
    async fn check_removable(&mut self, _path: &RemotePath) -> Result<()> {
        Ok(())
    }

    /// Fails with `AlreadyExists` if `to` exists, unless `replace` is set.
    async fn rename(&mut self, from: &RemotePath, to: &RemotePath, replace: bool) -> Result<()>;

    /// Like [`rename`](Self::rename), for an entry selected from a listing. See
    /// [`stat_entry`](Self::stat_entry) for `kind`.
    async fn rename_entry(
        &mut self,
        from: &RemotePath,
        _kind: EntryKind,
        to: &RemotePath,
        replace: bool,
    ) -> Result<()> {
        self.rename(from, to, replace).await
    }

    /// Renames a file, replacing `to` if that exists. Returns `false` without having changed anything if
    /// that takes more than one step here, see [`replace_with_backup`].
    async fn replace_at_once(&mut self, from: &RemotePath, to: &RemotePath) -> Result<bool> {
        self.rename(from, to, true).await.map(|()| true)
    }

    async fn set_mode(&mut self, path: &RemotePath, mode: u32) -> Result<()>;
    async fn set_owner(&mut self, path: &RemotePath, owner: (u32, u32)) -> Result<()>;

    /// Fails if the server says that `path` and `other` belong to different users or groups. Asked where
    /// [`Metadata::owner`] is unknown, as some servers have names for them that are not numbers.
    async fn check_same_owner(&mut self, _path: &RemotePath, _other: &RemotePath) -> Result<()> {
        Ok(())
    }

    async fn read(&mut self, path: &RemotePath, offset: u64) -> Result<Box<dyn RemoteReader>>;

    /// Like [`read`](Self::read), when the caller knows the total file size in advance.
    async fn read_sized(
        &mut self,
        path: &RemotePath,
        offset: u64,
        _size: Option<u64>,
    ) -> Result<Box<dyn RemoteReader>> {
        self.read(path, offset).await
    }

    /// Like [`read_sized`](Self::read_sized), carrying protocol-specific version state across
    /// retries of the same download so resuming can prove the remote file has not changed.
    async fn read_resumable(
        &mut self,
        path: &RemotePath,
        offset: u64,
        size: Option<u64>,
        _staged: &mut Option<Staged>,
    ) -> Result<Box<dyn RemoteReader>> {
        self.read_sized(path, offset, size).await
    }

    /// Offset 0 creates or empties the file. Any other offset overwrites from there.
    async fn write(&mut self, path: &RemotePath, offset: u64) -> Result<Box<dyn RemoteWriter>>;

    /// Like [`write`](Self::write), when the caller knows the total file size in advance.
    async fn write_sized(
        &mut self,
        path: &RemotePath,
        offset: u64,
        _size: u64,
    ) -> Result<Box<dyn RemoteWriter>> {
        self.write(path, offset).await
    }

    /// Like [`write_sized`](Self::write_sized), carrying protocol-specific checkpoint state across
    /// retries of the same upload so resuming can verify the destination before appending.
    async fn write_resumable(
        &mut self,
        path: &RemotePath,
        offset: u64,
        size: u64,
        _staged: &mut Option<Staged>,
    ) -> Result<Box<dyn RemoteWriter>> {
        self.write_sized(path, offset, size).await
    }

    /// Stores a file of exactly `size` bytes, on servers with [`Capabilities::stores_whole_files`].
    /// Nothing changes until the writer finishes, and then only if what is there is as `expect`
    /// says.
    ///
    /// Continues what an earlier call left in `staged`. The writer's
    /// [`confirmed_counter`](RemoteWriter::confirmed_counter) says from where.
    async fn store(
        &mut self,
        path: &RemotePath,
        _size: u64,
        _expect: Expect,
        _staged: &mut Option<Staged>,
    ) -> Result<Box<dyn RemoteWriter>> {
        Err(Error::new(ErrorKind::Unsupported, text!("{path}: cannot be stored in one step")))
    }

    /// Fast path for creating a brand-new small file (`Expect::Absent`) without temporary files or
    /// extra `stat`/`rename` round trips. Returns `Ok(None)` to fall back to the full upload path
    /// when unsupported or when something already exists at `path`.
    async fn write_new_small(
        &mut self,
        _path: &RemotePath,
        _data: &[u8],
        _direct_sent: &AtomicU64,
    ) -> Result<Option<Metadata>> {
        Ok(None)
    }
}

/// `finish` must be called. It is the only way to learn whether the server got to the end.
#[async_trait]
pub trait RemoteReader: AsyncRead + Send + Unpin {
    async fn finish(self: Box<Self>) -> Result<()>;
    /// Instead of `finish`, before getting to the end. Returns whether the connection can still be
    /// used, which takes a protocol in which the server does not just go on sending.
    async fn abandon(self: Box<Self>) -> bool {
        false
    }
    /// Translates an error from reading.
    fn explain(&self, error: io::Error) -> Error;
}

/// `finish` must be called. Until it succeeds nothing is known to be stored.
#[async_trait]
pub trait RemoteWriter: AsyncWrite + Send + Unpin {
    async fn finish(self: Box<Self>) -> Result<()>;
    /// Translates an error from writing.
    fn explain(&self, error: io::Error) -> Error;
    /// Shared watermark of the highest contiguous byte offset from the start of the file that the
    /// server has acknowledged, updated during both writes and [`finish`](Self::finish).
    fn confirmed_counter(&self) -> Option<Arc<AtomicU64>> {
        None
    }
    /// Bytes actually sent to the target path during a direct write, cleared when the server
    /// explicitly refuses the request.
    fn direct_sent_counter(&self) -> Option<Arc<AtomicU64>> {
        None
    }
}

/// What a connection will be used for. File data fills a connection's buffers, and anything else
/// sent over it waits in line, so the two are kept apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    Browsing,
    Transfers,
    /// Files that are open in an editor. Saving one must not wait for hours of transfers.
    Edits,
    /// What other apps read and write as if it were on this computer.
    Drive,
}

/// What [`BulkRemote::write_small`] may find in the place of the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Onto {
    /// The folder was newly created by this transfer, or the file is what is left of an earlier try.
    /// Whatever may be there is overwritten in place.
    FreshFolder,
    /// Perhaps an older file, which is replaced.
    Anything,
    /// Only create, never replace.
    Nothing,
}

/// Opaque token identifying the FIFO channel on which a fresh folder's `mkdir` was queued, so
/// child `mkdir` / `open` requests can pipeline strictly behind it in the same round trip.
pub type DirPin = Arc<dyn Any + Send + Sync>;

/// A `mkdir` queued onto a specific FIFO channel, with its pin for child operations and a future
/// resolving once the server answers.
pub struct PendingDir {
    pub pin: DirPin,
    pub done: BoxFuture<'static, Result<()>>,
}

/// A multiplexed worker pool for bulk folder operations (downloading, uploading, or deleting many
/// files at once). Unlike [`Remote`], all methods take `&self` and run many operations
/// concurrently over shared channels.
#[async_trait]
pub trait BulkRemote: Send + Sync {
    /// Target number of concurrent small-file operations.
    fn concurrency(&self) -> usize;

    /// Files up to this size (in bytes) use [`read_small`](Self::read_small) /
    /// [`write_small`](Self::write_small) instead of per-file streaming leases.
    fn small_file_limit(&self) -> u64;

    /// True when the server allowed so few channels (e.g. `MaxSessions 1`) that opening a
    /// separate `Session` lease while this bulk pool is alive would be refused. Callers should
    /// run fallback/large-file transfers after dropping this pool.
    async fn is_crowded(&self) -> bool {
        false
    }

    /// Whether [`list_stream`](Self::list_stream) may describe what a link leads to, as if there
    /// was no link. Then only [`stat`](Self::stat) can tell, if anything.
    fn hides_links(&self) -> bool {
        false
    }

    /// Whether an object and a folder can go by the same name, and folders only exist through
    /// what is inside them (or an empty folder marker). That depends on where `path` is, as vaults
    /// have proper folders on any server.
    fn is_object_storage(&self, _path: &RemotePath) -> bool {
        false
    }

    /// Checks that `path` does not exist yet and reserves it as a root directory for a bulk
    /// upload. Object stores may defer creating an empty marker until it is known to be empty.
    async fn reserve_dir(&self, path: &RemotePath) -> Result<()> {
        self.make_dir(path).await
    }

    /// Lists `dir`, invoking `on_batch` for each chunk of entries as it arrives.
    async fn list_stream(
        &self,
        dir: &RemotePath,
        on_batch: &mut (dyn FnMut(Vec<Entry>) + Send),
    ) -> Result<()>;

    /// Describes `path` itself without following symlinks.
    async fn stat(&self, path: &RemotePath) -> Result<Metadata>;

    /// Like [`Remote::check_removable`], for each folder further down. Servers do not always say
    /// beforehand that there is something in there which cannot be deleted.
    async fn check_removable(&self, _path: &RemotePath) -> Result<()> {
        Ok(())
    }

    /// Follows symlinks at `path` and returns the target's metadata.
    async fn follow(&self, path: &RemotePath) -> Result<Metadata>;

    /// Reads an entire small file into memory. Returns `ErrorKind::TooLarge` if the file has grown
    /// past the bulk budget and should be streamed instead.
    async fn read_small(&self, path: &RemotePath, expected_size: Option<u64>) -> Result<Vec<u8>>;

    /// Creates a directory. Returns `AlreadyExists` if something already exists there.
    async fn make_dir(&self, path: &RemotePath) -> Result<()>;

    /// Synchronously queues a `mkdir` inside a newly created folder onto a FIFO channel (matching
    /// `parent` when provided) so child `mkdir` and `write_small_pinned` operations can pipeline
    /// immediately behind it in the same round trip. Returns `None` if pipelining is unavailable.
    fn queue_make_dir(&self, _path: &RemotePath, _parent: Option<&DirPin>) -> Option<PendingDir> {
        None
    }

    /// Writes an entire small file to `path`.
    ///
    /// Returns `Ok(false)` if this should fall back to the full single-file upload path, because of
    /// what is there already.
    async fn write_small(&self, path: &RemotePath, data: &[u8], onto: Onto) -> Result<bool>;

    /// Like [`write_small`](Self::write_small), preferring the FIFO channel identified by `pin`
    /// while a pipelined parent `mkdir` is still in flight.
    async fn write_small_pinned(
        &self,
        path: &RemotePath,
        data: &[u8],
        onto: Onto,
        _pin: Option<&DirPin>,
    ) -> Result<bool> {
        self.write_small(path, data, onto).await
    }

    async fn remove_file(&self, path: &RemotePath) -> Result<()>;

    async fn remove_dir(&self, path: &RemotePath) -> Result<()>;
}

/// Outcome of trying to download a path directly on protocols that can fetch or probe in a
/// single request (such as S3).
pub enum DirectDownload {
    /// Handled as a file and saved to this path.
    Saved(PathBuf),
    /// Proved to be a directory, optionally carrying a transfer-scoped bulk worker holding any
    /// listing fetched during the probe so it is never shared across unrelated transfers.
    Directory(Option<Arc<dyn BulkRemote>>),
    /// Not handled; fall back to the standard path.
    Fallback,
}

/// Opens connections to one server, remembering credentials and trust decisions so that
/// reconnecting never repeats a question.
#[async_trait]
pub trait Connector: Send + Sync {
    /// Whether this protocol can create symbolic links. Individual servers may still refuse.
    fn supports_symlinks(&self) -> bool {
        false
    }

    /// Whether there can be links to files that work without logging in, see [`Remote::link`].
    fn supports_links(&self) -> bool {
        false
    }

    async fn open(&self, purpose: Purpose) -> Result<Box<dyn Remote>>;

    /// A one-use request bound to the authenticated SSH connection, before asking for consent.
    async fn prepare_sudo(&self) -> Result<crate::sftp::SudoRequest> {
        Err(Error::new(ErrorKind::Unsupported, text!("Sudo mode requires a normal SFTP session.")))
    }

    /// Opens a multiplexed bulk worker for folder transfers and deletes, if the protocol supports
    /// multiplexing many operations over shared channels.
    async fn open_bulk(&self) -> Result<Option<Arc<dyn BulkRemote>>> {
        Ok(None)
    }

    /// Fast path for downloading a single file (or probing whether `remote` is a file or
    /// directory) inside `download_tree`.
    #[allow(clippy::too_many_arguments)]
    async fn download_direct(
        &self,
        _session: &Session,
        _remote: &RemotePath,
        _selected: Option<EntryKind>,
        _local: &Path,
        _existing: Existing,
        _sync_to_disk: bool,
        _trail: Option<&Trail>,
        _progress: &(dyn Fn(Progress) + Send + Sync),
    ) -> Result<DirectDownload> {
        Ok(DirectDownload::Fallback)
    }

    /// Fast path for uploading a single local file inside `upload_tree`, returning `Ok(true)` when
    /// handled directly or `Ok(false)` to use the standard streaming path.
    async fn upload_direct(
        &self,
        _session: &Session,
        _local: &Path,
        _remote: &RemotePath,
        _expect: Expect,
        _trail: Option<&Trail>,
        _progress: &(dyn Fn(Progress) + Send + Sync),
    ) -> Result<bool> {
        Ok(false)
    }

    /// Has the server calculate the hash of a file, in lower case. `metadata` is what `path` leads to.
    /// `None` if it cannot do that, or if there is any doubt that this is about the same file. Only fails
    /// for reasons that are [transient](Error::is_transient).
    async fn hash(
        &self,
        _path: &RemotePath,
        _algorithm: HashAlgorithm,
        _metadata: &Metadata,
    ) -> Result<Option<String>> {
        Ok(None)
    }

    /// Gets rid of what an [`upload_direct`](Self::upload_direct) has left behind, see
    /// [`Part::Pieces`](crate::Part::Pieces).
    async fn discard_pieces(&self, _target: &RemotePath, _id: &str) -> Result<()> {
        Ok(())
    }

    /// Whether [`open_bulk`](Self::open_bulk) can return a pool. Idle transfer connections are
    /// given up for it, which would only waste them otherwise.
    fn has_bulk(&self) -> bool {
        false
    }

    /// Whether a warm transfer channel is already open and ready for immediate reuse without
    /// opening a new channel or SSH login.
    fn has_ready_transfer(&self) -> bool {
        false
    }

    /// Starts opening a transfer channel in the background when the transfer transport is already
    /// connected, so it overlaps with a lookup on the browsing lane.
    fn prewarm_transfer(&self) {}

    /// Where the user is headed, before anything is opened. Some servers only let one in there.
    fn head_for(&self, _: &RemotePath) {}

    /// Whether connections opened for browsing and transfers are interchangeable when idle.
    fn shares_idle(&self) -> bool {
        false
    }

    /// Something suggested that existing connections are dead. Verify before reusing any.
    fn suspect(&self) {}

    /// Closes what is not in use, and from now on keeps nothing open for later.
    async fn disconnect(&self) {}
}

/// Whether `from` and `to` are names in the same folder that some servers take to be the same.
pub(crate) fn differs_in_case(from: &RemotePath, to: &RemotePath) -> bool {
    let fold = |path: &RemotePath| {
        path.file_name().map(|name| String::from_utf8_lossy(name).to_lowercase())
    };
    from != to
        && from.file_name() != to.file_name()
        && from.parent() == to.parent()
        && from.file_name().is_some()
        && fold(from) == fold(to)
}

/// Goes by a listing of the folder that both are in. It has only one of them if they are the same.
pub(crate) fn is_same_entry(entries: &[Entry], from: &RemotePath, to: &RemotePath) -> bool {
    let has = |path: &RemotePath| entries.iter().any(|e| Some(&*e.name) == path.file_name());
    has(from) && !has(to)
}

/// Whether renaming `from` to `to` only changes the case of its name, on a server where whatever is at
/// `to` is `from` itself.
pub(crate) async fn only_changes_case(
    remote: &mut dyn Remote,
    from: &RemotePath,
    to: &RemotePath,
) -> Result<bool> {
    Ok(differs_in_case(from, to) && is_same_entry(&remote.list(&from.parent()).await?, from, to))
}

/// Replaces `to` on servers that refuse to rename over an existing file. The original is kept
/// under a temporary name until the new file is in place, and put back if that fails.
pub(crate) async fn replace_with_backup(
    remote: &mut dyn Remote,
    from: &RemotePath,
    to: &RemotePath,
) -> Result<()> {
    let backup = backup_of(from, to);
    remote.rename(to, &backup, false).await?;
    if let Err(error) = remote.rename(from, to, false).await {
        if let Err(restore) = remote.rename(&backup, to, false).await {
            return Err(error.context(text!("couldn't replace {to}, and couldn't restore it ({restore}); the original is at {backup}")));
        }
        return Err(error);
    }
    if let Err(error) = remote.remove_file(&backup).await {
        tracing::warn!(%backup, %error, "replaced the file but couldn't remove the backup");
    }
    Ok(())
}

/// Where the original at `to` is while `from` replaces it. For an upload it is always the same, so that
/// it is found again if the connection drops half way through.
pub(crate) fn backup_of(from: &RemotePath, to: &RemotePath) -> RemotePath {
    let own = from.file_name().filter(|name| is_upload_temporary(name));
    let own = own.and_then(|name| name.strip_suffix(b"upload"));
    to.sibling(own.map_or_else(|| temporary_name(to, "backup"), |name| [name, b"backup"].concat()))
}

pub(crate) fn temporary_name(path: &RemotePath, purpose: &str) -> Vec<u8> {
    named_temporary(path, purpose, rand::random())
}

/// Like [`temporary_name`], where `number` is what tells it from others.
pub(crate) fn named_temporary(path: &RemotePath, purpose: &str, number: u32) -> Vec<u8> {
    // Some file systems cap names at 255 bytes, so leave room for what is added.
    let name = path.file_name().unwrap_or(b"file");
    let stem = match std::str::from_utf8(name) {
        Ok(text) => {
            let mut end = text.len().min(200);
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            &text.as_bytes()[..end]
        }
        Err(_) => &name[..name.len().min(200)],
    };
    let mut temporary = b".".to_vec();
    temporary.extend_from_slice(stem);
    temporary.extend_from_slice(format!(".{number:08x}.starport-{purpose}").as_bytes());
    temporary
}

fn has_temporary_suffix(name: &[u8], purpose: &[u8]) -> bool {
    name.strip_suffix(purpose)
        .and_then(|name| name.strip_suffix(b".starport-"))
        .and_then(|name| name.split_last_chunk::<9>())
        .is_some_and(|(stem, [dot, digits @ ..])| {
            stem.starts_with(b".") && *dot == b'.' && digits.iter().all(u8::is_ascii_hexdigit)
        })
}

pub(crate) fn is_upload_temporary(name: &[u8]) -> bool {
    has_temporary_suffix(name, b"upload")
}

/// Whether we gave a file this name, for as long as it takes to upload or replace another.
pub fn is_temporary_name(name: &[u8]) -> bool {
    [&b"upload"[..], b"backup", b"part", b"probe"]
        .iter()
        .any(|purpose| has_temporary_suffix(name, purpose))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_its_own_names_only() {
        for purpose in ["upload", "backup", "part", "probe"] {
            let name = temporary_name(&"/var/www/index.html".into(), purpose);
            assert!(is_temporary_name(&name), "{}", name.escape_ascii());
        }
        for name in
            ["index.html", ".starport-upload", ".a.starport-upload", "a.12345678.starport-upload"]
        {
            assert!(!is_temporary_name(name.as_bytes()), "{name}");
        }
    }

    #[test]
    fn temporary_names_keep_valid_utf8_and_raw_bytes() {
        let long_cjk = format!("{}.txt", "日".repeat(67));
        let path = RemotePath::from("/share").join(long_cjk);
        let temp = temporary_name(&path, "upload");
        let text = std::str::from_utf8(&temp).expect("must stay valid UTF-8");
        assert!(temp.len() <= 255, "too long: {}", temp.len());
        assert!(is_temporary_name(&temp), "{text}");

        let long_emoji = format!("{}.bin", "🦀".repeat(51));
        let emoji_temp = temporary_name(&RemotePath::from("/share").join(long_emoji), "upload");
        assert!(std::str::from_utf8(&emoji_temp).is_ok());
        assert!(is_temporary_name(&emoji_temp));

        // Non-UTF-8 byte names for SFTP/FTP keep raw byte truncation.
        let mut raw = vec![b'a'; 199];
        raw.extend_from_slice(&[0xff, 0xfe, b'z']);
        let raw_temp = temporary_name(&RemotePath::from("/dir").join(raw), "upload");
        assert!(is_temporary_name(&raw_temp));
        assert!(raw_temp.starts_with(b".a"));
        assert_eq!(raw_temp[200], 0xff);
    }

    #[test]
    fn a_new_case_is_not_another_file() {
        let entries = |names: &[&str]| -> Vec<Entry> {
            let metadata = Metadata::new(EntryKind::File);
            let entry = |name: &&str| Entry { name: (*name).into(), metadata: metadata.clone() };
            names.iter().map(entry).collect()
        };
        let (from, to) = ("/a/x.txt".into(), "/a/X.txt".into());
        assert!(differs_in_case(&from, &to));
        for other in ["/a/x.txt", "/b/X.txt", "/a/y.txt", "/a"] {
            assert!(!differs_in_case(&from, &other.into()), "{other}");
        }
        assert!(is_same_entry(&entries(&["x.txt", "y"]), &from, &to));
        assert!(!is_same_entry(&entries(&["x.txt", "X.txt"]), &from, &to));
        assert!(!is_same_entry(&entries(&["X.txt"]), &from, &to));
    }
}
