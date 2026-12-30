//! Dialogs that ask something.

use std::{pin::pin, rc::Rc};

use adw::prelude::*;
use futures_util::future::{Either, select};
use gtk::glib;
use starport_app::{Picked, Question, SecretAnswer, SecretQuestion, Style};
use starport_core::{Secret, vault};
use starport_text::text;
use tokio::sync::oneshot;

use crate::window::Window;

const CANCEL: &str = "cancel";

/// Shows a dialog until it is answered, or until nobody wants to know any more.
async fn ask<T>(
    dialog: &adw::AlertDialog,
    window: &Window,
    reply: &mut oneshot::Sender<T>,
) -> Option<glib::GString> {
    let answer = pin!(dialog.clone().choose_future(Some(window.widget())));
    match select(answer, pin!(reply.closed())).await {
        Either::Left((response, _)) => Some(response),
        Either::Right(_) => {
            dialog.force_close();
            None
        }
    }
}

/// Adds “Cancel”, and what to do instead. Enter does that if it is suggested.
pub fn add_responses(
    dialog: &adw::AlertDialog,
    id: &str,
    label: &str,
    appearance: adw::ResponseAppearance,
) {
    dialog.add_responses(&[(CANCEL, &text!("_Cancel")), (id, label)]);
    dialog.set_response_appearance(id, appearance);
    if appearance == adw::ResponseAppearance::Suggested {
        dialog.set_default_response(Some(id));
    }
    dialog.set_close_response(CANCEL);
}

fn boxed_list() -> gtk::ListBox {
    gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build()
}

pub async fn secret(
    window: Rc<Window>,
    question: SecretQuestion,
    mut reply: oneshot::Sender<Option<SecretAnswer>>,
) {
    let dialog = adw::AlertDialog::new(Some(&question.title), Some(&question.detail));
    let list = boxed_list();
    let field: gtk::Editable = if question.is_visible {
        let row = adw::EntryRow::builder()
            .use_markup(false)
            .title(&question.label)
            .activates_default(true)
            .build();
        list.append(&row);
        row.upcast()
    } else {
        let row = adw::PasswordEntryRow::builder().use_markup(false).title(&question.label).build();
        row.set_activates_default(true);
        list.append(&row);
        row.upcast()
    };
    let remember = adw::SwitchRow::builder().title(text!("Remember")).active(true).build();
    if question.can_remember {
        list.append(&remember);
    }
    dialog.set_extra_child(Some(&list));
    add_responses(&dialog, "connect", &question.action, adw::ResponseAppearance::Suggested);
    dialog.set_focus(Some(&field));

    let Some(response) = ask(&dialog, &window, &mut reply).await else { return };
    let answer = (response == "connect").then(|| SecretAnswer {
        secret: Secret::new(field.text().into()),
        remember: question.can_remember && remember.is_active(),
    });
    let _ = reply.send(answer);
}

pub async fn choose(
    window: Rc<Window>,
    question: Question,
    mut reply: oneshot::Sender<Option<Picked>>,
) {
    let dialog = adw::AlertDialog::new(Some(&question.title), Some(&question.detail));
    let extra = gtk::Box::new(gtk::Orientation::Vertical, 12);
    if let Some((label, fingerprint)) = &question.fingerprint {
        let name = gtk::Label::builder().label(label).css_classes(["caption", "dim-label"]).build();
        let value = gtk::Label::builder()
            .label(fingerprint)
            .css_classes(["fingerprint", "caption"])
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::Char)
            .justify(gtk::Justification::Center)
            .selectable(true)
            // Otherwise it gets the focus, and all of it is selected.
            .can_focus(false)
            .build();
        // Hyphens at the end of a line would look like part of it.
        let exact = gtk::pango::AttrList::new();
        exact.insert(gtk::pango::AttrInt::new_insert_hyphens(false));
        value.set_attributes(Some(&exact));
        extra.append(&name);
        extra.append(&value);
    }
    let option = question.option.as_ref().map(|option| {
        let check = gtk::CheckButton::builder().label(option).halign(gtk::Align::Center).build();
        extra.append(&check);
        check
    });
    if extra.first_child().is_some() {
        dialog.set_extra_child(Some(&extra));
    }
    // Dialogs start with what changes nothing.
    for (index, choice) in question.choices.iter().enumerate().rev() {
        let id = index.to_string();
        dialog.add_response(&id, &choice.label);
        let appearance = match choice.style {
            Style::Plain => adw::ResponseAppearance::Default,
            Style::Suggested => adw::ResponseAppearance::Suggested,
            Style::Destructive => adw::ResponseAppearance::Destructive,
        };
        dialog.set_response_appearance(&id, appearance);
        if choice.style == Style::Suggested {
            dialog.set_default_response(Some(&id));
        }
    }
    dialog.set_close_response(CANCEL);

    let Some(response) = ask(&dialog, &window, &mut reply).await else { return };
    let picked = response
        .parse()
        .ok()
        .map(|index| Picked { index, option: option.is_some_and(|option| option.is_active()) });
    let _ = reply.send(picked);
}

