//! Servers that the user has saved in other apps.

use std::path::PathBuf;

use crate::{Result, ServerAddress};

/// A server in the list of Cyberduck, Mountain Duck, FileZilla, Transmit or WinSCP.
#[derive(Debug, Clone, uniffi::Record)]
pub struct Bookmark {
    /// Empty if the user gave it none.
    pub name: String,
    /// What to call it, even if it has no name.
    pub title: String,
    /// Where it is from and where it leads.
    pub detail: String,
    pub address: ServerAddress,
}

/// A folder with the bookmarks of another app that macOS keeps from us until the user chooses it.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct BlockedFolder {
    /// What the other app is called.
    pub app: String,
    pub folder: String,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct Bookmarks {
    pub found: Vec<Bookmark>,
    /// What the user should know about those that were left out. Empty if there is nothing to say.
    pub note: String,
    pub blocked: Vec<BlockedFolder>,
}

impl From<starport_client::Bookmarks> for Bookmarks {
    fn from(bookmarks: starport_client::Bookmarks) -> Self {
        let note = bookmarks.note();
        let blocked = bookmarks.blocked.into_iter().map(|blocked| BlockedFolder {
            app: blocked.app.into(),
            folder: blocked.folder.to_string_lossy().into_owned(),
        });
        let found = bookmarks.found.into_iter().map(|bookmark| Bookmark {
            title: bookmark.title().into(),
            detail: bookmark.detail(),
            name: bookmark.name,
            address: bookmark.address.into(),
        });
        Self { found: found.collect(), note, blocked: blocked.collect() }
    }
}

/// The bookmarks of all apps on this computer, except for those that are in `known`.
#[uniffi::export]
pub async fn find_bookmarks(known: Vec<ServerAddress>) -> Result<Bookmarks> {
    let known: Vec<_> = known.into_iter().map(Into::into).collect();
    read(move || Ok(starport_client::find_bookmarks(&known))).await
}

/// Those in files or folders that the user has chosen. These may be from another computer.
#[uniffi::export]
pub async fn read_bookmarks(files: Vec<String>, known: Vec<ServerAddress>) -> Result<Bookmarks> {
    let files: Vec<_> = files.into_iter().map(PathBuf::from).collect();
    let known: Vec<_> = known.into_iter().map(Into::into).collect();
    read(move || starport_client::read_bookmarks(&files, &known)).await
}

async fn read(
    work: impl FnOnce() -> starport_core::Result<starport_client::Bookmarks> + Send + 'static,
) -> Result<Bookmarks> {
    Ok(starport_client::run_blocking(work).await?.into())
}
