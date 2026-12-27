//! What servers answer, as far as it matters here.

use std::time::SystemTime;

use percent_encoding::percent_decode_str;
use roxmltree::{Document, Node};
use starport_text::text;

use crate::{
    Entry, EntryKind, Error, ErrorKind, Metadata, Result, Space, http::date, xml::children,
};

/// Everything we want to know about a file. Servers may leave out what they do not know.
pub const QUESTION: &str = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
    <D:propfind xmlns:D=\"DAV:\"><D:prop><D:resourcetype/><D:getcontentlength/>\
    <D:getlastmodified/><D:getetag/></D:prop></D:propfind>";

/// From RFC 4331. Servers without quotas often know nothing about it.
pub const SPACE_QUESTION: &str = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
    <D:propfind xmlns:D=\"DAV:\"><D:prop><D:quota-available-bytes/>\
    <D:quota-used-bytes/></D:prop></D:propfind>";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub metadata: Metadata,
    /// Identifies this version of the file.
    pub etag: Option<String>,
}

impl Item {
    pub fn is_folder(&self) -> bool {
        self.metadata.kind == EntryKind::Directory
    }

    /// For use in a condition, which weak ones never meet.
    pub fn tag(&self) -> Option<&str> {
        self.etag.as_deref().filter(|tag| tag.starts_with('"') && tag.is_ascii())
    }
}

#[derive(Debug)]
pub struct Part {
    /// Decoded, and without a slash at the end.
    path: Vec<u8>,
    name: Vec<u8>,
    /// Given only if there is no more to say, mostly because something went wrong with this one.
    pub status: Option<u16>,
    pub item: Item,
}

fn text<'a>(node: Node<'a, 'a>, name: &str) -> Option<&'a str> {
    crate::xml::text(node, name).map(str::trim).filter(|text| !text.is_empty())
}

/// From something like `HTTP/1.1 200 OK`.
fn status(node: Node<'_, '_>) -> Option<u16> {
    text(node, "status")?.split_ascii_whitespace().nth(1)?.parse().ok()
}

pub fn decode(text: &str) -> Vec<u8> {
    percent_decode_str(text).collect()
}

/// Both whole addresses and paths are allowed.
pub fn path_of(address: &str) -> &str {
    match address.split_once("://") {
        Some((scheme, rest)) if !scheme.contains('/') => {
            &rest[rest.find('/').unwrap_or(rest.len())..]
        }
        _ => address,
    }
}

/// Properties that the server does not know are listed separately, as missing.
fn known_properties<'a>(response: Node<'a, 'a>) -> impl Iterator<Item = Node<'a, 'a>> {
    children(response, "propstat")
        .filter(|group| status(*group).is_none_or(|status| (200..300).contains(&status)))
        .flat_map(|group| children(group, "prop"))
}

fn part(response: Node<'_, '_>) -> Option<Part> {
    let address = path_of(text(response, "href")?);
    let bare = address.trim_end_matches('/');
    let mut kind = None;
    let (mut size, mut modified, mut etag) = (None, None, None);
    for properties in known_properties(response) {
        if let Some(resource) = children(properties, "resourcetype").next() {
            let is_folder = children(resource, "collection").next().is_some();
            kind = Some(if is_folder { EntryKind::Directory } else { EntryKind::File });
        }
        size = size.or(text(properties, "getcontentlength").and_then(|size| size.parse().ok()));
        modified = modified.or(text(properties, "getlastmodified").and_then(time));
        etag = etag.or(text(properties, "getetag").map(ToOwned::to_owned));
    }
    let guess = if address.ends_with('/') { EntryKind::Directory } else { EntryKind::File };
    let kind = kind.unwrap_or(guess);
    let is_file = kind == EntryKind::File;
    let metadata = Metadata {
        size: size.filter(|_| is_file),
        modified,
        revision: etag.as_deref().filter(|_| is_file).map(crate::http::revision),
        ..Metadata::new(kind)
    };
    Some(Part {
        path: decode(bare),
        // Split first, as a name may contain an encoded slash. Such a name is then refused.
        name: decode(bare.rsplit('/').next().unwrap_or_default()),
        status: status(response),
        item: Item { metadata, etag },
    })
}

