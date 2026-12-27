//! The part of the sidebar with SSH tunnels, and the dialog to set one up.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use adw::prelude::*;
use gtk::{gdk, gio, glib};
use starport_app::{App, SavedTunnel, TunnelPhase, TunnelReport};
use starport_core::{Forward, ForwardKind, Result};
use starport_text::text;

use crate::{
    questions,
    through::JumpRows,
    window::{Window, line, unparent_when_closed},
};

/// Not there as long as there are no tunnels.
pub struct TunnelList {
    app: App,
    pub widget: gtk::Box,
    list: gtk::ListBox,
    shown: RefCell<Vec<TunnelReport>>,
}

impl TunnelList {
    pub fn new(app: &App) -> Rc<Self> {
        let add = gtk::Button::builder()
            .icon_name("list-add-symbolic")
            .tooltip_text(text!("New SSH Tunnel"))
            .action_name("win.new-tunnel")
            .css_classes(["flat", "circular"])
            .build();
        let title = gtk::Label::builder()
            .label(text!("Tunnels"))
            .css_classes(["heading", "dim-label"])
            .margin_start(12)
            .build();
        let heading = gtk::CenterBox::builder()
            .start_widget(&title)
            .end_widget(&add)
            .margin_top(12)
            .margin_end(12)
            .build();
        let list = gtk::ListBox::builder().css_classes(["navigation-sidebar"]).build();
        list.set_selection_mode(gtk::SelectionMode::None);
        list.update_property(&[gtk::accessible::Property::Label(&text!("Tunnels"))]);
        let widget = gtk::Box::new(gtk::Orientation::Vertical, 0);
        widget.append(&heading);
        widget.append(&list);
        Rc::new(Self { app: app.clone(), widget, list, shown: RefCell::default() })
    }

    pub fn listen(self: &Rc<Self>, window: &Rc<Window>) {
        self.list.connect_row_activated(glib::clone!(
            #[weak(rename_to = tunnels)]
            self,
            #[weak]
            window,
            move |_, row| {
                if let Some(report) = tunnels.report(row) {
                    let bounds = row.compute_bounds(&tunnels.list);
                    let place =
                        bounds.map(|b| (b.x() + 40.0, b.y() + b.height())).unwrap_or_default();
                    tunnels.show_menu(&report, &window, place.0.into(), place.1.into());
                }
            }
        ));
        let click = gtk::GestureClick::builder().button(gdk::BUTTON_SECONDARY).build();
        click.connect_pressed(glib::clone!(
            #[weak(rename_to = tunnels)]
            self,
            #[weak]
            window,
            move |_, _, x, y| {
                let row = tunnels.list.row_at_y(y as i32);
                if let Some(report) = row.and_then(|row| tunnels.report(&row)) {
                    tunnels.show_menu(&report, &window, x, y);
                }
            }
        ));
        self.list.add_controller(click);
        self.reload();
    }

    fn report(&self, row: &gtk::ListBoxRow) -> Option<TunnelReport> {
        self.shown.borrow().get(row.index() as usize).cloned()
    }

    pub fn reload(&self) {
        let reports = self.app.tunnels();
        self.widget.set_visible(!reports.is_empty());
        self.list.remove_all();
        for report in &reports {
            self.list.append(&self.row(report));
        }
        self.shown.replace(reports);
    }

