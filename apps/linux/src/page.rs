//! What is in a tab: the files in a folder, the path below them, or a message in their place.

use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
    sync::Arc,
    time::Duration,
};

use adw::prelude::*;
use gtk::{gio, glib, pango};
use starport_app::{
    Change, Connection, FileItem, History, Location, SavedServer, Transfer, bytes, display_name,
    doing, failure, name_or_count, number, run,
};
use starport_core::{EntryKind, Error, ErrorKind, RemotePath, vault};
use starport_text::{plural, text};

use crate::{files::FileList, window::Window};

enum State {
    /// No server chosen.
    Empty,
    Loading,
    Ready,
    Failed(Error),
}

pub struct Page {
    /// Tabs can be moved to other windows.
    window: RefCell<Weak<Window>>,
    pub widget: gtk::Box,
    pub files: Rc<FileList>,
    /// What a search has left out.
    left_out: adw::Banner,
    content: gtk::Stack,
    message: adw::StatusPage,
    message_button: gtk::Button,
    /// What is going on, when it takes long enough to wonder.
    loading: gtk::Label,
    path: gtk::Box,
    path_scroller: gtk::ScrolledWindow,
    count: gtk::Label,
    spinner: gtk::Spinner,
    history: RefCell<History>,
    connection: RefCell<Option<Arc<Connection>>>,
    state: RefCell<State>,
    /// Also true while a listing that is already shown is being updated.
    is_loading: Cell<bool>,
    task: RefCell<Option<glib::JoinHandle<()>>>,
    /// Held while the user is asked whether to enter sudo mode, as one answer is enough for everything
    /// that was refused at the same time.
    entering: tokio::sync::Mutex<()>,
}

impl Page {
    pub fn new(window: Weak<Window>, menu: &gio::Menu) -> Rc<Self> {
        let page = Rc::new_cyclic(|page| Self {
            window: RefCell::new(window),
            widget: gtk::Box::new(gtk::Orientation::Vertical, 0),
            files: FileList::new(page.clone(), menu),
            left_out: adw::Banner::new(""),
            content: gtk::Stack::new(),
            message: adw::StatusPage::builder().vexpand(true).build(),
            message_button: gtk::Button::builder()
                .halign(gtk::Align::Center)
                .use_underline(true)
                .css_classes(["pill"])
                .build(),
            loading: gtk::Label::builder().wrap(true).justify(gtk::Justification::Center).build(),
            path: gtk::Box::new(gtk::Orientation::Horizontal, 0),
            path_scroller: gtk::ScrolledWindow::builder()
                .hscrollbar_policy(gtk::PolicyType::External)
                .vscrollbar_policy(gtk::PolicyType::Never)
                .hexpand(true)
                .build(),
            count: gtk::Label::builder()
                .ellipsize(pango::EllipsizeMode::End)
                .css_classes(["dim-label", "caption", "numeric"])
                .build(),
            spinner: gtk::Spinner::new(),
            history: RefCell::default(),
            connection: RefCell::default(),
            state: RefCell::new(State::Empty),
            is_loading: Cell::default(),
            task: RefCell::default(),
            entering: tokio::sync::Mutex::default(),
        });
        page.arrange();
        page.settings_changed();
        page.changed();
        page
    }

