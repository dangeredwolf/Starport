use std::fmt;

/// An absolute or home-relative path on a server.
///
/// Held as bytes because servers are not obliged to use UTF-8: a file with an odd name must
/// still be openable, renamable and deletable.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RemotePath(Vec<u8>);

impl RemotePath {
    pub fn new(path: impl Into<Vec<u8>>) -> Self {
        let mut path = path.into();
        while path.len() > 1 && path.ends_with(b"/") {
            path.pop();
        }
        if path.is_empty() {
            path.push(b'.');
        }
        Self(path)
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn join(&self, name: impl AsRef<[u8]>) -> Self {
        let mut path = self.0.clone();
        if !path.ends_with(b"/") {
            path.push(b'/');
        }
        path.extend_from_slice(name.as_ref());
        Self::new(path)
    }

    /// The last component, or `None` for the root and for `.`/`..`.
    pub fn file_name(&self) -> Option<&[u8]> {
        let name = self.0.rsplit(|b| *b == b'/').next()?;
        (!matches!(name, b"" | b"." | b"..")).then_some(name)
    }

    pub fn parent(&self) -> Self {
        match self.0.iter().rposition(|b| *b == b'/') {
            Some(0) => Self::new("/"),
            Some(at) => Self::new(&self.0[..at]),
            None => Self::new("."),
        }
    }

    /// From the root down to this folder.
    pub fn ancestry(&self) -> Vec<Self> {
        let mut path = self.clone();
        let mut result = vec![path.clone()];
        while path.file_name().is_some() && path.parent() != path {
            path = path.parent();
            result.push(path.clone());
        }
        result.reverse();
        result
    }

    /// Whether it is this folder or somewhere in it.
    pub fn is_inside(&self, folder: &Self) -> bool {
        self == folder || self.rest_below(folder).is_some()
    }

    fn rest_below(&self, folder: &Self) -> Option<&[u8]> {
        let rest = self.0.strip_prefix(folder.0.as_slice())?;
        match folder.0.ends_with(b"/") {
            true => (!rest.is_empty()).then_some(rest),
            false => rest.strip_prefix(b"/"),
        }
    }

    /// What leads here from a folder further up.
    pub fn name_below(&self, folder: &Self) -> Option<&[u8]> {
        self.rest_below(folder)?.split(|b| *b == b'/').find(|name| !name.is_empty())
    }

    /// Where this is once `old` has become `new`, if that makes a difference.
    pub fn rebased(&self, old: &Self, new: &Self) -> Option<Self> {
        if self == old {
            return Some(new.clone());
        }
        old.file_name()?;
        self.rest_below(old).map(|rest| new.join(rest))
    }

    /// Resolves `.`, `..` and redundant slashes. Only for what somebody has typed, as servers may see
    /// this differently.
    pub fn normalized(&self) -> Self {
        let mut parts = Vec::new();
        for part in self.0.split(|b| *b == b'/') {
            match part {
                b"" | b"." => {}
                b".." => drop(parts.pop()),
                part => parts.push(part),
            }
        }
        let mut path = vec![b'/'];
        path.extend(parts.join(&b'/'));
        Self(path)
    }

    pub(crate) fn sibling(&self, name: impl AsRef<[u8]>) -> Self {
        match self.0.contains(&b'/') {
            true => self.parent().join(name),
            false => Self::new(name.as_ref()),
        }
    }
}

impl From<&str> for RemotePath {
    fn from(path: &str) -> Self {
        Self::new(path)
    }
}

impl fmt::Display for RemotePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&String::from_utf8_lossy(&self.0))
    }
}

impl fmt::Debug for RemotePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "\"{}\"", self.0.escape_ascii())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn components() {
        let path = RemotePath::from("/srv/www/index.html");
        assert_eq!(path.file_name(), Some(&b"index.html"[..]));
        assert_eq!(path.parent(), "/srv/www".into());
        assert_eq!(path.sibling("x"), "/srv/www/x".into());
        assert_eq!(RemotePath::from("/a").parent(), "/".into());
        assert_eq!(RemotePath::from("/").join("a"), "/a".into());
        assert_eq!(RemotePath::from("a").sibling("b"), "b".into());
        assert_eq!(RemotePath::from("/a/").file_name(), Some(&b"a"[..]));
        assert_eq!(RemotePath::from("/").file_name(), None);
    }

    #[test]
    fn relations() {
        let path = |text: &str| RemotePath::from(text);
        let above: Vec<_> = path("/srv/www/a").ancestry().iter().map(ToString::to_string).collect();
        assert_eq!(above, ["/", "/srv", "/srv/www", "/srv/www/a"]);
        assert!(path("/srv/www").is_inside(&path("/srv")) && path("/srv").is_inside(&path("/")));
        assert!(path("/").is_inside(&path("/")) && !path("/").is_inside(&path("/srv")));
        assert!(!path("/srv2").is_inside(&path("/srv")));
        assert_eq!(path("/srv/www/a").name_below(&path("/srv")), Some(&b"www"[..]));
        assert_eq!(path("/srv/www").name_below(&path("/")), Some(&b"srv"[..]));
        assert_eq!(path("/srv").name_below(&path("/srv")), None);
        assert_eq!(path("/a/b/c").rebased(&path("/a"), &path("/x")), Some(path("/x/b/c")));
        assert_eq!(path("/a").rebased(&path("/a"), &path("/x")), Some(path("/x")));
        assert_eq!(path("/ab").rebased(&path("/a"), &path("/x")), None);
        assert_eq!(path("/var/..").normalized(), path("/"));
        assert_eq!(path("/a/./b/../c/").normalized(), path("/a/c"));
    }

    #[test]
    fn keeps_names_that_are_not_utf8() {
        let path = RemotePath::from("/srv").join(b"caf\xe9");
        assert_eq!(path.file_name(), Some(&b"caf\xe9"[..]));
        assert_eq!(path.to_string(), "/srv/caf\u{fffd}");
    }
}
