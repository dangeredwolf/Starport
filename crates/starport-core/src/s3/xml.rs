//! What servers answer, as far as it matters here.

use std::{fmt::Write as _, time::SystemTime};

use percent_encoding::percent_decode_str;
use roxmltree::{Document, Node};
use starport_text::text;

use crate::{
    Error, ErrorKind, Result,
    xml::{children, text},
};

#[derive(Debug, PartialEq, Eq)]
pub struct Bucket {
    pub name: String,
    pub created: Option<SystemTime>,
}

#[derive(Debug, Default)]
pub struct Listing {
    /// Everything that keys have in common up to the next slash, which is included.
    pub folders: Vec<Vec<u8>>,
    pub files: Vec<Object>,
    /// Where to go on, if this is not all.
    pub next: Option<String>,
}

#[derive(Debug)]
pub struct Object {
    pub key: Vec<u8>,
    pub size: Option<u64>,
    pub modified: Option<SystemTime>,
    pub etag: Option<String>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Fault {
    pub code: String,
    pub message: String,
    /// The one that the request should have been meant for.
    pub region: Option<String>,
}

fn time(text: &str) -> Option<SystemTime> {
    let time: jiff::Timestamp = text.trim().parse().ok()?;
    // Asking for a single file gives whole seconds, so more would only look like a difference.
    jiff::Timestamp::from_second(time.as_second()).ok()?.try_into().ok()
}

fn parse<'a>(answer: &'a str, expected: &str) -> Result<Document<'a>> {
    crate::xml::parse(answer, expected).map_err(|problem| {
        Error::new(
            ErrorKind::Unsupported,
            text!("this does not look like an S3 server ({problem})"),
        )
    })
}

pub fn buckets(answer: &str) -> Result<(Vec<Bucket>, Option<String>)> {
    let document = parse(answer, "ListAllMyBucketsResult")?;
    let root = document.root_element();
    let buckets = children(root, "Buckets")
        .flat_map(|list| children(list, "Bucket"))
        .filter_map(|bucket| {
            let created = text(bucket, "CreationDate").and_then(time);
            Some(Bucket { name: text(bucket, "Name")?.to_owned(), created })
        })
        .collect();
    Ok((buckets, text(root, "ContinuationToken").map(Into::into)))
}

pub fn listing(answer: &str) -> Result<Listing> {
    let document = parse(answer, "ListBucketResult")?;
    let root = document.root_element();
    let is_encoded = text(root, "EncodingType") == Some("url");
    let key = |node, name| {
        let key = text(node, name)?;
        Some(if is_encoded { decode(key) } else { key.as_bytes().to_vec() })
    };
    let folders =
        children(root, "CommonPrefixes").filter_map(|folder| key(folder, "Prefix")).collect();
    let files = children(root, "Contents")
        .filter_map(|file| {
            Some(Object {
                key: key(file, "Key")?,
                size: text(file, "Size").and_then(|size| size.trim().parse().ok()),
                modified: text(file, "LastModified").and_then(time),
                etag: text(file, "ETag").map(|tag| tag.trim().to_owned()),
            })
        })
        .collect();
    let next = text(root, "NextContinuationToken").map(ToOwned::to_owned);
    if next.is_none() && text(root, "IsTruncated") == Some("true") {
        // Better than to quietly show a folder with files missing.
        return Err(Error::new(
            ErrorKind::Unsupported,
            text!("the server left out files without saying how to get at them"),
        ));
    }
    Ok(Listing { folders, files, next })
}

pub fn upload_id(answer: &str) -> Result<String> {
    let document = parse(answer, "InitiateMultipartUploadResult")?;
    text(document.root_element(), "UploadId")
        .map(Into::into)
        .ok_or_else(|| Error::new(ErrorKind::Server, text!("the server didn't name the upload")))
}

/// The `ETag` of a part that was copied.
pub fn copied_part(answer: &str) -> Result<String> {
    let document = parse(answer, "CopyPartResult")?;
    text(document.root_element(), "ETag")
        .map(Into::into)
        .ok_or_else(|| Error::new(ErrorKind::Server, text!("the server didn't confirm the copy")))
}

/// The `ETag` of a whole file that was copied or put together, if the server says.
pub fn stored(answer: &str, expected: &str) -> Result<Option<String>> {
    let document = parse(answer, expected)?;
    Ok(text(document.root_element(), "ETag").map(|tag| tag.trim().to_owned()))
}

pub fn fault(answer: &str) -> Option<Fault> {
    let document = Document::parse(answer).ok()?;
    let root = document.root_element();
    (root.tag_name().name() == "Error").then(|| {
        let part = |name| text(root, name).unwrap_or_default().trim().to_owned();
        let region = Some(part("Region")).filter(|region| !region.is_empty());
        Fault { code: part("Code"), message: part("Message"), region }
    })
}

/// Whether an access control list lets everyone read.
pub fn is_public(answer: &str) -> bool {
    let everyone = |grant: Node<'_, '_>| {
        let has = |name: &str, value: &str| {
            grant.descendants().any(|part| {
                part.tag_name().name() == name && part.text().is_some_and(|t| t.trim() == value)
            })
        };
        has("URI", "http://acs.amazonaws.com/groups/global/AllUsers")
            && (has("Permission", "READ") || has("Permission", "FULL_CONTROL"))
    };
    Document::parse(answer).is_ok_and(|document| {
        document.descendants().filter(|node| node.tag_name().name() == "Grant").any(everyone)
    })
}

