//! Other apps, and which of them the user wants for what.

use std::ffi::{OsStr, OsString};

use gtk::{gio, glib, prelude::*};
use starport_app::{AppSettings, folder_editors, terminals};

const TEXT: &str = "text/plain";

/// Text, but not to every desktop. Wine registers itself for these, and would run them.
const SCRIPTS: &[&str] = &[
    "bat", "cmd", "hta", "inf", "js", "jse", "ps1", "reg", "sct", "vbe", "vbs", "wsc", "wsf", "wsh",
];

/// Programs, and what installs or starts some. Desktops know most of them, but not all. There is no `com`, as
/// that is how the names of many websites end, and so those of their settings.
const PROGRAM_NAMES: &[&str] = &[
    "apk",
    "appimage",
    "application",
    "appx",
    "appxbundle",
    "bin",
    "chm",
    "cpl",
    "crx",
    "deb",
    "dll",
    "ear",
    "exe",
    "flatpak",
    "hlp",
    "jar",
    "jnlp",
    "lnk",
    "msi",
    "msix",
    "msixbundle",
    "msp",
    "pif",
    "rdp",
    "rpm",
    "run",
    "scr",
    "snap",
    "so",
    "sys",
    "war",
    "xpi",
];

/// The same by content type, for files whose names do not tell. Includes what is based on these, such as
/// shell scripts. Names have changed over the years.
const PROGRAMS: &[&str] = &[
    "application/java-archive",
    "application/vnd.android.package-archive",
    "application/vnd.appimage",
    "application/vnd.debian.binary-package",
    "application/vnd.flatpak",
    "application/vnd.flatpak.ref",
    "application/vnd.flatpak.repo",
    "application/vnd.microsoft.portable-executable",
    "application/vnd.ms-htmlhelp",
    "application/vnd.snap",
    "application/winhlp",
    "application/x-bat",
    "application/x-deb",
    "application/x-desktop",
    "application/x-dosexec",
    "application/x-executable",
    "application/x-iso9660-appimage",
    "application/x-java",
    "application/x-java-archive",
    "application/x-java-jnlp-file",
    "application/x-ms-dos-executable",
    "application/x-ms-shortcut",
    "application/x-msdos-program",
    "application/x-msdownload",
    "application/x-msi",
    "application/x-mswinurl",
    "application/x-pie-executable",
    "application/x-powershell",
    "application/x-python-bytecode",
    "application/x-redhat-package-manager",
    "application/x-rpm",
    "application/x-sharedlib",
];

/// Archives and disk images. These have to match exactly, as documents are often archives as well.
const ARCHIVES: &[&str] = &[
    "application/gzip",
    "application/vnd.efi.img",
    "application/vnd.efi.iso",
    "application/vnd.ms-cab-compressed",
    "application/vnd.rar",
    "application/x-7z-compressed",
    "application/x-apple-diskimage",
    "application/x-archive",
    "application/x-bzip",
    "application/x-bzip-compressed-tar",
    "application/x-bzip2",
    "application/x-bzip2-compressed-tar",
    "application/x-cd-image",
    "application/x-compressed-tar",
    "application/x-cpio",
    "application/x-lzip",
    "application/x-lzip-compressed-tar",
    "application/x-lzma",
    "application/x-lzma-compressed-tar",
    "application/x-ms-wim",
    "application/x-qemu-disk",
    "application/x-rar",
    "application/x-raw-disk-image",
    "application/x-tar",
    "application/x-vdi-disk",
    "application/x-vhd-disk",
    "application/x-vhdx-disk",
    "application/x-virtualbox-vdi",
    "application/x-virtualbox-vhd",
    "application/x-virtualbox-vhdx",
    "application/x-vmdk-disk",
    "application/x-xar",
    "application/x-xz",
    "application/x-xz-compressed-tar",
    "application/x-zstd-compressed-tar",
    "application/zip",
    "application/zstd",
];

/// The apps to edit with, and the one for shells on servers. Looking for them takes too long to do it each time
/// something is selected.
#[derive(Clone, Default)]
pub struct Editors {
    pub text: Option<gio::AppInfo>,
    pub folder: Option<gio::AppInfo>,
    pub terminal: Option<gio::AppInfo>,
}

impl Editors {
    pub fn find(settings: &AppSettings) -> Self {
        // An app that is not there any more is as good as none.
        Self {
            text: settings.text_editor.as_deref().and_then(find).or_else(usual_text_editor),
            folder: settings.folder_editor.as_deref().and_then(find).or_else(usual_folder_editor),
            terminal: settings.terminal.as_deref().and_then(find).or_else(usual_terminal),
        }
    }

