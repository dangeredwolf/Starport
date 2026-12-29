//! The dialog that calculates hashes of files, and shows them.

use std::{sync::Arc, time::Duration};

use adw::prelude::*;
use gtk::{glib, pango};
use starport_app::{HashProgress, Hashes, Hashing, run};
use starport_core::{Error, ErrorKind};
use starport_text::{localize, text, text_later};

use crate::{questions, window::Window};

const COPY: &str = "copy";
const CLOSE: &str = "close";

struct Dialog {
    dialog: adw::AlertDialog,
    pages: gtk::Stack,
    status: gtk::Label,
    bar: gtk::ProgressBar,
    result: gtk::Label,
    origin: gtk::Label,
}

impl Dialog {
    fn new(title: &str) -> Self {
        let dialog = adw::AlertDialog::new(Some(title), None);
        dialog.add_responses(&[(CLOSE, &text!("_Cancel")), (COPY, &text!("_Copy"))]);
        dialog.set_response_appearance(COPY, adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some(COPY));
        dialog.set_close_response(CLOSE);
        dialog.set_response_enabled(COPY, false);

        let status = gtk::Label::builder().wrap(true).build();
        let bar = gtk::ProgressBar::new();
        let progress = gtk::Box::new(gtk::Orientation::Vertical, 12);
        progress.append(&status);
        progress.append(&bar);

        let result = gtk::Label::builder()
            .selectable(true)
            .wrap(true)
            .wrap_mode(pango::WrapMode::Char)
            .xalign(0.0)
            .css_classes(["monospace"])
            .build();
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .max_content_height(300)
            .child(&result)
            .build();
        let origin = gtk::Label::builder().wrap(true).css_classes(["dim-label", "caption"]).build();
        let done = gtk::Box::new(gtk::Orientation::Vertical, 12);
        done.append(&scroller);
        done.append(&origin);

        let pages = gtk::Stack::builder().vhomogeneous(false).build();
        pages.add_named(&progress, Some("progress"));
        pages.add_named(&done, Some("done"));
        dialog.set_extra_child(Some(&pages));
        let shown = Self { dialog, pages, status, bar, result, origin };
        shown.show_progress(HashProgress { permille: None, is_downloading: false });
        shown
    }

    fn show_progress(&self, progress: HashProgress) {
        self.status.set_label(localize(match progress.is_downloading {
            true => text_later!("Downloading to calculate the hash…"),
            false => text_later!("Calculating…"),
        }));
        match progress.permille {
            Some(permille) => self.bar.set_fraction(f64::from(permille) / 1000.0),
            None => self.bar.pulse(),
        }
    }

    fn show(&self, hashes: &Hashes) {
        self.result.set_label(hashes.text.trim_end());
        self.origin.set_label(localize(match hashes.by_server {
            true => text_later!("Calculated on the server"),
            false => text_later!("Calculated after downloading"),
        }));
        self.pages.set_visible_child_name("done");
        self.dialog.set_response_label(CLOSE, &text!("_Close"));
        self.dialog.set_response_enabled(COPY, true);
    }
}

/// Closing the dialog ends the calculation.
pub async fn show(window: &Window, title: &str, failure: &str, hashing: Arc<Hashing>) {
    let shown = Dialog::new(title);
    let calculation = {
        let hashing = hashing.clone();
        run(async move { hashing.calculate().await })
    };
    let watch = async {
        loop {
            glib::timeout_future(Duration::from_millis(150)).await;
            shown.show_progress(hashing.progress());
        }
    };
    let work = async {
        let result = tokio::select! {
            result = calculation => result,
            () = watch => unreachable!("never ends"),
        };
        match result {
            Ok(hashes) => {
                shown.show(&hashes);
                Ok(hashes)
            }
            Err(error) => Err(error),
        }
    };
    let mut answer = std::pin::pin!(shown.dialog.clone().choose_future(Some(window.widget())));
    let result: Result<Hashes, Error> = tokio::select! {
        biased;
        _ = &mut answer => return,
        result = work => result,
    };
    match result {
        Ok(hashes) => {
            if answer.await == COPY {
                window.widget().clipboard().set_text(&hashes.text);
            }
        }
        Err(error) => {
            shown.dialog.force_close();
            if error.kind != ErrorKind::Cancelled {
                questions::complain(window, failure, &error.message);
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn test_dialog() {
    let shown = Dialog::new("SHA-256 of “a”");
    assert!(!shown.dialog.is_response_enabled(COPY), "there is nothing to copy yet");
    shown.show_progress(HashProgress { permille: Some(250), is_downloading: true });
    assert_eq!(shown.bar.fraction(), 0.25);
    assert_eq!(shown.status.label(), "Downloading to calculate the hash…");
    shown.show(&Hashes { text: "12  a\n34  b\n".into(), by_server: true });
    assert_eq!(shown.pages.visible_child_name().as_deref(), Some("done"));
    assert_eq!(shown.result.label(), "12  a\n34  b");
    assert_eq!(shown.origin.label(), "Calculated on the server");
    assert!(shown.dialog.is_response_enabled(COPY));
}
