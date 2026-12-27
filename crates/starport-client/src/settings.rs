//! What the user can choose in the settings of an app. Each app has a window of its own for that, and shows
//! only what makes sense where it runs, but what there is to choose, what it means, and how it is kept are the
//! same everywhere.
//!
//! How windows are arranged is not in here, as that is different for every app.

use std::{
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{Resolution, lock, store};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LaunchMode {
    #[default]
    Never,
    /// Without a window, in the menu bar, the notification area or whatever there is.
    Background,
    Window,
}

/// What a server does in the file manager of the system once it is connected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DriveMode {
    /// Nothing until the user wants to see it there.
    OnRequest,
    /// It is there.
    #[default]
    Mount,
    /// The same, and the file manager shows it.
    MountAndOpen,
}

/// What a double click on a file does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ClickAction {
    /// In an app that can edit it.
    Open,
    Download,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ConflictRule {
    #[default]
    Ask,
    /// Folders are merged.
    Replace,
    KeepBoth,
    Skip,
}

impl ConflictRule {
    /// `None` if it is up to the user every time.
    pub fn resolution(self) -> Option<Resolution> {
        match self {
            Self::Ask => None,
            Self::Replace => Some(Resolution::Replace),
            Self::KeepBoth => Some(Resolution::KeepBoth),
            Self::Skip => Some(Resolution::Skip),
        }
    }
}

/// When transfers leave the list by themselves. Those with problems never do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ClearRule {
    #[default]
    Never,
    WhenDone,
    AfterFiveMinutes,
    AfterOneHour,
}

impl ClearRule {
    /// How long they stay once they are done.
    pub fn delay(self) -> Option<Duration> {
        match self {
            Self::Never => None,
            // Long enough to see that it worked.
            Self::WhenDone => Some(Duration::from_secs(5)),
            Self::AfterFiveMinutes => Some(Duration::from_secs(5 * 60)),
            Self::AfterOneHour => Some(Duration::from_secs(60 * 60)),
        }
    }
}

/// How long finished transfers are still there after the app was started again. What is not finished always
/// is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HistoryRule {
    #[default]
    UntilQuit,
    OneDay,
    OneWeek,
    Forever,
}

impl HistoryRule {
    /// Whether one that has `ended` at a time in seconds since 1970 still is.
    pub fn keeps(self, ended: Option<u64>) -> bool {
        let days = match self {
            Self::UntilQuit => return false,
            Self::OneDay => 1,
            Self::OneWeek => 7,
            Self::Forever => return true,
        };
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        ended.is_some_and(|ended| now.saturating_sub(ended) < days * 24 * 3600)
    }
}