    /// What suits a file. That is the text editor for everything that is text, also if the desktop would
    /// show it in a browser. Never something that would run it.
    pub fn app_for(&self, name: &str, kind: &str) -> Option<gio::AppInfo> {
        let text = self.text.clone().filter(|_| is_text(name, kind));
        let usual = || gio::AppInfo::default_for_type(kind, false);
        text.or_else(|| if is_program(name, kind) { None } else { usual() })
    }
}

fn has_extension(name: &str, extensions: &[&str]) -> bool {
    let extension = name.rsplit_once('.').map(|(_, extension)| extension.to_lowercase());
    extension.is_some_and(|extension| extensions.contains(&extension.as_str()))
}

fn is_text(name: &str, kind: &str) -> bool {
    gio::content_type_is_a(kind, TEXT) || has_extension(name, SCRIPTS)
}

/// Whether an app that is handed this may run it, or something that it names. True for scripts as well, which
/// are fine in a text editor.
pub fn is_program(name: &str, kind: &str) -> bool {
    has_extension(name, SCRIPTS)
        || has_extension(name, PROGRAM_NAMES)
        || PROGRAMS.iter().any(|program| gio::content_type_is_a(kind, program))
}

/// Whether opening a file on a server is likely to be what the user wants, as opposed to having it. Archives
/// would only be unpacked onto the server, and nothing from there should be run by accident.
pub fn opens(name: &str, kind: &str) -> bool {
    let is_archive = ARCHIVES.iter().any(|archive| gio::content_type_equals(kind, archive));
    is_text(name, kind) || !(is_program(name, kind) || is_archive)
}

/// The same for what is not here yet, so that the name is all there is to go by.
pub fn opens_by_name(name: &str) -> bool {
    opens(name, &gio::content_type_guess(Some(name), None::<&[u8]>).0)
}

/// What a file on this computer is, also going by what is in it if the name says nothing.
pub async fn kind_of(file: &gio::File) -> Result<glib::GString, glib::Error> {
    let info = file
        .query_info_future(
            gio::FILE_ATTRIBUTE_STANDARD_CONTENT_TYPE,
            gio::FileQueryInfoFlags::NONE,
            glib::Priority::DEFAULT,
        )
        .await?;
    Ok(info.content_type().unwrap_or_else(|| "application/octet-stream".into()))
}

/// What the user sees of its name.
pub fn name_of(file: &gio::File) -> String {
    file.basename().unwrap_or_default().to_string_lossy().into_owned()
}

pub fn find(id: &str) -> Option<gio::AppInfo> {
    gio::AppInfo::all().into_iter().find(|app| app.id().is_some_and(|other| other == id))
}

pub fn usual_text_editor() -> Option<gio::AppInfo> {
    gio::AppInfo::default_for_type(TEXT, false)
}

pub fn usual_folder_editor() -> Option<gio::AppInfo> {
    installed_folder_editors().into_iter().next()
}

pub fn text_editors() -> Vec<gio::AppInfo> {
    distinct(gio::AppInfo::recommended_for_type(TEXT))
}

pub fn installed_folder_editors() -> Vec<gio::AppInfo> {
    installed(folder_editors().into_iter().map(|editor| editor.ids))
}

/// What some desktops let people choose, or else the one that they are most likely to want.
pub fn usual_terminal() -> Option<gio::AppInfo> {
    let installed = installed_terminals();
    let chosen = gio::AppInfo::default_for_type("x-scheme-handler/terminal", false);
    let chosen = chosen.filter(|app| installed.iter().any(|other| other.id() == app.id()));
    chosen.or_else(|| installed.into_iter().next())
}

pub fn installed_terminals() -> Vec<gio::AppInfo> {
    installed(terminals().into_iter().map(|terminal| terminal.ids))
}

/// Each app may have several names.
fn installed(known: impl Iterator<Item = Vec<String>>) -> Vec<gio::AppInfo> {
    let all = gio::AppInfo::all();
    let is = |app: &gio::AppInfo, id: &str| app.id().is_some_and(|other| other == id);
    let find = |id: &String| all.iter().find(|app| is(app, id)).cloned();
    distinct(known.filter_map(|ids| ids.iter().find_map(find)))
}

/// Runs a command in a terminal, which desktop files have no way to ask for.
pub fn run_in(terminal: &gio::AppInfo, command: &[String]) -> Result<(), glib::Error> {
    let all = arguments(terminal, command)?;
    let all: Vec<_> = all.iter().map(|part| part.as_os_str()).collect();
    gio::Subprocess::newv(&all, gio::SubprocessFlags::NONE).map(drop)
}

