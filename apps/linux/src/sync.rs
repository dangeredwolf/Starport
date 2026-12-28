//! The dialog that keeps two folders the same: what to do, what that comes down to, and how it went.

mod listing;

use listing::Listing;
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use adw::prelude::*;
use gtk::{gio, glib};
use starport_app::{
    App, Conflicts, Connection, End, Plan, Reason, SavedServer, Side, SyncAction, SyncMode,
    SyncOptions, SyncReport, SyncStep, Why, bytes, display_name, number,
};
use starport_core::{Error, ErrorKind, RemotePath, Result};
use starport_text::{plural, text};

use crate::{
    questions,
    window::{Window, line},
};

/// What the user can choose between. The first side is the folder that was open.
const MODES: [SyncMode; 5] = [
    SyncMode::Both,
    SyncMode::Update { to: End::Second },
    SyncMode::Update { to: End::First },
    SyncMode::Mirror { to: End::Second },
    SyncMode::Mirror { to: End::First },
];
const CONFLICTS: [Conflicts; 2] = [Conflicts::Leave, Conflicts::KeepNewer];
const MOST_PROBLEMS: usize = 100;

type Place = (Arc<Connection>, RemotePath);

pub(crate) struct SyncDialog {
    ui: std::rc::Weak<crate::Ui>,
    title: adw::WindowTitle,
    detail: RefCell<String>,
    app: App,
    dialog: adw::Dialog,
    pages: gtk::Stack,
    back: gtk::Button,
    next: gtk::Button,
    /// The folder that was open.
    place: Place,
    others: Vec<Place>,

    servers: Vec<SavedServer>,
    other: gtk::DropDown,
    local: gtk::Button,
    up: gtk::Button,
    path: gtk::Label,
    warning: gtk::Label,
    source: Listing,
    destination: Listing,
    remote: RefCell<Option<Place>>,
    ready: Cell<bool>,
    loading: Cell<Option<glib::JoinHandle<()>>>,
    source_task: Cell<Option<glib::JoinHandle<()>>>,
    folder: RefCell<Option<PathBuf>>,
    mode: adw::ComboRow,
    /// Says what the mode means.
    rules: adw::PreferencesGroup,
    conflicts: adw::ComboRow,
    excludes: adw::EntryRow,
    trusts_size: adw::SwitchRow,

    busy: adw::StatusPage,
    bar: gtk::ProgressBar,
    review: Rc<Review>,
    result: adw::StatusPage,
    problems: gtk::ListBox,

    stage: Cell<Stage>,
    /// What `review` is about.
    sides: RefCell<Option<[Side; 2]>>,
    work: RefCell<Option<glib::JoinHandle<()>>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Setup,
    Comparing,
    Review,
    Working,
    Done,
}

/// For the folder in front.
pub fn present(window: &Rc<Window>) {
    let Some((place, others)) = window.syncables() else { return };
    let sync = SyncDialog::new(&window.ui(), place, others);
    sync.next.connect_clicked(glib::clone!(
        #[weak]
        sync,
        #[weak_allow_none]
        window,
        move |_| sync.go_on(window)
    ));
    sync.local.connect_clicked(glib::clone!(
        #[weak]
        sync,
        #[weak]
        window,
        move |_| sync.choose_folder(&window)
    ));
    sync.load_source();
    sync.reopen(window);
}

fn strings(texts: &[String]) -> gtk::StringList {
    gtk::StringList::new(&texts.iter().map(String::as_str).collect::<Vec<_>>())
}

/// With the whole path, as others may go by the same name.
fn described((connection, folder): &Place) -> String {
    text!("“{folder}” on {server}", folder = folder, server = connection.server().title())
}

impl SyncDialog {
    fn new(ui: &Rc<crate::Ui>, place: Place, others: Vec<Place>) -> Rc<Self> {
        let app = &ui.app;
        let button = |label: String, classes: &[&str]| {
            gtk::Button::builder().label(label).use_underline(true).css_classes(classes).build()
        };
        let mut choices = vec![text!("This computer")];
        choices.extend(others.iter().map(described));
        let mut servers = app.servers();
        for connection in app.connections() {
            let server = connection.server();
            if !servers.iter().any(|s| s.id == server.id) {
                servers.push(server);
            }
        }
        for server in &servers {
            let title = server.title();
            choices.push(if servers.iter().filter(|s| s.title() == title).count() > 1 {
                format!("{title} ({})", server.subtitle())
            } else {
                title.to_owned()
            });
        }
        let factory = gtk::SignalListItemFactory::new();
        factory.connect_bind(|_, item| {
            let Some(item) = item.downcast_ref::<gtk::ListItem>() else { return };
            let Some(value) = item.item().and_downcast::<gtk::StringObject>() else { return };
            let label = line(&value.string(), &[]);
            label.set_tooltip_text(Some(&value.string()));
            label.set_hexpand(true);
            item.set_child(Some(&label));
        });
        let other = gtk::DropDown::builder().model(&strings(&choices)).factory(&factory).build();
        other.update_property(&[gtk::accessible::Property::Label(&text!("Destination"))]);
        let conflicts = [text!("Ask me"), text!("Keep the newer one")];
        let next = button(String::new(), &["suggested-action"]);
        let sync = Rc::new(Self {
            app: app.clone(),
            ui: Rc::downgrade(ui),
            title: adw::WindowTitle::new(&text!("Synchronize"), ""),
            detail: RefCell::default(),
            dialog: adw::Dialog::builder()
                .title(text!("Synchronize"))
                .content_width(800)
                .content_height(680)
                .default_widget(&next)
                .build(),
            pages: gtk::Stack::builder()
                .transition_type(gtk::StackTransitionType::Crossfade)
                .build(),
            back: button(String::new(), &[]),
            next,
            servers, other,
            local: button(text!("C_hoose…"), &["flat"]),
            up: gtk::Button::builder().icon_name("go-up-symbolic").tooltip_text(text!("Up One Level")).css_classes(["flat"]).build(),
            path: line("", &["caption", "dim-label"]),
            warning: gtk::Label::builder().wrap(true).css_classes(["warning"]).build(),
            source: Listing::new(&described(&place), false),
            destination: Listing::new(&text!("Destination files"), true),
            remote: RefCell::default(),
            ready: Cell::default(),
            loading: Cell::default(),
            source_task: Cell::default(),
            folder: RefCell::new(app.synced_with(&place.0, &place.1)),
            mode: adw::ComboRow::builder().title(text!("What to Do")).build(),
            rules: adw::PreferencesGroup::new(),
            conflicts: adw::ComboRow::builder()
                .title(text!("If Both Were Changed"))
                .model(&strings(&conflicts))
                .build(),
            excludes: adw::EntryRow::builder()
                .title(text!("Leave out, like *.log, cache/"))
                .build(),
            trusts_size: adw::SwitchRow::builder()
                .title(text!("Compare by Size Only"))
                .subtitle(text!(
                    "Faster the first time, but does not notice files that differ and are of the same size."
                ))
                .build(),
            busy: adw::StatusPage::builder().icon_name("view-refresh-symbolic").build(),
            bar: gtk::ProgressBar::builder().margin_start(48).margin_end(48).build(),
            review: Review::new(),
            result: adw::StatusPage::new(),
            problems: gtk::ListBox::builder()
                .selection_mode(gtk::SelectionMode::None)
                .css_classes(["boxed-list"])
                .margin_start(12)
                .margin_end(12)
                .margin_bottom(24)
                .build(),
            stage: Cell::new(Stage::Setup),
            sides: RefCell::default(),
            work: RefCell::default(),
            place,
            others,
        });
        sync.arrange();
        sync.other_changed();
        sync.show(Stage::Setup);
        sync
    }

