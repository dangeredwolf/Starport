//! WinSCP, which has its sites in the registry or in `WinSCP.ini`. What it exports is such a file as well.

use std::{collections::BTreeMap, io};

use percent_encoding::percent_decode_str;

use super::{Bookmarks, Entry};
use crate::{Jump, Scheme};

pub const APP: &str = "WinSCP";
const SECTION: &str = "[Sessions\\";
/// What we want to know. There is much more, including passwords that are barely hidden.
const NAMES: [&str; 13] = [
    "HostName",
    "PortNumber",
    "UserName",
    "FSProtocol",
    "Ftps",
    "RemoteDirectory",
    "PublicKeyFile",
    "Tunnel",
    "TunnelHostName",
    "TunnelPortNumber",
    "TunnelUserName",
    "TunnelPublicKeyFile",
    "IsWorkspace",
];

type Values = BTreeMap<&'static str, String>;

#[cfg(windows)]
pub fn find() -> io::Result<Bookmarks> {
    use super::{decode, if_there};
    use winreg::{
        RegKey,
        enums::{HKEY_CURRENT_USER, RegType},
    };

    let mut all = Bookmarks::default();
    let sessions = r"Software\Martin Prikryl\WinSCP 2\Sessions";
    if let Some(sessions) = if_there(RegKey::predef(HKEY_CURRENT_USER).open_subkey(sessions))? {
        for name in sessions.enum_keys() {
            let name = name?;
            let session = sessions.open_subkey(&name)?;
            let value = |name: &str| match session.get_raw_value(name).ok()?.vtype {
                RegType::REG_DWORD => session.get_value::<u32, _>(name).ok().map(|n| n.to_string()),
                _ => session.get_value::<String, _>(name).ok(),
            };
            let values = NAMES.into_iter().filter_map(|name| Some((name, value(name)?))).collect();
            add(&mut all, &name, &values);
        }
    }
    // Where it keeps them instead if the user prefers a file. It may also be next to the program, but that can be
    // anywhere.
    if let Some(folder) = std::env::var_os("APPDATA") {
        let file = std::path::Path::new(&folder).join("WinSCP.ini");
        if let Some(content) = if_there(std::fs::read(file))? {
            all.merge(parse(&decode(&content)).unwrap_or_default());
        }
    }
    Ok(all)
}

#[cfg(not(windows))]
pub fn find() -> io::Result<Bookmarks> {
    Ok(Bookmarks::default())
}

/// `None` if there are no sites, so this may be something else.
pub fn parse(text: &str) -> Option<Bookmarks> {
    let mut all = Bookmarks::default();
    let mut is_known = false;
    let mut session: Option<(&str, Values)> = None;
    for line in text.lines().map(str::trim).chain(["["]) {
        if line.starts_with('[') {
            if let Some((name, values)) = session.take() {
                add(&mut all, name, &values);
            }
            let name = line.strip_prefix(SECTION).and_then(|name| name.strip_suffix(']'));
            session = name.map(|name| (name, Values::new()));
            is_known |= session.is_some();
        } else if let Some((_, values)) = &mut session
            && let Some((name, value)) = line.split_once('=')
            && let Some(name) = NAMES.into_iter().find(|known| known.eq_ignore_ascii_case(name))
        {
            values.insert(name, value.into());
        }
    }
    is_known.then_some(all)
}

fn add(all: &mut Bookmarks, name: &str, values: &Values) {
    let text = |name| values.get(name).map(|value| unescape(value)).unwrap_or_default();
    // Whatever is like in a new site is not saved.
    let number = |name, usual: u16| text(name).trim().parse().unwrap_or(usual);
    let host = text("HostName");
    // The settings for new sites are there too, and so are the tabs that were open at some point.
    if host.is_empty() || number("IsWorkspace", 0) != 0 {
        return;
    }
    let is_encrypted = number("Ftps", 0) != 0;
    let scheme = match (number("FSProtocol", 1), number("Ftps", 0)) {
        // SCP needs the same servers, and nearly all of them have SFTP.
        (0..=2, _) => Some(Scheme::Sftp),
        (5, 0) => Some(Scheme::FtpUnencrypted),
        (5, 1) => Some(Scheme::FtpImplicitTls),
        (5, _) => Some(Scheme::FtpTls),
        (6, _) if is_encrypted => Some(Scheme::Webdav),
        (6, _) => Some(Scheme::WebdavUnencrypted),
        (7, _) if is_encrypted => Some(Scheme::S3),
        (7, _) => Some(Scheme::S3Unencrypted),
        _ => None,
    };
    let (host, user) = login(host, text("UserName"));
    let mut jumps = Vec::new();
    if number("Tunnel", 0) != 0 {
        let (host, user) = login(text("TunnelHostName"), text("TunnelUserName"));
        jumps.push(Jump {
            server: None,
            host,
            port: Some(number("TunnelPortNumber", 22)).filter(|port| *port != 22),
            user,
            ssh_key: super::usable_key(&text("TunnelPublicKeyFile")),
        });
    }
    let name = unescape(name);
    let (group, name) = name.rsplit_once('/').unwrap_or(("", &name));
    all.add(Entry {
        app: APP,
        name: name.into(),
        group: group.into(),
        scheme,
        host,
        // This is what it means for all protocols, as the others are saved with theirs.
        port: Some(number("PortNumber", 22)),
        user,
        folder: text("RemoteDirectory"),
        key: Some(text("PublicKeyFile")),
        jumps,
    });
}