    fn row(&self, report: &TunnelReport) -> gtk::ListBoxRow {
        let text = gtk::Box::new(gtk::Orientation::Vertical, 1);
        text.set_hexpand(true);
        text.set_valign(gtk::Align::Center);
        text.append(&line(&report.title, &[]));
        for summary in report.summary.lines() {
            text.append(&line(summary, &["caption", "dim-label"]));
        }
        let status = match &report.problem {
            Some(problem) => format!("{} {problem}", report.status),
            None => report.status.clone(),
        };
        match (report.phase, &report.problem) {
            (TunnelPhase::Failed | TunnelPhase::Waiting, _) | (_, Some(_)) => {
                text.append(&line(&report.status, &["caption", "warning"]));
            }
            (TunnelPhase::Connecting, _) => {
                text.append(&line(&report.status, &["caption", "dim-label"]));
            }
            _ => {}
        }
        let content = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        let icon = gtk::Image::from_icon_name("network-transmit-receive-symbolic");
        if report.phase == TunnelPhase::Connected {
            icon.add_css_class("accent");
        }
        content.append(&icon);
        content.append(&text);
        let (icon, tooltip) = match report.is_active() {
            true => ("media-eject-symbolic", text!("Disconnect")),
            false => ("media-playback-start-symbolic", text!("Connect")),
        };
        let toggle = gtk::Button::builder()
            .icon_name(icon)
            .tooltip_text(tooltip)
            .valign(gtk::Align::Center)
            .css_classes(["flat", "circular"])
            .build();
        let (app, id, is_active) = (self.app.clone(), report.tunnel.id.clone(), report.is_active());
        toggle.connect_clicked(move |_| match is_active {
            true => app.stop_tunnel(&id),
            false => app.start_tunnel(&id),
        });
        content.append(&toggle);
        let tooltip = format!("{}\n{status}", report.summary);
        gtk::ListBoxRow::builder().child(&content).tooltip_text(tooltip).build()
    }

    fn show_menu(&self, report: &TunnelReport, window: &Rc<Window>, x: f64, y: f64) {
        let actions = gio::SimpleActionGroup::new();
        let add = |name: &str, run: Box<dyn Fn()>| {
            let action = gio::SimpleAction::new(name, None);
            action.connect_activate(move |_, _| run());
            actions.add_action(&action);
        };
        let menu = gio::Menu::new();
        let first = gio::Menu::new();
        let (app, id) = (self.app.clone(), report.tunnel.id.clone());
        match report.is_active() {
            true => first.append(Some(&text!("_Disconnect")), Some("tunnel.toggle")),
            false => first.append(Some(&text!("C_onnect")), Some("tunnel.toggle")),
        }
        let is_active = report.is_active();
        add(
            "toggle",
            Box::new(move || match is_active {
                true => app.stop_tunnel(&id),
                false => app.start_tunnel(&id),
            }),
        );
        if let Some(address) = report.local_address.clone() {
            first.append(Some(&text!("_Copy Local Address")), Some("tunnel.copy"));
            let clipboard = self.widget.clipboard();
            add("copy", Box::new(move || clipboard.set_text(&address)));
        }
        if let Some(problem) = report.problem.clone() {
            first.append(Some(&text!("Show _Problem…")), Some("tunnel.problem"));
            let (window, title) = (window.clone(), report.title.clone());
            add("problem", Box::new(move || questions::complain(&window, &title, &problem)));
        }
        menu.append_section(None, &first);
        let second = gio::Menu::new();
        second.append(Some(&text!("_Edit…")), Some("tunnel.edit"));
        let (editing, tunnel) = (window.clone(), report.tunnel.clone());
        add("edit", Box::new(move || present(&editing, Some(tunnel.clone()))));
        second.append(Some(&text!("_Remove…")), Some("tunnel.remove"));
        let (window, report) = (window.clone(), report.clone());
        add(
            "remove",
            Box::new(move || {
                glib::spawn_future_local(remove(window.clone(), report.clone()));
            }),
        );
        menu.append_section(None, &second);
        let popover = gtk::PopoverMenu::from_model(Some(&menu));
        popover.insert_action_group("tunnel", Some(&actions));
        popover.set_has_arrow(false);
        popover.set_halign(gtk::Align::Start);
        popover.set_parent(&self.widget);
        // The list may go away along with everything in it when something changes.
        let place = self
            .list
            .compute_point(&self.widget, &gtk::graphene::Point::new(x as f32, y as f32))
            .map_or((0, 0), |point| (point.x() as i32, point.y() as i32));
        popover.set_pointing_to(Some(&gdk::Rectangle::new(place.0, place.1, 1, 1)));
        unparent_when_closed(&popover);
        popover.popup();
    }
}

