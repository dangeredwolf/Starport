//! What S3 servers do now and then, or only some of them. A made-up one does it on demand here; see
//! servers.rs for real ones.

mod common;
#[path = "common/http.rs"]
mod http;
#[path = "common/journal.rs"]
mod journal;

use std::{
    collections::BTreeMap,
    fmt::Debug,
    fs,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
    time::Duration,
};

use common::*;
use http::*;
use starport_core::{
    EntryKind, ErrorKind, Expect, Session, TrustDecision, download,
    s3::{S3Connector, S3Target},
    upload,
};

fn refuse(status: u16, code: &str) -> Answer {
    answer(status, format!("<Error><Code>{code}</Code><Message>it said {code}</Message></Error>"))
}

/// Has one bucket, and believes anyone.
struct Server {
    port: u16,
    state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
    files: BTreeMap<String, Vec<u8>>,
    parts: BTreeMap<String, Vec<u8>>,
    requests: Vec<Request>,
}

impl Server {
    /// `quirks` also gets to know how many requests there have been before.
    async fn start(quirks: impl Fn(usize, &Request) -> Quirk + Send + Sync + 'static) -> Self {
        let state: Arc<Mutex<State>> = Arc::default();
        let port = serve(state.clone(), quirks).await;
        Self { port, state }
    }

    fn session(&self, script: &Arc<Script>) -> Session {
        let target = S3Target {
            // As names below it are the same machine.
            host: "localhost".into(),
            port: Some(self.port),
            access_key: Some("alice".into()),
            region: None,
            encrypted: false,
        };
        Session::new(S3Connector::new(target, script.clone()).unwrap(), 4)
    }

    fn put(&self, name: &str, contents: &str) {
        self.state.lock().unwrap().put(name, contents);
    }

    fn files(&self) -> Vec<String> {
        self.state.lock().unwrap().files.keys().cloned().collect()
    }

    fn contents(&self, name: &str) -> String {
        String::from_utf8(self.state.lock().unwrap().files[name].clone()).unwrap()
    }

    fn requests(&self) -> Vec<Request> {
        self.state.lock().unwrap().requests.clone()
    }

    fn count(&self, summary: &str) -> usize {
        self.requests().iter().filter(|request| request.summary() == summary).count()
    }
}

impl Storage for State {
    fn requests(&mut self) -> &mut Vec<Request> {
        &mut self.requests
    }

    fn put(&mut self, name: &str, contents: &str) {
        self.files.insert(name.into(), contents.into());
    }

    fn perform(&mut self, request: &Request) -> Answer {
        // Whether the bucket is in the path or in the name of the host.
        let host = request.header("host");
        let path = match host.strip_prefix("files.") {
            Some(_) => request.path.strip_prefix('/').unwrap().to_owned(),
            None => match request.path.strip_prefix("/files") {
                Some(key) => key.trim_start_matches('/').to_owned(),
                None => {
                    let list = "<ListAllMyBucketsResult><Buckets><Bucket><Name>files</Name></Bucket>\
                                </Buckets></ListAllMyBucketsResult>";
                    return answer(200, list);
                }
            },
        };
        let there = self.files.get(&path).cloned();
        let is_met = match (request.header("if-none-match"), request.header("if-match")) {
            ("*", _) => there.is_none(),
            (_, "") => true,
            (_, wanted) => there.as_ref().is_some_and(|contents| tag(contents) == wanted),
        };
        if !is_met {
            return refuse(412, "PreconditionFailed");
        }
        match request.method.as_str() {
            "GET" if path.is_empty() => {
                let prefix = &request.query["prefix"];
                let mut list = "<ListBucketResult><IsTruncated>false</IsTruncated>".to_owned();
                let mut folders = vec![];
                for (key, contents) in self.files.iter().filter(|(key, _)| key.starts_with(prefix))
                {
                    let rest = &key[prefix.len()..];
                    match rest.split_once('/') {
                        Some((folder, _)) if request.has("delimiter") => {
                            folders.push(format!("{prefix}{folder}/"));
                        }
                        _ => {
                            let size = contents.len();
                            list += &format!(
                                "<Contents><Key>{key}</Key><Size>{size}</Size></Contents>"
                            );
                        }
                    }
                }
                folders.dedup();
                for folder in folders {
                    list += &format!("<CommonPrefixes><Prefix>{folder}</Prefix></CommonPrefixes>");
                }
                answer(200, list + "</ListBucketResult>")
            }
            "GET" if request.has("acl") => refuse(501, "NotImplemented"),
            "GET" | "HEAD" => {
                let Some(contents) = there else { return refuse(404, "NoSuchKey") };
                let etag = ("etag", tag(&contents));
                if request.method == "HEAD" {
                    let size = ("content-length", contents.len().to_string());
                    return Answer { status: 200, headers: vec![etag, size], body: vec![] };
                }
                let range = request.header("range").strip_prefix("bytes=");
                let start = range.and_then(|range| range.trim_end_matches('-').parse().ok());
                let body = contents[start.unwrap_or(0)..].to_vec();
                let status = if start.is_some() { 206 } else { 200 };
                Answer { status, headers: vec![etag], body }
            }
            "PUT" if request.has("partNumber") => {
                if !self.parts.contains_key("begun") {
                    return refuse(404, "NoSuchUpload");
                }
                let number: u32 = request.query["partNumber"].parse().unwrap();
                self.parts.insert(format!("part{number:05}"), request.body.clone());
                Answer { status: 200, headers: vec![("etag", tag(&request.body))], body: vec![] }
            }
            "PUT" => {
                let contents = match request.header("x-amz-copy-source") {
                    "" => request.body.clone(),
                    source => self.files[source.strip_prefix("/files/").unwrap()].clone(),
                };
                let etag = tag(&contents);
                self.files.insert(path, contents);
                let body = format!("<CopyObjectResult><ETag>{etag}</ETag></CopyObjectResult>");
                Answer { status: 200, headers: vec![("etag", etag)], body: body.into() }
            }
            "POST" if request.has("uploads") => {
                self.parts = BTreeMap::from([("begun".into(), vec![])]);
                answer(
                    200,
                    "<InitiateMultipartUploadResult><UploadId>1</UploadId>\
                     </InitiateMultipartUploadResult>",
                )
            }
            "POST" => match self.parts.remove("begun") {
                Some(_) => {
                    let parts = std::mem::take(&mut self.parts);
                    self.files.insert(path, parts.into_values().flatten().collect());
                    answer(200, "<CompleteMultipartUploadResult></CompleteMultipartUploadResult>")
                }
                None => refuse(404, "NoSuchUpload"),
            },
            "DELETE" if request.has("uploadId") => {
                self.parts.clear();
                answer(204, "")
            }
            "DELETE" => {
                self.files.remove(&path);
                answer(204, "")
            }
            _ => refuse(405, "MethodNotAllowed"),
        }
    }
}

fn target(port: u16) -> S3Target {
    S3Target {
        host: "localhost".into(),
        port: Some(port),
        access_key: Some("alice".into()),
        region: None,
        encrypted: false,
    }
}

/// Drops `work` once `is_time`, which has to come before it is done.
async fn cancel_when<T: Debug>(work: impl Future<Output = T>, is_time: impl Fn() -> bool) {
    let wait = async {
        while !is_time() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        biased;
        result = work => panic!("over before it was cancelled: {result:?}"),
        waited = tokio::time::timeout(Duration::from_secs(60), wait) => waited.unwrap(),
    }
}

fn knowing() -> Arc<Script> {
    Script::new(&["wonderland"], None)
}

const SMALL: usize = 1000;
/// Two parts.
const LARGE: usize = 20_000_000;

#[tokio::test]
async fn conditions_are_not_required() {
    for (status, code) in [(501, "NotImplemented"), (400, "InvalidArgument")] {
        let server = Server::start(move |_, request| match request.has_condition() {
            true if request.method != "GET" => Quirk::Instead(refuse(status, code)),
            _ => Quirk::Nothing,
        })
        .await;
        for size in [SMALL, LARGE] {
            // Of its own each time, as it is enough to find out once.
            let session = server.session(&knowing());
            let (_dir, source, data) = local(size);
            let file = format!("/files/{size}").as_str().into();
            let stored = upload(&session, &source, &file, Expect::Absent, |_| {}).await.unwrap();
            assert_eq!(server.state.lock().unwrap().files[&size.to_string()], data);
            // It still looks first.
            let error = upload(&session, &source, &file, Expect::Absent, |_| {}).await.unwrap_err();
            assert_eq!(error.kind, ErrorKind::AlreadyExists, "{error}");
            let expect = Expect::Unchanged(stored.fingerprint());
            fs::write(&source, "other").unwrap();
            upload(&session, &source, &file, expect, |_| {}).await.unwrap();
            let error = upload(&session, &source, &file, expect, |_| {}).await;
            // The same content is no conflict.
            assert!(error.is_ok(), "{error:?}");
            fs::write(&source, "different").unwrap();
            let error = upload(&session, &source, &file, expect, |_| {}).await.unwrap_err();
            assert_eq!(error.kind, ErrorKind::RemoteChanged, "{error}");
        }
        let requests = server.requests();
        let tries = requests.iter().filter(|r| r.method != "GET" && r.has_condition());
        assert_eq!(tries.count(), 2);
    }
}

#[tokio::test]
async fn uploads_of_which_we_never_hear_that_they_succeeded() {
    for (size, summary) in [(SMALL, "PUT /files/new"), (LARGE, "POST /files/new uploadId")] {
        for expect in [Expect::Absent, Expect::Anything] {
            let is_broken = Mutex::new(false);
            let server = Server::start(move |_, request| {
                let mut is_broken = is_broken.lock().unwrap();
                match request.summary() == summary && !std::mem::replace(&mut *is_broken, true) {
                    true => Quirk::Unheard,
                    false => Quirk::Nothing,
                }
            })
            .await;
            let session = server.session(&knowing());
            session.connect().await.unwrap();
            let (_dir, source, data) = local(size);
            let stored = upload(&session, &source, &"/files/new".into(), expect, |_| {}).await;
            assert_eq!(stored.unwrap().size, Some(size as u64));
            assert_eq!(server.state.lock().unwrap().files["new"], data);
        }
    }
}

#[tokio::test]
async fn busy_servers_are_asked_again() {
    let server = Server::start(|number, _| match number % 3 {
        0 => Quirk::Instead(refuse(503, "SlowDown")),
        _ => Quirk::Nothing,
    })
    .await;
    server.put("a", "content");
    let session = server.session(&knowing());
    let entries = session.list(&"/files".into()).await.unwrap();
    assert_eq!(entries[0].name, b"a");
    let (_dir, source, _) = local(SMALL);
    upload(&session, &source, &"/files/b".into(), Expect::Absent, |_| {}).await.unwrap();
    assert_eq!(server.files(), ["a", "b"]);
}

#[tokio::test]
async fn servers_that_hang_up_after_every_answer() {
    let server = Server::start(|_, _| Quirk::HangUp).await;
    server.put("a/b", "content");
    let script = knowing();
    let session = server.session(&script);
    for _ in 0..5 {
        assert_eq!(session.list(&"/files/a".into()).await.unwrap()[0].name, b"b");
    }
    let (dir, source, data) = local(LARGE);
    upload(&session, &source, &"/files/a/c".into(), Expect::Absent, |_| {}).await.unwrap();
    let copy = dir.path().join("copy");
    download(&session, &"/files/a/c".into(), &copy, |_| {}).await.unwrap();
    assert!(fs::read(&copy).unwrap() == data);
    assert_eq!(script.asked(), ["password"]);
}

