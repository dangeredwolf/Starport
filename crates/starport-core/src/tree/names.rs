//! What tells things in a folder apart, and what to call them on the other side.

use std::collections::{HashMap, HashSet};

use unicode_normalization::UnicodeNormalization;

use super::Existing;
use crate::{Entry, EntryKind};

/// What tells an entry of a folder from the others, to notice those that are listed again. By name
/// alone, except that object storage can have both an object and a folder of the same name.
pub(super) fn identity(entry: &Entry, is_object_storage: bool) -> (Vec<u8>, bool) {
    (entry.name.clone(), is_object_storage && entry.metadata.kind == EntryKind::Directory)
}

/// `notes.txt` becomes `notes 2.txt`, like Finder does it.
fn numbered(name: &[u8], number: u32, folder: bool) -> Vec<u8> {
    let dot = name.iter().rposition(|b| *b == b'.').filter(|at| *at > 0 && !folder);
    let (stem, extension) = name.split_at(dot.unwrap_or(name.len()));
    [stem, format!(" {number}").as_bytes(), extension].concat()
}

/// The names to try in turn. Only `KeepBoth` has more than one.
pub(super) fn candidates(
    name: &[u8],
    existing: Existing,
    folder: bool,
) -> impl Iterator<Item = Vec<u8>> {
    let last = if existing == Existing::KeepBoth { 9999 } else { 1 };
    std::iter::once(name.to_vec())
        .chain((2..=last).map(move |number| numbered(name, number, folder)))
}

/// What to call something from a server on this computer.
///
/// On Windows not every name is possible, and some lead elsewhere: `..\..\x` would leave the
/// folder that it is supposed to be in. Android refuses the same characters where users keep
/// their files.
pub fn local_name(name: &[u8]) -> String {
    let name = String::from_utf8_lossy(name).into_owned();
    if cfg!(windows) {
        possible_on_windows(&name)
    } else if cfg!(target_os = "android") {
        with_possible_characters(&name)
    } else {
        name
    }
}

fn with_possible_characters(name: &str) -> String {
    let is_impossible = |c: char| c.is_ascii_control() || r#"<>:"/\|?*"#.contains(c);
    name.chars().map(|c| if is_impossible(c) { '_' } else { c }).collect()
}

fn possible_on_windows(name: &str) -> String {
    let mut name = with_possible_characters(name);
    // Windows drops these without a word, and then cannot find the file.
    if name.is_empty() || name.ends_with(['.', ' ']) {
        name.pop();
        name.push('_');
    }
    // These are devices, whatever the extension.
    let stem = name.split('.').next().unwrap_or_default().trim_end().to_uppercase();
    let port = stem.strip_prefix("COM").or_else(|| stem.strip_prefix("LPT")).unwrap_or_default();
    let is_port = port.chars().count() == 1 && port.contains(char::is_numeric);
    if is_port || ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"].contains(&stem.as_str()) {
        name.insert(0, '_');
    }
    name
}

/// The same for names that some file systems take to be the same.
pub(super) fn folded(name: &str) -> String {
    match name.is_ascii() {
        true => name.to_ascii_lowercase(),
        false => name.nfc().collect::<String>().to_lowercase(),
    }
}

/// Servers may have names that differ only in case, or are not UTF-8. Most Macs and PCs cannot
/// store such files side by side, and one would silently replace the other.
fn free_local_name(name: &[u8], is_folder: bool, taken: &mut HashSet<String>) -> String {
    let name = local_name(name);
    if taken.insert(folded(&name)) {
        return name;
    }
    let free = candidates(name.as_bytes(), Existing::KeepBoth, is_folder)
        .skip(1)
        .map(|name| String::from_utf8_lossy(&name).into_owned())
        .find(|name| taken.insert(folded(name)));
    free.unwrap_or(name)
}

/// What everything in a folder on this computer is called.
#[derive(Debug, Default)]
pub(super) struct FolderNames {
    /// By name on the server, and whether it is a folder: object storage can have both.
    given: HashMap<(Vec<u8>, bool), String>,
    taken: HashSet<String>,
}

impl FolderNames {
    /// What it was called before the app was started again. Returns whether that is new.
    pub(super) fn recall(&mut self, name: &[u8], is_folder: bool, local: &str) -> bool {
        let is_new = self.given.insert((name.to_vec(), is_folder), local.into()).is_none();
        self.taken.insert(folded(local));
        is_new
    }

    /// Always the same for the same thing, and never what something else was called before.
    pub(super) fn get(&mut self, name: &[u8], is_folder: bool) -> String {
        let key = (name.to_vec(), is_folder);
        if let Some(given) = self.given.get(&key) {
            return given.clone();
        }
        let local = free_local_name(name, is_folder, &mut self.taken);
        self.given.insert(key, local.clone());
        local
    }
}

