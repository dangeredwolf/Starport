//! AWS Signature Version 4, which every S3-compatible server understands.

use std::time::{Duration, SystemTime};

use data_encoding::HEXLOWER;
use hmac::{Hmac, Mac};
use hyper::{
    HeaderMap, Method,
    header::{AUTHORIZATION, HeaderName, HeaderValue},
};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::{Secret, http::encode};

/// In place of a hash of the contents, for files. TLS already protects them on the way, and hashing
/// would mean reading each file twice.
pub const UNSIGNED: &str = "UNSIGNED-PAYLOAD";

#[derive(Clone)]
pub struct Credentials {
    pub access_key: String,
    pub secret_key: Secret,
}

/// As it goes both in the address and in the signature.
pub fn query(parameters: &[(&str, &str)]) -> String {
    let mut encoded: Vec<_> = parameters
        .iter()
        .map(|(name, value)| (encode(name.as_bytes(), false), encode(value.as_bytes(), false)))
        .collect();
    encoded.sort();
    let pairs: Vec<_> = encoded.iter().map(|(name, value)| format!("{name}={value}")).collect();
    pairs.join("&")
}

pub fn hash(contents: &[u8]) -> String {
    HEXLOWER.encode(&Sha256::digest(contents))
}

fn hmac(key: &[u8], message: &str) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("any length will do");
    mac.update(message.as_bytes());
    mac.finalize().into_bytes().into()
}

fn timestamp(now: SystemTime) -> String {
    let now = jiff::Timestamp::try_from(now).unwrap_or_default();
    now.strftime("%Y%m%dT%H%M%SZ").to_string()
}

/// What a signature made at `time` is good for.
fn scope(time: &str, region: &str) -> String {
    format!("{}/{region}/s3/aws4_request", &time[..8])
}

fn signature(canonical: &[u8], credentials: &Credentials, region: &str, time: &str) -> String {
    let scope = scope(time, region);
    let message = format!("AWS4-HMAC-SHA256\n{time}\n{scope}\n{}", hash(canonical));
    let mut start = Zeroizing::new(b"AWS4".to_vec());
    start.extend_from_slice(credentials.secret_key.as_bytes());
    let day = hmac(&start, &time[..8]);
    let key = [region, "s3", "aws4_request"].iter().fold(day, |key, part| hmac(&key, part));
    HEXLOWER.encode(&hmac(&key, &message))
}

/// The query that lets anyone download the file at `path`, which has to be encoded, until
/// `lifetime` is over. `host` is what will be in the `Host` header.
pub fn presign(
    path: &str,
    host: &str,
    credentials: &Credentials,
    region: &str,
    now: SystemTime,
    lifetime: Duration,
) -> String {
    let time = timestamp(now);
    let query = query(&[
        ("X-Amz-Algorithm", "AWS4-HMAC-SHA256"),
        ("X-Amz-Credential", &format!("{}/{}", credentials.access_key, scope(&time, region))),
        ("X-Amz-Date", &time),
        ("X-Amz-Expires", &lifetime.as_secs().to_string()),
        ("X-Amz-SignedHeaders", "host"),
    ]);
    // Browsers and other clients write it like this, whatever it was in the link.
    let host = host.to_ascii_lowercase();
    let canonical = format!("GET\n{path}\n{query}\nhost:{host}\n\nhost\n{UNSIGNED}");
    let signature = signature(canonical.as_bytes(), credentials, region, &time);
    format!("{query}&X-Amz-Signature={signature}")
}