#[tokio::test]
async fn links_to_files() {
    const HOUR: Duration = Duration::from_secs(60 * 60);
    let server = Server::start(|_, request| match request.path.as_str() {
        "/files/secret" => Quirk::Instead(refuse(403, "AccessDenied")),
        _ => Quirk::Nothing,
    })
    .await;
    server.put("a b/ü?.txt", "content");
    server.put("a%20b/%C3%BC%3F.txt", "content");
    let session = server.session(&knowing());
    assert!(session.supports_links());
    let link = session.link(&"/files/a b/ü?.txt".into(), HOUR).await.unwrap();
    let (address, query) = link.split_once('?').unwrap();
    let port = server.port;
    assert_eq!(address, format!("http://localhost:{port}/files/a%20b/%C3%BC%3F.txt"));
    assert!(query.contains("X-Amz-Credential=alice%2F"), "{query}");
    assert!(query.contains("&X-Amz-Expires=3600&"), "{query}");
    assert!(!link.contains("wonderland"));

    for (path, lifetime, kind) in [
        ("/files/none", HOUR, ErrorKind::NotFound),
        ("/files/secret", HOUR, ErrorKind::PermissionDenied),
        ("/files", HOUR, ErrorKind::Unsupported),
        ("/files/a b/ü?.txt", HOUR * 24 * 7 + Duration::from_secs(1), ErrorKind::InvalidInput),
        ("/files/a b/ü?.txt", Duration::ZERO, ErrorKind::InvalidInput),
    ] {
        let error = session.link(&path.into(), lifetime).await.unwrap_err();
        assert_eq!(error.kind, kind, "{path}: {error}");
    }

    // What is open to everyone needs no signature.
    let target = S3Target {
        host: "localhost".into(),
        port: Some(port),
        access_key: None,
        region: None,
        encrypted: false,
    };
    let session = Session::new(S3Connector::new(target, knowing()).unwrap(), 4);
    session.head_for(&"/files".into());
    let link = session.link(&"/files/a b/ü?.txt".into(), HOUR).await.unwrap();
    assert_eq!(link, address);
}

/// Both are lost with every new version and every copy unless they are asked for again.
#[tokio::test]
async fn public_files_stay_public_and_cheap_ones_cheap() {
    let server = Server::start(|_, request| match (request.method.as_str(), request.has("acl")) {
        ("GET", true) if request.path == "/files/public" => Quirk::Instead(answer(
            200,
            "<AccessControlPolicy><AccessControlList><Grant><Grantee>\
                 <URI>http://acs.amazonaws.com/groups/global/AllUsers</URI></Grantee>\
                 <Permission>READ</Permission></Grant></AccessControlList></AccessControlPolicy>",
        )),
        ("GET", true) => Quirk::Instead(answer(
            200,
            "<AccessControlPolicy><AccessControlList></AccessControlList></AccessControlPolicy>",
        )),
        ("HEAD", _) if ["/files/public", "/files/private"].contains(&request.path.as_str()) => {
            Quirk::Instead(Answer {
                status: 200,
                headers: vec![
                    ("content-length", "3".into()),
                    ("x-amz-storage-class", "STANDARD_IA".into()),
                ],
                body: vec![],
            })
        }
        _ => Quirk::Nothing,
    })
    .await;
    let session = server.session(&knowing());
    let (_dir, source, _) = local(3);
    for (name, list) in [("public", "public-read"), ("private", "")] {
        server.put(name, "old");
        let (file, copy) = (format!("/files/{name}"), format!("/files/{name}-copy"));
        upload(&session, &source, &file.as_str().into(), Expect::Anything, |_| {}).await.unwrap();
        session.rename(&file.as_str().into(), &copy.as_str().into(), false).await.unwrap();
        let requests = server.requests();
        for path in [file, copy] {
            let stored = requests.iter().find(|r| r.method == "PUT" && r.path == path).unwrap();
            assert_eq!(stored.header("x-amz-acl"), list, "{path}");
            assert_eq!(stored.header("x-amz-storage-class"), "STANDARD_IA", "{path}");
        }
    }
}

/// Copying may take long, so servers begin with “200 OK” before they know.
#[tokio::test]
async fn failing_to_move_a_folder_leaves_it_as_it_was() {
    let server = Server::start(|_, request| match request.summary().as_str() {
        "PUT /files/to/3" => Quirk::Instead(refuse(200, "AccessDenied")),
        _ => Quirk::Nothing,
    })
    .await;
    let names = ["from/", "from/1", "from/2", "from/3", "from/4", "from/deep/5"];
    for name in names {
        server.put(name, name);
    }
    let session = server.session(&knowing());
    let error =
        session.rename(&"/files/from".into(), &"/files/to".into(), false).await.unwrap_err();
    assert!(error.message.contains("/files/to/3"), "{error}");
    assert_eq!(server.files(), names);

    let error =
        session.rename(&"/files/from/3".into(), &"/files/to/3".into(), false).await.unwrap_err();
    assert!(error.message.contains("/files/to/3"), "{error}");
    assert_eq!(server.files(), names);
}

/// Somebody saves `a` right before the first request like `summary` that comes after copying it. The
/// last look at it notices some of that, and only the server the rest.
#[tokio::test]
async fn moving_a_file_keeps_what_others_save_in_the_meantime() {
    for summary in ["HEAD /files/a", "DELETE /files/a"] {
        for replace in [false, true] {
            let (is_copied, is_changed) = (AtomicBool::new(false), AtomicBool::new(false));
            let server = Server::start(move |_, request| {
                if request.method == "PUT" {
                    is_copied.store(true, SeqCst);
                }
                let is_time = is_copied.load(SeqCst) && request.summary() == summary;
                match is_time && !is_changed.swap(true, SeqCst) {
                    true => Quirk::Change("a", "newer".into()),
                    false => Quirk::Nothing,
                }
            })
            .await;
            server.put("a", "old");
            let session = server.session(&knowing());
            let error = session.rename(&"/files/a".into(), &"/files/b".into(), replace).await;
            let error = error.unwrap_err();
            assert_eq!(error.kind, ErrorKind::RemoteChanged, "{error}");
            assert_eq!(server.contents("a"), "newer");
            // What it replaced is lost already, so then the copy is better than nothing.
            let expected: &[_] = if replace { &["a", "b"] } else { &["a"] };
            assert_eq!(server.files(), expected, "{summary}");
        }
    }
}

/// The original and the copy are the same file then, so deleting the original would leave nothing.
#[tokio::test]
async fn moving_a_file_to_where_it_is_keeps_it() {
    let server = Server::start(|_, _| Quirk::Nothing).await;
    for name in ["a", "folder/b"] {
        server.put(name, "content");
    }
    let session = server.session(&knowing());
    let file = "/files/a".into();
    // Both lead to the same key.
    for to in ["/files/a", "files/a"] {
        let to = to.into();
        session.rename(&file, &to, true).await.unwrap();
        assert_eq!(server.files(), ["a", "folder/b"]);
        session.rename_entry(&file, EntryKind::File, &to, true).await.unwrap();
        assert_eq!(server.files(), ["a", "folder/b"]);
        let error = session.rename(&file, &to, false).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::AlreadyExists, "{error}");
    }
    assert_eq!(server.contents("a"), "content");
    let folder = "/files/folder".into();
    let error = session.rename(&folder, &folder, true).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::AlreadyExists, "{error}");
    let missing = "/files/missing".into();
    let error = session.rename(&missing, &missing, true).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::NotFound, "{error}");
    assert_eq!(server.files(), ["a", "folder/b"]);
    let is_change = |request: &Request| ["PUT", "POST", "DELETE"].contains(&&*request.method);
    assert!(!server.requests().iter().any(is_change));
}

#[tokio::test]
async fn moving_a_folder_keeps_what_others_save_in_the_meantime() {
    let is_changed = AtomicBool::new(false);
    let server = Server::start(move |_, request| {
        let is_time = request.summary() == "DELETE /files/from/2";
        match is_time && !is_changed.swap(true, SeqCst) {
            true => Quirk::Change("from/2", "newer".into()),
            false => Quirk::Nothing,
        }
    })
    .await;
    for name in ["from/", "from/1", "from/2", "from/3", "from/deep/4"] {
        server.put(name, name);
    }
    let session = server.session(&knowing());
    let error =
        session.rename(&"/files/from".into(), &"/files/to".into(), false).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::RemoteChanged, "{error}");
    assert!(error.message.contains("/files/from/2"), "{error}");
    assert_eq!(server.files(), ["from/2", "to/", "to/1", "to/2", "to/3", "to/deep/4"]);
    assert_eq!(server.contents("from/2"), "newer");
    assert_eq!(server.contents("to/2"), "from/2");
}

/// Such as versitygw, where what stands for a folder is one.
#[tokio::test]
async fn folders_with_dates_that_change_by_themselves_can_be_moved() {
    let seconds = AtomicUsize::new(10);
    let server = Server::start(move |_, request| match request.summary().as_str() {
        "HEAD /files/from/" => {
            let date = format!("Sat, 26 Dec 2026 12:00:{} GMT", seconds.fetch_add(1, SeqCst));
            let headers =
                vec![("etag", tag(b"")), ("content-length", "0".into()), ("last-modified", date)];
            Quirk::Instead(Answer { status: 200, headers, body: vec![] })
        }
        _ => Quirk::Nothing,
    })
    .await;
    for name in ["from/", "from/1"] {
        server.put(name, "");
    }
    let session = server.session(&knowing());
    session.rename(&"/files/from".into(), &"/files/to".into(), false).await.unwrap();
    assert_eq!(server.files(), ["to/", "to/1"]);
}

/// One is there before it could be copied, and the other replaces a copy.
#[tokio::test]
async fn failing_to_move_a_folder_deletes_nothing_but_copies() {
    let is_changed = AtomicBool::new(false);
    let server = Server::start(move |_, request| match request.summary().as_str() {
        "HEAD /files/from/3" => Quirk::Change("to/3", "theirs".into()),
        "PUT /files/to/3" => Quirk::Instead(refuse(200, "AccessDenied")),
        "DELETE /files/to/1" if !is_changed.swap(true, SeqCst) => {
            Quirk::Change("to/1", "theirs".into())
        }
        _ => Quirk::Nothing,
    })
    .await;
    let names = ["from/1", "from/2", "from/3"];
    for name in names {
        server.put(name, name);
    }
    let session = server.session(&knowing());
    let error =
        session.rename(&"/files/from".into(), &"/files/to".into(), false).await.unwrap_err();
    assert!(error.message.starts_with("/files/to/3"), "{error}");
    assert_eq!(server.files(), ["from/1", "from/2", "from/3", "to/1", "to/3"]);
    assert_eq!(server.contents("to/1"), "theirs");
    assert_eq!(server.contents("to/3"), "theirs");
}

#[tokio::test]
async fn moves_of_which_we_never_hear_that_they_succeeded() {
    // Whether that copy is ours is anyone's guess, so it stays, but not in secret.
    let server = Server::start(|_, request| match request.summary().as_str() {
        "PUT /files/to/2" => Quirk::Unheard,
        _ => Quirk::Nothing,
    })
    .await;
    for name in ["from/1", "from/2"] {
        server.put(name, name);
    }
    let session = server.session(&knowing());
    let error =
        session.rename(&"/files/from".into(), &"/files/to".into(), false).await.unwrap_err();
    assert!(error.message.contains("some of /files/from has been copied"), "{error}");
    assert_eq!(server.files(), ["from/1", "from/2", "to/2"]);

    // The original may be gone, so the copy has to stay.
    let server = Server::start(|_, request| match request.summary().as_str() {
        "DELETE /files/a" => Quirk::Unheard,
        _ => Quirk::Nothing,
    })
    .await;
    server.put("a", "content");
    let session = server.session(&knowing());
    let error = session.rename(&"/files/a".into(), &"/files/b".into(), false).await.unwrap_err();
    assert!(error.message.contains("couldn't delete the original"), "{error}");
    assert_eq!(server.files(), ["b"]);
}

