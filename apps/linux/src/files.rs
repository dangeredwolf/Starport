//! The files in a folder, with folders inside it opening in place as in Files.

use std::{
    cell::{Cell, OnceCell, RefCell},
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    rc::{Rc, Weak},
    sync::{Arc, Mutex},
    time::Duration,
};

use adw::prelude::*;
use gtk::{gdk, gio, glib, pango};
use starport_app::{
    ClickAction, ConflictRule, Connection, FileItem, FileOrder, Measured, Search, SearchState, SortKey,
    bytes, name_or_count, number, run,
};
use starport_core::{EntryKind, Error, ErrorKind, Existing, HashAlgorithm, RemotePath, vault};
use starport_text::{localize, plural, text, text_later};

use crate::{
    Dragged, apps, drives, hashes, kinds,
    page::Page,
    properties::{self, Properties},
    questions, settings,
    window::{Window, unparent_when_closed},
};

/// A row, and what is inside it once it has been opened.
pub struct Node {
    pub item: RefCell<FileItem>,
    pub path: RemotePath,
    /// Where it is, if it was found by searching.
    location: Option<String>,
    look: RefCell<kinds::Look>,
    /// Compares names the way the user's language does, and numbers in them by value.
    name_key: glib::FilenameCollationKey,
    /// What is inside, each a `BoxedAnyObject` with an `Rc<Node>`.
    children: gio::ListStore,
    /// The children that are not filtered out. This is what the list is made of.
    visible: OnceCell<gtk::FilterListModel>,
    is_loaded: Cell<bool>,
    loading: RefCell<Option<glib::JoinHandle<()>>>,
}

impl Node {
    fn new(path: RemotePath, item: FileItem, location: Option<String>) -> Rc<Self> {
        Rc::new(Self {
            path,
            location,
            look: RefCell::new(kinds::look(&item)),
            name_key: glib::FilenameCollationKey::from(&item.name),
            item: RefCell::new(item),
            children: gio::ListStore::new::<glib::BoxedAnyObject>(),
            visible: OnceCell::new(),
            is_loaded: Cell::new(false),
            loading: RefCell::default(),
        })
    }

    fn is_folder(&self) -> bool {
        self.item.borrow().is_folder()
    }

    fn child_nodes(&self) -> Vec<Rc<Node>> {
        self.children.iter::<glib::Object>().flatten().map(|child| node(&child)).collect()
    }

    /// This and everything loaded further down.
    fn loaded_folders(self: &Rc<Self>) -> Vec<Rc<Node>> {
        if !self.is_loaded.get() {
            return Vec::new();
        }
        let mut folders = vec![self.clone()];
        for child in self.child_nodes() {
            folders.extend(child.loaded_folders());
        }
        folders
    }

    /// For what is not a row itself.
    fn top(path: RemotePath) -> Rc<Self> {
        let item = FileItem {
            raw_name: Vec::new(),
            name: String::new(),
            kind: EntryKind::Directory,
            size: None,
            modified: None,
            mode: None,
        };
        Self::new(path, item, None)
    }

    /// Takes over a new listing. Returns whether the order may have changed.
    fn update(&self, items: &[FileItem]) -> bool {
        self.take_over(items.iter().map(|item| (self.path.join(&item.raw_name), item, None)))
    }

    /// The same for what was found by searching.
    fn update_found(&self, state: &SearchState) -> bool {
        self.take_over(
            state.hits.iter().map(|hit| (hit.path.clone(), &hit.item, Some(&*hit.location))),
        )
    }

    /// Rows of things that are still there stay the same, which keeps them selected, and folders open.
    fn take_over<'a>(
        &self,
        items: impl Iterator<Item = (RemotePath, &'a FileItem, Option<&'a str>)>,
    ) -> bool {
        let items: Vec<_> = items.collect();
        // S3 can list an object and a folder with the same name.
        let mut new: [HashMap<&RemotePath, &FileItem>; 2] = Default::default();
        let group = |item: &FileItem| usize::from(item.is_folder());
        for (path, item, _) in &items {
            new[group(item)].insert(path, item);
        }
        let mut has_changed = false;
        let mut at = 0;
        while let Some(object) = self.children.item(at) {
            let child = node(&object);
            let kept = {
                let old = child.item.borrow();
                new[group(&old)].remove(&child.path)
            };
            match kept {
                Some(item) => {
                    if *child.item.borrow() != *item {
                        child.item.replace(item.clone());
                        child.look.replace(kinds::look(item));
                        has_changed = true;
                        // Shows the row anew.
                        self.children.items_changed(at, 0, 0);
                    }
                    at += 1;
                }
                None => {
                    child.stop();
                    self.children.remove(at);
                }
            }
        }
        // In one go, as each change makes the list look at everything again.
        let added: Vec<_> = items
            .iter()
            .filter(|(path, item, _)| new[group(item)].contains_key(path))
            .map(|(path, item, location)| {
                let location = location.map(Into::into);
                let node = Node::new(path.clone(), (*item).clone(), location);
                glib::BoxedAnyObject::new(node)
            })
            .collect();
        self.children.splice(self.children.n_items(), 0, &added);
        self.is_loaded.set(true);
        has_changed
    }

    fn stop(&self) {
        if let Some(loading) = self.loading.take() {
            loading.abort();
        }
        for child in self.child_nodes() {
            child.stop();
        }
    }
}

/// What is behind a row or an item of the lists here.
fn node(object: &glib::Object) -> Rc<Node> {
    let item = object.downcast_ref::<gtk::TreeListRow>().and_then(|row| row.item());
    let object = item.as_ref().unwrap_or(object);
    let boxed = object.downcast_ref::<glib::BoxedAnyObject>().expect("only nodes are in here");
    boxed.borrow::<Rc<Node>>().clone()
}

struct Column {
    key: SortKey,
    title: &'static str,
    width: i32,
}

const COLUMNS: [Column; 5] = [
    Column { key: SortKey::Name, title: text_later!("Name"), width: -1 },
    Column { key: SortKey::Modified, title: text_later!("Modified"), width: 170 },
    Column { key: SortKey::Size, title: text_later!("Size"), width: 100 },
    Column { key: SortKey::Kind, title: text_later!("Kind"), width: 170 },
    Column { key: SortKey::Permissions, title: text_later!("Permissions"), width: 110 },
];

struct ShownCell {
    key: SortKey,
    widget: glib::WeakRef<gtk::Widget>,
    cell: glib::WeakRef<gtk::ColumnViewCell>,
}

/// Looking for files in the folder that is shown and below it.
struct Searching {
    search: Search,
    /// Has everything that was found, and takes the place of the folder.
    found: Rc<Node>,
    state: SearchState,
    task: glib::JoinHandle<()>,
}

impl Drop for Searching {
    fn drop(&mut self) {
        self.task.abort();
        self.found.stop();
    }
}

pub struct FileList {
    page: Weak<Page>,
    pub view: gtk::ColumnView,
    pub scroller: gtk::ScrolledWindow,
    selection: gtk::MultiSelection,
    top: gio::ListStore,
    columns: Vec<gtk::ColumnViewColumn>,
    filter: gtk::CustomFilter,
    sorter: gtk::CustomSorter,
    order: Rc<Cell<FileOrder>>,
    search_text: RefCell<String>,
    searching: RefCell<Option<Searching>>,
    shows_hidden: Rc<Cell<bool>>,
    root: RefCell<Option<Rc<Node>>>,
    connection: RefCell<Option<Arc<Connection>>>,
    /// The cells that exist, to find out what is under the pointer.
    cells: RefCell<Vec<ShownCell>>,
    menu: gtk::PopoverMenu,
    /// How many short things are being done on the server.
    working: Cell<u32>,
    /// Where something would go if it was dropped now.
    drop_row: RefCell<Option<gtk::Widget>>,
}

