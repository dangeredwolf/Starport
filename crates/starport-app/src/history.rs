use starport_core::RemotePath;
use uuid::Uuid;

use crate::SavedServer;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Location {
    pub server: SavedServer,
    /// Unknown until connected, if the server decides where to start.
    pub folder: Option<RemotePath>,
}

#[derive(Debug, Clone, Default)]
pub struct History {
    current: Option<Location>,
    back: Vec<Location>,
    forward: Vec<Location>,
}

const LIMIT: usize = 100;

impl History {
    pub fn current(&self) -> Option<&Location> {
        self.current.as_ref()
    }

    pub fn folder(&self) -> Option<&RemotePath> {
        self.current.as_ref()?.folder.as_ref()
    }

    pub fn can_go_back(&self) -> bool {
        !self.back.is_empty()
    }

    pub fn can_go_forward(&self) -> bool {
        !self.forward.is_empty()
    }

    pub fn can_go_up(&self) -> bool {
        self.folder().is_some_and(|folder| folder.file_name().is_some())
    }

    pub fn visit(&mut self, place: Location) {
        if let Some(current) = self.current.replace(place) {
            self.back.push(current);
            if self.back.len() > LIMIT {
                self.back.remove(0);
            }
        }
        self.forward.clear();
    }

    /// The server has said where it starts.
    pub fn arrived(&mut self, folder: RemotePath) {
        if let Some(current) = &mut self.current {
            current.folder = Some(folder);
        }
    }

    /// Returns the name of what was just left, if it is in the folder that this leads to.
    pub fn go_back(&mut self) -> Option<Vec<u8>> {
        let left = self.current.replace(self.back.pop()?)?;
        let name = self.name_of_child(&left);
        self.forward.push(left);
        name
    }

    /// Like [`go_back`](Self::go_back).
    pub fn go_forward(&mut self) -> Option<Vec<u8>> {
        let left = self.current.replace(self.forward.pop()?)?;
        let name = self.name_of_child(&left);
        self.back.push(left);
        name
    }

    /// Something was moved, by our own doing. What was inside has moved along.
    pub fn moved(&mut self, server: Uuid, old: &RemotePath, new: &RemotePath) {
        let all = self.back.iter_mut().chain(&mut self.current).chain(&mut self.forward);
        for place in all.filter(|place| place.server.id == server) {
            if let Some(moved) = place.folder.as_ref().and_then(|folder| folder.rebased(old, new)) {
                place.folder = Some(moved);
            }
        }
    }

    fn name_of_child(&self, left: &Location) -> Option<Vec<u8>> {
        let current = self.current.as_ref()?;
        if current.server.id != left.server.id {
            return None;
        }
        left.folder.as_ref()?.name_below(current.folder.as_ref()?).map(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(server: u128, folder: &str) -> Location {
        let server = SavedServer { id: Uuid::from_u128(server), ..Default::default() };
        Location { server, folder: Some(folder.into()) }
    }

    #[test]
    fn going_back_selects_what_was_left() {
        let mut history = History::default();
        assert!(!history.can_go_back() && !history.can_go_up());
        history.visit(at(1, "/srv"));
        history.visit(at(1, "/srv/www/blog"));
        assert_eq!(history.go_back(), Some(b"www".to_vec()));
        assert_eq!(history.folder(), Some(&"/srv".into()));
        // Into something is no way out of anything.
        assert_eq!(history.go_forward(), None);
        assert_eq!(history.folder(), Some(&"/srv/www/blog".into()));

        history.go_back();
        history.visit(at(1, "/srvother"));
        assert!(!history.can_go_forward(), "a new way replaces the old one");
        assert_eq!(history.go_back(), None, "similar names are not enough");
        assert_eq!(history.go_back(), None);
        assert_eq!(history.folder(), Some(&"/srv".into()), "there was nothing before that");
    }

    #[test]
    fn other_servers_have_other_folders() {
        let mut history = History::default();
        history.visit(at(1, "/srv"));
        history.visit(at(2, "/srv/www"));
        history.moved(Uuid::from_u128(2), &"/srv".into(), &"/new".into());
        assert_eq!(history.folder(), Some(&"/new/www".into()));
        assert_eq!(history.go_back(), None);
        assert_eq!(history.folder(), Some(&"/srv".into()));
    }

    #[test]
    fn forgets_the_distant_past() {
        let mut history = History::default();
        for n in 0..=LIMIT + 5 {
            history.visit(at(1, &format!("/{n}")));
        }
        assert_eq!(history.back.len(), LIMIT);
        assert_eq!(history.back[0], at(1, "/5"));
    }
}