/// It still looks first then.
#[tokio::test]
async fn moving_does_not_require_conditions() {
    for (status, code) in [(501, "NotImplemented"), (400, "InvalidArgument")] {
        let server = Server::start(move |_, request| match request.has_condition() {
            true => Quirk::Instead(refuse(status, code)),
            false => Quirk::Nothing,
        })
        .await;
        for name in ["a", "from/1", "from/2"] {
            server.put(name, name);
        }
        let session = server.session(&knowing());
        session.rename(&"/files/a".into(), &"/files/b".into(), false).await.unwrap();
        session.rename(&"/files/from".into(), &"/files/to".into(), false).await.unwrap();
        assert_eq!(server.files(), ["b", "to/1", "to/2"]);
        // It is enough to find out once, for copying and for deleting.
        assert_eq!(server.requests().iter().filter(|request| request.has_condition()).count(), 2);
    }
}

#[tokio::test]
async fn servers_that_want_buckets_in_the_host_name() {
    let server = Server::start(|_, request| match request.path.starts_with("/files") {
        true => Quirk::Instead(refuse(403, "PathStyleDomainForbidden")),
        false => Quirk::Nothing,
    })
    .await;
    server.put("a/b", "content");
    let session = server.session(&knowing());
    assert_eq!(session.list(&"/files".into()).await.unwrap()[0].name, b"a");
    assert_eq!(session.stat(&"/files/a/b".into()).await.unwrap().size, Some(7));
    // Learned once and for all.
    let requests = server.requests();
    assert_eq!(requests.iter().filter(|r| r.path.starts_with("/files")).count(), 1);
    assert!(requests.last().unwrap().header("host").starts_with("files.localhost:"));
}

#[tokio::test]
async fn regions_and_clocks_are_corrected() {
    let server = Server::start(|_, request| {
        let authorization = request.header("authorization");
        if !authorization.contains("/somewhere-7/s3/") {
            let body = "<Error><Code>AuthorizationHeaderMalformed</Code>\
                        <Region>somewhere-7</Region></Error>";
            return Quirk::Instead(answer(400, body));
        }
        if !request.header("x-amz-date").starts_with("20350601T") {
            let mut answer = refuse(403, "RequestTimeTooSkewed");
            answer.headers.push(("date", "Fri, 01 Jun 2035 12:00:00 GMT".into()));
            return Quirk::Instead(answer);
        }
        Quirk::Nothing
    })
    .await;
    let session = server.session(&knowing());
    session.connect().await.unwrap();
    assert_eq!(server.requests().len(), 3);
    session.list(&"/files".into()).await.unwrap();
    assert_eq!(server.requests().len(), 4);
}

#[tokio::test]
async fn keys_that_may_not_list_buckets() {
    // Says something else about a wrong secret key, so ours must be right.
    let server = Server::start(|number, request| match (request.path.as_str(), number) {
        ("/", 0) => Quirk::Instead(refuse(403, "AccessDenied")),
        ("/", 1) => Quirk::Instead(refuse(403, "SignatureDoesNotMatch")),
        ("/", _) => Quirk::Instead(refuse(403, "AccessDenied")),
        _ => Quirk::Nothing,
    })
    .await;
    server.put("a", "content");
    let script = knowing();
    let session = server.session(&script);
    assert_eq!(session.list(&"/files".into()).await.unwrap().len(), 1);
    let error = session.list(&"/".into()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::PermissionDenied, "{error}");
    assert!(error.message.contains("name of the bucket"), "{error}");
    assert_eq!(script.asked(), ["password"]);

    // Here it could just as well be wrong.
    let server = Server::start(|_, _| Quirk::Instead(refuse(403, "AccessDenied"))).await;
    let script = Script::new(&["a", "b", "c", "d"], None);
    let error = server.session(&script).connect().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::AuthenticationFailed, "{error}");
    assert!(error.message.contains("enter the name"), "{error}");
    assert_eq!(script.asked().len(), 3);
}

/// Cloudflare R2 refuses the list of buckets to keys that are for just one, before it even looks at
/// the signature.
#[tokio::test]
async fn keys_for_one_bucket_are_checked_there() {
    let server = Server::start(|_, request| match request.path.as_str() {
        "/" => Quirk::Instead(refuse(403, "AccessDenied")),
        _ => Quirk::Nothing,
    })
    .await;
    server.put("a", "content");
    let script = knowing();
    let session = server.session(&script);
    session.head_for(&"files/folder".into());
    assert_eq!(session.list(&"/files".into()).await.unwrap().len(), 1);
    assert_eq!(script.asked(), ["password"]);

    // The third request is the first one for the bucket.
    let server = Server::start(|number, request| match (request.path.as_str(), number) {
        ("/", _) => Quirk::Instead(refuse(403, "AccessDenied")),
        (_, 2) => Quirk::Instead(refuse(403, "SignatureDoesNotMatch")),
        _ => Quirk::Nothing,
    })
    .await;
    let script = Script::new(&["mistyped", "wonderland"], None);
    let session = server.session(&script);
    session.head_for(&"/files".into());
    session.connect().await.unwrap();
    assert_eq!(script.asked().len(), 2);

    // The key is right, but not for this bucket. That is no reason to ask for another one.
    let server = Server::start(|number, request| match (request.path.as_str(), number) {
        ("/files", 3) => Quirk::Instead(refuse(403, "SignatureDoesNotMatch")),
        _ => Quirk::Instead(refuse(403, "AccessDenied")),
    })
    .await;
    let script = knowing();
    let session = server.session(&script);
    session.head_for(&"/files".into());
    let error = session.list(&"/files".into()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::PermissionDenied, "{error}");
    assert_eq!(script.asked(), ["password"]);

    // Said only after the first attempt, as when the user goes back to fill it in.
    let server = Server::start(|_, request| match request.path.as_str() {
        "/" => Quirk::Instead(refuse(403, "AccessDenied")),
        _ => Quirk::Nothing,
    })
    .await;
    let session = server.session(&Script::new(&["wonderland"; 4], None));
    session.connect().await.unwrap_err();
    session.head_for(&"files".into());
    session.connect().await.unwrap();
}

#[tokio::test]
async fn unknown_access_keys_are_not_asked_about_again() {
    let server = Server::start(|_, _| Quirk::Instead(refuse(403, "InvalidAccessKeyId"))).await;
    let script = Script::new(&["a", "b", "c"], None);
    let error = server.session(&script).connect().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::AuthenticationFailed, "{error}");
    assert!(error.message.contains("does not know the access key alice"), "{error}");
    assert_eq!(script.asked().len(), 1);
}

#[tokio::test]
async fn other_web_servers_are_told_apart() {
    let page = "<!DOCTYPE html><html><body>Welcome!<br></body></html>";
    for status in [200, 404] {
        let server = Server::start(move |_, _| Quirk::Instead(answer(status, page))).await;
        let result = server.session(&knowing()).connect().await;
        // Servers without a list of buckets do exist.
        assert_eq!(result.is_ok(), status == 404, "{result:?}");
        if let Err(error) = result {
            assert!(error.message.contains("S3"), "{error}");
            assert_ne!(error.kind, ErrorKind::AuthenticationFailed, "{error}");
        }
    }
}

#[tokio::test]
async fn files_that_change_while_we_download_them() {
    let new = "newer".repeat(100_000);
    let change = Mutex::new(Some(new.clone()));
    // Between looking at it and reading it.
    let server = Server::start(move |_, request| match request.summary().as_str() {
        "GET /files/a" => {
            change.lock().unwrap().take().map_or(Quirk::Nothing, |new| Quirk::Change("a", new))
        }
        _ => Quirk::Nothing,
    })
    .await;
    server.put("a", &"old".repeat(100_000));
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("copy");
    let session = server.session(&knowing());
    let stored = download(&session, &"/files/a".into(), &copy, |_| {}).await.unwrap();
    assert_eq!(stored.size, Some(new.len() as u64));
    assert!(fs::read_to_string(&copy).unwrap() == new);
    assert_eq!(server.count("GET /files/a"), 2);
}

/// Drives ask for more than there is if a file has become shorter.
#[tokio::test]
async fn nobody_is_asked_for_what_comes_after_the_end() {
    let server = Server::start(|_, request| match request.header("range") {
        "" => Quirk::Nothing,
        _ => Quirk::Instead(refuse(416, "InvalidRange")),
    })
    .await;
    server.put("a", "content");
    let session = server.session(&knowing());
    for offset in [7, 100] {
        let (metadata, mut stream) = session.stream(&"/files/a".into(), offset).await.unwrap();
        assert_eq!(metadata.size, Some(7));
        assert_eq!(stream.read(&mut [0; 10]).await.unwrap(), 0);
        stream.finish().await.unwrap();
    }
}

/// With a clock that skips ahead when there is nothing left to do but wait.
#[tokio::test]
async fn servers_that_never_answer() {
    let server = Server::start(|number, _| match number {
        0 => Quirk::Nothing,
        _ => Quirk::Instead(answer(100, "")),
    })
    .await;
    let session = server.session(&Script::new(&["wonderland"], Some(TrustDecision::Reject)));
    session.connect().await.unwrap();
    tokio::time::pause();
    let started = tokio::time::Instant::now();
    let error = session.list(&"/files".into()).await.unwrap_err();
    assert!(error.is_transient(), "{error}");
    let waited = started.elapsed();
    assert!((Duration::from_secs(15)..Duration::from_secs(60)).contains(&waited), "{waited:?}");
}

#[tokio::test]
async fn files_and_folders_by_the_same_name() {
    let server = Server::start(|_, _| Quirk::Nothing).await;
    server.put("a", "file");
    server.put("a/b", "inside");
    let session = server.session(&knowing());
    let mut kinds: Vec<_> = session.list(&"/files".into()).await.unwrap();
    kinds.sort_by_key(|entry| entry.metadata.kind == EntryKind::Directory);
    assert_eq!(kinds.iter().map(|entry| entry.name.as_slice()).collect::<Vec<_>>(), [b"a", b"a"]);
    let path = "/files/a".into();
    let tally = starport_core::Tally::default();
    let problems =
        starport_core::remove_entry(&session, &path, kinds[1].metadata.kind, &tally).await.unwrap();
    assert!(problems.is_empty());
    assert_eq!(server.files(), ["a"]);
    assert_eq!(server.count("DELETE /files/a"), 0);

    server.put("a/b", "inside");
    starport_core::remove_entry(&session, &path, kinds[0].metadata.kind, &tally).await.unwrap();
    assert_eq!(server.files(), ["a/b"]);
    assert_eq!(server.count("DELETE /files/a"), 1);
}

/// Lists `site/` with the object `a` before the folder of the same name, as happens where one page
/// ends and the next begins. The second page also repeats the object.
fn object_first(request: &Request) -> Quirk {
    let is_listing = request.method == "GET"
        && request.has("delimiter")
        && request.query.get("prefix").is_some_and(|prefix| prefix == "site/");
    if !is_listing {
        return Quirk::Nothing;
    }
    let object = "<Contents><Key>site/a</Key><Size>4</Size></Contents>";
    let folder = "<CommonPrefixes><Prefix>site/a/</Prefix></CommonPrefixes>";
    let page = match request.has("continuation-token") {
        false => format!(
            "<IsTruncated>true</IsTruncated><NextContinuationToken>2</NextContinuationToken>{object}"
        ),
        true => format!("<IsTruncated>false</IsTruncated>{object}{folder}{folder}"),
    };
    Quirk::Instead(answer(200, format!("<ListBucketResult>{page}</ListBucketResult>")))
}

