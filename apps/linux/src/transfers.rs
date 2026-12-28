//! The list behind the button in the header bar.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
};

use adw::prelude::*;
use gtk::{gdk, gio, glib, pango};
use starport_app::{
    App, Direction, DriveNoteKind, Need, Parts, Status, Transfer, number, route, status,
};
use starport_text::{plural, text};

use crate::{
    drives::{self, DriveRow},
    questions,
    window::Window,
};

pub struct Line {
    pub widget: gtk::ListBoxRow,
    whole: gtk::Box,
    content: gtk::Box,
    title: gtk::Label,
    detail: gtk::Label,
    progress: gtk::ProgressBar,
}

struct Row {
    transfer: Arc<Transfer>,
    line: Line,
    stop: gtk::Button,
    retry: gtk::Button,
    show: gtk::Button,
    problems: gtk::Button,
    pause: gtk::Button,
    resume: gtk::Button,
    details: Rc<Details>,
}

/// How many files to list. There may be a million, and nobody reads that many.
const MOST_PARTS: usize = 100;

/// What is in a transfer, once somebody wants to know.
struct Details {
    transfer: Arc<Transfer>,
    revealer: gtk::Revealer,
    route: gtk::Label,
    list: gtk::Box,
    shown: RefCell<Parts>,
    lines: RefCell<Vec<Line>>,
    others: gtk::Label,
    is_asking: Cell<bool>,
}

pub struct TransferList {
    app: App,
    pub button: gtk::MenuButton,
    list: gtk::ListBox,
    content: gtk::Stack,
    clear: gtk::Button,
    pause_all: gio::SimpleAction,
    resume_all: gio::SimpleAction,
    rows: RefCell<Vec<Row>>,
    syncs: RefCell<Vec<(Rc<crate::sync::SyncDialog>, Line)>>,
    /// Above the others.
    drives: RefCell<Vec<DriveRow>>,
}

