//! What the user can choose in the settings of the app.

use std::{path::Path, time::Duration};

use starport_client::{
    AppSettings, ClearRule, ClickAction, ConflictAnswer, ConflictRule, DriveMode, FolderEditor,
    HistoryRule, LaunchMode, SettingChange, Terminal,
};

#[uniffi::remote(Enum)]
pub enum LaunchMode {
    Never,
    /// Without a window, in the menu bar or the notification area.
    Background,
    Window,
}

/// What a server does in the file manager of the system once it is connected.
#[uniffi::remote(Enum)]
pub enum DriveMode {
    /// Nothing until the user wants to see it there.
    OnRequest,
    /// It is there.
    Mount,
    /// The same, and the file manager shows it.
    MountAndOpen,
}

/// What a double click on a file does.
#[uniffi::remote(Enum)]
pub enum ClickAction {
    /// In an app that can edit it.
    Open,
    Download,
}

#[uniffi::remote(Enum)]
pub enum ConflictRule {
    Ask,
    /// Folders are merged.
    Replace,
    KeepBoth,
    Skip,
}

/// When transfers leave the list by themselves. Those with problems never do.
#[uniffi::remote(Enum)]
pub enum ClearRule {
    Never,
    WhenDone,
    AfterFiveMinutes,
    AfterOneHour,
}

/// How long finished transfers are still there after the app was started again. What is not finished always is.
#[uniffi::remote(Enum)]
pub enum HistoryRule {
    UntilQuit,
    OneDay,
    OneWeek,
    Forever,
}

#[uniffi::remote(Record)]
pub struct AppSettings {
    pub launch: LaunchMode,
    /// Whether the app has an icon in the menu bar or the notification area, and goes on without a window.
    pub stay_in_background: bool,
    pub show_hidden_files: bool,
    pub folders_on_top: bool,
    pub double_click: ClickAction,
    /// The app for text, in whatever way the system refers to apps. Without one, whatever suits the file.
    pub text_editor: Option<String>,
    /// The same for whole folders. Without one, the first of `folder_editors` that is installed.
    pub folder_editor: Option<String>,
    /// The app for shells on servers. Without one, it depends on the system.
    pub terminal: Option<String>,
    /// The size in bytes up to which files are downloaded for a preview without asking.
    pub preview_limit: u64,
    pub drives: DriveMode,
    /// Whether servers are in the Files app of a phone.
    pub show_in_files: bool,
    /// Where downloads go. Without one, where the system wants them.
    pub download_folder: Option<String>,
    pub conflicts: ConflictRule,
    pub clear_transfers: ClearRule,
    /// Whether to say so when a transfer has ended while the user is in another app.
    pub notify_when_done: bool,
    /// Whether to go on with what was not finished when the app is started.
    pub resume_transfers: bool,
    /// From 1 to 20.
    pub max_transfers: u32,
    pub max_transfers_per_server: u32,
    pub transfer_history: HistoryRule,
    /// Whether to try again by itself when the connection was the problem.
    pub retry_transfers: bool,
}

#[uniffi::remote(Enum)]
pub enum SettingChange {
    Launch { value: LaunchMode },
    StayInBackground { value: bool },
    ShowHiddenFiles { value: bool },
    FoldersOnTop { value: bool },
    DoubleClick { value: ClickAction },
    TextEditor { value: Option<String> },
    FolderEditor { value: Option<String> },
    Terminal { value: Option<String> },
    PreviewLimit { value: u64 },
    Drives { value: DriveMode },
    ShowInFiles { value: bool },
    DownloadFolder { value: Option<String> },
    Conflicts { value: ConflictRule },
    ClearTransfers { value: ClearRule },
    NotifyWhenDone { value: bool },
    ResumeTransfers { value: bool },
    MaxTransfers { value: u32 },
    MaxTransfersPerServer { value: u32 },
    TransferHistory { value: HistoryRule },
    RetryTransfers { value: bool },
}

#[uniffi::remote(Record)]
pub struct FolderEditor {
    pub name: String,
    /// What the system may know it by: bundle identifiers on a Mac, and paths with environment variables in
    /// them on Windows.
    pub ids: Vec<String>,
}

/// Those that Starport has heard of. The ones that people are most likely to want come first.
#[uniffi::export]
pub fn folder_editors() -> Vec<FolderEditor> {
    starport_client::folder_editors()
}

#[uniffi::remote(Record)]
pub struct Terminal {
    pub name: String,
    /// As in `FolderEditor`.
    pub ids: Vec<String>,
    /// What its own arguments have to be, followed by the command to run in it and the arguments of that.
    /// `None` for those on a Mac that are handed a script instead, which does not start them a second time.
    pub arguments: Option<Vec<String>>,
}

/// Those that Starport knows how to run something in, such as `ServerAddress.shell_command`.
#[uniffi::export]
pub fn terminals() -> Vec<Terminal> {
    starport_client::terminals()
}

/// The settings as they are now, and the file that they are in. There should be one for each folder.
#[derive(uniffi::Object)]
pub struct SettingsStore(starport_client::SettingsStore);

#[uniffi::export]
impl SettingsStore {
    /// `folder` is where the app keeps its own files. Without one, everything is forgotten when the app ends.
    #[uniffi::constructor]
    pub fn new(folder: Option<String>) -> Self {
        Self(match folder {
            Some(folder) => starport_client::SettingsStore::open(Path::new(&folder)),
            None => starport_client::SettingsStore::in_memory(),
        })
    }

    pub fn current(&self) -> AppSettings {
        self.0.get()
    }

    /// Saves it as well. Returns whether this makes a difference to anybody.
    pub fn change(&self, change: SettingChange) -> bool {
        self.0.change(change)
    }

    /// How long transfers stay in the list once they are done. `None` if they stay until the user clears it.
    pub fn clear_delay_milliseconds(&self) -> Option<u64> {
        self.0.get().clear_transfers.delay().map(|delay| delay.as_millis() as u64)
    }

    /// What the user wants done with everything whose name is taken. `None` if they want to be asked.
    pub fn conflict_answer(&self) -> Option<ConflictAnswer> {
        let resolution = self.0.get().conflicts.resolution()?;
        Some(ConflictAnswer { resolution, for_all: true })
    }

    /// Whether to tell the user that something is done, given how long it took.
    pub fn is_worth_telling(&self, milliseconds: u64) -> bool {
        self.0.get().is_worth_telling(Duration::from_millis(milliseconds))
    }
}
