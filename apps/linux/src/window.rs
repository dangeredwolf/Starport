//! A window: servers at the side, and tabs with files.

use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    sync::Arc,
};

use adw::prelude::*;
use gtk::{gdk, gio, glib, pango};
use starport_app::{
    Change, Connection, DriveNote, DriveNoteKind, Kind, Location, SavedServer, SettingChange,
    Transfer, display_name, run,
};
use starport_core::{HashAlgorithm, RemotePath};
use starport_text::text;
use uuid::Uuid;

use crate::{
    Ui, apps, bookmarks, connect, drives, files, icons, page::Page, questions, sync, transfers,
    transfers::TransferList, tunnels, tunnels::TunnelList,
};

pub struct Window {
    ui: Rc<Ui>,
    window: adw::ApplicationWindow,
    split: adw::OverlaySplitView,
    servers: gtk::ListBox,
    /// What the rows of `servers` stand for. Those with a folder are pinned.
    shown_servers: RefCell<Vec<Location>>,
    /// Next to where a server that is being dragged would go.
    drop_row: RefCell<Option<gtk::ListBoxRow>>,
    tunnels: Rc<TunnelList>,
    title: adw::WindowTitle,
    tabs: adw::TabView,
    search_bar: gtk::SearchBar,
    search: gtk::SearchEntry,
    toasts: adw::ToastOverlay,
    transfers: Rc<TransferList>,
    file_menu: gio::Menu,
    /// The part of it with the names of apps.
    editor_menu: gio::Menu,
    /// The part of it about copying, which offers links only where there are any.
    copy_menu: gio::Menu,
    /// The part of it that says whether a folder is pinned.
    pin_menu: gio::Menu,
    /// The user has already agreed to it.
    may_close: Cell<bool>,
}

type Syncables = ((Arc<Connection>, RemotePath), Vec<(Arc<Connection>, RemotePath)>);

/// What is dragged to rearrange the servers. Nobody else knows what to do with it.
#[derive(Clone, glib::Boxed)]
#[boxed_type(name = "StarportDraggedServer")]
struct DraggedServer(Uuid);

pub fn set_shortcuts(gtk: &adw::Application) {
    for (action, keys) in [
        ("app.quit", &["<Control>q"][..]),
        ("app.new-window", &["<Control>n"]),
        ("app.settings", &["<Control>comma"]),
        ("win.new-tab", &["<Control>t"]),
        ("win.close-tab", &["<Control>w"]),
        ("win.connect", &["<Control>k"]),
        ("win.back", &["<Alt>Left"]),
        ("win.forward", &["<Alt>Right"]),
        ("win.up", &["<Alt>Up"]),
        ("win.home", &["<Alt>Home"]),
        ("win.pin", &["<Control><Shift>d"]),
        ("win.refresh", &["<Control>r", "F5"]),
        ("win.go-to-folder", &["<Control>l"]),
        ("win.search", &["<Control>f"]),
        ("win.show-hidden", &["<Control>h"]),
        ("win.new-folder", &["<Control><Shift>n"]),
        ("win.edit", &["<Control>e"]),
        ("win.download", &["<Control>d"]),
        ("win.upload", &["<Control>u"]),
        ("win.sidebar", &["F9"]),
    ] {
        gtk.set_accels_for_action(action, keys);
    }
}

/// Sections of a menu, each with labels and actions.
fn menu(sections: &[&[(&str, &str)]]) -> gio::Menu {
    let menu = gio::Menu::new();
    for items in sections {
        let section = gio::Menu::new();
        for (label, action) in *items {
            let item = gio::MenuItem::new(Some(label), Some(action));
            if [
                "win.new-symlink",
                "win.new-vault",
                "win.lock-vault",
                "win.show-original",
                "win.show-location",
                "win.shell",
                "win.sudo",
                "win.exit-sudo",
            ]
            .contains(action)
            {
                item.set_attribute_value("hidden-when", Some(&"action-disabled".to_variant()));
            }
            section.append_item(&item);
        }
        menu.append_section(None, &section);
    }
    menu
}

fn open_in(app: &gio::AppInfo) -> String {
    // An underscore marks the letter for the keyboard otherwise.
    text!("Open in {app}", app = app.display_name().replace('_', "__"))
}

/// A line of text in a row of the sidebar.
pub fn line(text: &str, classes: &[&str]) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .xalign(0.0)
        .ellipsize(pango::EllipsizeMode::End)
        .css_classes(classes)
        .build()
}

fn folder_row(server: &SavedServer, folder: &RemotePath) -> gtk::ListBoxRow {
    let content = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    // Below the name of the server.
    content.set_margin_start(26);
    content.append(&gtk::Image::from_icon_name("folder-symbolic"));
    let name = gtk::Label::builder()
        .label(display_name(folder))
        .xalign(0.0)
        .ellipsize(pango::EllipsizeMode::End)
        .build();
    content.append(&name);
    let tooltip = text!("{folder} on {server}", server = server.title());
    gtk::ListBoxRow::builder().child(&content).tooltip_text(tooltip).build()
}

impl Window {
    pub fn new(ui: &Rc<Ui>) -> Rc<Self> {
        let file_menu = menu(&[
            &[(&text!("_Reload"), "win.refresh"), (&text!("Loc_k Vault"), "win.lock-vault")],
            &[
                (&text!("New _Folder…"), "win.new-folder"),
                (&text!("New Symbolic _Link…"), "win.new-symlink"),
                (&text!("New _Vault…"), "win.new-vault"),
            ],
            &[
                (&text!("_Open"), "win.open"),
                (&text!("Open in New _Tab"), "win.open-in-tab"),
                (&text!("Show Or_iginal"), "win.show-original"),
                (&text!("Show in _Enclosing Folder"), "win.show-location"),
            ],
            &[(&text!("Rena_me…"), "win.rename")],
            &[
                (&text!("_Download"), "win.download"),
                (&text!("Download _To…"), "win.download-to"),
                (&text!("Upload _Files…"), "win.upload"),
                (&text!("Upload F_olders…"), "win.upload-folders"),
                (&text!("_Paste"), "win.paste"),
            ],
            &[(&text!("S_ynchronize…"), "win.sync")],
            &[(&text!("D_elete…"), "win.delete")],
        ]);
        let copy_menu = gio::Menu::new();
        copy_menu.append(Some(&text!("_Copy Path")), Some("win.copy-path"));
        copy_menu.append(Some(&text!("Show in File Mana_ger")), Some("win.reveal"));
        let hashes = gio::Menu::new();
        for (index, algorithm) in (0_u32..).zip(HashAlgorithm::ALL) {
            let item = gio::MenuItem::new(Some(algorithm.name()), None);
            item.set_action_and_target_value(Some("win.hash"), Some(&index.to_variant()));
            hashes.append_item(&item);
        }
        copy_menu.append_submenu(Some(&text!("Calculate _Hash")), &hashes);
        file_menu.append_section(None, &copy_menu);
        let editor_menu = gio::Menu::new();
        file_menu.insert_section(3, None, &editor_menu);
        let pin_menu = gio::Menu::new();
        file_menu.append_section(None, &pin_menu);
        let properties_menu = gio::Menu::new();
        properties_menu.append(Some(&text!("P_roperties")), Some("win.properties"));
        file_menu.append_section(None, &properties_menu);
        let window = Rc::new(Self {
            ui: ui.clone(),
            window: adw::ApplicationWindow::builder()
                .application(&ui.gtk)
                .title("Starport")
                .default_width(1000)
                .default_height(640)
                .width_request(360)
                .height_request(294)
                .build(),
            split: adw::OverlaySplitView::builder().max_sidebar_width(260.0).build(),
            servers: gtk::ListBox::builder().css_classes(["navigation-sidebar"]).build(),
            shown_servers: RefCell::default(),
            drop_row: RefCell::default(),
            tunnels: TunnelList::new(&ui.app),
            title: adw::WindowTitle::new("Starport", ""),
            tabs: adw::TabView::new(),
            search_bar: gtk::SearchBar::new(),
            search: gtk::SearchEntry::builder()
                .placeholder_text(text!("Search in this folder and below"))
                .width_request(280)
                .build(),
            toasts: adw::ToastOverlay::new(),
            transfers: TransferList::new(ui),
            file_menu,
            editor_menu,
            copy_menu,
            pin_menu,
            may_close: Cell::default(),
        });
        window.arrange();
        window.add_actions();
        window.watch_tabs();
        window.watch_servers();
        window.window.connect_close_request(glib::clone!(
            #[weak]
            window,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |_| window.close_requested()
        ));
        window.reload_servers();
        window.tunnels.listen(&window);
        window.transfers.reload(&window);
        window
    }

