//! Starport for Linux, with GTK and libadwaita. What it does is in `starport-app`; this is how it looks.

mod apps;
mod bookmarks;
mod bridge;
mod connect;
mod drives;
mod files;
mod hashes;
mod icons;
mod kinds;
mod page;
mod permissions;
mod presence;
mod properties;
mod questions;
mod settings;
mod sync;
mod through;
mod transfers;
mod tunnels;
mod window;

use std::{
    cell::{Cell, RefCell},
    ops::ControlFlow,
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use adw::prelude::*;
use gtk::{gdk, gio, glib};
use starport_app::{
    App, BACKGROUND, Change, Connection, DriveNote, FileItem, Keyring, Status, TrayAction,
};
use starport_core::{Error, ErrorKind, RemotePath};
use starport_text::text;
use tokio::signal::unix::{SignalKind, signal};
use tracing_subscriber::EnvFilter;

use crate::{
    apps::Editors,
    bridge::{Bridge, Message},
    page::Page,
    settings::SettingsDialog,
    window::Window,
};

const ID: &str = "com.dangeredwolf.starport";
/// How long tunnels may take to close when the app ends.
const STOPPING: Duration = Duration::from_secs(5);

pub struct Ui {
    pub gtk: adw::Application,
    pub app: App,
    windows: RefCell<Vec<Rc<Window>>>,
    syncs: RefCell<Vec<Rc<sync::SyncDialog>>>,
    /// What is in the tabs of all windows, as tabs can be moved between them.
    pages: RefCell<Vec<Rc<Page>>>,
    /// What is being dragged from one of our windows, to be moved within the server, or copied to another.
    pub dragged: RefCell<Option<Dragged>>,
    inhibitor: Cell<Option<u32>>,
    settings: RefCell<Option<Rc<SettingsDialog>>>,
    editors: RefCell<Option<Editors>>,
    apps: RefCell<Option<gio::AppInfoMonitor>>,
    /// Keeps us running without a window.
    background: RefCell<Option<gio::ApplicationHoldGuard>>,
}

pub struct Dragged {
    pub connection: Arc<Connection>,
    pub files: Vec<(RemotePath, FileItem)>,
}

fn main() -> glib::ExitCode {
    starport_text::set_languages_from_environment();
    // FUSE mentions everything that we do not support, and that the system copes without.
    let filter = EnvFilter::try_from_env("STARPORT_LOG")
        .unwrap_or_else(|_| EnvFilter::new("warn,fuser=error"));
    tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).init();

    let gtk = adw::Application::builder().application_id(ID).build();
    // To try things out without touching one's own settings, or the instance that is running.
    let settings = std::env::var_os("STARPORT_SETTINGS").map(PathBuf::from);
    if settings.is_some() {
        gtk.set_flags(gio::ApplicationFlags::NON_UNIQUE);
    }
    let is_background = Rc::new(Cell::new(false));
    understand_options(&gtk, &is_background);
    let ui: Rc<RefCell<Option<Rc<Ui>>>> = Rc::default();
    gtk.connect_startup(glib::clone!(
        #[strong]
        ui,
        move |gtk| {
            let folder = settings.clone().unwrap_or_else(|| glib::user_data_dir().join("starport"));
            let start = settings.clone().unwrap_or_else(glib::user_config_dir).join("autostart");
            let new = Ui::new(gtk, folder);
            // What we run as may be inside of an AppImage, which is somewhere else each time.
            let program = std::env::var_os("APPIMAGE").map(PathBuf::from);
            if let Some(program) = program.or_else(|| std::env::current_exe().ok()) {
                new.app.manage_autostart(start, program, ID);
            }
            new.stay_in_background();
            // File managers list what is mounted here.
            new.app.start_drives(glib::home_dir().join("Starport"));
            new.app.start_wanted_tunnels();
            ui.replace(Some(new));
        }
    ));
    gtk.connect_activate(glib::clone!(
        #[strong]
        ui,
        move |_| {
            if let Some(ui) = &*ui.borrow() {
                // Only the first time, and only if there is a way to get at it.
                if !is_background.take() || !ui.app.settings().stay_in_background {
                    ui.open_window();
                }
            }
        }
    ));
    gtk.connect_shutdown(move |gtk| {
        if let Some(ui) = ui.take() {
            // Putting drives away can take a moment, and nobody should have to look at that.
            for window in gtk.windows() {
                window.set_visible(false);
            }
            let app = ui.app.clone();
            let transfers = starport_app::run(async move {
                app.stop_transfers().await;
                Ok(())
            });
            ui.app.withdraw_offers();
            let context = glib::MainContext::default();
            let _ = context.block_on(ui.app.stop_drives());
            // The system closes their ports anyway, if a server takes too long.
            let stopping = glib::future_with_timeout(STOPPING, ui.app.stop_tunnels());
            let _ = context.block_on(stopping);
            let _ = context.block_on(transfers);
        }
    });
    gtk.run()
}