    fn arrange(self: &Rc<Self>) {
        let panes =
            gtk::Grid::builder().column_homogeneous(true).column_spacing(16).row_spacing(4).build();
        let source = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        source.append(&gtk::Image::from_icon_name("network-server-symbolic"));
        let title = line(self.place.0.server().title(), &["heading"]);
        title.set_tooltip_text(Some(self.place.0.server().title()));
        source.append(&title);
        let path = line(&self.place.1.to_string(), &["caption", "dim-label"]);
        for label in [&path, &self.path] {
            label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            label.set_hexpand(true);
        }
        path.set_tooltip_text(Some(&path.label()));
        let controls = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        controls.append(&self.path);
        controls.append(&self.local);
        controls.append(&self.up);
        panes.attach(&source, 0, 0, 1, 1);
        panes.attach(&self.other, 1, 0, 1, 1);
        panes.attach(&path, 0, 1, 1, 1);
        panes.attach(&controls, 1, 1, 1, 1);
        panes.attach(&self.source.widget, 0, 2, 1, 1);
        panes.attach(&self.destination.widget, 1, 2, 1, 1);
        panes.attach(&self.warning, 0, 3, 2, 1);
        self.up.connect_clicked(glib::clone!(
            #[weak(rename_to = sync)]
            self,
            move |_| sync.navigate(None)
        ));
        self.destination.list.connect_activate(glib::clone!(
            #[weak(rename_to = sync)]
            self,
            move |_, index| {
                let Some(data) =
                    sync.destination.entries.item(index).and_downcast::<glib::BoxedAnyObject>()
                else {
                    return;
                };
                let entry = data.borrow::<listing::Entry>();
                if entry.folder && !entry.raw.is_empty() {
                    sync.navigate(Some(&entry.raw));
                }
            }
        ));
        self.rules.add(&self.mode);
        self.rules.add(&self.conflicts);
        let more = adw::PreferencesGroup::new();
        more.add(&self.excludes);
        more.add(&self.trusts_size);
        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(16)
            .margin_top(12)
            .margin_bottom(20)
            .margin_start(20)
            .margin_end(20)
            .build();
        content.append(&panes);
        content.append(&self.rules);
        content.append(&more);
        let setup = gtk::ScrolledWindow::builder()
            .child(&content)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .build();
        self.busy.set_child(Some(&self.bar));
        self.result.set_child(Some(&self.problems));
        self.pages.add_named(&setup, Some("setup"));
        self.pages.add_named(&self.busy, Some("busy"));
        self.pages.add_named(&self.review.widget, Some("review"));
        self.pages.add_named(&self.result, Some("done"));

        let header = adw::HeaderBar::builder()
            .show_start_title_buttons(false)
            .show_end_title_buttons(false)
            .build();
        header.set_title_widget(Some(&self.title));
        header.pack_start(&self.back);
        header.pack_end(&self.next);
        let view = adw::ToolbarView::new();
        view.add_top_bar(&header);
        view.set_content(Some(&self.pages));
        self.dialog.set_child(Some(&view));

        self.other.connect_selected_notify(glib::clone!(
            #[weak(rename_to = sync)]
            self,
            move |_| sync.other_changed()
        ));
        self.mode.connect_selected_notify(glib::clone!(
            #[weak(rename_to = sync)]
            self,
            move |_| sync.mode_changed()
        ));
        self.back.connect_clicked(glib::clone!(
            #[weak(rename_to = sync)]
            self,
            move |_| sync.go_back()
        ));
    }

    fn load_source(self: &Rc<Self>) {
        self.source.message(&text!("Loading…"));
        let (connection, path) = self.place.clone();
        let weak = Rc::downgrade(self);
        self.source_task.set(Some(glib::spawn_future_local(async move {
            let result = listing::remote(connection, Some(path)).await;
            let Some(sync) = weak.upgrade() else { return };
            match result {
                Ok((_, files)) => sync.source.show(files),
                Err(error) => sync.source.message(&error.message),
            }
        })));
    }

    fn other_side(&self) -> Option<Side> {
        if !self.ready.get() {
            return None;
        }
        if self.other.selected() == 0 {
            self.folder.borrow().clone().map(Side::Here)
        } else {
            self.remote.borrow().clone().map(|(connection, path)| Side::There(connection, path))
        }
    }