    fn arrange(self: &Rc<Self>) {
        let button = |icon: &str, tooltip: &str, action: &str| {
            let button = gtk::Button::from_icon_name(icon);
            button.set_tooltip_text(Some(tooltip));
            button.set_action_name(Some(action));
            button
        };
        let side_header = adw::HeaderBar::builder()
            .title_widget(&adw::WindowTitle::new(&text!("Servers"), ""))
            .build();
        let connect = button("list-add-symbolic", &text!("Connect to Server"), "win.connect");
        side_header.pack_start(&connect);
        let main_menu = menu(&[
            &[
                (&text!("_New Window"), "app.new-window"),
                (&text!("New _Tab"), "win.new-tab"),
                (&text!("New SSH T_unnel…"), "win.new-tunnel"),
                (&text!("_Import Bookmarks…"), "win.import-bookmarks"),
            ],
            &[(&text!("_Go to Folder…"), "win.go-to-folder"), (&text!("_Reload"), "win.refresh")],
            &[
                (&text!("Show _Hidden Files"), "win.show-hidden"),
                (&text!("Folders on _Top"), "win.folders-on-top"),
            ],
            &[
                (&text!("Open _SSH Session"), "win.shell"),
                (&text!("_Enter Sudo Mode…"), "win.sudo"),
                (&text!("E_xit Sudo Mode"), "win.exit-sudo"),
                (&text!("Dis_connect"), "win.disconnect"),
            ],
            &[(&text!("_Settings"), "app.settings"), (&text!("_About Starport"), "app.about")],
        ]);
        let menu_button = gtk::MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .tooltip_text(text!("Main Menu"))
            .menu_model(&main_menu)
            .primary(true)
            .build();
        side_header.pack_end(&menu_button);
        let side = adw::ToolbarView::new();
        side.add_top_bar(&side_header);
        let placeholder = gtk::Label::builder()
            .label(text!("No servers yet"))
            .css_classes(["dim-label"])
            .margin_top(24)
            .build();
        self.servers.set_placeholder(Some(&placeholder));
        self.servers.update_property(&[gtk::accessible::Property::Label(&text!("Servers"))]);
        let lists = gtk::Box::new(gtk::Orientation::Vertical, 0);
        lists.append(&self.servers);
        lists.append(&self.tunnels.widget);
        lists.add_css_class("side-lists");
        self.accept_server_drops(&lists);
        side.set_content(Some(&gtk::ScrolledWindow::builder().child(&lists).build()));

        let header = adw::HeaderBar::builder().title_widget(&self.title).build();
        let sidebar = gtk::ToggleButton::builder()
            .icon_name("sidebar-show-symbolic")
            .tooltip_text(text!("Show Sidebar"))
            .build();
        self.split
            .bind_property("show-sidebar", &sidebar, "active")
            .bidirectional()
            .sync_create()
            .build();
        // Otherwise there is enough room for it.
        self.split.bind_property("collapsed", &sidebar, "visible").sync_create().build();
        header.pack_start(&sidebar);
        header.pack_start(&button("go-previous-symbolic", &text!("Back"), "win.back"));
        header.pack_start(&button("go-next-symbolic", &text!("Forward"), "win.forward"));
        header.pack_start(&button("go-up-symbolic", &text!("Enclosing Folder"), "win.up"));
        header.pack_end(&self.transfers.button);
        let search = gtk::ToggleButton::builder()
            .icon_name("system-search-symbolic")
            .tooltip_text(text!("Search"))
            .build();
        self.search_bar
            .bind_property("search-mode-enabled", &search, "active")
            .bidirectional()
            .build();
        header.pack_end(&search);
        let add_menu = menu(&[
            &[
                (&text!("Upload _Files…"), "win.upload"),
                (&text!("Upload F_olders…"), "win.upload-folders"),
                (&text!("S_ynchronize…"), "win.sync"),
            ],
            &[
                (&text!("New _Folder…"), "win.new-folder"),
                (&text!("New Symbolic _Link…"), "win.new-symlink"),
                (&text!("New _Vault…"), "win.new-vault"),
            ],
        ]);
        let add = gtk::MenuButton::builder()
            .icon_name("list-add-symbolic")
            .tooltip_text(text!("Upload or Create"))
            .menu_model(&add_menu)
            .build();
        header.pack_end(&add);

        self.search_bar.set_child(Some(&self.search));
        self.search_bar.connect_entry(&self.search);
        let tab_bar = adw::TabBar::builder().view(&self.tabs).build();
        let main = adw::ToolbarView::new();
        main.set_top_bar_style(adw::ToolbarStyle::Raised);
        main.add_top_bar(&header);
        main.add_top_bar(&tab_bar);
        main.add_top_bar(&self.search_bar);
        self.toasts.set_child(Some(&self.tabs));
        main.set_content(Some(&self.toasts));

        self.split.set_sidebar(Some(&side));
        self.split.set_content(Some(&main));
        self.window.set_content(Some(&self.split));
        if let Ok(narrow) = adw::BreakpointCondition::parse("max-width: 720sp") {
            let breakpoint = adw::Breakpoint::new(narrow);
            breakpoint.add_setter(&self.split, "collapsed", Some(&true.to_value()));
            self.window.add_breakpoint(breakpoint);
        }

        self.search.connect_search_changed(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |search| {
                if window.search_bar.is_search_mode()
                    && let Some(page) = window.selected()
                {
                    page.files.set_search(search.text().trim());
                }
            }
        ));
        self.search.connect_activate(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_| {
                if let Some(page) = window.selected() {
                    page.files.view.grab_focus();
                }
            }
        ));
        self.search_bar.connect_search_mode_enabled_notify(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |bar| {
                if !bar.is_search_mode() {
                    // Switching tabs closes the bar after the new tab is selected, so clear every
                    // tab rather than only the current one.
                    for page in window.pages() {
                        page.files.set_search("");
                    }
                    if let Some(page) = window.selected() {
                        page.files.view.grab_focus();
                    }
                }
            }
        ));
    }

    pub fn ui(&self) -> Rc<Ui> {
        self.ui.clone()
    }

    /// To put dialogs on.
    pub fn widget(&self) -> &adw::ApplicationWindow {
        &self.window
    }

    pub fn present(&self) {
        self.window.present();
    }

    pub fn is_active(&self) -> bool {
        self.window.is_active()
    }

    // Tabs

    fn pages(&self) -> Vec<Rc<Page>> {
        let tabs = (0..self.tabs.n_pages()).map(|index| self.tabs.nth_page(index));
        tabs.filter_map(|tab| self.ui.page(&tab.child())).collect()
    }

    fn selected(&self) -> Option<Rc<Page>> {
        self.tabs.selected_page().and_then(|tab| self.ui.page(&tab.child()))
    }

    /// A tab that uses a connection, as root or not. Preferably the one that is shown.
    pub fn page_using(&self, connection: &Arc<Connection>) -> Option<Rc<Page>> {
        self.selected().into_iter().chain(self.pages()).find(|page| page.uses(connection))
    }

    fn tab(&self, page: &Page) -> Option<adw::TabPage> {
        let tabs = (0..self.tabs.n_pages()).map(|index| self.tabs.nth_page(index));
        tabs.into_iter().find(|tab| tab.child() == page.widget)
    }

    pub fn new_tab(self: &Rc<Self>, is_selected: bool) -> Rc<Page> {
        let page = Page::new(Rc::downgrade(self), &self.file_menu);
        self.ui.add_page(page.clone());
        let tab = self.tabs.append(&page.widget);
        self.page_changed(&page);
        if is_selected {
            self.tabs.set_selected_page(&tab);
        }
        page
    }

    fn watch_tabs(self: &Rc<Self>) {
        self.tabs.connect_page_attached(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_, tab, _| {
                if let Some(page) = window.ui.page(&tab.child()) {
                    page.moved_to(&window);
                    window.page_changed(&page);
                }
            }
        ));
        self.tabs.connect_page_detached(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |tabs, tab, _| {
                if let Some(page) = window.ui.page(&tab.child()) {
                    page.files.set_search("");
                }
                // Closed, or moved to another window.
                if tabs.n_pages() == 0 && !tabs.is_transferring_page() {
                    window.may_close.set(false);
                    window.window.close();
                }
            }
        ));
        self.tabs.connect_is_transferring_page_notify(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |tabs| {
                if tabs.n_pages() == 0 && !tabs.is_transferring_page() {
                    window.window.close();
                }
            }
        ));
        self.tabs.connect_close_page(glib::clone!(
            #[weak(rename_to = window)]
            self,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |tabs, tab| {
                if tabs.n_pages() == 1 && !window.may_close.get() {
                    // Without its last tab, the window goes as well. That may need a question.
                    tabs.close_page_finish(tab, false);
                    window.window.close();
                } else {
                    window.ui.remove_page(&tab.child());
                    tabs.close_page_finish(tab, true);
                }
                glib::Propagation::Stop
            }
        ));
        self.tabs.connect_create_window(glib::clone!(
            #[weak(rename_to = window)]
            self,
            #[upgrade_or]
            None,
            move |_| Some(window.ui.add_window().tabs.clone())
        ));
        self.tabs.connect_selected_page_notify(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_| {
                if let Some(page) = window.selected() {
                    // Each tab has its own search, but there is one place to enter it.
                    window.search_bar.set_search_mode(false);
                    window.page_changed(&page);
                }
            }
        ));
    }

    /// Whether the page is in the front, with nothing in the way.
    pub fn is_showing(&self, page: &Page) -> bool {
        self.window.visible_dialog().is_none()
            && self.tab(page).is_some_and(|tab| tab.is_selected())
    }

    pub fn end_search(&self, page: &Page) {
        page.files.set_search("");
        if self.tab(page).is_some_and(|tab| tab.is_selected()) {
            self.search_bar.set_search_mode(false);
        }
    }

    /// Whether any tab shows files of this server.
    pub fn shows(&self, server: Uuid) -> bool {
        self.pages().iter().any(|page| page.server().is_some_and(|shown| shown.id == server))
    }

    /// Where it is, or whether it is busy.
    pub fn page_changed(&self, page: &Page) {
        let Some(tab) = self.tab(page) else { return };
        let (title, subtitle) = page.title();
        tab.set_title(&title);
        tab.set_tooltip(&match subtitle.is_empty() {
            true => glib::markup_escape_text(&title),
            false => glib::markup_escape_text(&text!(
                "{folder} on {server}",
                folder = title,
                server = subtitle
            )),
        });
        tab.set_loading(page.is_busy());
        if !tab.is_selected() {
            return;
        }
        self.window.set_title(Some(&title));
        self.title.set_title(&title);
        self.title.set_subtitle(&subtitle);
        self.select_server();
        self.update_actions(page);
    }

    pub fn selection_changed(&self, page: &Page) {
        if self.tab(page).is_some_and(|tab| tab.is_selected()) {
            self.update_actions(page);
        }
    }

    // Changes elsewhere

    pub fn changed(self: &Rc<Self>, change: &Change) {
        match change {
            Change::Transfers | Change::Drives => {
                self.transfers.reload(self);
                // A transfer that was denied is a reason to offer sudo mode.
                if let Some(page) = self.selected() {
                    self.update_actions(&page);
                }
            }
            Change::Progress => self.transfers.refresh(),
            Change::Servers | Change::Connections => {
                self.reload_servers();
                self.tunnels.reload();
            }
            Change::Settings => self.show_settings(),
            Change::Tunnels => self.tunnels.reload(),
            _ => {}
        }
        for page in self.pages() {
            page.heard(change);
        }
    }

    pub fn transfer_failed(self: &Rc<Self>, transfer: &Arc<Transfer>) {
        let toast =
            adw::Toast::new(&glib::markup_escape_text(&starport_app::status(transfer).title));
        toast.set_button_label(Some(&text!("_Details")));
        toast.connect_button_clicked(glib::clone!(
            #[weak(rename_to = window)]
            self,
            #[strong]
            transfer,
            move |_| transfers::complain(&transfer, &window)
        ));
        self.toasts.add_toast(toast);
    }

    pub fn drive_news(self: &Rc<Self>, note: &DriveNote) {
        let toast = adw::Toast::new(&glib::markup_escape_text(&note.status.title));
        if note.kind == DriveNoteKind::Stuck {
            toast.set_button_label(Some(&text!("_Resolve…")));
            toast.connect_button_clicked(glib::clone!(
                #[weak(rename_to = window)]
                self,
                #[strong]
                note,
                move |_| {
                    glib::spawn_future_local(drives::resolve(window, note.clone()));
                }
            ));
        }
        self.toasts.add_toast(toast);
    }

    /// For what cannot be seen otherwise.
    pub fn say(&self, text: &str) {
        self.toasts.add_toast(adw::Toast::new(&glib::markup_escape_text(text)));
    }

    pub fn app(&self) -> &starport_app::App {
        &self.ui.app
    }

    pub fn hide_transfers(&self) {
        self.transfers.button.popdown();
    }

    /// Offers to open a file that has arrived, or to show it if it is a program.
    pub async fn downloaded(self: &Rc<Self>, name: &str, path: PathBuf) {
        let title = text!("Downloaded “{name}”");
        let toast = adw::Toast::new(&glib::markup_escape_text(&title));
        let file = gio::File::for_path(&path);
        // It may be gone already. Then there is nothing to open either.
        let Ok(kind) = apps::kind_of(&file).await else {
            self.toasts.add_toast(toast);
            return;
        };
        let is_program = apps::is_program(&apps::name_of(&file), &kind);
        let editor = match is_program && apps::opens(&apps::name_of(&file), &kind) {
            true => self.ui.editors().text,
            false => None,
        };
        let is_shown = is_program && editor.is_none();
        toast.set_button_label(Some(&match is_shown {
            true => text!("Show in File Manager"),
            false => text!("_Open"),
        }));
        toast.connect_button_clicked(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_| match is_shown {
                true => drives::select(&window, std::slice::from_ref(&path)),
                false => drives::open_downloaded(&window, &file, editor.as_ref()),
            }
        ));
        self.toasts.add_toast(toast);
    }

    // Servers

    fn watch_servers(self: &Rc<Self>) {
        self.servers.connect_row_activated(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_, row| {
                let place = window.shown_servers.borrow().get(row.index() as usize).cloned();
                if let Some(place) = place {
                    window.open_place(place);
                }
            }
        ));
        let click = gtk::GestureClick::builder().button(gdk::BUTTON_SECONDARY).build();
        click.connect_pressed(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_, _, x, y| {
                let row = window.servers.row_at_y(y as i32);
                let places = window.shown_servers.borrow();
                let place = row.as_ref().and_then(|row| places.get(row.index() as usize));
                if let Some(place) = place {
                    window.show_server_menu(place, x, y);
                }
            }
        ));
        self.servers.add_controller(click);
        self.offer_server_drags();
    }

    /// The saved ones, each with its pinned folders, and those that are only used now.
    fn reload_servers(self: &Rc<Self>) {
        let mut servers = self.ui.app.servers();
        for connection in self.ui.app.connections() {
            if servers.iter().all(|server| server.id != connection.server().id) {
                servers.push(connection.server());
            }
        }
        while let Some(row) = self.servers.row_at_index(0) {
            self.servers.remove(&row);
        }
        let mut places = Vec::new();
        for server in servers {
            self.servers.append(&self.server_row(&server));
            places.push(Location { server: server.clone(), folder: None });
            for folder in self.ui.app.pinned(server.id) {
                self.servers.append(&folder_row(&server, &folder));
                places.push(Location { server: server.clone(), folder: Some(folder) });
            }
        }
        self.shown_servers.replace(places);
        self.select_server();
    }

    fn server_row(self: &Rc<Self>, server: &SavedServer) -> gtk::ListBoxRow {
        let text = gtk::Box::new(gtk::Orientation::Vertical, 1);
        text.set_hexpand(true);
        text.set_valign(gtk::Align::Center);
        text.append(&line(server.title(), &[]));
        let subtitle = server.subtitle();
        if subtitle != server.title() {
            text.append(&line(&subtitle, &["caption", "dim-label"]));
        }
        let content = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        content.append(&icons::icon_of(server));
        content.append(&text);
        let connection = self.ui.app.connection(server.id);
        if let Some(connection) = connection.filter(|connection| connection.is_established()) {
            let eject = gtk::Button::builder()
                .icon_name("media-eject-symbolic")
                .tooltip_text(text!("Disconnect"))
                .valign(gtk::Align::Center)
                .css_classes(["flat", "circular"])
                .build();
            eject.connect_clicked(glib::clone!(
                #[weak(rename_to = window)]
                self,
                move |_| window.disconnect(connection.clone())
            ));
            content.append(&eject);
        }
        gtk::ListBoxRow::builder().child(&content).build()
    }

    /// Only what is saved has a place of its own, and pinned folders stay with their server.
    fn offer_server_drags(self: &Rc<Self>) {
        let source = gtk::DragSource::builder().actions(gdk::DragAction::MOVE).build();
        source.connect_prepare(glib::clone!(
            #[weak(rename_to = window)]
            self,
            #[upgrade_or]
            None,
            move |_, _, y| {
                let row = window.servers.row_at_y(y as i32)?;
                let places = window.shown_servers.borrow();
                let place = places.get(row.index() as usize)?;
                if place.folder.is_some() || window.saved_index(place.server.id).is_none() {
                    return None;
                }
                Some(gdk::ContentProvider::for_value(&DraggedServer(place.server.id).to_value()))
            }
        ));
        source.connect_drag_begin(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_, drag| {
                let dragged = drag.content().value(DraggedServer::static_type());
                let Some(DraggedServer(id)) = dragged.ok().and_then(|value| value.get().ok())
                else {
                    return;
                };
                let Some(index) = window.saved_index(id) else { return };
                let server = &window.ui.app.servers()[index];
                let image = files::labeled_drag_image(&icons::icon_of(server), server.title());
                gtk::DragIcon::for_drag(drag).set_child(Some(&image));
            }
        ));
        self.servers.add_controller(source);
    }

    /// Also below the last one. `lists` starts with the servers, so places in there are the same.
    fn accept_server_drops(self: &Rc<Self>, lists: &gtk::Box) {
        let target = gtk::DropTarget::new(DraggedServer::static_type(), gdk::DragAction::MOVE);
        target.connect_motion(glib::clone!(
            #[weak(rename_to = window)]
            self,
            #[upgrade_or]
            gdk::DragAction::empty(),
            move |_, _, y| {
                window.mark_gap(Some(window.gap_at(y)));
                gdk::DragAction::MOVE
            }
        ));
        target.connect_leave(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_| window.mark_gap(None)
        ));
        target.connect_drop(glib::clone!(
            #[weak(rename_to = window)]
            self,
            #[upgrade_or]
            false,
            move |_, value, _, y| {
                window.mark_gap(None);
                let Ok(DraggedServer(id)) = value.get() else { return false };
                window.move_server(id, window.gap_at(y))
            }
        ));
        lists.add_controller(target);
    }

    fn saved_index(&self, id: Uuid) -> Option<usize> {
        self.ui.app.servers().iter().position(|server| server.id == id)
    }

    /// The first and the last row of each server that is saved, which includes its pinned folders.
    fn server_rows(&self) -> Vec<(i32, i32)> {
        let places = self.shown_servers.borrow();
        let mut rows: Vec<(i32, i32)> = Vec::new();
        for (index, place) in (0..).zip(places.iter()) {
            match (&place.folder, rows.last_mut()) {
                (Some(_), Some(last)) => last.1 = index,
                _ => rows.push((index, index)),
            }
        }
        // Those that are only in use for now are at the end.
        rows.truncate(self.ui.app.servers().len());
        rows
    }

    /// How many of the saved servers are above that.
    fn gap_at(&self, y: f64) -> usize {
        let bounds = |index| self.servers.row_at_index(index)?.compute_bounds(&self.servers);
        let is_above = |(first, last): &(i32, i32)| {
            let (Some(first), Some(last)) = (bounds(*first), bounds(*last)) else { return false };
            f64::from(first.y() + last.y() + last.height()) / 2.0 < y
        };
        self.server_rows().iter().filter(|rows| is_above(rows)).count()
    }

    /// Shows where a server would go.
    fn mark_gap(&self, gap: Option<usize>) {
        if let Some(row) = self.drop_row.take() {
            row.remove_css_class("drop-above");
            row.remove_css_class("drop-below");
        }
        let Some(gap) = gap else { return };
        let rows = self.server_rows();
        let (index, class) = match (rows.get(gap), rows.last()) {
            (Some((first, _)), _) => (*first, "drop-above"),
            (None, Some((_, last))) => (*last, "drop-below"),
            (None, None) => return,
        };
        let Some(row) = self.servers.row_at_index(index) else { return };
        row.add_css_class(class);
        self.drop_row.replace(Some(row));
    }

    fn move_server(&self, id: Uuid, gap: usize) -> bool {
        let Some(old) = self.saved_index(id) else { return false };
        let index = if gap > old { gap - 1 } else { gap };
        if let Err(error) = self.ui.app.move_server(id, index) {
            questions::complain(self, &text!("Couldn't Save the Server"), &error.to_string());
            return false;
        }
        true
    }

    fn show_server_menu(&self, place: &Location, x: f64, y: f64) {
        let server = &place.server;
        let folder = place.folder.as_ref().map_or(&[][..], |folder| folder.as_bytes());
        let target = (server.id.to_string(), folder).to_variant();
        let item = |label: &str, action: &str| {
            let item = gio::MenuItem::new(Some(label), None);
            item.set_action_and_target_value(Some(action), Some(&target));
            item
        };
        let menu = gio::Menu::new();
        let open = gio::Menu::new();
        open.append_item(&item(&text!("_Open"), "win.server-open"));
        open.append_item(&item(&text!("Open in New _Tab"), "win.server-open-in-tab"));
        if self.ui.app.connection(server.id).is_some_and(|c| c.is_established()) {
            open.append_item(&item(&text!("Show in File Mana_ger"), "win.server-reveal"));
            if let Some(editor) = self.ui.editors().folder {
                open.append_item(&item(&open_in(&editor), "win.server-open-in-editor"));
            }
        }
        if place.folder.is_none() && self.can_open_shell(server) {
            open.append_item(&item(&text!("Open _SSH Session"), "win.server-shell"));
        }
        menu.append_section(None, &open);
        let change = gio::Menu::new();
        if place.folder.is_some() {
            change.append_item(&item(&text!("Un_pin from Sidebar"), "win.server-unpin"));
        } else {
            change.append_item(&item(&text!("_Edit…"), "win.server-edit"));
            if self.ui.app.connection(server.id).is_some() {
                change.append_item(&item(&text!("_Disconnect"), "win.server-disconnect"));
            }
            if self.ui.app.servers().iter().any(|saved| saved.id == server.id) {
                change.append_item(&item(&text!("_Remove…"), "win.server-remove"));
            }
        }
        menu.append_section(None, &change);
        let popover = gtk::PopoverMenu::from_model(Some(&menu));
        popover.set_has_arrow(false);
        popover.set_halign(gtk::Align::Start);
        popover.set_parent(&self.servers);
        popover.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        unparent_when_closed(&popover);
        popover.popup();
    }

    fn can_open_shell(&self, server: &SavedServer) -> bool {
        server.kind == Kind::Sftp && self.ui.editors().terminal.is_some()
    }

    /// Works without a connection as well, as `ssh` makes its own.
    fn open_shell(&self, server: &SavedServer) {
        let Some(terminal) = self.ui.editors().terminal else { return };
        let command = match self.ui.app.shell_command(server) {
            Ok(command) => command,
            Err(error) => {
                let title = text!("Couldn't open “{name}”", name = terminal.display_name());
                return questions::complain(self, &title, &error.message);
            }
        };
        if let Err(error) = apps::run_in(&terminal, &command) {
            let title = text!("Couldn't open “{name}”", name = terminal.display_name());
            questions::complain(self, &title, error.message());
        }
    }

    /// Marks the folder that is shown if it is pinned, or else its server.
    fn select_server(&self) {
        let page = self.selected().filter(|page| !page.is_empty());
        let index = page.and_then(|page| {
            let (server, folder) = (page.server()?.id, page.folder());
            let places = self.shown_servers.borrow();
            let find = |folder: Option<&RemotePath>| {
                let is_it =
                    |place: &Location| place.server.id == server && place.folder.as_ref() == folder;
                places.iter().position(is_it)
            };
            folder.as_ref().and_then(|folder| find(Some(folder))).or_else(|| find(None))
        });
        let row = index.and_then(|index| self.servers.row_at_index(index as i32));
        self.servers.select_row(row.as_ref());
    }

    fn open_server(self: &Rc<Self>, server: SavedServer) {
        self.open_place(Location { server, folder: None });
    }

    fn open_place(self: &Rc<Self>, place: Location) {
        let page = self.selected().unwrap_or_else(|| self.new_tab(true));
        let is_there = place.folder.is_some()
            && page.is_ready()
            && page.folder() == place.folder
            && page.server().is_some_and(|server| server.id == place.server.id);
        if !is_there {
            page.open(place.server, place.folder);
        }
        if self.split.is_collapsed() {
            self.split.set_show_sidebar(false);
        }
    }

    /// Unless its files are here already.
    pub fn show_server(self: &Rc<Self>, server: SavedServer) {
        let is_it = |page: &Rc<Page>| page.server().is_some_and(|shown| shown.id == server.id);
        let page = self.pages().into_iter().find(|page| !page.is_empty() && is_it(page));
        match page.and_then(|page| self.tab(&page)) {
            Some(tab) => self.tabs.set_selected_page(&tab),
            None => self.open_server(server),
        }
    }

    pub fn connect_to_server(self: &Rc<Self>) {
        self.present_form(None);
    }

    fn present_form(self: &Rc<Self>, server: Option<SavedServer>) {
        let previous = server.clone();
        let done = glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |server: SavedServer, keep: bool, dialog: adw::Dialog| {
                let (window, previous) = (window.clone(), previous.clone());
                glib::spawn_future_local(async move {
                    if window.may_change_server(server.id, Some(&server)).await {
                        window.apply_server(server, keep, previous.as_ref(), dialog);
                    }
                });
            }
        );
        connect::present(self, server, done);
    }

    /// Whether to go on, which may be up to who the system says is there.
    async fn may_change_server(&self, id: uuid::Uuid, replacement: Option<&SavedServer>) -> bool {
        self.ui.app.may_change_server(id, replacement).await.unwrap_or_else(|error| {
            questions::complain(self, &text!("Couldn't Save the Server"), &error.message);
            false
        })
    }

    fn apply_server(
        self: &Rc<Self>,
        server: SavedServer,
        keep: bool,
        previous: Option<&SavedServer>,
        dialog: adw::Dialog,
    ) {
        let existing = self.ui.app.connection(server.id);
        let replaces = existing
            .as_ref()
            .is_some_and(|connection| !connection.server().is_same_connection(&server));
        let selected = self.selected();
        let is_shown = selected
            .as_ref()
            .and_then(|page| page.server())
            .is_some_and(|shown| shown.id == server.id);
        let needs_open = previous.is_none()
            || (is_shown
                && (replaces
                    || previous.is_some_and(|old| old.folder != server.folder)
                    || selected.as_ref().is_some_and(|page| !page.is_ready())));
        let finish = move |window: &Rc<Self>| {
            dialog.close();
            if keep && let Err(error) = window.ui.app.save_server(server.clone()) {
                questions::complain(window, &text!("Couldn't Save the Server"), &error.to_string());
            }
            if needs_open {
                window.open_server(server);
            } else if replaces && let Some(connection) = window.ui.app.connection(server.id) {
                window.ui.app.close(&connection);
            }
        };
        if replaces
            && let Some(connection) = existing
            && self.is_transferring(&connection)
        {
            let name = connection.server().title().to_owned();
            let (title, action) = match needs_open {
                true => (text!("Reconnect to “{name}”?"), text!("_Reconnect")),
                false => (text!("Disconnect from “{name}”?"), text!("_Disconnect")),
            };
            glib::spawn_future_local(glib::clone!(
                #[strong(rename_to = window)]
                self,
                async move {
                    if window.confirm_stop(&title, &action).await {
                        finish(&window);
                    }
                }
            ));
            return;
        }
        finish(self);
    }

    /// To the server that a page shows, and never as root.
    fn connection(&self, page: &Page) -> Option<Arc<Connection>> {
        self.ui.app.connection(page.server()?.id)
    }

    /// The folder that a page shows. Not as root: files would then belong to somebody else.
    fn syncable(&self, page: &Page) -> Option<(Arc<Connection>, RemotePath)> {
        let connection =
            self.connection(page).filter(|_| page.is_ready() && !page.is_elevated())?;
        let folder = page.folder().filter(|folder| !connection.is_top_list(folder))?;
        Some((connection, folder))
    }

    /// The folder in front, and others that it could be synchronized with.
    pub fn syncables(&self) -> Option<Syncables> {
        let shown = self.syncable(&*self.selected()?)?;
        let is_same = |one: &(Arc<Connection>, RemotePath), other: &(Arc<Connection>, _)| {
            Arc::ptr_eq(&one.0, &other.0) && one.1 == other.1
        };
        let mut others = Vec::new();
        for window in self.ui.windows.borrow().iter() {
            for found in window.pages().iter().filter_map(|page| window.syncable(page)) {
                if !is_same(&found, &shown) && !others.iter().any(|other| is_same(other, &found)) {
                    others.push(found);
                }
            }
        }
        Some((shown, others))
    }

    fn is_transferring(&self, connection: &Arc<Connection>) -> bool {
        self.ui
            .app
            .transfers()
            .iter()
            .any(|transfer| transfer.is_active() && transfer.involves(connection))
            || self.ui.syncs.borrow().iter().any(|sync| sync.involves(connection))
    }

    /// Asks whether to do something that ends transfers.
    async fn confirm_stop(&self, title: &str, action: &str) -> bool {
        let detail = &text!(
            "Transfers resume when you reconnect. If a folder sync stops, synchronize again to finish it."
        );
        questions::confirm(self, title, detail, action).await
    }

    fn disconnect(self: &Rc<Self>, connection: Arc<Connection>) {
        if !self.is_transferring(&connection) {
            self.ui.app.close(&connection);
            return;
        }
        let title = text!("Disconnect from “{name}”?", name = connection.server().title());
        glib::spawn_future_local(glib::clone!(
            #[strong(rename_to = window)]
            self,
            async move {
                if window.confirm_stop(&title, &text!("_Disconnect")).await {
                    window.ui.app.close(&connection);
                }
            }
        ));
    }

    fn remove_server(self: &Rc<Self>, server: SavedServer) {
        let title = text!("Remove “{name}” from the Sidebar?", name = server.title());
        glib::spawn_future_local(glib::clone!(
            #[strong(rename_to = window)]
            self,
            async move {
                let detail = match window.ui.app.has_leftovers(&server) {
                    true => text!(
                        "Some changes in its drive haven't been uploaded. They stay on this computer until you add the server again."
                    ),
                    false => String::new(),
                };
                if !questions::confirm(&window, &title, &detail, &text!("_Remove")).await
                    || !window.may_change_server(server.id, None).await
                {
                    return;
                }
                if let Err(error) = window.ui.app.remove_server(server.id) {
                    questions::complain(
                        &window,
                        &text!("Couldn't Remove the Server"),
                        &error.to_string(),
                    );
                }
            }
        ));
    }

    // Actions

    fn action(self: &Rc<Self>, name: &str, run: impl Fn(&Rc<Self>) + 'static) {
        let action = gio::SimpleAction::new(name, None);
        action.connect_activate(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_, _| run(&window)
        ));
        self.window.add_action(&action);
    }

    /// Does something with the folder that a server starts in. Few people want to see all of a computer.
    pub fn at_start(
        self: &Rc<Self>,
        connection: Arc<Connection>,
        run_with: impl FnOnce(&Rc<Self>, Option<RemotePath>, &Arc<Connection>) + 'static,
    ) {
        let window = self.clone();
        glib::spawn_future_local(async move {
            let asked = connection.clone();
            let folder = run(async move { asked.start_folder().await }).await.ok();
            run_with(&window, folder, &connection);
        });
    }

    fn page_action(self: &Rc<Self>, name: &str, run: impl Fn(&Rc<Page>) + 'static) {
        self.action(name, move |window| {
            if let Some(page) = window.selected() {
                run(&page);
            }
        });
    }

    /// Something to do with what is in the sidebar: a server, or a folder that is pinned.
    fn place_action(self: &Rc<Self>, name: &str, run: impl Fn(&Rc<Self>, Location) + 'static) {
        let action =
            gio::SimpleAction::new(name, Some(&<(String, Vec<u8>)>::static_variant_type()));
        action.connect_activate(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_, target| {
                let target = target.and_then(|target| target.get::<(String, Vec<u8>)>());
                let Some((id, folder)) = target else { return };
                let folder = (!folder.is_empty()).then(|| RemotePath::new(folder));
                let is_it =
                    |place: &Location| place.server.id.to_string() == id && place.folder == folder;
                // It may be gone by now.
                let place =
                    window.shown_servers.borrow().iter().find(|place| is_it(place)).cloned();
                if let Some(place) = place {
                    run(&window, place);
                }
            }
        ));
        self.window.add_action(&action);
    }

    fn server_action(self: &Rc<Self>, name: &str, run: impl Fn(&Rc<Self>, SavedServer) + 'static) {
        self.place_action(name, move |window, place| run(window, place.server));
    }

    /// The selected folders, or else the one that is shown, and whether all are in the sidebar.
    fn pinnable(&self, page: &Page) -> Option<(SavedServer, Vec<RemotePath>, bool)> {
        let server = page.server().filter(|_| page.is_ready())?;
        let folders = page.files.projects();
        let pinned = self.ui.app.pinned(server.id);
        let are_pinned = folders.iter().all(|folder| pinned.contains(folder));
        (!folders.is_empty()).then_some((server, folders, are_pinned))
    }

    fn toggle_pin(self: &Rc<Self>) {
        let pinnable = self.selected().and_then(|page| self.pinnable(&page));
        let Some((server, folders, are_pinned)) = pinnable else { return };
        if are_pinned {
            self.ui.app.unpin(server.id, &folders);
        } else if let Err(error) = self.ui.app.pin(&server, &folders) {
            questions::complain(self, &text!("Couldn't Save the Server"), &error.to_string());
        }
    }

    fn switch(self: &Rc<Self>, name: &str, change: fn(bool) -> SettingChange) {
        let action = gio::SimpleAction::new_stateful(name, None, &false.to_variant());
        action.connect_activate(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |action, _| {
                let is_on = action.state().and_then(|state| state.get()).unwrap_or(false);
                window.ui.app.change_setting(change(!is_on));
            }
        ));
        self.window.add_action(&action);
    }

    fn add_actions(self: &Rc<Self>) {
        self.action("new-tab", |window| {
            // Next to what is there, as in Files.
            let old = window.selected();
            let page = window.new_tab(true);
            if let Some(old) = old
                && let Some(server) = old.server().filter(|_| !old.is_empty())
            {
                page.open(server, old.folder());
            }
        });
        self.action("close-tab", |window| {
            if let Some(tab) = window.tabs.selected_page() {
                window.tabs.close_page(&tab);
            }
        });
        self.action("connect", |window| window.connect_to_server());
        self.action("import-bookmarks", bookmarks::present);
        self.action("new-tunnel", |window| tunnels::present(window, None));
        self.action("sidebar", |window| {
            window.split.set_show_sidebar(!window.split.shows_sidebar());
        });
        self.action("search", |window| {
            window.search_bar.set_search_mode(true);
            window.search.grab_focus();
        });
        self.action("upload", |window| window.choose_uploads(false));
        self.action("upload-folders", |window| window.choose_uploads(true));
        self.action("download-to", Self::choose_download_folder);
        self.action("go-to-folder", Self::go_to_folder);
        self.action("paste", Self::paste);
        self.action("sync", sync::present);
        self.action("disconnect", |window| {
            let page = window.selected();
            if let Some(connection) = page.and_then(|page| window.connection(&page)) {
                window.disconnect(connection);
            }
        });
        self.action("shell", |window| {
            if let Some(server) = window.selected().and_then(|page| page.server()) {
                window.open_shell(&server);
            }
        });
        self.action("reveal", |window| {
            let Some(page) = window.selected() else { return };
            if let Some(connection) = window.connection(&page) {
                let paths = page.files.selected().iter().map(|node| node.path.clone()).collect();
                drives::reveal(window, paths, page.folder(), &connection);
            }
        });
        self.action("open-in-editor", |window| {
            let Some(page) = window.selected() else { return };
            let editor = window.ui.editors().folder;
            if let (Some(connection), Some(_)) = (window.connection(&page), &editor) {
                drives::open(window, page.files.projects(), None, &connection, editor);
            }
        });
        self.action("pin", Self::toggle_pin);
        self.action("open-in-tab", |window| {
            let Some(page) = window.selected() else { return };
            let Some(server) = page.server() else { return };
            for node in page.files.selected() {
                if node.item.borrow().is_folder() {
                    window.new_tab(false).open(server.clone(), Some(node.path.clone()));
                }
            }
        });

        self.page_action("sudo", |page| page.ask_for_sudo());
        self.page_action("exit-sudo", |page| page.exit_sudo());
        self.page_action("back", |page| page.go_back());
        self.page_action("forward", |page| page.go_forward());
        self.page_action("up", |page| page.go_up());
        self.page_action("home", |page| page.go_home());
        self.page_action("refresh", |page| match page.is_ready() {
            true => page.look_again(),
            false => page.reload(),
        });
        self.page_action("stop", |page| page.stop());
        self.page_action("open", |page| page.files.open_selected());
        self.page_action("show-original", |page| page.files.show_original());
        self.page_action("show-location", |page| page.files.show_location());
        self.page_action("edit", |page| page.files.edit_selected());
        self.page_action("download", |page| page.files.download_selected(None));
        self.page_action("new-folder", |page| page.files.new_folder());
        self.page_action("new-symlink", |page| page.files.new_symlink());
        self.page_action("new-vault", |page| page.files.new_vault());
        self.page_action("lock-vault", |page| page.lock_vault());
        self.page_action("rename", |page| page.files.rename_selected());
        self.page_action("properties", |page| page.files.show_properties());
        self.page_action("delete", |page| page.files.delete_selected());
        self.page_action("copy-path", |page| page.files.copy_path());

        let copy_link = gio::SimpleAction::new("copy-link", Some(&u32::static_variant_type()));
        copy_link.connect_activate(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_, hours| {
                if let (Some(page), Some(hours)) = (window.selected(), hours.and_then(|h| h.get()))
                {
                    page.files.copy_link(hours);
                }
            }
        ));
        self.window.add_action(&copy_link);

        let hash = gio::SimpleAction::new("hash", Some(&u32::static_variant_type()));
        hash.connect_activate(glib::clone!(
            #[weak(rename_to = window)]
            self,
            move |_, index| {
                let index = index.and_then(|index| index.get::<u32>());
                let algorithm = index.and_then(|index| HashAlgorithm::ALL.get(index as usize));
                if let (Some(page), Some(algorithm)) = (window.selected(), algorithm) {
                    page.files.calculate_hashes(*algorithm);
                }
            }
        ));
        self.window.add_action(&hash);

        self.place_action("server-open", |window, place| window.open_place(place));
        self.place_action("server-open-in-tab", |window, place| {
            window.new_tab(true).open(place.server, place.folder);
        });
        self.place_action("server-reveal", |window, place| {
            if let Some(connection) = window.ui.app.connection(place.server.id) {
                drives::reveal(window, Vec::new(), place.folder, &connection);
            }
        });
        self.place_action("server-open-in-editor", |window, place| {
            let editor = window.ui.editors().folder;
            let connection = window.ui.app.connection(place.server.id);
            let (Some(connection), Some(_)) = (connection, &editor) else { return };
            if place.folder.is_some() {
                drives::open(window, Vec::new(), place.folder, &connection, editor);
            } else {
                window.at_start(connection, move |window, folder, connection| {
                    drives::open(window, Vec::new(), folder, connection, editor);
                });
            }
        });
        self.place_action("server-unpin", |window, place| {
            window.ui.app.unpin(place.server.id, place.folder.as_slice());
        });
        self.server_action("server-edit", |window, server| window.present_form(Some(server)));
        self.server_action("server-shell", |window, server| window.open_shell(&server));
        self.server_action("server-remove", |window, server| window.remove_server(server));
        self.server_action("server-disconnect", |window, server| {
            if let Some(connection) = window.ui.app.connection(server.id) {
                window.disconnect(connection);
            }
        });

        self.switch("show-hidden", |value| SettingChange::ShowHiddenFiles { value });
        self.switch("folders-on-top", |value| SettingChange::FoldersOnTop { value });
        self.show_settings();
    }

    fn simple_action(&self, name: &str) -> Option<gio::SimpleAction> {
        self.window.lookup_action(name).and_downcast()
    }

    fn show_settings(&self) {
        let settings = self.ui.app.settings();
        for (name, is_on) in [
            ("show-hidden", settings.show_hidden_files),
            ("folders-on-top", settings.folders_on_top),
        ] {
            if let Some(action) = self.simple_action(name) {
                action.set_state(&is_on.to_variant());
            }
        }
        self.show_editors();
    }

    /// Commands for apps have their names in them.
    pub fn show_editors(&self) {
        let editors = self.ui.editors();
        self.editor_menu.remove_all();
        for (editor, action) in [(editors.text, "win.edit"), (editors.folder, "win.open-in-editor")]
        {
            if let Some(editor) = editor {
                let item = gio::MenuItem::new(Some(&open_in(&editor)), Some(action));
                item.set_attribute_value("hidden-when", Some(&"action-disabled".to_variant()));
                self.editor_menu.append_item(&item);
            }
        }
        if let Some(page) = self.selected() {
            self.update_actions(&page);
        }
    }

    fn show_pin(&self, is_pinned: bool) {
        let label = if is_pinned { text!("Un_pin from Sidebar") } else { text!("_Pin to Sidebar") };
        // There is nothing in it at first, and GIO crashes when asked for an item that does not exist.
        let is_empty = self.pin_menu.n_items() == 0;
        let shown =
            if is_empty { None } else { self.pin_menu.item_attribute_value(0, "label", None) };
        // The menu may be open.
        if shown.and_then(|shown| shown.get::<String>()).as_ref() != Some(&label) {
            self.pin_menu.remove_all();
            self.pin_menu.append(Some(&label), Some("win.pin"));
        }
    }

    /// After the path. Most servers have no links, and need not say so.
    fn show_links(&self, are_possible: bool) {
        const POSITION: i32 = 1;
        let are_shown = self.copy_menu.item_link(POSITION, "submenu").is_some();
        // The menu may be open.
        if are_possible == are_shown {
            return;
        }
        if are_shown {
            self.copy_menu.remove(POSITION);
            return;
        }
        let times = gio::Menu::new();
        for (label, hours) in [
            (text!("Valid for 1 Hour"), 1_u32),
            (text!("Valid for 1 Day"), 24),
            (text!("Valid for 7 Days"), 7 * 24),
        ] {
            let item = gio::MenuItem::new(Some(&label), None);
            item.set_action_and_target_value(Some("win.copy-link"), Some(&hours.to_variant()));
            times.append_item(&item);
        }
        self.copy_menu.insert_submenu(POSITION, Some(&text!("Copy Lin_k")), &times);
    }

    fn update_actions(&self, page: &Page) {
        let is_ready = page.is_ready();
        let selected = page.files.selected();
        let is_any = is_ready && !selected.is_empty();
        let can_change = is_any && page.files.can_change_selected();
        let can_add = is_ready && page.files.can_add();
        let editors = self.ui.editors();
        let has_files = selected.iter().any(|node| !node.item.borrow().is_folder());
        let has_projects = is_ready && !page.files.projects().is_empty();
        let pinnable = self.pinnable(page);
        let can_link = is_ready && page.files.can_copy_link();
        self.show_links(can_link);
        self.show_pin(pinnable.as_ref().is_some_and(|(_, _, are_pinned)| *are_pinned));
        for (name, is_possible) in [
            ("back", page.can_go_back()),
            ("forward", page.can_go_forward()),
            ("up", page.can_go_up()),
            ("home", !page.is_empty()),
            ("refresh", !page.is_empty()),
            ("shell", page.server().is_some_and(|server| self.can_open_shell(&server))),
            ("sudo", page.offers_sudo()),
            ("exit-sudo", page.is_elevated()),
            ("disconnect", !page.is_empty()),
            ("stop", page.is_busy() || page.files.is_busy()),
            ("go-to-folder", page.folder().is_some() && !page.is_empty()),
            ("search", is_ready),
            ("open", is_any),
            ("show-original", is_ready && page.files.can_show_original()),
            ("show-location", is_ready && page.files.can_show_location()),
            ("reveal", is_ready && !page.is_elevated()),
            ("edit", is_any && has_files && editors.text.is_some()),
            ("open-in-editor", !page.is_elevated() && has_projects && editors.folder.is_some()),
            ("pin", pinnable.is_some()),
            ("open-in-tab", is_ready && selected.iter().any(|n| n.item.borrow().is_folder())),
            ("download", is_any),
            ("download-to", is_any),
            ("copy-path", is_any),
            ("copy-link", can_link),
            ("hash", is_ready && page.files.can_calculate_hashes()),
            ("rename", can_change && selected.len() == 1),
            ("properties", is_any),
            ("delete", can_change),
            ("new-folder", can_add),
            ("new-symlink", can_add && page.files.supports_symlinks()),
            ("new-vault", can_add && page.files.can_add_vault()),
            ("lock-vault", page.can_lock_vault()),
            ("upload", can_add),
            ("upload-folders", can_add),
            ("paste", can_add),
            // Whatever is in here may be sent elsewhere, even if nothing can be added.
            ("sync", self.syncable(page).is_some()),
        ] {
            if let Some(action) = self.simple_action(name) {
                action.set_enabled(is_possible);
            }
        }
    }

    fn choose_uploads(self: &Rc<Self>, are_folders: bool) {
        let Some(page) = self.selected() else { return };
        // It may be somewhere else by the time something is chosen.
        let folder = page.folder();
        let dialog = gtk::FileDialog::builder().accept_label(text!("_Upload")).modal(true).build();
        glib::spawn_future_local(glib::clone!(
            #[strong(rename_to = window)]
            self,
            async move {
                let chosen = match are_folders {
                    true => dialog.select_multiple_folders_future(Some(&window.window)).await,
                    false => dialog.open_multiple_future(Some(&window.window)).await,
                };
                let Ok(files) = chosen else { return };
                let files = files.iter::<gio::File>().flatten();
                page.files.upload(files.filter_map(|file| file.path()).collect(), folder);
            }
        ));
    }

    fn choose_download_folder(self: &Rc<Self>) {
        let Some(page) = self.selected() else { return };
        let dialog =
            gtk::FileDialog::builder().accept_label(text!("_Download")).modal(true).build();
        glib::spawn_future_local(glib::clone!(
            #[strong(rename_to = window)]
            self,
            async move {
                let chosen = dialog.select_folder_future(Some(&window.window)).await;
                if let Some(folder) = chosen.ok().and_then(|folder| folder.path()) {
                    page.files.download_selected(Some(folder));
                }
            }
        ));
    }

    fn go_to_folder(self: &Rc<Self>) {
        let Some(page) = self.selected() else { return };
        let (Some(server), Some(current)) = (page.server(), page.folder()) else { return };
        glib::spawn_future_local(glib::clone!(
            #[strong(rename_to = window)]
            self,
            async move {
                let path = current.to_string();
                let text = questions::text(
                    &window,
                    &text!("Go to Folder"),
                    &text!("Path"),
                    &path,
                    &text!("_Go"),
                )
                .await;
                let Some(text) = text else { return };
                page.open_folder(server.typed_folder(&text, &current), None);
            }
        ));
    }

    fn paste(self: &Rc<Self>) {
        let Some(page) = self.selected() else { return };
        let folder = page.folder();
        let clipboard = self.window.clipboard();
        glib::spawn_future_local(async move {
            let kind = gdk::FileList::static_type();
            let value = clipboard.read_value_future(kind, glib::Priority::DEFAULT).await;
            let files = value.ok().and_then(|value| value.get::<gdk::FileList>().ok());
            if let Some(files) = files {
                let files = files.files().iter().filter_map(|file| file.path()).collect();
                page.files.upload(files, folder);
            }
        });
    }

    // Closing

    fn close_requested(self: &Rc<Self>) -> glib::Propagation {
        let is_end = self.ui.is_last() && !self.ui.app.settings().stay_in_background;
        let warning = self.ui.app.quit_warning().filter(|_| is_end);
        let Some(warning) = warning.filter(|_| !self.may_close.get()) else {
            let pages = self.pages();
            self.ui.closed(self);
            for page in pages {
                self.ui.remove_page(page.widget.upcast_ref());
            }
            return glib::Propagation::Proceed;
        };
        glib::spawn_future_local(glib::clone!(
            #[strong(rename_to = window)]
            self,
            async move {
                if window.confirm_quit(&warning).await {
                    window.may_close.set(true);
                    window.window.close();
                }
            }
        ));
        glib::Propagation::Stop
    }

    pub async fn confirm_quit(&self, warning: &str) -> bool {
        questions::confirm(self, &text!("Quit Starport?"), warning, &text!("_Quit")).await
    }
}