/// The user can be part of the host.
fn login(host: String, user: String) -> (String, String) {
    match host.rsplit_once('@') {
        Some((name, host)) => (host.into(), if user.is_empty() { name.into() } else { user }),
        None => (host, user),
    }
}

/// Texts are written like in addresses. A mark in front says that it is UTF-8, and is only there if it matters.
fn unescape(text: &str) -> String {
    let bytes: Vec<u8> = percent_decode_str(text).collect();
    super::decode(&bytes)
}

#[cfg(test)]
mod tests {
    use super::{super::tests::texts, *};

    #[test]
    fn reads_sites() {
        let text = "[Configuration\\Interface]\nRandomSeedFile=%25APPDATA%25%5Cwinscp.rnd\n\n\
            [Sessions\\Default%20Settings]\nPortNumber=2200\n\
            [Sessions\\clients/M%EF%BB%BFx]\nHostName=x.example.com\n\n\
            [Sessions\\%EF%BB%BFB%C3%BCro]\nHostName=me@b.example.com\nPortNumber=2222\n\
            RemoteDirectory=/srv/my%20files\nPasswordPlain=hunter2\n\
            [Sessions\\web]\nHostName=w.example.com\nPortNumber=21\nFSProtocol=5\nFtps=3\nUserName=u\n\
            [Sessions\\odd]\nHostName=o.example.com\nFSProtocol=5\n\
            [Sessions\\dav]\nHostName=d.example.com\nPortNumber=443\nFSProtocol=6\nFtps=1\nRemoteDirectory=/dav/\n\
            [Sessions\\s3]\nHostName=s3.amazonaws.com\nPortNumber=443\nFSProtocol=7\nFtps=1\nUserName=KEY\n\
            [Sessions\\My%20Workspace/0000]\nHostName=tab.example.com\nIsWorkspace=1\n\
            [SshHostKeys]\nHostName=nothing\n";
        let all = super::super::read(text.as_bytes()).unwrap();
        assert_eq!(
            texts(&all)[1..],
            [
                ("Büro", "sftp://me@b.example.com:2222/srv/my%20files".into()),
                ("web", "ftp://u@w.example.com".into()),
                // Nothing said otherwise.
                ("odd", "ftp://o.example.com:22".into()),
                ("dav", "davs://d.example.com/dav/".into()),
                ("s3", "s3://KEY@s3.amazonaws.com".into()),
            ]
        );
        assert_eq!(all.found[0].group, "clients");
        assert_eq!(all.found[2].address.scheme, Scheme::FtpTls);
        assert_eq!(all.found[3].address.scheme, Scheme::FtpUnencrypted);
        assert!(!format!("{all:?}").contains("hunter2"));
    }

    #[test]
    fn keeps_the_way_there() {
        let all = parse(
            "[Sessions\\inner]\nHostName=db.internal\nTunnel=1\nTunnelHostName=gate.example.com\n\
             TunnelUserName=me\nTunnelPortNumber=2200",
        );
        let address = &all.unwrap().found[0].address;
        assert_eq!(Jump::text(&address.jumps), "me@gate.example.com:2200");

        // Never as if there was nothing on the way.
        let all = parse("[Sessions\\inner]\nHostName=db.internal\nTunnel=1").unwrap();
        assert!(all.found.is_empty() && all.note().ends_with("inner"));
    }
}
