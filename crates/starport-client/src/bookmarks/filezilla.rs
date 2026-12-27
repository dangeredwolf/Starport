//! The site manager of FileZilla, which is a single file. What it exports looks the same.

use std::{env, fs, io, path::PathBuf};

use roxmltree::{Document, Node};

use super::{Bookmarks, Entry, decode, if_there, parse_xml};
use crate::Scheme;

pub const APP: &str = "FileZilla";
const FILE: &str = "sitemanager.xml";

fn files() -> Vec<PathBuf> {
    if cfg!(windows) {
        let folder = env::var_os("APPDATA").map(PathBuf::from);
        return folder.map(|folder| folder.join("FileZilla").join(FILE)).into_iter().collect();
    }
    let home = env::home_dir().unwrap_or_default();
    let config = env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    let config = config.filter(|folder| folder.is_absolute());
    vec![
        config.unwrap_or_else(|| home.join(".config")).join("filezilla").join(FILE),
        home.join(".var/app/org.filezillaproject.Filezilla/config/filezilla").join(FILE),
        // Before version 3.3.
        home.join(".filezilla").join(FILE),
    ]
}

pub fn find() -> io::Result<Bookmarks> {
    for file in files() {
        if let Some(content) = if_there(fs::read(file))? {
            return Ok(parse(&parse_xml(&decode(&content))?));
        }
    }
    Ok(Bookmarks::default())
}

pub fn parse(document: &Document<'_>) -> Bookmarks {
    let mut all = Bookmarks::default();
    let servers = document.root_element().children().filter(|node| node.has_tag_name("Servers"));
    servers.for_each(|servers| read_folder(servers, "", &mut all));
    all
}

fn read_folder(folder: Node<'_, '_>, group: &str, all: &mut Bookmarks) {
    for node in folder.children() {
        match node.tag_name().name() {
            "Server" => all.add(entry(node, group)),
            "Folder" => {
                let name = own_text(node);
                let group = if group.is_empty() { name } else { format!("{group}/{name}") };
                read_folder(node, &group, all);
            }
            _ => {}
        }
    }
}

/// Names of folders are next to what is in them.
fn own_text(node: Node<'_, '_>) -> String {
    let texts = node.children().filter(Node::is_text).filter_map(|text| text.text());
    texts.map(str::trim).filter(|text| !text.is_empty()).collect::<Vec<_>>().join(" ")
}

fn entry(server: Node<'_, '_>, group: &str) -> Entry {
    let text = |name| {
        let node = server.children().find(|child| child.has_tag_name(name));
        node.and_then(|node| node.text()).unwrap_or_default().trim().to_owned()
    };
    // These numbers never change, as they are in the files of its users.
    let scheme = match text("Protocol").as_str() {
        // The first one goes on without encryption if the server has none. We do not, as nobody would notice.
        "" | "0" | "4" => Some(Scheme::FtpTls),
        "1" => Some(Scheme::Sftp),
        "3" => Some(Scheme::FtpImplicitTls),
        "6" => Some(Scheme::FtpUnencrypted),
        "7" => Some(Scheme::S3),
        "9" => Some(Scheme::Webdav),
        "19" => Some(Scheme::WebdavUnencrypted),
        _ => None,
    };
    let is_anonymous = text("Logontype") == "0";
    let name = text("Name");
    Entry {
        app: APP,
        name: if name.is_empty() { own_text(server) } else { name },
        group: group.into(),
        scheme,
        host: text("Host"),
        port: text("Port").parse().ok(),
        user: if is_anonymous { String::new() } else { text("User") },
        folder: folder(&text("RemoteDir")).unwrap_or_default(),
        key: Some(text("Keyfile")).filter(|key| !key.is_empty()),
        ..Entry::default()
    }
}

/// From something like `1 0 3 var 3 www`: the kind of server, the length of a prefix and that prefix, and then
/// the length of each part before it.
fn folder(path: &str) -> Option<String> {
    // Windows counts some letters as two.
    read_path(path, |_| 1).or_else(|| read_path(path, char::len_utf16))
}

