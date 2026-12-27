//! Takes over servers from other apps, such as Cyberduck or FileZilla.

use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
};

use adw::prelude::*;
use gtk::{gio, glib};
use starport_app::{App, Bookmark, Bookmarks, Running};
use starport_text::text;

use crate::{questions, window::Window};

struct Form {
    app: App,
    dialog: adw::Dialog,
    list: adw::PreferencesGroup,
    rows: RefCell<Vec<(adw::ActionRow, gtk::CheckButton, Bookmark)>>,
    all: gtk::CheckButton,
    /// What there is to say about those that are not in the list.
    note: gtk::Label,
    spinner: gtk::Spinner,
    choose: gtk::Button,
    done: gtk::Button,
    /// While the boxes are changed by us.
    is_filling: Cell<bool>,
}

pub fn present(window: &Rc<Window>) {
    let form = Form::new(&window.ui().app);
    // It is needed for as long as the dialog is open.
    let open = Cell::new(Some(form.clone()));
    form.dialog.connect_closed(move |_| drop(open.take()));
    form.done.connect_clicked(glib::clone!(
        #[weak]
        form,
        #[weak]
        window,
        move |_| match form.app.import_bookmarks(form.chosen()) {
            Ok(()) => {
                form.dialog.close();
            }
            Err(error) => questions::complain(
                &window,
                &text!("Couldn't Import the Bookmarks"),
                &error.to_string()
            ),
        }
    ));
    form.choose.connect_clicked(glib::clone!(
        #[weak]
        form,
        #[weak]
        window,
        move |_| form.choose_files(&window)
    ));
    form.dialog.present(Some(window.widget()));
    form.load(form.app.find_bookmarks());
}

impl Form {
    fn new(app: &App) -> Rc<Self> {
        let done = gtk::Button::builder()
            .label(text!("_Import"))
            .use_underline(true)
            .css_classes(["suggested-action"])
            .build();
        let form = Rc::new(Self {
            app: app.clone(),
            dialog: adw::Dialog::builder()
                .title(text!("Import Bookmarks"))
                .content_width(500)
                .default_widget(&done)
                .build(),
            list: adw::PreferencesGroup::builder()
                .description(text!(
                    "Starport can add servers from Cyberduck, Mountain Duck, FileZilla, Transmit, and WinSCP. \
                     It doesn't import passwords, so you'll enter them when you connect."
                ))
                .build(),
            rows: RefCell::default(),
            all: gtk::CheckButton::builder()
                .tooltip_text(text!("Select All"))
                .valign(gtk::Align::Center)
                .build(),
            note: gtk::Label::builder()
                .wrap(true)
                .wrap_mode(gtk::pango::WrapMode::WordChar)
                .xalign(0.0)
                .css_classes(["dim-label"])
                .build(),
            spinner: gtk::Spinner::builder().spinning(true).height_request(32).build(),
            choose: gtk::Button::builder()
                .label(text!("Choose _Files…"))
                .use_underline(true)
                .halign(gtk::Align::Center)
                .css_classes(["pill"])
                .build(),
            done,
            is_filling: Cell::default(),
        });
        form.list.set_header_suffix(Some(&form.all));
        form.all.connect_toggled(glib::clone!(
            #[weak]
            form,
            move |all| {
                if !form.is_filling.get() {
                    form.check_all(all.is_active());
                }
            }
        ));

        let rest = gtk::Box::new(gtk::Orientation::Vertical, 18);
        rest.append(&form.spinner);
        rest.append(&form.note);
        rest.append(&form.choose);
        let group = adw::PreferencesGroup::new();
        group.add(&rest);
        let page = adw::PreferencesPage::new();
        page.add(&form.list);
        page.add(&group);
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
        form.changed();
        form
    }

