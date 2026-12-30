//! Asks how to reach a server, to connect to a new one or change a saved one.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use adw::prelude::*;
use gtk::{gio, glib};
use starport_app::{App, Jump, Kind, SavedServer};
use starport_text::{localize, text, text_later};

use crate::{
    icons::{self, COLORS, ICONS, ServerColor, ServerIcon},
    through::JumpRows,
    window::Window,
};

/// The protocols, each with the kinds of encryption to choose from. The first is the safest.
const PROTOCOLS: [(&str, &[(Kind, &str)]); 6] = [
    ("SFTP (SSH)", &[(Kind::Sftp, "SSH")]),
    (
        "FTP",
        &[
            (Kind::FtpTls, text_later!("Explicit TLS")),
            (Kind::FtpImplicitTls, text_later!("Implicit TLS (legacy)")),
            (Kind::FtpUnencrypted, text_later!("None (insecure)")),
        ],
    ),
    (
        text_later!("S3/compatible"),
        &[(Kind::S3, "HTTPS"), (Kind::S3Unencrypted, text_later!("None (insecure)"))],
    ),
    (
        text_later!("SMB (Windows)"),
        &[(Kind::Smb, "SMB 3"), (Kind::SmbUnencrypted, text_later!("None (insecure)"))],
    ),
    (
        "WebDAV",
        &[(Kind::Webdav, "HTTPS"), (Kind::WebdavUnencrypted, text_later!("None (insecure)"))],
    ),
    ("NFS", &[(Kind::Nfs, text_later!("None (insecure)"))]),
];

struct Form {
    server: RefCell<SavedServer>,
    dialog: adw::Dialog,
    protocol: adw::ComboRow,
    encryption: adw::ComboRow,
    host: adw::EntryRow,
    port: adw::EntryRow,
    user: adw::EntryRow,
    ssh_key: adw::EntryRow,
    choose_key: gtk::Button,
    folder: adw::EntryRow,
    region: adw::EntryRow,
    through: Rc<JumpRows>,
    app: App,
    name: adw::EntryRow,
    icon: adw::ComboRow,
    icon_color: adw::ComboRow,
    keep: adw::SwitchRow,
    presence: adw::SwitchRow,
    note: gtk::Label,
    done: gtk::Button,
    /// While the form is changed by us.
    is_filling: Cell<bool>,
    /// Set when a chunk containing `://` is inserted at once, such as by pasting.
    pasted_address: Cell<bool>,
}

/// `done` gets the server, whether to keep it in the sidebar, and the dialog to close once done.
pub fn present(
    window: &Window,
    server: Option<SavedServer>,
    done: impl Fn(SavedServer, bool, adw::Dialog) + 'static,
) {
    let form = Form::new(&window.ui().app, server, done);
    form.dialog.present(Some(window.widget()));
    form.host.grab_focus();
}

