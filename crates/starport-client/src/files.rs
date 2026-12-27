use std::time::SystemTime;

use starport_core::{Entry, EntryKind};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileItem {
    /// What the server calls it. Not necessarily UTF-8, so use this and not `name` to refer to it.
    pub raw_name: Vec<u8>,
    pub name: String,
    pub kind: EntryKind,
    pub size: Option<u64>,
    pub modified: Option<SystemTime>,
    pub mode: Option<u32>,
}

impl From<Entry> for FileItem {
    fn from(entry: Entry) -> Self {
        let metadata = entry.metadata;
        Self {
            name: String::from_utf8_lossy(&entry.name).into_owned(),
            raw_name: entry.name,
            kind: metadata.kind,
            size: metadata.size,
            modified: metadata.modified,
            mode: metadata.mode,
        }
    }
}

impl FileItem {
    pub fn is_folder(&self) -> bool {
        self.kind == EntryKind::Directory
    }

    pub fn is_hidden(&self) -> bool {
        self.raw_name.starts_with(b".")
    }

    /// Without the dot and in lower case. Empty if there is none.
    pub fn extension(&self) -> String {
        if self.is_folder() { String::new() } else { extension(&self.name) }
    }

    /// How many characters of the name come before the extension.
    pub fn stem_length(&self) -> usize {
        let all = self.name.chars().count();
        match self.name.rsplit_once('.') {
            Some((stem, _)) if !self.extension().is_empty() => stem.chars().count(),
            _ => all,
        }
    }

    /// Like `rwxr-xr-x`.
    pub fn permissions(&self) -> Option<String> {
        self.mode.map(permissions)
    }
}

/// Of a file. Names that start with a dot do not have one because of that.
fn extension(name: &str) -> String {
    match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => extension.to_lowercase(),
        _ => String::new(),
    }
}

/// Like `rwxr-xr-x`.
pub fn permissions(mode: u32) -> String {
    let mut text: Vec<char> = "rwxrwxrwx"
        .chars()
        .enumerate()
        .map(|(at, letter)| if mode & (0o400 >> at) != 0 { letter } else { '-' })
        .collect();
    for (bit, at, set, unset) in
        [(0o4000, 2, 's', 'S'), (0o2000, 5, 's', 'S'), (0o1000, 8, 't', 'T')]
    {
        if mode & bit != 0 {
            text[at] = if text[at] == 'x' { set } else { unset };
        }
    }
    text.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extensions() {
        for (name, expected) in [
            ("a.TXT", "txt"),
            ("a.tar.gz", "gz"),
            (".profile", ""),
            (".config.json", "json"),
            ("end.", ""),
            ("none", ""),
        ] {
            assert_eq!(extension(name), expected, "{name}");
        }
        let item = |name: &str, kind| FileItem {
            raw_name: name.into(),
            name: name.into(),
            kind,
            size: None,
            modified: None,
            mode: Some(0o4754),
        };
        assert_eq!(item("a.b", EntryKind::Directory).extension(), "");
        assert_eq!(item("ä.tar.GZ", EntryKind::File).stem_length(), 5);
        assert_eq!(item("end.", EntryKind::File).stem_length(), 4);
        assert_eq!(item("a", EntryKind::File).permissions().as_deref(), Some("rwsr-xr--"));
        assert_eq!(permissions(0o1666), "rw-rw-rwT");
    }
}