/// `--background` starts without a window, which is for when the user logs in.
fn understand_options(gtk: &adw::Application, is_background: &Rc<Cell<bool>>) {
    let name = BACKGROUND.trim_start_matches('-');
    let (flags, kind) = (glib::OptionFlags::NONE, glib::OptionArg::None);
    gtk.add_main_option(name, 0.into(), flags, kind, &text!("Start without a window"), None);
    gtk.connect_handle_local_options(glib::clone!(
        #[strong]
        is_background,
        move |gtk, options| {
            if options.contains(name) {
                // If we are running already, there is nothing to do.
                if gtk.register(gio::Cancellable::NONE).is_ok() && gtk.is_remote() {
                    return ControlFlow::Break(glib::ExitCode::SUCCESS);
                }
                is_background.set(true);
            }
            ControlFlow::Continue(())
        }
    ));
}

impl Ui {
    fn new(gtk: &adw::Application, folder: PathBuf) -> Rc<Self> {
        let (bridge, mut messages) = Bridge::new();
        let ssh_config = std::env::var_os("STARPORT_SSH_CONFIG").map(PathBuf::from);
        let app = App::new(folder, ssh_config, Arc::new(Keyring::default()), Arc::new(bridge));
        let ui = Rc::new(Self {
            gtk: gtk.clone(),
            app,
            windows: RefCell::default(),
            syncs: RefCell::default(),
            pages: RefCell::default(),
            dragged: RefCell::default(),
            inhibitor: Cell::default(),
            settings: RefCell::default(),
            editors: RefCell::default(),
            apps: RefCell::default(),
            background: RefCell::default(),
        });
        style();
        window::set_shortcuts(gtk);
        ui.add_actions();
        let weak = Rc::downgrade(&ui);
        glib::spawn_future_local(async move {
            while let Some(message) = messages.recv().await {
                let Some(ui) = weak.upgrade() else { return };
                ui.receive(message);
            }
        });
        ui.watch_network();
        ui.watch_apps();
        ui.quit_when_told();
        ui
    }

    pub fn open_window(self: &Rc<Self>) -> Rc<Window> {
        let window = self.add_window();
        window.new_tab(true);
        window
    }

    /// Without any tabs yet.
    pub fn add_window(self: &Rc<Self>) -> Rc<Window> {
        let window = Window::new(self);
        self.windows.borrow_mut().push(window.clone());
        window.present();
        window
    }

    /// What is shown by this widget, which is in a tab.
    pub fn page(&self, widget: &gtk::Widget) -> Option<Rc<Page>> {
        self.pages.borrow().iter().find(|page| page.widget == *widget).cloned()
    }

    pub fn add_page(&self, page: Rc<Page>) {
        self.pages.borrow_mut().push(page);
    }

    pub fn remove_page(&self, widget: &gtk::Widget) {
        if let Some(page) = self.page(widget) {
            self.pages.borrow_mut().retain(|other| !Rc::ptr_eq(other, &page));
            page.dispose();
        }
    }