impl FileList {
    pub fn new(page: Weak<Page>, menu: &gio::Menu) -> Rc<Self> {
        let order = Rc::new(Cell::new(FileOrder {
            key: SortKey::Name,
            ascending: true,
            folders_on_top: true,
        }));
        let sorter = gtk::CustomSorter::new(glib::clone!(
            #[strong]
            order,
            move |a, b| {
                let (a, b) = (node(a), node(b));
                let order = order.get().compare(
                    (&a.item.borrow(), &a.name_key, &a.look.borrow().description),
                    (&b.item.borrow(), &b.name_key, &b.look.borrow().description),
                );
                order.into()
            }
        ));
        let shows_hidden: Rc<Cell<bool>> = Rc::default();
        let filter = gtk::CustomFilter::new(glib::clone!(
            #[strong]
            shows_hidden,
            move |object| shows_hidden.get() || !node(object).item.borrow().is_hidden()
        ));

        let top = gio::ListStore::new::<gio::ListModel>();
        let flat = gtk::FlattenListModel::new(Some(top.clone()));
        let tree = gtk::TreeListModel::new(flat, false, false, {
            let filter = filter.clone();
            // Asked about every folder that comes into view, to see whether it can be opened. What is
            // in it is only loaded once it is.
            move |object| {
                let node = node(object);
                node.is_folder().then(|| visible(&node, &filter).upcast())
            }
        });
        let sorted = gtk::SortListModel::new(
            Some(tree),
            Some(gtk::TreeListRowSorter::new(Some(sorter.clone()))),
        );
        let selection = gtk::MultiSelection::new(Some(sorted));

        let view = gtk::ColumnView::new(Some(selection.clone()));
        view.add_css_class("files");
        view.set_enable_rubberband(true);
        view.set_reorderable(true);
        view.set_vexpand(true);
        view.update_property(&[gtk::accessible::Property::Label(&text!("Files"))]);
        let scroller = gtk::ScrolledWindow::builder().child(&view).build();
        let popover = gtk::PopoverMenu::from_model(Some(menu));
        popover.set_has_arrow(false);
        popover.set_halign(gtk::Align::Start);
        popover.set_parent(&scroller);

        let list = Rc::new(Self {
            page,
            view,
            scroller,
            selection,
            top,
            columns: COLUMNS.iter().map(column).collect(),
            filter,
            sorter,
            order,
            search_text: RefCell::default(),
            searching: RefCell::default(),
            shows_hidden,
            root: RefCell::default(),
            connection: RefCell::default(),
            cells: RefCell::default(),
            menu: popover,
            working: Cell::default(),
            drop_row: RefCell::default(),
        });
        for (column, spec) in list.columns.iter().zip(&COLUMNS) {
            column.set_factory(Some(&list.factory(spec.key)));
            list.view.append_column(column);
        }
        list.view.sort_by_column(list.columns.first(), gtk::SortType::Ascending);
        list.watch();
        list.accept_drops();
        list.offer_drags();
        list
    }

    pub fn dispose(&self) {
        self.clear();
        self.menu.unparent();
    }

    fn factory(self: &Rc<Self>, key: SortKey) -> gtk::SignalListItemFactory {
        let factory = gtk::SignalListItemFactory::new();
        let list = Rc::downgrade(self);
        factory.connect_setup(move |_, object| {
            let cell = object.downcast_ref::<gtk::ColumnViewCell>().expect("cells for columns");
            let widget: gtk::Widget = if key == SortKey::Name {
                let content = gtk::Box::new(gtk::Orientation::Horizontal, 6);
                content.append(&gtk::Image::new());
                let label = gtk::Label::builder()
                    .xalign(0.0)
                    .ellipsize(pango::EllipsizeMode::Middle)
                    .hexpand(true)
                    .build();
                label.set_has_tooltip(true);
                label.connect_query_tooltip(|label, _, _, _, tooltip| {
                    tooltip.set_text(Some(&label.label()));
                    label.layout().is_ellipsized()
                });
                let names = gtk::Box::new(gtk::Orientation::Vertical, 0);
                names.set_valign(gtk::Align::Center);
                names.append(&label);
                // Only for what was found by searching.
                let location = gtk::Label::builder()
                    .xalign(0.0)
                    // The end tells more about where something is.
                    .ellipsize(pango::EllipsizeMode::Start)
                    .css_classes(["caption", "dim-label"])
                    .build();
                names.append(&location);
                content.append(&names);
                let expander = gtk::TreeExpander::new();
                expander.set_child(Some(&content));
                expander.set_indent_for_icon(true);
                let followed = RefCell::default();
                expander.connect_list_row_notify(glib::clone!(
                    #[strong]
                    list,
                    move |expander| follow(expander, &followed, &list)
                ));
                expander.upcast()
            } else {
                gtk::Label::builder()
                    .xalign(if key == SortKey::Size { 1.0 } else { 0.0 })
                    .ellipsize(pango::EllipsizeMode::End)
                    .css_classes(["dim-label", "numeric"])
                    .build()
                    .upcast()
            };
            cell.set_child(Some(&widget));
            if let Some(list) = list.upgrade() {
                let mut cells = list.cells.borrow_mut();
                cells.retain(|cell| cell.widget.upgrade().is_some());
                cells.push(ShownCell { key, widget: widget.downgrade(), cell: cell.downgrade() });
            }
        });
        factory.connect_bind(move |_, object| {
            let cell = object.downcast_ref::<gtk::ColumnViewCell>().expect("cells for columns");
            let (Some(item), Some(child)) = (cell.item(), cell.child()) else { return };
            show(&child, key, &item);
        });
        factory.connect_unbind(move |_, object| {
            let cell = object.downcast_ref::<gtk::ColumnViewCell>().expect("cells for columns");
            if let Some(expander) = cell.child().and_downcast::<gtk::TreeExpander>() {
                expander.set_list_row(None);
            }
        });
        factory
    }

    fn watch(self: &Rc<Self>) {
        self.selection.connect_selection_changed(glib::clone!(
            #[weak(rename_to = list)]
            self,
            move |_, _, _| list.changed()
        ));
        self.selection.connect_items_changed(glib::clone!(
            #[weak(rename_to = list)]
            self,
            move |_, _, _, _| list.changed()
        ));
        self.view.connect_activate(glib::clone!(
            #[weak(rename_to = list)]
            self,
            move |_, position| {
                if let Some(object) = list.selection.item(position) {
                    list.activate(&[node(&object)]);
                }
            }
        ));
        if let Some(sorter) = self.view.sorter().and_downcast::<gtk::ColumnViewSorter>() {
            sorter.connect_changed(glib::clone!(
                #[weak(rename_to = list)]
                self,
                move |sorter, _| {
                    let Some(column) = sorter.primary_sort_column() else { return };
                    let index = list.columns.iter().position(|other| *other == column);
                    let mut order = list.order.get();
                    order.key = index.map_or(SortKey::Name, |index| COLUMNS[index].key);
                    order.ascending = sorter.primary_sort_order() == gtk::SortType::Ascending;
                    list.rearrange(order);
                }
            ));
        }

        let click = gtk::GestureClick::builder().button(gdk::BUTTON_SECONDARY).build();
        click.set_propagation_phase(gtk::PropagationPhase::Capture);
        click.connect_pressed(glib::clone!(
            #[weak(rename_to = list)]
            self,
            move |gesture, _, x, y| {
                gesture.set_state(gtk::EventSequenceState::Claimed);
                match list.row_at(x, y) {
                    Some((position, _)) if !list.selection.is_selected(position) => {
                        list.selection.select_item(position, true);
                    }
                    Some(_) => {}
                    None => {
                        list.selection.unselect_all();
                    }
                }
                list.show_menu(x, y);
            }
        ));
        self.view.add_controller(click);

        // Not for the whole window, where some of these mean something to text fields.
        let keys = gtk::ShortcutController::new();
        for (key, action) in [
            ("F2", "win.rename"),
            ("<Alt>Return", "win.properties"),
            ("Delete", "win.delete"),
            ("KP_Delete", "win.delete"),
            ("BackSpace", "win.up"),
            ("<Control>v", "win.paste"),
            ("<Control><Shift>c", "win.copy-path"),
        ] {
            keys.add_shortcut(gtk::Shortcut::new(
                gtk::ShortcutTrigger::parse_string(key),
                Some(gtk::NamedAction::new(action)),
            ));
        }
        self.view.add_controller(keys);
        let menu_key = gtk::EventControllerKey::new();
        menu_key.connect_key_pressed(glib::clone!(
            #[weak(rename_to = list)]
            self,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |_, key, _, state| {
                let is_menu = key == gdk::Key::Menu
                    || (key == gdk::Key::F10 && state.contains(gdk::ModifierType::SHIFT_MASK));
                if !is_menu {
                    return glib::Propagation::Proceed;
                }
                list.show_menu(24.0, 48.0);
                glib::Propagation::Stop
            }
        ));
        self.view.add_controller(menu_key);
    }

    /// Where a menu for this point of the list goes.
    fn on_scroller(&self, x: f64, y: f64) -> Option<gdk::Rectangle> {
        let point = gtk::graphene::Point::new(x as f32, y as f32);
        let point = self.view.compute_point(&self.scroller, &point)?;
        Some(gdk::Rectangle::new(point.x() as i32, point.y() as i32, 1, 1))
    }

    fn show_menu(&self, x: f64, y: f64) {
        let Some(at) = self.on_scroller(x, y) else { return };
        self.menu.set_pointing_to(Some(&at));
        self.menu.popup();
    }

    fn changed(&self) {
        if let Some(page) = self.page.upgrade() {
            page.files_changed();
        }
    }