/// Not right away: the event that closes a popover still needs it, and what was chosen in a menu is only
/// carried out after this.
pub fn unparent_when_closed(popover: &impl IsA<gtk::Popover>) {
    popover.connect_closed(|popover| {
        let popover = popover.clone().upcast::<gtk::Popover>();
        glib::idle_add_local_once(move || popover.unparent());
    });
}

#[cfg(test)]
impl Window {
    pub(crate) fn transfer_list(&self) -> Rc<TransferList> {
        self.transfers.clone()
    }

    pub(crate) fn close_for_test(&self) {
        self.may_close.set(true);
        self.window.close();
    }
}

#[cfg(test)]
pub(crate) fn test_window_behaviors(ui: &Rc<Ui>) {
    let window = ui.open_window();
    let tab_a = window.selected().expect("first tab");
    let tab_b = window.new_tab(false);

    // Switching tabs clears search on the tab being left.
    window.search_bar.set_search_mode(true);
    window.search.set_text("log");
    tab_a.files.set_search("log");
    assert!(tab_a.files.has_search());
    let b_page = window.tab(&tab_b).expect("second tab");
    window.tabs.set_selected_page(&b_page);
    assert!(!window.search_bar.is_search_mode());
    assert!(!tab_a.files.has_search(), "leaving tab A must clear its search filter");
    assert!(!tab_b.files.has_search());

    // Expanded folder removed during a refresh is not reloaded.
    let server = SavedServer { host: "example.org".into(), ..Default::default() };
    ui.app.save_server(server.clone()).unwrap();
    let connection = ui.app.open(&server).unwrap();
    crate::files::test_removed_expanded_folder_is_not_reloaded(&tab_a.files, &connection);
    crate::files::test_only_rows_that_are_shown_are_followed(&tab_a.files, &connection);

    // Drops from another server ask what to do.
    let elsewhere = SavedServer { host: "example.net".into(), ..Default::default() };
    ui.app.save_server(elsewhere.clone()).unwrap();
    let other = ui.app.open(&elsewhere).unwrap();
    crate::files::test_drops_from_another_server_can_be_copied_or_moved(
        &tab_a.files,
        ui,
        &connection,
        &other,
    );

    // History navigation resolves the current saved server by id rather than using the stale copy.
    tab_b.record_for_test(server.clone(), "/srv");
    tab_b.record_for_test(server.clone(), "/srv/www");
    let mut edited = server.clone();
    edited.name = "Updated".into();
    edited.port = Some(2222);
    ui.app.save_server(edited.clone()).unwrap();
    tab_b.step_back_for_test();
    assert_eq!(tab_b.server(), Some(edited));

    // Pinned folders are below their server.
    let places = || {
        let places = window.shown_servers.borrow();
        places.iter().map(|place| place.folder.clone()).collect::<Vec<_>>()
    };
    let pinned = RemotePath::from("/srv/www");
    ui.app.pin(&server, std::slice::from_ref(&pinned)).unwrap();
    window.reload_servers();
    assert_eq!(places(), [None, Some(pinned.clone()), None]);
    assert!(window.servers.row_at_index(2).is_some() && window.servers.row_at_index(3).is_none());
    let target = (server.id.to_string(), pinned.as_bytes()).to_variant();
    let action = window.simple_action("server-unpin").expect("an action");
    action.activate(Some(&target));
    window.reload_servers();
    assert_eq!(places(), [None, None]);

    // Servers can be rearranged, and take their folders along.
    ui.app.pin(&server, std::slice::from_ref(&pinned)).unwrap();
    window.reload_servers();
    assert_eq!(window.server_rows(), [(0, 1), (2, 2)]);
    window.mark_gap(Some(2));
    assert!(window.servers.row_at_index(2).unwrap().has_css_class("drop-below"));
    window.mark_gap(None);
    assert!(!window.servers.row_at_index(2).unwrap().has_css_class("drop-below"));
    assert!(window.move_server(server.id, 2));
    window.reload_servers();
    assert_eq!(places(), [None, None, Some(pinned.clone())]);
    assert_eq!(ui.app.servers()[1].id, server.id);
    assert!(window.move_server(server.id, 0));
    assert_eq!(ui.app.servers()[0].id, server.id);

    // Disconnecting leaves no path or history that could reopen the server.
    let tab = window.new_tab(true);
    tab.record_for_test(elsewhere.clone(), "/");
    tab.record_for_test(elsewhere.clone(), "/srv");
    tab.open(elsewhere.clone(), Some("/srv/www".into()));
    tab.go_back();
    assert!(tab.can_go_back() && tab.can_go_forward());
    ui.app.close(&other);
    tab.heard(&Change::Closed(other));
    assert!(tab.is_empty() && tab.server().is_none() && tab.folder().is_none());
    assert!(!tab.can_go_back() && !tab.can_go_forward() && !tab.can_go_up());
    tab.go_back();
    tab.go_forward();
    assert!(ui.app.connection(elsewhere.id).is_none());

    window.close_for_test();
}