/// macOS hands out names with accents as separate characters. Everyone else, web servers
/// included, expects them combined, and would not find `é.html` otherwise.
pub(super) fn remote_name(name: &[u8]) -> Vec<u8> {
    match std::str::from_utf8(name) {
        Ok(name) => name.nfc().collect::<String>().into_bytes(),
        Err(_) => name.to_vec(),
    }
}

/// What to call everything in a folder on the server, in the same order.
///
/// Some file systems tell combined accents from separate ones, and can have both `é` side by side.
/// The one that is combined already keeps its name, and the other gets a number. Sending both names as
/// they are would not do, because the server may not tell them apart.
pub(super) fn remote_names(entries: &[(&[u8], bool)]) -> Vec<Vec<u8>> {
    let mut names: Vec<_> = entries.iter().map(|(name, _)| remote_name(name)).collect();
    let (kept, changed): (Vec<_>, Vec<_>) =
        (0..names.len()).partition(|at| names[*at] == entries[*at].0);
    if changed.is_empty() {
        return names;
    }
    let mut taken: HashSet<Vec<u8>> = kept.into_iter().map(|at| names[at].clone()).collect();
    for at in changed {
        let (original, is_folder) = entries[at];
        let free = candidates(&names[at], Existing::KeepBoth, is_folder)
            .find(|name| taken.insert(name.clone()));
        names[at] = free.unwrap_or_else(|| original.to_vec());
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_go_before_the_extension() {
        let numbered = |name: &str, folder| {
            String::from_utf8(super::numbered(name.as_bytes(), 2, folder)).unwrap()
        };
        assert_eq!(numbered("notes.txt", false), "notes 2.txt");
        assert_eq!(numbered("Makefile", false), "Makefile 2");
        assert_eq!(numbered(".env", false), ".env 2");
        assert_eq!(numbered("example.com", true), "example.com 2");
    }

    #[test]
    fn names_that_would_collide_locally_are_kept_apart() {
        let mut taken = HashSet::new();
        let names: Vec<_> = ["README", "readme", "Readme", "caf\u{e9}", "cafe\u{301}"]
            .map(|name| free_local_name(name.as_bytes(), false, &mut taken))
            .into();
        assert_eq!(names, ["README", "readme 2", "Readme 3", "caf\u{e9}", "cafe\u{301} 2"]);
    }

    #[test]
    fn only_files_have_an_extension_to_keep() {
        let mut names = FolderNames::default();
        assert_eq!(names.get(b"example.com", true), "example.com");
        assert_eq!(names.get(b"Example.com", true), "Example.com 2");
        assert_eq!(names.get(b"EXAMPLE.com", false), "EXAMPLE 2.com");
        // The same for the same thing.
        assert_eq!(names.get(b"Example.com", true), "Example.com 2");
    }

    #[test]
    fn names_are_made_possible_on_windows() {
        for (name, possible) in [
            ("notes.txt", "notes.txt"),
            (".htaccess", ".htaccess"),
            (r"..\..\evil.exe", ".._.._evil.exe"),
            (r"C:\evil.exe", "C__evil.exe"),
            ("file.txt:stream", "file.txt_stream"),
            ("12:30?.log", "12_30_.log"),
            ("trailing.", "trailing_"),
            ("trailing ", "trailing_"),
            ("aux", "_aux"),
            ("Con.tar.gz", "_Con.tar.gz"),
            ("com1.txt", "_com1.txt"),
            ("LPT\u{b9}", "_LPT\u{b9}"),
            ("com10", "com10"),
            ("console.log", "console.log"),
            ("", "_"),
        ] {
            assert_eq!(possible_on_windows(name), possible, "{name}");
        }
    }

    #[test]
    fn names_that_would_collide_on_the_server_are_kept_apart() {
        let remote_names = |names: &[&str], folder| -> Vec<String> {
            let entries: Vec<_> = names.iter().map(|name| (name.as_bytes(), folder)).collect();
            let names = super::remote_names(&entries).into_iter();
            names.map(|name| String::from_utf8(name).unwrap()).collect()
        };
        // Whichever comes first, the one that is combined already keeps its name.
        assert_eq!(
            remote_names(&["cafe\u{301}.txt", "caf\u{e9}.txt"], false),
            ["caf\u{e9} 2.txt", "caf\u{e9}.txt"]
        );
        assert_eq!(
            remote_names(&["caf\u{e9}.d", "cafe\u{301}.d"], true),
            ["caf\u{e9}.d", "caf\u{e9}.d 2"]
        );
        // Neither is, and the next name is that of another file.
        assert_eq!(
            remote_names(&["o\u{302}\u{323}", "o\u{323}\u{302}", "\u{1ed9} 2"], false),
            ["\u{1ed9}", "\u{1ed9} 3", "\u{1ed9} 2"]
        );
        // Nothing else is any different.
        assert_eq!(
            remote_names(&["README", "cafe\u{301}", "readme"], false),
            ["README", "caf\u{e9}", "readme"]
        );
        let broken: &[u8] = b"caf\xe9";
        assert_eq!(super::remote_names(&[(broken, false)]), [broken]);
    }
}