    // Contents

    pub fn clear(&self) {
        self.end_search();
        if let Some(root) = self.root.take() {
            root.stop();
        }
        self.connection.replace(None);
        self.top.remove_all();
    }

    /// The same server as root. What is shown stays.
    pub fn go_on(&self, connection: &Arc<Connection>) {
        if self.root.borrow().is_some() {
            self.connection.replace(Some(connection.clone()));
        }
        if let Some(searching) = &*self.searching.borrow() {
            connection.go_on_searching(&searching.search);
        }
    }

    /// Shows a folder, or updates it if it is already shown. Returns whether it is a new one.
    pub fn show(
        self: &Rc<Self>,
        items: &[FileItem],
        folder: &RemotePath,
        connection: &Arc<Connection>,
        select: Option<&[u8]>,
    ) -> bool {
        let is_shown = self.root.borrow().as_ref().is_some_and(|root| root.path == *folder)
            && self
                .connection
                .borrow()
                .as_ref()
                .is_some_and(|other| Arc::ptr_eq(other, connection));
        if !is_shown {
            self.clear();
            self.connection.replace(Some(connection.clone()));
            let root = Node::top(folder.clone());
            root.update(items);
            // Only now, so that the list is put in order once.
            self.top.append(&visible(&root, &self.filter));
            self.root.replace(Some(root));
        } else if let Some(root) = self.root.borrow().clone() {
            self.update(&root, items);
            // What is open further down may have changed as well.
            self.reload_children(&root);
        }
        self.search_if_possible();
        if let Some(name) = select {
            self.select(&folder.join(name));
        } else if !is_shown && self.selection.n_items() > 0 {
            self.view.scroll_to(0, None, gtk::ListScrollFlags::FOCUS, None);
        }
        self.changed();
        !is_shown
    }

    fn update(&self, node: &Rc<Node>, items: &[FileItem]) {
        if node.update(items) {
            self.rows_changed();
        }
    }

    /// What some rows stand for is not what it was.
    fn rows_changed(&self) {
        self.sorter.changed(gtk::SorterChange::Different);
        self.filter.changed(gtk::FilterChange::Different);
        self.refresh_cells();
    }

    /// Cells do not notice when only the content of their row changes.
    fn refresh_cells(&self) {
        for shown in self.cells.borrow().iter() {
            let item = shown.cell.upgrade().and_then(|cell| cell.item());
            if let (Some(widget), Some(item)) = (shown.widget.upgrade(), item) {
                show(&widget, shown.key, &item);
            }
        }
    }

    /// Reloads loaded sub-folders top-down, so ones dropped by their parent are not listed.
    fn reload_children(self: &Rc<Self>, parent: &Rc<Node>) {
        for child in parent.child_nodes() {
            if child.is_loaded.get() {
                self.load(&child, true, true);
            }
        }
    }

    fn load(self: &Rc<Self>, node: &Rc<Node>, fresh: bool, cascade: bool) {
        let Some(connection) = self.connection.borrow().clone() else { return };
        let work = run(connection.contents(node.path.clone(), fresh));
        let (list, target) = (Rc::downgrade(self), node.clone());
        let loading = glib::spawn_future_local(async move {
            let result = work.await;
            let Some(list) = list.upgrade() else { return };
            target.loading.take();
            match result {
                Ok(items) => {
                    list.update(&target, &items);
                    if cascade {
                        list.reload_children(&target);
                    }
                }
                Err(error) => {
                    if let Some(row) = list.row(&target.path) {
                        row.set_expanded(false);
                    }
                    if error.kind != ErrorKind::Cancelled {
                        let name = target.item.borrow().name.clone();
                        list.complain(&text!("Couldn't open “{name}”"), &error.message);
                    }
                }
            }
            list.changed();
        });
        if let Some(earlier) = node.loading.replace(Some(loading)) {
            earlier.abort();
        }
        self.changed();
    }

    /// Something in a folder changed. The one that is shown is not our business.
    pub fn folder_changed(self: &Rc<Self>, folder: &RemotePath) {
        let Some(root) = self.root.borrow().clone() else { return };
        let mut open = root.loaded_folders();
        if let Some(searching) = &*self.searching.borrow() {
            open.extend(searching.found.child_nodes().iter().flat_map(Node::loaded_folders));
        }
        for node in open.iter().skip(1).filter(|node| node.path == *folder) {
            self.load(node, true, false);
        }
    }

    pub fn is_busy(&self) -> bool {
        fn is_loading(node: &Rc<Node>) -> bool {
            node.loading.borrow().is_some() || node.child_nodes().iter().any(is_loading)
        }
        let searching = self.searching.borrow();
        let is_searching = searching.as_ref().is_some_and(|s| s.state.is_running);
        self.working.get() > 0 || is_searching || self.shown().as_ref().is_some_and(is_loading)
    }

    pub fn stop(&self) {
        if let Some(searching) = &*self.searching.borrow() {
            searching.search.stop();
            searching.found.stop();
        }
        if let Some(root) = &*self.root.borrow() {
            root.stop();
        }
        self.changed();
    }

    // Arrangement

    fn rearrange(&self, order: FileOrder) {
        if self.order.replace(order) != order {
            self.sorter.changed(gtk::SorterChange::Different);
        }
    }

    pub fn arrange(self: &Rc<Self>, folders_on_top: bool, shows_hidden: bool) {
        self.rearrange(FileOrder { folders_on_top, ..self.order.get() });
        if self.shows_hidden.replace(shows_hidden) != shows_hidden {
            self.filter.changed(gtk::FilterChange::Different);
            self.search_again();
            self.changed();
        }
    }

    // Searching

    /// Shows everything with `text` in its name, in the folder that is shown and below it. Without any, it
    /// shows the folder again.
    pub fn set_search(self: &Rc<Self>, text: &str) {
        if *self.search_text.borrow() == text {
            return;
        }
        self.search_text.replace(text.into());
        if text.is_empty() {
            self.end_search();
        } else {
            self.start_search(true);
        }
        self.changed();
    }

    /// Starts over, to notice what others have changed.
    pub fn search_again(self: &Rc<Self>) {
        if self.searching.borrow().is_some() {
            self.start_search(false);
            self.changed();
        }
    }

    /// Once there is something to search in.
    fn search_if_possible(self: &Rc<Self>) {
        if self.has_search() && self.searching.borrow().is_none() {
            self.start_search(false);
        }
    }

    fn start_search(self: &Rc<Self>, may_build_on_previous: bool) {
        let Some((root, connection)) = self.place() else { return };
        let previous = self.searching.take();
        let search = connection.search(
            root.path.clone(),
            &self.search_text.borrow(),
            self.shows_hidden.get(),
            previous.as_ref().filter(|_| may_build_on_previous).map(|old| &old.search),
        );
        let state = search.state();
        let found = Node::top(root.path.clone());
        found.update_found(&state);
        self.top.splice(0, self.top.n_items(), &[visible(&found, &self.filter)]);
        let task = self.follow_search(&search, state.revision);
        self.searching.replace(Some(Searching { search, found, state, task }));
        if self.selection.n_items() > 0 {
            self.view.scroll_to(0, None, gtk::ListScrollFlags::NONE, None);
        }
    }

    fn follow_search(self: &Rc<Self>, search: &Search, revision: u64) -> glib::JoinHandle<()> {
        let list = Rc::downgrade(self);
        let mut news = search.changed(revision);
        glib::spawn_future_local(async move {
            while let Ok(state) = run(news).await {
                let Some(list) = list.upgrade() else { return };
                let found = {
                    let mut searching = list.searching.borrow_mut();
                    let Some(searching) = &mut *searching else { return };
                    news = searching.search.changed(state.revision);
                    searching.state = state.clone();
                    searching.found.clone()
                };
                if found.update_found(&state) {
                    list.rows_changed();
                }
                list.changed();
            }
        })
    }

    fn end_search(&self) {
        if self.searching.take().is_some() {
            let root = self.root.borrow();
            let models: Vec<_> = root.iter().map(|root| visible(root, &self.filter)).collect();
            self.top.splice(0, self.top.n_items(), &models);
        }
    }

    pub fn has_search(&self) -> bool {
        !self.search_text.borrow().is_empty()
    }

    /// How the search is going, without a list of what it has found.
    pub fn search_state(&self) -> Option<SearchState> {
        let searching = self.searching.borrow();
        let state = &searching.as_ref()?.state;
        Some(SearchState { hits: Arc::default(), ..state.clone() })
    }

