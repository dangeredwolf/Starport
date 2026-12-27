//! Asks which SSH servers to go through.

use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;
use starport_app::{Jump, JumpChoices};
use starport_core::Result;
use starport_text::text;

/// A choice, and somewhere to type if it takes that.
pub struct JumpRows {
    pub widget: adw::PreferencesGroup,
    choice: adw::ComboRow,
    other: adw::EntryRow,
    choices: JumpChoices,
}

impl JumpRows {
    /// `other` is what to call a server that is not in the list.
    pub fn new(title: &str, other: &str, choices: JumpChoices) -> Rc<Self> {
        let titles: Vec<_> = choices.choices.iter().map(|choice| choice.title.as_str()).collect();
        let rows = Rc::new(Self {
            widget: adw::PreferencesGroup::new(),
            choice: adw::ComboRow::builder()
                .title(title)
                .model(&gtk::StringList::new(&titles))
                .selected(choices.selected as u32)
                .use_markup(false)
                .build(),
            other: adw::EntryRow::builder()
                .title(text!("{name} (user@host:port)", name = other))
                .tooltip_text(text!(
                    "Separate several servers with commas. SSH aliases work as well."
                ))
                .activates_default(true)
                .text(&choices.typed)
                .build(),
            choices,
        });
        rows.widget.add(&rows.choice);
        rows.widget.add(&rows.other);
        rows.show_other();
        rows.choice.connect_selected_notify(glib::clone!(
            #[weak]
            rows,
            move |_| {
                rows.show_other();
                if rows.is_other() {
                    rows.other.grab_focus();
                }
            }
        ));
        rows
    }

    pub fn connect_changed(&self, run: impl Fn() + Clone + 'static) {
        let also = run.clone();
        self.choice.connect_selected_notify(move |_| run());
        self.other.connect_changed(move |_| also());
    }

    fn is_other(&self) -> bool {
        self.choice.selected() as usize + 1 == self.choices.choices.len()
    }

    fn show_other(&self) {
        self.other.set_visible(self.is_other());
    }

    /// Fails if something was typed that makes no sense, or nothing at all.
    pub fn read(&self) -> Result<Vec<Jump>> {
        self.choices.through(self.choice.selected() as usize, &self.other.text())
    }

    /// Where it all leads, if that is not obvious.
    pub fn show_route(&self, route: Option<&str>) {
        self.choice.set_subtitle(route.unwrap_or_default());
    }
}

#[cfg(test)]
impl JumpRows {
    pub fn choose_other(&self) {
        self.choice.set_selected(self.choices.choices.len() as u32 - 1);
    }

    pub fn enter(&self, text: &str) {
        self.other.set_text(text);
    }

    pub fn route(&self) -> Option<String> {
        self.choice.subtitle().map(Into::into)
    }
}
