//! The preferences. What there is to choose is the same for all of Starport's apps, and in `starport-client`.

use std::{path::Path, rc::Rc};

use adw::prelude::*;
use gtk::{gio, glib, pango};
use starport_app::{
    App, AppSettings, ClearRule, ClickAction, ConflictRule, DriveMode, HistoryRule, LaunchMode,
    MOST_TRANSFERS, SettingChange,
};
use starport_text::{localize, text, text_later};

#[cfg(test)]
use crate::Ui;
use crate::{apps, window::Window};

type Refresh = Box<dyn Fn(&AppSettings)>;

pub struct SettingsDialog {
    app: App,
    pub dialog: adw::PreferencesDialog,
    rows: Vec<Refresh>,
}

#[derive(Clone, Copy)]
enum Purpose {
    Text,
    Folder,
    Terminal,
}

impl Purpose {
    fn title(self) -> &'static str {
        match self {
            Self::Text => text_later!("Text Editor"),
            Self::Folder => text_later!("Folder Editor"),
            Self::Terminal => text_later!("Terminal"),
        }
    }

    fn chosen(self, settings: &AppSettings) -> Option<&str> {
        match self {
            Self::Text => settings.text_editor.as_deref(),
            Self::Folder => settings.folder_editor.as_deref(),
            Self::Terminal => settings.terminal.as_deref(),
        }
    }

    fn change(self, value: Option<String>) -> SettingChange {
        match self {
            Self::Text => SettingChange::TextEditor { value },
            Self::Folder => SettingChange::FolderEditor { value },
            Self::Terminal => SettingChange::Terminal { value },
        }
    }

    fn usual(self) -> Option<gio::AppInfo> {
        match self {
            Self::Text => apps::usual_text_editor(),
            Self::Folder => apps::usual_folder_editor(),
            Self::Terminal => apps::usual_terminal(),
        }
    }

    fn suggested(self) -> Vec<gio::AppInfo> {
        match self {
            Self::Text => apps::text_editors(),
            Self::Folder => apps::installed_folder_editors(),
            Self::Terminal => apps::installed_terminals(),
        }
    }

    /// What else there is to choose from.
    fn others(self) -> Vec<gio::AppInfo> {
        match self {
            Self::Text | Self::Folder => apps::all(),
            // They do not open files, and nothing else can run a command.
            Self::Terminal => Vec::new(),
        }
    }
}

fn page(name: &str, title: &str, icon: &str) -> adw::PreferencesPage {
    adw::PreferencesPage::builder().name(name).title(title).icon_name(icon).build()
}

fn group(page: &adw::PreferencesPage, title: &str, detail: &str) -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder().title(title).description(detail).build();
    page.add(&group);
    group
}

impl SettingsDialog {
    pub fn present(window: &Rc<Window>) -> Rc<Self> {
        let mut new = Self {
            app: window.ui().app.clone(),
            dialog: adw::PreferencesDialog::builder().search_enabled(true).build(),
            rows: Vec::new(),
        };
        new.add_general();
        new.add_files(window);
        new.add_transfers(window);
        new.refresh();
        new.dialog.present(Some(window.widget()));
        Rc::new(new)
    }

    pub fn refresh(&self) {
        let settings = self.app.settings();
        for row in &self.rows {
            row(&settings);
        }
    }

    fn add_general(&mut self) {
        let page = page("general", &text!("General"), "preferences-system-symbolic");
        let start = group(&page, &text!("Startup"), "");
        self.add_choice(
            &start,
            (&text!("At Login"), ""),
            &[
                (LaunchMode::Never, &text!("Do Not Start")),
                (LaunchMode::Background, &text!("Start in Background")),
                (LaunchMode::Window, &text!("Open a Window")),
            ],
            |settings| settings.launch,
            |value| SettingChange::Launch { value },
        );
        self.add_switch(
            &start,
            (
                &text!("Run in Background"),
                &text!("Keep servers connected after closing all windows"),
            ),
            |settings| settings.stay_in_background,
            |value| SettingChange::StayInBackground { value },
        );
        let list = group(&page, &text!("File List"), "");
        self.add_switch(
            &list,
            (&text!("Folders on Top"), ""),
            |settings| settings.folders_on_top,
            |value| SettingChange::FoldersOnTop { value },
        );
        self.add_switch(
            &list,
            (&text!("Show Hidden Files"), ""),
            |settings| settings.show_hidden_files,
            |value| SettingChange::ShowHiddenFiles { value },
        );
        self.dialog.add(&page);
    }