    /// Goes to where something is that was found.
    pub fn show_location(&self) {
        let selected = self.selected();
        if let ([only], Some(page)) = (selected.as_slice(), self.page.upgrade()) {
            let name = only.path.file_name().map(Into::into);
            let folder = only.path.parent();
            // If it is this one, the search was all that kept it from being shown.
            if page.folder().as_ref() == Some(&folder) {
                if let Some(window) = page.window() {
                    window.end_search(&page);
                }
                self.select(&only.path);
            } else {
                page.open_folder(folder, name);
            }
        }
    }

    pub fn can_show_location(&self) -> bool {
        self.searching.borrow().is_some() && self.selected().len() == 1
    }

    // Selection

    /// What the rows at the top are in: what was found, or the folder.
    fn shown(&self) -> Option<Rc<Node>> {
        let searching = self.searching.borrow();
        searching.as_ref().map(|s| s.found.clone()).or_else(|| self.root.borrow().clone())
    }

    /// How many files were found or are in the folder that is shown, without those in others that are open.
    pub fn count(&self) -> usize {
        let shown = self.shown();
        shown.as_ref().and_then(|top| top.visible.get()).map_or(0, |list| list.n_items() as usize)
    }

    pub fn selected(&self) -> Vec<Rc<Node>> {
        let set = self.selection.selection();
        let Some((positions, first)) = gtk::BitsetIter::init_first(&set) else { return Vec::new() };
        std::iter::once(first)
            .chain(positions)
            .filter_map(|position| self.selection.item(position))
            .map(|object| node(&object))
            .collect()
    }

    /// Without what is inside of something else that is selected.
    fn separate(&self) -> Vec<Rc<Node>> {
        let selected = self.selected();
        let paths: HashSet<_> =
            selected.iter().filter(|node| node.is_folder()).map(|node| node.path.clone()).collect();
        let is_covered = |path: &RemotePath| {
            let ancestry = path.ancestry();
            ancestry[..ancestry.len() - 1].iter().any(|ancestor| paths.contains(ancestor))
        };
        selected.iter().filter(|node| !is_covered(&node.path)).cloned().collect()
    }

    fn window(&self) -> Option<Rc<Window>> {
        self.page.upgrade()?.window()
    }

    /// The folder that is shown, and the connection to its server.
    fn place(&self) -> Option<(Rc<Node>, Arc<Connection>)> {
        self.root.borrow().clone().zip(self.connection.borrow().clone())
    }

    fn position(&self, path: &RemotePath) -> Option<u32> {
        (0..self.selection.n_items())
            .find(|at| self.selection.item(*at).is_some_and(|row| node(&row).path == *path))
    }

    fn row(&self, path: &RemotePath) -> Option<gtk::TreeListRow> {
        self.position(path).and_then(|at| self.selection.item(at)).and_downcast()
    }

    pub fn select(&self, path: &RemotePath) {
        if let Some(position) = self.position(path) {
            let flags = gtk::ListScrollFlags::FOCUS | gtk::ListScrollFlags::SELECT;
            self.view.scroll_to(position, None, flags, None);
        }
    }

    /// The row at some point of the list, and the widget it consists of.
    fn row_at(&self, x: f64, y: f64) -> Option<(u32, gtk::Widget)> {
        let mut widget = self.view.pick(x, y, gtk::PickFlags::DEFAULT)?;
        while widget.css_name() != "row" {
            widget = widget.parent()?;
        }
        let cells = self.cells.borrow();
        let is_here = |cell: &&ShownCell| {
            cell.widget.upgrade().is_some_and(|child| child.is_ancestor(&widget))
        };
        let cell = cells.iter().find(is_here)?.cell.upgrade()?;
        let position = cell.position();
        (position != gtk::INVALID_LIST_POSITION).then_some((position, widget))
    }

    // Opening

    pub fn open_selected(self: &Rc<Self>) {
        self.open_with(&self.selected(), ClickAction::Open);
    }

    /// What a double click does.
    fn activate(self: &Rc<Self>, nodes: &[Rc<Node>]) {
        let Some(window) = self.window() else { return };
        self.open_with(nodes, window.ui().app.settings().double_click);
    }

    /// Goes to a folder. For files, there is a choice.
    fn open_with(self: &Rc<Self>, nodes: &[Rc<Node>], action: ClickAction) {
        let Some(page) = self.page.upgrade() else { return };
        if let [only] = nodes {
            if only.is_folder() {
                page.open_folder(only.path.clone(), None);
                return;
            }
            if only.item.borrow().kind == EntryKind::Symlink {
                let Some(connection) = self.connection.borrow().clone() else { return };
                let (path, only) = (only.path.clone(), only.clone());
                let list = self.clone();
                let target = path.clone();
                self.perform(
                    text!("Couldn't open “{name}”", name = only.item.borrow().name),
                    async move { connection.is_folder(&target).await },
                    move |is_folder| match is_folder {
                        true => page.open_folder(path, None),
                        false => list.open_files(vec![only], action),
                    },
                );
                return;
            }
        }
        self.open_files(nodes.iter().filter(|n| !n.is_folder()).cloned().collect(), action);
    }

    /// Programs and archives are always downloaded.
    fn open_files(&self, nodes: Vec<Rc<Node>>, action: ClickAction) {
        match action {
            ClickAction::Download => self.download(nodes, None),
            ClickAction::Open => {
                let (opened, downloaded): (Vec<_>, Vec<_>) =
                    nodes.into_iter().partition(|n| apps::opens_by_name(&n.item.borrow().name));
                self.open_in_app(&opened, None);
                self.download(downloaded, None);
            }
        }
    }

    /// Opens files right from the server, so that what is saved there is uploaded. Without an app, each in
    /// the one that suits it.
    fn open_in_app(&self, nodes: &[Rc<Node>], app: Option<gio::AppInfo>) {
        let Some(connection) = self.connection.borrow().clone() else { return };
        let Some(window) = self.window() else { return };
        if !nodes.is_empty() {
            let paths = nodes.iter().map(|node| node.path.clone()).collect();
            drives::open(&window, paths, None, &connection, app);
        }
    }

    pub fn edit_selected(&self) {
        let Some(editor) = self.window().and_then(|window| window.ui().editors().text) else {
            return;
        };
        let files: Vec<_> = self.selected().into_iter().filter(|n| !n.is_folder()).collect();
        self.open_in_app(&files, Some(editor));
    }

    /// The folders to open as projects: those that are selected, or the one that is shown.
    pub fn projects(&self) -> Vec<RemotePath> {
        let selected = self.selected();
        if selected.is_empty() {
            return self.root.borrow().iter().map(|root| root.path.clone()).collect();
        }
        selected.iter().filter(|node| node.is_folder()).map(|node| node.path.clone()).collect()
    }

    // Changing things

