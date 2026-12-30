use std::{io, path::Path};

use serde::{Deserialize, Serialize};
use starport_client::{Address, Jump, KnownServer, PinStore, Scheme as Kind, store};
use starport_core::RemotePath;
use uuid::Uuid;

/// How to reach a server, as entered by the user. Never contains secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedServer {
    pub id: Uuid,
    /// Shown instead of the host.
    #[serde(default)]
    pub name: String,
    pub kind: Kind,
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// For S3, the access key. For NFS, the number of a user.
    #[serde(default)]
    pub user: String,
    /// Where to start. Empty for the home folder, which for S3 is the list of buckets, and for SMB
    /// that of shares. For NFS it is where the shares are. For WebDAV it is the path in the address of
    /// the server.
    #[serde(default)]
    pub folder: String,
    /// Only for S3, and rarely needed there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// Only for SFTP: the file of the one key to log in with, instead of whatever SSH would use.
    #[serde(default, rename = "sshKey", skip_serializing_if = "Option::is_none")]
    pub ssh_key: Option<String>,
    /// The SSH servers to go through. If there are none, that is up to the SSH configuration.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub through: Vec<Jump>,
    /// The name of the icon that the user has chosen, which this version may not know.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// The name of the color of the icon, in the same way.
    #[serde(default, rename = "iconColor", skip_serializing_if = "Option::is_none")]
    pub icon_color: Option<String>,
    /// The user has to confirm that it is them before anything connects to it.
    #[serde(default, rename = "requiresPresence", skip_serializing_if = "std::ops::Not::not")]
    pub requires_presence: bool,
}

impl Default for SavedServer {
    fn default() -> Self {
        Self {
            id: Uuid::new_v4(),
            name: String::new(),
            kind: Kind::Sftp,
            host: String::new(),
            port: None,
            user: String::new(),
            folder: String::new(),
            region: None,
            ssh_key: None,
            through: vec![],
            icon: None,
            icon_color: None,
            requires_presence: false,
        }
    }
}

impl SavedServer {
    pub const AMAZON: &str = Address::AMAZON;

    pub fn title(&self) -> &str {
        if self.name.is_empty() { &self.host } else { &self.name }
    }

    /// The address, without what goes without saying.
    pub fn subtitle(&self) -> String {
        let port = self.port.map(|port| format!(":{port}")).unwrap_or_default();
        match self.user.as_str() {
            "" => format!("{}{port}", self.host),
            user => format!("{user}@{}{port}", self.host),
        }
    }

    /// The saved servers on the way there are only mentioned, see [`Address::routed`].
    pub fn address(&self) -> Address {
        let Self { kind, host, port, user, region, folder, ssh_key, through, .. } = self.clone();
        // It may have been another kind of server before.
        let jumps = if kind.can_jump() { through } else { vec![] };
        Address { scheme: kind, host, port, user, region, folder, ssh_key, jumps }
    }

    pub(crate) fn known(&self) -> KnownServer {
        KnownServer {
            id: self.id.to_string(),
            title: self.title().into(),
            address: self.address(),
            requires_presence: self.requires_presence,
        }
    }

    /// Whether anybody could connect without confirming that it is them if this was replaced, or removed if there
    /// is nothing to replace it with.
    pub(crate) fn loses_guard(&self, replacement: Option<&Self>) -> bool {
        self.requires_presence
            && !replacement
                .is_some_and(|other| other.requires_presence && other.is_same_connection(self))
    }

    /// Whether both lead to the same place, whatever they are called and wherever they start.
    pub fn is_same_connection(&self, other: &Self) -> bool {
        self.address().is_same_connection(&other.address())
    }

    /// The folder that somebody means who types this in `current`. S3 has no folders, so there `..` and
    /// the like are names like any other.
    pub fn typed_folder(&self, typed: &str, current: &RemotePath) -> RemotePath {
        let folder = match typed.starts_with('/') {
            true => typed.into(),
            false => current.join(typed),
        };
        if self.kind.is_s3() { folder } else { folder.normalized() }
    }

