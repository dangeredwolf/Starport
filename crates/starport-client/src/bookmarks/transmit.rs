//! Transmit 5 has a property list for each favorite. Transmit 4 has them all in one file, and property lists for
//! Spotlight next to it.

use std::{env, fs, io, path::Path};

use plist::Dictionary;
use roxmltree::{Document, Node};

use super::{Bookmarks, Entry, decode, files_in, if_there, parse_xml, string};
use crate::Scheme;

pub const APP: &str = "Transmit";

pub fn find() -> io::Result<Bookmarks> {
    let mut all = Bookmarks::default();
    if !cfg!(target_os = "macos") {
        return Ok(all);
    }
    let Some(library) = env::home_dir().map(|home| home.join("Library")) else { return Ok(all) };
    let mut folders = vec![library.join("Application Support/Transmit")];
    // Those from the App Store have a place of their own.
    for id in ["com.panic.Transmit", "com.panic.transmit.mas"] {
        let place = format!("Containers/{id}/Data/Library/Application Support/Transmit");
        folders.push(library.join(place));
    }
    for folder in folders {
        let found = read_folder(&folder);
        all.add_folder(APP, folder, found)?;
    }
    Ok(all)
}

pub fn read_folder(folder: &Path) -> io::Result<Bookmarks> {
    let mut all = Bookmarks::default();
    let mut entries = Vec::new();
    for file in files_in(&folder.join("Metadata"), "favoriteMetadata")? {
        match plist::Value::from_reader(io::Cursor::new(fs::read(&file)?)) {
            Ok(value) => entries.extend(value.as_dictionary().and_then(|favorite| {
                let id = string(favorite, "com_panic_transmit_uniqueIdentifier");
                Some((id.unwrap_or_default(), entry(favorite)?))
            })),
            Err(error) => {
                tracing::warn!(file = %file.display(), %error, "cannot read a favorite");
                let name = file.file_name().unwrap_or_default();
                all.skipped.push(name.to_string_lossy().into_owned());
            }
        }
    }
    let old = if_there(fs::read(folder.join("Favorites/Favorites.xml")))?;
    let old = old.map(|content| decode(&content));
    let old = match &old {
        Some(text) => favorites(&parse_xml(text)?),
        None => vec![],
    };
    if entries.is_empty() {
        entries = old;
    } else {
        // Transmit 5 leaves the old file as it was, so what is only in there may be long gone. But the lists of
        // Transmit 4 do not have everything.
        for (id, entry) in &mut entries {
            let same = |other: &&(String, Entry)| !id.is_empty() && other.0 == *id;
            let Some((_, old)) = old.iter().find(same) else { continue };
            if old.host == entry.host && old.scheme == entry.scheme {
                entry.port = entry.port.or(old.port);
                if entry.folder.is_empty() {
                    entry.folder.clone_from(&old.folder);
                }
                entry.group.clone_from(&old.group);
            }
        }
    }
    entries.into_iter().for_each(|(_, entry)| all.add(entry));
    Ok(all)
}

/// `None` if this is something else.
pub fn entry(favorite: &Dictionary) -> Option<Entry> {
    let text =
        |key: &str| string(favorite, &format!("com_panic_transmit_{key}")).unwrap_or_default();
    let protocol = string(favorite, "com_panic_transmit_protocol")?;
    Some(Entry {
        app: APP,
        name: text("nickname"),
        scheme: scheme(&protocol),
        host: text("server"),
        port: text("port").parse().ok().filter(|port| *port != 0),
        user: text("username"),
        folder: text("remotePath"),
        ..Entry::default()
    })
}

fn scheme(protocol: &str) -> Option<Scheme> {
    Some(match protocol.to_ascii_lowercase().as_str() {
        "sftp" => Scheme::Sftp,
        "ftp" => Scheme::FtpUnencrypted,
        "ftptls" | "ftp with tls/ssl" => Scheme::FtpTls,
        "ftpssl" | "ftp with implicit ssl" => Scheme::FtpImplicitTls,
        "s3" | "amazon s3" => Scheme::S3,
        "webdav" => Scheme::WebdavUnencrypted,
        "webdavs" | "webdav https" => Scheme::Webdav,
        _ => return None,
    })
}

pub fn parse_favorites(document: &Document<'_>) -> Bookmarks {
    let mut all = Bookmarks::default();
    favorites(document).into_iter().for_each(|(_, entry)| all.add(entry));
    all
}

/// What Transmit 4 has, along with the identity of each.
fn favorites(document: &Document<'_>) -> Vec<(String, Entry)> {
    let objects = || document.root_element().children().filter(|node| node.has_tag_name("object"));
    let text = |object: Node<'_, '_>, name: &str| {
        let mut attributes = object.children().filter(|node| node.has_tag_name("attribute"));
        let found = attributes.find(|node| node.attribute("name") == Some(name));
        found.and_then(|node| node.text()).unwrap_or_default().trim().to_owned()
    };
    let mut entries = Vec::new();
    for favorite in objects().filter(|node| node.attribute("type") == Some("FAVORITE")) {
        let mut relations = favorite.children().filter(|node| node.has_tag_name("relationship"));
        let collection = relations.find(|node| node.attribute("name") == Some("collection"));
        let id = collection.and_then(|node| node.attribute("idrefs"));
        let collection = id.and_then(|id| objects().find(|node| node.attribute("id") == Some(id)));
        // Where the user has been, but did not mean to keep.
        if collection.is_some_and(|node| node.attribute("type") == Some("HISTORYCOLLECTION")) {
            continue;
        }
        let entry = Entry {
            app: APP,
            name: text(favorite, "nickname"),
            group: collection.map(|node| text(node, "name")).unwrap_or_default(),
            scheme: scheme(&text(favorite, "protocol")),
            host: text(favorite, "server"),
            port: text(favorite, "port").parse().ok().filter(|port| *port != 0),
            user: text(favorite, "username"),
            folder: text(favorite, "initialremotepath"),
            ..Entry::default()
        };
        entries.push((text(favorite, "uuidstring"), entry));
    }
    entries
}