async fn remove(window: Rc<Window>, report: TunnelReport) {
    let title = text!("Remove the tunnel “{name}”?", name = report.title);
    if !questions::confirm(&window, &title, "", &text!("_Remove")).await {
        return;
    }
    if let Err(error) = window.ui().app.remove_tunnel(&report.tunnel.id) {
        questions::complain(&window, &text!("Couldn't Remove the Tunnel"), &error.message);
    }
}

const KINDS: [ForwardKind; 3] = [ForwardKind::Local, ForwardKind::Remote, ForwardKind::Dynamic];

/// The rows for one port.
struct PortRows {
    widget: adw::PreferencesGroup,
    kind: adw::ComboRow,
    listen: adw::EntryRow,
    destination: adw::EntryRow,
    remove: gtk::Button,
}

impl PortRows {
    fn new(forward: &Forward) -> Rc<Self> {
        let titles = [
            text!("To a remote service"),
            text!("From the server to this computer"),
            text!("SOCKS5 proxy"),
        ];
        let titles: Vec<_> = titles.iter().map(String::as_str).collect();
        let entry =
            |text: &str| adw::EntryRow::builder().activates_default(true).text(text).build();
        let kind = KINDS.iter().position(|kind| *kind == forward.kind).unwrap_or(0);
        let rows = Rc::new(Self {
            widget: adw::PreferencesGroup::builder().title(text!("Port")).build(),
            kind: adw::ComboRow::builder()
                .title(text!("Leads"))
                .model(&gtk::StringList::new(&titles))
                .selected(kind as u32)
                .build(),
            listen: entry(&forward.listen_text()),
            destination: entry(&match forward.host.is_empty() {
                true => String::new(),
                false => forward.destination_text(),
            }),
            remove: gtk::Button::builder()
                .icon_name("user-trash-symbolic")
                .tooltip_text(text!("Remove"))
                .css_classes(["flat"])
                .build(),
        });
        rows.widget.set_header_suffix(Some(&rows.remove));
        rows.widget.add(&rows.kind);
        rows.widget.add(&rows.listen);
        rows.widget.add(&rows.destination);
        rows.listen.set_tooltip_text(Some(&text!(
            "Enter an address as well, like 0.0.0.0:8080, to let other devices connect."
        )));
        rows.kind_changed();
        rows.kind.connect_selected_notify(glib::clone!(
            #[weak]
            rows,
            move |_| rows.kind_changed()
        ));
        rows
    }

    fn kind(&self) -> ForwardKind {
        KINDS.get(self.kind.selected() as usize).copied().unwrap_or_default()
    }

    fn kind_changed(&self) {
        let is_remote = self.kind() == ForwardKind::Remote;
        self.listen.set_title(&match is_remote {
            true => text!("Port on the Server (automatic)"),
            false => text!("Local Port (automatic)"),
        });
        self.destination.set_title(&match is_remote {
            true => text!("Destination, like localhost:3000"),
            false => text!("Destination, like database.internal:5432"),
        });
        self.destination.set_visible(self.kind() != ForwardKind::Dynamic);
    }

    fn read(&self) -> Result<Forward> {
        Forward::parse(self.kind(), &self.listen.text(), &self.destination.text())
    }
}

struct Form {
    tunnel: SavedTunnel,
    dialog: adw::Dialog,
    name: adw::EntryRow,
    server: Rc<JumpRows>,
    ports: RefCell<Vec<Rc<PortRows>>>,
    port_box: gtk::Box,
    starts: adw::SwitchRow,
    done: gtk::Button,
    is_new: bool,
    /// While the user is asked something.
    is_busy: Cell<bool>,
}