    fn warning(&self) -> Option<String> {
        let remote = self.remote.borrow();
        let (connection, path) = remote.as_ref()?;
        if connection.is_top_list(path) {
            return Some(text!("Open a share or bucket to synchronize."));
        }
        let (source, folder) = &self.place;
        if connection.server().is_same_connection(&source.server())
            && (path.is_inside(folder) || folder.is_inside(path))
        {
            return Some(text!("Choose separate folders. Neither can contain the other."));
        }
        None
    }

    fn navigate(self: &Rc<Self>, child: Option<&[u8]>) {
        let Some((connection, path)) = self.remote.borrow().clone() else { return };
        let next = child.map_or_else(|| path.parent(), |name| path.join(name));
        self.load_destination(Some((connection, Some(next))));
    }

    fn other_changed(self: &Rc<Self>) {
        let index = self.other.selected() as usize;
        self.local.set_visible(index == 0);
        self.up.set_visible(index != 0);
        if index == 0 {
            self.load_destination(None);
        } else if let Some((connection, path)) = self.others.get(index - 1) {
            self.load_destination(Some((connection.clone(), Some(path.clone()))));
        } else if let Some(server) = self.servers.get(index - 1 - self.others.len()) {
            match self.app.open(server) {
                Ok(connection) => self.load_destination(Some((connection, None))),
                Err(error) => {
                    self.reset_destination("");
                    self.destination.message(&error.message);
                }
            }
        }
    }

    fn reset_destination(&self, path: &str) {
        if let Some(task) = self.loading.take() {
            task.abort();
        }
        self.remote.take();
        self.ready.set(false);
        self.up.set_sensitive(false);
        self.path.set_label(path);
        self.path.set_tooltip_text(Some(path));
        self.destination.message(&text!("Loading…"));
        self.refresh_options();
    }