/// Asks whether to do something that cannot be undone.
pub async fn confirm(window: &Window, title: &str, detail: &str, action: &str) -> bool {
    let dialog = adw::AlertDialog::new(Some(title), Some(detail));
    add_responses(&dialog, "go", action, adw::ResponseAppearance::Destructive);
    dialog.choose_future(Some(window.widget())).await == "go"
}

pub async fn text(
    window: &Window,
    title: &str,
    label: &str,
    text: &str,
    action: &str,
) -> Option<String> {
    let dialog = adw::AlertDialog::new(Some(title), None);
    let row = adw::EntryRow::builder().title(label).text(text).activates_default(true).build();
    let list = boxed_list();
    list.append(&row);
    dialog.set_extra_child(Some(&list));
    add_responses(&dialog, "go", action, adw::ResponseAppearance::Suggested);
    dialog.set_focus(Some(&row));
    let response = dialog.choose_future(Some(window.widget())).await;
    let text = row.text().trim().to_owned();
    (response == "go" && !text.is_empty()).then_some(text)
}

pub async fn symlink(window: &Window) -> Option<(String, String)> {
    let dialog = adw::AlertDialog::new(
        Some(&text!("New Symbolic Link")),
        Some(&text!("Relative paths start in this folder.")),
    );
    let name = adw::EntryRow::builder().title(text!("Name")).build();
    let target =
        adw::EntryRow::builder().title(text!("Target Path")).activates_default(true).build();
    let list = boxed_list();
    list.append(&name);
    list.append(&target);
    dialog.set_extra_child(Some(&list));
    add_responses(&dialog, "go", &text!("C_reate"), adw::ResponseAppearance::Suggested);
    dialog.set_focus(Some(&name));
    dialog.set_response_enabled("go", false);
    for row in [&name, &target] {
        row.connect_changed(glib::clone!(
            #[weak]
            dialog,
            #[weak]
            name,
            #[weak]
            target,
            move |_| {
                let text = name.text();
                let valid = !matches!(text.as_str(), "" | "." | "..") && !text.contains('/');
                dialog.set_response_enabled("go", valid && !target.text().is_empty());
            }
        ));
    }
    let response = dialog.choose_future(Some(window.widget())).await;
    (response == "go").then(|| (name.text().into(), target.text().into()))
}

