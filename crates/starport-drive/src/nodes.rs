//! Files as the system knows them: by a number that stays the same when they are renamed.

use std::collections::HashMap;

use starport_core::RemotePath;

pub type NodeId = u64;

/// Numbers below this are not for files. In listings they stand for `.` and `..`.
pub const ROOT: NodeId = 3;
/// The top folder of the server, which goes by the name of [`OUTSIDE`](crate::names::OUTSIDE).
pub const SERVER: NodeId = 4;
/// Holds open files that were unlinked or replaced, outside any visible folder.
pub const DETACHED: NodeId = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Folder,
    Link,
}

struct Node {
    parent: NodeId,
    name: Vec<u8>,
    kind: Kind,
    children: HashMap<Vec<u8>, NodeId>,
    /// Which one of all [`moves`](Nodes::moves) was the last of this one. What is in it has its own.
    moved: u64,
}

impl Node {
    fn new(parent: NodeId, name: &[u8], kind: Kind) -> Self {
        Self { parent, name: name.into(), kind, children: HashMap::new(), moved: 0 }
    }
}

/// Everything that the system may still refer to. Numbers are never used again.
pub struct Nodes {
    all: HashMap<NodeId, Node>,
    last: NodeId,
    /// Counts whenever something gets another path.
    moves: u64,
    root: RemotePath,
}

impl Nodes {
    pub fn new(root: RemotePath) -> Self {
        let node = |parent| Node::new(parent, b"", Kind::Folder);
        Self {
            all: HashMap::from([
                (ROOT, node(ROOT)),
                (SERVER, node(ROOT)),
                (DETACHED, node(DETACHED)),
            ]),
            last: DETACHED,
            moves: 0,
            root,
        }
    }

    /// Where it is on the server. `None` if it is no longer there.
    pub fn path(&self, id: NodeId) -> Option<RemotePath> {
        let mut names = Vec::new();
        let mut at = id;
        while !matches!(at, ROOT | SERVER | DETACHED) {
            let node = self.all.get(&at)?;
            names.push(&node.name);
            at = node.parent;
        }
        let top = match at {
            ROOT => self.root.clone(),
            SERVER => "/".into(),
            _ => RemotePath::new(b"\0"),
        };
        Some(names.into_iter().rev().fold(top, |path, name| path.join(name)))
    }

    /// Tells apart whether it has stayed where it is or came back, when something else may have been there
    /// for a while. This is different after it was moved, or a folder that it is in. `None` if it is gone.
    pub fn moved(&self, id: NodeId) -> Option<u64> {
        let (mut at, mut moved) = (id, 0);
        while !matches!(at, ROOT | SERVER | DETACHED) {
            let node = self.all.get(&at)?;
            moved = moved.max(node.moved);
            at = node.parent;
        }
        Some(moved)
    }

    /// The number of something below the root.
    #[cfg(windows)]
    pub fn find(&self, path: &RemotePath) -> Option<NodeId> {
        let below = path.as_bytes().strip_prefix(self.root.as_bytes())?;
        let mut names = below.split(|byte| *byte == b'/').filter(|name| !name.is_empty());
        path.is_inside(&self.root).then_some(())?;
        names.try_fold(ROOT, |at, name| self.all.get(&at)?.children.get(name).copied())
    }

    pub fn parent(&self, id: NodeId) -> Option<NodeId> {
        self.all.get(&id).map(|node| node.parent)
    }

    /// Which of the two trees it is in, and how many folders above it are.
    pub fn depth(&self, id: NodeId) -> Option<(NodeId, usize)> {
        let (mut at, mut depth) = (id, 0);
        while !matches!(at, ROOT | SERVER | DETACHED) {
            at = self.all.get(&at)?.parent;
            depth += 1;
        }
        Some((at, depth))
    }

    /// The number of something that is already known to be there.
    pub fn child_id(&self, folder: NodeId, name: &[u8]) -> Option<NodeId> {
        self.all.get(&folder)?.children.get(name).copied()
    }

    /// Moves a node out of its folder into [`DETACHED`] while keeping its number valid.
    pub fn detach(&mut self, folder: NodeId, name: &[u8]) -> Option<NodeId> {
        let id = self.all.get_mut(&folder)?.children.remove(name)?;
        let key = id.to_string().into_bytes();
        self.all.get_mut(&DETACHED)?.children.insert(key.clone(), id);
        self.moves += 1;
        if let Some(node) = self.all.get_mut(&id) {
            (node.parent, node.name, node.moved) = (DETACHED, key, self.moves);
        }
        Some(id)
    }

    #[cfg(target_os = "linux")]
    pub fn is_detached(&self, id: NodeId) -> bool {
        self.all.get(&id).is_some_and(|node| node.parent == DETACHED)
    }

    #[cfg(target_os = "linux")]
    pub fn detached(&self) -> Vec<NodeId> {
        self.all.get(&DETACHED).map_or(Vec::new(), |node| node.children.values().copied().collect())
    }