    fn add_files(&mut self, window: &Rc<Window>) {
        let page = page("files", &text!("Files"), "folder-symbolic");
        let drives = group(&page, &text!("File Manager"), "");
        self.add_choice(
            &drives,
            (&text!("On Connection"), ""),
            &[
                (DriveMode::Mount, &text!("Mount Server")),
                (DriveMode::MountAndOpen, &text!("Mount and Open")),
                (DriveMode::OnRequest, &text!("Do Nothing")),
            ],
            |settings| settings.drives,
            |value| SettingChange::Drives { value },
        );
        let editing = group(&page, &text!("Opening"), "");
        self.add_choice(
            &editing,
            (&text!("Double-Click a File"), ""),
            &[(ClickAction::Download, &text!("Download")), (ClickAction::Open, &text!("Open"))],
            |settings| settings.double_click,
            |value| SettingChange::DoubleClick { value },
        );
        self.add_app(&editing, Purpose::Text, window);
        self.add_app(&editing, Purpose::Folder, window);
        self.add_app(&editing, Purpose::Terminal, window);
        self.dialog.add(&page);
    }

    fn add_transfers(&mut self, window: &Rc<Window>) {
        let page = page("transfers", &text!("Transfers"), "folder-download-symbolic");
        let files = group(&page, &text!("Files"), "");
        self.add_download_folder(&files, window);
        self.add_choice(
            &files,
            (&text!("If a File Exists"), ""),
            &[
                (ConflictRule::Ask, &text!("Ask")),
                (ConflictRule::KeepBoth, &text!("Keep Both")),
                (ConflictRule::Replace, &text!("Replace")),
                (ConflictRule::Skip, &text!("Skip")),
            ],
            |settings| settings.conflicts,
            |value| SettingChange::Conflicts { value },
        );
        let queue = group(&page, &text!("Queue"), "");
        self.add_switch(
            &queue,
            (
                &text!("Resume When Starport Opens"),
                &text!("Unfinished transfers go on by themselves. Otherwise, they are paused."),
            ),
            |settings| settings.resume_transfers,
            |value| SettingChange::ResumeTransfers { value },
        );
        self.add_switch(
            &queue,
            (&text!("Try Again Automatically"), &text!("When the connection to a server is lost")),
            |settings| settings.retry_transfers,
            |value| SettingChange::RetryTransfers { value },
        );
        self.add_number(
            &queue,
            &text!("Transfers at Once"),
            |settings| settings.max_transfers,
            |value| SettingChange::MaxTransfers { value },
        );
        self.add_number(
            &queue,
            &text!("At Once per Server"),
            |settings| settings.max_transfers_per_server,
            |value| SettingChange::MaxTransfersPerServer { value },
        );
        let list = group(&page, &text!("When Finished"), "");
        self.add_choice(
            &list,
            (&text!("Clear Finished Transfers from List"), ""),
            &[
                (ClearRule::Never, &text!("Never")),
                (ClearRule::WhenDone, &text!("Immediately")),
                (ClearRule::AfterFiveMinutes, &text!("After 5 Minutes")),
                (ClearRule::AfterOneHour, &text!("After 1 Hour")),
            ],
            |settings| settings.clear_transfers,
            |value| SettingChange::ClearTransfers { value },
        );
        self.add_choice(
            &list,
            (
                &text!("Keep Finished Transfers"),
                &text!("What is not finished always stays until you remove it."),
            ),
            &[
                (HistoryRule::UntilQuit, &text!("Until Starport Quits")),
                (HistoryRule::OneDay, &text!("For 1 Day")),
                (HistoryRule::OneWeek, &text!("For 1 Week")),
                (HistoryRule::Forever, &text!("Forever")),
            ],
            |settings| settings.transfer_history,
            |value| SettingChange::TransferHistory { value },
        );
        self.add_switch(
            &list,
            (&text!("Background Notifications"), ""),
            |settings| settings.notify_when_done,
            |value| SettingChange::NotifyWhenDone { value },
        );
        self.dialog.add(&page);
    }

    // Rows

    fn add_switch(
        &mut self,
        group: &adw::PreferencesGroup,
        (title, detail): (&str, &str),
        get: fn(&AppSettings) -> bool,
        change: fn(bool) -> SettingChange,
    ) {
        let row = adw::SwitchRow::builder().title(title).subtitle(detail).build();
        row.set_active(get(&self.app.settings()));
        row.connect_active_notify(glib::clone!(
            #[strong(rename_to = app)]
            self.app,
            // This makes no difference if it is only shown.
            move |row| app.change_setting(change(row.is_active()))
        ));
        group.add(&row);
        self.rows.push(Box::new(move |settings| row.set_active(get(settings))));
    }