/// More at once than this only slows down each of them.
pub const MOST_TRANSFERS: u32 = 20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppSettings {
    pub launch: LaunchMode,
    /// Whether the app has an icon in the menu bar or the notification area, and goes on without a window.
    pub stay_in_background: bool,

    pub show_hidden_files: bool,
    pub folders_on_top: bool,
    pub double_click: ClickAction,

    /// The app for text, in whatever way the system refers to apps. Without one, whatever suits the file.
    pub text_editor: Option<String>,
    /// The same for whole folders. Without one, the first that is installed, see [`folder_editors`].
    pub folder_editor: Option<String>,
    /// The app for shells on servers. Without one, it depends on the system, see [`terminals`].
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
    pub max_transfers: u32,
    pub max_transfers_per_server: u32,
    pub transfer_history: HistoryRule,
    /// Whether to try again by itself when the connection was the problem.
    pub retry_transfers: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            launch: LaunchMode::default(),
            stay_in_background: false,
            show_hidden_files: false,
            folders_on_top: true,
            // Files are opened from the drive there, which is not possible everywhere.
            double_click: match cfg!(target_os = "linux") {
                true => ClickAction::Download,
                false => ClickAction::Open,
            },
            text_editor: None,
            folder_editor: None,
            terminal: None,
            preview_limit: 100_000_000,
            drives: DriveMode::default(),
            show_in_files: true,
            download_folder: None,
            conflicts: ConflictRule::default(),
            clear_transfers: ClearRule::default(),
            notify_when_done: true,
            resume_transfers: true,
            max_transfers: 5,
            max_transfers_per_server: 3,
            transfer_history: HistoryRule::default(),
            retry_transfers: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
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

impl AppSettings {
    pub fn apply(&mut self, change: SettingChange) {
        let given = |text: Option<String>| text.filter(|text| !text.trim().is_empty());
        match change {
            SettingChange::Launch { value } => {
                self.launch = value;
                // Whoever starts it that way does not want it to be gone after closing a window.
                self.stay_in_background |= value == LaunchMode::Background;
            }
            SettingChange::StayInBackground { value } => {
                self.stay_in_background = value;
                if !value && self.launch == LaunchMode::Background {
                    self.launch = LaunchMode::Window;
                }
            }
            SettingChange::ShowHiddenFiles { value } => self.show_hidden_files = value,
            SettingChange::FoldersOnTop { value } => self.folders_on_top = value,
            SettingChange::DoubleClick { value } => self.double_click = value,
            SettingChange::TextEditor { value } => self.text_editor = given(value),
            SettingChange::FolderEditor { value } => self.folder_editor = given(value),
            SettingChange::Terminal { value } => self.terminal = given(value),
            SettingChange::PreviewLimit { value } => self.preview_limit = value,
            SettingChange::Drives { value } => self.drives = value,
            SettingChange::ShowInFiles { value } => self.show_in_files = value,
            SettingChange::DownloadFolder { value } => self.download_folder = given(value),
            SettingChange::Conflicts { value } => self.conflicts = value,
            SettingChange::ClearTransfers { value } => self.clear_transfers = value,
            SettingChange::NotifyWhenDone { value } => self.notify_when_done = value,
            SettingChange::ResumeTransfers { value } => self.resume_transfers = value,
            SettingChange::MaxTransfers { value } => {
                self.max_transfers = value.clamp(1, MOST_TRANSFERS);
            }
            SettingChange::MaxTransfersPerServer { value } => {
                self.max_transfers_per_server = value.clamp(1, MOST_TRANSFERS);
            }
            SettingChange::TransferHistory { value } => self.transfer_history = value,
            SettingChange::RetryTransfers { value } => self.retry_transfers = value,
        }
    }

    /// Whether to tell the user that something is done, given how long it took. Nobody goes to another app
    /// to wait for something that is over right away.
    pub fn is_worth_telling(&self, took: Duration) -> bool {
        self.notify_when_done && took >= Duration::from_secs(5)
    }

    fn fields(&self) -> Map<String, Value> {
        match serde_json::to_value(self) {
            Ok(Value::Object(fields)) => fields,
            _ => Map::new(),
        }
    }

    /// Whatever cannot be understood is as if it had never been set, and does not affect the rest. It may
    /// come from a newer version, or from somebody with a text editor.
    fn read(saved: &Map<String, Value>) -> Self {
        let mut settings = Self::default();
        let mut fields = settings.fields();
        for (name, value) in saved {
            let Some(usual) = fields.insert(name.clone(), value.clone()) else {
                fields.remove(name);
                continue;
            };
            match serde_json::from_value(Value::Object(fields.clone())) {
                Ok(understood) => settings = understood,
                Err(error) => {
                    tracing::warn!(name, %error, "cannot make sense of a setting");
                    fields.insert(name.clone(), usual);
                }
            }
        }
        settings
    }
}

const NAME: &str = "Settings";

/// The settings as they are now, and the file that they are in.
pub struct SettingsStore {
    /// `None` to forget them when the app ends.
    folder: Option<PathBuf>,
    now: Mutex<Now>,
}

struct Now {
    settings: AppSettings,
    /// What is in the file, including what only newer versions know about.
    saved: Map<String, Value>,
}

impl SettingsStore {
    pub fn open(folder: &Path) -> Self {
        let saved: Map<String, Value> = store::load(folder, NAME);
        let settings = AppSettings::read(&saved);
        Self { folder: Some(folder.into()), now: Mutex::new(Now { settings, saved }) }
    }

    /// For tests and the like.
    pub fn in_memory() -> Self {
        let (settings, saved) = Default::default();
        Self { folder: None, now: Mutex::new(Now { settings, saved }) }
    }

    pub fn get(&self) -> AppSettings {
        lock(&self.now).settings.clone()
    }

    /// Returns whether this makes a difference. If it cannot be saved, it is in effect nevertheless.
    pub fn change(&self, change: SettingChange) -> bool {
        // Written while locked, or else an older state might end up on the disk.
        let mut now = lock(&self.now);
        let mut settings = now.settings.clone();
        settings.apply(change);
        if settings == now.settings {
            return false;
        }
        // Only what is different, so that whatever nobody has touched follows the defaults of later versions.
        let (old, new) = (now.settings.fields(), settings.fields());
        for (name, value) in new {
            if old.get(&name) != Some(&value) {
                now.saved.insert(name, value);
            }
        }
        now.settings = settings;
        if let Some(folder) = &self.folder
            && let Err(error) = store::save(folder, NAME, &now.saved)
        {
            tracing::warn!(%error, "cannot save the settings");
        }
        true
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderEditor {
    pub name: String,
    /// What the system may know it by: bundle identifiers on a Mac, desktop files on Linux, and paths with
    /// environment variables in them on Windows.
    pub ids: Vec<String>,
}

/// Those that Starport has heard of, by how likely it is that somebody who has them wants to use them. Not all
/// apps that open folders say so, and file managers do, too.
pub fn folder_editors() -> Vec<FolderEditor> {
    let known: &[(&str, &[&str])] = if cfg!(target_os = "macos") {
        &[
            ("Visual Studio Code", &["com.microsoft.VSCode"]),
            ("Cursor", &["com.todesktop.230313mzl4w4u92"]),
            ("Zed", &["dev.zed.Zed", "dev.zed.Zed-Preview"]),
            ("Windsurf", &["com.exafunction.windsurf"]),
            ("VSCodium", &["com.vscodium"]),
            ("Visual Studio Code – Insiders", &["com.microsoft.VSCodeInsiders"]),
            ("Sublime Text", &["com.sublimetext.4", "com.sublimetext.3"]),
            ("Nova", &["com.panic.Nova"]),
            ("BBEdit", &["com.barebones.bbedit"]),
            ("TextMate", &["com.macromates.TextMate"]),
            ("WebStorm", &["com.jetbrains.WebStorm"]),
            ("PhpStorm", &["com.jetbrains.PhpStorm"]),
            ("PyCharm", &["com.jetbrains.pycharm", "com.jetbrains.pycharm.ce"]),
            ("IntelliJ IDEA", &["com.jetbrains.intellij", "com.jetbrains.intellij.ce"]),
        ]
    } else if cfg!(windows) {
        &[
            (
                "Visual Studio Code",
                &[
                    r"%LOCALAPPDATA%\Programs\Microsoft VS Code\Code.exe",
                    r"%ProgramFiles%\Microsoft VS Code\Code.exe",
                ],
            ),
            (
                "Cursor",
                &[
                    r"%LOCALAPPDATA%\Programs\cursor\Cursor.exe",
                    r"%ProgramFiles%\cursor\Cursor.exe",
                ],
            ),
            ("Zed", &[r"%LOCALAPPDATA%\Programs\Zed\Zed.exe"]),
            (
                "Windsurf",
                &[
                    r"%LOCALAPPDATA%\Programs\Windsurf\Windsurf.exe",
                    r"%ProgramFiles%\Windsurf\Windsurf.exe",
                ],
            ),
            (
                "VSCodium",
                &[
                    r"%LOCALAPPDATA%\Programs\VSCodium\VSCodium.exe",
                    r"%ProgramFiles%\VSCodium\VSCodium.exe",
                ],
            ),
            (
                "Visual Studio Code – Insiders",
                &[
                    r"%LOCALAPPDATA%\Programs\Microsoft VS Code Insiders\Code - Insiders.exe",
                    r"%ProgramFiles%\Microsoft VS Code Insiders\Code - Insiders.exe",
                ],
            ),
            (
                "Sublime Text",
                &[
                    r"%ProgramFiles%\Sublime Text\sublime_text.exe",
                    r"%ProgramFiles%\Sublime Text 3\sublime_text.exe",
                ],
            ),
        ]
    } else {
        &[
            (
                "Visual Studio Code",
                &["code.desktop", "code_code.desktop", "com.visualstudio.code.desktop"],
            ),
            ("Cursor", &["cursor.desktop"]),
            ("Zed", &["dev.zed.Zed.desktop", "zed.desktop"]),
            ("Windsurf", &["windsurf.desktop"]),
            (
                "VSCodium",
                &["codium.desktop", "codium_codium.desktop", "com.vscodium.codium.desktop"],
            ),
            (
                "Visual Studio Code – Insiders",
                &["code-insiders.desktop", "code-insiders_code-insiders.desktop"],
            ),
            ("Code – OSS", &["code-oss.desktop", "com.visualstudio.code-oss.desktop"]),
            (
                "Sublime Text",
                &[
                    "sublime_text.desktop",
                    "sublime-text_subl.desktop",
                    "com.sublimetext.three.desktop",
                ],
            ),
            ("Builder", &["org.gnome.Builder.desktop"]),
            ("Kate", &["org.kde.kate.desktop", "kate_kate.desktop"]),
        ]
    };
    let editor = |(name, ids): &(&str, &[&str])| FolderEditor {
        name: (*name).into(),
        ids: ids.iter().map(|id| (*id).into()).collect(),
    };
    known.iter().map(editor).collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Terminal {
    pub name: String,
    /// As in [`FolderEditor`].
    pub ids: Vec<String>,
    /// What its own arguments have to be, followed by the command to run in it and the arguments of that.
    /// `None` for those on a Mac that are handed a script instead, which does not start them a second time.
    pub arguments: Option<Vec<String>>,
}

/// Those that Starport knows how to run something in. The more likely it is that somebody has one because they
/// chose to, the earlier it comes.
pub fn terminals() -> Vec<Terminal> {
    type Known = (&'static str, &'static [&'static str], Option<&'static [&'static str]>);
    let known: &[Known] = if cfg!(target_os = "macos") {
        &[
            ("Ghostty", &["com.mitchellh.ghostty"], None),
            ("iTerm", &["com.googlecode.iterm2"], None),
            ("Warp", &["dev.warp.Warp-Stable", "dev.warp.Warp-Preview"], None),
            // Asks each time before it runs a script.
            ("kitty", &["net.kovidgoyal.kitty"], Some(&["--single-instance"])),
            // Ignores scripts unless it is running already.
            ("WezTerm", &["com.github.wez.wezterm"], Some(&["start", "--"])),
            ("Alacritty", &["org.alacritty", "io.alacritty"], Some(&["-e"])),
            ("Terminal", &["com.apple.Terminal"], None),
        ]
    } else if cfg!(windows) {
        &[
            (
                "Windows Terminal",
                &[r"%LOCALAPPDATA%\Microsoft\WindowsApps\wt.exe"],
                Some(&["new-tab"]),
            ),
            ("WezTerm", &[r"%ProgramFiles%\WezTerm\wezterm-gui.exe"], Some(&["start", "--"])),
            ("Alacritty", &[r"%ProgramFiles%\Alacritty\alacritty.exe"], Some(&["-e"])),
        ]
    } else {
        // These come after what is in the desktop files.
        &[
            ("Ghostty", &["com.mitchellh.ghostty.desktop"], Some(&["-e"])),
            ("kitty", &["kitty.desktop"], Some(&[])),
            ("WezTerm", &["org.wezfurlong.wezterm.desktop"], Some(&["--"])),
            ("Alacritty", &["Alacritty.desktop", "org.alacritty.Alacritty.desktop"], Some(&["-e"])),
            ("Foot", &["foot.desktop", "org.codeberg.dnkl.foot.desktop"], Some(&[])),
            ("Tilix", &["com.gexperts.Tilix.desktop"], Some(&["-e"])),
            ("Terminator", &["terminator.desktop"], Some(&["-x"])),
            ("Ptyxis", &["org.gnome.Ptyxis.desktop"], Some(&["--"])),
            ("Console", &["org.gnome.Console.desktop"], Some(&["--"])),
            ("GNOME Terminal", &["org.gnome.Terminal.desktop"], Some(&["--"])),
            ("Konsole", &["org.kde.konsole.desktop"], Some(&["-e"])),
            (
                "Xfce Terminal",
                &["xfce4-terminal.desktop", "org.xfce.terminal.desktop"],
                Some(&["-x"]),
            ),
            ("MATE Terminal", &["mate-terminal.desktop"], Some(&["-x"])),
            ("XTerm", &["xterm.desktop", "debian-xterm.desktop"], Some(&["-e"])),
        ]
    };
    let own = |texts: &[&str]| texts.iter().map(|text| (*text).to_owned()).collect();
    known
        .iter()
        .map(|(name, ids, arguments)| Terminal {
            name: (*name).into(),
            ids: own(ids),
            arguments: arguments.map(own),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn file(folder: &Path) -> Map<String, Value> {
        serde_json::from_slice(&fs::read(folder.join("Settings.json")).unwrap()).unwrap()
    }

    #[test]
    fn remembers_only_what_was_changed() {
        let folder = tempfile::tempdir().unwrap();
        let store = SettingsStore::open(folder.path());
        assert_eq!(store.get(), AppSettings::default());
        assert!(!store.change(SettingChange::FoldersOnTop { value: true }));
        assert!(!folder.path().join("Settings.json").exists());

        assert!(store.change(SettingChange::Drives { value: DriveMode::MountAndOpen }));
        assert!(store.change(SettingChange::TextEditor { value: Some("kate.desktop".into()) }));
        assert_eq!(file(folder.path()).len(), 2);

        let again = SettingsStore::open(folder.path());
        assert_eq!(again.get(), store.get());
        assert_eq!(again.get().drives, DriveMode::MountAndOpen);
        // Nothing is no app, however it is put.
        assert!(again.change(SettingChange::TextEditor { value: Some(" ".into()) }));
        assert_eq!(SettingsStore::open(folder.path()).get().text_editor, None);
    }

    #[test]
    fn copes_with_what_it_does_not_know() {
        let folder = tempfile::tempdir().unwrap();
        let saved = r#"{"drives": "teleport", "foldersOnTop": 7, "showHiddenFiles": true,
            "clearTransfers": "afterOneHour", "fromTheFuture": [1, 2]}"#;
        fs::write(folder.path().join("Settings.json"), saved).unwrap();
        let store = SettingsStore::open(folder.path());
        let expected = AppSettings {
            show_hidden_files: true,
            clear_transfers: ClearRule::AfterOneHour,
            ..Default::default()
        };
        assert_eq!(store.get(), expected);
        // It is still there for those who do know.
        store.change(SettingChange::NotifyWhenDone { value: false });
        let saved = file(folder.path());
        assert_eq!(saved["fromTheFuture"], serde_json::json!([1, 2]));
        assert_eq!(saved["drives"], "teleport");
        assert_eq!(saved["notifyWhenDone"], false);
    }

    #[test]
    fn starts_over_with_a_damaged_file() {
        let folder = tempfile::tempdir().unwrap();
        fs::write(folder.path().join("Settings.json"), "{ oops").unwrap();
        let store = SettingsStore::open(folder.path());
        assert_eq!(store.get(), AppSettings::default());
        assert!(folder.path().join("Settings (damaged).json").exists());
    }

    #[test]
    fn works_without_a_file() {
        let store = SettingsStore::in_memory();
        assert!(store.change(SettingChange::Launch { value: LaunchMode::Background }));
        assert_eq!(store.get().launch, LaunchMode::Background);
        // One makes no sense without the other.
        assert!(store.get().stay_in_background);
        store.change(SettingChange::StayInBackground { value: false });
        assert_eq!(store.get().launch, LaunchMode::Window);
    }

    #[test]
    fn has_opinions() {
        assert_eq!(ClearRule::Never.delay(), None);
        assert!(ClearRule::WhenDone.delay() < ClearRule::AfterFiveMinutes.delay());
        assert_eq!(ConflictRule::Ask.resolution(), None);
        assert_eq!(ConflictRule::Skip.resolution(), Some(Resolution::Skip));
        let mut settings = AppSettings::default();
        assert!(!settings.is_worth_telling(Duration::from_secs(1)));
        assert!(settings.is_worth_telling(Duration::from_secs(60)));
        settings.notify_when_done = false;
        assert!(!settings.is_worth_telling(Duration::from_secs(60)));
        assert_eq!(folder_editors()[0].name, "Visual Studio Code");
        assert!(cfg!(target_os = "macos") || terminals().iter().all(|t| t.arguments.is_some()));
    }
}