fn arguments(terminal: &gio::AppInfo, command: &[String]) -> Result<Vec<OsString>, glib::Error> {
    let line = terminal.commandline().or_else(|| terminal.executable()).unwrap_or_default();
    let mut all = glib::shell_parse_argv(line)?;
    all.retain(|part| !is_placeholder(part));
    let id = terminal.id().unwrap_or_default();
    let known = terminals().into_iter().find(|known| known.ids.iter().any(|other| *other == id));
    // This is what most of them understand.
    let before = known.and_then(|known| known.arguments).unwrap_or_else(|| vec!["-e".into()]);
    all.extend(before.iter().chain(command).map(Into::into));
    Ok(all)
}

/// Where a desktop file wants the names of files, and the like.
fn is_placeholder(part: &OsStr) -> bool {
    matches!(part.as_encoded_bytes(), [b'%', letter] if letter.is_ascii_alphabetic())
}

/// Everything that can be handed a file.
pub fn all() -> Vec<gio::AppInfo> {
    let can_open =
        |app: &gio::AppInfo| app.should_show() && (app.supports_files() || app.supports_uris());
    let is_us = |app: &gio::AppInfo| {
        app.id().is_some_and(|id| id.strip_suffix(".desktop") == Some(crate::ID))
    };
    let mut apps = distinct(gio::AppInfo::all().into_iter().filter(|a| can_open(a) && !is_us(a)));
    apps.sort_by_cached_key(|app| app.display_name().to_lowercase());
    apps
}

fn distinct(apps: impl IntoIterator<Item = gio::AppInfo>) -> Vec<gio::AppInfo> {
    let mut known: Vec<gio::AppInfo> = Vec::new();
    for app in apps {
        if app.id().is_some() && known.iter().all(|other| other.id() != app.id()) {
            known.push(app);
        }
    }
    known
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archives_and_programs_are_downloaded() {
        for name in [
            "a.zip",
            "a.tar.gz",
            "a.EXE",
            "a.msi",
            "a.lnk",
            "a.iso",
            "a.jar",
            "a.scr",
            "a.rdp",
            "a.deb",
            "a.rpm",
            "a.AppImage",
            "a.run",
            "a.so",
            "a.7z",
            "a.flatpak",
        ] {
            assert!(!opens_by_name(name), "{name}");
        }
        for name in [
            "a.html",
            "a.png",
            "a.pdf",
            "a.docx",
            "a.odt",
            "a.epub",
            "a.sh",
            "a.py",
            "a.js",
            "a.bat",
            "a.hta",
            "a.desktop",
            "Makefile",
            ".env",
            "a.unheard",
            "example.com",
        ] {
            assert!(opens_by_name(name), "{name}");
        }
    }

    #[test]
    fn programs_are_recognized_by_what_is_in_them() {
        let kind = |start: &[u8]| gio::content_type_guess(Some("tool"), start).0;
        // As they begin on 64-bit computers.
        let mut program = b"\x7fELF\x02\x01\x01".to_vec();
        program.resize(16, 0);
        program.extend([2, 0, 62, 0, 1, 0, 0, 0]);
        program.resize(128, 0);
        assert!(!opens("tool", &kind(&program)));
        let script = kind(b"#!/bin/sh\necho hello\n");
        assert!(opens("tool", &script) && is_program("tool", &script));
        let text = kind(b"hello\n");
        assert!(opens("tool", &text) && !is_program("tool", &text));
    }

    #[test]
    fn terminals_get_the_command_after_their_own_arguments() {
        let flags = gio::AppInfoCreateFlags::NONE;
        let line = "'/opt/my term' --new-window %U";
        let terminal = gio::AppInfo::create_from_commandline(line, None, flags).unwrap();
        let command = ["ssh".to_owned(), "a b".to_owned()];
        let all = arguments(&terminal, &command).unwrap();
        assert_eq!(all, ["/opt/my term", "--new-window", "-e", "ssh", "a b"]);
    }

    #[test]
    fn nothing_is_run_without_a_text_editor() {
        let editors = Editors::default();
        for (name, kind) in [
            ("a.sh", "application/x-shellscript"),
            ("a.desktop", "application/x-desktop"),
            ("a.hta", "application/x-wine-extension-hta"),
            ("a", "application/x-msdownload"),
        ] {
            assert!(editors.app_for(name, kind).is_none(), "{name}");
        }
    }
}