/// Has the object `site/a` next to the folder `site/a/`, listed in either order.
async fn same_names(is_object_first: bool) -> Server {
    let server = Server::start(move |_, request| match is_object_first {
        true => object_first(request),
        false => Quirk::Nothing,
    })
    .await;
    server.put("site/a", "file");
    server.put("site/a/b", "inside");
    server
}

#[tokio::test]
async fn download_preserves_same_named_object_and_prefix() {
    for (is_object_first, file, inside) in [(false, "a 2", "a/b"), (true, "a", "a 2/b")] {
        let server = same_names(is_object_first).await;
        let session = server.session(&knowing());
        let local = tempfile::tempdir().unwrap();
        let target = local.path().join("site");
        let ledger = starport_core::Ledger::default();
        // The second time there is nothing left to do.
        for existing in [starport_core::Existing::Fail, starport_core::Existing::Replace] {
            let (_, problems) = starport_core::download_tree(
                &session,
                &"/files/site".into(),
                &target,
                existing,
                &ledger,
            )
            .await
            .unwrap();
            assert!(problems.is_empty(), "{problems:?}");
            assert_eq!(ledger.tally.totals().files_done, 2);
            assert_eq!(names(&target), ["a", "a 2"]);
            assert_eq!(fs::read_to_string(target.join(file)).unwrap(), "file");
            assert_eq!(fs::read_to_string(target.join(inside)).unwrap(), "inside");
        }
        assert_eq!(server.count("GET /files/site/a"), 1);
    }
}

#[tokio::test]
async fn deleting_a_folder_includes_same_named_objects_and_prefixes() {
    for is_object_first in [false, true] {
        let server = same_names(is_object_first).await;
        server.put("site/a/b/c", "deeper");
        server.put("site2", "other");
        let session = server.session(&knowing());
        let tally = starport_core::Tally::default();
        let problems =
            starport_core::remove_tree(&session, &"/files/site".into(), &tally).await.unwrap();
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(server.files(), ["site2"]);
        assert_eq!(tally.totals().files_done, 3);
        assert_eq!(server.count("DELETE /files/site/a"), 1);
    }
}

/// Between servers, both would have to have the same path.
#[tokio::test]
async fn moving_same_named_object_and_prefix_keeps_the_originals() {
    for is_object_first in [false, true] {
        let from = same_names(is_object_first).await;
        let to = Server::start(|_, _| Quirk::Nothing).await;
        to.put("backup/", "");
        let (session, other) = (from.session(&knowing()), to.session(&knowing()));
        let path = "/files/site".into();
        let origin =
            starport_core::Origin { session: &session, path: &path, kind: EntryKind::Directory };
        let (_, problems) = starport_core::move_entry(
            origin,
            &other,
            &"/files/backup".into(),
            starport_core::Existing::Fail,
            &starport_core::CopyLedger::default(),
        )
        .await
        .unwrap();
        assert!(problems.iter().any(|problem| problem.path == "/files/site/a"), "{problems:?}");
        assert_eq!(from.files(), ["site/a", "site/a/b"]);
        assert!(from.requests().iter().all(|request| request.method != "DELETE"));
        let (copied, contents) = match is_object_first {
            true => ("backup/site/a", "file"),
            false => ("backup/site/a/b", "inside"),
        };
        assert_eq!(to.state.lock().unwrap().files[copied], contents.as_bytes());
    }
}

#[tokio::test]
async fn downloading_one_of_two_with_the_same_name() {
    let server = same_names(false).await;
    server.put("site/file", "file");
    server.put("site/folder/b", "inside");
    let session = server.session(&knowing());
    let local = tempfile::tempdir().unwrap();
    let get = async |name: &str, kind, target: &str| {
        let (remote, target) = (format!("/files/site/{name}"), local.path().join(target));
        let existing = starport_core::Existing::Fail;
        starport_core::download_entry(
            &session,
            &remote.as_str().into(),
            kind,
            &target,
            existing,
            &starport_core::Ledger::default(),
        )
        .await
        .map(|(saved, problems)| assert!(saved == target && problems.is_empty(), "{problems:?}"))
        .map_err(|error| error.kind)
    };
    get("a", EntryKind::File, "file").await.unwrap();
    assert_eq!(fs::read_to_string(local.path().join("file")).unwrap(), "file");
    get("a", EntryKind::Directory, "folder").await.unwrap();
    assert_eq!(names(&local.path().join("folder")), ["b"]);
    assert_eq!(fs::read_to_string(local.path().join("folder/b")).unwrap(), "inside");

    // If what was selected is gone, the other one is no substitute.
    let error = get("folder", EntryKind::File, "neither").await;
    assert_eq!(error, Err(ErrorKind::NotFound));
    let error = get("file", EntryKind::Directory, "neither").await;
    assert_eq!(error, Err(ErrorKind::NotFound));
    assert_eq!(names(local.path()), ["file", "folder"]);
}

#[tokio::test]
async fn renaming_one_of_two_with_the_same_name() {
    let (from, to) = ("/files/site/a".into(), "/files/site/c".into());
    for (kind, left, moved) in [
        (EntryKind::File, "site/a/b", ("site/c", "file")),
        (EntryKind::Directory, "site/a", ("site/c/b", "inside")),
    ] {
        let server = same_names(false).await;
        let session = server.session(&knowing());
        session.rename_entry(&from, kind, &to, false).await.unwrap();
        assert_eq!(server.files(), [left, moved.0]);
        assert_eq!(server.contents(moved.0), moved.1);

        // If what was selected is gone, the other one is no substitute.
        let error = session.rename_entry(&from, kind, &"/files/site/d".into(), false).await;
        assert_eq!(error.unwrap_err().kind, ErrorKind::NotFound);
        assert_eq!(server.files(), [left, moved.0]);
    }
}

#[tokio::test]
async fn trying_an_upload_again_brings_back_what_was_deleted() {
    let server = Server::start(|_, _| Quirk::Nothing).await;
    let session = server.session(&knowing());
    let local = tempfile::tempdir().unwrap();
    let site = local.path().join("site");
    fs::create_dir(&site).unwrap();
    fs::write(site.join("a"), "first").unwrap();
    fs::write(site.join("b"), "second").unwrap();
    let ledger = starport_core::Ledger::default();
    let run = async || {
        let folder = "/files".into();
        let existing = starport_core::Existing::Fail;
        let (_, problems) =
            starport_core::upload_tree(&session, &site, &folder, existing, &ledger).await.unwrap();
        assert!(problems.is_empty(), "{problems:?}");
        let totals = ledger.tally.totals();
        assert_eq!((totals.files_done, totals.bytes_done), (2, 11));
        assert_eq!(
            (server.contents("site/a"), server.contents("site/b")),
            ("first".into(), "second".into())
        );
    };
    run().await;
    server.state.lock().unwrap().files.remove("site/b");
    run().await;
    server.state.lock().unwrap().files.clear();
    run().await;
    // What is still there is not sent again.
    run().await;
    assert_eq!((server.count("PUT /files/site/a"), server.count("PUT /files/site/b")), (2, 3));
}

/// Somebody saves a file by the new name after we have looked whether there is one.
#[tokio::test]
async fn moving_does_not_replace_what_appears_in_the_meantime() {
    let server = Server::start(|_, request| match request.summary().as_str() {
        "PUT /files/b" => Quirk::Change("b", "theirs".into()),
        "PUT /files/to/2" => Quirk::Change("to/2", "theirs".into()),
        _ => Quirk::Nothing,
    })
    .await;
    for name in ["a", "from/1", "from/2"] {
        server.put(name, name);
    }
    let session = server.session(&knowing());
    for (from, to) in [("/files/a", "/files/b"), ("/files/from", "/files/to")] {
        let error = session.rename(&from.into(), &to.into(), false).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::AlreadyExists, "{error}");
    }
    assert_eq!(server.files(), ["a", "b", "from/1", "from/2", "to/2"]);
    assert_eq!((server.contents("b"), server.contents("to/2")), ("theirs".into(), "theirs".into()));
}

/// These are copied in parts, and tags do not come along by themselves then.
#[tokio::test]
async fn moving_a_large_file_keeps_its_tags() {
    const TAGS: &str = "<Tagging><TagSet><Tag><Key>team</Key><Value>a &amp; b</Value></Tag>\
                        <Tag><Key>keep</Key><Value></Value></Tag></TagSet></Tagging>";
    for (tags, status) in [(Some("team=a%20%26%20b&keep="), 200), (None, 501), (None, 403)] {
        let server = Server::start(move |_, request| {
            let is_part = request.method == "PUT" && request.has("partNumber");
            match request.method.as_str() {
                "HEAD" => {
                    let mut headers =
                        vec![("content-length", "2000000000".into()), ("etag", tag(b""))];
                    if status == 403 {
                        headers.push(("x-amz-tagging-count", "2".into()));
                    }
                    Quirk::Instead(Answer { status: 200, headers, body: vec![] })
                }
                "GET" if request.has("tagging") => Quirk::Instead(match status {
                    200 => answer(200, TAGS),
                    403 => refuse(403, "AccessDenied"),
                    _ => refuse(501, "NotImplemented"),
                }),
                _ if is_part => {
                    let body = "<CopyPartResult><ETag>1</ETag></CopyPartResult>";
                    Quirk::Instead(answer(200, body))
                }
                _ => Quirk::Nothing,
            }
        })
        .await;
        server.put("large", "");
        let session = server.session(&knowing());
        let moved = session.rename(&"/files/large".into(), &"/files/moved".into(), true).await;
        if status == 403 {
            // There are some, but we may not know which.
            assert_eq!(moved.unwrap_err().kind, ErrorKind::PermissionDenied);
            assert_eq!(server.files(), ["large"]);
            continue;
        }
        moved.unwrap();
        let requests = server.requests();
        let begun = requests.iter().find(|request| request.has("uploads")).unwrap();
        assert_eq!(begun.header("x-amz-tagging"), tags.unwrap_or_default());
    }
}

/// Like `State`, plus closed HTTP byte ranges (`bytes=START-END`), `Content-Range`, `416` on empty
/// objects, optional ignoring of `If-Match` (like Garage), and optional truncated range replies.
#[derive(Default)]
struct RangeState {
    files: BTreeMap<String, Vec<u8>>,
    requests: Vec<Request>,
    ignore_if_match: bool,
}

impl RangeState {
    fn put_bytes(&mut self, name: &str, contents: Vec<u8>) {
        self.files.insert(name.into(), contents);
    }
}

impl Storage for RangeState {
    fn requests(&mut self) -> &mut Vec<Request> {
        &mut self.requests
    }

    fn put(&mut self, name: &str, contents: &str) {
        self.files.insert(name.into(), contents.into());
    }