    pub fn closed(&self, window: &Rc<Window>) {
        self.windows.borrow_mut().retain(|other| !Rc::ptr_eq(other, window));
    }

    pub fn is_last(&self) -> bool {
        self.windows.borrow().len() == 1
    }

    fn syncs_changed(&self, change: Change) {
        for window in self.windows.borrow().iter() {
            window.changed(&change);
        }
    }

    fn receive(self: &Rc<Self>, message: Message) {
        match message {
            Message::Changed(change) => {
                if let Change::Transfers | Change::Drives = change {
                    self.stay_awake();
                }
                if let Change::Settings = change {
                    self.settings_changed();
                }
                let windows = self.windows.borrow().clone();
                for window in windows {
                    window.changed(&change);
                }
                match change {
                    Change::Failed(transfer) => {
                        if self.app.settings().notify_when_done {
                            self.notify(&starport_app::status(&transfer));
                        }
                        if let Some(window) = self.existing_window_for(transfer.server().id) {
                            let connection = transfer
                                .connection()
                                .filter(|c| c.can_elevate() && !transfer.denied().is_empty());
                            let page = connection.and_then(|c| window.page_using(&c));
                            match page {
                                Some(page) => page.offer_sudo(&transfer),
                                None => window.transfer_failed(&transfer),
                            }
                        }
                    }
                    Change::Finished(transfer) => self.notify(&starport_app::status(&transfer)),
                    Change::DriveNews(note) => self.tell(&note),
                    Change::Mounted(connection) => {
                        // Not if it was only for something that goes on in the background.
                        let window = self.existing_window_for(connection.server().id);
                        if let Some(window) = window.filter(|w| w.shows(connection.server().id)) {
                            window.at_start(connection, |window, folder, connection| {
                                drives::reveal(window, Vec::new(), folder, connection);
                            });
                        }
                    }
                    Change::Tray(action) => self.tray_clicked(action),
                    _ => {}
                }
            }
            Message::Secret(question, reply) => {
                let window = self.window_for(question.server.id);
                glib::spawn_future_local(questions::secret(window, question, reply));
            }
            Message::Choose(question, reply) => {
                let window = self.window_for(question.server.id);
                glib::spawn_future_local(questions::choose(window, question, reply));
            }
            // The dialog for that is not ours.
            Message::Presence(reply) => {
                glib::spawn_future_local(presence::confirm(reply));
            }
        }
    }

    /// The user is probably using another app when something happens to a file on a drive.
    fn tell(self: &Rc<Self>, note: &DriveNote) {
        self.notify(&note.status);
        if let Some(window) = self.existing_window_for(note.connection().server().id) {
            window.drive_news(note);
        }
    }

    /// Unless the user is looking at us anyway.
    fn notify(&self, status: &Status) {
        if self.gtk.active_window().is_none_or(|window| !window.is_active()) {
            let notification = gio::Notification::new(&status.title);
            notification.set_body(Some(&status.detail));
            notification.set_default_action("app.present");
            self.gtk.send_notification(None, &notification);
        }
    }

    /// Where to ask something about a server: where the user is looking at it, if possible.
    fn window_for(self: &Rc<Self>, server: uuid::Uuid) -> Rc<Window> {
        self.existing_window_for(server).unwrap_or_else(|| self.open_window())
    }

    fn existing_window_for(&self, server: uuid::Uuid) -> Option<Rc<Window>> {
        let windows = self.windows.borrow().clone();
        let by = |is_right: &dyn Fn(&Rc<Window>) -> bool| {
            windows.iter().find(|window| is_right(window)).cloned()
        };
        by(&|window| window.is_active() && window.shows(server))
            .or_else(|| by(&|window| window.shows(server)))
            .or_else(|| by(&|window| window.is_active()))
            .or_else(|| windows.first().cloned())
    }