fn read_path(path: &str, length: fn(char) -> usize) -> Option<String> {
    let (_, rest) = path.split_once(' ')?;
    let mut rest = rest;
    let mut parts = Vec::new();
    let mut is_prefix = true;
    while !rest.is_empty() {
        let (count, after) = rest.split_once(' ').unwrap_or((rest, ""));
        let mut count: usize = count.parse().ok()?;
        if count == 0 && is_prefix {
            rest = after;
        } else {
            let mut end = 0;
            for letter in after.chars() {
                if count == 0 {
                    break;
                }
                count = count.checked_sub(length(letter))?;
                end += letter.len_utf8();
            }
            let (part, after) = after.split_at(end);
            if count > 0 || part.is_empty() {
                return None;
            }
            // Only odd systems have one, and what it means is up to them.
            if is_prefix {
                return None;
            }
            parts.push(part);
            rest = if after.is_empty() { after } else { after.strip_prefix(' ')? };
        }
        is_prefix = false;
    }
    Some(format!("/{}", parts.join("/")))
}

#[cfg(test)]
mod tests {
    use super::{super::tests::texts, *};

    #[test]
    fn reads_sites_in_folders() {
        let text = r#"<?xml version="1.0" encoding="UTF-8"?>
            <FileZilla3 version="3.69.5" platform="windows"><Servers>
              <Server><Host>plain.example.com</Host><Port>21</Port><Protocol>0</Protocol><User>me</User>
                <Pass encoding="base64">aHVudGVyMg==</Pass><Logontype>1</Logontype><Name>Plain</Name>
                <RemoteDir>1 0 3 var 7 my site</RemoteDir>
                <Bookmark><Name>Logs</Name><RemoteDir>1 0 3 log</RemoteDir></Bookmark></Server>
              <Folder expanded="1">Clients &amp; co
                <Server><Host>c.example.com</Host><Port>2222</Port><Protocol>1</Protocol>
                  <User>root</User><Logontype>0</Logontype><Name>Live</Name><RemoteDir/></Server>
                <Folder expanded="0">Old
                  <Server><Host>o.example.com</Host><Port>21</Port><Protocol>6</Protocol>
                    <Name>Live</Name></Server></Folder></Folder>
              <Server><Host>drive.google.com</Host><Protocol>14</Protocol><Name>Drive</Name></Server>
            </Servers></FileZilla3>"#;
        let all = super::super::read(text.as_bytes()).unwrap().without(&[]);
        assert_eq!(
            texts(&all),
            [
                ("Plain", "ftp://me@plain.example.com/var/my%20site".into()),
                ("Live (Clients & co)", "sftp://c.example.com:2222".into()),
                ("Live (Clients & co/Old)", "ftp://o.example.com".into()),
            ]
        );
        assert_eq!(all.found[0].address.scheme, Scheme::FtpTls);
        assert_eq!(all.found[2].address.scheme, Scheme::FtpUnencrypted);
        assert!(!format!("{all:?}").contains("hunter2"));
        assert!(all.note().ends_with("Drive"));
    }

    #[test]
    fn reads_paths() {
        for (path, expected) in [
            ("1 0", Some("/")),
            ("1 0 3 var 3 www", Some("/var/www")),
            ("0 0 4 a  b", Some("/a  b")),
            ("1 0 4 caf\u{e9} 1 x", Some("/caf\u{e9}/x")),
            // As written on Windows, and elsewhere.
            ("1 0 3 a\u{1f600} 1 b", Some("/a\u{1f600}/b")),
            ("1 0 2 a\u{1f600} 1 b", Some("/a\u{1f600}/b")),
            ("3 2 C: 3 abc", None),
            ("1 0 9 var", None),
            ("1 0 3 various", None),
            ("", None),
            ("/var", None),
        ] {
            assert_eq!(folder(path).as_deref(), expected, "{path}");
        }
    }
}