impl TransferList {
    pub fn new(ui: &Rc<crate::Ui>) -> Rc<Self> {
        let app = &ui.app;
        let clear = gtk::Button::builder().label(text!("Clear")).css_classes(["flat"]).build();
        let heading = gtk::CenterBox::new();
        let title =
            gtk::Label::builder().label(text!("Transfers")).css_classes(["heading"]).build();
        title.set_margin_start(6);
        heading.set_start_widget(Some(&title));
        let menu = gio::Menu::new();
        menu.append(Some(&text!("Pause All")), Some("transfers.pause-all"));
        menu.append(Some(&text!("Resume All")), Some("transfers.resume-all"));
        let more = gtk::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .tooltip_text(text!("More"))
            .menu_model(&menu)
            .css_classes(["flat"])
            .build();
        let end = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        end.append(&clear);
        end.append(&more);
        heading.set_end_widget(Some(&end));
        let actions = gio::SimpleActionGroup::new();
        let action = |name: &str, act: fn(&App)| {
            let action = gio::SimpleAction::new(name, None);
            action.connect_activate(glib::clone!(
                #[strong]
                app,
                move |_, _| act(&app)
            ));
            actions.add_action(&action);
            action
        };
        let pause_all = action("pause-all", App::pause_all_transfers);
        let resume_all = action("resume-all", App::resume_all_transfers);
        heading.insert_action_group("transfers", Some(&actions));
        let list = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).build();
        list.add_css_class("transfers");
        let scroller = gtk::ScrolledWindow::builder()
            .child(&list)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .max_content_height(420)
            .build();
        let empty = gtk::Label::builder()
            .label(text!("No Transfers"))
            .css_classes(["dim-label"])
            .height_request(90)
            .build();
        let content = gtk::Stack::builder().vhomogeneous(false).build();
        content.add_named(&empty, Some("empty"));
        content.add_named(&scroller, Some("list"));
        let whole = gtk::Box::new(gtk::Orientation::Vertical, 6);
        whole.set_width_request(380);
        whole.append(&heading);
        whole.append(&content);
        let popover = gtk::Popover::builder().child(&whole).build();
        let button = gtk::MenuButton::builder()
            .icon_name("folder-download-symbolic")
            .tooltip_text(text!("Transfers"))
            .popover(&popover)
            .build();
        clear.connect_clicked(glib::clone!(
            #[weak]
            ui,
            move |_| {
                ui.syncs.borrow_mut().retain(|sync| !sync.finished());
                ui.syncs_changed(starport_app::Change::Transfers);
                let app = &ui.app;
                app.clear_finished_transfers();
                app.clear_finished_drives();
            }
        ));
        let (rows, drives) = Default::default();
        let app = app.clone();
        let transfers = Rc::new(Self {
            app,
            button,
            list,
            content,
            clear,
            pause_all,
            resume_all,
            rows,
            syncs: RefCell::default(),
            drives,
        });
        transfers.list.connect_row_activated(glib::clone!(
            #[weak]
            transfers,
            move |_, widget| {
                let details = {
                    let rows = transfers.rows.borrow();
                    let row = rows.iter().find(|row| row.line.widget == *widget);
                    row.map(|row| row.details.clone())
                };
                if let Some(details) = details {
                    details.toggle();
                }
            }
        ));
        transfers
    }

    #[cfg(test)]
    pub fn test_clear_syncs(&self, window: &Rc<Window>, finished: bool) {
        self.reload(window);
        assert_eq!(self.syncs.borrow().len(), 1);
        self.clear.emit_clicked();
        assert_eq!(self.syncs.borrow().is_empty(), finished);
    }

    /// Transfers were added or removed, or one of them ended, or there is news about drives.
    pub fn reload(&self, window: &Rc<Window>) {
        let ui = window.ui();
        let mut previous = self.syncs.take();
        let mut syncs = Vec::new();
        for (index, sync) in ui.syncs.borrow().iter().enumerate() {
            let line = if let Some(at) = previous.iter().position(|(s, _)| Rc::ptr_eq(s, sync)) {
                previous.remove(at).1
            } else {
                let line = Line::new("view-refresh-symbolic");
                let show = line.button("go-next-symbolic", &text!("Show Synchronization"));
                let button = self.button.downgrade();
                show.connect_clicked(glib::clone!(
                    #[weak]
                    window,
                    #[weak]
                    sync,
                    move |_| {
                        if let Some(button) = button.upgrade() {
                            button.popdown();
                        }
                        sync.reopen(&window);
                    }
                ));
                self.list.insert(&line.widget, index as i32);
                line
            };
            syncs.push((sync.clone(), line));
        }
        for (_, line) in previous {
            self.list.remove(&line.widget);
        }
        let count = syncs.len();
        let finished = syncs.iter().any(|(sync, _)| sync.finished());
        self.syncs.replace(syncs);
        let notes = self.app.drive_notes();
        let mut old = self.drives.take();
        let mut drives = Vec::new();
        for (index, note) in notes.iter().enumerate() {
            let row = match old.iter().position(|row| row.note.is_same(note)) {
                Some(at) => old.remove(at),
                None => {
                    let row = DriveRow::new(note, window);
                    self.list.insert(&row.line.widget, (count + index) as i32);
                    row
                }
            };
            drives.push(row);
        }
        for row in old {
            self.list.remove(&row.line.widget);
        }
        let transfers = self.app.transfers();
        let mut old = self.rows.take();
        let mut rows = Vec::new();
        for (index, transfer) in transfers.iter().enumerate() {
            let known = old.iter().position(|row| row.transfer.id == transfer.id);
            let place = (count + drives.len() + index) as i32;
            let row = match known {
                Some(at) => {
                    let row = old.remove(at);
                    if row.line.widget.index() != place {
                        // Without this, the focus would go somewhere else.
                        let has_focus = row.line.widget.has_focus();
                        self.list.remove(&row.line.widget);
                        self.list.insert(&row.line.widget, place);
                        if has_focus {
                            row.line.widget.grab_focus();
                        }
                    }
                    row
                }
                None => {
                    let row = Row::new(transfer, window);
                    self.list.insert(&row.line.widget, place);
                    row
                }
            };
            rows.push(row);
        }
        for row in old {
            self.list.remove(&row.line.widget);
        }
        let is_empty = count == 0 && rows.is_empty() && drives.is_empty();
        self.content.set_visible_child_name(if is_empty { "empty" } else { "list" });
        self.clear.set_sensitive(
            finished
                || transfers.iter().any(|transfer| transfer.is_clearable())
                || notes.iter().any(|note| note.is_finished()),
        );
        self.pause_all.set_enabled(transfers.iter().any(|transfer| transfer.can_pause()));
        self.resume_all.set_enabled(transfers.iter().any(|transfer| transfer.can_resume()));
        self.rows.replace(rows);
        self.drives.replace(drives);
        self.refresh();
    }

    pub fn refresh(&self) {
        for (sync, line) in self.syncs.borrow().iter() {
            line.show(&sync.status());
        }
        for row in self.rows.borrow().iter() {
            row.refresh();
        }
        let notes = self.app.drive_notes();
        for row in self.drives.borrow().iter() {
            // It may be gone, but then we are about to be told so.
            if let Some(note) = notes.iter().find(|note| note.is_same(&row.note)) {
                row.line.show(&note.status);
            }
        }
        // A question that is open already is hard to miss.
        let needs_user = |row: &Row| row.transfer.need().is_some_and(|need| need != Need::Conflict);
        let is_stuck = notes.iter().any(|note| note.kind == DriveNoteKind::Stuck)
            || self.rows.borrow().iter().any(needs_user);
        let is_busy = self.app.is_syncing() || self.app.is_transferring() || self.app.is_sending();
        for (class, is_so) in [("attention", is_stuck), ("busy", is_busy && !is_stuck)] {
            match is_so {
                true => self.button.add_css_class(class),
                false => self.button.remove_css_class(class),
            }
        }
    }
}