    /// Does something short on the server, and says so if it fails.
    fn perform<T: Send + 'static>(
        self: &Rc<Self>,
        failure: String,
        work: impl Future<Output = starport_core::Result<T>> + Send + 'static,
        done: impl FnOnce(T) + 'static,
    ) {
        self.working.set(self.working.get() + 1);
        self.changed();
        let work = run(work);
        glib::spawn_future_local(glib::clone!(
            #[strong(rename_to = list)]
            self,
            async move {
                let result = work.await;
                list.working.set(list.working.get() - 1);
                match result {
                    Ok(value) => done(value),
                    Err(error) if error.kind == ErrorKind::Cancelled => {}
                    Err(error) => list.complain(&failure, &error.message),
                }
                list.changed();
            }
        ));
    }

    fn complain(&self, title: &str, detail: &str) {
        if let Some(window) = self.window() {
            questions::complain(&window, title, detail);
        }
    }

    fn can_change(&self, folder: &RemotePath) -> bool {
        self.connection.borrow().as_ref().is_some_and(|c| !c.is_top_list(folder))
    }

    /// To the folder that is shown. It is not while searching, so nobody could tell where things go.
    pub fn can_add(&self) -> bool {
        self.searching.borrow().is_none()
            && self.root.borrow().as_ref().is_some_and(|root| self.can_change(&root.path))
    }

    pub fn can_change_selected(&self) -> bool {
        self.selected().iter().all(|node| self.can_change(&node.path.parent()))
    }

    /// There cannot be a vault in another one.
    pub fn can_add_vault(&self) -> bool {
        let is_in_one = |root: &Rc<Node>| vault::vault_of(&root.path).is_some();
        self.can_add() && !self.root.borrow().as_ref().is_some_and(is_in_one)
    }

    pub fn supports_symlinks(&self) -> bool {
        self.connection.borrow().as_ref().is_some_and(|c| c.supports_symlinks())
    }

    pub fn can_show_original(&self) -> bool {
        let selected = self.selected();
        self.supports_symlinks()
            && matches!(selected.as_slice(), [only] if only.item.borrow().kind == EntryKind::Symlink)
    }

    pub fn show_original(self: &Rc<Self>) {
        let selected = self.selected();
        let [only] = selected.as_slice() else { return };
        let Some((root, connection)) = self.place() else { return };
        let path = only.path.clone();
        let name = only.item.borrow().name.clone();
        let start = root.path.clone();
        let list = self.clone();
        self.working.set(self.working.get() + 1);
        self.changed();
        glib::spawn_future_local(async move {
            let result = {
                let target = path.clone();
                let current = connection.clone();
                let first = run(async move { current.resolve(&target).await }).await;
                match first {
                    Err(error)
                        if error.kind == ErrorKind::PermissionDenied
                            && connection.can_elevate() =>
                    {
                        let page = list.page.upgrade();
                        let task = text!("Following “{name}”");
                        match page {
                            Some(page) => match page.enter_sudo(&connection, Some(&task)).await {
                                Ok(Some(elevated)) => {
                                    let target = path.clone();
                                    run(async move { elevated.resolve(&target).await }).await
                                }
                                Ok(None) => Err(Error::new(ErrorKind::Cancelled, String::new())),
                                Err(sudo_error) => Err(sudo_error),
                            },
                            None => Err(error),
                        }
                    }
                    other => other,
                }
            };
            list.working.set(list.working.get() - 1);
            match result {
                Ok(target) => {
                    let still_here =
                        list.root.borrow().as_ref().is_some_and(|current| current.path == start);
                    if still_here && let Some(page) = list.page.upgrade() {
                        let folder = target.parent();
                        if folder == start {
                            if list.position(&target).is_some() {
                                list.select(&target);
                            } else {
                                page.refresh_and_select(&target);
                            }
                        } else {
                            page.open_folder(folder, target.file_name().map(Into::into));
                        }
                    }
                }
                Err(error) if error.kind == ErrorKind::Cancelled => {}
                Err(error) => {
                    list.complain(&text!("Couldn't Show the Original of “{name}”"), &error.message);
                }
            }
            list.changed();
        });
    }

    pub fn new_symlink(self: &Rc<Self>) {
        let Some((root, connection)) = self.place() else { return };
        let Some(window) = self.window() else { return };
        let list = self.clone();
        glib::spawn_future_local(async move {
            let Some((name, target)) = questions::symlink(&window).await else { return };
            let path = root.path.join(name.as_bytes());
            let link = path.clone();
            list.change(
                connection,
                Some(link),
                text!("Couldn't create “{name}”"),
                text!("Creating “{path}”"),
                move |c| {
                    let (path, target) = (path.clone(), target.clone());
                    async move { c.symlink(&path, &target).await }
                },
            );
        });
    }

    /// Does something, and once more in sudo mode if the server does not permit it and the user agrees to
    /// enter that. `task` is what it is, such as “Deleting this”. Selects `target` afterwards.
    fn change<F>(
        self: &Rc<Self>,
        connection: Arc<Connection>,
        target: Option<RemotePath>,
        failure: String,
        task: String,
        action: impl Fn(Arc<Connection>) -> F + 'static,
    ) where
        F: Future<Output = starport_core::Result<()>> + Send + 'static,
    {
        let list = self.clone();
        list.working.set(list.working.get() + 1);
        list.changed();
        glib::spawn_future_local(async move {
            let mut result = run(action(connection.clone())).await;
            if matches!(&result, Err(e) if e.kind == ErrorKind::PermissionDenied)
                && connection.can_elevate()
                && let Some(page) = list.page.upgrade()
                && page.uses(&connection)
            {
                result = match page.enter_sudo(&connection, Some(&task)).await {
                    Ok(Some(elevated)) => run(action(elevated)).await,
                    // There is nothing more to say about it.
                    Ok(None) => Err(starport_core::Error::new(ErrorKind::Cancelled, "cancelled")),
                    Err(error) => Err(error),
                };
            }
            list.working.set(list.working.get() - 1);
            list.changed();
            match result {
                Ok(()) => {
                    if let (Some(page), Some(target)) = (list.page.upgrade(), &target) {
                        page.refresh_and_select(target);
                    }
                }
                Err(error) if error.kind != ErrorKind::Cancelled => {
                    list.complain(&failure, &error.message)
                }
                Err(_) => {}
            }
        });
    }

    pub fn new_folder(self: &Rc<Self>) {
        let Some((root, connection)) = self.place() else { return };
        let Some(window) = self.window() else { return };
        glib::spawn_future_local(glib::clone!(
            #[strong(rename_to = list)]
            self,
            async move {
                let name = questions::text(
                    &window,
                    &text!("New Folder"),
                    &text!("Name"),
                    "",
                    &text!("C_reate"),
                )
                .await;
                let Some(name) = name else { return };
                if !list.is_possible_name(&name, &text!("Couldn't create folder")) {
                    return;
                }
                let path = root.path.join(&name);
                list.change(
                    connection,
                    Some(path.clone()),
                    text!("Couldn't create “{name}”"),
                    text!("Creating “{path}”"),
                    move |c| {
                        let path = path.clone();
                        async move { c.make_folder(&path).await }
                    },
                );
            }
        ));
    }

    pub fn new_vault(self: &Rc<Self>) {
        let Some((root, connection)) = self.place() else { return };
        let Some(window) = self.window() else { return };
        let list = self.clone();
        glib::spawn_future_local(async move {
            let Some((name, password, remember)) = questions::vault(&window).await else { return };
            let path = root.path.join(&name);
            list.change(
                connection,
                Some(path.clone()),
                text!("Couldn't create “{name}”"),
                text!("Creating “{path}”"),
                move |c| {
                    let (path, password) = (path.clone(), password.clone());
                    async move { c.create_vault(&path, password, remember).await }
                },
            );
        });
    }

    fn is_possible_name(&self, name: &str, failure: &str) -> bool {
        let is_possible = !matches!(name, "" | "." | "..") && !name.contains('/');
        if !is_possible {
            self.complain(failure, &text!("A name cannot be empty or contain “/”."));
        }
        is_possible
    }

    pub fn rename_selected(self: &Rc<Self>) {
        let selected = self.selected();
        let [node] = selected.as_slice() else { return };
        if !self.can_change(&node.path.parent()) {
            return;
        }
        let item = node.item.borrow().clone();
        // Next to the name, if that can be seen.
        let cells = self.cells.borrow();
        let anchor = cells.iter().find_map(|shown| {
            let expander = shown.widget.upgrade().and_downcast::<gtk::TreeExpander>()?;
            let item = shown.cell.upgrade()?.item()?;
            (self::node(&item).path == node.path).then(|| expander.child()).flatten()
        });
        let anchor = anchor.unwrap_or_else(|| self.view.clone().upcast());

        let entry = gtk::Entry::builder().text(&item.name).width_chars(28).build();
        let button =
            gtk::Button::builder().label(text!("Rename")).css_classes(["suggested-action"]).build();
        let content = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        content.append(&entry);
        content.append(&button);
        let popover = gtk::Popover::builder().child(&content).build();
        popover.set_parent(&anchor);
        // At the name, however wide the column is.
        popover.set_pointing_to(Some(&gdk::Rectangle::new(0, 0, 60, anchor.height())));
        unparent_when_closed(&popover);
        // What it is called as text, which is not always how the server spells it.
        let (path, kind, shown) = (node.path.clone(), item.kind, entry.text());
        let rename = glib::clone!(
            #[weak(rename_to = list)]
            self,
            #[weak]
            popover,
            #[weak]
            entry,
            move || {
                popover.popdown();
                list.rename(&path, kind, &shown, &entry.text());
            }
        );
        button.connect_clicked({
            let rename = rename.clone();
            move |_| rename()
        });
        entry.connect_activate(move |_| rename());
        popover.popup();
        entry.grab_focus();
        // The name without its extension is usually the part to change.
        entry.select_region(0, item.stem_length() as i32);
    }

    fn rename(self: &Rc<Self>, path: &RemotePath, kind: EntryKind, old: &str, name: &str) {
        if name == old {
            return;
        }
        let Some(connection) = self.connection.borrow().clone() else { return };
        let failure = text!("Couldn't rename “{name}”", name = old);
        if !self.is_possible_name(name, &failure) {
            return;
        }
        let (from, to) = (path.clone(), path.parent().join(name));
        self.change(
            connection,
            Some(to.clone()),
            failure,
            text!("Renaming “{from}” to “{name}”"),
            move |c| {
                let (from, to) = (from.clone(), to.clone());
                async move { c.rename(&from, kind, &to).await }
            },
        );
    }

    /// Shows what there is to know about the selection, where permissions can be changed as well.
    pub fn show_properties(self: &Rc<Self>) {
        let nodes = self.selected();
        let Some(connection) = self.connection.borrow().clone() else { return };
        let Some(window) = self.window() else { return };
        if nodes.is_empty() {
            return;
        }
        let items: Vec<_> = nodes.iter().map(|node| node.item.borrow().clone()).collect();
        let what = name_or_count(&items, |item| item.name.clone());
        let paths: Vec<_> = nodes.iter().map(|node| node.path.clone()).collect();
        let folder = paths[0].parent();
        let folder = paths.iter().all(|path| path.parent() == folder).then_some(folder);
        let (asked, targets) = (connection.clone(), paths.clone());
        let ask = async move {
            if !asked.has_permissions() {
                return Ok(None);
            }
            match asked.modes(&targets).await {
                Ok(modes) => Ok(Some(Ok(modes))),
                Err(error) if error.is_transient() || error.kind == ErrorKind::Cancelled => {
                    Err(error)
                }
                // Such as of a link that leads nowhere. There is more to see than that.
                Err(error) => Ok(Some(Err(error.message))),
            }
        };
        let list = self.clone();
        self.perform(text!("Couldn't show the properties of {what}"), ask, move |permissions| {
            glib::spawn_future_local(async move {
                let measured = items.iter().zip(&paths).map(|(item, path)| Measured {
                    path: path.clone(),
                    kind: item.kind,
                    size: item.size,
                });
                let measure = connection.measure(measured.collect());
                // The dialog gives the focus back to what had it, and the menu that did is gone.
                list.view.grab_focus();
                let properties = Properties { items, folder, permissions };
                if let Some(edit) = properties::show(&window, properties, measure).await {
                    let failure = text!("Couldn't change the permissions of {what}");
                    let what = name_or_count(&paths, ToString::to_string);
                    let task = text!("Changing the permissions of {what}");
                    list.change(connection, None, failure, task, move |c| {
                        let paths = paths.clone();
                        async move { c.set_modes(&paths, edit).await }
                    });
                }
            });
        });
    }

    pub fn delete_selected(self: &Rc<Self>) {
        let nodes = self.separate();
        let Some(connection) = self.connection.borrow().clone() else { return };
        let Some(window) = self.window() else { return };
        if nodes.is_empty() || !self.can_change_selected() {
            return;
        }
        let server = connection.server().title().to_owned();
        let title = match nodes.as_slice() {
            [node] => text!("Delete “{name}” from “{server}”?", name = node.item.borrow().name),
            nodes => plural!(
                nodes.len(),
                "Delete {count} Item from “{server}”?",
                "Delete {count} Items from “{server}”?",
                count = number(nodes.len() as u64)
            ),
        };
        let detail = match nodes.iter().any(|node| node.is_folder()) {
            true => text_later!("Folder contents will also be deleted. This cannot be undone."),
            false => text_later!("This cannot be undone."),
        };
        glib::spawn_future_local(async move {
            if questions::confirm(&window, &title, localize(detail), &text!("_Delete")).await {
                // If the server does not permit it, sudo mode is offered as for every other transfer.
                window.ui().app.delete(files(&nodes), &connection);
            }
        });
    }

    pub fn copy_path(&self) {
        let paths: Vec<_> = self.selected().iter().map(|node| node.path.to_string()).collect();
        self.view.clipboard().set_text(&paths.join("\n"));
    }

    /// Whether there is a single file that others could get a link to.
    pub fn can_copy_link(&self) -> bool {
        let has_links = self.connection.borrow().as_ref().is_some_and(|c| c.supports_links());
        has_links
            && matches!(self.selected().as_slice(), [only] if only.item.borrow().kind == EntryKind::File)
    }

    pub fn copy_link(self: &Rc<Self>, hours: u32) {
        let selected = self.selected();
        let [only] = selected.as_slice() else { return };
        let Some(connection) = self.connection.borrow().clone() else { return };
        if !self.can_copy_link() {
            return;
        }
        let path = only.path.clone();
        let name = only.item.borrow().name.clone();
        let failure = text!("Couldn't create a link to “{name}”");
        let lifetime = Duration::from_secs(u64::from(hours) * 60 * 60);
        let list = self.clone();
        self.perform(failure, async move { connection.link(&path, lifetime).await }, move |link| {
            list.view.clipboard().set_text(&link);
            if let Some(window) = list.window() {
                window.say(&text!("Copied a link to “{name}”"));
            }
        });
    }

    /// A link may lead to a file, which only shows once it is followed.
    pub fn can_calculate_hashes(&self) -> bool {
        let is_possible = |kind| matches!(kind, EntryKind::File | EntryKind::Symlink);
        let selected = self.selected();
        !selected.is_empty() && selected.iter().all(|node| is_possible(node.item.borrow().kind))
    }

    pub fn calculate_hashes(&self, algorithm: HashAlgorithm) {
        let nodes = self.selected();
        let Some(connection) = self.connection.borrow().clone() else { return };
        let Some(window) = self.window() else { return };
        if !self.can_calculate_hashes() {
            return;
        }
        let what = name_or_count(&nodes, |node| node.item.borrow().name.clone());
        let algorithm_name = algorithm.name();
        let title = text!("{algorithm} of {what}", algorithm = algorithm_name);
        let failure = text!("Couldn't calculate the hash of {what}");
        let paths = nodes.iter().map(|node| node.path.clone()).collect();
        let hashing = connection.hashing(paths, algorithm);
        // The dialog gives the focus back to what had it, and the menu that did is gone.
        self.view.grab_focus();
        glib::spawn_future_local(async move {
            hashes::show(&window, &title, &failure, hashing).await;
        });
    }

    // Transfers

    /// Without a folder, to where the user wants downloads to be.
    pub fn download_selected(&self, folder: Option<PathBuf>) {
        self.download(self.separate(), folder);
    }

    fn download(&self, nodes: Vec<Rc<Node>>, folder: Option<PathBuf>) {
        let Some(connection) = self.connection.borrow().clone() else { return };
        let Some(window) = self.window() else { return };
        if nodes.is_empty() {
            return;
        }
        let is_ours = folder.is_none();
        let settings = window.ui().app.settings();
        // Nobody wants to be asked about what is in Downloads already.
        let existing = match is_ours && settings.conflicts == ConflictRule::Ask {
            true => Existing::KeepBoth,
            false => Existing::Fail,
        };
        let folder = folder.unwrap_or_else(|| {
            let folder = settings::downloads(&settings);
            // If that fails, so does the download, which then says why.
            let _ = std::fs::create_dir_all(&folder);
            folder
        });
        let transfer = window.ui().app.download(files(&nodes), &connection, &folder, existing);
        let items = transfer.items();
        if let ([item], true) = (items.as_slice(), is_ours && !nodes[0].is_folder()) {
            let item = item.clone();
            let window = Rc::downgrade(&window);
            glib::spawn_future_local(async move {
                let name = item.name.clone();
                let end = run(async move { item.end().await }).await;
                // Failures are reported for all transfers in one place.
                if let (Ok(Some(file)), Some(window)) = (end, window.upgrade()) {
                    window.downloaded(&name, file).await;
                }
            });
        }
    }

    pub fn upload(&self, files: Vec<PathBuf>, folder: Option<RemotePath>) {
        let Some(connection) = self.connection.borrow().clone() else { return };
        let Some(window) = self.window() else { return };
        let folder = folder.or_else(|| self.root.borrow().as_ref().map(|root| root.path.clone()));
        if let Some(folder) = folder
            && !files.is_empty()
        {
            window.ui().app.upload(files, &folder, &connection);
        }
    }

    /// Moves things that were dragged. Never replaces anything.
    fn move_here(self: &Rc<Self>, dragged: Dragged, folder: RemotePath) {
        let Dragged { connection, files } = dragged;
        let what = name_or_count(&files, |(path, _)| path.to_string());
        let task = text!("Moving {what} to “{folder}”");
        // What was moved already is not there to be moved again.
        let left = Arc::new(Mutex::new(VecDeque::from_iter(
            files.into_iter().map(|(path, item)| (path, item.kind)),
        )));
        self.change(connection, None, text!("Some files couldn't be moved"), task, move |c| {
            let (left, folder) = (left.clone(), folder.clone());
            async move {
                loop {
                    let next = left.lock().unwrap().front().cloned();
                    let Some((path, kind)) = next else { return Ok(()) };
                    let target = folder.join(path.file_name().unwrap_or_default());
                    c.rename(&path, kind, &target).await?;
                    left.lock().unwrap().pop_front();
                }
            }
        });
    }

    /// Asks whether things that were dragged from another server are to be copied or moved. Neither
    /// Wayland nor X11 tells us which keys are pressed during a drag.
    fn take_here(self: &Rc<Self>, dragged: Dragged, folder: RemotePath, x: f64, y: f64) {
        let Some(at) = self.on_scroller(x, y) else { return };
        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let popover = gtk::Popover::builder().child(&content).css_classes(["menu"]).build();
        popover.set_has_arrow(false);
        popover.set_parent(&self.scroller);
        popover.set_pointing_to(Some(&at));
        unparent_when_closed(&popover);
        // Buckets and shares can be copied, but are not ours to delete.
        let can_move =
            dragged.files.iter().all(|(path, _)| !dragged.connection.is_top_list(&path.parent()));
        let dragged = Rc::new(dragged);
        for (label, is_move) in [(&text!("Copy Here"), false), (&text!("Move Here"), true)] {
            let button = gtk::Button::builder().label(label).css_classes(["flat"]).build();
            button.set_sensitive(can_move || !is_move);
            button.connect_clicked(glib::clone!(
                #[weak(rename_to = list)]
                self,
                #[weak]
                popover,
                #[strong]
                dragged,
                #[strong]
                folder,
                // The user may go somewhere else before answering.
                #[strong(rename_to = connection)]
                self.connection.borrow().clone(),
                move |_| {
                    popover.popdown();
                    if let (Some(window), Some(connection)) = (list.window(), &connection) {
                        let files = dragged.files.clone();
                        let app = &window.ui().app;
                        app.copy(files, &dragged.connection, &folder, connection, is_move);
                    }
                }
            ));
            content.append(&button);
        }
        popover.popup();
    }

    // Drag and drop

    fn offer_drags(self: &Rc<Self>) {
        // Anything else could end with the file manager deleting what it was given.
        let source = gtk::DragSource::builder().actions(gdk::DragAction::COPY).build();
        // Before the list takes it for the start of a selection.
        source.set_propagation_phase(gtk::PropagationPhase::Capture);
        source.connect_prepare(glib::clone!(
            #[weak(rename_to = list)]
            self,
            #[upgrade_or]
            None,
            move |source, x, y| {
                let content = list.prepare_drag(x, y);
                if content.is_some() {
                    source.set_state(gtk::EventSequenceState::Claimed);
                }
                content
            }
        ));
        source.connect_drag_begin(glib::clone!(
            #[weak(rename_to = list)]
            self,
            move |_, drag| {
                let selected = list.separate();
                let icon = gtk::DragIcon::for_drag(drag);
                icon.set_property("child", drag_image(&selected));
            }
        ));
        source.connect_drag_end(glib::clone!(
            #[weak(rename_to = list)]
            self,
            move |_, _, _| {
                if let Some(ui) = list.window().map(|w| w.ui()) {
                    ui.dragged.take();
                }
            }
        ));
        self.view.add_controller(source);
    }

    fn prepare_drag(&self, x: f64, y: f64) -> Option<gdk::ContentProvider> {
        let (position, _) = self.row_at(x, y)?;
        if !self.selection.is_selected(position) {
            self.selection.select_item(position, true);
        }
        let connection = self.connection.borrow().clone()?;
        let ui = self.window()?.ui();
        let nodes = self.separate();
        let dragged = files(&nodes);
        ui.dragged
            .replace(Some(Dragged { connection: connection.clone(), files: dragged.clone() }));
        let files = match ui.app.offer(dragged, &connection) {
            Ok(files) => files,
            Err(error) => {
                // Moving things within the server still works, and so does copying them to another.
                tracing::warn!(%error, "other apps cannot read what is dragged");
                Vec::new()
            }
        };
        let files: Vec<_> = files.iter().map(gio::File::for_path).collect();
        Some(gdk::ContentProvider::for_value(&gdk::FileList::from_array(&files).to_value()))
    }

    fn accept_drops(self: &Rc<Self>) {
        let actions = gdk::DragAction::COPY | gdk::DragAction::MOVE;
        let target = gtk::DropTarget::new(gdk::FileList::static_type(), actions);
        let consider = glib::clone!(
            #[weak(rename_to = list)]
            self,
            #[upgrade_or]
            gdk::DragAction::empty(),
            move |x: f64, y: f64| {
                let (folder, row) = list.folder_at(x, y);
                let is_possible = folder.is_some_and(|folder| list.can_drop(&folder));
                list.mark(is_possible.then_some(row));
                // Whatever the file manager suggests, its files stay where they are.
                if is_possible { gdk::DragAction::COPY } else { gdk::DragAction::empty() }
            }
        );
        target.connect_enter({
            let consider = consider.clone();
            move |_, x, y| consider(x, y)
        });
        target.connect_motion(move |_, x, y| consider(x, y));
        target.connect_leave(glib::clone!(
            #[weak(rename_to = list)]
            self,
            move |_| list.mark(None)
        ));
        target.connect_drop(glib::clone!(
            #[weak(rename_to = list)]
            self,
            #[upgrade_or]
            false,
            move |_, value, x, y| {
                list.mark(None);
                let (Some(folder), _) = list.folder_at(x, y) else { return false };
                list.drop_into(folder, value, x, y)
            }
        ));
        self.view.add_controller(target);
    }

    /// Things go into folders, not between files, as their order is not up to the user.
    fn folder_at(&self, x: f64, y: f64) -> (Option<RemotePath>, Option<gtk::Widget>) {
        let is_searching = self.searching.borrow().is_some();
        let root = self.root.borrow().as_ref().map(|root| root.path.clone());
        // Among what was found, nobody could tell which one that is.
        let root = root.filter(|_| !is_searching);
        let Some((position, row)) = self.row_at(x, y) else { return (root, None) };
        let Some(node) = self.selection.item(position).map(|object| node(&object)) else {
            return (root, None);
        };
        if node.is_folder() {
            return (Some(node.path.clone()), Some(row));
        }
        ((!is_searching).then(|| node.path.parent()), None)
    }

    fn can_drop(&self, folder: &RemotePath) -> bool {
        if !self.can_change(folder) {
            return false;
        }
        let Some(ui) = self.window().map(|w| w.ui()) else {
            return false;
        };
        let dragged = ui.dragged.borrow();
        let connection = self.connection.borrow();
        let (Some(dragged), Some(connection)) = (&*dragged, &*connection) else { return true };
        if connection.in_common(&dragged.connection).is_none() {
            return !dragged.files.is_empty();
        }
        let mut paths = dragged.files.iter().map(|(path, _)| path);
        !dragged.files.is_empty()
            && paths.all(|path| {
                let parent = path.parent();
                parent != *folder && !folder.is_inside(path) && self.can_change(&parent)
            })
    }

    fn drop_into(self: &Rc<Self>, folder: RemotePath, value: &glib::Value, x: f64, y: f64) -> bool {
        let Some(ui) = self.window().map(|w| w.ui()) else {
            return false;
        };
        if !self.can_drop(&folder) {
            return false;
        }
        if let Some(dragged) = ui.dragged.take() {
            let own = self.connection.borrow().clone();
            match own.and_then(|connection| connection.in_common(&dragged.connection)) {
                Some(connection) => self.move_here(Dragged { connection, ..dragged }, folder),
                None => self.take_here(dragged, folder, x, y),
            }
            return true;
        }
        let Ok(files) = value.get::<gdk::FileList>() else { return false };
        let files: Vec<_> = files.files().iter().filter_map(|file| file.path()).collect();
        let is_any = !files.is_empty();
        self.upload(files, Some(folder));
        is_any
    }

    /// Shows where something would go. Without a row, that is the folder that is shown.
    fn mark(&self, target: Option<Option<gtk::Widget>>) {
        let class = "drop-target";
        if let Some(row) = self.drop_row.take() {
            row.remove_css_class(class);
        }
        self.view.remove_css_class(class);
        match target {
            Some(Some(row)) => {
                row.add_css_class(class);
                self.drop_row.replace(Some(row));
            }
            Some(None) => self.view.add_css_class(class),
            None => {}
        }
    }

    // Columns

    /// A menu item for each column that can be hidden.
    pub fn column_actions(&self, group: &gio::SimpleActionGroup) {
        for (column, spec) in self.columns.iter().zip(&COLUMNS).skip(1) {
            let name = format!("column-{}", spec.title.to_lowercase());
            group.add_action(&gio::PropertyAction::new(&name, column, "visible"));
        }
    }
}

