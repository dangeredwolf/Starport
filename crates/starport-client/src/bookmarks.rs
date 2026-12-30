//! Servers that the user has saved in other apps: Cyberduck, Mountain Duck, FileZilla, Transmit and WinSCP.
//!
//! Passwords are left where they are. Connecting asks for them, like for any other new server.

mod cyberduck;
mod filezilla;
mod transmit;
mod winscp;

use std::{
    collections::BTreeSet,
    env, fs, io,
    path::{Path, PathBuf},
};

use starport_core::{Error, ErrorKind, Result};
use starport_text::{plural, text};

use crate::{Address, Jump, Scheme};

/// A server in the list of another app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bookmark {
    /// What the other app is called.
    pub app: &'static str,
    /// Empty if the user gave it none.
    pub name: String,
    /// Where it is in the other app, which only matters if there are several of that name.
    group: String,
    pub address: Address,
}

#[derive(Debug, Clone, Default)]
pub struct Bookmarks {
    pub found: Vec<Bookmark>,
    /// How many are in our own list already.
    known: usize,
    /// The names of those that lead to something we cannot connect to.
    skipped: Vec<String>,
    problems: Vec<String>,
    /// What macOS keeps from us until the user chooses it.
    pub blocked: Vec<BlockedFolder>,
}

/// A folder with the bookmarks of another app that we may not read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockedFolder {
    /// What the other app is called.
    pub app: &'static str,
    pub folder: PathBuf,
}

impl Bookmark {
    pub fn title(&self) -> &str {
        if self.name.is_empty() { &self.address.host } else { &self.name }
    }

    /// Where it is from and where it leads.
    pub fn detail(&self) -> String {
        let (app, address) = (self.app, self.address.text());
        match self.address.scheme {
            // It has no other kind, so there is nothing to tell it from.
            Scheme::Nfs => format!("{app} · {address}"),
            // Addresses do not say so.
            scheme if scheme.is_risky() => text!("{app} · {address} · Not encrypted"),
            _ => format!("{app} · {address}"),
        }
    }

    fn is_same(&self, other: &Address) -> bool {
        self.address.is_same_connection(other) && self.address.folder == other.folder
    }
}

impl Bookmarks {
    fn add(&mut self, entry: Entry) {
        let Entry { app, name, group, scheme, mut host, port, user, folder, key, jumps } = entry;
        let (name, group) = (name.trim().to_owned(), group.trim().to_owned());
        host = host.trim().to_owned();
        if let Some(inside) = host.strip_prefix('[').and_then(|host| host.strip_suffix(']')) {
            host = inside.to_owned();
        }
        let title = if name.is_empty() { host.clone() } else { name.clone() };
        let Some(scheme) = scheme else { return self.skipped.push(title) };
        if host.is_empty() && scheme == Scheme::S3 {
            host = Address::AMAZON.into();
        }
        let is_anonymous = scheme != Scheme::Sftp && user == "anonymous";
        let address = Address {
            scheme,
            host,
            port: port.filter(|port| *port != 0 && *port != scheme.default_port()),
            user: if is_anonymous { String::new() } else { user },
            region: None,
            folder: start_folder(scheme, &folder),
            ssh_key: key.filter(|_| scheme == Scheme::Sftp).and_then(|key| usable_key(&key)),
            jumps: if scheme.can_jump() { jumps } else { vec![] },
        };
        // Without the way there, it would seem as if there was nothing on it.
        let is_complete =
            address.is_complete() && address.jumps.iter().all(|jump| !jump.host.is_empty());
        if is_complete {
            self.found.push(Bookmark { app, name, group, address });
        } else {
            self.skipped.push(title);
        }
    }

    fn merge(&mut self, other: Self) {
        self.found.extend(other.found);
        self.known += other.known;
        self.skipped.extend(other.skipped);
        self.problems.extend(other.problems);
        self.blocked.extend(other.blocked);
    }

    /// Adds what is in property lists. One that is damaged is no reason to go without the others.
    fn add_plists(&mut self, files: Vec<PathBuf>) -> io::Result<()> {
        for file in files {
            match read_plist(&fs::read(&file)?) {
                Ok(found) => self.merge(found.unwrap_or_default()),
                Err(error) => {
                    tracing::warn!(file = %file.display(), %error, "cannot read a bookmark");
                    let name = file.file_name().unwrap_or_default();
                    self.skipped.push(name.to_string_lossy().into_owned());
                }
            }
        }
        Ok(())
    }

