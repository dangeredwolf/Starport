//! Hashes of files on servers: calculated over there if that is possible, and otherwise here.

use starport_text::text;

use super::{Patience, PrivateFolder, Progress, download::download_known, source::digest};
use crate::{
    EntryKind, Error, ErrorKind, Existing, HashAlgorithm, RemotePath, Result, Session, hash::Hasher,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileHash {
    /// In lower case.
    pub hex: String,
    /// The server has calculated it, so nothing had to be downloaded.
    pub by_server: bool,
}

/// Calculates the hash of a file, or of the one that a link leads to. `progress` is only about what has to
/// be downloaded, none of which is kept. There is no telling how far the server is.
pub async fn hash_file(
    session: &Session,
    path: &RemotePath,
    algorithm: HashAlgorithm,
    progress: impl Fn(Progress) + Send + Sync,
) -> Result<FileHash> {
    let mut patience = Patience::new(session);
    loop {
        let metadata = session.follow(path).await?;
        // Reading a pipe may never end.
        if metadata.kind != EntryKind::File {
            return Err(Error::new(ErrorKind::InvalidInput, text!("{path} is not a file")));
        }
        match session.hash_there(path, algorithm, &metadata).await {
            Ok(Some(hex)) => return Ok(FileHash { hex, by_server: true }),
            Ok(None) => break,
            Err(error) => {
                if let Err(error) = patience.after(error, 0).await {
                    tracing::debug!(%error, "the server cannot calculate the hash");
                    break;
                }
            }
        }
    }
    // Somebody is waiting for this.
    let session = session.for_edits();
    let hex = match digest(&session, path, algorithm, &progress).await {
        Err(error) if error.kind == ErrorKind::Unsupported => {
            download_and_hash(&session, path, algorithm, &progress).await?
        }
        result => result?,
    };
    Ok(FileHash { hex, by_server: false })
}

/// For servers that do not say how large the file is, where only a download can tell whether it is complete.
async fn download_and_hash(
    session: &Session,
    path: &RemotePath,
    algorithm: HashAlgorithm,
    progress: impl Fn(Progress) + Send + Sync,
) -> Result<String> {
    let folder = PrivateFolder::new()?;
    let local = folder.0.join("file");
    let existing = Existing::Replace;
    download_known(session, path, &local, existing, None, None, None, false, None, progress)
        .await?;
    let shown = text!("cannot read {local}", local = local.display());
    let read = move || {
        let mut hash = Hasher::new(algorithm);
        std::io::copy(&mut std::fs::File::open(local)?, &mut hash)?;
        Ok(hash.finish())
    };
    let read = tokio::task::spawn_blocking(read).await;
    read.map_err(|e| Error::new(ErrorKind::LocalIo, e.to_string()))?
        .map_err(|error| Error::local(shown, error))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::fake::Fake;

    #[tokio::test(start_paused = true)]
    async fn downloads_what_the_server_cannot_do_and_goes_on_after_an_interruption() {
        let fake = Fake::new(|_, _| Ok(()));
        fake.state.lock().unwrap().put("/a", "hello", 100);
        fake.state.lock().unwrap().cut = Some(2);
        fake.state.lock().unwrap().folders.insert("/folder".into());
        let session = Session::new(fake, 1);
        let seen = Mutex::new(Vec::new());
        let note = |progress: Progress| seen.lock().unwrap().push(progress);
        let hash = hash_file(&session, &"/a".into(), HashAlgorithm::Md5, note).await.unwrap();
        assert_eq!(hash.hex, "5d41402abc4b2a76b9719d911017c592");
        assert!(!hash.by_server);
        let seen = seen.into_inner().unwrap();
        assert_eq!(seen.last(), Some(&Progress { transferred: 5, total: Some(5) }));

        let folder = hash_file(&session, &"/folder".into(), HashAlgorithm::Md5, |_| {}).await;
        assert_eq!(folder.unwrap_err().kind, ErrorKind::InvalidInput);
    }
}