    fn arrange(self: &Rc<Self>) {
        let loading = gtk::Box::new(gtk::Orientation::Vertical, 18);
        loading.set_valign(gtk::Align::Center);
        loading.append(&gtk::Spinner::builder().spinning(true).height_request(32).build());
        loading.append(&self.loading);
        let cancel = gtk::Button::builder().label(text!("Cancel")).css_classes(["pill"]).build();
        cancel.set_halign(gtk::Align::Center);
        cancel.set_action_name(Some("win.stop"));
        loading.append(&cancel);
        self.message.set_child(Some(&self.message_button));
        self.content.add_named(&self.files.scroller, Some("files"));
        self.content.add_named(&self.message, Some("message"));
        self.content.add_named(&loading, Some("loading"));
        self.content.add_named(&gtk::Box::new(gtk::Orientation::Vertical, 0), Some("nothing"));
        self.content.set_vexpand(true);

        self.path_scroller.set_child(Some(&self.path));
        // Where we are matters more than where that is.
        self.path_scroller.hadjustment().connect_changed(|adjustment| {
            adjustment.set_value(adjustment.upper() - adjustment.page_size());
        });
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        bar.add_css_class("path-bar");
        bar.append(&self.path_scroller);
        bar.append(&self.spinner);
        bar.append(&self.count);
        self.widget.append(&self.left_out);
        self.widget.append(&self.content);
        self.widget.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        self.widget.append(&bar);

        let columns = gio::SimpleActionGroup::new();
        self.files.column_actions(&columns);
        self.widget.insert_action_group("files", Some(&columns));

        self.left_out.set_use_markup(false);
        self.left_out.connect_button_clicked(glib::clone!(
            #[weak(rename_to = page)]
            self,
            move |_| match page.can_search_with_sudo() {
                true => page.ask_for_sudo_to(Some(text!("Searching all folders"))),
                false => page.files.search_again(),
            }
        ));
        self.message_button.connect_clicked(glib::clone!(
            #[weak(rename_to = page)]
            self,
            move |_| {
                let is_empty = matches!(*page.state.borrow(), State::Empty);
                match page.window() {
                    Some(window) if is_empty => window.connect_to_server(),
                    _ if page.can_retry_with_sudo() => page.ask_for_sudo(),
                    _ => page.reload(),
                }
            }
        ));
    }

    /// Says it if a search did not get everywhere, and offers to do something about it.
    fn show_left_out(&self) {
        let state = self.files.search_state().filter(|_| self.is_ready());
        let failure = state
            .as_ref()
            .and_then(|s| s.error.as_ref())
            .filter(|e| e.kind != ErrorKind::Cancelled);
        let missed = state.as_ref().map_or(0, |state| state.missed);
        if let Some(error) = failure {
            self.left_out.set_title(&text!("The search was interrupted: {error}"));
            self.left_out.set_button_label(Some(&text!("_Try Again")));
        } else if missed > 0 {
            let can_elevate = self.can_search_with_sudo();
            let count = number(missed as u64);
            self.left_out.set_title(&plural!(
                missed,
                "{count} folder couldn't be searched",
                "{count} folders couldn't be searched"
            ));
            let label = can_elevate.then(|| text!("_Enter Sudo Mode…"));
            self.left_out.set_button_label(label.as_deref());
        }
        self.left_out.set_revealed(failure.is_some() || missed > 0);
    }

    fn can_search_with_sudo(&self) -> bool {
        self.files.search_state().is_some_and(|state| state.was_denied && state.error.is_none())
            && self.connection.borrow().as_ref().is_some_and(|c| c.can_elevate())
    }

    /// Called when the tab is closed.
    pub fn dispose(&self) {
        self.abandon();
        if let Some(connection) = self.connection.take() {
            connection.leave_sudo();
        }
        self.files.dispose();
    }

    pub fn window(&self) -> Option<Rc<Window>> {
        self.window.borrow().upgrade()
    }

    pub fn moved_to(&self, window: &Rc<Window>) {
        self.window.replace(Rc::downgrade(window));
    }

    pub fn server(&self) -> Option<SavedServer> {
        let stored = self.history.borrow().current()?.server.clone();
        let current = self.window().and_then(|window| {
            let app = &window.ui().app;
            app.server(stored.id).or_else(|| app.connection(stored.id).map(|c| c.server()))
        });
        Some(current.unwrap_or(stored))
    }

    pub fn folder(&self) -> Option<RemotePath> {
        self.history.borrow().folder().cloned()
    }

    pub fn is_empty(&self) -> bool {
        matches!(*self.state.borrow(), State::Empty)
    }

    pub fn is_ready(&self) -> bool {
        matches!(*self.state.borrow(), State::Ready)
    }

    pub fn is_busy(&self) -> bool {
        self.is_loading.get()
    }