    fn load_destination(self: &Rc<Self>, remote: Option<(Arc<Connection>, Option<RemotePath>)>) {
        let local = self.folder.borrow().clone();
        let path = match &remote {
            Some((_, path)) => path.as_ref().map(ToString::to_string).unwrap_or_default(),
            None => local
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| text!("Not chosen yet")),
        };
        self.reset_destination(&path);
        // Keep Up available even if opening a child fails.
        if let Some((connection, Some(path))) = &remote {
            self.up.set_sensitive(path.parent() != *path);
            self.remote.replace(Some((connection.clone(), path.clone())));
        }
        let weak = Rc::downgrade(self);
        self.loading.set(Some(glib::spawn_future_local(async move {
            let result = if let Some((connection, folder)) = remote {
                listing::remote(connection.clone(), folder)
                    .await
                    .map(|(path, files)| (Some((connection, path)), files))
                    .map_err(|error| error.message)
            } else if let Some(folder) = local {
                gio::spawn_blocking(move || listing::local(&folder))
                    .await
                    .expect("listing task panicked")
                    .map(|files| (None, files))
                    .map_err(|error| error.to_string())
            } else {
                Err(text!("Choose a folder or select a server above."))
            };
            let Some(sync) = weak.upgrade() else { return };
            match result {
                Ok((place, files)) => sync.loaded(place, files),
                Err(message) => sync.destination.message(&message),
            }
        })));
    }

    fn loaded(&self, place: Option<Place>, files: Vec<listing::Entry>) {
        if let Some((_, path)) = &place {
            self.path.set_label(&path.to_string());
            self.path.set_tooltip_text(Some(&path.to_string()));
            self.up.set_sensitive(path.parent() != *path);
        }
        self.remote.replace(place);
        self.destination.show(files);
        self.ready.set(true);
        self.refresh_options();
    }

    /// What the sides are called, which is as much as it takes to tell them apart.
    fn names(&self) -> [String; 2] {
        if self.other.selected() != 0 && !self.ready.get() {
            return [self.place.0.server().title().to_owned(), text!("Destination")];
        }
        let title = |place: &Place| place.0.server().title().to_owned();
        let Some(Side::There(connection, folder)) = self.other_side() else {
            let (server, here) = (title(&self.place), text!("this computer"));
            // Somebody may have called it that.
            let address = |place: &Place| place.0.server().address().text_for(&place.1);
            return [if server == here { address(&self.place) } else { server }, here];
        };
        let other = (connection, folder);
        let ways: [&dyn Fn(&Place) -> String; 4] = [
            &title,
            &|place| text!("“{name}”", name = display_name(&place.1)),
            &|place| text!("“{name}”", name = place.1),
            &|place| place.0.server().address().text_for(&place.1),
        ];
        let mut names = ways.iter().map(|name| [name(&self.place), name(&other)]);
        names
            .find(|names| names[0] != names[1])
            .unwrap_or_else(|| [&self.place, &other].map(described))
    }

    fn mode(&self) -> SyncMode {
        MODES.get(self.mode.selected() as usize).copied().unwrap_or(SyncMode::Both)
    }

    fn refresh_options(&self) {
        self.rules.set_sensitive(self.other.selected() == 0 || self.ready.get());
        let warning = self.warning();
        self.warning.set_visible(warning.is_some());
        self.warning.set_label(warning.as_deref().unwrap_or_default());
        let selected = self.mode.selected();
        let names = self.names();
        let labels = MODES.map(|mode| match mode {
            SyncMode::Both => text!("Keep both the same"),
            SyncMode::Update { to } => text!("Update {place}", place = names[to as usize]),
            SyncMode::Mirror { to } => text!("Mirror to {place}", place = names[to as usize]),
        });
        self.mode.set_model(Some(&strings(&labels)));
        self.mode.set_selected(if (selected as usize) < MODES.len() { selected } else { 0 });
        self.mode_changed();
    }

    fn mode_changed(&self) {
        let names = self.names();
        let explained = match self.mode() {
            SyncMode::Both => {
                text!(
                    "What you add, change, or delete on either side is done on the other as well. Nothing is \
                     deleted the first time."
                )
            }
            SyncMode::Update { to } => text!(
                "Sends new and newer files to {place}. Nothing is deleted.",
                place = names[to as usize]
            ),
            SyncMode::Mirror { to } => text!(
                "Makes {place} the same as the other side. Files that only exist there are deleted.",
                place = names[to as usize]
            ),
        };
        self.rules.set_description(Some(&glib::markup_escape_text(&explained)));
        // With a mirror, there is no question which one to keep.
        self.conflicts.set_visible(!matches!(self.mode(), SyncMode::Mirror { .. }));
        self.show(self.stage.get());
    }

    fn options(&self) -> SyncOptions {
        let conflicts = CONFLICTS.get(self.conflicts.selected() as usize).copied();
        SyncOptions {
            conflicts: conflicts.unwrap_or_default(),
            excludes: self.excludes.text().split(',').map(|text| text.trim().to_owned()).collect(),
            trusts_size: self.trusts_size.is_active(),
            ..SyncOptions::new(self.mode())
        }
    }

    pub fn finished(&self) -> bool {
        self.stage.get() == Stage::Done
    }

    pub fn involves(&self, connection: &Arc<Connection>) -> bool {
        self.stage.get() == Stage::Working
            && (Arc::ptr_eq(&self.place.0, connection)
                || self
                    .remote
                    .borrow()
                    .as_ref()
                    .is_some_and(|(other, _)| Arc::ptr_eq(other, connection)))
    }

    pub fn reopen(self: &Rc<Self>, window: &Window) {
        if let Some(root) = self.dialog.root().and_downcast::<gtk::Window>() {
            root.present();
        } else {
            // Keep the dialog alive even if another window clears the report.
            let open = Cell::new(Some(self.clone()));
            self.dialog.connect_closed(move |_| {
                if let Some(sync) = open.take()
                    && sync.stage.get() != Stage::Working
                {
                    sync.stop();
                }
            });
            self.dialog.present(Some(window.widget()));
        }
    }

    pub fn status(&self) -> starport_app::Status {
        let title =
            if self.finished() { self.result.title().to_string() } else { text!("Synchronizing") };
        starport_app::Status {
            title: format!("{title} · {}", self.title.subtitle()),
            detail: self.detail.borrow().clone(),
            progress: (!self.finished()).then(|| self.bar.fraction()),
            is_problem: self.result.icon_name().is_some_and(|name| {
                name == "dialog-error-symbolic" || name == "dialog-warning-symbolic"
            }),
        }
    }

    fn show(&self, stage: Stage) {
        if stage == Stage::Setup {
            self.title
                .set_subtitle(&text!("Compare folders, then review changes before synchronizing."));
        } else if stage == Stage::Comparing {
            let destination = match self.other_side() {
                Some(Side::There(connection, path)) => described(&(connection, path)),
                Some(Side::Here(path)) => path.display().to_string(),
                None => String::new(),
            };
            let route = format!("{} ↔ {destination}", described(&self.place));
            self.title.set_subtitle(&route);
        }
        self.title.set_tooltip_text(Some(&self.title.subtitle()));
        self.stage.set(stage);
        let (page, back, next) = match stage {
            Stage::Setup => ("setup", text!("_Cancel"), text!("Co_mpare")),
            Stage::Comparing => ("busy", text!("_Cancel"), String::new()),
            Stage::Review => ("review", text!("_Back"), text!("_Synchronize")),
            Stage::Working => ("busy", text!("_Stop"), text!("_Minimize to Transfers")),
            Stage::Done => ("done", String::new(), text!("_Done")),
        };
        self.pages.set_visible_child_name(page);
        self.back.set_label(&back);
        self.back.set_visible(!back.is_empty());
        self.next.set_label(&next);
        self.next.set_visible(!next.is_empty());
        self.next.set_sensitive(stage != Stage::Setup || self.can_compare());
        // Or else Escape would stop it without a question.
        self.dialog.set_can_close(stage != Stage::Working);
    }

    fn go_back(&self) {
        match self.stage.get() {
            Stage::Setup | Stage::Done => {
                self.dialog.close();
            }
            Stage::Comparing | Stage::Review => {
                self.stop();
                self.show(Stage::Setup);
            }
            Stage::Working => {
                self.stop();
                self.show_result(Err(Error::new(ErrorKind::Cancelled, "")));
            }
        }
    }

    fn go_on(self: &Rc<Self>, window: Option<Rc<Window>>) {
        match self.stage.get() {
            Stage::Setup => self.compare(),
            Stage::Review => {
                let Some(window) = window else { return };
                self.work.replace(Some(glib::spawn_future_local(glib::clone!(
                    #[strong(rename_to = sync)]
                    self,
                    #[strong]
                    window,
                    async move { sync.synchronize(&window).await }
                ))));
            }
            Stage::Done => {
                self.dialog.close();
            }
            Stage::Working => self.dialog.force_close(),
            Stage::Comparing => {}
        }
    }

    /// What was done until then is remembered, and comparing again finds the rest.
    fn stop(&self) {
        if let Some(work) = self.work.take() {
            work.abort();
        }
    }

    fn choose_folder(self: &Rc<Self>, window: &Rc<Window>) {
        let dialog = gtk::FileDialog::builder().accept_label(text!("_Choose")).modal(true).build();
        if let Some(folder) = &*self.folder.borrow() {
            dialog.set_initial_folder(Some(&gio::File::for_path(folder)));
        }
        glib::spawn_future_local(glib::clone!(
            #[strong(rename_to = sync)]
            self,
            #[strong]
            window,
            async move {
                let root = window.widget().root().and_downcast::<gtk::Window>();
                let chosen = dialog.select_folder_future(root.as_ref()).await;
                if let Some(folder) = chosen.ok().and_then(|folder| folder.path()) {
                    sync.folder.replace(Some(folder));
                    sync.other_changed();
                }
            }
        ));
    }

    /// Says how far it is until `result` is there.
    async fn wait_for<T>(
        self: &Rc<Self>,
        title: &str,
        say: impl Fn(&Self) + 'static,
        result: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        self.busy.set_title(title);
        say(self);
        let weak = Rc::downgrade(self);
        let timer = glib::timeout_add_local(Duration::from_millis(150), move || {
            let Some(sync) = weak.upgrade() else { return glib::ControlFlow::Break };
            say(&sync);
            glib::ControlFlow::Continue
        });
        // Whether it ends or is stopped.
        let _timer = Timer(Some(timer));
        result.await
    }

    fn say(&self, text: &str, progress: Option<(u64, u64)>) {
        self.busy.set_description(Some(&glib::markup_escape_text(text)));
        match progress.filter(|(_, all)| *all > 0) {
            Some((done, all)) => self.bar.set_fraction(done as f64 / all as f64),
            None => self.bar.pulse(),
        }
        if self.stage.get() == Stage::Working
            && let Some(ui) = self.ui.upgrade()
        {
            self.detail.replace(text.replace('\n', " · "));
            ui.syncs_changed(starport_app::Change::Progress);
        }
    }

    fn can_compare(&self) -> bool {
        self.other_side().is_some() && self.warning().is_none()
    }

    fn compare(self: &Rc<Self>) {
        if !self.can_compare() {
            return;
        }
        let Some(other) = self.other_side() else { return };
        let sides = [Side::There(self.place.0.clone(), self.place.1.clone()), other];
        self.show(Stage::Comparing);
        let work = self.app.compare(sides.clone(), self.options());
        let progress = work.progress();
        let say = move |sync: &Self| {
            let now = progress();
            let (done, all) = (number(now.files_done), number(now.files));
            match now.is_reading {
                true => sync.say(
                    &text!("Reading files that look alike: {done} of {all}"),
                    Some((now.bytes_done, now.bytes)),
                ),
                false => {
                    let found = plural!(
                        now.found,
                        "{count} item",
                        "{count} items",
                        count = number(now.found)
                    );
                    sync.say(&found, None);
                }
            }
        };
        self.work.replace(Some(glib::spawn_future_local(glib::clone!(
            #[strong(rename_to = sync)]
            self,
            async move {
                match sync.wait_for(&text!("Comparing"), say, work.result).await {
                    Ok(plan) => sync.compared(sides, plan).await,
                    Err(error) => sync.show_result(Err(error)),
                }
            }
        ))));
    }

    async fn compared(self: &Rc<Self>, sides: [Side; 2], plan: Plan) {
        self.review.set(plan.clone(), self.names());
        if plan.steps().is_empty() && plan.is_empty() {
            // There may still be something to remember for the next time.
            self.carry_out(sides, plan).await;
            return;
        }
        self.sides.replace(Some(sides));
        self.show(Stage::Review);
    }

    async fn synchronize(self: &Rc<Self>, window: &Rc<Window>) {
        let plan = self.review.plan.borrow().clone();
        let (Some(sides), Some(plan)) = (self.sides.borrow().clone(), plan) else { return };
        if let Some(end) = plan.is_drastic() {
            let place = &self.names()[end as usize];
            let title = text!("Delete most files on {place}?");
            let detail = text!(
                "This deletes all files in this folder, or most of them. Is the folder on the other side the \
                 right one, and is everything there that should be?"
            );
            if !questions::confirm(window, &title, &detail, &text!("_Delete")).await {
                return;
            }
        }
        self.carry_out(sides, plan).await;
    }

    fn begin_working(self: &Rc<Self>) {
        self.show(Stage::Working);
        if let Some(ui) = self.ui.upgrade() {
            ui.syncs.borrow_mut().push(self.clone());
        }
        self.cancel_listings();
        self.source.entries.remove_all();
        self.destination.entries.remove_all();
        self.review.lines.remove_all();
        self.review.order.take();
    }

    async fn carry_out(self: &Rc<Self>, sides: [Side; 2], plan: Plan) {
        self.begin_working();
        let work = self.app.synchronize(sides, plan);
        let progress = work.progress();
        let say = move |sync: &Self| {
            let now = progress();
            let (done, all) = (number(now.files_done), number(now.files));
            let mut said = text!("{done} of {all} files");
            if now.bytes > 0 {
                let (done, all) = (bytes(now.bytes_done), bytes(now.bytes));
                said += &format!("\n{}", text!("{done} of {all}"));
            }
            let part = match now.bytes {
                0 => (now.files_done, now.files),
                _ => (now.bytes_done, now.bytes),
            };
            sync.say(&said, Some(part));
        };
        let result = self.wait_for(&text!("Synchronizing"), say, work.result).await;
        self.show_result(result);
    }

    fn show_result(&self, result: Result<SyncReport>) {
        self.problems.remove_all();
        let add = |name: &str, why: &str| {
            let row = adw::ActionRow::builder().use_markup(false).title(name).subtitle(why).build();
            self.problems.append(&row);
        };
        if let Ok(report) = &result {
            for problem in report.problems.iter().take(MOST_PROBLEMS) {
                add(&problem.path, &problem.error.message);
            }
            if let Some(plan) = &*self.review.plan.borrow() {
                for note in plan.notes.iter().take(MOST_PROBLEMS) {
                    add(&note.name(), &left_alone(&note.why));
                }
            }
        }
        let (icon, title, detail) = match &result {
            Ok(report) if report.problems.is_empty() => {
                let title = match self.review.has_conflicts() {
                    true => text!("Synchronized, Except for Conflicts"),
                    false if report.copied + report.created + report.removed > 0 => {
                        text!("Synchronized")
                    }
                    false => text!("Nothing Had to Be Done"),
                };
                ("object-select-symbolic", title, summary(report))
            }
            Ok(report) => {
                let title = plural!(
                    report.problems.len(),
                    "{count} Item Was Left Out",
                    "{count} Items Were Left Out",
                    count = number(report.problems.len() as u64)
                );
                ("dialog-warning-symbolic", title, summary(report))
            }
            Err(error) if error.kind == ErrorKind::Cancelled => {
                let detail = text!(
                    "What was done until now stays. Synchronize again to go on with the rest."
                );
                ("media-playback-stop-symbolic", text!("Stopped"), detail)
            }
            Err(error) => {
                ("dialog-error-symbolic", text!("Couldn't Synchronize"), error.message.clone())
            }
        };
        self.problems.set_visible(self.problems.first_child().is_some());
        self.result.set_icon_name(Some(icon));
        self.result.set_title(&title);
        self.result.set_description(Some(&glib::markup_escape_text(&detail)));
        self.review.plan.take();
        self.detail.replace(detail);
        self.show(Stage::Done);
        if let Some(ui) = self.ui.upgrade() {
            ui.syncs_changed(starport_app::Change::Transfers);
        }
    }
}

