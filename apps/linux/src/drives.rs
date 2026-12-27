//! Servers as drives in the file manager, as far as our windows have to do with them.

use std::{io, path::PathBuf, rc::Rc, sync::Arc};

use adw::prelude::*;
use gtk::{gio, glib};
use starport_app::{Connection, DriveNote, DriveNoteKind};
use starport_core::{ErrorKind, RemotePath};
use starport_text::text;

use crate::{apps, questions, transfers::Line, window::Window};

pub struct DriveRow {
    pub note: DriveNote,
    pub line: Line,
}

impl DriveRow {
    pub fn new(note: &DriveNote, window: &Rc<Window>) -> Self {
        let line = Line::new("drive-harddisk-symbolic");
        match note.kind {
            DriveNoteKind::Failure => {
                let retry = line.button("view-refresh-symbolic", &text!("Try Again"));
                retry.connect_clicked(glib::clone!(
                    #[strong]
                    note,
                    move |_| note.retry()
                ));
            }
            DriveNoteKind::Stuck => {
                let decide = line.button("dialog-question-symbolic", &text!("Resolve"));
                decide.connect_clicked(glib::clone!(
                    #[strong]
                    note,
                    #[weak]
                    window,
                    move |_| {
                        window.hide_transfers();
                        glib::spawn_future_local(resolve(window, note.clone()));
                    }
                ));
            }
            DriveNoteKind::Uploads | DriveNoteKind::KeptBoth | DriveNoteKind::LeftBehind => {}
        }
        line.show(&note.status);
        Self { note: note.clone(), line }
    }
}

/// Lets the user decide what is to become of a file that the server does not want.
pub async fn resolve(window: Rc<Window>, note: DriveNote) {
    let detail = text!(
        "{detail}\n\nYour version stays on this computer until it can be saved.",
        detail = note.status.detail
    );
    let dialog = adw::AlertDialog::new(Some(&note.status.title), Some(&detail));
    dialog.add_responses(&[
        ("later", &text!("Decide _Later")),
        ("discard", &text!("_Discard Mine")),
        ("save", &text!("_Save a Copy…")),
        ("retry", &text!("_Try Again")),
    ]);
    dialog.set_response_appearance("discard", adw::ResponseAppearance::Destructive);
    dialog.set_response_appearance("retry", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("retry"));
    dialog.set_close_response("later");
    let result = match dialog.choose_future(Some(window.widget())).await.as_str() {
        "retry" => {
            note.retry();
            return;
        }
        "save" => {
            let dialog = gtk::FileDialog::builder().initial_name(note.file_name()).build();
            let chosen = dialog.save_future(Some(window.widget())).await;
            let Some(target) = chosen.ok().and_then(|file| file.path()) else { return };
            note.save(target).await
        }
        "discard" => {
            let trash = |file: &std::path::Path| {
                gio::File::for_path(file).trash(gio::Cancellable::NONE).map_err(io::Error::other)
            };
            note.discard(trash).await
        }
        _ => return,
    };
    if let Err(error) = result
        && error.kind != ErrorKind::Cancelled
    {
        questions::complain(&window, &text!("That didn't work"), &error.message);
    }
}

/// Shows what is at `paths` in the file manager, or else `folder`, or else all of the server.
pub fn reveal(
    window: &Rc<Window>,
    paths: Vec<RemotePath>,
    folder: Option<RemotePath>,
    connection: &Arc<Connection>,
) {
    let is_folder = paths.is_empty();
    let finding = window.ui().app.reveal(paths, folder, connection);
    glib::spawn_future_local(glib::clone!(
        #[strong]
        window,
        async move {
            match finding.await {
                Ok(files) if is_folder => {
                    let Some(folder) = files.first() else { return };
                    launch(&window, &gio::File::for_path(folder));
                }
                Ok(files) => select(&window, &files),
                Err(error) if error.kind == ErrorKind::Cancelled => {}
                Err(error) => {
                    let title = &text!("Couldn't show the server in your file manager");
                    questions::complain(&window, title, &error.message);
                }
            }
        }
    ));
}