    /// The folder, and the server it is on.
    pub fn title(&self) -> (String, String) {
        if self.is_empty() {
            return ("Starport".into(), String::new());
        }
        let Some(server) = self.server() else { return ("Starport".into(), String::new()) };
        let server = server.title().to_owned();
        match self.folder() {
            Some(folder) if folder.file_name().is_some() => (display_name(&folder), server),
            _ => (server, String::new()),
        }
    }

    pub fn offers_sudo(&self) -> bool {
        self.connection.borrow().as_ref().is_some_and(|c| c.offers_sudo())
    }

    fn can_retry_with_sudo(&self) -> bool {
        self.connection.borrow().as_ref().is_some_and(|c| c.can_elevate())
            && matches!(&*self.state.borrow(), State::Failed(e) if e.kind == ErrorKind::PermissionDenied)
    }

    pub fn is_elevated(&self) -> bool {
        self.connection.borrow().as_ref().is_some_and(|c| c.sudo().is_some())
    }

    fn is_on(&self, connection: &Arc<Connection>) -> bool {
        self.connection.borrow().as_ref().is_some_and(|c| Arc::ptr_eq(c, connection))
    }

    /// The connection for doing as root what `ordinary` was not permitted to, if that is what this uses.
    fn elevated(&self, ordinary: &Arc<Connection>) -> Option<Arc<Connection>> {
        let current = self.connection.borrow().clone()?;
        current.sudo().is_some_and(|c| Arc::ptr_eq(c, ordinary)).then_some(current)
    }

    /// Whether this shows the server that `ordinary` leads to, as root or not.
    pub fn uses(&self, ordinary: &Arc<Connection>) -> bool {
        self.is_on(ordinary) || self.elevated(ordinary).is_some()
    }

    /// Asks to enter sudo mode, which this tab then stays in, and returns the connection of that, or `None`
    /// if the user does not want to. Does not ask if that was done already. `task` is what the user has no
    /// permission for, such as “Deleting this”.
    pub async fn enter_sudo(
        self: &Rc<Self>,
        ordinary: &Arc<Connection>,
        task: Option<&str>,
    ) -> starport_core::Result<Option<Arc<Connection>>> {
        let (_guard, was_asked) = match self.entering.try_lock() {
            Ok(guard) => (guard, false),
            Err(_) => (self.entering.lock().await, true),
        };
        if let Some(elevated) = self.elevated(ordinary) {
            return Ok(Some(elevated));
        }
        let Some(window) = self.window().filter(|_| !was_asked && self.is_on(ordinary)) else {
            return Ok(None);
        };
        let answer = crate::questions::sudo(&window, ordinary.clone(), task).await?;
        let Some(elevated) = answer else { return Ok(None) };
        // The user may have gone elsewhere in the meantime.
        if !self.is_on(ordinary) {
            elevated.end_sudo();
            return Ok(None);
        }
        self.connection.replace(Some(elevated.clone()));
        if self.is_ready() {
            self.files.go_on(&elevated);
            self.refresh();
        } else {
            self.load(false, None);
        }
        self.watch_sudo(&elevated);
        Ok(Some(elevated))
    }

    /// Nobody should be root forever just because they forgot about it.
    fn watch_sudo(self: &Rc<Self>, elevated: &Arc<Connection>) {
        let (page, elevated) = (Rc::downgrade(self), Arc::downgrade(elevated));
        glib::spawn_future_local(async move {
            loop {
                glib::timeout_future_seconds(15).await;
                let (Some(page), Some(elevated)) = (page.upgrade(), elevated.upgrade()) else {
                    return;
                };
                if !page.is_on(&elevated) {
                    return;
                }
                if elevated.is_sudo_over() {
                    page.exit_sudo();
                    return;
                }
            }
        });
    }

    pub fn ask_for_sudo(self: &Rc<Self>) {
        self.ask_for_sudo_to(None);
    }

    fn ask_for_sudo_to(self: &Rc<Self>, task: Option<String>) {
        let Some(ordinary) = self.connection.borrow().clone() else { return };
        let page = self.clone();
        glib::spawn_future_local(async move {
            if let Err(error) = page.enter_sudo(&ordinary, task.as_deref()).await {
                page.complain_about_sudo(&error);
            }
        });
    }