    /// The number of something that is there.
    pub fn child(&mut self, folder: NodeId, name: &[u8], kind: Kind) -> Option<NodeId> {
        if let Some(id) = self.all.get(&folder)?.children.get(name).copied() {
            // A folder where there was a file is not the same thing, whatever it is called.
            if self.all[&id].kind == kind {
                return Some(id);
            }
            self.remove(folder, name);
        }
        self.last += 1;
        self.all.insert(self.last, Node::new(folder, name, kind));
        self.all.get_mut(&folder)?.children.insert(name.into(), self.last);
        Some(self.last)
    }

    /// Forgets it, along with everything in it.
    pub fn remove(&mut self, folder: NodeId, name: &[u8]) {
        let id = self.all.get_mut(&folder).and_then(|node| node.children.remove(name));
        let mut gone: Vec<_> = id.into_iter().collect();
        while let Some(id) = gone.pop() {
            if let Some(node) = self.all.remove(&id) {
                gone.extend(node.children.into_values());
            }
        }
    }

    /// What was at `to` is gone.
    pub fn rename(&mut self, from: (NodeId, &[u8]), to: (NodeId, &[u8])) {
        if from == to {
            return;
        }
        self.remove(to.0, to.1);
        let Some(id) = self.all.get_mut(&from.0).and_then(|node| node.children.remove(from.1))
        else {
            return;
        };
        match self.all.get_mut(&to.0) {
            Some(folder) => folder.children.insert(to.1.into(), id),
            None => return,
        };
        self.moves += 1;
        if let Some(node) = self.all.get_mut(&id) {
            (node.parent, node.name, node.moved) = (to.0, to.1.into(), self.moves);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_outlive_names() {
        let mut nodes = Nodes::new("/home/me".into());
        let folder = nodes.child(ROOT, b"a", Kind::Folder).unwrap();
        let file = nodes.child(folder, b"b", Kind::File).unwrap();
        assert_eq!(nodes.child(folder, b"b", Kind::File), Some(file));
        assert_eq!(nodes.path(file), Some("/home/me/a/b".into()));
        assert_eq!(nodes.depth(file), Some((ROOT, 2)));
        #[cfg(windows)]
        {
            assert_eq!(nodes.find(&"/home/me/a/b".into()), Some(file));
            assert_eq!(nodes.find(&"/home/me".into()), Some(ROOT));
            assert_eq!(nodes.find(&"/home/meadow".into()), None);
        }

        let other = nodes.child(ROOT, b"c", Kind::File).unwrap();
        nodes.rename((ROOT, b"a"), (ROOT, b"c"));
        assert_eq!(nodes.path(file), Some("/home/me/c/b".into()));
        assert_eq!(nodes.path(other), None, "it was replaced");

        let changed = nodes.child(folder, b"b", Kind::Folder).unwrap();
        assert_ne!(changed, file);
        nodes.remove(ROOT, b"c");
        assert_eq!((nodes.path(folder), nodes.path(changed)), (None, None));
        assert_eq!(nodes.child(folder, b"x", Kind::File), None);
    }

    #[test]
    fn coming_back_is_not_the_same_as_staying() {
        let mut nodes = Nodes::new("/home/me".into());
        let folder = nodes.child(ROOT, b"a", Kind::Folder).unwrap();
        let file = nodes.child(folder, b"b", Kind::File).unwrap();
        let other = nodes.child(ROOT, b"c", Kind::File).unwrap();
        let (path, before) = (nodes.path(file), nodes.moved(file));
        nodes.rename((ROOT, b"c"), (ROOT, b"d"));
        assert_eq!(nodes.moved(file), before, "that was something else");

        nodes.rename((folder, b"b"), (ROOT, b"b"));
        nodes.rename((ROOT, b"b"), (folder, b"b"));
        let after = nodes.moved(file);
        assert!(nodes.path(file) == path && after != before);
        nodes.rename((ROOT, b"a"), (ROOT, b"x"));
        nodes.rename((ROOT, b"x"), (ROOT, b"a"));
        assert!(nodes.path(file) == path && nodes.moved(file) != after);

        let before = nodes.moved(other);
        nodes.detach(ROOT, b"d");
        assert!(nodes.moved(other).is_some_and(|moved| Some(moved) != before));
        nodes.remove(ROOT, b"a");
        assert_eq!(nodes.moved(file), None);
    }

    #[test]
    fn there_is_a_way_to_everything_else() {
        let mut nodes = Nodes::new("/home/me".into());
        let etc = nodes.child(SERVER, b"etc", Kind::Folder).unwrap();
        assert_eq!(nodes.path(etc), Some("/etc".into()));
        assert_eq!(nodes.path(SERVER), Some("/".into()));
        assert_eq!(nodes.depth(etc), Some((SERVER, 1)));
    }
}
