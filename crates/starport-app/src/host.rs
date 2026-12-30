use std::sync::Arc;

use async_trait::async_trait;
use starport_client::Presence;
use starport_core::RemotePath;

use crate::{Connection, SavedServer, SecretAnswer, Transfer};

/// What draws the windows. Called from any thread.
///
/// A question that is no longer needed is dropped, and should then disappear from the screen.
#[async_trait]
pub trait Host: Send + Sync + 'static {
    /// Called often, and while things are going on. Do no more than pass it on to the main thread.
    fn changed(&self, change: Change);

    /// `None` if the user does not want to answer.
    async fn secret(&self, question: SecretQuestion) -> Option<SecretAnswer>;

    /// `None` if the user picks nothing, which has the same effect as the last choice.
    async fn choose(&self, question: Question) -> Option<Picked>;

    /// Has the system make sure that it is the owner of the account who is using it.
    async fn confirm_presence(&self) -> Presence;
}

#[derive(Clone)]
pub enum Change {
    Servers,
    Settings,
    /// Connections were opened or closed, or a server has let us in.
    Connections,
    Closed(Arc<Connection>),
    Network,
    /// Tunnels were added or removed, or one of them is doing something else.
    Tunnels,
    /// Something in this folder changed, by our own doing.
    Folder(Arc<Connection>, RemotePath),
    /// What had the first name now has the second, by our own doing.
    Moved(Arc<Connection>, RemotePath, RemotePath),
    /// The vault in this folder was locked, so what is in it should not be shown any more.
    Locked(Arc<Connection>, RemotePath),
    /// Transfers were added or removed, or one of them ended.
    Transfers,
    Progress,
    /// Ended with something left undone.
    Failed(Arc<Transfer>),
    /// Everything went well, after so long that the user may be somewhere else and wants to be told.
    Finished(Arc<Transfer>),
    /// A server is in the file manager now, and the user wants that to show it.
    #[cfg(target_os = "linux")]
    Mounted(Arc<Connection>),
    /// The user has clicked on the icon that is there without a window.
    #[cfg(target_os = "linux")]
    Tray(crate::TrayAction),
    /// There is something else to say about drives, see [`App::drive_notes`](crate::App::drive_notes).
    #[cfg(target_os = "linux")]
    Drives,
    /// Something about a drive that the user should hear of, even if they are using another app.
    #[cfg(target_os = "linux")]
    DriveNews(crate::DriveNote),
}

#[derive(Debug, Clone)]
pub struct SecretQuestion {
    pub server: SavedServer,
    pub title: String,
    pub detail: String,
    pub label: String,
    /// What the button says.
    pub action: String,
    /// It is no secret after all, so let the user see what they type.
    pub is_visible: bool,
    pub can_remember: bool,
}

#[derive(Debug, Clone)]
pub struct Question {
    pub server: SavedServer,
    pub title: String,
    pub detail: String,
    /// What it is, and the thing itself. To be compared character by character, so do not hyphenate.
    pub fingerprint: Option<(String, String)>,
    /// The last one changes nothing.
    pub choices: Vec<Choice>,
    /// Can be ticked in addition.
    pub option: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Choice {
    pub label: String,
    pub style: Style,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    Plain,
    Suggested,
    Destructive,
}

impl Choice {
    pub(crate) fn new(label: &str, style: Style) -> Self {
        Self { label: label.into(), style }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Picked {
    pub index: usize,
    pub option: bool,
}