    fn complain_about_sudo(&self, error: &Error) {
        if let Some(window) = self.window().filter(|_| error.kind != ErrorKind::Cancelled) {
            crate::questions::complain(&window, &text!("Couldn't Enter Sudo Mode"), &error.message);
        }
    }

    pub fn exit_sudo(self: &Rc<Self>) {
        let Some(current) = self.connection.borrow().clone() else { return };
        let Some(ordinary) = current.sudo() else { return };
        self.connection.replace(Some(ordinary.clone()));
        current.leave_sudo();
        if let Some(window) = self.window() {
            window.end_search(self);
        }
        self.files.clear();
        self.load(false, None);
    }

    /// Asks to enter sudo mode for what the server did not permit, and then goes on with that.
    pub fn offer_sudo(self: &Rc<Self>, transfer: &Arc<Transfer>) {
        let (page, transfer) = (self.clone(), transfer.clone());
        let Some(connection) = transfer.connection() else { return };
        glib::spawn_future_local(async move {
            let task = denied_task(&transfer);
            match page.enter_sudo(&connection, Some(&task)).await {
                Ok(Some(elevated)) => {
                    if let Some(window) = page.window() {
                        window.ui().app.redo_denied(&transfer, &elevated);
                    }
                }
                Ok(None) => {}
                Err(error) => page.complain_about_sudo(&error),
            }
        });
    }

    // Going places

    pub fn can_go_back(&self) -> bool {
        self.history.borrow().can_go_back()
    }

    pub fn can_go_forward(&self) -> bool {
        self.history.borrow().can_go_forward()
    }

    pub fn can_go_up(&self) -> bool {
        !self.is_empty() && self.history.borrow().can_go_up()
    }

    pub fn open(self: &Rc<Self>, server: SavedServer, folder: Option<RemotePath>) {
        self.history.borrow_mut().visit(Location { server, folder });
        self.go(None);
    }

    pub fn open_folder(self: &Rc<Self>, folder: RemotePath, select: Option<Vec<u8>>) {
        let Some(server) = self.server() else { return };
        if self.folder().as_ref() == Some(&folder) {
            return;
        }
        self.history.borrow_mut().visit(Location { server, folder: Some(folder) });
        self.go(select);
    }

    pub fn go_back(self: &Rc<Self>) {
        if self.can_go_back() {
            let left = self.history.borrow_mut().go_back();
            self.go(left);
        }
    }

    pub fn go_forward(self: &Rc<Self>) {
        if self.can_go_forward() {
            let left = self.history.borrow_mut().go_forward();
            self.go(left);
        }
    }

    pub fn go_up(self: &Rc<Self>) {
        if let Some(folder) = self.folder().filter(|_| self.can_go_up()) {
            self.open_folder(folder.parent(), folder.file_name().map(Into::into));
        }
    }

    /// The one that is shown, unless it is locked.
    fn open_vault(&self) -> Option<(Arc<Connection>, RemotePath)> {
        let connection = self.connection.borrow().clone()?;
        let vault = connection.open_vault(&self.folder()?)?;
        Some((connection, vault))
    }

    pub fn can_lock_vault(&self) -> bool {
        self.open_vault().is_some()
    }

    pub fn lock_vault(&self) {
        if let Some((connection, vault)) = self.open_vault() {
            connection.lock_vault(&vault);
        }
    }

    pub fn go_home(self: &Rc<Self>) {
        if let Some(server) = self.server().filter(|_| !self.is_empty()) {
            self.open(server, None);
        }
    }

    fn go(self: &Rc<Self>, select: Option<Vec<u8>>) {
        let (Some(server), Some(window)) = (self.server(), self.window()) else { return };
        // The search was for something in the folder that was just left.
        window.end_search(self);
        match window.ui().app.open(&server) {
            Ok(connection) => {
                let keep = self
                    .connection
                    .borrow()
                    .as_ref()
                    .and_then(|c| c.sudo())
                    .is_some_and(|ordinary| Arc::ptr_eq(ordinary, &connection));
                if !keep && let Some(old) = self.connection.replace(Some(connection)) {
                    old.leave_sudo();
                }
                self.load(false, select);
            }
            Err(error) => {
                if let Some(old) = self.connection.take() {
                    old.leave_sudo();
                }
                self.fail(error);
            }
        }
    }