#[cfg(test)]
mod tests {
    use super::{super::tests::texts, *};

    const FAVORITES: &str = r#"<?xml version="1.0" standalone="yes"?>
        <!DOCTYPE database SYSTEM "file:///System/Library/DTDs/CoreData.dtd">
        <database><databaseInfo><metadata><plist version="1.0"><dict/></plist></metadata></databaseInfo>
        <object type="HISTORYCOLLECTION" id="z1"><attribute name="name" type="string">History</attribute></object>
        <object type="COLLECTION" id="z2"><attribute name="name" type="string">Work</attribute></object>
        <object type="FAVORITE" id="z3">
            <attribute name="username" type="string">me</attribute>
            <attribute name="server" type="string">example.com</attribute>
            <attribute name="protocol" type="string">SFTP</attribute>
            <attribute name="port" type="int32">2222</attribute>
            <attribute name="nickname" type="string">Site</attribute>
            <attribute name="initialremotepath" type="string">/pool</attribute>
            <attribute name="uuidstring" type="string">ONE</attribute>
            <relationship name="collection" type="1/1" destination="COLLECTION" idrefs="z2"></relationship>
        </object>
        <object type="FAVORITE" id="z4">
            <attribute name="server" type="string">old.example.com</attribute>
            <attribute name="protocol" type="string">FTPSSL</attribute>
            <attribute name="port" type="int32">0</attribute>
        </object>
        <object type="FAVORITE" id="z5">
            <attribute name="server" type="string">visited.example.com</attribute>
            <attribute name="protocol" type="string">FTP</attribute>
            <relationship name="collection" type="1/1" destination="COLLECTION" idrefs="z1"></relationship>
        </object></database>"#;

    fn metadata(pairs: &[(&str, plist::Value)]) -> Vec<u8> {
        let pairs = pairs.iter().cloned();
        let favorite: Dictionary =
            pairs.map(|(key, value)| (format!("com_panic_transmit_{key}"), value)).collect();
        let mut content = Vec::new();
        plist::Value::Dictionary(favorite).to_writer_binary(&mut content).unwrap();
        content
    }

    #[test]
    fn reads_transmit_4() {
        let all = super::super::read(FAVORITES.as_bytes()).unwrap();
        assert_eq!(
            texts(&all),
            [
                ("Site", "sftp://me@example.com:2222/pool".into()),
                ("", "ftps://old.example.com".into())
            ]
        );
    }

    #[test]
    fn reads_transmit_5() {
        for (protocol, port, scheme, expected) in [
            ("SFTP", plist::Value::from(2222), Scheme::Sftp, "sftp://h:2222/srv"),
            ("FTP with TLS/SSL", "21".into(), Scheme::FtpTls, "ftp://h/srv"),
            ("FTP with Implicit SSL", 0.into(), Scheme::FtpImplicitTls, "ftps://h/srv"),
            ("WebDAV HTTPS", "".into(), Scheme::Webdav, "davs://h/srv"),
            ("Amazon S3", 443.into(), Scheme::S3, "s3://h:443/srv"),
        ] {
            let content = metadata(&[
                ("protocol", protocol.into()),
                ("server", "h".into()),
                ("port", port),
                ("remotePath", "/srv".into()),
            ]);
            let all = super::super::read(&content).unwrap();
            assert_eq!(all.found[0].address.scheme, scheme);
            assert_eq!(all.found[0].address.text(), expected);
        }
    }

    #[test]
    fn prefers_what_is_current() {
        let folder = tempfile::tempdir().unwrap();
        assert!(read_folder(folder.path()).unwrap().found.is_empty(), "it is not installed");
        fs::create_dir(folder.path().join("Favorites")).unwrap();
        fs::write(folder.path().join("Favorites/Favorites.xml"), FAVORITES).unwrap();
        assert_eq!(read_folder(folder.path()).unwrap().found.len(), 2);

        // The other one has been removed since.
        fs::create_dir(folder.path().join("Metadata")).unwrap();
        let content = metadata(&[
            ("protocol", "SFTP".into()),
            ("server", "example.com".into()),
            ("nickname", "New Name".into()),
            ("uniqueIdentifier", "ONE".into()),
        ]);
        fs::write(folder.path().join("Metadata/ONE.favoriteMetadata"), content).unwrap();
        fs::write(folder.path().join("Metadata/TWO.favoriteMetadata"), "damaged").unwrap();
        let all = read_folder(folder.path()).unwrap();
        assert_eq!(texts(&all), [("New Name", "sftp://example.com:2222/pool".into())]);
        assert_eq!(all.skipped, ["TWO.favoriteMetadata"]);
    }
}