    /// Adds what was in a folder of an app, unless macOS protects that from other apps.
    fn add_folder(
        &mut self,
        app: &'static str,
        folder: PathBuf,
        found: io::Result<Self>,
    ) -> io::Result<()> {
        match found {
            Ok(found) => self.merge(found),
            Err(error)
                if cfg!(target_os = "macos") && error.kind() == io::ErrorKind::PermissionDenied =>
            {
                tracing::warn!(folder = %folder.display(), %error, "may not read bookmarks");
                self.blocked.push(BlockedFolder { app, folder });
            }
            Err(error) => return Err(error),
        }
        Ok(())
    }

    /// Leaves out what is in our own list, and what is there more than once.
    fn without(mut self, known: &[Address]) -> Self {
        let before = self.found.len();
        self.found.retain(|bookmark| !known.iter().any(|address| bookmark.is_same(address)));
        self.known += before - self.found.len();
        let mut found: Vec<Bookmark> = Vec::new();
        for bookmark in std::mem::take(&mut self.found) {
            let is_same =
                |other: &Bookmark| other.name == bookmark.name && other.is_same(&bookmark.address);
            if !found.iter().any(is_same) {
                found.push(bookmark);
            }
        }
        // Our list has no folders, so without theirs nobody could tell these apart.
        let mut seen = BTreeSet::new();
        let twice: BTreeSet<_> = found
            .iter()
            .filter(|bookmark| !seen.insert(bookmark.title().to_owned()))
            .map(|bookmark| bookmark.title().to_owned())
            .collect();
        for bookmark in &mut found {
            if !bookmark.group.is_empty() && twice.contains(bookmark.title()) {
                bookmark.name = format!("{} ({})", bookmark.title(), bookmark.group);
            }
        }
        self.found = found;
        self
    }

    /// What the user should know about those that are not in `found`. Empty if there is nothing to say.
    pub fn note(&self) -> String {
        let mut lines = Vec::new();
        let count = self.known;
        if count > 0 {
            lines.push(plural!(
                count,
                "{count} bookmark is already in your list of servers.",
                "{count} bookmarks are already in your list of servers."
            ));
        }
        if !self.skipped.is_empty() {
            let (count, names) = (self.skipped.len(), self.skipped.join(", "));
            lines.push(plural!(
                count,
                "Starport cannot connect to {count} bookmark: {names}",
                "Starport cannot connect to {count} bookmarks: {names}"
            ));
        }
        lines.extend(self.problems.iter().cloned());
        lines.join("\n")
    }
}

/// A bookmark as another app describes it.
#[derive(Debug, Default)]
struct Entry {
    app: &'static str,
    name: String,
    group: String,
    /// `None` for what we do not support.
    scheme: Option<Scheme>,
    host: String,
    port: Option<u16>,
    user: String,
    folder: String,
    key: Option<String>,
    jumps: Vec<Jump>,
}

fn start_folder(scheme: Scheme, folder: &str) -> String {
    let folder = folder.trim();
    if scheme.has_top_list() {
        return folder.trim_matches('/').into();
    }
    if scheme.is_webdav() {
        return if folder == "/" { String::new() } else { folder.into() };
    }
    match folder.strip_prefix('~') {
        Some("") => String::new(),
        Some(rest) if rest.starts_with('/') => rest.trim_start_matches('/').into(),
        _ => folder.into(),
    }
}

/// With a key that is not there, no other would be tried, so the login could only fail. The bookmarks may be
/// from another computer.
fn usable_key(key: &str) -> Option<String> {
    let key = key.trim();
    let file = match key.strip_prefix("~/") {
        Some(rest) => env::home_dir()?.join(rest),
        None => PathBuf::from(key),
    };
    // A filesystem probe of a UNC or device path can initiate network authentication.
    #[cfg(windows)]
    if !matches!(file.components().next(), Some(std::path::Component::Prefix(prefix))
        if matches!(prefix.kind(), std::path::Prefix::Disk(_)))
    {
        return None;
    }
    (file.is_absolute() && file.is_file()).then(|| key.to_owned())
}

/// The bookmarks of all apps on this computer, except for those that are in `known`. This reads files, so it can
/// take a moment.
pub fn find_bookmarks(known: &[Address]) -> Bookmarks {
    let mut all = Bookmarks::default();
    for (app, found) in [
        (cyberduck::APP, cyberduck::find()),
        (filezilla::APP, filezilla::find()),
        (transmit::APP, transmit::find()),
        (winscp::APP, winscp::find()),
    ] {
        match found {
            Ok(found) => all.merge(found),
            Err(error) => {
                all.problems.push(text!("The bookmarks of {app} could not be read: {error}"));
            }
        }
    }
    all.without(known)
}