impl Form {
    fn new(
        app: &App,
        server: Option<SavedServer>,
        done: impl Fn(SavedServer, bool, adw::Dialog) + 'static,
    ) -> Rc<Self> {
        let is_editing = server.is_some();
        let server = server.unwrap_or_default();
        let choices = app.jump_choices(&server);
        let entry = || adw::EntryRow::builder().activates_default(true).build();
        let titles: Vec<_> = PROTOCOLS.iter().map(|(title, _)| localize(title)).collect();
        let button = gtk::Button::builder()
            .label(if is_editing { text!("_Save") } else { text!("C_onnect") })
            .use_underline(true)
            .css_classes(["suggested-action"])
            .build();
        let form = Rc::new(Self {
            server: RefCell::new(server),
            dialog: adw::Dialog::builder()
                .title(if is_editing { text!("Edit Server") } else { text!("Connect to Server") })
                .content_width(460)
                .default_widget(&button)
                .build(),
            protocol: adw::ComboRow::builder()
                .title(text!("Protocol"))
                .model(&gtk::StringList::new(&titles))
                .build(),
            encryption: adw::ComboRow::builder().title(text!("Encryption")).build(),
            host: entry(),
            port: entry(),
            user: entry(),
            ssh_key: entry(),
            choose_key: gtk::Button::builder()
                .icon_name("document-open-symbolic")
                .tooltip_text(text!("Choose a File"))
                .valign(gtk::Align::Center)
                .css_classes(["flat"])
                .build(),
            folder: entry(),
            region: entry(),
            through: JumpRows::new(&text!("Connect Through"), &text!("Jump Host"), choices),
            app: app.clone(),
            name: entry(),
            icon: icons::chooser(&text!("Icon")),
            icon_color: icons::color_chooser(&text!("Icon Color")),
            keep: adw::SwitchRow::builder()
                .title(text!("_Keep in Sidebar"))
                .use_underline(true)
                .build(),
            presence: adw::SwitchRow::builder()
                .title(text!("Require _Authentication"))
                .subtitle(text!("Confirm with your fingerprint or password before connecting"))
                .use_underline(true)
                .build(),
            note: gtk::Label::builder().wrap(true).xalign(0.0).build(),
            done: button,
            is_filling: Cell::default(),
            pasted_address: Cell::default(),
        });
        form.arrange(is_editing);
        form.fill();
        form.listen(done, is_editing);
        form
    }
    fn arrange(&self, is_editing: bool) {
        self.ssh_key.set_title(&text!("SSH Key (automatic)"));
        self.ssh_key.add_suffix(&self.choose_key);
        self.region.set_title(&text!("Region (automatic)"));
        self.name.set_title(&text!("Name (optional)"));
        self.port.set_input_purpose(gtk::InputPurpose::Digits);
        self.keep.set_active(true);
        self.keep.set_visible(!is_editing);

        let how = adw::PreferencesGroup::new();
        how.add(&self.protocol);
        how.add(&self.encryption);
        let place = adw::PreferencesGroup::new();
        let rows = [&self.host, &self.port, &self.user, &self.ssh_key, &self.folder, &self.region];
        for row in rows {
            place.add(row);
        }
        let list = adw::PreferencesGroup::new();
        list.add(&self.name);
        list.add(&self.icon);
        list.add(&self.icon_color);
        list.add(&self.keep);
        list.add(&self.presence);
        // It goes by the servers in the list.
        self.keep.bind_property("active", &self.presence, "sensitive").sync_create().build();
        let note = adw::PreferencesGroup::new();
        note.add(&self.note);
        let page = adw::PreferencesPage::new();
        for group in [&how, &place, &self.through.widget, &note, &list] {
            page.add(group);
        }

        let header = adw::HeaderBar::builder()
            .show_start_title_buttons(false)
            .show_end_title_buttons(false)
            .build();
        let cancel = gtk::Button::builder().label(text!("_Cancel")).use_underline(true).build();
        let dialog = self.dialog.downgrade();
        cancel.connect_clicked(move |_| {
            if let Some(dialog) = dialog.upgrade() {
                dialog.close();
            }
        });
        header.pack_start(&cancel);
        header.pack_end(&self.done);
        let view = adw::ToolbarView::new();
        view.add_top_bar(&header);
        view.set_content(Some(&page));
        self.dialog.set_child(Some(&view));
    }

    fn listen(
        self: &Rc<Self>,
        done: impl Fn(SavedServer, bool, adw::Dialog) + 'static,
        is_editing: bool,
    ) {
        // The handlers keep the form alive, for as long as there is a dialog.
        self.protocol.connect_selected_notify(glib::clone!(
            #[strong(rename_to = form)]
            self,
            move |_| {
                if !form.is_filling.get() {
                    form.select(form.options()[0].0);
                    form.kind_changed();
                }
            }
        ));
        self.encryption.connect_selected_notify(glib::clone!(
            #[strong(rename_to = form)]
            self,
            move |_| {
                if !form.is_filling.get() {
                    form.kind_changed();
                }
            }
        ));
        // One that this version does not know stays, unless the user chooses something.
        self.icon.connect_selected_notify(glib::clone!(
            #[strong(rename_to = form)]
            self,
            move |row| {
                if !form.is_filling.get() {
                    let index = (row.selected() as usize).checked_sub(1);
                    let icon = index.and_then(|index| ICONS.get(index)).map(|icon| icon.id.into());
                    form.server.borrow_mut().icon = icon;
                }
            }
        ));
        self.icon_color.connect_selected_notify(glib::clone!(
            #[strong(rename_to = form)]
            self,
            move |row| {
                if !form.is_filling.get() {
                    let index = (row.selected() as usize).checked_sub(1);
                    let color =
                        index.and_then(|index| COLORS.get(index)).map(|color| color.id.into());
                    form.server.borrow_mut().icon_color = color;
                }
            }
        ));
        // Only split immediately on paste (multi-character insertion with a scheme); typing an
        // address by hand is taken apart on focus loss or submit. Connect to the editable delegate
        // because AdwEntryRow does not re-emit `insert-text` from its internal GtkText.
        let editable = self.host.delegate().unwrap_or_else(|| self.host.clone().upcast());
        editable.connect_insert_text(glib::clone!(
            #[strong(rename_to = form)]
            self,
            move |_, text, _| {
                let is_address = text.contains("://") || text.trim_start().starts_with(r"\\");
                if !form.is_filling.get() && is_address {
                    form.pasted_address.set(true);
                }
            }
        ));
        self.host.connect_changed(glib::clone!(
            #[strong(rename_to = form)]
            self,
            move |_| {
                if form.pasted_address.take() {
                    form.take_address();
                }
                form.validate();
            }
        ));
        let focus = gtk::EventControllerFocus::new();
        focus.connect_leave(glib::clone!(
            #[strong(rename_to = form)]
            self,
            move |_| form.take_address()
        ));
        self.host.add_controller(focus);
        for row in [&self.port, &self.user] {
            row.connect_changed(glib::clone!(
                #[strong(rename_to = form)]
                self,
                move |_| form.validate()
            ));
        }
        self.through.connect_changed(glib::clone!(
            #[strong(rename_to = form)]
            self,
            move || form.validate()
        ));
        self.choose_key.connect_clicked(glib::clone!(
            #[strong(rename_to = form)]
            self,
            move |_| form.choose_key()
        ));
        self.done.connect_clicked(glib::clone!(
            #[strong(rename_to = form)]
            self,
            move |_| {
                form.take_address();
                let server = form.read();
                if !server.is_complete() || !form.has_way(server.kind) {
                    return;
                }
                done(server, is_editing || form.keep.is_active(), form.dialog.clone());
            }
        ));
    }