/// The keys and values of a file's tags.
pub fn tags(answer: &str) -> Vec<(String, String)> {
    let Ok(document) = Document::parse(answer) else { return vec![] };
    let tags = document.descendants().filter(|node| node.tag_name().name() == "Tag");
    tags.filter_map(|tag| {
        Some((text(tag, "Key")?.to_owned(), text(tag, "Value").unwrap_or_default().to_owned()))
    })
    .collect()
}

/// The list of parts that make up a file, by their `ETag`s.
pub fn parts(tags: &[String]) -> String {
    let mut text = String::from("<CompleteMultipartUpload>");
    for (index, tag) in tags.iter().enumerate() {
        let tag = tag.replace('&', "&amp;").replace('<', "&lt;");
        let number = index + 1;
        write!(text, "<Part><PartNumber>{number}</PartNumber><ETag>{tag}</ETag></Part>")
            .expect("memory is enough");
    }
    text + "</CompleteMultipartUpload>"
}

/// Keys may contain what XML cannot, so we ask for them to be encoded like in a web form.
fn decode(text: &str) -> Vec<u8> {
    percent_decode_str(&text.replace('+', " ")).collect()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn listings() {
        let answer = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Name>b</Name><Prefix>a%26b/</Prefix><KeyCount>2</KeyCount><IsTruncated>true</IsTruncated>
  <EncodingType>url</EncodingType><NextContinuationToken>1/x==</NextContinuationToken>
  <Contents><Key>a%26b/one+%2B%0A%C3%BC.txt</Key><LastModified>2009-10-12T17:50:30.123Z</LastModified>
    <ETag>"fba9dede5f27731c9771645a39863328"</ETag><Size>434234</Size><StorageClass>STANDARD</StorageClass>
  </Contents>
  <Contents><Key>a%26b/two</Key><Size>0</Size><StorageClass>GLACIER</StorageClass></Contents>
  <CommonPrefixes><Prefix>a%26b/sub/</Prefix></CommonPrefixes>
</ListBucketResult>"#;
        let listing = listing(answer).unwrap();
        assert_eq!(listing.folders, [b"a&b/sub/"]);
        assert_eq!(listing.next.as_deref(), Some("1/x=="));
        let [one, two] = &listing.files[..] else { panic!("{listing:?}") };
        assert_eq!(one.key, "a&b/one +\nü.txt".as_bytes());
        assert_eq!(one.size, Some(434_234));
        let expected = SystemTime::UNIX_EPOCH + Duration::from_secs(1_255_369_830);
        assert_eq!(one.modified, Some(expected));
        assert_eq!(two.modified, None);
    }

    #[test]
    fn keys_that_are_not_encoded_are_left_alone() {
        let answer =
            "<ListBucketResult><Contents><Key>100%25+1</Key></Contents></ListBucketResult>";
        assert_eq!(listing(answer).unwrap().files[0].key, b"100%25+1");
    }

    #[test]
    fn incomplete_listings_do_not_pass_for_complete() {
        let answer = "<ListBucketResult><IsTruncated>true</IsTruncated></ListBucketResult>";
        assert_eq!(listing(answer).unwrap_err().kind, ErrorKind::Unsupported);
    }

    #[test]
    fn other_servers_are_recognized() {
        for answer in ["<!DOCTYPE html><html><p>Hi</html>", "<html></html>", "", "{}"] {
            let error = buckets(answer).unwrap_err();
            assert!(error.message.contains("does not look like an S3 server"), "{error}");
        }
    }

    #[test]
    fn faults() {
        let answer = "<Error><Code>AuthorizationHeaderMalformed</Code><Message>Wrong region\
                      </Message><Region>eu-west-1</Region></Error>";
        let fault = fault(answer).unwrap();
        assert_eq!(fault.code, "AuthorizationHeaderMalformed");
        assert_eq!(fault.region.as_deref(), Some("eu-west-1"));
        assert_eq!(super::fault("<CopyObjectResult/>"), None);
        assert_eq!(super::fault("Bad Gateway"), None);
    }

    #[test]
    fn tags_of_copies() {
        let answer = "<CopyObjectResult><ETag>&quot;1a&quot;</ETag></CopyObjectResult>";
        assert_eq!(stored(answer, "CopyObjectResult").unwrap().as_deref(), Some("\"1a\""));
        assert_eq!(stored("<CopyObjectResult/>", "CopyObjectResult").unwrap(), None);
        assert!(stored("", "CopyObjectResult").is_err());
        assert!(stored(answer, "CompleteMultipartUploadResult").is_err());
    }

    #[test]
    fn who_may_read() {
        let list = |grants: &str| {
            format!(
                r#"<AccessControlPolicy xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
                <Owner><ID>me</ID></Owner><AccessControlList><Grant><Grantee xsi:type="CanonicalUser">
                <ID>me</ID></Grantee><Permission>FULL_CONTROL</Permission></Grant>{grants}
                </AccessControlList></AccessControlPolicy>"#
            )
        };
        let everyone = |permission: &str| {
            format!(
                r#"<Grant><Grantee xsi:type="Group">
                <URI>http://acs.amazonaws.com/groups/global/AllUsers</URI></Grantee>
                <Permission>{permission}</Permission></Grant>"#
            )
        };
        assert!(!is_public(&list("")));
        assert!(is_public(&list(&everyone("READ"))));
        assert!(!is_public(&list(&everyone("READ_ACP"))));
    }
}