/// Signs a request, including every header that is already there. `path` and `query` have to be
/// encoded.
#[allow(clippy::too_many_arguments)]
pub fn sign(
    method: &Method,
    path: &str,
    query: &str,
    headers: &mut HeaderMap,
    contents: &str,
    credentials: &Credentials,
    region: &str,
    now: SystemTime,
) {
    let time = timestamp(now);
    let mut set = |name: &'static str, value: &str| {
        let value = HeaderValue::from_str(value).expect("nothing but ASCII");
        headers.insert(HeaderName::from_static(name), value);
    };
    set("x-amz-date", &time);
    set("x-amz-content-sha256", contents);

    let mut names: Vec<_> = headers.keys().map(HeaderName::as_str).collect();
    names.sort_unstable();
    let signed = names.join(";");
    let mut canonical = format!("{method}\n{path}\n{query}\n").into_bytes();
    for name in names {
        let value = headers[name].as_bytes().split(|b| *b == b' ').filter(|word| !word.is_empty());
        canonical.extend_from_slice(name.as_bytes());
        canonical.push(b':');
        canonical.extend_from_slice(&value.collect::<Vec<_>>().join(&b' '));
        canonical.push(b'\n');
    }
    canonical.extend_from_slice(format!("\n{signed}\n{contents}").as_bytes());

    let scope = scope(&time, region);
    let signature = signature(&canonical, credentials, region, &time);
    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope},SignedHeaders={signed},Signature={signature}",
        credentials.access_key
    );
    if let Ok(mut value) = HeaderValue::from_str(&authorization) {
        value.set_sensitive(true);
        headers.insert(AUTHORIZATION, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The examples in Amazon's documentation of the signature.
    #[test]
    fn agrees_with_amazon() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_369_353_600);
        let signature = |method: Method,
                         path: &[u8],
                         parameters: &[(&str, &str)],
                         extra: &[(&'static str, &'static str)],
                         contents: &str| {
            let mut headers = HeaderMap::new();
            headers.insert("host", HeaderValue::from_static("examplebucket.s3.amazonaws.com"));
            for (name, value) in extra {
                headers.insert(HeaderName::from_static(name), HeaderValue::from_static(value));
            }
            let credentials = Credentials {
                access_key: "AKIAIOSFODNN7EXAMPLE".into(),
                secret_key: Secret::new("wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into()),
            };
            let (path, query) = (encode(path, true), query(parameters));
            let contents = hash(contents.as_bytes());
            let region = "us-east-1";
            sign(&method, &path, &query, &mut headers, &contents, &credentials, region, now);
            let value = headers[AUTHORIZATION].to_str().unwrap();
            value.rsplit_once('=').unwrap().1.to_owned()
        };
        assert_eq!(
            signature(Method::GET, b"/test.txt", &[], &[("range", "bytes=0-9")], ""),
            "f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
        assert_eq!(
            signature(
                Method::PUT,
                b"/test$file.text",
                &[],
                &[
                    ("date", "Fri, 24 May 2013 00:00:00 GMT"),
                    ("x-amz-storage-class", "REDUCED_REDUNDANCY"),
                ],
                "Welcome to Amazon S3."
            ),
            "98ad721746da40c64f1a55b78f14c238d841ea1380cd77a1b5971af0ece108bd"
        );
        assert_eq!(
            signature(Method::GET, b"/", &[("lifecycle", "")], &[], ""),
            "fea454ca298b7da1c68078a5d1bdbfbbe0d65c699e0f91ac7a200a0136783543"
        );
        assert_eq!(
            signature(Method::GET, b"/", &[("prefix", "J"), ("max-keys", "2")], &[], ""),
            "34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7"
        );
    }

    /// Also from there.
    #[test]
    fn links_agree_with_amazon() {
        let credentials = Credentials {
            access_key: "AKIAIOSFODNN7EXAMPLE".into(),
            secret_key: Secret::new("wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into()),
        };
        let query = presign(
            "/test.txt",
            "examplebucket.s3.amazonaws.com",
            &credentials,
            "us-east-1",
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_369_353_600),
            Duration::from_secs(86400),
        );
        assert_eq!(
            query,
            "X-Amz-Algorithm=AWS4-HMAC-SHA256\
             &X-Amz-Credential=AKIAIOSFODNN7EXAMPLE%2F20130524%2Fus-east-1%2Fs3%2Faws4_request\
             &X-Amz-Date=20130524T000000Z&X-Amz-Expires=86400&X-Amz-SignedHeaders=host\
             &X-Amz-Signature=aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404"
        );
    }

    #[test]
    fn names_are_encoded_byte_by_byte() {
        assert_eq!(encode("a b/ü+~".as_bytes(), true), "a%20b/%C3%BC%2B~");
        assert_eq!(encode(b"a/\xe9", false), "a%2F%E9");
        assert_eq!(
            query(&[("prefix", "a b&c"), ("list-type", "2")]),
            "list-type=2&prefix=a%20b%26c"
        );
    }
}