    fn perform(&mut self, request: &Request) -> Answer {
        let path = request
            .path
            .strip_prefix("/files")
            .map(|k| k.trim_start_matches('/').to_owned())
            .unwrap_or_default();
        let Some(contents) = self.files.get(&path).cloned() else {
            return refuse(404, "NoSuchKey");
        };
        let etag = tag(&contents);
        if !self.ignore_if_match {
            let wanted = request.header("if-match");
            if !wanted.is_empty() && wanted != etag {
                return refuse(412, "PreconditionFailed");
            }
        }
        if request.method == "HEAD" {
            return Answer {
                status: 200,
                headers: vec![("etag", etag), ("content-length", contents.len().to_string())],
                body: vec![],
            };
        }
        let range = request.header("range").strip_prefix("bytes=");
        if let Some(spec) = range {
            if contents.is_empty() {
                return Answer {
                    status: 416,
                    headers: vec![("content-range", "bytes */0".into())],
                    body: b"<Error><Code>InvalidRange</Code></Error>".to_vec(),
                };
            }
            if let Some((s, e)) = spec.split_once('-') {
                let start: usize = s.parse().unwrap_or(0);
                let end: usize = if e.is_empty() {
                    contents.len() - 1
                } else {
                    e.parse::<usize>().unwrap().min(contents.len() - 1)
                };
                if start >= contents.len() || start > end {
                    return refuse(416, "InvalidRange");
                }
                let body = contents[start..=end].to_vec();
                let cr = format!("bytes {start}-{end}/{}", contents.len());
                return Answer {
                    status: 206,
                    headers: vec![("etag", etag), ("content-range", cr)],
                    body,
                };
            }
        }
        Answer { status: 200, headers: vec![("etag", etag)], body: contents }
    }
}

struct RangeServer {
    port: u16,
    state: Arc<Mutex<RangeState>>,
}

impl RangeServer {
    async fn start(
        ignore_if_match: bool,
        quirks: impl Fn(usize, &Request) -> Quirk + Send + Sync + 'static,
    ) -> Self {
        let state = Arc::new(Mutex::new(RangeState { ignore_if_match, ..Default::default() }));
        let port = serve(state.clone(), quirks).await;
        Self { port, state }
    }

    fn session(&self, script: &Arc<Script>) -> Session {
        let target = S3Target {
            host: "localhost".into(),
            port: Some(self.port),
            access_key: Some("alice".into()),
            region: None,
            encrypted: false,
        };
        Session::new(S3Connector::new(target, script.clone()).unwrap(), 4)
    }

    fn put_bytes(&self, name: &str, data: Vec<u8>) {
        self.state.lock().unwrap().put_bytes(name, data);
    }
}