/// Those in files or folders that the user has chosen. These may be from another computer.
pub fn read_bookmarks(files: &[PathBuf], known: &[Address]) -> Result<Bookmarks> {
    let mut all = Bookmarks::default();
    for file in files {
        let name = file.file_name().unwrap_or(file.as_os_str()).to_string_lossy();
        let found = if file.is_dir() {
            read_folder(file)
        } else {
            fs::read(file).and_then(|content| read(&content))
        };
        let found = found
            .map_err(|error| Error::new(ErrorKind::InvalidInput, format!("{name}: {error}")))?;
        all.merge(found);
    }
    Ok(all.without(known))
}

/// Either the folder with the bookmarks or the one of the app around it.
fn read_folder(folder: &Path) -> io::Result<Bookmarks> {
    let mut all = transmit::read_folder(folder)?;
    all.add_plists(files_in(folder, "favoriteMetadata")?)?;
    all.add_plists(files_in(folder, "duck")?)?;
    all.add_plists(files_in(&folder.join("Bookmarks"), "duck")?)?;
    Ok(all)
}

/// Finds out by itself which app it is from.
fn read(content: &[u8]) -> io::Result<Bookmarks> {
    let unknown = || {
        let message = text!("these are not bookmarks of an app that Starport knows");
        io::Error::new(io::ErrorKind::InvalidData, message)
    };
    if content.starts_with(b"bplist") {
        return read_plist(content)?.ok_or_else(unknown);
    }
    let text = decode(content);
    if !text.trim_start().starts_with('<') {
        return winscp::parse(&text).ok_or_else(unknown);
    }
    let document = parse_xml(&text)?;
    match document.root_element().tag_name().name() {
        "plist" => read_plist(text.as_bytes())?.ok_or_else(unknown),
        "FileZilla3" => Ok(filezilla::parse(&document)),
        "database" => Ok(transmit::parse_favorites(&document)),
        _ => Err(unknown()),
    }
}

fn read_plist(content: &[u8]) -> io::Result<Option<Bookmarks>> {
    let value = plist::Value::from_reader(io::Cursor::new(content)).map_err(invalid)?;
    let Some(dictionary) = value.as_dictionary() else { return Ok(None) };
    let entry = cyberduck::entry(dictionary).or_else(|| transmit::entry(dictionary));
    Ok(entry.map(|entry| {
        let mut found = Bookmarks::default();
        found.add(entry);
        found
    }))
}