    fn choose_key(self: &Rc<Self>) {
        let dialog =
            gtk::FileDialog::builder().title(text!("Choose a Private Key")).modal(true).build();
        // Hidden, so it would take a while to find.
        let usual = glib::home_dir().join(".ssh");
        if usual.is_dir() {
            dialog.set_initial_folder(Some(&gio::File::for_path(usual)));
        }
        let window = self.dialog.root().and_downcast::<gtk::Window>();
        let form = self.clone();
        glib::spawn_future_local(async move {
            let chosen = dialog.open_future(window.as_ref()).await;
            let Some(path) = chosen.ok().and_then(|file| file.path()) else { return };
            form.ssh_key.set_text(&match path.strip_prefix(glib::home_dir()) {
                Ok(rest) => format!("~/{}", rest.display()),
                Err(_) => path.display().to_string(),
            });
        });
    }

    fn options(&self) -> &'static [(Kind, &'static str)] {
        PROTOCOLS.get(self.protocol.selected() as usize).map_or(PROTOCOLS[0].1, |found| found.1)
    }

    fn kind(&self) -> Kind {
        let options = self.options();
        options.get(self.encryption.selected() as usize).unwrap_or(&options[0]).0
    }

    fn select(&self, kind: Kind) {
        self.is_filling.set(true);
        let is_kind = |option: &(Kind, &str)| option.0 == kind;
        let protocol = PROTOCOLS.iter().position(|(_, options)| options.iter().any(is_kind));
        self.protocol.set_selected(protocol.unwrap_or(0) as u32);
        let options = self.options();
        let titles: Vec<_> = options.iter().map(|(_, title)| localize(title)).collect();
        self.encryption.set_model(Some(&gtk::StringList::new(&titles)));
        self.encryption.set_selected(options.iter().position(is_kind).unwrap_or(0) as u32);
        self.is_filling.set(false);
    }

    fn fill(&self) {
        let server = self.server.borrow().clone();
        self.select(server.kind);
        self.is_filling.set(true);
        self.host.set_text(&server.host);
        self.port.set_text(&server.port.map(|port| port.to_string()).unwrap_or_default());
        self.user.set_text(&server.user);
        self.ssh_key.set_text(server.ssh_key.as_deref().unwrap_or_default());
        self.folder.set_text(&server.folder);
        self.region.set_text(server.region.as_deref().unwrap_or_default());
        self.name.set_text(&server.name);
        self.presence.set_active(server.requires_presence);
        let icon = ServerIcon::of(&server).map(|icon| icon.id);
        let index = icon.and_then(|id| ICONS.iter().position(|icon| icon.id == id));
        self.icon.set_selected(index.map_or(0, |index| index as u32 + 1));
        let color = ServerColor::of(&server).map(|color| color.id);
        let index = color.and_then(|id| COLORS.iter().position(|color| color.id == id));
        self.icon_color.set_selected(index.map_or(0, |index| index as u32 + 1));
        self.is_filling.set(false);
        self.kind_changed();
    }

    fn kind_changed(&self) {
        let kind = self.kind();
        self.encryption.set_visible(self.options().len() > 1);
        self.region.set_visible(kind.is_s3());
        self.ssh_key.set_visible(kind == Kind::Sftp);
        self.through.widget.set_visible(kind.can_jump());
        self.host.set_title(localize(match kind {
            Kind::Sftp => text_later!("Server or SSH Alias"),
            Kind::S3 | Kind::S3Unencrypted => text_later!("Endpoint"),
            _ => text_later!("Server"),
        }));
        self.port.set_title(&text!("Port ({default_port})", default_port = kind.default_port()));
        self.user.set_title(localize(match kind {
            Kind::Sftp => text_later!("User (SSH or local username)"),
            Kind::S3 | Kind::S3Unencrypted => text_later!("Access Key"),
            Kind::Smb => text_later!("User (required)"),
            Kind::SmbUnencrypted => text_later!("User (guest)"),
            Kind::Nfs => text_later!("User ID (your own)"),
            _ => text_later!("User (anonymous)"),
        }));
        self.folder.set_title(localize(match kind {
            Kind::S3 | Kind::S3Unencrypted => text_later!("Bucket (all)"),
            Kind::Smb | Kind::SmbUnencrypted => text_later!("Share (all)"),
            Kind::Nfs => text_later!("Shared Folder (all)"),
            _ if kind.is_webdav() => text_later!("Folder (from URL)"),
            _ => text_later!("Folder (home)"),
        }));
        self.note.set_label(localize(match kind {
            Kind::Sftp => {
                text_later!("Starport will use your default SSH key when connecting")
            }
            Kind::FtpTls => {
                text_later!("Recommended for most FTP servers. The server must support TLS.")
            }
            Kind::FtpImplicitTls => {
                text_later!("Only for older servers that require it, usually on port 990.")
            }
            Kind::FtpUnencrypted | Kind::WebdavUnencrypted => {
                text_later!("Others on this network can read your password and files.")
            }
            Kind::S3 => {
                text_later!("Leave the endpoint blank for Amazon S3. Starport will ask for the secret key when you connect.")
            }
            Kind::Webdav => {
                text_later!("Paste a WebDAV URL or enter a Nextcloud or ownCloud hostname.")
            }
            Kind::S3Unencrypted => {
                text_later!("Others on this network can read your files. Your secret key stays private.")
            }
            Kind::Smb => {
                text_later!("The server must support SMB 3 encryption.")
            }
            Kind::SmbUnencrypted => {
                text_later!("Others on this network can read your files. Guest access requires this option.")
            }
            Kind::Nfs => {
                text_later!("NFS does not support encryption in Starport. It should be used on \
                 trusted local networks or remote ones through a VPN.")
            }
        }));
        self.note
            .set_css_classes(&["caption", if kind.is_risky() { "error" } else { "dim-label" }]);
        self.validate();
    }

    /// Parses a whole address entered in the server field, if it is one we take apart.
    fn parsed_address(&self) -> Option<SavedServer> {
        let mut server = self.read().pasted(&self.host.text())?;
        // It may be of another kind than what the form is about so far.
        server.through = self.jumps(server.kind);
        Some(server)
    }

    /// Takes a whole address apart into the fields of the form.
    fn take_address(&self) {
        if self.is_filling.get() {
            return;
        }
        if let Some(pasted) = self.parsed_address() {
            self.server.replace(pasted);
            self.fill();
        }
    }

    fn validate(&self) {
        let parsed = self.parsed_address();
        // An address says all about the port itself.
        let is_address = parsed.is_some();
        let server = parsed.unwrap_or_else(|| self.read());
        let route = self.app.route(&server).ok().filter(|_| !server.through.is_empty());
        self.through.show_route(route.filter(|_| !server.host.is_empty()).as_deref());
        let port = self.port.text();
        let port = port.trim();
        let is_port =
            is_address || port.is_empty() || port.parse::<u16>().is_ok_and(|port| port > 0);
        match is_port {
            true => self.port.remove_css_class("error"),
            false => self.port.add_css_class("error"),
        }
        // Without a user, we would be a guest, and those cannot use encryption.
        let has_user = server.kind != Kind::Smb || !server.user.is_empty();
        self.done.set_sensitive(
            is_port && has_user && self.has_way(server.kind) && server.is_complete(),
        );
    }

    /// Whether it is clear how to get to a server of this kind.
    fn has_way(&self, kind: Kind) -> bool {
        !kind.can_jump() || self.through.read().is_ok()
    }

    /// The servers on the way to one of this kind.
    fn jumps(&self, kind: Kind) -> Vec<Jump> {
        match kind.can_jump() {
            true => self.through.read().unwrap_or_default(),
            false => vec![],
        }
    }

    fn read(&self) -> SavedServer {
        let text = |row: &adw::EntryRow| row.text().trim().to_owned();
        let kind = self.kind();
        let mut host = text(&self.host);
        if kind.is_s3() && host.is_empty() {
            host = SavedServer::AMAZON.into();
        }
        SavedServer {
            id: self.server.borrow().id,
            name: text(&self.name),
            kind,
            host,
            port: text(&self.port).parse().ok(),
            user: text(&self.user),
            folder: text(&self.folder),
            region: Some(text(&self.region)).filter(|region| kind.is_s3() && !region.is_empty()),
            ssh_key: Some(text(&self.ssh_key)).filter(|key| kind == Kind::Sftp && !key.is_empty()),
            through: self.jumps(kind),
            icon: self.server.borrow().icon.clone(),
            icon_color: self.server.borrow().icon_color.clone(),
            requires_presence: self.presence.is_active() && self.keep.is_active(),
        }
    }
}