/// Somebody else replaces the file when the first of the other ranges is asked for.
async fn check_change_between_ranges(ignore_if_match: bool, contents: [u8; 2], mixed: &str) {
    let [old_data, new_data] = contents.map(|byte| vec![byte; 20_000_000]);
    let swapped = Arc::new(AtomicBool::new(false));
    let swapped_q = swapped.clone();
    let new_for_q = String::from_utf8(new_data.clone()).unwrap();
    let server = RangeServer::start(ignore_if_match, move |_, request| {
        if request.method == "GET"
            && !request.header("if-match").is_empty()
            && !swapped_q.swap(true, SeqCst)
        {
            return Quirk::Change("big.bin", new_for_q.clone());
        }
        Quirk::Nothing
    })
    .await;
    server.put_bytes("big.bin", old_data);
    let session = server.session(&knowing());
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("big.bin");
    let (_, problems) = starport_core::download_tree(
        &session,
        &"/files/big.bin".into(),
        &dest,
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert!(swapped.load(SeqCst));
    assert!(fs::read(&dest).unwrap() == new_data, "{mixed}");
    assert_eq!(names(dir.path()), ["big.bin"], "temporary part file left behind");
}

#[tokio::test]
async fn direct_parallel_download_restarts_on_412_and_never_mixes_versions() {
    check_change_between_ranges(false, *b"AB", "mixed parts from old and new versions").await;
}

#[tokio::test]
async fn direct_parallel_download_detects_etag_change_even_when_if_match_ignored() {
    // Server silently ignores If-Match (like Garage), returning 206 with the new ETag.
    check_change_between_ranges(true, *b"XY", "mixed parts when server ignores If-Match").await;
}

/// A part of the file must not be taken for all of it, even though it is as long as announced.
#[tokio::test]
async fn direct_download_never_saves_a_part_as_the_whole_file() {
    let data = noise(SMALL);
    for range in [
        None,
        Some("nonsense"),
        Some("bytes 0-9/*"),
        Some("bytes 9-0/1000"),
        Some("bytes 5-14/1000"),
        Some("bytes 990-999/1000"),
    ] {
        let part = data[..10].to_vec();
        let server = RangeServer::start(false, move |_, request| {
            if request.method != "GET" || request.header("range").is_empty() {
                return Quirk::Nothing;
            }
            let mut headers = vec![("etag", "\"1\"".to_owned())];
            headers.extend(range.map(|range| ("content-range", range.to_owned())));
            Quirk::Instead(Answer { status: 206, headers, body: part.clone() })
        })
        .await;
        server.put_bytes("file", data.clone());
        let session = server.session(&knowing());
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("file");
        let (saved, problems) = starport_core::download_tree(
            &session,
            &"/files/file".into(),
            &dest,
            starport_core::Existing::Fail,
            &starport_core::Ledger::default(),
        )
        .await
        .unwrap();
        assert!(problems.is_empty(), "{range:?}: {problems:?}");
        assert_eq!(saved, dest);
        assert!(fs::read(&dest).unwrap() == data, "{range:?}: only a part was saved");
        assert_eq!(names(dir.path()), ["file"]);
    }
}

#[tokio::test]
async fn direct_parallel_download_resumes_after_mid_range_drop() {
    let data = noise(20_000_003);
    let dropped = Arc::new(AtomicBool::new(false));
    let dropped_q = dropped.clone();
    let server = RangeServer::start(false, move |_, request| {
        // The first conditional GET never hears back, so the worker must ask for that range again.
        if request.method == "GET"
            && !request.header("if-match").is_empty()
            && !dropped_q.swap(true, SeqCst)
        {
            return Quirk::Unheard;
        }
        Quirk::Nothing
    })
    .await;
    server.put_bytes("big.bin", data.clone());
    let session = server.session(&knowing());
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("big.bin");
    let (_, problems) = starport_core::download_tree(
        &session,
        &"/files/big.bin".into(),
        &dest,
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert!(dropped.load(SeqCst));
    assert!(fs::read(&dest).unwrap() == data);
    assert_eq!(names(dir.path()), ["big.bin"]);
}

#[tokio::test]
async fn direct_download_handles_zero_byte_416_and_existing_policies() {
    let server = RangeServer::start(false, |_, _| Quirk::Nothing).await;
    server.put_bytes("empty.bin", vec![]);
    server.put_bytes("hello.txt", b"hello world".to_vec());
    let session = server.session(&knowing());
    let dir = tempfile::tempdir().unwrap();

    // 0-byte object returns 416 on Range: bytes=0-... then 200 OK on plain GET.
    let empty = dir.path().join("empty.bin");
    let (saved, problems) = starport_core::download_tree(
        &session,
        &"/files/empty.bin".into(),
        &empty,
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap();
    assert!(problems.is_empty());
    assert_eq!(saved, empty);
    assert!(fs::read(&empty).unwrap().is_empty());

    // Existing::Fail refuses without overwriting or leaving a .part file.
    let hello = dir.path().join("hello.txt");
    fs::write(&hello, "precious").unwrap();
    let err = starport_core::download_tree(
        &session,
        &"/files/hello.txt".into(),
        &hello,
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::AlreadyExists, "{err}");
    assert_eq!(fs::read_to_string(&hello).unwrap(), "precious");
    assert_eq!(names(dir.path()), ["empty.bin", "hello.txt"]);

    // Existing::KeepBoth saves alongside without touching the original.
    let (saved, _) = starport_core::download_tree(
        &session,
        &"/files/hello.txt".into(),
        &hello,
        starport_core::Existing::KeepBoth,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap();
    assert_eq!(saved, dir.path().join("hello 2.txt"));
    assert_eq!(fs::read_to_string(&hello).unwrap(), "precious");
    assert_eq!(fs::read_to_string(&saved).unwrap(), "hello world");

    // Existing::Replace replaces atomically.
    let (saved, _) = starport_core::download_tree(
        &session,
        &"/files/hello.txt".into(),
        &hello,
        starport_core::Existing::Replace,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap();
    assert_eq!(saved, hello);
    assert_eq!(fs::read_to_string(&hello).unwrap(), "hello world");
}

#[tokio::test]
async fn direct_download_cancellation_leaves_no_partial_file() {
    let held = Arc::new(AtomicBool::new(false));
    let held_q = held.clone();
    // Only the beginning arrives, so that it cannot be over too early.
    let server = RangeServer::start(false, move |_, request| {
        if request.header("if-match").is_empty() {
            return Quirk::Nothing;
        }
        held_q.store(true, SeqCst);
        Quirk::Silence
    })
    .await;
    server.put_bytes("big.bin", noise(24_000_000));
    let session = server.session(&knowing());
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("big.bin");
    let ledger = starport_core::Ledger::default();
    let remote = "/files/big.bin".into();
    let existing = starport_core::Existing::Fail;
    let work = starport_core::download_tree(&session, &remote, &dest, existing, &ledger);
    cancel_when(work, || held.load(SeqCst) && ledger.tally.totals().bytes_done > 0).await;
    assert!(!dest.exists(), "partial download appeared under final name");
    assert!(names(dir.path()).is_empty(), "leftover part file: {:?}", names(dir.path()));
}

#[tokio::test]
async fn direct_parallel_upload_resumes_only_incomplete_parts() {
    let dropped_part9 = Arc::new(AtomicBool::new(false));
    let dropped_q = dropped_part9.clone();
    let server = Server::start(move |_, request| {
        // 65 MiB = 9 parts (> 8 workers), so part 9 only starts after at least one earlier part
        // has already been confirmed by the server and recorded in `Multipart::tags`.
        if request.method == "PUT"
            && request.query.get("partNumber").is_some_and(|n| n == "9")
            && !dropped_q.swap(true, SeqCst)
        {
            return Quirk::Instead(refuse(503, "SlowDown"));
        }
        Quirk::Nothing
    })
    .await;
    let session = server.session(&knowing());
    let (_dir, source, data) = local(68_000_003);
    let (_, problems) = starport_core::upload_tree(
        &session,
        &source,
        &"/files".into(),
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert!(dropped_part9.load(SeqCst));
    assert!(server.state.lock().unwrap().files["source"] == data);
    // Already-confirmed parts must NOT be re-uploaded on retry (fewer than 18 total part PUTs).
    let part_puts =
        server.requests().iter().filter(|r| r.method == "PUT" && r.has("partNumber")).count();
    assert!(
        part_puts < 18,
        "expected completed parts to be skipped on resume, got {part_puts} PUTs"
    );
}

#[tokio::test]
async fn direct_parallel_upload_aborts_on_conflict_and_local_change() {
    // 1. Another writer creates the file while multipart parts are uploading.
    let injected = Arc::new(AtomicBool::new(false));
    let injected_q = injected.clone();
    let server = Server::start(move |_, request| {
        if request.method == "PUT"
            && request.query.get("partNumber").is_some_and(|n| n == "2")
            && !injected_q.swap(true, SeqCst)
        {
            return Quirk::Change("source", "theirs".into());
        }
        Quirk::Nothing
    })
    .await;
    let session = server.session(&knowing());
    let (_dir, source, _) = local(20_000_000);
    let err = starport_core::upload_tree(
        &session,
        &source,
        &"/files".into(),
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::AlreadyExists, "{err}");
    assert_eq!(server.contents("source"), "theirs");
    assert!(server.state.lock().unwrap().parts.is_empty(), "multipart upload was not aborted");
    assert_eq!(server.count("DELETE /files/source uploadId"), 1);
    // Pre-complete HEAD caught the conflict before attempting CompleteMultipartUpload, so even
    // servers that ignore If-None-Match on CompleteMultipartUpload are safe.
    assert_eq!(server.count("POST /files/source uploadId"), 0);

    // 2. Local file changes while multipart parts are uploading.
    let (_dir, source, _) = local(20_000_000);
    let source_for_hook = source.clone();
    let mutated = Arc::new(AtomicBool::new(false));
    let mutated_q = mutated.clone();
    let server_mut = Server::start(move |_, request| {
        if request.method == "PUT"
            && request.query.get("partNumber").is_some_and(|n| n == "2")
            && !mutated_q.swap(true, SeqCst)
        {
            fs::write(&source_for_hook, "modified mid-upload").unwrap();
        }
        Quirk::Nothing
    })
    .await;
    let session = server_mut.session(&knowing());
    let err = starport_core::upload_tree(
        &session,
        &source,
        &"/files".into(),
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::LocalChanged, "{err}");
    assert!(server_mut.files().is_empty(), "object created despite LocalChanged");
    assert!(server_mut.state.lock().unwrap().parts.is_empty(), "multipart upload was not aborted");
    assert_eq!(server_mut.count("DELETE /files/source uploadId"), 1);
}

#[tokio::test]
async fn direct_small_upload_refuses_existing_and_recovers_from_unheard_put() {
    // 1. Another writer creates the file between HEAD and PUT: If-None-Match: * catches it.
    let raced = Arc::new(AtomicBool::new(false));
    let raced_q = raced.clone();
    let server = Server::start(move |_, request| {
        if request.method == "PUT" && request.path == "/files/source" && !raced_q.swap(true, SeqCst)
        {
            return Quirk::Change("source", "theirs".into());
        }
        Quirk::Nothing
    })
    .await;
    let session = server.session(&knowing());
    let (_dir, source, _) = local(512);
    let err = starport_core::upload_tree(
        &session,
        &source,
        &"/files".into(),
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::AlreadyExists, "{err}");
    assert_eq!(server.contents("source"), "theirs");

    // 2. Unheard PUT: server saves our bytes then drops the connection before replying.
    let dropped = Arc::new(AtomicBool::new(false));
    let dropped_q = dropped.clone();
    let server = Server::start(move |_, request| {
        if request.method == "PUT"
            && request.path == "/files/source"
            && !dropped_q.swap(true, SeqCst)
        {
            return Quirk::Unheard;
        }
        Quirk::Nothing
    })
    .await;
    let session = server.session(&knowing());
    let (_dir, source, data) = local(512);
    let (_, problems) = starport_core::upload_tree(
        &session,
        &source,
        &"/files".into(),
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert!(server.state.lock().unwrap().files["source"] == data);
}

#[tokio::test]
async fn bulk_upload_refuses_concurrent_writer_with_and_without_conditions() {
    for supports_conditions in [true, false] {
        let injected = Arc::new(AtomicBool::new(false));
        let injected_q = injected.clone();
        let server = Server::start(move |_, request| {
            if !supports_conditions && request.method == "PUT" && request.has_condition() {
                return Quirk::Instead(refuse(501, "NotImplemented"));
            }
            let inject_on = if supports_conditions { "PUT" } else { "HEAD" };
            if request.method == inject_on
                && request.path == "/files/tree/b.txt"
                && !injected_q.swap(true, SeqCst)
            {
                return Quirk::Change("tree/b.txt", "theirs".into());
            }
            Quirk::Nothing
        })
        .await;
        let session = server.session(&knowing());
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("tree");
        fs::create_dir(&tree).unwrap();
        fs::write(tree.join("a.txt"), "ours-a").unwrap();
        fs::write(tree.join("b.txt"), "ours-b").unwrap();

        let (_, problems) = starport_core::upload_tree(
            &session,
            &tree,
            &"/files".into(),
            starport_core::Existing::Fail,
            &starport_core::Ledger::default(),
        )
        .await
        .unwrap();
        assert_eq!(problems.len(), 1, "supports_conditions={supports_conditions}: {problems:?}");
        assert_eq!(problems[0].error.kind, ErrorKind::AlreadyExists);
        assert_eq!(server.contents("tree/a.txt"), "ours-a");
        assert_eq!(server.contents("tree/b.txt"), "theirs");
    }
}

#[tokio::test]
async fn bulk_exists_does_not_collide_with_similar_prefix_and_handles_truncation() {
    // 1. Sibling prefix `tree2/file` must NOT block creating `tree`.
    let server = Server::start(|_, _| Quirk::Nothing).await;
    server.put("tree2/file", "sibling");
    let session = server.session(&knowing());
    let dir = tempfile::tempdir().unwrap();
    let tree = dir.path().join("tree");
    fs::create_dir(&tree).unwrap();
    fs::write(tree.join("a.txt"), "hello").unwrap();
    let (_, problems) = starport_core::upload_tree(
        &session,
        &tree,
        &"/files".into(),
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(server.contents("tree/a.txt"), "hello");

    // 2. Existing `tree` is refused on a second Existing::Fail upload.
    let err = starport_core::upload_tree(
        &session,
        &tree,
        &"/files".into(),
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::AlreadyExists, "{err}");

    // 3. Truncated prefix listing falls back to exact HEAD + sample and still catches `tree/`.
    let server = Server::start(|_, request| {
        if request.method == "GET"
            && request.has("delimiter")
            && request.query.get("prefix").is_some_and(|p| p == "tree")
        {
            return Quirk::Instead(answer(
                200,
                "<ListBucketResult><IsTruncated>true</IsTruncated>\
                 <NextContinuationToken>t2</NextContinuationToken>\
                 <Contents><Key>tree0</Key><Size>1</Size></Contents></ListBucketResult>",
            ));
        }
        Quirk::Nothing
    })
    .await;
    server.put("tree/nested/file", "existing");
    let session = server.session(&knowing());
    let err = starport_core::upload_tree(
        &session,
        &tree,
        &"/files".into(),
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::AlreadyExists, "{err}");
}

#[tokio::test]
async fn bulk_slowdown_throttling_recovers_and_completes_tree() {
    let server = Server::start(|number, _| match number % 5 {
        2 => Quirk::Instead(refuse(503, "SlowDown")),
        _ => Quirk::Nothing,
    })
    .await;
    let session = server.session(&knowing());
    let dir = tempfile::tempdir().unwrap();
    let tree = dir.path().join("tree");
    fs::create_dir(&tree).unwrap();
    for i in 0..32 {
        fs::write(tree.join(format!("f{i:02}.txt")), format!("payload-{i}")).unwrap();
    }
    let (_, problems) = starport_core::upload_tree(
        &session,
        &tree,
        &"/files".into(),
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap();
    assert!(problems.is_empty(), "{problems:?}");

    let out = dir.path().join("out");
    let (_, problems) = starport_core::download_tree(
        &session,
        &"/files/tree".into(),
        &out,
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    for i in 0..32 {
        assert_eq!(
            fs::read_to_string(out.join(format!("f{i:02}.txt"))).unwrap(),
            format!("payload-{i}")
        );
    }
}

#[tokio::test]
async fn bulk_lazy_auth_reprompts_on_wrong_secret_and_fails_fast_on_unknown_key() {
    // 1. First request fails with SignatureDoesNotMatch -> re-prompts and succeeds on retry.
    let server = Server::start(|number, _| match number {
        0 => Quirk::Instead(refuse(403, "SignatureDoesNotMatch")),
        _ => Quirk::Nothing,
    })
    .await;
    server.put("hello.txt", "world");
    let script = Script::new(&["wrong", "wonderland"], None);
    let session = server.session(&script);
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("hello.txt");
    let (_, problems) = starport_core::download_tree(
        &session,
        &"/files/hello.txt".into(),
        &dest,
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap();
    assert!(problems.is_empty());
    assert_eq!(fs::read_to_string(&dest).unwrap(), "world");
    assert_eq!(script.asked(), ["password", "password"]);

    // 2. InvalidAccessKeyId fails fast after 1 prompt.
    let server = Server::start(|_, _| Quirk::Instead(refuse(403, "InvalidAccessKeyId"))).await;
    let script = Script::new(&["a", "b", "c"], None);
    let session = server.session(&script);
    let err = starport_core::download_tree(
        &session,
        &"/files/hello.txt".into(),
        &dir.path().join("nope"),
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::AuthenticationFailed, "{err}");
    assert_eq!(script.asked().len(), 1);

    // 3. Valid key receiving 403 AccessDenied on a restricted object must NOT re-prompt.
    let server = Server::start(|_, request| match request.path.as_str() {
        "/files/forbidden.txt" => Quirk::Instead(refuse(403, "AccessDenied")),
        _ => Quirk::Nothing,
    })
    .await;
    let script = Script::new(&["wonderland", "unexpected-second-prompt"], None);
    let session = server.session(&script);
    let err = starport_core::download_tree(
        &session,
        &"/files/forbidden.txt".into(),
        &dir.path().join("forbidden"),
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::PermissionDenied, "{err}");
    assert_eq!(script.asked(), ["password"]);
}

#[tokio::test]
async fn direct_parallel_upload_aborts_on_cancellation() {
    let held = Arc::new(AtomicBool::new(false));
    let held_q = held.clone();
    // Only the first part is confirmed, so that it cannot be over too early.
    let server = Server::start(move |_, request| {
        if !request.query.get("partNumber").is_some_and(|number| number != "1") {
            return Quirk::Nothing;
        }
        held_q.store(true, SeqCst);
        Quirk::Silence
    })
    .await;
    let session = server.session(&knowing());
    let (_dir, source, _) = local(24_000_000);
    let folder = "/files".into();
    let ledger = starport_core::Ledger::default();
    let existing = starport_core::Existing::Fail;
    let work = starport_core::upload_tree(&session, &source, &folder, existing, &ledger);
    cancel_when(work, || {
        let is_stored = server.state.lock().unwrap().parts.contains_key("part00001");
        is_stored && held.load(SeqCst) && ledger.tally.totals().bytes_done > 0
    })
    .await;
    for _ in 0..50 {
        if server.count("DELETE /files/source uploadId") >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(server.count("DELETE /files/source uploadId"), 1, "cancelled multipart not aborted");
    assert!(server.state.lock().unwrap().parts.is_empty());
    assert!(server.files().is_empty());
}

#[tokio::test]
async fn direct_download_caches_nested_subdirectories_in_one_round() {
    let server = Server::start(|_, _| Quirk::Nothing).await;
    server.put("site/top.txt", "top");
    server.put("site/a/one.txt", "one");
    server.put("site/a/b/two.txt", "two");
    server.put("site/empty/", "");
    let session = server.session(&knowing());
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("site");
    let (_, problems) = starport_core::download_tree(
        &session,
        &"/files/site".into(),
        &dest,
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(fs::read_to_string(dest.join("top.txt")).unwrap(), "top");
    assert_eq!(fs::read_to_string(dest.join("a/one.txt")).unwrap(), "one");
    assert_eq!(fs::read_to_string(dest.join("a/b/two.txt")).unwrap(), "two");
    assert!(dest.join("empty").is_dir());
    // Root delimited listing + parallel flat listing only; no separate LIST for a/, a/b/, or empty/.
    let list_calls =
        server.requests().iter().filter(|r| r.method == "GET" && r.has("list-type")).count();
    assert_eq!(list_calls, 2, "expected cached subdir listings without extra LIST calls");
}

/// The server puts the parts of `source` together, but the first time its answer is lost. Also returns
/// whether that has happened.
async fn losing_completion() -> (Server, Arc<AtomicBool>) {
    let unheard = Arc::new(AtomicBool::new(false));
    let unheard_q = unheard.clone();
    let server = Server::start(move |_, request| {
        if request.summary() == "POST /files/source uploadId" && !unheard_q.swap(true, SeqCst) {
            return Quirk::Unheard;
        }
        Quirk::Nothing
    })
    .await;
    (server, unheard)
}

#[tokio::test]
async fn a1_direct_parallel_upload_unheard_complete_and_same_size_conflict() {
    // 1. Existing::Fail (Expect::Absent) recovers when CompleteMultipartUpload reply is lost.
    let (server, unheard) = losing_completion().await;
    let session = server.session(&knowing());
    let (_dir, source, data) = local(20_000_000);
    let (stored, problems) = starport_core::upload_tree(
        &session,
        &source,
        &"/files".into(),
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(stored, "/files/source".into());
    assert!(unheard.load(SeqCst));
    assert!(server.state.lock().unwrap().files["source"] == data);

    // 2. Existing::KeepBoth recovers without creating a duplicate `source 2`.
    let (server, unheard) = losing_completion().await;
    let session = server.session(&knowing());
    let (stored, problems) = starport_core::upload_tree(
        &session,
        &source,
        &"/files".into(),
        starport_core::Existing::KeepBoth,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(stored, "/files/source".into());
    assert!(unheard.load(SeqCst));
    assert_eq!(server.files(), ["source"]);
    assert!(server.state.lock().unwrap().files["source"] == data);

    // 3. Expect::Unchanged recovers when CompleteMultipartUpload reply is lost.
    let (server, unheard) = losing_completion().await;
    server.put("source", "original");
    let connector = S3Connector::new(target(server.port), knowing()).unwrap();
    let session = server.session(&knowing());
    let fp = session.stat(&"/files/source".into()).await.unwrap().fingerprint();
    let handled = starport_core::Connector::upload_direct(
        &connector,
        &session,
        &source,
        &"/files/source".into(),
        Expect::Unchanged(fp),
        None,
        &|_| {},
    )
    .await
    .unwrap();
    assert!(handled);
    assert!(unheard.load(SeqCst));
    assert!(server.state.lock().unwrap().files["source"] == data);

    // 4. Somebody else's object of the EXACT same size must still be refused (never mistaken for ours).
    let theirs = vec![b'Z'; data.len()];
    let theirs_str = String::from_utf8(theirs.clone()).unwrap();
    let swapped = Arc::new(AtomicBool::new(false));
    let swapped_q = swapped.clone();
    let server = Server::start(move |_, request| {
        if request.summary() == "POST /files/source uploadId" && !swapped_q.swap(true, SeqCst) {
            // Simulate a network drop where somebody else wrote a same-sized file instead of ours completing.
            return Quirk::Change("source", theirs_str.clone());
        }
        Quirk::Nothing
    })
    .await;
    let session = server.session(&knowing());
    let err = starport_core::upload_tree(
        &session,
        &source,
        &"/files".into(),
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::AlreadyExists, "{err}");
    assert!(server.state.lock().unwrap().files["source"] == theirs);

    // Same-size conflict with Expect::Unchanged must return RemoteChanged.
    let theirs_str2 = String::from_utf8(theirs.clone()).unwrap();
    let swapped2 = Arc::new(AtomicBool::new(false));
    let swapped2_q = swapped2.clone();
    let server2 = Server::start(move |_, request| {
        if request.summary() == "POST /files/source uploadId" && !swapped2_q.swap(true, SeqCst) {
            return Quirk::Change("source", theirs_str2.clone());
        }
        Quirk::Nothing
    })
    .await;
    server2.put("source", "original");
    let connector2 = S3Connector::new(target(server2.port), knowing()).unwrap();
    let session2 = server2.session(&knowing());
    let fp2 = session2.stat(&"/files/source".into()).await.unwrap().fingerprint();
    let err = starport_core::Connector::upload_direct(
        &connector2,
        &session2,
        &source,
        &"/files/source".into(),
        Expect::Unchanged(fp2),
        None,
        &|_| {},
    )
    .await
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::RemoteChanged, "{err}");
    assert!(server2.state.lock().unwrap().files["source"] == theirs);
}

#[tokio::test]
async fn a2_failed_download_does_not_leave_stale_cached_listing() {
    let server = Server::start(|_, _| Quirk::Nothing).await;
    server.put("site/a.txt", "a");
    let session = server.session(&knowing());
    let dir = tempfile::tempdir().unwrap();
    let blocked = dir.path().join("blocked");
    fs::create_dir(&blocked).unwrap();

    // Download fails after probing `site/` because `blocked` already exists locally.
    let err = starport_core::download_tree(
        &session,
        &"/files/site".into(),
        &blocked,
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::AlreadyExists, "{err}");

    // Add a new file on the server; a subsequent download on the same session must see it.
    server.put("site/b.txt", "b");
    let dest = dir.path().join("dest");
    let (_, problems) = starport_core::download_tree(
        &session,
        &"/files/site".into(),
        &dest,
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(names(&dest), ["a.txt", "b.txt"]);
    assert_eq!(fs::read_to_string(dest.join("b.txt")).unwrap(), "b");

    // Fail another download, add a third file, then delete via the same session: nothing may remain.
    let _ = starport_core::download_tree(
        &session,
        &"/files/site".into(),
        &blocked,
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap_err();
    server.put("site/c.txt", "c");
    let problems = starport_core::remove_tree(
        &session,
        &"/files/site".into(),
        &starport_core::Tally::default(),
    )
    .await
    .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert!(server.files().is_empty(), "stale listing left files behind: {:?}", server.files());
}

#[tokio::test]
async fn a3_condition_ignoring_server_refuses_concurrent_writer_in_fresh_folder() {
    // Emulate Garage: silently ignores `If-None-Match: *` on PUT (returns 200 and overwrites).
    #[derive(Default)]
    struct GarageState {
        inner: State,
    }
    impl Storage for GarageState {
        fn requests(&mut self) -> &mut Vec<Request> {
            self.inner.requests()
        }
        fn put(&mut self, path: &str, contents: &str) {
            self.inner.put(path, contents);
        }
        fn perform(&mut self, request: &Request) -> Answer {
            let mut stripped = request.clone();
            stripped.headers.remove("if-none-match");
            stripped.headers.remove("if-match");
            self.inner.perform(&stripped)
        }
    }

    let injected = Arc::new(AtomicBool::new(false));
    let injected_q = injected.clone();
    let state = Arc::new(Mutex::new(GarageState::default()));
    let port = serve(state.clone(), move |_, request| {
        // After reserve_dir verified `tree/` was absent (and even after the condition probe runs),
        // another writer creates `tree/z_last.txt` right before our worker touches it.
        if request.path == "/files/tree/z_last.txt" && !injected_q.swap(true, SeqCst) {
            return Quirk::Change("tree/z_last.txt", "theirs".into());
        }
        Quirk::Nothing
    })
    .await;
    let session = Session::new(S3Connector::new(target(port), knowing()).unwrap(), 4);
    let dir = tempfile::tempdir().unwrap();
    let tree = dir.path().join("tree");
    fs::create_dir(&tree).unwrap();
    // 10 files so the condition probe runs after file #4, sees 200 OK (Garage ignores
    // If-None-Match: *), disables the HEAD-skip optimization, and still catches a concurrent writer
    // on `z_last.txt`.
    for i in 0..9 {
        fs::write(tree.join(format!("f{i:02}.txt")), format!("ours-{i}")).unwrap();
    }
    fs::write(tree.join("z_last.txt"), "ours-last").unwrap();

    let (_, problems) = starport_core::upload_tree(
        &session,
        &tree,
        &"/files".into(),
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap();
    assert_eq!(problems.len(), 1, "expected AlreadyExists problem on Garage: {problems:?}");
    assert_eq!(problems[0].error.kind, ErrorKind::AlreadyExists);
    {
        let files = &state.lock().unwrap().inner.files;
        assert_eq!(files["tree/f00.txt"], b"ours-0");
        assert_eq!(
            files["tree/z_last.txt"], b"theirs",
            "overwrote concurrent writer on Garage-like server"
        );
    }

    // Conversely, on a server that DOES enforce If-None-Match: * with 412, a second fresh folder
    // uploaded on the same session skips per-file HEADs once the probe confirms enforcement.
    let enforcing = Server::start(|_, _| Quirk::Nothing).await;
    let enforcing_session = enforcing.session(&knowing());
    let batch1 = dir.path().join("batch1");
    let batch2 = dir.path().join("batch2");
    fs::create_dir(&batch1).unwrap();
    fs::create_dir(&batch2).unwrap();
    for i in 0..6 {
        fs::write(batch1.join(format!("a{i}.txt")), format!("v{i}")).unwrap();
        fs::write(batch2.join(format!("b{i}.txt")), format!("w{i}")).unwrap();
    }
    let (_, p1) = starport_core::upload_tree(
        &enforcing_session,
        &batch1,
        &"/files".into(),
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap();
    assert!(p1.is_empty(), "{p1:?}");
    let heads_before = enforcing.requests().iter().filter(|r| r.method == "HEAD").count();
    let (_, p2) = starport_core::upload_tree(
        &enforcing_session,
        &batch2,
        &"/files".into(),
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap();
    assert!(p2.is_empty(), "{p2:?}");
    let heads_after = enforcing.requests().iter().filter(|r| r.method == "HEAD").count();
    assert_eq!(
        heads_after, heads_before,
        "after verifying If-None-Match: *, fresh-folder uploads should skip per-file HEADs"
    );
}

#[tokio::test]
async fn a4_direct_upload_refuses_same_named_folder_and_keep_both_matches_original() {
    let server = Server::start(|_, _| Quirk::Nothing).await;
    server.put("dir/item/inside.txt", "inside");
    let session = server.session(&knowing());
    let dir = tempfile::tempdir().unwrap();
    let item = dir.path().join("item");
    fs::write(&item, "new-file").unwrap();

    for existing in [
        starport_core::Existing::Fail,
        starport_core::Existing::Replace,
        starport_core::Existing::KeepBoth,
    ] {
        let err = starport_core::upload_tree(
            &session,
            &item,
            &"/files/dir".into(),
            existing,
            &starport_core::Ledger::default(),
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind, ErrorKind::InvalidInput, "{existing:?}: {err}");
        assert_eq!(server.files(), ["dir/item/inside.txt"]);
    }

    // Object `dir/item` exists AND folder `dir/item 2/` exists: KeepBoth must see `item` taken,
    // move to `item 2`, and refuse `item 2` as a folder (same as original).
    server.put("dir/item", "existing-file");
    server.put("dir/item 2/inside.txt", "inside2");
    let err = starport_core::upload_tree(
        &session,
        &item,
        &"/files/dir".into(),
        starport_core::Existing::KeepBoth,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::InvalidInput, "{err}");
    assert_eq!(server.contents("dir/item"), "existing-file");
}

#[tokio::test]
async fn b5_pooled_idle_connections_closed_by_server_do_not_break_transfers() {
    use std::net::Ipv4Addr;
    use tokio::net::TcpListener;

    let state = Arc::new(Mutex::new(State::default()));
    let close_all = Arc::new(tokio::sync::Notify::new());
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    {
        let state = state.clone();
        let close_all = close_all.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let state = state.clone();
                let close_all = close_all.clone();
                tokio::spawn(async move {
                    let mut stream = tokio::io::BufReader::new(stream);
                    loop {
                        let req = tokio::select! {
                            () = close_all.notified() => return,
                            req = receive(&mut stream) => match req {
                                Some(r) => r,
                                None => return,
                            }
                        };
                        let ans = {
                            let mut st = state.lock().unwrap();
                            st.requests.push(req.clone());
                            st.perform(&req)
                        };
                        if !respond(&mut stream, &req, &ans).await {
                            return;
                        }
                    }
                });
            }
        });
    }

    let session = Session::new(S3Connector::new(target(port), knowing()).unwrap(), 4);
    let dir = tempfile::tempdir().unwrap();
    let tree = dir.path().join("tree");
    fs::create_dir(&tree).unwrap();
    for i in 0..32 {
        fs::write(tree.join(format!("f{i:02}.txt")), format!("data-{i}")).unwrap();
    }
    // Fill all 32 pooled idle lines.
    let (_, problems) = starport_core::upload_tree(
        &session,
        &tree,
        &"/files".into(),
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap();
    assert!(problems.is_empty(), "{problems:?}");

    // Server closes every single idle connection at once.
    close_all.notify_waiters();
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Now download AND upload through the same session with 32 dead lines in the pool.
    let dl = dir.path().join("dl.txt");
    let (_, problems) = starport_core::download_tree(
        &session,
        &"/files/tree/f00.txt".into(),
        &dl,
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(fs::read_to_string(&dl).unwrap(), "data-0");

    let extra = dir.path().join("extra.txt");
    fs::write(&extra, "fresh-upload").unwrap();
    let (_, problems) = starport_core::upload_tree(
        &session,
        &extra,
        &"/files".into(),
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(state.lock().unwrap().files["extra.txt"], b"fresh-upload");

    // Close idle lines again and verify a large streaming multipart upload (`Client::upload`) also
    // recovers cleanly without exhausting retries.
    close_all.notify_waiters();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let big = dir.path().join("big.bin");
    let big_data = vec![b'B'; 1_500_000];
    fs::write(&big, &big_data).unwrap();
    let (_, problems) = starport_core::upload_tree(
        &session,
        &big,
        &"/files".into(),
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(state.lock().unwrap().files["big.bin"], big_data);
}

#[tokio::test]
async fn b6_many_large_files_in_folder_respect_shared_worker_cap() {
    use std::{net::Ipv4Addr, sync::atomic::AtomicUsize};
    use tokio::net::TcpListener;

    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let state = Arc::new(Mutex::new(State::default()));
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    {
        let active = active.clone();
        let peak = peak.clone();
        let state = state.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let active = active.clone();
                let peak = peak.clone();
                let state = state.clone();
                tokio::spawn(async move {
                    let mut stream = tokio::io::BufReader::new(stream);
                    while let Some(req) = receive(&mut stream).await {
                        let is_data = (req.method == "PUT" && req.has("partNumber"))
                            || (req.method == "GET" && req.path.starts_with("/files/big/"));
                        if is_data {
                            let cur = active.fetch_add(1, SeqCst) + 1;
                            peak.fetch_max(cur, SeqCst);
                            tokio::time::sleep(Duration::from_millis(25)).await;
                        }
                        let ans = {
                            let mut st = state.lock().unwrap();
                            st.requests.push(req.clone());
                            // Handle unique uploadIds per file by keying parts by uploadId.
                            if req.method == "POST" && req.has("uploads") {
                                let id = format!("u{}", st.requests.len());
                                st.parts.insert(format!("{id}:begun"), vec![]);
                                answer(
                                    200,
                                    format!(
                                        "<InitiateMultipartUploadResult><UploadId>{id}</UploadId></InitiateMultipartUploadResult>"
                                    ),
                                )
                            } else if req.method == "PUT" && req.has("partNumber") {
                                let id = req.query["uploadId"].clone();
                                let num: u32 = req.query["partNumber"].parse().unwrap();
                                let etag = tag(&req.body);
                                st.parts.insert(format!("{id}:p{num:05}"), req.body.clone());
                                Answer { status: 200, headers: vec![("etag", etag)], body: vec![] }
                            } else if req.method == "POST" && req.has("uploadId") {
                                let id = req.query["uploadId"].clone();
                                let key = req.path.strip_prefix("/files/").unwrap_or("").to_owned();
                                let prefix = format!("{id}:p");
                                let mut body = Vec::new();
                                let keys: Vec<_> = st
                                    .parts
                                    .keys()
                                    .filter(|k| k.starts_with(&prefix))
                                    .cloned()
                                    .collect();
                                for k in keys {
                                    body.extend_from_slice(&st.parts.remove(&k).unwrap());
                                }
                                st.parts.remove(&format!("{id}:begun"));
                                st.files.insert(key, body);
                                answer(200, "<CompleteMultipartUploadResult/>")
                            } else {
                                st.perform(&req)
                            }
                        };
                        if is_data {
                            active.fetch_sub(1, SeqCst);
                        }
                        if !respond(&mut stream, &req, &ans).await {
                            return;
                        }
                    }
                });
            }
        });
    }

    let session = Session::new(S3Connector::new(target(port), knowing()).unwrap(), 4);
    let dir = tempfile::tempdir().unwrap();
    let big = dir.path().join("big");
    fs::create_dir(&big).unwrap();
    // 12 files > 1 MiB (each uses upload_direct_parallel & download_direct): without a shared cap,
    // 12 files run concurrently (> 8).
    let payload = vec![b'M'; 1_500_000];
    for i in 0..12 {
        fs::write(big.join(format!("f{i:02}.bin")), &payload).unwrap();
    }

    let (_, problems) = starport_core::upload_tree(
        &session,
        &big,
        &"/files".into(),
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    let upload_peak = peak.swap(0, SeqCst);
    assert!(upload_peak <= 8, "upload peak concurrency {upload_peak} exceeded shared cap 8");

    let out = dir.path().join("out");
    let (_, problems) = starport_core::download_tree(
        &session,
        &"/files/big".into(),
        &out,
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    let download_peak = peak.load(SeqCst);
    assert!(download_peak <= 8, "download peak concurrency {download_peak} exceeded shared cap 8");
}

#[tokio::test]
async fn b7_not_found_does_not_confirm_wrong_secret_key() {
    // Missing bucket returns 404 before auth check, followed by SignatureDoesNotMatch on a real
    // bucket until the user supplies the real secret.
    let rejected_once = Arc::new(AtomicBool::new(false));
    let rejected_q = rejected_once.clone();
    let server = Server::start(move |_, request| match request.path.as_str() {
        "/nope" | "/nope/missing.txt" => Quirk::Instead(refuse(404, "NoSuchBucket")),
        "/files/private.txt" if !rejected_q.swap(true, SeqCst) => {
            Quirk::Instead(refuse(403, "SignatureDoesNotMatch"))
        }
        _ => Quirk::Nothing,
    })
    .await;
    server.put("private.txt", "secret-content");

    let script = Script::new(&["wrong-secret", "wonderland"], None);
    let session = server.session(&script);
    let dir = tempfile::tempdir().unwrap();

    // First transfer gets 404 with wrong-secret: must NOT lock in wrong-secret as valid.
    let err = starport_core::download_tree(
        &session,
        &"/nope/missing.txt".into(),
        &dir.path().join("missing.txt"),
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::NotFound, "{err}");

    // Second transfer hits SignatureDoesNotMatch on private.txt and must re-prompt and succeed.
    let priv_dest = dir.path().join("private.txt");
    let (_, problems) = starport_core::download_tree(
        &session,
        &"/files/private.txt".into(),
        &priv_dest,
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(fs::read_to_string(&priv_dest).unwrap(), "secret-content");
    assert_eq!(script.asked(), ["password", "password"]);
}

/// The app ends in the middle of a large upload. The pieces that have arrived cost money, and are used.
#[tokio::test]
async fn pieces_of_an_upload_are_used_after_the_app_has_ended() {
    for is_changed in [false, true] {
        let server = Server::start(|_, request| {
            let is_late = request.query.get("partNumber").is_some_and(|number| number == "4");
            match is_late && request.header("authorization").contains("alice") {
                true => Quirk::Silence,
                false => Quirk::Nothing,
            }
        })
        .await;
        let (_dir, source, mut data) = local(30_000_000);
        let time = std::time::SystemTime::now() - Duration::from_secs(3600);
        fs::File::options().write(true).open(&source).unwrap().set_modified(time).unwrap();
        let folder = "/files".into();
        let journal = Arc::new(journal::Memory::default());
        let ledger = |journal: &Arc<journal::Memory>| {
            starport_core::Ledger::kept(
                journal.clone(),
                1,
                std::path::Path::new("/"),
                journal.all(),
            )
        };
        {
            let session = server.session(&knowing());
            let ledger = ledger(&journal);
            let fail = starport_core::Existing::Fail;
            let up = starport_core::upload_tree(&session, &source, &folder, fail, &ledger);
            let have_arrived = async {
                until(|| server.state.lock().unwrap().parts.len() == 4).await;
                // For the answers to get here.
                tokio::time::sleep(Duration::from_millis(500)).await;
            };
            tokio::select! {
                result = up => panic!("{result:?}"),
                () = have_arrived => {}
            }
        }
        assert_eq!(server.count("DELETE /files/source uploadId"), 0);
        assert_eq!(journal.count(starport_core::NoteKind::Part), 1);
        if is_changed {
            data = noise(30_000_001).split_off(1);
            fs::write(&source, &data).unwrap();
        }
        let rest =
            Server { port: serve(server.state.clone(), |_, _| Quirk::Nothing).await, ..server };
        let before = rest.requests().len();
        let session = rest.session(&knowing());
        let ledger = ledger(&journal.restarted().0);
        let fail = starport_core::Existing::Fail;
        starport_core::upload_tree(&session, &source, &folder, fail, &ledger).await.unwrap();
        assert!(rest.state.lock().unwrap().files["source"] == data);
        let sent = rest.requests()[before..].iter().filter(|r| r.has("partNumber")).count();
        assert_eq!(sent, if is_changed { 4 } else { 1 });
        let aborted = rest.count("DELETE /files/source uploadId");
        assert_eq!(aborted, usize::from(is_changed), "what is of no use is paid for");
    }
}

#[tokio::test]
async fn ranges_of_a_download_are_used_after_the_app_has_ended() {
    let data = noise(60_000_000);
    let is_stuck = Arc::new(AtomicBool::new(true));
    let stuck = is_stuck.clone();
    let server = RangeServer::start(false, move |_, request| {
        let is_late = request.header("range").starts_with("bytes=3");
        match is_late && stuck.load(SeqCst) {
            true => Quirk::Instead(refuse(503, "SlowDown")),
            false => Quirk::Nothing,
        }
    })
    .await;
    server.put_bytes("big.bin", data.clone());
    let dir = tempfile::tempdir().unwrap();
    let saved = dir.path().join("big.bin");
    let path = "/files/big.bin".into();
    let journal = Arc::new(journal::Memory::default());
    let run = async |journal: &Arc<journal::Memory>, stop: bool| {
        let session = server.session(&knowing());
        let ledger = starport_core::Ledger::kept(journal.clone(), 1, dir.path(), journal.all());
        let fail = starport_core::Existing::Fail;
        let down = starport_core::download_tree(&session, &path, &saved, fail, &ledger);
        tokio::select! {
            result = down => drop(result.unwrap()),
            () = until(|| stop && ledger.tally.totals().bytes_done > 40_000_000) => {}
        }
        ledger.tally.totals().bytes_done
    };
    let done = run(&journal, true).await;
    until(|| journal.count(starport_core::NoteKind::Part) == 1).await;
    is_stuck.store(false, SeqCst);
    let before = server.state.lock().unwrap().requests().len();
    run(&journal.restarted().0, false).await;
    assert!(fs::read(&saved).unwrap() == data);
    assert_eq!(names(dir.path()), ["big.bin"]);
    let asked: u64 = server.state.lock().unwrap().requests()[before..]
        .iter()
        .filter_map(|r| {
            let range = r.header("range").strip_prefix("bytes=")?;
            let (start, end) = range.split_once('-')?;
            Some(end.parse::<u64>().ok()? + 1 - start.parse::<u64>().ok()?)
        })
        .sum();
    // The first range is asked for in any case, to find out about the file.
    assert!(asked <= 60_000_000 - done + 9 * (1 << 20), "asked for {asked} after {done}");
}
