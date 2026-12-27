//! Names that mean something to the system, but nothing to anybody else.

use starport_core::RemotePath;
use unicode_normalization::UnicodeNormalization;

/// Leads to everything on the server that is outside of the drive. No listing mentions it, but links do.
/// Only where the system follows links by itself, see [`is_server`].
pub const OUTSIDE: &[u8] = b".server";

/// A Mac keeps these for itself on every volume, which would leave others with a mess. So nothing
/// with such a name is uploaded, nor is what is in a folder with such a name. Whoever creates it does not
/// notice. Files that are saved often start their life in one of these, before they are moved to where
/// they belong.
fn is_private(name: &[u8]) -> bool {
    // Attributes for which the volume has no place.
    name.starts_with(b"._") || matches!(name, b".DS_Store" | b".TemporaryItems" | b".apdisk")
}

/// Windows does not care about upper and lower case.
fn is_any(name: &[u8], names: &[&str]) -> bool {
    names.iter().any(|other| name.eq_ignore_ascii_case(other.as_bytes()))
}

pub fn is_server(name: &[u8]) -> bool {
    cfg!(unix) && name == OUTSIDE
}

/// A file that was deleted while still open goes by such a name on a Mac until it is closed.
pub fn is_deleted(name: &[u8]) -> bool {
    name.starts_with(b".nfs.")
}

/// On Linux, whoever copies something with such a name means it.
pub fn is_held_name(name: &[u8], is_mac: bool) -> bool {
    if cfg!(windows) {
        return is_any(name, &["desktop.ini", "Thumbs.db"]);
    }
    is_mac && (is_deleted(name) || is_private(name))
}

/// Whether what is there should be kept from the server, below the folder `root`.
pub fn is_held(path: &RemotePath, root: &RemotePath, is_mac: bool) -> bool {
    let above = if path.is_inside(root) { root.as_bytes().len() } else { 0 };
    let below = &path.as_bytes()[above..];
    below.split(|byte| *byte == b'/').any(|name| is_held_name(name, is_mac))
}

/// A name next to `path` that nobody gets to see, see [`is_temporary_name`](starport_core::is_temporary_name).
pub fn hidden(path: &RemotePath) -> Vec<u8> {
    let name = path.file_name().unwrap_or_default();
    let mut hidden = b".".to_vec();
    hidden.extend_from_slice(&name[..name.len().min(200)]);
    hidden.extend_from_slice(format!(".{:08x}.starport-backup", rand::random::<u32>()).as_bytes());
    hidden
}

/// Things that make no sense here. Without a place for it, there is no Trash, and Finder says so before
/// it deletes something. So do the file managers of Linux, which look for that place at the `top`.
pub fn is_unwanted(name: &[u8], is_top: bool, is_mac: bool) -> bool {
    if cfg!(windows) {
        return is_any(name, &["$RECYCLE.BIN", "RECYCLER", "System Volume Information"]);
    }
    match name {
        OUTSIDE => true,
        b".Trashes" | b".Spotlight-V100" | b".fseventsd" | b".DocumentRevisions-V100" => is_mac,
        b".Trash" => is_top && !is_mac,
        name => is_top && !is_mac && name.starts_with(b".Trash-"),
    }
}

/// Whether it may be worth asking the server again for something that was not there a moment ago. The
/// system looks for many things that never are.
pub fn is_worth_asking(name: &[u8]) -> bool {
    if cfg!(windows) {
        let pictures = ["folder.jpg", "folder.gif", "folder.png"];
        return !is_any(name, &["autorun.inf"]) && !is_any(name, &pictures);
    }
    !name.starts_with(b".") && !name.starts_with(b"Icon\r")
}

/// There are several ways to write an `ö`. Macs do not care, but servers do.
pub fn is_same(a: &[u8], b: &[u8]) -> bool {
    match (std::str::from_utf8(a), std::str::from_utf8(b)) {
        (Ok(a), Ok(b)) => a.nfc().eq(b.nfc()),
        _ => a == b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(windows)]
    fn knows_what_to_keep() {
        let root = RemotePath::from("/home/desktop.ini");
        for (path, expected) in [
            ("/home/desktop.ini/a", false),
            ("/home/desktop.ini/Desktop.ini", true),
            ("/home/desktop.ini/a/thumbs.db", true),
            ("/home/desktop.ini/.DS_Store", false),
            ("/home/desktop.ini/.nfs.2001.1234", false),
        ] {
            assert_eq!(is_held(&path.into(), &root, false), expected, "{path}");
        }
        assert!(is_unwanted(b"$Recycle.Bin", true, false));
        assert!(!is_unwanted(b".server", true, false));
        assert!(!is_unwanted(b".Trash-1000", true, false));
        assert!(!is_worth_asking(b"AutoRun.inf") && is_worth_asking(b".htaccess"));
    }

    #[test]
    #[cfg(unix)]
    fn knows_what_to_keep() {
        let root = RemotePath::from("/home/._me");
        for (path, expected) in [
            ("/home/._me", false),
            ("/home/._me/a", false),
            ("/home/._me/._a", true),
            ("/home/._me/.DS_Store", true),
            ("/home/._me/.htaccess", false),
            ("/home/._me/a/.TemporaryItems/b/c", true),
            ("/home/._me/.nfs.2001.1234", true),
            ("/etc/hosts", false),
            // Starts the same, but is somewhere else.
            ("/home/._me2/a", true),
        ] {
            assert_eq!(is_held(&path.into(), &root, true), expected, "{path}");
        }
        assert!(!is_held(&"/home/._me/._a".into(), &root, false));
        assert!(!is_held(&"/home/._me/.nfs.2001".into(), &root, false));
    }

    #[test]
    #[cfg(unix)]
    fn there_is_no_place_for_a_trash() {
        assert!(is_unwanted(b".Trashes", false, true) && !is_unwanted(b".Trash-1000", true, true));
        assert!(is_unwanted(b".Trash-1000", true, false) && is_unwanted(b".Trash", true, false));
        // Somebody copies a whole disk.
        assert!(!is_unwanted(b".Trash-1000", false, false));
    }

    #[test]
    fn what_is_hidden_is_recognized() {
        assert!(starport_core::is_temporary_name(&hidden(&"/a/b.txt".into())));
    }

    #[test]
    fn spelling_does_not_matter() {
        assert!(is_same("ö".as_bytes(), "o\u{308}".as_bytes()));
        assert!(!is_same(b"o", "ö".as_bytes()));
        assert!(is_same(b"\xff", b"\xff") && !is_same(b"\xff", b"\xfe"));
    }
}
