//! Icons and descriptions, by file name extension. A server's files are not here to look at, so the
//! name is all there is to go by.

use std::{cell::RefCell, collections::HashMap, time::SystemTime};

use gtk::{gio, glib};
use starport_app::FileItem;
use starport_core::EntryKind;
use starport_text::text;

#[derive(Clone)]
pub struct Look {
    pub icon: gio::Icon,
    pub description: String,
}

#[derive(PartialEq, Eq, Hash)]
enum Key {
    Folder,
    Symlink,
    Known(String),
    Unknown(String, String),
}

thread_local! {
    /// Everything that looks alike shares a key.
    static LOOKS: RefCell<HashMap<Key, Look>> = RefCell::default();
}

fn cached(key: Key, make: impl FnOnce() -> Look) -> Look {
    LOOKS.with_borrow_mut(|looks| looks.entry(key).or_insert_with(make).clone())
}

pub fn look(item: &FileItem) -> Look {
    if item.is_folder() {
        return cached(Key::Folder, || Look {
            icon: gio::ThemedIcon::new("folder").into(),
            description: text!("Folder"),
        });
    }
    if item.kind == EntryKind::Symlink {
        return cached(Key::Symlink, || {
            let icon = gio::ThemedIcon::from_names(&["emblem-symbolic-link", "text-x-generic"]);
            Look { icon: icon.into(), description: text!("Link") }
        });
    }
    let (kind, _) = gio::content_type_guess(Some(&item.name), None::<&[u8]>);
    let is_unknown = gio::content_type_is_unknown(&kind);
    let extension = if is_unknown { item.extension() } else { String::new() };
    let key = match is_unknown {
        true => Key::Unknown(kind.to_string(), extension.clone()),
        false => Key::Known(kind.to_string()),
    };
    cached(key, || {
        let icon = gio::content_type_get_icon(&kind);
        let description = if is_unknown {
            match extension.as_str() {
                "" => text!("Document"),
                extension => text!("{extension} file", extension = extension.to_uppercase()),
            }
        } else {
            gio::content_type_get_description(&kind).into()
        };
        Look { icon, description }
    })
}

/// Like `Today 14:05` or `3 Mar 2026 09:30`.
pub fn date(time: SystemTime) -> String {
    let local = |time: SystemTime| {
        let seconds = match time.duration_since(SystemTime::UNIX_EPOCH) {
            Ok(after) => i64::try_from(after.as_secs()).ok()?,
            Err(before) => -i64::try_from(before.duration().as_secs()).ok()?,
        };
        glib::DateTime::from_unix_local(seconds).ok()
    };
    let (Some(time), Some(now)) = (local(time), local(SystemTime::now())) else {
        return "–".into();
    };
    let day = |time: &glib::DateTime| time.ymd();
    // Translators: These are date formats, as in the function strftime() of C.
    let format = if day(&time) == day(&now) {
        text!("Today %H:%M")
    } else if now.add_days(-1).is_ok_and(|yesterday| day(&yesterday) == day(&time)) {
        text!("Yesterday %H:%M")
    } else {
        text!("%-d %b %Y %H:%M")
    };
    time.format(&format).map_or_else(|_| "–".into(), Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str) -> FileItem {
        FileItem {
            raw_name: name.into(),
            name: name.into(),
            kind: EntryKind::File,
            size: Some(0),
            modified: None,
            mode: None,
        }
    }

    #[test]
    fn special_file_names_do_not_poison_other_files_with_the_same_extension() {
        let cmake = look(&file("CMakeLists.txt"));
        let plain = look(&file("notes.txt"));
        assert_ne!(cmake.description, plain.description);

        let tar_gz = look(&file("archive.tar.gz"));
        let plain_gz = look(&file("data.gz"));
        assert_ne!(tar_gz.description, plain_gz.description);

        // Order of lookup must not matter.
        assert_eq!(look(&file("readme.txt")).description, plain.description);
        assert_eq!(look(&file("CMakeLists.txt")).description, cmake.description);
    }
}
