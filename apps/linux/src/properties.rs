//! The dialog for what there is to know about files and folders.

use std::rc::Rc;

use adw::prelude::*;
use gtk::{glib, pango};
use starport_app::{
    FileItem, Measure, Measurement, ModeEdit, contents_text, name_or_count, run, size_note,
    size_text,
};
use starport_core::RemotePath;
use starport_text::text;

use crate::{
    kinds,
    permissions::{APPLY, Editor},
    questions,
    window::Window,
};

/// What is shown.
pub struct Properties {
    pub items: Vec<FileItem>,
    /// The folder that all of them are in, if it is the same.
    pub folder: Option<RemotePath>,
    /// `None` if there are none on this server, or why they are not known.
    pub permissions: Option<Result<ModeEdit, String>>,
}

struct Shown {
    items: Vec<FileItem>,
    dialog: adw::AlertDialog,
    editor: Option<Rc<Editor>>,
    /// The size and what it consists of, each with its label.
    size: [gtk::Label; 2],
    contents: [gtk::Label; 2],
    spinner: gtk::Spinner,
    note: gtk::Label,
}

impl Shown {
    fn new(properties: Properties, sum: &Measurement) -> Self {
        let Properties { items, folder, permissions } = properties;
        let what = name_or_count(&items, |item| item.name.clone());
        let dialog = adw::AlertDialog::new(Some(&text!("Properties of {what}")), None);
        let details = gtk::Grid::builder().column_spacing(18).row_spacing(6).build();
        let mut row = 0;
        let mut add = |name: &str, text: &str| {
            let label = gtk::Label::builder()
                .label(name)
                .halign(gtk::Align::Start)
                .valign(gtk::Align::Start)
                .css_classes(["dim-label"])
                .build();
            let value = gtk::Label::builder()
                .label(text)
                .xalign(0.0)
                .hexpand(true)
                .wrap(true)
                .wrap_mode(pango::WrapMode::WordChar)
                .css_classes(["numeric"])
                .build();
            value.update_relation(&[gtk::accessible::Relation::LabelledBy(&[label.upcast_ref()])]);
            details.attach(&label, 0, row, 1, 1);
            details.attach(&value, 1, row, 1, 1);
            row += 1;
            [label, value]
        };
        let single = match items.as_slice() {
            [item] => Some(item),
            _ => None,
        };
        if let Some(item) = single {
            add(&text!("Type"), &kinds::look(item).description);
        }
        if let Some(folder) = folder {
            add(&text!("Location"), &folder.to_string());
        }
        let size = add(&text!("Size"), "");
        let contents = add(&text!("Contains"), "");
        if let Some(modified) = single.and_then(|item| item.modified) {
            add(&text!("Modified"), &kinds::date(modified));
        }
        let spinner = gtk::Spinner::builder().valign(gtk::Align::Start).build();
        details.attach_next_to(&spinner, Some(&size[1]), gtk::PositionType::Right, 1, 1);
        let paragraph = |text: &str| {
            gtk::Label::builder().label(text).xalign(0.0).wrap(true).css_classes(["dim-label"])
        };
        let note = paragraph("").build();

        let content = gtk::Box::new(gtk::Orientation::Vertical, 18);
        content.append(&details);
        content.append(&note);
        let heading = || {
            let label = gtk::Label::builder().label(text!("Permissions")).xalign(0.0);
            label.css_classes(["heading"]).build()
        };
        let editor = match permissions {
            Some(Ok(edit)) => {
                let appearance = adw::ResponseAppearance::Suggested;
                questions::add_responses(&dialog, APPLY, &text!("_Apply"), appearance);
                let editor = Editor::new(&dialog, edit);
                content.append(&heading());
                content.append(&editor.content);
                Some(editor)
            }
            Some(Err(problem)) => {
                content.append(&heading());
                content.append(&paragraph(&problem).build());
                None
            }
            None => None,
        };
        if editor.is_none() {
            dialog.add_response("close", &text!("_Close"));
        }
        dialog.set_extra_child(Some(&content));
        let shown = Self { items, dialog, editor, size, contents, spinner, note };
        shown.show(sum);
        shown
    }

    fn show(&self, sum: &Measurement) {
        let texts = [size_text(&self.items, sum), contents_text(&self.items, sum)];
        for ([label, value], text) in [&self.size, &self.contents].into_iter().zip(texts) {
            label.set_visible(text.is_some());
            value.set_visible(text.is_some());
            value.set_label(&text.unwrap_or_default());
        }
        self.spinner.set_visible(sum.is_running);
        self.spinner.set_spinning(sum.is_running);
        let note = size_note(&self.items, sum);
        self.note.set_visible(note.is_some());
        self.note.set_label(&note.unwrap_or_default());
    }
}

/// Shows it until the user has seen enough, while `measure` goes on. Returns the permissions that everything
/// should have, or `None` if they should stay as they are.
pub async fn show(window: &Window, properties: Properties, measure: Measure) -> Option<ModeEdit> {
    let mut state = measure.state();
    let shown = Rc::new(Shown::new(properties, &state));
    let news = glib::spawn_future_local(glib::clone!(
        #[strong]
        shown,
        async move {
            while state.is_running {
                let Ok(newer) = run(measure.changed(state.revision)).await else { return };
                state = newer;
                shown.show(&state);
            }
        }
    ));
    let response = shown.dialog.clone().choose_future(Some(window.widget())).await;
    // This also ends adding things up.
    news.abort();
    shown.editor.as_ref().filter(|_| response == APPLY).map(|editor| editor.edit())
}

#[cfg(test)]
pub(crate) fn test_sizes_are_shown() {
    use starport_core::EntryKind;

    let item = |name: &str, kind| FileItem {
        raw_name: name.into(),
        name: name.into(),
        kind,
        size: None,
        modified: None,
        mode: None,
    };
    let folder = || vec![item("a", EntryKind::Directory)];
    let properties = Properties { items: folder(), folder: Some("/srv".into()), permissions: None };
    let mut sum = Measurement { is_running: true, ..Default::default() };
    let shown = Shown::new(properties, &sum);
    assert!(shown.editor.is_none() && shown.spinner.is_spinning());
    assert_eq!(shown.size[1].label(), "Calculating…");
    assert!(!shown.note.get_visible());
    sum = Measurement { bytes: 5000, files: 2, missed: 1, ..Default::default() };
    shown.show(&sum);
    assert_eq!(shown.size[1].label(), "5.0 kB (5,000 bytes)");
    assert_eq!(shown.contents[1].label(), "2 files, 0 folders");
    assert!(shown.note.get_visible() && !shown.spinner.get_visible());

    let edit = ModeEdit::of([0o644]);
    let items = vec![item("a", EntryKind::File)];
    let properties = Properties { items, folder: None, permissions: Some(Ok(edit)) };
    let shown = Shown::new(properties, &Measurement { files: 1, ..Default::default() });
    assert!(!shown.contents[1].get_visible());
    assert_eq!(shown.editor.as_ref().unwrap().edit(), edit);
    assert!(shown.dialog.is_response_enabled(APPLY));
}