pub fn column_menu() -> gio::Menu {
    let menu = gio::Menu::new();
    for spec in COLUMNS.iter().skip(1) {
        let action = format!("files.column-{}", spec.title.to_lowercase());
        menu.append(Some(localize(spec.title)), Some(&action));
    }
    menu
}

fn column(spec: &Column) -> gtk::ColumnViewColumn {
    let column =
        gtk::ColumnViewColumn::new(Some(localize(spec.title)), None::<gtk::ListItemFactory>);
    column.set_id(Some(spec.title));
    column.set_resizable(true);
    if spec.width > 0 {
        column.set_fixed_width(spec.width);
    } else {
        column.set_expand(true);
    }
    column.set_visible(spec.key != SortKey::Permissions);
    // Only makes the header react to clicks. The order comes from the list as a whole.
    column.set_sorter(Some(&gtk::CustomSorter::new(|_, _| gtk::Ordering::Equal)));
    column.set_header_menu(Some(&column_menu()));
    column
}

fn visible(node: &Rc<Node>, filter: &gtk::CustomFilter) -> gtk::FilterListModel {
    let make = || gtk::FilterListModel::new(Some(node.children.clone()), Some(filter.clone()));
    node.visible.get_or_init(make).clone()
}

fn files(nodes: &[Rc<Node>]) -> Vec<(RemotePath, FileItem)> {
    nodes.iter().map(|node| (node.path.clone(), node.item.borrow().clone())).collect()
}

