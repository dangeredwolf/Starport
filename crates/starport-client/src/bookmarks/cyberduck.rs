//! Cyberduck and Mountain Duck, which share their bookmarks. Each is a property list of its own.

use std::{env, fs, io, path::PathBuf};

use plist::Dictionary;

use super::{Bookmarks, Entry, files_in, if_there, string};
use crate::Scheme;

pub const APP: &str = "Cyberduck";

/// Where Nextcloud and ownCloud have the files of whoever logs in.
const CLOUD: &str = "/remote.php/webdav";

fn folders() -> io::Result<Vec<PathBuf>> {
    let mut folders = Vec::new();
    if cfg!(windows) {
        // Mountain Duck once had a folder of its own.
        const APPS: [&str; 2] = ["Cyberduck", "Mountain Duck"];
        if let Some(roaming) = env::var_os("APPDATA").map(PathBuf::from) {
            folders.extend(APPS.map(|app| roaming.join(app)));
        }
        // Windows keeps the files of apps from the Microsoft Store separate.
        let local = env::var_os("LOCALAPPDATA").map(PathBuf::from);
        if let Some(packages) = local.map(|folder| folder.join("Packages"))
            && let Some(packages) = if_there(fs::read_dir(packages))?
        {
            for package in packages.flatten() {
                let name = package.file_name().to_string_lossy().to_ascii_lowercase();
                if name.contains("cyberduck") || name.contains("mountainduck") {
                    let roaming = package.path().join(r"LocalCache\Roaming");
                    folders.extend(APPS.map(|app| roaming.join(app)));
                }
            }
        }
    } else if let Some(home) = env::home_dir() {
        if cfg!(target_os = "macos") {
            let library = home.join("Library");
            let group = "Group Containers/G69SCX94XU.duck/Library/Application Support/duck";
            folders.push(library.join(group));
            // From before the two shared them.
            folders.push(library.join("Application Support/Cyberduck"));
        } else {
            // Only the command line there is, but it reads bookmarks as well.
            folders.push(home.join(".duck"));
        }
    }
    let name = if cfg!(target_os = "linux") { "bookmarks" } else { "Bookmarks" };
    Ok(folders.into_iter().map(|folder| folder.join(name)).collect())
}

pub fn find() -> io::Result<Bookmarks> {
    let mut all = Bookmarks::default();
    for folder in folders()? {
        let mut bookmarks = Bookmarks::default();
        let found = files_in(&folder, "duck").and_then(|files| bookmarks.add_plists(files));
        all.add_folder(APP, folder, found.map(|()| bookmarks))?;
    }
    Ok(all)
}

/// `None` if this is something else.
pub fn entry(bookmark: &Dictionary) -> Option<Entry> {
    let text = |key| string(bookmark, key).unwrap_or_default();
    let protocol = string(bookmark, "Protocol")?;
    let port = text("Port").parse().ok();
    let is_plain_web = text("Provider") == "s3-http" || port == Some(80);
    let mut folder = text("Path");
    let scheme = match protocol.as_str() {
        "sftp" => Some(Scheme::Sftp),
        "ftp" => Some(Scheme::FtpUnencrypted),
        "ftps" => Some(Scheme::FtpTls),
        "dav" => Some(Scheme::WebdavUnencrypted),
        "davs" => Some(Scheme::Webdav),
        "nextcloud" | "owncloud" => {
            // They are given without what is the same on every such server.
            if !matches!(folder.as_str(), "" | "/") && !folder.contains("/remote.php/") {
                folder = format!("{CLOUD}/{}", folder.trim_start_matches('/'));
            }
            Some(Scheme::Webdav)
        }
        "s3" if is_plain_web => Some(Scheme::S3Unencrypted),
        "s3" => Some(Scheme::S3),
        "smb" => Some(Scheme::Smb),
        _ => None,
    };
    let key = bookmark.get("Private Key File Dictionary").and_then(|key| key.as_dictionary());
    let key = key.and_then(|key| string(key, "Path"));
    Some(Entry {
        app: APP,
        name: text("Nickname"),
        scheme,
        host: text("Hostname"),
        port,
        user: text("Username"),
        folder,
        // Older versions only had this one.
        key: key.or_else(|| string(bookmark, "Private Key File")),
        ..Entry::default()
    })
}

#[cfg(test)]
mod tests {
    use super::{super::tests::texts, *};

    fn read(entries: &str) -> Bookmarks {
        let text = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
            <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
            <plist version="1.0"><dict>{entries}</dict></plist>"#
        );
        super::super::read(text.as_bytes()).unwrap()
    }

    #[test]
    fn reads_bookmarks() {
        let found = read(
            "<key>Protocol</key><string>sftp</string><key>Provider</key><string>iterate GmbH</string>
             <key>Nickname</key><string>Work &amp; Play</string><key>UUID</key><string>1</string>
             <key>Hostname</key><string>example.com</string><key>Port</key><string>2222</string>
             <key>Username</key><string>me</string><key>Path</key><string>/var/www</string>
             <key>Labels</key><array><string>a</string></array>",
        );
        assert_eq!(texts(&found), [("Work & Play", "sftp://me@example.com:2222/var/www".into())]);
    }

    #[test]
    fn knows_the_protocols() {
        for (protocol, port, path, scheme, expected) in [
            ("ftp", 21, "", Scheme::FtpUnencrypted, "ftp://h"),
            ("ftps", 21, "", Scheme::FtpTls, "ftp://h"),
            ("davs", 443, "/dav", Scheme::Webdav, "davs://h/dav"),
            ("dav", 8080, "", Scheme::WebdavUnencrypted, "dav://h:8080"),
            ("nextcloud", 443, "/Photos", Scheme::Webdav, "davs://h/remote.php/webdav/Photos"),
            ("owncloud", 443, "", Scheme::Webdav, "davs://h"),
            ("smb", 445, "/share/a", Scheme::Smb, "smb://h/share/a"),
            ("s3", 443, "/bucket", Scheme::S3, "s3://h:443/bucket"),
            ("s3", 80, "", Scheme::S3Unencrypted, "s3://h:80"),
        ] {
            let found = read(&format!(
                "<key>Protocol</key><string>{protocol}</string><key>Hostname</key><string>h</string>
                 <key>Port</key><string>{port}</string><key>Path</key><string>{path}</string>"
            ));
            assert_eq!(found.found[0].address.scheme, scheme, "{protocol}");
            assert_eq!(found.found[0].address.text(), expected);
        }
        let other = read(
            "<key>Protocol</key><string>dropbox</string><key>Nickname</key><string>Box</string>",
        );
        assert!(other.found.is_empty() && other.note().ends_with("1 bookmark: Box"));
    }
}