impl Drop for SyncDialog {
    fn drop(&mut self) {
        self.cancel_listings();
    }
}

impl SyncDialog {
    fn cancel_listings(&self) {
        for task in [self.loading.take(), self.source_task.take()].into_iter().flatten() {
            task.abort();
        }
    }
}

struct Timer(Option<glib::SourceId>);

impl Drop for Timer {
    fn drop(&mut self) {
        if let Some(source) = self.0.take() {
            source.remove();
        }
    }
}

fn summary(report: &SyncReport) -> String {
    let mut said = Vec::new();
    if report.copied > 0 {
        let count = number(report.copied as u64);
        said.push(plural!(
            report.copied,
            "{count} file copied",
            "{count} files copied",
            count = count
        ));
    }
    if report.created > 0 {
        let count = number(report.created as u64);
        said.push(plural!(
            report.created,
            "{count} folder created",
            "{count} folders created",
            count = count
        ));
    }
    if report.removed > 0 {
        let count = number(report.removed as u64);
        said.push(plural!(
            report.removed,
            "{count} item deleted",
            "{count} items deleted",
            count = count
        ));
    }
    said.join(" – ")
}

/// Every step, to be left out or decided about, and below that what is left alone anyway.
struct Review {
    widget: gtk::Box,
    summary: gtk::Label,
    /// As many as there are lines. What they say is up to the plan.
    lines: gio::ListStore,
    list: gtk::ListView,
    plan: RefCell<Option<Plan>>,
    /// The step for each line. What needs a decision comes first, and further lines are notes.
    order: RefCell<Vec<usize>>,
    names: RefCell<[String; 2]>,
    /// Those that are on the screen.
    rows: RefCell<HashMap<u32, Rc<Row>>>,
    /// While we change what is shown, and not the user.
    is_filling: Cell<bool>,
}