#[cfg(test)]
pub(crate) fn test_icon(app: &App) {
    let server = SavedServer { host: "example.com".into(), ..Default::default() };
    let form = Form::new(app, Some(server.clone()), |_, _, _| {});
    assert_eq!((form.icon.selected(), form.read().icon), (0, None));
    form.icon.set_selected(5);
    assert_eq!((form.icon_color.selected(), form.read().icon_color), (0, None));
    form.icon_color.set_selected(5);
    assert_eq!(form.read().icon.as_deref(), Some("database"));
    form.presence.set_active(true);
    // A pasted address says nothing about it.
    let delegate = form.host.delegate().expect("EntryRow has a Text delegate");
    form.host.set_text("");
    delegate.insert_text("sftp://me@example.org", &mut 0);
    assert_eq!(form.host.text(), "example.org");
    assert_eq!(form.read().icon.as_deref(), Some("database"));
    assert_eq!(form.read().icon_color.as_deref(), Some("teal"));
    assert!(form.read().requires_presence);
    form.keep.set_active(false);
    assert!(!form.read().requires_presence, "only saved servers can have that");
    form.icon.set_selected(0);
    form.icon_color.set_selected(0);
    assert_eq!((form.read().icon, form.read().icon_color), (None, None));

    let newer = SavedServer {
        icon: Some("spaceship".into()),
        icon_color: Some("ultraviolet".into()),
        ..server
    };
    let form = Form::new(app, Some(newer), |_, _, _| {});
    assert_eq!(form.icon.selected(), 0);
    assert_eq!(form.read().icon.as_deref(), Some("spaceship"));
    assert_eq!(form.icon_color.selected(), 0);
    assert_eq!(form.read().icon_color.as_deref(), Some("ultraviolet"));
    // Choosing something and then the usual one again gets rid of it.
    for index in [1, 0] {
        form.icon.set_selected(index);
        form.icon_color.set_selected(index);
    }
    assert_eq!((form.read().icon, form.read().icon_color), (None, None));
}

