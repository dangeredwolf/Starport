use std::cmp::Ordering;

use starport_client::FileItem;
use starport_core::RemotePath;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortKey {
    Name,
    Modified,
    Size,
    Kind,
    Permissions,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileOrder {
    pub key: SortKey,
    pub ascending: bool,
    pub folders_on_top: bool,
}

impl FileOrder {
    /// How names and kinds compare is up to the language of the user, so the front end brings
    /// something for each that does.
    pub fn compare<N: Ord, K: Ord>(
        &self,
        (a, a_name, a_kind): (&FileItem, &N, &K),
        (b, b_name, b_kind): (&FileItem, &N, &K),
    ) -> Ordering {
        if self.folders_on_top && a.is_folder() != b.is_folder() {
            return b.is_folder().cmp(&a.is_folder());
        }
        let size = |item: &FileItem| if item.is_folder() { None } else { item.size };
        // What is not known sorts first, like the smallest value.
        let order = match self.key {
            SortKey::Name => a_name.cmp(b_name).then_with(|| a.raw_name.cmp(&b.raw_name)),
            SortKey::Modified => a.modified.cmp(&b.modified),
            SortKey::Size => size(a).cmp(&size(b)),
            SortKey::Kind => a_kind.cmp(b_kind),
            SortKey::Permissions => a.mode.cmp(&b.mode),
        };
        let order = if self.ascending { order } else { order.reverse() };
        // Equal rows go by name, always the same way up.
        order.then_with(|| a_name.cmp(b_name)).then_with(|| a.raw_name.cmp(&b.raw_name))
    }
}

/// For display only: names that are not UTF-8 do not survive this.
pub fn display_name(path: &RemotePath) -> String {
    path.file_name().map_or("/".into(), |name| String::from_utf8_lossy(name).into_owned())
}

#[cfg(test)]
mod tests {
    use starport_core::EntryKind;

    use super::*;

    fn item(name: &str, kind: EntryKind, size: Option<u64>) -> FileItem {
        FileItem {
            raw_name: name.into(),
            name: name.into(),
            kind,
            size,
            modified: None,
            mode: None,
        }
    }

    fn sorted(order: FileOrder, items: &[FileItem]) -> Vec<&str> {
        let mut items: Vec<_> = items.iter().collect();
        items.sort_by(|a, b| {
            order.compare(
                (a, &a.name.to_lowercase(), &a.extension()),
                (b, &b.name.to_lowercase(), &b.extension()),
            )
        });
        items.iter().map(|item| item.name.as_str()).collect()
    }

    #[test]
    fn arranges_files() {
        let items = [
            item("b.txt", EntryKind::File, Some(5)),
            item("Zoo", EntryKind::Directory, Some(4096)),
            item("a.txt", EntryKind::File, Some(5)),
            item("c.css", EntryKind::File, None),
        ];
        let by = |key, ascending, folders_on_top| FileOrder { key, ascending, folders_on_top };
        assert_eq!(
            sorted(by(SortKey::Name, true, true), &items),
            ["Zoo", "a.txt", "b.txt", "c.css"]
        );
        assert_eq!(
            sorted(by(SortKey::Name, false, true), &items),
            ["Zoo", "c.css", "b.txt", "a.txt"]
        );
        assert_eq!(
            sorted(by(SortKey::Name, true, false), &items),
            ["a.txt", "b.txt", "c.css", "Zoo"]
        );
        // Equal sizes stay in order of their names, whichever way sizes go.
        assert_eq!(
            sorted(by(SortKey::Size, true, false), &items),
            ["c.css", "Zoo", "a.txt", "b.txt"]
        );
        assert_eq!(
            sorted(by(SortKey::Size, false, false), &items),
            ["a.txt", "b.txt", "c.css", "Zoo"]
        );
    }
}