impl Line {
    pub fn new(icon: &str) -> Self {
        let line = |classes: &'static [&'static str]| {
            gtk::Label::builder()
                .xalign(0.0)
                .ellipsize(pango::EllipsizeMode::Middle)
                .max_width_chars(1)
                .hexpand(true)
                .css_classes(classes)
                .build()
        };
        let row = Self {
            widget: gtk::ListBoxRow::builder().activatable(false).build(),
            whole: gtk::Box::new(gtk::Orientation::Vertical, 0),
            content: gtk::Box::new(gtk::Orientation::Horizontal, 10),
            title: line(&[]),
            detail: line(&["caption", "dim-label", "numeric"]),
            progress: gtk::ProgressBar::new(),
        };
        row.detail.set_ellipsize(pango::EllipsizeMode::End);
        let text = gtk::Box::new(gtk::Orientation::Vertical, 3);
        text.set_valign(gtk::Align::Center);
        text.append(&row.title);
        text.append(&row.progress);
        text.append(&row.detail);
        if !icon.is_empty() {
            row.content.append(&gtk::Image::from_icon_name(icon));
        }
        row.content.append(&text);
        row.whole.append(&row.content);
        row.widget.set_child(Some(&row.whole));
        row
    }

    /// For something within another line.
    fn small() -> Self {
        let line = Self::new("");
        line.whole.remove(&line.content);
        line.title.add_css_class("caption");
        line
    }

    fn put_below(&self, widget: &impl IsA<gtk::Widget>) {
        self.whole.append(widget);
    }

    pub fn button(&self, icon: &str, tooltip: &str) -> gtk::Button {
        let button = gtk::Button::builder()
            .icon_name(icon)
            .tooltip_text(tooltip)
            .valign(gtk::Align::Center)
            .css_classes(["flat", "circular"])
            .build();
        self.content.append(&button);
        button
    }

    pub fn show(&self, status: &Status) {
        self.title.set_label(&status.title);
        self.title.set_tooltip_text(Some(&status.title));
        self.detail.set_label(&status.detail);
        self.detail.set_tooltip_text(Some(status.detail.as_str()));
        self.progress.set_visible(status.progress.is_some());
        self.progress.set_fraction(status.progress.unwrap_or_default());
    }
}

