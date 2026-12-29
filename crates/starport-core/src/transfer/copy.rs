//! Copies between servers.

use std::path::PathBuf;

use starport_text::text;

use super::{
    Expect, Progress,
    download::download_known,
    source::{ServerSource, Source, SourceCheck},
    upload::{upload, upload_from},
};
use crate::{Error, Existing, Metadata, RemotePath, Result, Session, Trail};

/// Copies a file from one server to another, without keeping any of it on this computer. Otherwise
/// like [`upload`].
///
/// With a `trail`, what has arrived is there for the next time. `known` is what a listing said about
/// the file, which saves asking for it. `is_source` has to agree to the version that is copied.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn copy(
    from: &Session,
    path: &RemotePath,
    known: Option<Metadata>,
    is_source: Option<&SourceCheck<'_>>,
    to: &Session,
    target: &RemotePath,
    expect: Expect,
    trail: Option<&Trail>,
    progress: impl Fn(Progress) + Send + Sync,
) -> Result<Metadata> {
    let mut source = Source::Server(ServerSource::new(from, path, known, is_source));
    // Two connections to the same server could each wait for one that the other has.
    if !from.is_same(to) {
        let result = upload_from(to, &mut source, target, expect, trail, &progress).await;
        if !matches!(&source, Source::Server(source) if source.lacks_size) {
            return result;
        }
    }
    // Servers want to know how much is coming.
    let folder = PrivateFolder::new()?;
    let local = folder.0.join("file");
    let existing = Existing::Replace;
    download_known(from, path, &local, existing, None, None, is_source, false, None, |_| {})
        .await?;
    upload(to, &local, target, expect, progress).await
}

/// Goes away together with everything in it when dropped.
pub(super) struct PrivateFolder(pub(super) PathBuf);

impl PrivateFolder {
    pub(super) fn new() -> Result<Self> {
        let name = format!("starport-{:016x}", rand::random::<u64>());
        let path = std::env::temp_dir().join(name);
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder
            .create(&path)
            .map_err(|e| Error::local(text!("cannot create {path}", path = path.display()), e))?;
        Ok(Self(path))
    }
}

impl Drop for PrivateFolder {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0) {
            tracing::warn!(folder = %self.0.display(), %error, "left a private copy behind");
        }
    }
}