    fn add_number(
        &mut self,
        group: &adw::PreferencesGroup,
        title: &str,
        get: fn(&AppSettings) -> u32,
        change: fn(u32) -> SettingChange,
    ) {
        let row = adw::SpinRow::with_range(1.0, f64::from(MOST_TRANSFERS), 1.0);
        row.set_title(title);
        row.set_value(get(&self.app.settings()).into());
        row.connect_value_notify(glib::clone!(
            #[strong(rename_to = app)]
            self.app,
            move |row| app.change_setting(change(row.value() as u32))
        ));
        group.add(&row);
        self.rows.push(Box::new(move |settings| row.set_value(get(settings).into())));
    }

    fn add_choice<T: Copy + PartialEq + 'static>(
        &mut self,
        group: &adw::PreferencesGroup,
        (title, detail): (&str, &str),
        choices: &[(T, &str)],
        get: fn(&AppSettings) -> T,
        change: fn(T) -> SettingChange,
    ) {
        let labels: Vec<_> = choices.iter().map(|(_, label)| *label).collect();
        let values: Vec<_> = choices.iter().map(|(value, _)| *value).collect();
        let row = adw::ComboRow::builder()
            .title(title)
            .subtitle(detail)
            .model(&gtk::StringList::new(&labels))
            .build();
        let position = {
            let values = values.clone();
            move |settings: &AppSettings| {
                let value = get(settings);
                values.iter().position(|other| *other == value).unwrap_or_default() as u32
            }
        };
        row.set_selected(position(&self.app.settings()));
        row.connect_selected_notify(glib::clone!(
            #[strong(rename_to = app)]
            self.app,
            move |row| {
                if let Some(value) = values.get(row.selected() as usize) {
                    app.change_setting(change(*value));
                }
            }
        ));
        group.add(&row);
        self.rows.push(Box::new(move |settings| row.set_selected(position(settings))));
    }

    fn add_download_folder(&mut self, group: &adw::PreferencesGroup, window: &Rc<Window>) {
        let row =
            adw::ActionRow::builder().title(text!("Download Folder")).activatable(true).build();
        row.set_subtitle_lines(1);
        let reset = gtk::Button::builder()
            .icon_name("edit-undo-symbolic")
            .tooltip_text(text!("Reset to Default"))
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .build();
        reset.connect_clicked(glib::clone!(
            #[strong(rename_to = app)]
            self.app,
            move |_| app.change_setting(SettingChange::DownloadFolder { value: None })
        ));
        row.add_suffix(&reset);
        row.add_suffix(&gtk::Image::from_icon_name("document-open-symbolic"));
        row.connect_activated(glib::clone!(
            #[strong(rename_to = app)]
            self.app,
            #[weak]
            window,
            move |_| {
                let current = gio::File::for_path(downloads(&app.settings()));
                let dialog = gtk::FileDialog::builder()
                    .title(text!("Download Folder"))
                    .accept_label(text!("_Choose"))
                    .initial_folder(&current)
                    .modal(true)
                    .build();
                let app = app.clone();
                glib::spawn_future_local(async move {
                    let chosen = dialog.select_folder_future(Some(window.widget())).await;
                    let folder = chosen.ok().and_then(|folder| folder.path());
                    if let Some(folder) = folder.as_deref().and_then(Path::to_str) {
                        let value = Some(folder.to_owned());
                        app.change_setting(SettingChange::DownloadFolder { value });
                    }
                });
            }
        ));
        group.add(&row);
        self.rows.push(Box::new(move |settings| {
            let folder = downloads(settings);
            let shown = match folder.strip_prefix(glib::home_dir()) {
                Ok(inside) => Path::new("~").join(inside),
                Err(_) => folder,
            };
            row.set_subtitle(&glib::markup_escape_text(&shown.to_string_lossy()));
            reset.set_visible(settings.download_folder.is_some());
        }));
    }

    fn add_app(&mut self, group: &adw::PreferencesGroup, purpose: Purpose, window: &Rc<Window>) {
        let row =
            adw::ActionRow::builder().title(localize(purpose.title())).activatable(true).build();
        let icon = gtk::Image::new();
        let name = gtk::Label::builder()
            .css_classes(["dim-label"])
            .ellipsize(pango::EllipsizeMode::End)
            .build();
        row.add_suffix(&icon);
        row.add_suffix(&name);
        row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
        row.connect_activated(glib::clone!(
            #[strong(rename_to = app)]
            self.app,
            #[weak(rename_to = dialog)]
            self.dialog,
            move |_| dialog.push_subpage(&chooser(&app, purpose, &dialog))
        ));
        let ui = Rc::downgrade(&window.ui());
        group.add(&row);
        self.rows.push(Box::new(move |_| {
            let Some(ui) = ui.upgrade() else { return };
            let app = match purpose {
                Purpose::Text => ui.editors().text,
                Purpose::Folder => ui.editors().folder,
                Purpose::Terminal => ui.editors().terminal,
            };
            name.set_label(&app.as_ref().map_or(text!("None").into(), |app| app.display_name()));
            icon.set_visible(app.is_some());
            if let Some(symbol) = app.and_then(|app| app.icon()) {
                icon.set_from_gicon(&symbol);
            }
        }));
    }
}