    /// Whether there is enough here to connect with.
    pub fn is_complete(&self) -> bool {
        self.address().is_complete()
    }

    pub(crate) fn at(&self, address: Address) -> Self {
        let Address { scheme: kind, host, port, user, region, folder, ssh_key, jumps } = address;
        Self {
            id: self.id,
            name: self.name.clone(),
            kind,
            host,
            port,
            user,
            folder,
            region,
            ssh_key,
            through: jumps,
            icon: self.icon.clone(),
            icon_color: self.icon_color.clone(),
            requires_presence: self.requires_presence,
        }
    }

    /// See [`Address::pasted`].
    pub fn pasted(&self, text: &str) -> Option<Self> {
        self.address().pasted(text).map(|address| self.at(address))
    }
}

/// The servers in the sidebar, and the folders that are pinned below them.
pub struct ServerList {
    servers: Vec<SavedServer>,
    pins: PinStore,
    folder: std::path::PathBuf,
}

const NAME: &str = "Servers";

impl ServerList {
    pub fn load(folder: &Path) -> Self {
        Self {
            servers: store::load(folder, NAME),
            pins: PinStore::open(folder),
            folder: folder.into(),
        }
    }

    pub fn all(&self) -> &[SavedServer] {
        &self.servers
    }

    pub fn save(&mut self, server: SavedServer) -> io::Result<()> {
        let mut updated = self.servers.clone();
        match updated.iter_mut().find(|other| other.id == server.id) {
            Some(existing) => *existing = server,
            None => updated.push(server),
        }
        self.write(updated)
    }

    /// All of them, or none if that fails.
    pub fn add(&mut self, servers: impl IntoIterator<Item = SavedServer>) -> io::Result<()> {
        self.write(self.servers.iter().cloned().chain(servers).collect())
    }

    pub fn remove(&mut self, id: Uuid) -> io::Result<()> {
        self.write(self.servers.iter().filter(|server| server.id != id).cloned().collect())?;
        self.pins.forget(&id.to_string());
        Ok(())
    }

    /// To the place that another server has now. Returns whether that makes a difference.
    pub fn move_to(&mut self, id: Uuid, index: usize) -> io::Result<bool> {
        let Some(old) = self.servers.iter().position(|server| server.id == id) else {
            return Ok(false);
        };
        let index = index.min(self.servers.len() - 1);
        if index == old {
            return Ok(false);
        }
        let mut updated = self.servers.clone();
        let server = updated.remove(old);
        updated.insert(index, server);
        self.write(updated)?;
        Ok(true)
    }

    pub fn pinned(&self, id: Uuid) -> Vec<RemotePath> {
        self.pins.folders(&id.to_string())
    }

    /// Also saves the server if it was only in use for now, or there would be nothing to pin it to.
    pub fn pin(&mut self, server: &SavedServer, path: &RemotePath) -> io::Result<()> {
        if self.servers.iter().all(|saved| saved.id != server.id) {
            self.save(server.clone())?;
        }
        self.pins.pin(&server.id.to_string(), path);
        Ok(())
    }

    pub fn unpin(&self, id: Uuid, path: &RemotePath) {
        self.pins.unpin(&id.to_string(), path);
    }

    /// Something was moved on `server`, which may be in the list under several names. Returns whether that
    /// makes a difference to anything that is pinned.
    pub fn moved(
        &self,
        server: &SavedServer,
        old: &RemotePath,
        new: &RemotePath,
        is_folder: bool,
    ) -> bool {
        // On S3, there may be a folder with the same name as a file, which stays where it is.
        if !is_folder && server.kind.is_s3() {
            return false;
        }
        let mut changed = false;
        for same in self.servers.iter().filter(|other| other.is_same_connection(server)) {
            changed |= self.pins.moved(&same.id.to_string(), old, new);
        }
        changed
    }