/// Opens what is at `paths` in an app, or else `folder`, or else all of the server. Without an app, each file
/// goes to the one that suits it.
pub fn open(
    window: &Rc<Window>,
    paths: Vec<RemotePath>,
    folder: Option<RemotePath>,
    connection: &Arc<Connection>,
    app: Option<gio::AppInfo>,
) {
    let finding = window.ui().app.reveal(paths, folder, connection);
    glib::spawn_future_local(glib::clone!(
        #[strong]
        window,
        async move {
            let files = match finding.await {
                Ok(files) => files,
                Err(error) if error.kind == ErrorKind::Cancelled => return,
                Err(error) => {
                    questions::complain(&window, &text!("Couldn't Open It"), &error.message);
                    return;
                }
            };
            let files: Vec<_> = files.iter().map(gio::File::for_path).collect();
            // Files for the same app should get there together.
            let mut parts: Vec<(gio::AppInfo, Vec<gio::File>)> = Vec::new();
            for file in files {
                let app = match &app {
                    Some(app) => Some(app.clone()),
                    None => match suitable(&window, &file).await {
                        Ok(app) => app,
                        Err(reason) => {
                            let title =
                                text!("Couldn't open “{name}”", name = apps::name_of(&file));
                            questions::complain(&window, &title, &reason);
                            continue;
                        }
                    },
                };
                let Some(app) = app else {
                    // The desktop lets the user choose one.
                    launch(&window, &file);
                    continue;
                };
                match parts.iter_mut().find(|(other, _)| other.equal(&app)) {
                    Some((_, files)) => files.push(file),
                    None => parts.push((app, vec![file])),
                }
            }
            for (app, files) in parts {
                start(&window, &app, &files);
            }
        }
    ));
}

fn start(window: &Window, app: &gio::AppInfo, files: &[gio::File]) {
    let context = WidgetExt::display(window.widget()).app_launch_context();
    if let Err(error) = app.launch(files, Some(&context)) {
        let title = text!("Couldn't start “{display_name}”", display_name = app.display_name());
        questions::complain(window, &title, error.message());
    }
}

/// Opens something as the desktop would, which may let the user choose an app.
fn launch(window: &Rc<Window>, file: &gio::File) {
    let launcher = gtk::FileLauncher::new(Some(file));
    launcher.launch(Some(window.widget()), gio::Cancellable::NONE, launched(window));
}

/// Says so if the desktop couldn't open something, but not if the user did not want to choose an app.
fn launched(window: &Rc<Window>) -> impl FnOnce(Result<(), glib::Error>) + use<> {
    let window = window.clone();
    move |result| {
        if let Err(error) = result
            && !error.matches(gtk::DialogError::Dismissed)
            && !error.matches(gtk::DialogError::Cancelled)
        {
            questions::complain(&window, &text!("Couldn't Open It"), error.message());
        }
    }
}

/// The app for a file, if there is one. Fails with a reason if it should not be opened.
async fn suitable(window: &Window, file: &gio::File) -> Result<Option<gio::AppInfo>, String> {
    let name = apps::name_of(file);
    let kind = apps::kind_of(file).await.map_err(|error| error.message().to_owned())?;
    let app = window.ui().editors().app_for(&name, &kind);
    // Without an app, the desktop would still find what runs it.
    if !apps::opens(&name, &kind) || (app.is_none() && apps::is_program(&name, &kind)) {
        return Err(text!(
            "Starport does not open programs and archives on a server. You can download it instead."
        ));
    }
    Ok(app)
}

/// Opens something that was downloaded, as the desktop would. Scripts are only shown in the text editor.
pub fn open_downloaded(window: &Rc<Window>, file: &gio::File, editor: Option<&gio::AppInfo>) {
    match editor {
        Some(editor) => start(window, editor, std::slice::from_ref(file)),
        None => launch(window, file),
    }
}

/// Shows files on this computer in the file manager.
pub fn select(window: &Rc<Window>, files: &[PathBuf]) {
    let Some(first) = files.first() else { return };
    let launcher = gtk::FileLauncher::new(Some(&gio::File::for_path(first)));
    let (parent, done) = (window.widget().clone(), launched(window));
    let show_one = move || {
        launcher.open_containing_folder(Some(&parent), gio::Cancellable::NONE, done);
    };
    if files.len() == 1 {
        return show_one();
    }
    // Launchers are for one at a time, but file managers agree on a way to do this.
    let addresses: Vec<_> =
        files.iter().map(|file| gio::File::for_path(file).uri().to_string()).collect();
    glib::spawn_future_local(async move {
        let shown = async {
            let bus = gio::bus_get_future(gio::BusType::Session).await?;
            let request = bus.call_future(
                Some("org.freedesktop.FileManager1"),
                "/org/freedesktop/FileManager1",
                "org.freedesktop.FileManager1",
                "ShowItems",
                Some(&(addresses, "").to_variant()),
                None,
                gio::DBusCallFlags::NONE,
                -1,
            );
            request.await
        };
        if shown.await.is_err() {
            show_one();
        }
    });
}
