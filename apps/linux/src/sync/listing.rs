//! One directory, with only the visible rows backed by widgets.
use std::{path::Path, sync::Arc};

use adw::prelude::*;
use gtk::{gio, glib, pango};
use starport_app::{Connection, bytes, run};
use starport_core::{RemotePath, Result};
use starport_text::text;

use crate::window::line;

pub(super) struct Entry {
    name: String,
    size: Option<u64>,
    pub folder: bool,
    pub raw: Vec<u8>,
}

fn sorted(mut entries: Vec<Entry>) -> Vec<Entry> {
    entries
        .sort_by_cached_key(|entry| (!entry.folder, glib::FilenameCollationKey::from(&entry.name)));
    entries
}

pub(super) fn local(path: &Path) -> std::io::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for file in std::fs::read_dir(path)? {
        let file = file?;
        let info = file.metadata()?;
        entries.push(Entry {
            name: file.file_name().to_string_lossy().into_owned(),
            folder: info.is_dir(),
            raw: Vec::new(),
            size: info.is_file().then(|| info.len()),
        });
    }
    Ok(sorted(entries))
}

pub(super) async fn remote(
    connection: Arc<Connection>,
    folder: Option<RemotePath>,
) -> Result<(RemotePath, Vec<Entry>)> {
    run(async move {
        let folder = match folder {
            Some(path) => path,
            None => connection.start_folder().await?,
        };
        let files = connection.contents(folder.clone(), false).await?;
        let entries = files
            .iter()
            .map(|file| Entry {
                name: file.name.clone(),
                folder: file.is_folder(),
                raw: file.raw_name.clone(),
                size: file.size,
            })
            .collect();
        Ok((folder, sorted(entries)))
    })
    .await
}

pub(super) struct Listing {
    pub widget: gtk::Stack,
    pub list: gtk::ListView,
    pub entries: gio::ListStore,
    message: gtk::Label,
}

impl Listing {
    pub fn new(title: &str, destination: bool) -> Self {
        let entries = gio::ListStore::new::<glib::BoxedAnyObject>();
        let factory = gtk::SignalListItemFactory::new();
        factory.connect_bind(move |_, item| {
            let Some(item) = item.downcast_ref::<gtk::ListItem>() else { return };
            let Some(data) = item.item().and_downcast::<glib::BoxedAnyObject>() else { return };
            let entry = data.borrow::<Entry>();
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            row.set_margin_start(8);
            row.set_margin_end(8);
            row.set_height_request(30);
            let icon = if entry.folder { "folder-symbolic" } else { "text-x-generic-symbolic" };
            row.append(&gtk::Image::from_icon_name(icon));
            let name = line(&entry.name, &[]);
            name.set_ellipsize(pango::EllipsizeMode::Middle);
            name.set_hexpand(true);
            name.set_tooltip_text(Some(&entry.name));
            row.append(&name);
            let can_open = destination && entry.folder && !entry.raw.is_empty();
            if can_open {
                row.append(&gtk::Image::from_icon_name("go-next-symbolic"));
            } else if let Some(size) = entry.size.filter(|_| !entry.folder) {
                row.append(&line(&bytes(size), &["caption", "dim-label", "numeric"]));
            }
            item.set_activatable(can_open);
            item.set_child(Some(&row));
        });
        let list = gtk::ListView::builder()
            .model(&gtk::NoSelection::new(Some(entries.clone())))
            .factory(&factory)
            .single_click_activate(true)
            .build();
        list.update_property(&[gtk::accessible::Property::Label(title)]);
        let scroll = gtk::ScrolledWindow::builder()
            .child(&list)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .build();
        let message = gtk::Label::builder()
            .wrap(true)
            .wrap_mode(pango::WrapMode::WordChar)
            .justify(gtk::Justification::Center)
            .margin_start(12)
            .margin_end(12)
            .css_classes(["dim-label"])
            .build();
        let widget = gtk::Stack::builder()
            .height_request(190)
            .vexpand(true)
            .css_classes(["card"])
            .overflow(gtk::Overflow::Hidden)
            .build();
        widget.add_named(&message, Some("message"));
        widget.add_named(&scroll, Some("files"));
        Self { widget, list, entries, message }
    }

    pub fn message(&self, message: &str) {
        self.entries.remove_all();
        self.message.set_label(message);
        self.widget.set_visible_child_name("message");
    }

    pub fn show(&self, entries: Vec<Entry>) {
        if entries.is_empty() {
            self.message(&text!("Empty folder"));
        } else {
            let rows = entries.into_iter().map(glib::BoxedAnyObject::new).collect::<Vec<_>>();
            self.entries.splice(0, self.entries.n_items(), &rows);
            self.widget.set_visible_child_name("files");
            self.list.scroll_to(0, gtk::ListScrollFlags::NONE, None);
        }
    }
}
