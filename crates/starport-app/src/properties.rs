//! What is said about how large files and folders are.

use starport_client::{FileItem, Measurement};
use starport_core::{EntryKind, ErrorKind};
use starport_text::{plural, text};

use crate::{bytes, number};

/// The size of `items`, as far as it was added up. `None` if there is nothing that has one, or if the
/// server does not say.
pub fn size_text(items: &[FileItem], sum: &Measurement) -> Option<String> {
    let is_link = matches!(items, [FileItem { kind: EntryKind::Symlink, .. }]);
    if is_link || (sum.files > 0 && sum.unknown == sum.files) {
        return None;
    }
    if sum.is_running && sum.files == 0 {
        return Some(text!("Calculating…"));
    }
    let size = bytes(sum.bytes);
    // Small ones are in bytes already.
    Some(match sum.bytes {
        0..1000 => size,
        count => {
            let exact = plural!(count, "{count} byte", "{count} bytes", count = number(count));
            text!("{size} ({exact})")
        }
    })
}

/// How much there is in `items`. `None` if it is a single file.
pub fn contents_text(items: &[FileItem], sum: &Measurement) -> Option<String> {
    if matches!(items, [item] if !item.is_folder()) {
        return None;
    }
    let files = plural!(sum.files, "{count} file", "{count} files", count = number(sum.files));
    let folders =
        plural!(sum.folders, "{count} folder", "{count} folders", count = number(sum.folders));
    Some(text!("{files}, {folders}"))
}

/// Why there may be more than that.
pub fn size_note(items: &[FileItem], sum: &Measurement) -> Option<String> {
    if let Some(error) = sum.error.as_ref().filter(|error| error.kind != ErrorKind::Cancelled) {
        return Some(text!("The size couldn't be calculated: {error}"));
    }
    if sum.missed > 0 {
        return Some(plural!(
            sum.missed,
            "{count} folder couldn't be opened and is not included.",
            "{count} folders couldn't be opened and are not included.",
            count = number(sum.missed)
        ));
    }
    (sum.unknown > 0 && size_text(items, sum).is_some()).then(|| {
        plural!(
            sum.unknown,
            "The server doesn't say how large {count} file is.",
            "The server doesn't say how large {count} files are.",
            count = number(sum.unknown)
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(kind: EntryKind) -> FileItem {
        FileItem {
            raw_name: "a".into(),
            name: "a".into(),
            kind,
            size: None,
            modified: None,
            mode: None,
        }
    }

    #[test]
    fn says_how_large_things_are() {
        let said = |items: &[FileItem], sum: &Measurement| {
            [size_text(items, sum), contents_text(items, sum), size_note(items, sum)]
                .map(Option::unwrap_or_default)
        };
        let (file, folder) = ([item(EntryKind::File)], [item(EntryKind::Directory)]);
        let mut sum = Measurement { is_running: true, ..Default::default() };
        assert_eq!(said(&folder, &sum), ["Calculating…", "0 files, 0 folders", ""]);
        sum = Measurement { bytes: 1_234_567, files: 1200, folders: 1, ..sum };
        let expected = ["1.2 MB (1,234,567 bytes)", "1,200 files, 1 folder", ""];
        assert_eq!(said(&folder, &sum), expected);
        sum.unknown = 1;
        assert_eq!(said(&folder, &sum)[2], "The server doesn't say how large 1 file is.");
        sum.missed = 2;
        let note = "2 folders couldn't be opened and are not included.";
        assert_eq!(said(&folder, &sum)[2], note);

        let mut sum = Measurement { bytes: 5, files: 1, ..Default::default() };
        assert_eq!(said(&file, &sum), ["5 bytes", "", ""]);
        assert_eq!(said(&[item(EntryKind::Symlink)], &sum), ["", "", ""]);
        sum.unknown = 1;
        assert_eq!(said(&file, &sum), ["", "", ""]);
    }
}