fn chooser(app: &App, purpose: Purpose, dialog: &adw::PreferencesDialog) -> adw::NavigationPage {
    let settings = app.settings();
    let chosen = purpose.chosen(&settings).filter(|id| apps::find(id).is_some());
    let first = gtk::CheckButton::new();
    let row = |info: Option<&gio::AppInfo>| {
        let id = info.and_then(|info| info.id());
        let (title, detail) = match info {
            Some(info) => (info.display_name(), "".into()),
            None => (
                text!("Automatic").into(),
                purpose
                    .usual()
                    .map_or(text!("No suitable app is installed").into(), |app| app.display_name()),
            ),
        };
        let row = adw::ActionRow::builder()
            .title(glib::markup_escape_text(&title))
            .subtitle(glib::markup_escape_text(&detail))
            .build();
        let check = if info.is_none() { first.clone() } else { gtk::CheckButton::new() };
        check.set_valign(gtk::Align::Center);
        if info.is_some() {
            check.set_group(Some(&first));
        }
        check.set_active(id.as_deref() == chosen);
        if let Some(info) = info {
            let icon = gtk::Image::builder().pixel_size(32).build();
            match info.icon() {
                Some(symbol) => icon.set_from_gicon(&symbol),
                None => icon.set_icon_name(Some("application-x-executable")),
            }
            row.add_prefix(&icon);
        }
        row.add_prefix(&check);
        row.set_activatable_widget(Some(&check));
        check.connect_active_notify(glib::clone!(
            #[strong]
            app,
            #[weak]
            dialog,
            move |check| {
                if check.is_active() {
                    app.change_setting(purpose.change(id.as_ref().map(ToString::to_string)));
                    dialog.pop_subpage();
                }
            }
        ));
        row
    };

    let content = adw::PreferencesPage::new();
    let main = adw::PreferencesGroup::new();
    main.add(&row(None));
    let suggested = purpose.suggested();
    for info in &suggested {
        main.add(&row(Some(info)));
    }
    content.add(&main);
    let others: Vec<_> = purpose
        .others()
        .into_iter()
        .filter(|info| suggested.iter().all(|known| known.id() != info.id()))
        .collect();
    if !others.is_empty() {
        let group = adw::PreferencesGroup::builder().title(text!("Other Apps")).build();
        for info in &others {
            group.add(&row(Some(info)));
        }
        content.add(&group);
    }
    let view = adw::ToolbarView::builder().content(&content).build();
    view.add_top_bar(&adw::HeaderBar::new());
    adw::NavigationPage::new(&view, localize(purpose.title()))
}

/// Where downloads go if the user does not say otherwise at that moment.
pub fn downloads(settings: &AppSettings) -> std::path::PathBuf {
    // It may be gone, such as one on a disk that is not plugged in.
    if let Some(folder) = settings.download_folder.as_ref().map(std::path::PathBuf::from)
        && folder.is_dir()
    {
        return folder;
    }
    glib::user_special_dir(glib::UserDirectory::Downloads)
        .unwrap_or_else(|| glib::home_dir().join("Downloads"))
}

#[cfg(test)]
pub(crate) fn test_settings(ui: &Rc<Ui>) {
    let window = ui.open_window();
    let settings = SettingsDialog::present(&window);
    ui.app.change_setting(SettingChange::Launch { value: LaunchMode::Background });
    settings.refresh();
    // Showing what is set must not set anything.
    let expected = AppSettings {
        launch: LaunchMode::Background,
        stay_in_background: true,
        ..Default::default()
    };
    assert_eq!(ui.app.settings(), expected);
    settings.dialog.force_close();
    window.widget().destroy();
}