fn time(text: &str) -> Option<SystemTime> {
    date(text).or_else(|| text.parse::<jiff::Timestamp>().ok()?.try_into().ok())
}

fn parse(answer: &str) -> Result<Document<'_>> {
    crate::xml::parse(answer, "multistatus").map_err(|problem| {
        Error::new(
            ErrorKind::Unsupported,
            text!("this does not look like a WebDAV server ({problem})"),
        )
    })
}

/// The answer to [`SPACE_QUESTION`].
pub fn space(answer: &str) -> Result<Option<Space>> {
    let document = parse(answer)?;
    let (mut available, mut used) = (None, None);
    for properties in
        children(document.root_element(), "response").take(1).flat_map(known_properties)
    {
        // Nextcloud has negative numbers for what is unknown or without a limit.
        let number = |name| text(properties, name)?.parse::<u64>().ok();
        available = available.or(number("quota-available-bytes"));
        used = used.or(number("quota-used-bytes"));
    }
    Ok(available
        .map(|available| Space { total: available.saturating_add(used.unwrap_or(0)), available }))
}

pub fn parts(answer: &str) -> Result<Vec<Part>> {
    let document = parse(answer)?;
    Ok(children(document.root_element(), "response").filter_map(part).collect())
}

fn parent(path: &[u8]) -> &[u8] {
    &path[..path.iter().rposition(|byte| *byte == b'/').unwrap_or(0)]
}

/// What a `PROPFIND` with depth 1 returned for a collection.
pub struct Listing {
    pub folder: Option<Item>,
    pub entries: Vec<Entry>,
    /// Response-level failures, such as a child that cannot be read.
    pub failures: Vec<(u16, Vec<u8>)>,
    /// Whether the response included any other path besides the folder and its direct children.
    pub has_other: bool,
}

/// Tells the folder at `path` from what is in it: the answer has both, in any order.
pub fn contents(path: &[u8], parts: Vec<Part>) -> Listing {
    let path = path.strip_suffix(b"/").unwrap_or(path);
    let is_named = parts.iter().any(|part| part.path == path);
    // Only what is in it, which is against the rules. At the top, that is more likely to be the
    // folder itself by another path.
    let is_implied = parts.iter().all(|part| parent(&part.path) == path)
        && (parts.len() > 1 || !path.is_empty());
    let path = match is_named || is_implied {
        true => path.to_vec(),
        // Servers behind a proxy may know themselves by other paths, or spell them differently.
        // Then it is the folder that comes with the shortest.
        false => {
            parts.iter().map(|part| &part.path).min_by_key(|p| p.len()).cloned().unwrap_or_default()
        }
    };
    let mut folder = None;
    let mut entries = Vec::new();
    let mut failures = Vec::new();
    let mut has_other = false;
    for part in parts {
        let failed = part.status.filter(|status| !(200..300).contains(status));
        if part.path == path {
            if let Some(status) = failed {
                failures.push((status, part.path));
            } else {
                folder = Some(part.item);
            }
        } else if let Some(status) = failed {
            failures.push((status, part.path));
        } else if parent(&part.path) == path {
            entries.push(Entry { name: part.name, metadata: part.item.metadata });
        } else {
            has_other = true;
        }
    }
    Listing { folder, entries, failures, has_other }
}

/// The first thing that went wrong, where something was to be done with several files. An answer
/// that is about several things comes only if not all is well.
pub fn failure(answer: &str) -> Result<Option<(u16, String)>> {
    let parts = parts(answer).map_err(|error| Error::new(ErrorKind::Server, error.message))?;
    Ok(parts.into_iter().find_map(|part| {
        let status = part.status.filter(|status| *status >= 400)?;
        Some((status, String::from_utf8_lossy(&part.path).into_owned()))
    }))
}

