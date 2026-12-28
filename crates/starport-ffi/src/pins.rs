//! Folders that the user wants to get to with one click.

use std::path::Path;

use crate::RemotePath;

/// The pinned folders of all servers, and the file that they are in. There should be one for each folder with
/// settings. Servers go by the identity that they are saved with.
///
/// Whatever changes something saves it as well, and returns whether it made a difference.
#[derive(uniffi::Object)]
pub struct PinStore(starport_client::PinStore);

#[uniffi::export]
impl PinStore {
    /// `folder` is where the app keeps its own files. Without one, everything is forgotten when the app ends.
    #[uniffi::constructor]
    pub fn new(folder: Option<String>) -> Self {
        Self(match folder {
            Some(folder) => starport_client::PinStore::open(Path::new(&folder)),
            None => starport_client::PinStore::in_memory(),
        })
    }

    /// Those on a server, in the order in which they were pinned.
    pub fn folders(&self, server: String) -> Vec<RemotePath> {
        self.0.folders(&server).into_iter().map(Into::into).collect()
    }

    pub fn contains(&self, server: String, path: RemotePath) -> bool {
        self.0.contains(&server, &path.into())
    }

    pub fn pin(&self, server: String, path: RemotePath) -> bool {
        self.0.pin(&server, &path.into())
    }

    pub fn unpin(&self, server: String, path: RemotePath) -> bool {
        self.0.unpin(&server, &path.into())
    }

    /// Something was renamed or moved, by our own doing. Pins stay with it.
    pub fn moved(&self, server: String, old: RemotePath, new: RemotePath) -> bool {
        self.0.moved(&server, &old.into(), &new.into())
    }

    /// The server is no longer in the list.
    pub fn forget(&self, server: String) -> bool {
        self.0.forget(&server)
    }

    /// Writes them once more. Unlike the others, this returns whether that has worked.
    pub fn save(&self) -> bool {
        self.0.save().is_ok()
    }
}