/// To set up a new one, or change one that is there.
pub fn present(window: &Rc<Window>, tunnel: Option<SavedTunnel>) {
    let form = Form::new(&window.ui().app, tunnel);
    // It is needed for as long as the dialog is open.
    let open = Cell::new(Some(form.clone()));
    form.dialog.connect_closed(move |_| drop(open.take()));
    form.done.connect_clicked(glib::clone!(
        #[weak]
        form,
        #[weak]
        window,
        move |_| {
            if !form.is_busy.replace(true) {
                glib::spawn_future_local(async move {
                    form.save(&window).await;
                    form.is_busy.set(false);
                });
            }
        }
    ));
    form.dialog.present(Some(window.widget()));
    form.ports.borrow()[0].destination.grab_focus();
}

impl Form {
    fn new(app: &App, tunnel: Option<SavedTunnel>) -> Rc<Self> {
        let is_new = tunnel.is_none();
        let tunnel = tunnel.unwrap_or_else(|| app.new_tunnel());
        let done = gtk::Button::builder()
            .label(if is_new { text!("C_onnect") } else { text!("_Save") })
            .use_underline(true)
            .css_classes(["suggested-action"])
            .build();
        let form = Rc::new(Self {
            dialog: adw::Dialog::builder()
                .title(if is_new { text!("New SSH Tunnel") } else { text!("Edit SSH Tunnel") })
                .content_width(460)
                .default_widget(&done)
                .build(),
            name: adw::EntryRow::builder()
                .title(text!("Name (optional)"))
                .text(&tunnel.name)
                .activates_default(true)
                .build(),
            server: JumpRows::new(
                &text!("SSH Server"),
                &text!("Server"),
                app.tunnel_servers(&tunnel),
            ),
            ports: RefCell::default(),
            port_box: gtk::Box::new(gtk::Orientation::Vertical, 24),
            starts: adw::SwitchRow::builder()
                .title(text!("Connect When Starport _Starts"))
                .use_underline(true)
                .active(tunnel.starts_with_app)
                .build(),
            done,
            is_new,
            is_busy: Cell::default(),
            tunnel,
        });
        for forward in &form.tunnel.forwards {
            form.add_port(forward);
        }
        // The file may have been edited.
        if form.tunnel.forwards.is_empty() {
            form.add_port(&Forward::default());
        }

        let add = gtk::Button::builder()
            .label(text!("_Add Another Port"))
            .use_underline(true)
            .halign(gtk::Align::Center)
            .css_classes(["pill"])
            .build();
        add.connect_clicked(glib::clone!(
            #[weak]
            form,
            move |_| form.add_port(&Forward::default())
        ));
        let ports = adw::PreferencesGroup::new();
        form.port_box.append(&add);
        ports.add(&form.port_box);
        let list = adw::PreferencesGroup::new();
        list.add(&form.name);
        list.add(&form.starts);
        let page = adw::PreferencesPage::new();
        for group in [&form.server.widget, &ports, &list] {
            page.add(group);
        }
        let header = adw::HeaderBar::builder()
            .show_start_title_buttons(false)
            .show_end_title_buttons(false)
            .build();
        let cancel = gtk::Button::builder().label(text!("_Cancel")).use_underline(true).build();
        cancel.connect_clicked(glib::clone!(
            #[weak(rename_to = dialog)]
            form.dialog,
            move |_| {
                dialog.close();
            }
        ));
        header.pack_start(&cancel);
        header.pack_end(&form.done);
        let view = adw::ToolbarView::new();
        view.add_top_bar(&header);
        view.set_content(Some(&page));
        form.dialog.set_child(Some(&view));
        form
    }