struct Row {
    widget: gtk::Box,
    check: gtk::CheckButton,
    name: gtk::Label,
    detail: gtk::Label,
    keep: gtk::DropDown,
}

impl Row {
    fn new() -> Self {
        let text = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .hexpand(true)
            .valign(gtk::Align::Center)
            .build();
        let row = Self {
            widget: gtk::Box::builder()
                .spacing(12)
                .margin_top(6)
                .margin_bottom(6)
                .margin_start(6)
                .margin_end(6)
                .build(),
            check: gtk::CheckButton::new(),
            name: line("", &[]),
            detail: line("", &["caption", "dim-label"]),
            keep: gtk::DropDown::builder().valign(gtk::Align::Center).build(),
        };
        // The end of a path says more than what it begins with.
        row.name.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        text.append(&row.name);
        text.append(&row.detail);
        row.widget.append(&row.check);
        row.widget.append(&text);
        row.widget.append(&row.keep);
        row
    }
}

/// What a step does, in words. `names` are those of the two sides.
fn explained(step: &SyncStep, names: &[String; 2]) -> String {
    if step.reason == Reason::ChangedOnBoth && !step.is_on {
        return text!("Changed on both sides");
    }
    let place = |end: End| &names[end as usize];
    let what = match step.action {
        SyncAction::MakeFolder { on } => text!("New folder on {place}", place = place(on)),
        SyncAction::Copy { to } if step.version(to).is_some() => {
            text!("Replace on {place}", place = place(to))
        }
        SyncAction::Copy { to } => text!("Copy to {place}", place = place(to)),
        SyncAction::Remove { from } => text!("Delete from {place}", place = place(from)),
        SyncAction::Conflict => return text!("Changed on both sides"),
    };
    match step.reason {
        Reason::ReplacesNewer => {
            format!("{what} – {}", text!("the one there is newer or was changed"))
        }
        Reason::ChangedAndDeleted => {
            format!("{what} – {}", text!("was deleted there, but has changed since"))
        }
        _ => what,
    }
}

fn left_alone(why: &Why) -> String {
    let why = match why {
        Why::Unreadable(error) => error.message.clone(),
        Why::Link => text!("it is a link"),
        Why::NotAFile => text!("it is neither a file nor a folder"),
        Why::SameName => text!("there are several by that name"),
        Why::Unseen => text!("it seems to lead back to a folder that it is in"),
        Why::OtherKind => text!("it is a file on one side and a folder on the other"),
        Why::ImpossibleName => text!("such a name is not possible on this computer"),
        Why::Own => text!("Starport keeps track of both sides in it"),
    };
    text!("Left alone: {why}")
}