impl Row {
    fn new(transfer: &Arc<Transfer>, window: &Rc<Window>) -> Self {
        let line = Line::new(match transfer.direction {
            Direction::Download => "folder-download-symbolic",
            Direction::Upload => "document-send-symbolic",
            Direction::Copy => "edit-copy-symbolic",
            Direction::Move => "go-jump-symbolic",
            Direction::Delete => "user-trash-symbolic",
        });
        let row = Self {
            transfer: transfer.clone(),
            problems: line.button("dialog-warning-symbolic", &text!("Show Problems")),
            retry: line.button("view-refresh-symbolic", &text!("Try Again")),
            show: line.button("folder-open-symbolic", &text!("Show in File Manager")),
            pause: line.button("media-playback-pause-symbolic", &text!("Pause")),
            resume: line.button("media-playback-start-symbolic", &text!("Resume")),
            stop: line.button("process-stop-symbolic", &text!("Stop")),
            details: Details::new(transfer),
            line,
        };
        row.line.put_below(&row.details.revealer);
        row.pause.connect_clicked(glib::clone!(
            #[strong]
            transfer,
            move |_| transfer.pause()
        ));
        row.resume.connect_clicked(glib::clone!(
            #[strong]
            transfer,
            move |_| transfer.retry()
        ));
        row.add_menu(window);
        row.stop.connect_clicked(glib::clone!(
            #[strong]
            transfer,
            move |_| transfer.cancel()
        ));
        row.retry.connect_clicked(glib::clone!(
            #[strong]
            transfer,
            move |_| transfer.retry()
        ));
        row.show.connect_clicked(glib::clone!(
            #[strong]
            transfer,
            #[weak]
            window,
            move |_| {
                if let Some(file) = transfer.saved_files().first() {
                    drives::select(&window, std::slice::from_ref(file));
                }
            }
        ));
        row.problems.connect_clicked(glib::clone!(
            #[strong]
            transfer,
            #[weak]
            window,
            move |_| {
                window.hide_transfers();
                complain(&transfer, &window);
            }
        ));
        row
    }

    /// On a right click, a long press, or the key for menus. Space pauses it, and Delete takes it
    /// off the list if it is over.
    fn add_menu(&self, window: &Rc<Window>) {
        let widget = &self.line.widget;
        widget.set_activatable(true);
        let popover = gtk::PopoverMenu::from_model(None::<&gio::MenuModel>);
        popover.set_has_arrow(false);
        popover.set_halign(gtk::Align::Start);
        popover.set_parent(widget);
        widget.connect_destroy(glib::clone!(
            #[weak]
            popover,
            move |_| popover.unparent()
        ));
        let actions = gio::SimpleActionGroup::new();
        let add = |name: &str, act: Box<dyn Fn()>| {
            let action = gio::SimpleAction::new(name, None);
            action.connect_activate(move |_, _| act());
            actions.add_action(&action);
        };
        let transfer = &self.transfer;
        let own = |act: fn(&Arc<Transfer>, &App)| -> Box<dyn Fn()> {
            let (transfer, app) = (transfer.clone(), window.app().clone());
            Box::new(move || act(&transfer, &app))
        };
        add("pause", own(|transfer, _| transfer.pause()));
        add("resume", own(|transfer, _| transfer.retry()));
        add("stop", own(|transfer, _| transfer.cancel()));
        add("remove", own(|transfer, app| app.remove_transfer(transfer)));
        add("first", own(|transfer, app| app.prioritize_transfer(transfer, true)));
        add("in-turn", own(|transfer, app| app.prioritize_transfer(transfer, false)));
        add("up", own(|transfer, app| shift(transfer, app, true)));
        add("down", own(|transfer, app| shift(transfer, app, false)));
        let details = self.details.clone();
        add("details", Box::new(move || details.toggle()));
        widget.insert_action_group("transfer", Some(&actions));

        let show = glib::clone!(
            #[strong]
            transfer,
            #[strong(rename_to = details)]
            self.details,
            #[weak]
            popover,
            move |x: f64, y: f64| {
                popover.set_menu_model(Some(&menu(&transfer, details.is_shown())));
                popover.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
                popover.popup();
            }
        );
        let click = gtk::GestureClick::builder().button(gdk::BUTTON_SECONDARY).build();
        let on_click = show.clone();
        click.connect_pressed(move |_, _, x, y| on_click(x, y));
        widget.add_controller(click);
        let press = gtk::GestureLongPress::builder().touch_only(true).build();
        let on_press = show.clone();
        press.connect_pressed(move |_, x, y| on_press(x, y));
        widget.add_controller(press);
        let keys = gtk::EventControllerKey::new();
        keys.connect_key_pressed(glib::clone!(
            #[strong]
            transfer,
            #[strong(rename_to = app)]
            window.app(),
            #[weak]
            widget,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |_, key, _, state| {
                // Not while one of the buttons in it has the focus.
                if !widget.has_focus() {
                    return glib::Propagation::Proceed;
                }
                let is_shifted = state.contains(gdk::ModifierType::SHIFT_MASK);
                match key {
                    gdk::Key::space if transfer.can_resume() => transfer.retry(),
                    gdk::Key::space if transfer.can_pause() => transfer.pause(),
                    gdk::Key::Delete if transfer.is_over() => app.remove_transfer(&transfer),
                    gdk::Key::Menu => show(12.0, 12.0),
                    gdk::Key::F10 if is_shifted => show(12.0, 12.0),
                    _ => return glib::Propagation::Proceed,
                }
                glib::Propagation::Stop
            }
        ));
        widget.add_controller(keys);
    }