/// The reason for a refusal in words. Only some servers give one, such as Nextcloud.
pub fn reason(answer: &str) -> Option<String> {
    let document = Document::parse(answer).ok()?;
    let root = document.root_element();
    (root.tag_name().name() == "error").then(|| text(root, "message").map(ToOwned::to_owned))?
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn listing(path: &str, answer: &str) -> (Option<Item>, Vec<(String, Metadata)>) {
        let Listing { folder, entries, .. } = contents(path.as_bytes(), parts(answer).unwrap());
        let name = |entry: &Entry| String::from_utf8_lossy(&entry.name).into_owned();
        (folder, entries.iter().map(|entry| (name(entry), entry.metadata.clone())).collect())
    }

    fn names(path: &str, answer: &str) -> Vec<String> {
        listing(path, answer).1.into_iter().map(|(name, _)| name).collect()
    }

    fn bare(paths: &[&str]) -> String {
        let parts: Vec<_> =
            paths.iter().map(|path| format!("<response><href>{path}</href></response>")).collect();
        format!("<multistatus>{}</multistatus>", parts.concat())
    }

    #[test]
    fn listings() {
        let answer = r#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:" xmlns:s="http://sabredav.org/ns">
 <d:response><d:href>/dav/a%20b/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/>
  </d:resourcetype><d:getetag>"5f"</d:getetag></d:prop><d:status>HTTP/1.1 200 OK</d:status>
  </d:propstat><d:propstat><d:prop><d:getcontentlength/></d:prop>
  <d:status>HTTP/1.1 404 Not Found</d:status></d:propstat></d:response>
 <d:response><d:href>/dav/a%20b/%c3%bc%26.txt</d:href><d:propstat><d:prop><d:resourcetype/>
  <d:getcontentlength>12</d:getcontentlength><d:getetag>&quot;abc&quot;</d:getetag>
  <d:getlastmodified>Sun, 06 Nov 1994 08:49:37 GMT</d:getlastmodified></d:prop>
  <d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>
 <d:response><d:href>/dav/a%20b/sub/</d:href><d:propstat><d:prop><d:resourcetype>
  <d:collection/></d:resourcetype><d:getcontentlength>4096</d:getcontentlength></d:prop>
  <d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>
 <d:response><d:href>/dav/a%20b/secret</d:href><d:status>HTTP/1.1 403 Forbidden</d:status>
 </d:response>
</d:multistatus>"#;
        let (folder, entries) = listing("/dav/a b", answer);
        assert!(folder.unwrap().is_folder());
        let [(file, about_file), (sub, about_sub)] = &entries[..] else { panic!("{entries:?}") };
        assert_eq!((file.as_str(), sub.as_str()), ("ü&.txt", "sub"));
        let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(784_111_777);
        assert_eq!((about_file.size, about_file.modified), (Some(12), Some(modified)));
        assert_eq!(about_file.kind, EntryKind::File);
        assert!(about_file.revision.is_some());
        assert_eq!((about_sub.kind, about_sub.size), (EntryKind::Directory, None));
    }

    #[test]
    fn folders_are_told_from_what_is_in_them() {
        assert_eq!(names("/", &bare(&["/", "/a/", "/b"])), ["a", "b"]);
        assert_eq!(names("/x", &bare(&["/x/a", "/x/"])), ["a"]);
        assert_eq!(names("/x", &bare(&["http://h:8080/x/", "http://h:8080/x/a"])), ["a"]);
        // Nothing but what is in it, or nothing in it.
        assert_eq!(names("/x", &bare(&["/x/a"])), ["a"]);
        assert!(names("/x", &bare(&["/x/"])).is_empty());
        // More than was asked for.
        assert_eq!(names("/x", &bare(&["/x/", "/x/a/", "/x/a/deep"])), ["a"]);
        // By another path, or with an accent that is made up of two characters.
        assert_eq!(names("/proxied/x", &bare(&["/x/", "/x/a", "/x/b/"])), ["a", "b"]);
        assert!(names("/proxied/x", &bare(&["/x/"])).is_empty());
        assert_eq!(names("/", &bare(&["/dav/", "/dav/a", "/dav/b"])), ["a", "b"]);
        assert!(names("/", &bare(&["/dav/"])).is_empty());
        assert_eq!(names("/caf\u{e9}", &bare(&["/cafe%CC%81/", "/cafe%CC%81/a"])), ["a"]);
    }

    #[test]
    fn names_with_slashes_do_not_lead_elsewhere() {
        let answer = bare(&["/x/", "/x/..%2F..%2Fetc", "/x/100%", "/x/%zz"]);
        let mut entries = contents(b"/x", parts(&answer).unwrap()).entries;
        crate::session::sanitize_entries(&mut entries);
        let names: Vec<_> = entries.iter().map(|entry| entry.name.as_slice()).collect();
        assert_eq!(names, [&b"100%"[..], b"%zz"]);
    }

    #[test]
    fn other_servers_are_recognized() {
        for answer in ["<!DOCTYPE html><html><p>Hi</html>", "<html></html>", "", "{}"] {
            let error = parts(answer).unwrap_err();
            assert!(error.message.contains("does not look like a WebDAV server"), "{error}");
        }
    }

    #[test]
    fn space_is_what_is_used_and_what_is_left() {
        let answer = |status: &str, properties: &str| {
            space(&format!(
                "<d:multistatus xmlns:d=\"DAV:\"><d:response><d:href>/</d:href><d:propstat>\
                 <d:prop>{properties}</d:prop><d:status>HTTP/1.1 {status}</d:status></d:propstat>\
                 </d:response></d:multistatus>"
            ))
            .unwrap()
        };
        let available =
            |number: &str| format!("<d:quota-available-bytes>{number}</d:quota-available-bytes>");
        let both = available("30") + "<d:quota-used-bytes>70</d:quota-used-bytes>";
        assert_eq!(answer("200 OK", &both), Some(Space { total: 100, available: 30 }));
        let only = answer("200 OK", &available("30"));
        assert_eq!(only, Some(Space { total: 30, available: 30 }));
        assert_eq!(answer("200 OK", &available("-3")), None);
        assert_eq!(answer("404 Not Found", "<d:quota-available-bytes/>"), None);
    }

    #[test]
    fn failures() {
        let answer = "<D:multistatus xmlns:D=\"DAV:\"><D:response><D:href>/x/a%20b</D:href>\
                      <D:status>HTTP/1.1 423 Locked</D:status></D:response></D:multistatus>";
        assert_eq!(failure(answer).unwrap(), Some((423, "/x/a b".into())));
        let truncated = "<D:multistatus xmlns:D=\"DAV:\"><D:response><D:href>/x/a%20b</D:href>\
                         <D:status>HTTP/1.1 423 Locked</D:status></D:response>";
        assert_eq!(failure(truncated).unwrap_err().kind, ErrorKind::Server);
        assert_eq!(failure("").unwrap_err().kind, ErrorKind::Server);
        let answer = "<d:error xmlns:d=\"DAV:\" xmlns:s=\"http://sabredav.org/ns\">\
                      <s:exception>X</s:exception><s:message>No colons</s:message></d:error>";
        assert_eq!(reason(answer).as_deref(), Some("No colons"));
        assert_eq!(reason("<html/>"), None);
    }

    #[test]
    fn weak_tags_are_no_condition_but_still_a_version() {
        let etag = |etag: &str| {
            let metadata = Metadata::new(EntryKind::File);
            Item { metadata, etag: Some(etag.into()) }.tag().is_some()
        };
        assert!(etag("\"a\"") && !etag("W/\"a\"") && !etag("a"));
        assert_eq!(crate::http::revision("W/\"a\""), crate::http::revision("\"a\""));
    }
}