    fn choose_files(self: &Rc<Self>, window: &Rc<Window>) {
        let dialog = gtk::FileDialog::builder()
            .title(text!("Choose Bookmarks"))
            .accept_label(text!("_Choose"))
            .modal(true)
            .build();
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = form)]
            self,
            #[weak]
            window,
            async move {
                let chosen = dialog.open_multiple_future(Some(window.widget())).await;
                let Ok(chosen) = chosen else { return };
                let files = chosen.iter::<gio::File>().flatten().filter_map(|file| file.path());
                let files: Vec<PathBuf> = files.collect();
                if !files.is_empty() {
                    form.load(form.app.read_bookmarks(files));
                }
            }
        ));
    }

    fn load(self: &Rc<Self>, loading: Running<Bookmarks>) {
        self.fill(vec![]);
        self.say("");
        self.spinner.set_visible(true);
        self.choose.set_sensitive(false);
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = form)]
            self,
            async move {
                match loading.await {
                    Ok(bookmarks) => form.show(bookmarks),
                    Err(error) => form.say(&error.message),
                }
                form.spinner.set_visible(false);
                form.choose.set_sensitive(true);
            }
        ));
    }

    fn show(self: &Rc<Self>, bookmarks: Bookmarks) {
        let mut note = bookmarks.note();
        if bookmarks.found.is_empty() {
            let empty = text!(
                "There are no new bookmarks. If yours are in another place or on another computer, choose the files."
            );
            note = if note.is_empty() { empty } else { format!("{empty}\n\n{note}") };
        }
        self.say(&note);
        self.fill(bookmarks.found);
    }

    fn say(&self, text: &str) {
        self.note.set_text(text);
        self.note.set_visible(!text.is_empty());
    }

    fn fill(self: &Rc<Self>, bookmarks: Vec<Bookmark>) {
        for (row, ..) in self.rows.take() {
            self.list.remove(&row);
        }
        for bookmark in bookmarks {
            let check = gtk::CheckButton::builder().active(true).valign(gtk::Align::Center).build();
            let row = adw::ActionRow::builder()
                .use_markup(false)
                .title(bookmark.title())
                .subtitle(bookmark.detail())
                .activatable_widget(&check)
                .build();
            row.add_prefix(&check);
            check.connect_toggled(glib::clone!(
                #[weak(rename_to = form)]
                self,
                move |_| form.changed()
            ));
            self.list.add(&row);
            self.rows.borrow_mut().push((row, check, bookmark));
        }
        self.changed();
    }

    fn check_all(&self, is_checked: bool) {
        self.is_filling.set(true);
        self.rows.borrow().iter().for_each(|(_, check, _)| check.set_active(is_checked));
        self.is_filling.set(false);
        self.changed();
    }

    fn chosen(&self) -> Vec<Bookmark> {
        let rows = self.rows.borrow();
        let chosen = rows.iter().filter(|(_, check, _)| check.is_active());
        chosen.map(|(.., bookmark)| bookmark.clone()).collect()
    }

    fn changed(&self) {
        if self.is_filling.replace(true) {
            return;
        }
        let (count, total) = (self.chosen().len(), self.rows.borrow().len());
        self.all.set_visible(total > 1);
        self.all.set_active(count > 0 && count == total);
        self.all.set_inconsistent(count > 0 && count < total);
        self.done.set_sensitive(count > 0);
        self.is_filling.set(false);
    }
}

#[cfg(test)]
pub(crate) fn test_import(app: &App, folder: &std::path::Path) {
    let file = folder.join("WinSCP.ini");
    let sites = "[Sessions\\one]\nHostName=one.example\n[Sessions\\two]\nHostName=two.example\n";
    std::fs::write(&file, sites).unwrap();
    let main = glib::MainContext::default();
    let bookmarks = main.block_on(app.read_bookmarks(vec![file.clone()])).unwrap();

    let form = Form::new(app);
    assert!(!form.done.is_sensitive());
    form.show(bookmarks);
    assert!(form.done.is_sensitive() && form.all.is_active());
    let first = form.rows.borrow()[0].1.clone();
    first.set_active(false);
    assert!(form.all.is_inconsistent() && !form.all.is_active());
    let chosen = form.chosen();
    assert_eq!(chosen.iter().map(Bookmark::title).collect::<Vec<_>>(), ["two"]);
    app.import_bookmarks(chosen).unwrap();
    let server = app.servers().into_iter().find(|server| server.name == "two").unwrap();
    assert_eq!(server.host, "two.example");
    form.all.set_active(true);
    assert!(first.is_active());

    form.show(main.block_on(app.read_bookmarks(vec![file])).unwrap());
    assert_eq!(form.rows.borrow().len(), 1);
    assert!(form.note.text().contains("already"));
    app.remove_server(server.id).unwrap();
}