/// The files with this extension in a folder, in the same order every time. None if there is no such folder.
fn files_in(folder: &Path, extension: &str) -> io::Result<Vec<PathBuf>> {
    let Some(entries) = if_there(fs::read_dir(folder))? else { return Ok(vec![]) };
    let mut files = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_some_and(|found| found.eq_ignore_ascii_case(extension)) {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

/// Most people do not have all of these apps.
fn if_there<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(found) => Ok(Some(found)),
        Err(error)
            if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn decode(content: &[u8]) -> String {
    let content = content.strip_prefix(b"\xef\xbb\xbf").unwrap_or(content);
    String::from_utf8_lossy(content).into_owned()
}

fn parse_xml(text: &str) -> io::Result<roxmltree::Document<'_>> {
    // Property lists and Core Data say which DTD they follow. Nothing is loaded because of that.
    let options = roxmltree::ParsingOptions { allow_dtd: true, ..Default::default() };
    roxmltree::Document::parse_with_options(text, options).map_err(invalid)
}

fn invalid(error: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
}

/// Numbers are often written as texts there.
fn string(dictionary: &plist::Dictionary, key: &str) -> Option<String> {
    let value = dictionary.get(key)?;
    let number = || value.as_signed_integer().map(|number| number.to_string());
    value.as_string().map(str::to_owned).or_else(number)
}

#[cfg(test)]
mod tests {
    use super::*;

    pub fn texts(bookmarks: &Bookmarks) -> Vec<(&str, String)> {
        let found = bookmarks.found.iter();
        found.map(|bookmark| (bookmark.name.as_str(), bookmark.address.text())).collect()
    }

    fn entry(name: &str, group: &str, host: &str) -> Entry {
        Entry {
            app: "Test",
            name: name.into(),
            group: group.into(),
            scheme: Some(Scheme::Sftp),
            host: host.into(),
            ..Entry::default()
        }
    }

    #[test]
    fn leaves_out_what_is_there_already() {
        let mut all = Bookmarks::default();
        for (name, group, host) in [
            ("Live", "Bakery", "bakery.example.com"),
            ("Live", "Florist", "florist.example.com"),
            ("Live", "Florist", "florist.example.com"),
            ("Mine", "", "mine.example.com"),
            ("Broken", "", ""),
        ] {
            all.add(entry(name, group, host));
        }
        let known = Address::parse("sftp://mine.example.com").unwrap();
        let elsewhere = Address { folder: "/srv".into(), ..known.clone() };
        let all = all.without(&[known, elsewhere]);
        let names: Vec<_> = all.found.iter().map(Bookmark::title).collect();
        assert_eq!(names, ["Live (Bakery)", "Live (Florist)"]);
        assert_eq!(
            all.note(),
            "1 bookmark is already in your list of servers.\n\
             Starport cannot connect to 1 bookmark: Broken"
        );
    }

    #[test]
    fn says_what_is_not_encrypted() {
        let mut all = Bookmarks::default();
        let scheme = Some(Scheme::FtpUnencrypted);
        all.add(Entry { scheme, user: "anonymous".into(), ..entry("", "", "[::1]") });
        assert_eq!(all.found[0].detail(), "Test · ftp://[::1] · Not encrypted");
        assert_eq!(all.found[0].title(), "::1");
    }

    #[test]
    fn only_takes_keys_that_are_there() {
        let folder = tempfile::tempdir().unwrap();
        let key = folder.path().join("id_work.ppk");
        fs::write(&key, "").unwrap();
        let key = key.to_str().unwrap();
        assert_eq!(usable_key(key).as_deref(), Some(key));
        assert_eq!(usable_key("/nowhere/id_work"), None);
        assert_eq!(usable_key("~/.ssh/there is no such key"), None);
        assert_eq!(usable_key(""), None);
    }

    #[test]
    fn starts_in_the_same_folder() {
        for (scheme, folder, expected) in [
            (Scheme::Sftp, "/var/www", "/var/www"),
            (Scheme::Sftp, "~/site", "site"),
            (Scheme::Sftp, "~", ""),
            (Scheme::Sftp, "~other", "~other"),
            (Scheme::S3, "/bucket/photos/", "bucket/photos"),
            (Scheme::Smb, "/share", "share"),
            (Scheme::Webdav, "/", ""),
            (Scheme::Webdav, "/~me/files", "/~me/files"),
        ] {
            assert_eq!(start_folder(scheme, folder), expected, "{folder}");
        }
    }

    #[test]
    fn reads_chosen_folders() {
        let folder = tempfile::tempdir().unwrap();
        let bookmarks = folder.path().join("Bookmarks");
        fs::create_dir(&bookmarks).unwrap();
        let plist = "<plist><dict><key>Protocol</key><string>sftp</string>\
                     <key>Hostname</key><string>example.com</string></dict></plist>";
        fs::write(bookmarks.join("1.duck"), plist).unwrap();
        fs::write(bookmarks.join("2.duck"), "damaged").unwrap();
        fs::write(bookmarks.join("other.txt"), "something else").unwrap();
        for chosen in [bookmarks, folder.path().into()] {
            let found = read_bookmarks(&[chosen], &[]).unwrap();
            assert_eq!(texts(&found), [("", "sftp://example.com".into())]);
            assert_eq!(found.skipped, ["2.duck"]);
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn says_which_folders_are_blocked() {
        let mut all = Bookmarks::default();
        // What macOS answers for the data of other apps.
        let denied = || Err(io::Error::from_raw_os_error(1));
        all.add_folder("Test", "/first".into(), denied()).unwrap();
        all.add_folder("Test", "/second".into(), denied()).unwrap();
        let blocked = |folder: &str| BlockedFolder { app: "Test", folder: folder.into() };
        assert_eq!(all.blocked, [blocked("/first"), blocked("/second")]);
        assert_eq!(all.note(), "", "the app explains what to do");
        let other = Err(io::Error::from(io::ErrorKind::InvalidData));
        assert!(all.add_folder("Test", "/third".into(), other).is_err());
    }

    #[test]
    fn reads_chosen_files() {
        let folder = tempfile::tempdir().unwrap();
        let ini = folder.path().join("WinSCP.ini");
        fs::write(&ini, "\u{feff}[Sessions\\Work]\r\nHostName=example.com\r\n").unwrap();
        let found = read_bookmarks(std::slice::from_ref(&ini), &[]).unwrap();
        assert_eq!(texts(&found), [("Work", "sftp://example.com".into())]);

        for content in ["", "[Other]\na=b", "<html/>", "<plist><dict/></plist>", "bplist00"] {
            fs::write(&ini, content).unwrap();
            let error = read_bookmarks(std::slice::from_ref(&ini), &[]).unwrap_err();
            assert!(error.message.starts_with("WinSCP.ini: "), "{error}");
        }
    }
}