    fn add_port(self: &Rc<Self>, forward: &Forward) {
        let rows = PortRows::new(forward);
        let last = self.ports.borrow().last().map(|rows| rows.widget.clone());
        self.port_box.insert_child_after(&rows.widget, last.as_ref());
        rows.remove.connect_clicked(glib::clone!(
            #[weak(rename_to = form)]
            self,
            #[weak]
            rows,
            move |_| {
                form.port_box.remove(&rows.widget);
                form.ports.borrow_mut().retain(|other| !Rc::ptr_eq(other, &rows));
                form.show_remove();
            }
        ));
        self.ports.borrow_mut().push(rows);
        self.show_remove();
    }

    /// There has to be one.
    fn show_remove(&self) {
        let ports = self.ports.borrow();
        ports.iter().for_each(|rows| rows.remove.set_visible(ports.len() > 1));
    }

    fn read(&self) -> Result<SavedTunnel> {
        let forwards = self.ports.borrow().iter().map(|rows| rows.read()).collect::<Result<_>>()?;
        Ok(SavedTunnel {
            id: self.tunnel.id.clone(),
            name: self.name.text().trim().into(),
            through: self.server.read()?,
            forwards,
            starts_with_app: self.starts.is_active(),
        })
    }

    async fn save(&self, window: &Rc<Window>) {
        let complain = |message: &str| {
            questions::complain(window, &text!("Couldn't Save the Tunnel"), message)
        };
        let mut tunnel = match self.read() {
            Ok(tunnel) => tunnel,
            Err(error) => return complain(&error.message),
        };
        let app = &window.ui().app;
        if let Err(error) = app.check_tunnel(&tunnel) {
            return complain(&error.message);
        }
        tunnel.keep_consent(&self.tunnel);
        if tunnel.is_open_to_others() {
            let title = text!("Let other devices connect?");
            let detail = text!(
                "Anyone who can reach the address you entered will be able to use this tunnel. To use it only on \
                 the same computer, enter just a port."
            );
            if !questions::confirm(window, &title, &detail, &text!("_Allow")).await {
                return;
            }
            tunnel.expose();
        }
        let id = tunnel.id.clone();
        if let Err(error) = app.save_tunnel(tunnel) {
            return complain(&error.message);
        }
        if self.is_new {
            app.start_tunnel(&id);
        }
        self.dialog.close();
    }
}

#[cfg(test)]
pub(crate) fn test_tunnels(app: &App) {
    let form = Form::new(app, None);
    assert!(form.read().is_err(), "nothing entered yet");
    form.server.choose_other();
    form.server.enter("me@bastion");
    let first = form.ports.borrow()[0].clone();
    assert!(!first.remove.is_visible());
    first.listen.set_text("5433");
    first.destination.set_text("database.internal:5432");
    form.add_port(&Forward::default());
    assert!(first.remove.is_visible());
    let second = form.ports.borrow()[1].clone();
    second.kind.set_selected(2);
    assert!(!second.destination.is_visible());
    let tunnel = form.read().unwrap();
    assert_eq!(tunnel.through[0].host, "bastion");
    assert_eq!(tunnel.title(), "database.internal:5432");
    assert_eq!(tunnel.forwards.len(), 2);
    second.listen.set_text("0.0.0.0:1080");
    assert!(form.read().unwrap().is_open_to_others());
    second.remove.emit_clicked();
    let tunnel = form.read().unwrap();
    assert_eq!(tunnel.forwards.len(), 1);

    let list = TunnelList::new(app);
    list.reload();
    assert!(!list.widget.is_visible());
    app.save_tunnel(tunnel.clone()).unwrap();
    list.reload();
    assert!(list.widget.is_visible());
    assert_eq!(list.shown.borrow()[0].summary, "127.0.0.1:5433 → database.internal:5432");
    // The same again, as it was saved.
    assert_eq!(Form::new(app, Some(tunnel.clone())).read().unwrap(), tunnel);
    app.remove_tunnel(&tunnel.id).unwrap();
    let empty = Form::new(app, Some(SavedTunnel { forwards: Vec::new(), ..tunnel }));
    assert_eq!(empty.ports.borrow().len(), 1, "there is always one to fill in");
}