    // Loading

    /// Asks again. What is shown stays until the answer is there.
    pub fn refresh(self: &Rc<Self>) {
        self.load(true, None);
    }

    /// The same for everything that is shown, as asked for by the user.
    pub fn look_again(self: &Rc<Self>) {
        self.files.search_again();
        self.refresh();
    }

    pub fn refresh_and_select(self: &Rc<Self>, path: &RemotePath) {
        // Something further down is loaded again by itself.
        match self.folder() {
            Some(folder) if folder == path.parent() => {
                self.load(true, path.file_name().map(Into::into));
            }
            _ => {}
        }
    }

    /// Starts over after a failure, with a new connection if the old one was given up.
    pub fn reload(self: &Rc<Self>) {
        if !self.is_empty() {
            self.go(None);
        }
    }

    pub fn stop(self: &Rc<Self>) {
        self.files.stop();
        if self.is_loading.get() {
            self.abandon();
            if matches!(*self.state.borrow(), State::Loading) {
                self.state
                    .replace(State::Failed(Error::new(ErrorKind::Cancelled, text!("Stopped"))));
            }
            self.changed();
        }
    }

    fn abandon(&self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.is_loading.set(false);
    }

    fn load(self: &Rc<Self>, fresh: bool, select: Option<Vec<u8>>) {
        let Some(connection) = self.connection.borrow().clone() else { return };
        self.abandon();
        self.is_loading.set(true);
        let folder = self.folder();
        let is_update = fresh && self.is_ready();
        let known = match is_update {
            true => None,
            false => folder.as_ref().and_then(|folder| connection.last_known_contents(folder)),
        };
        let mut select = select;
        if let (Some(known), Some(folder)) = (known, &folder) {
            // Good enough until the server has answered.
            let was_found = select
                .as_deref()
                .is_some_and(|name| known.iter().any(|item| item.raw_name == name));
            let initial = if was_found { select.take() } else { None };
            self.show(&known, folder, &connection, initial.as_deref());
        } else if !is_update {
            self.state.replace(State::Loading);
        }
        self.changed();

        let weak = Rc::downgrade(self);
        let task = glib::spawn_future_local(async move {
            let result = async {
                let folder = match folder {
                    Some(folder) => folder,
                    None => {
                        let asked = connection.clone();
                        let folder = run(async move { asked.start_folder().await }).await?;
                        if let Some(page) = weak.upgrade() {
                            page.history.borrow_mut().arrived(folder.clone());
                            page.changed();
                        }
                        folder
                    }
                };
                let items = run(connection.clone().contents(folder.clone(), fresh)).await?;
                Ok((folder, items))
            };
            let result = result.await;
            let Some(page) = weak.upgrade() else { return };
            page.is_loading.set(false);
            match result {
                Ok((folder, items)) => {
                    page.show(&items, &folder, &connection, select.as_deref());
                    page.changed();
                }
                Err(error) => page.fail(error),
            }
        });
        self.task.replace(Some(task));
    }

    fn show(
        &self,
        items: &[FileItem],
        folder: &RemotePath,
        connection: &Arc<Connection>,
        select: Option<&[u8]>,
    ) {
        self.state.replace(State::Ready);
        // Before it gets the focus, which something invisible cannot have.
        self.content.set_visible_child_name("files");
        let is_new = self.files.show(items, folder, connection, select);
        // Whatever led here, the next key is meant for the files. But not while something is asked.
        if (is_new || select.is_some())
            && let Some(window) = self.window()
            && window.is_showing(self)
        {
            self.files.view.grab_focus();
        }
    }

    fn fail(self: &Rc<Self>, error: Error) {
        self.is_loading.set(false);
        self.files.clear();
        self.state.replace(State::Failed(error));
        self.changed();
    }

    // Changes elsewhere