    fn refresh(&self) {
        let status = status(&self.transfer);
        self.line.show(&status);
        self.details.refresh();
        self.pause.set_visible(self.transfer.can_pause());
        self.resume.set_visible(self.transfer.can_resume());
        self.stop.set_visible(!self.transfer.is_over());
        self.retry.set_visible(self.transfer.is_over() && self.transfer.can_retry());
        self.show.set_visible(!self.transfer.saved_files().is_empty());
        self.problems.set_visible(status.is_problem);
    }
}

fn menu(transfer: &Transfer, has_details: bool) -> gio::Menu {
    let menu = gio::Menu::new();
    let section = |items: &[(bool, String, &str)]| {
        let section = gio::Menu::new();
        for (_, label, action) in items.iter().filter(|(is_there, ..)| *is_there) {
            section.append(Some(label), Some(&format!("transfer.{action}")));
        }
        menu.append_section(None, &section);
    };
    let is_first = transfer.is_prioritized();
    let (is_over, can_be_moved) = (transfer.is_over(), transfer.can_be_moved());
    let details = if has_details { text!("Hide Details") } else { text!("Show Details") };
    section(&[(true, details, "details")]);
    section(&[
        (transfer.can_pause(), text!("Pause"), "pause"),
        (transfer.can_resume(), text!("Resume"), "resume"),
        (is_over && transfer.can_retry(), text!("Try Again"), "resume"),
        (!is_over, text!("Stop"), "stop"),
    ]);
    section(&[
        (can_be_moved && !is_first, text!("Transfer First"), "first"),
        (can_be_moved && is_first, text!("Don't Transfer First"), "in-turn"),
        (can_be_moved, text!("Move Up"), "up"),
        (can_be_moved, text!("Move Down"), "down"),
    ]);
    section(&[(is_over, text!("Remove from List"), "remove")]);
    menu
}

/// Changes places with the one that is next to it.
fn shift(transfer: &Transfer, app: &App, is_up: bool) {
    let waiting: Vec<_> = app.transfers().into_iter().filter(|t| t.can_be_moved()).collect();
    let Some(at) = waiting.iter().position(|other| other.id == transfer.id) else { return };
    let before = match is_up {
        true if at == 0 => return,
        true => waiting.get(at - 1),
        false if at + 1 == waiting.len() => return,
        false => waiting.get(at + 2),
    };
    app.move_transfer(transfer, before.map(|before| &**before));
}