    fn write(&mut self, updated: Vec<SavedServer>) -> io::Result<()> {
        store::save(&self.folder, NAME, &updated)?;
        self.servers = updated;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_servers() {
        let folder = tempfile::tempdir().unwrap();
        let mut list = ServerList::load(folder.path());
        let mut server = SavedServer { host: "example.com".into(), ..Default::default() };
        list.save(server.clone()).unwrap();
        server.name = "Example".into();
        list.save(server.clone()).unwrap();
        list.save(SavedServer { host: "other".into(), ..Default::default() }).unwrap();
        let mut list = ServerList::load(folder.path());
        assert_eq!(list.all().len(), 2);
        assert_eq!(list.all()[0], server);
        list.remove(server.id).unwrap();
        assert_eq!(ServerList::load(folder.path()).all()[0].host, "other");
    }

    #[test]
    fn rearranges_servers() {
        let folder = tempfile::tempdir().unwrap();
        let mut list = ServerList::load(folder.path());
        let servers =
            ["a", "b", "c"].map(|host| SavedServer { host: host.into(), ..Default::default() });
        list.add(servers.clone()).unwrap();
        let id = servers[0].id;
        for (index, changes, expected) in
            [(1, true, "bac"), (2, true, "bca"), (9, false, "bca"), (0, true, "abc")]
        {
            assert_eq!(list.move_to(id, index).unwrap(), changes);
            let saved = ServerList::load(folder.path());
            assert_eq!(saved.all(), list.all());
            let hosts: String = saved.all().iter().map(|server| server.host.as_str()).collect();
            assert_eq!(hosts, expected);
        }
        assert!(!list.move_to(Uuid::new_v4(), 0).unwrap(), "one that is not saved has no place");
    }

    #[test]
    fn understands_typed_folders() {
        let folder = |kind, typed: &str| {
            let server = SavedServer { kind, ..Default::default() };
            server.typed_folder(typed, &"/var/www".into()).to_string()
        };
        for (typed, expected) in [
            ("html", "/var/www/html"),
            ("..", "/var"),
            ("../../etc/", "/etc"),
            ("../../..", "/"),
            (".", "/var/www"),
            ("/var/www/..", "/var"),
            ("/var//www", "/var/www"),
        ] {
            assert_eq!(folder(Kind::Sftp, typed), expected, "{typed}");
        }
        assert_eq!(folder(Kind::S3, "a//b/"), "/var/www/a//b");
        assert_eq!(folder(Kind::S3, "/bucket/../a"), "/bucket/../a");
    }

    #[test]
    fn pins_folders() {
        let folder = tempfile::tempdir().unwrap();
        let mut list = ServerList::load(folder.path());
        let server = SavedServer { host: "example.com".into(), ..Default::default() };
        let twin = SavedServer { id: Uuid::new_v4(), folder: "/srv".into(), ..server.clone() };
        list.pin(&server, &"/srv/www".into()).unwrap();
        assert_eq!(list.all(), std::slice::from_ref(&server), "it was not in the list before");
        list.pin(&twin, &"/srv/www/blog".into()).unwrap();
        assert!(list.moved(&server, &"/srv/www".into(), &"/srv/web".into(), true));

        let mut list = ServerList::load(folder.path());
        assert_eq!(list.pinned(server.id), ["/srv/web".into()]);
        assert_eq!(list.pinned(twin.id), ["/srv/web/blog".into()]);
        list.unpin(twin.id, &"/srv/web/blog".into());
        assert_eq!(list.pinned(twin.id), []);
        list.remove(server.id).unwrap();
        assert_eq!(ServerList::load(folder.path()).pinned(server.id), []);
    }

    #[test]
    fn pins_do_not_follow_files_of_the_same_name() {
        let folder = tempfile::tempdir().unwrap();
        let (old, new) = ("/bucket/photos".into(), "/bucket/new".into());
        for (kind, is_folder, follows) in
            [(Kind::S3, false, false), (Kind::S3, true, true), (Kind::Sftp, false, true)]
        {
            let mut list = ServerList::load(&folder.path().join(format!("{kind:?} {is_folder}")));
            let host = "example.com".into();
            let server = SavedServer { kind, host, ..Default::default() };
            list.pin(&server, &old).unwrap();
            assert_eq!(list.moved(&server, &old, &new, is_folder), follows, "{kind:?}");
            let place = if follows { &new } else { &old };
            assert_eq!(list.pinned(server.id), std::slice::from_ref(place));
        }
    }

    #[test]
    fn keeps_the_way_there() {
        let folder = tempfile::tempdir().unwrap();
        let bastion = SavedServer { host: "bastion".into(), ..Default::default() };
        let entered = Jump { host: "gate".into(), user: "me".into(), ..Jump::default() };
        let through = vec![entered, Jump::saved(bastion.id.to_string())];
        let inner = SavedServer { host: "db".into(), through, ..Default::default() };
        let mut list = ServerList::load(folder.path());
        list.save(bastion).unwrap();
        list.save(inner.clone()).unwrap();
        assert_eq!(ServerList::load(folder.path()).all()[1], inner);
        // Older versions do not have to put up with anything they do not know, unless there is a reason.
        let text = std::fs::read_to_string(folder.path().join("Servers.json")).unwrap();
        assert_eq!(text.matches("through").count(), 1);
        let nfs = SavedServer { kind: Kind::Nfs, ..inner };
        assert!(nfs.address().jumps.is_empty());
    }

    /// So that a list can be taken from one computer to the other.
    #[test]
    fn reads_what_the_mac_app_writes() {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(
            folder.path().join("Servers.json"),
            r#"[{"folder":"","host":"example.com","id":"0B0B1B8E-3C5B-4E0F-9E43-5B8D7E6A1C11",
                "kind":"ftp-implicit-tls","name":"","port":991,"user":"me"},
                {"folder":"","host":"example.com","id":"0B0B1B8E-3C5B-4E0F-9E43-5B8D7E6A1C12",
                "kind":"sftp","name":"","sshKey":"~/.ssh/work","user":"me"}]"#,
        )
        .unwrap();
        let list = ServerList::load(folder.path());
        assert_eq!(list.all()[0].kind, Kind::FtpImplicitTls);
        assert_eq!(list.all()[0].subtitle(), "me@example.com:991");
        assert_eq!(list.all()[0].ssh_key, None);
        assert_eq!(list.all()[1].address().ssh_key.as_deref(), Some("~/.ssh/work"));
    }

    #[test]
    fn keeps_icons() {
        let folder = tempfile::tempdir().unwrap();
        let mut list = ServerList::load(folder.path());
        let mut server = SavedServer { host: "example.com".into(), ..Default::default() };
        list.save(server.clone()).unwrap();
        let read = || std::fs::read_to_string(folder.path().join("Servers.json")).unwrap();
        assert!(!read().contains("icon"));
        // Newer versions may have others, and those stay as well.
        server.icon = Some("spaceship".into());
        server.icon_color = Some("ultraviolet".into());
        list.save(server.clone()).unwrap();
        assert!(read().contains("\"iconColor\""));
        assert_eq!(ServerList::load(folder.path()).all(), std::slice::from_ref(&server));
        let pasted = server.pasted("sftp://me@example.org").unwrap();
        assert_eq!((pasted.icon, pasted.icon_color), (server.icon, server.icon_color));
    }

    #[test]
    fn does_not_destroy_what_it_cannot_read() {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("Servers.json"), "[{\"host\": oops").unwrap();
        let mut list = ServerList::load(folder.path());
        assert!(list.all().is_empty());
        list.save(SavedServer { host: "new".into(), ..Default::default() }).unwrap();
        let damaged = std::fs::read_to_string(folder.path().join("Servers (damaged).json"));
        assert_eq!(damaged.unwrap(), "[{\"host\": oops");
    }
}