/// The name of a vault that is to be created, its password, and whether to remember that.
pub async fn vault(window: &Window) -> Option<(String, Secret, bool)> {
    let dialog = adw::AlertDialog::new(
        Some(&text!("New Vault")),
        Some(&text!(
            "Everything in it is encrypted on this computer, including names. Cryptomator can open it as \
             well. Without the password, nobody can recover the files."
        )),
    );
    let name = adw::EntryRow::builder().title(text!("Name")).build();
    let password = adw::PasswordEntryRow::builder().title(text!("Password")).build();
    let again = adw::PasswordEntryRow::builder()
        .title(text!("Repeat Password"))
        .activates_default(true)
        .build();
    let remember = adw::SwitchRow::builder().title(text!("Remember")).build();
    let list = boxed_list();
    list.append(&name);
    list.append(&password);
    list.append(&again);
    list.append(&remember);
    let hint = gtk::Label::builder().css_classes(["caption", "dim-label"]).wrap(true).build();
    let content = gtk::Box::new(gtk::Orientation::Vertical, 6);
    content.append(&list);
    content.append(&hint);
    dialog.set_extra_child(Some(&content));
    add_responses(&dialog, "go", &text!("C_reate"), adw::ResponseAppearance::Suggested);
    dialog.set_focus(Some(&name));
    let check = glib::clone!(
        #[weak]
        dialog,
        #[weak]
        name,
        #[weak]
        password,
        #[weak]
        again,
        #[weak]
        hint,
        move || {
            let (text, secret) = (name.text(), password.text());
            let is_name = !matches!(text.as_str(), "" | "." | "..") && !text.contains('/');
            let is_long = secret.chars().count() >= vault::SHORTEST_PASSWORD;
            let is_same = secret == again.text();
            hint.set_text(&match (is_long, is_same || again.text().is_empty()) {
                (false, _) => {
                    text!(
                        "The password needs at least {count} characters.",
                        count = vault::SHORTEST_PASSWORD
                    )
                }
                (true, false) => text!("The passwords are not the same."),
                (true, true) => String::new(),
            });
            dialog.set_response_enabled("go", is_name && is_long && is_same);
        }
    );
    check();
    name.connect_changed({
        let check = check.clone();
        move |_| check()
    });
    password.connect_changed({
        let check = check.clone();
        move |_| check()
    });
    again.connect_changed(move |_| check());
    let response = dialog.choose_future(Some(window.widget())).await;
    let secret = Secret::new(password.text().into());
    (response == "go").then(|| (name.text().into(), secret, remember.is_active()))
}

pub fn complain(window: &Window, title: &str, detail: &str) {
    let dialog = adw::AlertDialog::new(Some(title), Some(detail));
    dialog.add_response("close", &text!("_Close"));
    dialog.present(Some(window.widget()));
}

pub async fn sudo(
    window: &Window,
    connection: std::sync::Arc<starport_app::Connection>,
    task: Option<&str>,
) -> starport_core::Result<Option<std::sync::Arc<starport_app::Connection>>> {
    use starport_app::run;

    let ordinary = connection.clone();
    let prompt = run(async move { ordinary.prepare_sudo().await }).await?;
    let scope = text!("You can temporarily enable sudo operations in this tab.");
    let account = prompt.account();
    let detail = match prompt.is_passwordless {
        true => text!("{account} has passwordless sudo enabled."),
        false => text!("Enter the password of {account}."),
    };
    let reason = task.map(|task| text!("{task} requires elevated permissions."));
    let detail = reason.into_iter().chain([scope, detail]).collect::<Vec<_>>().join(" ");
    let dialog = adw::AlertDialog::new(Some(&text!("Enter Sudo Mode?")), Some(&detail));
    let list = boxed_list();
    // Sudo asks for the password of whoever is logged in. That cannot be somebody else.
    let user =
        adw::EntryRow::builder().title(text!("User")).text(prompt.user()).editable(false).build();
    let field = adw::PasswordEntryRow::builder().title(text!("Sudo password")).build();
    if let Some(password) = &prompt.password {
        field.set_text(password);
    }
    let remember = adw::SwitchRow::builder().title(text!("Remember sudo password")).build();
    list.append(&user);
    if !prompt.is_passwordless {
        list.append(&field);
        list.append(&remember);
    }
    dialog.set_extra_child(Some(&list));
    let appearance = adw::ResponseAppearance::Default;
    add_responses(&dialog, "enter", &text!("_Enter Sudo Mode"), appearance);
    if !prompt.is_passwordless {
        dialog.set_focus(Some(&field));
    }
    if dialog.choose_future(Some(window.widget())).await != "enter" {
        return Ok(None);
    }
    let (password, remember) = (Secret::new(field.text().into()), remember.is_active());
    run(async move { connection.elevated(prompt, password, remember).await }).await.map(Some)
}