impl Details {
    fn new(transfer: &Arc<Transfer>) -> Rc<Self> {
        let small = |classes: &'static [&'static str]| {
            gtk::Label::builder().xalign(0.0).wrap(true).css_classes(classes).build()
        };
        let content = gtk::Box::new(gtk::Orientation::Vertical, 6);
        content.set_margin_top(6);
        // In line with the text above.
        content.set_margin_start(26);
        let details = Self {
            transfer: transfer.clone(),
            revealer: gtk::Revealer::new(),
            route: small(&["caption"]),
            list: gtk::Box::new(gtk::Orientation::Vertical, 6),
            shown: RefCell::default(),
            lines: RefCell::default(),
            others: small(&["caption", "dim-label"]),
            is_asking: Cell::default(),
        };
        content.append(&details.route);
        content.append(&details.list);
        content.append(&details.others);
        details.revealer.set_child(Some(&content));
        // There is nothing to see or to focus until then.
        details.revealer.set_visible(false);
        Rc::new(details)
    }

    fn is_shown(&self) -> bool {
        self.revealer.reveals_child()
    }

    fn toggle(self: &Rc<Self>) {
        let is_shown = !self.is_shown();
        self.revealer.set_visible(true);
        self.revealer.set_reveal_child(is_shown);
        if !is_shown {
            self.revealer.set_visible(false);
        }
        self.refresh();
    }

    /// Only costs anything while somebody is looking.
    fn refresh(self: &Rc<Self>) {
        if !self.is_shown() || self.is_asking.replace(true) {
            return;
        }
        let transfer = self.transfer.clone();
        let parts = starport_app::run(async move { Ok(transfer.parts(MOST_PARTS).await) });
        glib::spawn_future_local(glib::clone!(
            #[strong(rename_to = details)]
            self,
            async move {
                let parts = parts.await;
                details.is_asking.set(false);
                if let Ok(parts) = parts {
                    details.show(parts);
                }
            }
        ));
    }

    fn line(&self, item: Option<usize>) -> Line {
        let line = Line::small();
        if let Some(item) = item {
            let stop = line.button("process-stop-symbolic", &text!("Leave Out"));
            let transfer = self.transfer.clone();
            stop.connect_clicked(move |_| transfer.cancel_item(item));
        }
        line
    }

    fn show(&self, parts: Parts) {
        self.route.set_label(&route(&self.transfer));
        if *self.shown.borrow() == parts {
            return;
        }
        let mut lines = self.lines.borrow_mut();
        while lines.len() > parts.parts.len() {
            self.list.remove(&lines.pop().expect("there are more").content);
        }
        for (index, part) in parts.parts.iter().enumerate() {
            if index == lines.len() {
                let line = self.line(part.item);
                self.list.append(&line.content);
                lines.push(line);
            } else if self.shown.borrow().parts[index].item != part.item {
                // Its button is about something else.
                let line = self.line(part.item);
                self.list.insert_child_after(&line.content, Some(&lines[index].content));
                self.list.remove(&lines[index].content);
                lines[index] = line;
            }
            lines[index].show(&part.status);
        }
        let others = parts.others;
        self.others.set_visible(others > 0);
        self.others.set_label(&plural!(
            others,
            "{count} more file",
            "{count} more files",
            count = number(others)
        ));
        drop(lines);
        self.shown.replace(parts);
    }
}

/// Everything that went wrong, not just the beginning of it.
pub fn complain(transfer: &Transfer, window: &Window) {
    const MOST: usize = 12;
    let problems = transfer.problems();
    let mut text = problems.iter().take(MOST).cloned().collect::<Vec<_>>().join("\n\n");
    if problems.len() > MOST {
        let more = problems.len() - MOST;
        text += "\n\n";
        text += &plural!(more, "There is {more} more.", "There are {more} more.");
    }
    questions::complain(window, &status(transfer).title, &text);
}