/// The row that a cell shows, and what is called when that is opened.
type Followed = RefCell<Option<(gtk::TreeListRow, glib::SignalHandlerId)>>;

/// Loads what is in a folder once it is opened. Rows outlive the cells that show them for a while, so the
/// one that was `followed` before has to be let go.
fn follow(expander: &gtk::TreeExpander, followed: &Followed, list: &Weak<FileList>) {
    if let Some((row, handler)) = followed.take() {
        row.disconnect(handler);
    }
    let Some(row) = expander.list_row() else { return };
    let list = list.clone();
    let handler = row.connect_expanded_notify(move |row| {
        let node = node(row.upcast_ref());
        let is_new = !node.is_loaded.get() && node.loading.borrow().is_none();
        if let Some(list) = list.upgrade()
            && row.is_expanded()
            && is_new
        {
            list.load(&node, false, false);
        }
    });
    followed.replace(Some((row, handler)));
}

fn show(widget: &gtk::Widget, key: SortKey, object: &glib::Object) {
    let node = node(object);
    let item = node.item.borrow();
    if let Some(expander) = widget.downcast_ref::<gtk::TreeExpander>() {
        let Some(content) = expander.child() else { return };
        if let Some(icon) = content.first_child().and_downcast::<gtk::Image>() {
            icon.set_from_gicon(&node.look.borrow().icon);
        }
        let names = content.last_child();
        if let Some(label) =
            names.as_ref().and_then(|names| names.first_child()).and_downcast::<gtk::Label>()
        {
            label.set_label(&item.name);
        }
        if let Some(label) = names.and_then(|names| names.last_child()).and_downcast::<gtk::Label>()
        {
            let location = node.location.as_deref();
            label.set_label(location.unwrap_or_default());
            label.set_tooltip_text(location);
            label.set_visible(location.is_some());
        }
        match item.is_hidden() {
            true => content.add_css_class("hidden-file"),
            false => content.remove_css_class("hidden-file"),
        }
        if let Some(row) = object.downcast_ref::<gtk::TreeListRow>() {
            expander.set_list_row(Some(row));
        }
        return;
    }
    let Some(label) = widget.downcast_ref::<gtk::Label>() else { return };
    let text = match key {
        SortKey::Name => Some(item.name.clone()),
        SortKey::Modified => item.modified.map(kinds::date),
        SortKey::Size => item.size.filter(|_| item.kind == EntryKind::File).map(bytes),
        SortKey::Kind => Some(node.look.borrow().description.clone()),
        SortKey::Permissions => item.permissions(),
    };
    label.set_label(&text.unwrap_or_else(|| "–".into()));
}