    /// The one that is used, or a new one if there is none.
    fn some_window(self: &Rc<Self>) -> Rc<Window> {
        let windows = self.windows.borrow().clone();
        let active = windows.iter().find(|window| window.is_active()).or(windows.first());
        active.cloned().unwrap_or_else(|| self.open_window())
    }

    // Settings

    fn show_settings(self: &Rc<Self>) {
        let shown = self.settings.borrow().clone();
        // It is gone as well if its window is.
        if let Some(settings) = shown.filter(|settings| settings.dialog.is_mapped()) {
            if let Some(window) = settings.dialog.root().and_downcast::<gtk::Window>() {
                window.present();
            }
            return;
        }
        let window = self.some_window();
        window.present();
        let settings = SettingsDialog::present(&window);
        settings.dialog.connect_closed(glib::clone!(
            #[weak(rename_to = ui)]
            self,
            move |_| {
                ui.settings.take();
            }
        ));
        self.settings.replace(Some(settings));
    }

    fn settings_changed(&self) {
        self.editors.take();
        self.stay_in_background();
        if let Some(settings) = &*self.settings.borrow() {
            settings.refresh();
        }
    }

    /// If the user wants that, we go on without windows.
    fn stay_in_background(&self) {
        let is_wanted = self.app.settings().stay_in_background;
        self.app.show_tray(is_wanted, ID);
        let guard = is_wanted.then(|| self.gtk.hold());
        self.background.replace(guard);
    }

    pub fn editors(&self) -> Editors {
        let mut editors = self.editors.borrow_mut();
        editors.get_or_insert_with(|| Editors::find(&self.app.settings())).clone()
    }

    /// Editors come and go.
    fn watch_apps(self: &Rc<Self>) {
        let monitor = gio::AppInfoMonitor::get();
        monitor.connect_changed(glib::clone!(
            #[weak(rename_to = ui)]
            self,
            move |_| {
                ui.editors.take();
                let windows = ui.windows.borrow().clone();
                for window in windows {
                    window.show_editors();
                }
            }
        ));
        // It only tells us while there is somebody who has it.
        self.apps.replace(Some(monitor));
    }

    fn tray_clicked(self: &Rc<Self>, action: TrayAction) {
        match action {
            TrayAction::Open => self.some_window().present(),
            TrayAction::Settings => self.show_settings(),
            TrayAction::Quit => self.quit(),
            TrayAction::Server(id) => {
                let Some(server) = self.app.server(id) else { return };
                let window = self.window_for(id);
                window.show_server(server);
                window.present();
            }
        }
    }

    fn add_actions(self: &Rc<Self>) {
        let add = |name: &str, run: fn(&Rc<Self>)| {
            let action = gio::SimpleAction::new(name, None);
            let weak = Rc::downgrade(self);
            action.connect_activate(move |_, _| {
                if let Some(ui) = weak.upgrade() {
                    run(&ui);
                }
            });
            self.gtk.add_action(&action);
        };
        add("new-window", |ui| {
            ui.open_window();
        });
        add("present", |ui| ui.some_window().present());
        add("settings", Self::show_settings);
        add("quit", Self::quit);
        add("about", |ui| {
            let about = adw::AboutDialog::builder()
                .application_name("Starport")
                .application_icon(ID)
                .version(env!("CARGO_PKG_VERSION"))
                .comments(text!("Files on other computers"))
                .license_type(gtk::License::Gpl30Only)
                .build();
            about.present(ui.gtk.active_window().as_ref());
        });
    }

    fn quit(self: &Rc<Self>) {
        let Some(warning) = self.app.quit_warning() else {
            self.gtk.quit();
            return;
        };
        let window = self.some_window();
        window.present();
        let gtk = self.gtk.clone();
        glib::spawn_future_local(async move {
            if window.confirm_quit(&warning).await {
                gtk.quit();
            }
        });
    }