    pub fn heard(self: &Rc<Self>, change: &Change) {
        let is_ours = |other: &Arc<Connection>| {
            self.connection
                .borrow()
                .as_ref()
                .is_some_and(|connection| Arc::ptr_eq(connection, other))
        };
        match change {
            Change::Folder(connection, folder) if is_ours(connection) => {
                if self.folder().as_ref() == Some(folder) {
                    self.refresh();
                } else {
                    self.files.folder_changed(folder);
                }
            }
            Change::Locked(connection, vault) if is_ours(connection) => {
                let contents = vault::contents_of(vault);
                match self.folder() {
                    Some(folder) if folder.is_inside(&contents) => {
                        self.open_folder(vault.clone(), Some(vault::DECRYPTED.into()));
                    }
                    // It may be shown further down.
                    Some(folder) if vault.is_inside(&folder) => {
                        self.files.clear();
                        self.reload();
                    }
                    _ => {}
                }
            }
            Change::Closed(connection)
                if is_ours(connection)
                    || self
                        .connection
                        .borrow()
                        .as_ref()
                        .and_then(|c| c.sudo())
                        .is_some_and(|ordinary| Arc::ptr_eq(ordinary, connection)) =>
            {
                self.abandon();
                if let Some(old) = self.connection.take() {
                    old.end_sudo();
                }
                self.history.replace(History::default());
                self.files.clear();
                self.state.replace(State::Empty);
                self.changed();
            }
            Change::Network => {
                let is_worth_it =
                    matches!(&*self.state.borrow(), State::Failed(error) if error.is_transient());
                if is_worth_it {
                    self.reload();
                }
            }
            Change::Settings => self.settings_changed(),
            // The first answer of a server changes what we say while loading, and a server that was
            // removed or renamed has another title.
            Change::Connections | Change::Servers => self.changed(),
            _ => {}
        }
    }

    fn settings_changed(&self) {
        if let Some(window) = self.window() {
            let settings = window.ui().app.settings();
            self.files.arrange(settings.folders_on_top, settings.show_hidden_files);
        }
    }

    // Appearance

    fn changed(self: &Rc<Self>) {
        self.show_message();
        self.show_path();
        self.files_changed();
        if let Some(window) = self.window() {
            window.page_changed(self);
        }
    }

    /// The selection, or what there is to select.
    pub fn files_changed(&self) {
        self.show_count();
        self.show_left_out();
        let is_busy = self.is_loading.get() || self.files.is_busy();
        self.spinner.set_spinning(is_busy && self.is_ready());
        self.spinner.set_visible(is_busy && self.is_ready());
        if self.is_ready() {
            let search = self.files.search_state().filter(|_| self.files.count() == 0);
            let shown = if search.is_some() { "message" } else { "files" };
            if let Some(search) = search {
                self.message.set_icon_name(Some("system-search-symbolic"));
                self.message.set_title(&match search.is_running {
                    true => text!("Searching…"),
                    false => text!("No Results Found"),
                });
                let folder = self.folder().as_ref().map(display_name).unwrap_or_default();
                let place = text!("In “{folder}” and all folders in it");
                self.message.set_description(Some(&glib::markup_escape_text(&place)));
                self.message_button.set_visible(false);
            }
            self.content.set_visible_child_name(shown);
        }
        if let Some(window) = self.window() {
            window.selection_changed(self);
        }
    }