fn drag_image(nodes: &[Rc<Node>]) -> Option<gtk::Widget> {
    let first = nodes.first()?;
    let text = match nodes.len() {
        1 => first.item.borrow().name.clone(),
        count => text!("{count} items"),
    };
    Some(labeled_drag_image(&gtk::Image::from_gicon(&first.look.borrow().icon), &text))
}

/// What is next to the pointer while something is dragged.
pub fn labeled_drag_image(icon: &impl IsA<gtk::Widget>, text: &str) -> gtk::Widget {
    let content = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    content.add_css_class("osd");
    content.add_css_class("drag-image");
    content.append(icon);
    let label = gtk::Label::builder().label(text).ellipsize(pango::EllipsizeMode::Middle);
    content.append(&label.max_width_chars(30).build());
    content.upcast()
}

#[cfg(test)]
pub(crate) fn test_drops_from_another_server_can_be_copied_or_moved(
    list: &Rc<FileList>,
    ui: &Rc<crate::Ui>,
    connection: &Arc<Connection>,
    other: &Arc<Connection>,
) {
    use starport_app::Direction;

    let srv = RemotePath::new("/srv");
    list.show(&[], &srv, connection, None);
    let item = FileItem {
        raw_name: "page".into(),
        name: "page".into(),
        kind: EntryKind::File,
        size: Some(5),
        modified: None,
        mode: None,
    };
    let drag = |from: &Arc<Connection>, path: &str| {
        let files = vec![(RemotePath::new(path), item.clone())];
        ui.dragged.replace(Some(Dragged { connection: from.clone(), files }));
    };
    // It is there already.
    drag(connection, "/srv/page");
    assert!(!list.can_drop(&srv));

    for (label, direction) in
        [(&text!("Copy Here"), Direction::Copy), (&text!("Move Here"), Direction::Move)]
    {
        drag(other, "/srv/page");
        assert!(list.can_drop(&srv));
        assert!(list.drop_into(srv.clone(), &0.to_value(), 5.0, 5.0));
        let popover = list.scroller.last_child().and_downcast::<gtk::Popover>().expect("a choice");
        let mut button = popover.child().and_then(|content| content.first_child());
        while let Some(this) = button.clone().and_downcast::<gtk::Button>()
            && this.label().as_deref() != Some(label)
        {
            button = this.next_sibling();
        }
        button.and_downcast::<gtk::Button>().expect(label).emit_clicked();
        let transfer = ui.app.transfers()[0].clone();
        assert!(transfer.direction == direction && transfer.place == "srv");
        assert!(transfer.involves(connection));
        assert!(transfer.source().is_some() && transfer.involves(other));
        transfer.cancel();
        let main = glib::MainContext::default();
        while main.pending() {
            main.iteration(false);
        }
    }
}

#[cfg(test)]
pub(crate) fn test_removed_expanded_folder_is_not_reloaded(
    list: &Rc<FileList>,
    connection: &Arc<Connection>,
) {
    let dir = |name: &str| FileItem {
        raw_name: name.into(),
        name: name.into(),
        kind: EntryKind::Directory,
        size: None,
        modified: None,
        mode: None,
    };
    let srv = RemotePath::new("/srv");
    list.show(&[dir("site"), dir("keep")], &srv, connection, None);
    let root = list.root.borrow().clone().expect("root shown");
    let site = root
        .child_nodes()
        .into_iter()
        .find(|child| child.item.borrow().name == "site")
        .expect("site node");
    site.update(&[]);
    assert!(site.is_loaded.get());

    // Refreshing `/srv` without `site` drops the node and must not try to reload `/srv/site`.
    list.show(&[dir("keep")], &srv, connection, None);
    assert!(!list.is_busy(), "removed expanded folder must not be reloaded");
    assert_eq!(root.loaded_folders().len(), 1, "only root remains loaded");
}

#[cfg(test)]
pub(crate) fn test_only_rows_that_are_shown_are_followed(
    list: &Rc<FileList>,
    connection: &Arc<Connection>,
) {
    let srv = RemotePath::new("/srv");
    list.show(&[], &srv, connection, None);
    // Not those of the list, as its own cells follow them as well.
    let nodes = gio::ListStore::new::<glib::BoxedAnyObject>();
    for name in ["one", "two"] {
        let item = FileItem {
            raw_name: name.into(),
            name: name.into(),
            kind: EntryKind::Directory,
            size: None,
            modified: None,
            mode: None,
        };
        nodes.append(&glib::BoxedAnyObject::new(Node::new(srv.join(name), item, None)));
    }
    let tree = gtk::TreeListModel::new(nodes, false, false, |object| {
        Some(node(object).children.clone().upcast())
    });
    let (one, two) = (tree.row(0).expect("a row"), tree.row(1).expect("a row"));
    let expander = gtk::TreeExpander::new();
    let followed = Followed::default();
    // As a cell does when it is used for one row after the other.
    for row in [Some(&one), None, Some(&two), Some(&one), Some(&two)] {
        expander.set_list_row(row);
        follow(&expander, &followed, &Rc::downgrade(list));
        assert_eq!(followed.borrow().as_ref().map(|(row, _)| row), row);
    }
    one.set_expanded(true);
    assert!(node(one.upcast_ref()).loading.borrow().is_none(), "nothing shows it any more");
}