    fn stay_awake(&self) {
        let is_busy = self.app.is_transferring() || self.app.is_sending() || self.app.is_syncing();
        match (is_busy, self.inhibitor.take()) {
            (true, None) => {
                let flags =
                    gtk::ApplicationInhibitFlags::SUSPEND | gtk::ApplicationInhibitFlags::LOGOUT;
                let window = self.gtk.active_window();
                let id =
                    self.gtk.inhibit(window.as_ref(), flags, Some(&text!("Transferring files")));
                self.inhibitor.set((id != 0).then_some(id));
            }
            (false, Some(id)) => self.gtk.uninhibit(id),
            (_, inhibitor) => self.inhibitor.set(inhibitor),
        }
    }

    /// So that nothing stays behind when the session ends.
    fn quit_when_told(&self) {
        // With `nohup`, the terminal is no reason to quit. Has to be known before we listen.
        let outlives_terminal = ignores_hangup();
        let told = starport_app::run(async move {
            let on = |kind| {
                signal(kind).map_err(|error| Error::new(ErrorKind::LocalIo, error.to_string()))
            };
            let mut terminate = on(SignalKind::terminate())?;
            let mut interrupt = on(SignalKind::interrupt())?;
            let mut hangup = on(SignalKind::hangup())?;
            tokio::select! {
                _ = terminate.recv() => {}
                _ = interrupt.recv() => {}
                _ = hangup.recv(), if !outlives_terminal => {}
            }
            Ok(())
        });
        let gtk = self.gtk.clone();
        glib::spawn_future_local(async move {
            if told.await.is_ok() {
                gtk.quit();
            }
        });
    }

    /// Dead connections look fine until used, and then take time to be noticed. So replace them when
    /// there is reason to think that they are dead.
    fn watch_network(self: &Rc<Self>) {
        let pending: Rc<Cell<Option<glib::SourceId>>> = Rc::default();
        let weak = Rc::downgrade(self);
        gio::NetworkMonitor::default().connect_network_changed(move |_, _| {
            // Comes several times in a row, for each part that changes.
            if let Some(source) = pending.take() {
                source.remove();
            }
            let (weak, done) = (weak.clone(), pending.clone());
            let source = glib::timeout_add_local_once(Duration::from_millis(500), move || {
                done.set(None);
                if let Some(ui) = weak.upgrade() {
                    ui.app.network_changed();
                }
            });
            pending.set(Some(source));
        });
    }
}

/// Whether whoever has started us wants us to stay when the terminal is closed.
fn ignores_hangup() -> bool {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let ignored = status.lines().find_map(|line| line.strip_prefix("SigIgn:"));
    // There is one bit for each signal, and this is the first one.
    ignored.and_then(|bits| u64::from_str_radix(bits.trim(), 16).ok()).is_some_and(|b| b & 1 != 0)
}

fn style() {
    let css = gtk::CssProvider::new();
    css.load_from_string(include_str!("style.css"));
    if let Some(display) = gdk::Display::default() {
        gtk::style_context_add_provider_for_display(
            &display,
            &css,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs all GTK tests on one thread so parallel test threads never race on GTK.
    #[test]
    fn ui_behaviors() {
        if adw::init().is_err() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("starport-gtk-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let app = adw::Application::builder().flags(gio::ApplicationFlags::NON_UNIQUE).build();
        app.register(gio::Cancellable::NONE).expect("register test application");
        let ui = Ui::new(&app, dir.clone());
        icons::test_icons();
        connect::test_address_input(&ui.app);
        connect::test_icon(&ui.app);
        bookmarks::test_import(&ui.app, &dir);
        tunnels::test_tunnels(&ui.app);
        sync::test_dialog(&ui, &dir);
        window::test_window_behaviors(&ui);
        transfers::test_waiting_transfers(&ui);
        permissions::test_boxes_and_number_agree();
        hashes::test_dialog();
        properties::test_sizes_are_shown();
        settings::test_settings(&ui);
        let main = glib::MainContext::default();
        while main.pending() {
            main.iteration(false);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