    fn show_message(self: &Rc<Self>) {
        let state = self.state.borrow();
        self.message_button.set_visible(true);
        self.message_button.remove_css_class("suggested-action");
        match &*state {
            State::Ready => return,
            State::Loading => {
                let connection = self.connection.borrow();
                self.loading.set_label(&match &*connection {
                    Some(connection) if !connection.is_established() => {
                        text!("Connecting to “{title}”…", title = connection.server().title())
                    }
                    _ => text!("Loading…"),
                });
                if self.content.visible_child_name().as_deref() == Some("loading") {
                    return;
                }
                // Most answers come right away, and flashing something helps nobody.
                self.content.set_visible_child_name("nothing");
                glib::timeout_add_local_once(
                    Duration::from_millis(300),
                    glib::clone!(
                        #[weak(rename_to = page)]
                        self,
                        move || {
                            if matches!(*page.state.borrow(), State::Loading) {
                                page.content.set_visible_child_name("loading");
                            }
                        }
                    ),
                );
                return;
            }
            State::Empty => {
                let has_servers =
                    self.window().is_some_and(|window| !window.ui().app.servers().is_empty());
                let title = match has_servers {
                    true => text!("No Server Selected"),
                    false => text!("Welcome to Starport"),
                };
                self.message.set_icon_name(Some("network-server-symbolic"));
                self.message.set_title(&title);
                self.message.set_description(None);
                self.message_button.set_label(&text!("_Connect to Server…"));
                self.message_button.add_css_class("suggested-action");
            }
            State::Failed(error) => {
                let server = self.server();
                let (title, detail) =
                    failure(error, server.as_ref().map_or("", |server| server.title()));
                let is_stopped = error.kind == ErrorKind::Cancelled;
                self.message.set_icon_name(Some(match is_stopped {
                    true => "process-stop-symbolic",
                    false => "dialog-warning-symbolic",
                }));
                self.message.set_title(&glib::markup_escape_text(&title));
                self.message.set_description(Some(&glib::markup_escape_text(&detail)));
                self.message_button.set_label(&if self.can_retry_with_sudo() {
                    text!("_Enter Sudo Mode…")
                } else {
                    text!("_Try Again")
                });
            }
        }
        self.content.set_visible_child_name("message");
    }

    fn show_path(self: &Rc<Self>) {
        while let Some(child) = self.path.first_child() {
            self.path.remove(&child);
        }
        let Some(folder) = self.folder().filter(|_| !self.is_empty()) else { return };
        let ancestry = folder.ancestry();
        for (index, path) in ancestry.iter().enumerate() {
            if index > 1 {
                self.path
                    .append(&gtk::Label::builder().label("/").css_classes(["dim-label"]).build());
            }
            let label = gtk::Label::builder()
                .label(display_name(path))
                .ellipsize(pango::EllipsizeMode::Middle)
                .max_width_chars(30)
                .build();
            let button = gtk::Button::builder().child(&label).css_classes(["flat"]).build();
            let path = path.clone();
            // Selects the way back down.
            let below = ancestry.get(index + 1).and_then(|path| path.file_name()).map(Vec::from);
            button.connect_clicked(glib::clone!(
                #[weak(rename_to = page)]
                self,
                move |_| page.open_folder(path.clone(), below.clone())
            ));
            self.path.append(&button);
        }
    }

    fn show_count(&self) {
        if !self.is_ready() {
            self.count.set_label("");
            return;
        }
        let selected = self.files.selected();
        if selected.is_empty() {
            let count = self.files.count();
            let number = number(count as u64);
            self.count.set_label(&match self.files.search_state() {
                Some(state) if state.is_partial => text!("The first {number} results"),
                Some(_) => plural!(count, "{number} result", "{number} results"),
                None => starport_app::items(count),
            });
            return;
        }
        // The size of folders is not known.
        let items: Vec<_> = selected.iter().map(|node| node.item.borrow().clone()).collect();
        let are_files = items.iter().all(|item| item.kind == EntryKind::File);
        let size: u64 = items.iter().filter_map(|item| item.size).sum();
        let count = number(selected.len() as u64);
        let text = plural!(selected.len(), "{count} item selected", "{count} items selected");
        let text = match are_files {
            true => text!("{text}, {size}", size = bytes(size)),
            false => text,
        };
        self.count.set_label(&text);
    }

    #[cfg(test)]
    pub(crate) fn record_for_test(&self, server: SavedServer, folder: &str) {
        self.history.borrow_mut().visit(Location { server, folder: Some(folder.into()) });
    }

    #[cfg(test)]
    pub(crate) fn step_back_for_test(&self) {
        self.history.borrow_mut().go_back();
    }
}

/// What the server did not permit, such as “Deleting “this””.
fn denied_task(transfer: &Transfer) -> String {
    let what = name_or_count(&transfer.denied(), |item| item.name.clone());
    doing(transfer.direction, &what, &transfer.place)
}