#[cfg(test)]
pub(crate) fn test_waiting_transfers(ui: &Rc<crate::Ui>) {
    use std::time::{Duration, Instant};

    use starport_app::{Phase, SavedServer};

    let main = glib::MainContext::default();
    let until = |is_true: &dyn Fn() -> bool| {
        let start = Instant::now();
        while !is_true() {
            assert!(start.elapsed() < Duration::from_secs(20), "that never happened");
            main.iteration(false);
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let window = ui.open_window();
    // Of other tests.
    ui.app.cancel_all_transfers();
    until(&|| {
        ui.app.clear_finished_transfers();
        ui.app.transfers().is_empty()
    });
    // Nobody answers there.
    let server = SavedServer {
        host: "127.0.0.1".into(),
        port: Some(1),
        name: "Nowhere".into(),
        ..Default::default()
    };
    ui.app.save_server(server.clone()).unwrap();
    let connection = ui.app.open(&server).unwrap();
    let files = ["one.txt", "two.txt"].map(|name| glib::tmp_dir().join(name));
    let folder = starport_core::RemotePath::from("/srv/files");
    let transfer = ui.app.upload(files.to_vec(), &folder, &connection);
    let other = ui.app.upload(files.to_vec(), &folder, &connection);
    let list = &window.transfer_list();
    list.reload(&window);
    let with = |transfer: &Arc<Transfer>, check: &dyn Fn(&Row)| {
        let rows = list.rows.borrow();
        check(rows.iter().find(|row| row.transfer.id == transfer.id).expect("a row"));
    };
    until(&|| transfer.phase() == Phase::WaitingForConnection);
    list.reload(&window);
    with(&transfer, &|row| {
        assert!(row.stop.get_visible() && row.pause.get_visible() && row.resume.get_visible());
        assert!(!row.retry.get_visible() && !row.show.get_visible());
        assert!(row.line.detail.label().contains("Trying again in"), "{}", row.line.detail.label());
        row.pause.emit_clicked();
    });
    list.reload(&window);
    with(&transfer, &|row| {
        assert_eq!(row.line.detail.label(), "Paused");
        assert!(!row.pause.get_visible() && row.resume.get_visible());
        assert!(!row.details.revealer.get_visible());
        row.details.toggle();
    });
    assert!(!list.clear.is_sensitive() && list.resume_all.is_enabled());
    let find = |row: &Row| row.transfer.id == transfer.id;
    let details = list.rows.borrow().iter().find(|row| find(row)).unwrap().details.clone();
    {
        until(&|| details.lines.borrow().len() == 2);
        assert_eq!(details.route.label(), "To “files” on “Nowhere”");
        assert_eq!(details.lines.borrow()[1].title.label(), "two.txt");
    }
    // What is there for each in the menu.
    let labels = |transfer: &Transfer| {
        let menu = menu(transfer, false);
        let sections = (0..menu.n_items()).filter_map(|index| menu.item_link(index, "section"));
        let label = |section: &gio::MenuModel, index| {
            section.item_attribute_value(index, "label", None).unwrap().get::<String>().unwrap()
        };
        sections
            .flat_map(|section| {
                (0..section.n_items()).map(|i| label(&section, i)).collect::<Vec<_>>()
            })
            .collect::<Vec<_>>()
    };
    let expected = ["Show Details", "Resume", "Stop", "Transfer First", "Move Up", "Move Down"];
    assert_eq!(labels(&transfer), expected);
    if let Ok(path) = std::env::var("STARPORT_PICTURE") {
        list.button.popup();
        let start = Instant::now();
        until(&|| start.elapsed() > Duration::from_secs(2));
        let popover = list.button.popover().unwrap();
        let paintable = gtk::WidgetPaintable::new(Some(&popover));
        let snapshot = gtk::Snapshot::new();
        let (width, height) = (popover.width(), popover.height());
        paintable.snapshot(&snapshot, width.into(), height.into());
        let node = snapshot.to_node().expect("something to see");
        let texture = popover.native().unwrap().renderer().unwrap().render_texture(node, None);
        texture.save_to_png(path).unwrap();
        list.button.popdown();
    }
    ui.app.remove_transfer(&other);
    transfer.cancel();
    until(&|| transfer.is_over());
    list.reload(&window);
    assert!(list.clear.is_sensitive());
    list.clear.emit_clicked();
    until(&|| ui.app.transfers().iter().all(|known| known.id != transfer.id));
    ui.app.remove_server(server.id).unwrap();
    window.close_for_test();
}
