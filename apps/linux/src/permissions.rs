//! The dialog for Unix permissions.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use adw::prelude::*;
use gtk::glib;
use starport_app::{ModeEdit, permission_classes, permission_rights, special_permissions};
use starport_text::text;

use crate::{questions, window::Window};

const APPLY: &str = "apply";

/// The same permissions twice: as boxes to check, and as a number.
struct Editor {
    dialog: adw::AlertDialog,
    edit: Cell<ModeEdit>,
    boxes: RefCell<Vec<(u32, gtk::CheckButton)>>,
    octal: gtk::Entry,
    /// What changes now was not changed by the user.
    is_showing: Cell<bool>,
}

impl Editor {
    fn new(title: &str, edit: ModeEdit) -> Rc<Self> {
        let octal = gtk::Entry::builder()
            .max_length(4)
            .width_chars(8)
            .max_width_chars(8)
            .input_purpose(gtk::InputPurpose::Digits)
            .placeholder_text(text!("Mixed"))
            .activates_default(true)
            .css_classes(["numeric"])
            .build();
        let editor = Rc::new(Self {
            dialog: adw::AlertDialog::new(Some(title), None),
            edit: Cell::new(edit),
            boxes: RefCell::default(),
            octal,
            is_showing: Cell::default(),
        });
        editor.arrange();
        editor.octal.connect_changed(glib::clone!(
            #[weak]
            editor,
            move |entry| {
                if !editor.is_showing.get() {
                    editor.typed(&entry.text());
                }
            }
        ));
        editor.show_boxes();
        editor.show_octal();
        editor
    }

    fn arrange(self: &Rc<Self>) {
        let label = |text: &str, align: gtk::Align| {
            gtk::Label::builder().label(text).halign(align).css_classes(["dim-label"]).build()
        };
        let grid = gtk::Grid::builder()
            .column_spacing(18)
            .row_spacing(6)
            .halign(gtk::Align::Center)
            .build();
        let rights = permission_rights();
        for (column, right) in (1..).zip(&rights) {
            grid.attach(&label(right, gtk::Align::Center), column, 0, 1, 1);
        }
        let mut permission = 0o400;
        for (row, class) in (1..).zip(permission_classes()) {
            grid.attach(&label(&class, gtk::Align::Start), 0, row, 1, 1);
            for (column, right) in (1..).zip(&rights) {
                let check = self.check(permission, None);
                check.set_halign(gtk::Align::Center);
                let name = text!("{class}: {right}");
                check.update_property(&[gtk::accessible::Property::Label(&name)]);
                grid.attach(&check, column, row, 1, 1);
                permission >>= 1;
            }
        }
        let special = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        special.set_halign(gtk::Align::Center);
        let mut permission = 0o4000;
        for name in special_permissions() {
            special.append(&self.check(permission, Some(&name)));
            permission >>= 1;
        }
        let number = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        number.set_halign(gtk::Align::Center);
        let caption = label(&text!("Octal"), gtk::Align::Start);
        caption.set_mnemonic_widget(Some(&self.octal));
        number.append(&caption);
        number.append(&self.octal);

        let content = gtk::Box::new(gtk::Orientation::Vertical, 18);
        content.append(&grid);
        content.append(&special);
        content.append(&number);
        self.dialog.set_extra_child(Some(&content));
        let appearance = adw::ResponseAppearance::Suggested;
        questions::add_responses(&self.dialog, APPLY, &text!("_Apply"), appearance);
    }

    fn check(self: &Rc<Self>, permission: u32, label: Option<&str>) -> gtk::CheckButton {
        let check = gtk::CheckButton::new();
        check.set_label(label);
        check.connect_toggled(glib::clone!(
            #[weak(rename_to = editor)]
            self,
            move |check| {
                if !editor.is_showing.get() {
                    // From now on it is the same for all files.
                    editor.edit.set(editor.edit.get().with(permission, check.is_active()));
                    editor.show_boxes();
                    editor.show_octal();
                }
            }
        ));
        self.boxes.borrow_mut().push((permission, check.clone()));
        check
    }

    fn typed(&self, text: &str) {
        let edit = self.edit.get();
        // Without a number, files may stay different, but only those that are.
        let is_same = text == edit.octal().unwrap_or_default();
        let edit = if is_same { Some(edit) } else { ModeEdit::parse(text) };
        self.dialog.set_response_enabled(APPLY, edit.is_some());
        if let Some(edit) = edit {
            self.edit.set(edit);
            self.show_boxes();
        }
    }

    fn show_boxes(&self) {
        let edit = self.edit.get();
        self.is_showing.set(true);
        for (permission, check) in &*self.boxes.borrow() {
            check.set_active(edit.on & permission != 0);
            check.set_inconsistent(edit.mixed & permission != 0);
        }
        self.is_showing.set(false);
    }

    fn show_octal(&self) {
        self.is_showing.set(true);
        self.octal.set_text(&self.edit.get().octal().unwrap_or_default());
        self.is_showing.set(false);
        self.dialog.set_response_enabled(APPLY, true);
    }
}

/// Lets the user change permissions. `None` if they would rather not.
pub async fn edit(window: &Window, title: &str, edit: ModeEdit) -> Option<ModeEdit> {
    let editor = Editor::new(title, edit);
    let response = editor.dialog.clone().choose_future(Some(window.widget())).await;
    (response == APPLY).then(|| editor.edit.get())
}

#[cfg(test)]
pub(crate) fn test_boxes_and_number_agree() {
    let editor = Editor::new("Permissions", ModeEdit::of([0o644, 0o755]));
    let find = |permission: u32| {
        let boxes = editor.boxes.borrow();
        boxes.iter().find(|(other, _)| *other == permission).unwrap().1.clone()
    };
    assert_eq!(editor.boxes.borrow().len(), 12);
    assert!(find(0o400).is_active() && !find(0o400).is_inconsistent());
    assert!(find(0o100).is_inconsistent());
    assert_eq!(editor.octal.text(), "");
    assert!(editor.dialog.is_response_enabled(APPLY), "they may stay different");
    editor.octal.set_text("6");
    assert!(!editor.dialog.is_response_enabled(APPLY));
    editor.octal.set_text("");
    assert!(editor.dialog.is_response_enabled(APPLY));
    assert!(find(0o100).is_inconsistent());

    // One click decides.
    for permission in [0o100, 0o010, 0o001] {
        find(permission).emit_activate();
        assert!(!find(permission).is_inconsistent());
    }
    assert_eq!(editor.octal.text(), "755");

    editor.octal.set_text("");
    assert!(!editor.dialog.is_response_enabled(APPLY), "they are the same now");
    editor.octal.set_text("27");
    assert!(!editor.dialog.is_response_enabled(APPLY));
    assert_eq!(editor.edit.get().on, 0o755);
    editor.octal.set_text("2750");
    assert!(editor.dialog.is_response_enabled(APPLY));
    assert!(find(0o2000).is_active() && !find(0o001).is_active());
    assert_eq!(editor.edit.get(), ModeEdit { on: 0o2750, mixed: 0 });
}