impl Review {
    fn new() -> Rc<Self> {
        let lines = gio::ListStore::new::<glib::BoxedAnyObject>();
        let list =
            gtk::ListView::builder().model(&gtk::NoSelection::new(Some(lines.clone()))).build();
        list.update_property(&[gtk::accessible::Property::Label(&text!("Changes"))]);
        let summary = gtk::Label::builder()
            .wrap(true)
            .justify(gtk::Justification::Center)
            .margin_top(6)
            .margin_bottom(12)
            .margin_start(12)
            .margin_end(12)
            .build();
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 0);
        widget.append(&summary);
        widget.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        widget.append(&gtk::ScrolledWindow::builder().vexpand(true).child(&list).build());
        let review = Rc::new(Self {
            widget,
            summary,
            lines,
            list,
            plan: RefCell::default(),
            order: RefCell::default(),
            names: RefCell::default(),
            rows: RefCell::default(),
            is_filling: Cell::default(),
        });
        review.listen();
        review
    }

    fn listen(self: &Rc<Self>) {
        let factory = gtk::SignalListItemFactory::new();
        // The rows are used again for others, so each has to look up which one it is for.
        let known: Rc<RefCell<HashMap<gtk::ListItem, Rc<Row>>>> = Rc::default();
        factory.connect_setup(glib::clone!(
            #[weak(rename_to = review)]
            self,
            #[strong]
            known,
            move |_, item| {
                let Some(item) = item.downcast_ref::<gtk::ListItem>() else { return };
                let row = Rc::new(Row::new());
                item.set_child(Some(&row.widget));
                item.set_activatable(false);
                let weak = item.downgrade();
                row.check.connect_toggled(glib::clone!(
                    #[weak]
                    review,
                    move |check| {
                        if let Some(item) = weak.upgrade().filter(|_| !review.is_filling.get()) {
                            review.set_on(item.position(), check.is_active());
                        }
                    }
                ));
                let weak = item.downgrade();
                row.keep.connect_selected_notify(glib::clone!(
                    #[weak]
                    review,
                    move |keep| {
                        if let Some(item) = weak.upgrade().filter(|_| !review.is_filling.get()) {
                            review.keep(item.position(), keep.selected());
                        }
                    }
                ));
                known.borrow_mut().insert(item.clone(), row);
            }
        ));
        factory.connect_bind(glib::clone!(
            #[weak(rename_to = review)]
            self,
            #[strong]
            known,
            move |_, item| {
                let Some(item) = item.downcast_ref::<gtk::ListItem>() else { return };
                if let Some(row) = known.borrow().get(item).cloned() {
                    // The one that was shown before may have had something else to choose from.
                    review.is_filling.set(true);
                    row.keep.set_model(None::<&gio::ListModel>);
                    review.is_filling.set(false);
                    review.fill(item.position(), &row);
                    review.rows.borrow_mut().insert(item.position(), row);
                }
            }
        ));
        factory.connect_unbind(glib::clone!(
            #[weak(rename_to = review)]
            self,
            #[strong]
            known,
            move |_, item| {
                // By now, it may not have a position any more.
                let Some(item) = item.downcast_ref::<gtk::ListItem>() else { return };
                if let Some(row) = known.borrow().get(item) {
                    review.rows.borrow_mut().retain(|_, other| !Rc::ptr_eq(other, row));
                }
            }
        ));
        factory.connect_teardown(move |_, item| {
            if let Some(item) = item.downcast_ref::<gtk::ListItem>() {
                known.borrow_mut().remove(item);
            }
        });
        self.list.set_factory(Some(&factory));
    }

    fn set(&self, plan: Plan, names: [String; 2]) {
        let count = plan.steps().len() + plan.notes.len();
        self.lines.remove_all();
        let mut order: Vec<_> = (0..plan.steps().len()).collect();
        order.sort_by_key(|at| plan.steps()[*at].reason != Reason::ChangedOnBoth);
        self.order.replace(order);
        self.names.replace(names);
        self.plan.replace(Some(plan));
        let lines: Vec<_> = (0..count).map(|_| glib::BoxedAnyObject::new(())).collect();
        self.lines.extend_from_slice(&lines);
        self.refresh();
    }

    fn has_conflicts(&self) -> bool {
        self.plan.borrow().as_ref().is_some_and(|plan| plan.conflicts() > 0)
    }

    fn set_on(&self, line: u32, is_on: bool) {
        if let Some(plan) = &mut *self.plan.borrow_mut()
            && let Some(step) = self.order.borrow().get(line as usize)
        {
            plan.set(*step, is_on);
        }
        // Others may have followed.
        self.refresh();
    }

    fn keep(&self, line: u32, choice: u32) {
        let keep = [None, Some(End::First), Some(End::Second)].get(choice as usize).copied();
        if let Some(plan) = &mut *self.plan.borrow_mut()
            && let Some(step) = self.order.borrow().get(line as usize)
        {
            plan.resolve(*step, keep.flatten());
        }
        self.refresh();
    }

    fn refresh(&self) {
        // Not while it is borrowed, as rows may come and go.
        let rows: Vec<_> =
            self.rows.borrow().iter().map(|(line, row)| (*line, row.clone())).collect();
        for (line, row) in rows {
            self.fill(line, &row);
        }
        if let Some(plan) = &*self.plan.borrow() {
            self.summary.set_label(&self.summed_up(plan));
        }
    }

    fn fill(&self, line: u32, row: &Row) {
        let plan = self.plan.borrow();
        let Some(plan) = &*plan else { return };
        self.is_filling.set(true);
        let names = self.names.borrow();
        let line = line as usize;
        if let Some(step) = self.order.borrow().get(line).map(|at| &plan.steps()[*at]) {
            let slash = if step.is_folder { "/" } else { "" };
            row.name.set_label(&format!("{}{slash}", step.name()));
            let mut detail = explained(step, &names);
            if step.size() > 0 {
                detail += &format!(" – {}", bytes(step.size()));
            }
            row.detail.set_label(&detail);
            let is_conflict = step.reason == Reason::ChangedOnBoth;
            row.check.set_visible(!is_conflict);
            row.check.set_active(step.is_on);
            row.keep.set_visible(is_conflict);
            if is_conflict {
                let choices = [
                    text!("Decide later"),
                    text!("Keep the one on {place}", place = names[0]),
                    text!("Keep the one on {place}", place = names[1]),
                ];
                if row.keep.model().is_none() {
                    row.keep.set_model(Some(&strings(&choices)));
                }
                row.keep.set_selected(match (step.action, step.is_on) {
                    // What is not replaced is kept.
                    (SyncAction::Copy { to: End::Second }, true)
                    | (SyncAction::Copy { to: End::First }, false) => 1,
                    (SyncAction::Copy { .. }, _) => 2,
                    _ => 0,
                });
            }
            let is_deleted = matches!(step.action, SyncAction::Remove { .. });
            match is_deleted {
                true => row.detail.add_css_class("error"),
                false => row.detail.remove_css_class("error"),
            }
        } else if let Some(note) = plan.notes.get(line - plan.steps().len()) {
            row.name.set_label(&note.name());
            row.detail.set_label(&left_alone(&note.why));
            row.detail.remove_css_class("error");
            row.check.set_visible(false);
            row.keep.set_visible(false);
        }
        row.widget.set_tooltip_text(Some(&format!("{}\n{}", row.name.label(), row.detail.label())));
        let check = row.name.label();
        row.check.update_property(&[gtk::accessible::Property::Label(&check)]);
        row.keep.update_property(&[gtk::accessible::Property::Label(&check)]);
        self.is_filling.set(false);
    }

    fn summed_up(&self, plan: &Plan) -> String {
        let names = self.names.borrow();
        let mut said = Vec::new();
        for end in [End::First, End::Second] {
            let place = &names[end as usize];
            let ((files, size), removed) = (plan.copies(end), plan.removals(end));
            if files > 0 {
                said.push(plural!(
                    files,
                    "{count} file to {place} ({size})",
                    "{count} files to {place} ({size})",
                    count = number(files as u64),
                    size = bytes(size)
                ));
            }
            let folders = plan.folders(end);
            if folders > 0 {
                said.push(plural!(
                    folders,
                    "{count} new folder on {place}",
                    "{count} new folders on {place}",
                    count = number(folders as u64)
                ));
            }
            if removed > 0 {
                said.push(plural!(
                    removed,
                    "{count} item will be deleted from {place}",
                    "{count} items will be deleted from {place}",
                    count = number(removed as u64)
                ));
            }
        }
        let conflicts = plan.conflicts();
        if conflicts > 0 {
            said.push(plural!(
                conflicts,
                "{count} file was changed on both sides and needs a decision",
                "{count} files were changed on both sides and need a decision",
                count = number(conflicts as u64)
            ));
        }
        if said.is_empty() {
            said.push(text!("There is nothing to do."));
        }
        said.join("\n")
    }
}