#[cfg(test)]
pub(crate) fn test_address_input(app: &App) {
    fn type_text(row: &adw::EntryRow, text: &str) {
        let delegate = row.delegate().expect("EntryRow has a Text delegate");
        for ch in text.chars() {
            let mut buf = [0u8; 4];
            let s = ch.encode_utf8(&mut buf);
            let mut pos = delegate.text().chars().count() as i32;
            delegate.insert_text(s, &mut pos);
        }
    }

    // Typing sftp://me@example.com character by character must not rewrite the field early.
    let submitted: Rc<RefCell<Option<SavedServer>>> = Rc::default();
    let out = submitted.clone();
    let form = Form::new(app, None, move |server, _, _| {
        out.replace(Some(server));
    });
    type_text(&form.host, "sftp://me@example.com");
    assert_eq!(form.host.text(), "sftp://me@example.com");
    assert_eq!(form.user.text(), "");
    assert!(form.done.is_sensitive());
    form.done.emit_clicked();
    let server = submitted.borrow().clone().expect("submitted");
    assert_eq!(server.kind, Kind::Sftp);
    assert_eq!(server.host, "example.com");
    assert_eq!(server.user, "me");

    // Typing s3://mybucket/sub must not split on the first letter after s3://.
    let submitted: Rc<RefCell<Option<SavedServer>>> = Rc::default();
    let out = submitted.clone();
    let form = Form::new(app, None, move |server, _, _| {
        out.replace(Some(server));
    });
    type_text(&form.host, "s3://mybucket/sub");
    assert_eq!(form.host.text(), "s3://mybucket/sub");
    assert_eq!(form.folder.text(), "");
    assert!(form.done.is_sensitive());
    form.done.emit_clicked();
    let server = submitted.borrow().clone().expect("submitted");
    assert_eq!(server.kind, Kind::S3);
    assert_eq!(server.host, SavedServer::AMAZON);
    assert_eq!(server.folder, "mybucket/sub");

    // SMB with encryption needs a user, and typing one has to enable Connect.
    let form = Form::new(app, None, |_, _, _| {});
    form.protocol.set_selected(3);
    type_text(&form.host, "nas");
    assert!(!form.done.is_sensitive());
    type_text(&form.user, "alice");
    assert!(form.done.is_sensitive());

    // Pasting a full address in one go into the delegate splits immediately into the fields.
    let form = Form::new(app, None, |_, _, _| {});
    let delegate = form.host.delegate().expect("EntryRow has a Text delegate");
    let mut pos = 0;
    delegate.insert_text("sftp://me@example.com:2222/var/www", &mut pos);
    assert_eq!(form.kind(), Kind::Sftp);
    assert_eq!(form.host.text(), "example.com");
    assert_eq!(form.port.text(), "2222");
    assert_eq!(form.user.text(), "me");
    assert_eq!(form.folder.text(), "/var/www");

    // A chosen key stays when an address is pasted, and does not go to servers that have no use for it.
    let form = Form::new(app, None, |_, _, _| {});
    form.ssh_key.set_text(" ~/.ssh/work ");
    let delegate = form.host.delegate().expect("EntryRow has a Text delegate");
    delegate.insert_text("sftp://me@example.com", &mut 0);
    assert_eq!(form.read().ssh_key.as_deref(), Some("~/.ssh/work"));
    form.protocol.set_selected(1);
    assert!(!form.ssh_key.is_visible());
    assert_eq!(form.read().ssh_key, None);

    // Without knowing how to get there, it must not look like a direct connection.
    let form = Form::new(app, None, |_, _, _| {});
    type_text(&form.host, "db.internal");
    assert!(form.done.is_sensitive());
    form.through.choose_other();
    assert!(!form.done.is_sensitive());
    form.through.enter("me@bastion, gate");
    assert!(form.done.is_sensitive());
    assert_eq!(form.through.route().as_deref(), Some("bastion → gate → db.internal"));
    assert_eq!(form.read().through.len(), 2);
    form.protocol.set_selected(5);
    assert!(form.read().through.is_empty(), "NFS cannot");

    // What counts is the kind of server in the address, not what was chosen before it.
    form.host.set_text("");
    type_text(&form.host, "sftp://me@db.internal");
    assert_eq!(form.kind(), Kind::Nfs);
    assert_eq!(form.through.route().as_deref(), Some("bastion → gate → db.internal"));
    form.through.enter("");
    assert!(!form.done.is_sensitive());
    let form = Form::new(app, None, |_, _, _| {});
    form.through.choose_other();
    type_text(&form.host, "nfs://nas/export");
    assert_eq!(form.kind(), Kind::Sftp);
    assert!(form.done.is_sensitive());

    // Moving focus out of the host field splits a hand-typed address.
    let form = Form::new(app, None, |_, _, _| {});
    let window = adw::Window::new();
    window.present();
    form.dialog.present(Some(&window));
    form.host.grab_focus();
    let main = glib::MainContext::default();
    while main.pending() {
        main.iteration(false);
    }
    type_text(&form.host, "sftp://alice@example.org:2200/srv");
    assert_eq!(form.host.text(), "sftp://alice@example.org:2200/srv");
    form.name.grab_focus();
    while main.pending() {
        main.iteration(false);
    }
    assert_eq!(form.host.text(), "example.org");
    assert_eq!(form.port.text(), "2200");
    assert_eq!(form.user.text(), "alice");
    assert_eq!(form.folder.text(), "/srv");
    form.dialog.close();
    window.close();
    while main.pending() {
        main.iteration(false);
    }
}