#[cfg(test)]
pub(crate) fn test_dialog(ui: &Rc<crate::Ui>, dir: &std::path::Path) {
    let server =
        starport_app::SavedServer { host: "sync.example.org".into(), ..Default::default() };
    let connection = ui.app.open(&server).unwrap();
    let place = |folder: &str| (connection.clone(), RemotePath::from(folder));
    let others = vec![place("/srv/backup"), place("/srv/backup/www")];
    let sync = SyncDialog::new(ui, place("/srv/www"), others);
    assert!(!sync.next.is_sensitive(), "there is no folder yet");
    let local = dir.join("Documents");
    std::fs::create_dir_all(local.join("Photos")).unwrap();
    std::fs::write(local.join("Notes.txt"), "Test").unwrap();
    sync.folder.replace(Some(local));
    sync.other_changed();
    let main = glib::MainContext::default();
    let start = std::time::Instant::now();
    while !sync.ready.get() {
        assert!(start.elapsed() < Duration::from_secs(5));
        main.iteration(false);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(sync.next.is_sensitive() && sync.local.is_visible());
    assert_eq!(sync.destination.entries.n_items(), 2);
    let first = sync.destination.entries.item(0).and_downcast::<glib::BoxedAnyObject>().unwrap();
    assert!(first.borrow::<listing::Entry>().folder);
    assert_eq!(sync.names()[1], "this computer");

    // Folders on the same server go by their own names.
    sync.other.set_selected(1);
    assert!(!sync.local.is_visible());
    assert!(!sync.next.is_sensitive() && sync.other_side().is_none());
    let arrive = |path| {
        if let Some(task) = sync.loading.take() {
            task.abort();
        }
        sync.loaded(Some(place(path)), Vec::new());
    };
    for path in ["/srv", "/srv/www", "/srv/www/images"] {
        arrive(path);
        assert!(!sync.next.is_sensitive() && sync.warning.is_visible());
    }
    arrive("/srv/backup");
    assert!(sync.next.is_sensitive());
    assert_eq!(sync.names(), ["“www”", "“backup”"]);
    sync.navigate(Some(b"www"));
    assert!(!sync.next.is_sensitive());
    assert_eq!(sync.path.label(), "/srv/backup/www");
    sync.up.emit_clicked();
    assert_eq!(sync.path.label(), "/srv/backup");
    sync.other.set_selected(2);
    arrive("/srv/backup/www");
    assert_eq!(sync.names(), ["“/srv/www”", "“/srv/backup/www”"]);
    sync.other.set_selected(1);
    arrive("/srv/backup");
    sync.mode.set_selected(3);
    assert!(sync.mode() == SyncMode::Mirror { to: End::Second });
    assert!(!sync.conflicts.is_visible());
    sync.other.set_selected(0);
    assert!(sync.mode() == SyncMode::Mirror { to: End::Second }, "that stays as it is");
    assert!(sync.remote.borrow().is_none());
    assert!(!sync.next.is_sensitive());
    sync.excludes.set_text("*.log, cache/");
    assert_eq!(sync.options().excludes, ["*.log", "cache/"]);

    sync.show_result(Err(Error::new(ErrorKind::PermissionDenied, "no <b>way</b>")));
    assert_eq!(sync.result.description().unwrap(), "no &lt;b&gt;way&lt;/b&gt;");
    sync.show(Stage::Working);
    assert!(sync.next.is_visible());
    assert!(!sync.dialog.can_close());
    sync.go_back();
    assert!(sync.stage.get() == Stage::Done && sync.dialog.can_close());

    // Minimizing keeps the sync alive. Only completed reports can be cleared.
    let window = ui.open_window();
    sync.reopen(&window);
    sync.begin_working();
    sync.say("1 of 2 files", Some((1, 2)));
    assert_eq!(sync.status().progress, Some(0.5));
    sync.go_on(None);
    window.transfer_list().test_clear_syncs(&window, false);
    let start = std::time::Instant::now();
    while sync.dialog.root().is_some() {
        assert!(start.elapsed() < Duration::from_secs(5));
        main.iteration(false);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(sync.stage.get() == Stage::Working);
    sync.reopen(&window);
    assert!(sync.dialog.root().is_some());
    sync.go_back();
    assert!(sync.finished() && sync.status().progress.is_none());
    window.transfer_list().test_clear_syncs(&window, true);
    sync.go_on(None);
    window.close_for_test();
    ui.app.close(&connection);
}
