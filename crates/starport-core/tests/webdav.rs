//! What WebDAV servers do now and then, or only some of them. A made-up one does it on demand here;
//! see servers.rs for real ones.

mod common;
#[path = "common/http.rs"]
mod http;

use std::{
    collections::BTreeMap,
    fs,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
};

use common::*;
use http::*;
use starport_core::{
    EntryKind, ErrorKind, Existing, Expect, Ledger, Progress, RemotePath, Session, Tally, download,
    download_tree, remove_tree, upload,
    webdav::{WebdavConnector, WebdavTarget},
};

/// Files are contents, folders have none. Neither have a slash at the end, so the top is empty.
type Files = BTreeMap<String, Option<Vec<u8>>>;

struct Server {
    port: u16,
    state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
    files: Files,
    requests: Vec<Request>,
    /// How many bytes of an upload to write to its file before hanging up, once.
    cut: Option<usize>,
    lacks_ranges: bool,
}

impl Server {
    /// `quirks` also gets to know how many requests there have been before.
    async fn start(quirks: impl Fn(usize, &Request) -> Quirk + Send + Sync + 'static) -> Self {
        let files = Files::from([(String::new(), None), ("/dav".into(), None)]);
        let state = Arc::new(Mutex::new(State { files, ..Default::default() }));
        let port = serve(state.clone(), quirks).await;
        Self { port, state }
    }

    fn session_in(&self, folder: &str, user: Option<&str>, script: &Arc<Script>) -> Session {
        let target = WebdavTarget {
            host: "127.0.0.1".into(),
            port: Some(self.port),
            user: user.map(Into::into),
            folder: folder.into(),
            encrypted: false,
        };
        Session::new(WebdavConnector::new(target, script.clone()).unwrap(), 4)
    }

    fn session(&self) -> Session {
        self.session_in("/dav", None, &Script::silent())
    }

    fn put(&self, path: &str, contents: &str) {
        self.state.lock().unwrap().put(path, contents);
    }

    fn make_dir(&self, path: &str) {
        self.state.lock().unwrap().files.insert(path.into(), None);
    }

    fn contents(&self, path: &str) -> Vec<u8> {
        self.state.lock().unwrap().files[path].clone().unwrap()
    }

    /// Everything below `/dav`.
    fn files(&self) -> Vec<String> {
        let state = self.state.lock().unwrap();
        state.files.keys().filter_map(|path| path.strip_prefix("/dav/")).map(Into::into).collect()
    }

    fn requests(&self) -> Vec<Request> {
        self.state.lock().unwrap().requests.clone()
    }

    fn methods(&self) -> Vec<String> {
        self.requests().into_iter().map(|request| request.method).collect()
    }
}

fn parent(path: &str) -> &str {
    &path[..path.rfind('/').unwrap_or(0)]
}

impl State {
    fn describe(&self, path: &str) -> String {
        let (kind, about, end) = match &self.files[path] {
            None => (
                "<D:collection/>",
                "<D:quota-available-bytes>30</D:quota-available-bytes>\
                 <D:quota-used-bytes>70</D:quota-used-bytes>"
                    .to_owned(),
                "/",
            ),
            Some(contents) => (
                "",
                format!(
                    "<D:getcontentlength>{}</D:getcontentlength><D:getetag>{}</D:getetag>",
                    contents.len(),
                    tag(contents)
                ),
                "",
            ),
        };
        format!(
            "<D:response><D:href>{path}{end}</D:href><D:propstat><D:prop><D:resourcetype>{kind}\
             </D:resourcetype>{about}</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat>\
             </D:response>"
        )
    }
}

impl Storage for State {
    fn requests(&mut self) -> &mut Vec<Request> {
        &mut self.requests
    }

    fn put(&mut self, path: &str, contents: &str) {
        self.files.insert(path.into(), Some(contents.into()));
    }

    fn cut(&self) -> Option<usize> {
        self.cut
    }

    fn keep_start(&mut self, path: String, start: Vec<u8>) {
        self.cut = None;
        self.files.insert(path, Some(start));
    }

    fn perform(&mut self, request: &Request) -> Answer {
        let path = request.path.trim_end_matches('/').to_owned();
        let there = self.files.get(&path).cloned();
        let is_met = match (request.header("if-none-match"), request.header("if-match")) {
            ("*", _) => there.is_none(),
            (_, "") => true,
            (_, wanted) => there.clone().flatten().is_some_and(|contents| tag(&contents) == wanted),
        };
        if !is_met {
            return answer(412, "");
        }
        let below = format!("{path}/");
        match (request.method.as_str(), there) {
            ("MKCOL", Some(_)) => answer(405, ""),
            ("MKCOL" | "PUT", _) if !self.files.contains_key(parent(&path)) => answer(409, ""),
            ("MKCOL", None) => {
                self.files.insert(path, None);
                answer(201, "")
            }
            ("PUT", Some(None)) => answer(405, ""),
            ("PUT", _) => {
                self.files.insert(path, Some(request.body.clone()));
                answer(201, "")
            }
            (_, None) => answer(404, ""),
            ("HEAD", _) => answer(200, ""),
            ("PROPFIND", Some(contents)) => {
                let mut paths = vec![path.clone()];
                if contents.is_none() && request.header("depth") == "1" {
                    let inside = self.files.keys().filter(|p| !p.is_empty() && parent(p) == path);
                    paths.extend(inside.cloned());
                }
                let parts: String = paths.iter().map(|path| self.describe(path)).collect();
                answer(207, format!("<D:multistatus xmlns:D=\"DAV:\">{parts}</D:multistatus>"))
            }
            ("GET", Some(Some(contents))) => {
                let range = request.header("range").strip_prefix("bytes=");
                let range = range.filter(|_| !self.lacks_ranges);
                match range.and_then(|range| range.trim_end_matches('-').parse::<usize>().ok()) {
                    Some(start) if start < contents.len() => Answer {
                        headers: vec![(
                            "content-range",
                            format!("bytes {start}-{}/{}", contents.len() - 1, contents.len()),
                        )],
                        ..answer(206, &contents[start..])
                    },
                    _ => answer(200, contents),
                }
            }
            ("DELETE", Some(_)) => {
                self.files.retain(|other, _| *other != path && !other.starts_with(&below));
                answer(204, "")
            }
            ("MOVE", Some(_)) => {
                let to = request.header("destination");
                let to =
                    to.split_once("://").map_or(to, |(_, rest)| &rest[rest.find('/').unwrap()..]);
                let to = to.trim_end_matches('/');
                if self.files.contains_key(to) && request.header("overwrite") == "F" {
                    return answer(412, "");
                }
                self.files.retain(|p, _| p != to && !p.starts_with(&format!("{to}/")));
                let moved: Files = std::mem::take(&mut self.files)
                    .into_iter()
                    .map(|(other, contents)| match other.strip_prefix(&path) {
                        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
                            (format!("{to}{rest}"), contents)
                        }
                        _ => (other, contents),
                    })
                    .collect();
                self.files = moved;
                answer(201, "")
            }
            _ => answer(405, ""),
        }
    }
}

/// Goes straight to its place.
const SMALL: usize = 1000;
/// Gets its name in the end.
const LARGE: usize = 3_000_000;

fn with_header(status: u16, name: &'static str, value: &str) -> Answer {
    Answer { headers: vec![(name, value.into())], ..answer(status, "") }
}

#[tokio::test]
async fn files_and_folders() {
    let server = Server::start(|_, _| Quirk::Nothing).await;
    let session = server.session();
    let (dir, source, data) = local(LARGE);
    session.make_dir(&"/dav/a".into()).await.unwrap();
    let space = session.space(&"/dav/a".into()).await.unwrap().unwrap();
    assert_eq!((space.total, space.available), (100, 30));
    let error = session.make_dir(&"/dav/a".into()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::AlreadyExists, "{error}");
    let error = session.make_dir(&"/dav/b/c".into()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::NotFound, "{error}");

    let file: RemotePath = "/dav/a/file".into();
    let stored = upload(&session, &source, &file, Expect::Absent, |_| {}).await.unwrap();
    let entries = session.list(&"/dav/a".into()).await.unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!((&*entries[0].name, &entries[0].metadata), (&b"file"[..], &stored));
    let copy = dir.path().join("copy");
    download(&session, &file, &copy, |_| {}).await.unwrap();
    assert!(fs::read(&copy).unwrap() == data);
    let error = session.list(&file).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidInput, "{error}");

    let error = session.remove_dir(&"/dav/a".into()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::NotEmpty, "{error}");
    session.rename(&"/dav/a".into(), &"/dav/b".into(), false).await.unwrap();
    assert_eq!(server.files(), ["b", "b/file"]);
    remove_tree(&session, &"/dav/b".into(), &Tally::default()).await.unwrap();
    assert!(server.files().is_empty());
}

/// Servers follow links by themselves, and do not tell.
#[tokio::test]
async fn links_that_lead_back_do_not_go_on_forever() {
    let state: Arc<Mutex<State>> = Arc::default();
    let real = state.clone();
    // Both `back` and `again` are links to the folder that they are in.
    let server = Server::start(move |_, request| {
        let mut path = request.path.trim_end_matches('/').to_owned();
        if path.len() > 45 {
            return Quirk::Instead(answer(403, "went in circles"));
        }
        let asked = path.clone();
        for link in ["/back", "/again"] {
            path = path.replace(link, "");
        }
        if path == asked {
            return Quirk::Nothing;
        }
        let mut answer =
            real.lock().unwrap().perform(&Request { path: path.clone(), ..request.clone() });
        let body = String::from_utf8(answer.body).unwrap();
        answer.body = body.replace(&format!("<D:href>{path}"), &format!("<D:href>{asked}")).into();
        Quirk::Instead(answer)
    })
    .await;
    server.make_dir("/dav/site");
    server.make_dir("/dav/site/back");
    server.make_dir("/dav/site/again");
    server.make_dir("/dav/site/same");
    server.make_dir("/dav/site/same/same");
    server.make_dir("/dav/site/same/same/same");
    server.put("/dav/site/index", "hello");
    server.put("/dav/site/same/same/same/deep", "still here");
    state.lock().unwrap().files = server.state.lock().unwrap().files.clone();

    let local = tempfile::tempdir().unwrap();
    let to = local.path().join("site");
    let (saved, problems) = download_tree(
        &server.session(),
        &"/dav/site".into(),
        &to,
        Existing::Fail,
        &Ledger::default(),
    )
    .await
    .unwrap();
    assert_eq!(fs::read(saved.join("index")).unwrap(), b"hello");
    assert_eq!(fs::read(saved.join("same/same/same/deep")).unwrap(), b"still here");
    let mut paths: Vec<_> = problems.iter().map(|problem| &*problem.path).collect();
    paths.sort_unstable();
    let expected = ["again/again", "again/back", "back/again", "back/back"];
    assert_eq!(paths, expected.map(|path| format!("/dav/site/{path}")), "{problems:?}");
    assert!(problems.iter().all(|problem| problem.error.kind == ErrorKind::Unsupported));
}

/// Servers delete what is in the way of a move, including whole folders.
#[tokio::test]
async fn renaming_never_replaces_folders() {
    let server = Server::start(|_, _| Quirk::Nothing).await;
    server.make_dir("/dav/full");
    for path in ["/dav/full/a", "/dav/x", "/dav/y"] {
        server.put(path, path);
    }
    server.make_dir("/dav/empty");
    let session = server.session();
    let rename = async |from: &str, to: &str, replace| {
        session.rename(&from.into(), &to.into(), replace).await.map_err(|error| error.kind)
    };
    for replace in [true, false] {
        assert_eq!(rename("/dav/x", "/dav/full", replace).await, Err(ErrorKind::AlreadyExists));
        assert_eq!(rename("/dav/empty", "/dav/full", replace).await, Err(ErrorKind::AlreadyExists));
        assert_eq!(rename("/dav/empty", "/dav/x", replace).await, Err(ErrorKind::AlreadyExists));
        assert_eq!(rename("/dav/missing", "/dav/z", replace).await, Err(ErrorKind::NotFound));
    }
    assert_eq!(rename("/dav/x", "/dav/y", false).await, Err(ErrorKind::AlreadyExists));
    rename("/dav/x", "/dav/y", true).await.unwrap();
    assert_eq!(server.contents("/dav/y"), b"/dav/x");
    assert_eq!(server.files(), ["empty", "full", "full/a", "y"]);
}

fn digest(nonce: &str) -> Quirk {
    let offer = format!("Digest realm=\"files\", qop=\"auth\", nonce=\"{nonce}\"");
    let mut answer = with_header(401, "www-authenticate", "Basic realm=\"files\"");
    answer.headers.push(("www-authenticate", offer));
    Quirk::Instead(answer)
}

#[tokio::test]
async fn passwords_are_not_revealed_if_there_is_another_way() {
    // The server forgets what it has said after a while.
    let round = Arc::new(AtomicUsize::new(1));
    let current = round.clone();
    let server = Server::start(move |_, request| {
        let nonce = format!("nonce{}", current.load(SeqCst));
        let proof = request.header("authorization");
        match proof.contains(&format!("nonce=\"{nonce}\"")) || request.method == "HEAD" {
            true => Quirk::Nothing,
            false => digest(&nonce),
        }
    })
    .await;
    let script = Script::new(&["wonderland"], None);
    let session = server.session_in("/dav", Some("alice"), &script);
    let (_dir, source, data) = local(LARGE);
    for n in 2..4 {
        session.list(&"/dav".into()).await.unwrap();
        round.store(n, SeqCst);
        let file = format!("/dav/{n}");
        upload(&session, &source, &(&*file).into(), Expect::Absent, |_| {}).await.unwrap();
        assert!(server.contents(&file) == data);
    }
    assert_eq!(script.asked(), ["password"]);
    let logins: Vec<_> =
        server.requests().iter().map(|r| r.header("authorization").to_owned()).collect();
    assert!(logins.iter().all(|login| login.is_empty() || login.starts_with("Digest ")));
}

/// Proofs are numbered, so that nobody can use one again. Some servers do not even take them out of
/// order, as happens if several connections share a count.
#[tokio::test]
async fn every_connection_proves_the_password_on_its_own() {
    let last = Mutex::new((0, BTreeMap::<String, u32>::new()));
    let server = Server::start(move |_, request| {
        if request.method == "HEAD" {
            return Quirk::Nothing;
        }
        let mut last = last.lock().unwrap();
        let (given, counts) = &mut *last;
        let proof = request.header("authorization");
        let part = |name: &str| proof.split_once(name).map(|(_, rest)| rest);
        let nonce = part("nonce=\"").and_then(|rest| rest.split('"').next()).unwrap_or_default();
        let count = part("nc=").and_then(|rest| u32::from_str_radix(&rest[..8], 16).ok());
        if let Some(known) = counts.get_mut(nonce)
            && count == Some(*known + 1)
        {
            *known += 1;
            return Quirk::Nothing;
        }
        *given += 1;
        let nonce = format!("nonce{given}");
        counts.insert(nonce.clone(), 0);
        digest(&nonce)
    })
    .await;
    let session = server.session_in("/dav", Some("alice"), &Script::new(&["wonderland"], None));
    let lists = (0..200).map(|_| {
        let session = session.clone();
        tokio::spawn(async move { session.list(&"/dav".into()).await })
    });
    for list in lists.collect::<Vec<_>>() {
        list.await.unwrap().unwrap();
    }
    let (_dir, source, _) = local(SMALL);
    for n in 0..20 {
        upload(&session, &source, &(&*format!("/dav/{n}")).into(), Expect::Absent, |_| {})
            .await
            .unwrap();
    }
    let refused = server.requests().iter().filter(|r| r.header("authorization").is_empty()).count();
    assert!(refused <= 8, "asked {refused} times without a proof");
}

#[tokio::test]
async fn wrong_passwords_are_asked_for_again() {
    let server = Server::start(|_, request| match request.header("authorization") {
        "Basic YWxpY2U6d29uZGVybGFuZA==" => Quirk::Nothing,
        _ => Quirk::Instead(with_header(401, "www-authenticate", "Basic realm=\"files\"")),
    })
    .await;
    let script = Script::new(&["looking-glass", "wonderland"], None);
    server.session_in("/dav", Some("alice"), &script).connect().await.unwrap();
    assert_eq!(script.asked(), ["password", "password"]);

    let script = Script::new(&["a", "b", "c", "d"], None);
    let error = server.session_in("/dav", Some("alice"), &script).connect().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::AuthenticationFailed, "{error}");
    assert_eq!(script.asked().len(), 3);

    let error = server.session().connect().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::AuthenticationFailed, "{error}");
}

#[tokio::test]
async fn clouds_are_found_without_knowing_the_folder() {
    let server = Server::start(|_, request| match request.path.trim_end_matches('/') {
        "" => Quirk::Instead(with_header(302, "location", "/login")),
        _ => Quirk::Nothing,
    })
    .await;
    for path in ["/remote.php", "/remote.php/webdav"] {
        server.make_dir(path);
    }
    let session = server.session_in("", None, &Script::silent());
    assert_eq!(session.home().await.unwrap(), "/remote.php/webdav".into());
    // What was entered goes by the address of the server.
    let session = server.session_in("remote.php/webdav", None, &Script::silent());
    assert_eq!(session.home().await.unwrap(), "/".into());
}

#[tokio::test]
async fn other_web_servers_are_told_apart() {
    let page = "<!DOCTYPE html><html><body>Welcome!<br></body></html>";
    for status in [200, 302, 404, 405, 501] {
        let server = Server::start(move |_, _| Quirk::Instead(answer(status, page))).await;
        // Nobody should have to enter a password only to find that out.
        let script = Script::silent();
        let error = server.session_in("", Some("alice"), &script).connect().await.unwrap_err();
        assert!(error.message.contains("does not offer WebDAV"), "{error}");
        assert_eq!(error.kind, ErrorKind::Unsupported, "{error}");
        assert!(script.asked().is_empty());
    }
}

#[tokio::test]
async fn folders_may_have_to_end_with_a_slash() {
    let server = Server::start(|_, request| match request.path.as_str() {
        "/dav/a" => {
            Quirk::Instead(with_header(301, "location", "http://elsewhere.example.com/dav/a/"))
        }
        "/dav/b" => Quirk::Instead(with_header(301, "location", "/other/")),
        _ => Quirk::Nothing,
    })
    .await;
    server.make_dir("/dav/a");
    let session = server.session();
    let found = session.stat(&"/dav/a".into()).await.unwrap();
    assert_eq!(found.kind, EntryKind::Directory);
    let error = session.stat(&"/dav/b".into()).await.unwrap_err();
    assert!(error.message.contains("moved to /other/"), "{error}");
    session.remove_dir(&"/dav/a".into()).await.unwrap();
}

/// Behind a proxy that takes care of encryption, servers think that they are at another address.
#[tokio::test]
async fn servers_that_do_not_know_their_own_name() {
    let server = Server::start(|_, request| match request.header("destination") {
        to if to.contains("://") => Quirk::Instead(answer(502, "")),
        _ => Quirk::Nothing,
    })
    .await;
    server.put("/dav/a", "content");
    let session = server.session();
    session.rename(&"/dav/a".into(), &"/dav/b".into(), false).await.unwrap();
    session.rename(&"/dav/b".into(), &"/dav/c".into(), false).await.unwrap();
    assert_eq!(server.files(), ["c"]);
    assert_eq!(server.methods().iter().filter(|method| *method == "MOVE").count(), 3);
}

#[tokio::test]
async fn conditions_are_not_required() {
    for status in [412, 400, 501] {
        let server = Server::start(move |_, request| match request.has_condition() {
            true => Quirk::Instead(answer(status, "")),
            false => Quirk::Nothing,
        })
        .await;
        let session = server.session();
        let (_dir, source, data) = local(SMALL);
        let file = "/dav/file".into();
        let stored = upload(&session, &source, &file, Expect::Absent, |_| {}).await.unwrap();
        assert_eq!(server.contents("/dav/file"), data);
        // It still looks first.
        fs::write(&source, "other").unwrap();
        let error = upload(&session, &source, &file, Expect::Absent, |_| {}).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::AlreadyExists, "{error}");
        let expect = Expect::Unchanged(stored.fingerprint());
        upload(&session, &source, &file, expect, |_| {}).await.unwrap();
        fs::write(&source, "different").unwrap();
        let error = upload(&session, &source, &file, expect, |_| {}).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::RemoteChanged, "{error}");
        assert_eq!(server.requests().iter().filter(|r| r.has_condition()).count(), 1);
    }
}

#[tokio::test]
async fn edits_do_not_overwrite_the_work_of_others() {
    // Just after we looked.
    let server = Server::start(|_, request| match request.method.as_str() {
        "PUT" => Quirk::Change("/dav/file", "theirs".into()),
        _ => Quirk::Nothing,
    })
    .await;
    server.put("/dav/file", "original");
    let session = server.session();
    let expect = Expect::Unchanged(session.fingerprint(&"/dav/file".into()).await.unwrap());
    let (_dir, source, _) = local(SMALL);
    let error = upload(&session, &source, &"/dav/file".into(), expect, |_| {}).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::RemoteChanged, "{error}");
    assert_eq!(server.contents("/dav/file"), b"theirs");
}

#[tokio::test]
async fn uploads_of_which_we_never_hear_that_they_succeeded() {
    for (size, method) in [(SMALL, "PUT"), (LARGE, "MOVE")] {
        for expect in [Expect::Absent, Expect::Anything] {
            let is_broken = Mutex::new(false);
            let server = Server::start(move |_, request| {
                let mut is_broken = is_broken.lock().unwrap();
                match request.method == method && !std::mem::replace(&mut *is_broken, true) {
                    true => Quirk::Unheard,
                    false => Quirk::Nothing,
                }
            })
            .await;
            let (_dir, source, data) = local(size);
            let file = "/dav/new".into();
            let stored = upload(&server.session(), &source, &file, expect, |_| {}).await.unwrap();
            assert_eq!(stored.size, Some(size as u64));
            assert!(server.contents("/dav/new") == data);
            assert_eq!(server.files(), ["new"]);
        }
    }
}

/// Many servers write what they get straight into the file, and leave it like that if there is no
/// more.
#[tokio::test]
async fn uploads_that_are_cut_off_are_completed() {
    for (size, original) in
        [(SMALL, None), (SMALL, Some("old")), (LARGE, None), (LARGE, Some("old"))]
    {
        let server = Server::start(|_, _| Quirk::Nothing).await;
        let session = server.session();
        let file = "/dav/file".into();
        let expect = match original {
            Some(original) => {
                server.put("/dav/file", original);
                Expect::Unchanged(session.fingerprint(&file).await.unwrap())
            }
            None => Expect::Absent,
        };
        server.state.lock().unwrap().cut = Some(size / 2);
        let (_dir, source, data) = local(size);
        upload(&session, &source, &file, expect, |_| {}).await.unwrap();
        assert!(server.contents("/dav/file") == data, "{size} {original:?}");
        assert_eq!(server.files(), ["file"]);
    }
}

/// Servers may take a while to notice that a connection is gone, and lock the file until then.
#[tokio::test]
async fn uploads_wait_for_locks_of_their_own() {
    for (size, original) in [(SMALL, None), (LARGE, None), (LARGE, Some("old"))] {
        let locked = Arc::new(Mutex::new(None));
        let first = locked.clone();
        let server = Server::start(move |_, request| {
            let mut locked = first.lock().unwrap();
            match (&*locked, request.method.as_str()) {
                (None, "PUT") => {
                    *locked = Some((request.path.clone(), 2));
                    Quirk::Instead(answer(503, ""))
                }
                (Some((path, left)), "PUT") if *path == request.path && *left > 0 => {
                    *locked = Some((path.clone(), left - 1));
                    Quirk::Instead(answer(423, ""))
                }
                _ => Quirk::Nothing,
            }
        })
        .await;
        let session = server.session();
        let file = "/dav/file".into();
        if let Some(original) = original {
            server.put("/dav/file", original);
        }
        let (_dir, source, data) = local(size);
        upload(&session, &source, &file, Expect::Anything, |_| {}).await.unwrap();
        assert!(server.contents("/dav/file") == data, "{size} {original:?}");
        assert_eq!(server.files(), ["file"]);
        assert!(!locked.lock().unwrap().as_ref().unwrap().0.is_empty());
    }

    // This one belongs to somebody else.
    let server = Server::start(|_, request| match request.method.as_str() {
        "PUT" => Quirk::Instead(answer(423, "")),
        _ => Quirk::Nothing,
    })
    .await;
    let (_dir, source, _) = local(SMALL);
    let session = server.session();
    let error = upload(&session, &source, &"/dav/a".into(), Expect::Absent, |_| {}).await;
    let error = error.unwrap_err();
    assert_eq!(error.kind, ErrorKind::PermissionDenied, "{error}");
    assert_eq!(server.methods().iter().filter(|method| *method == "PUT").count(), 1);
}

#[tokio::test]
async fn temporary_files_are_not_required() {
    // Some servers do not take files that are hidden, others cannot move any.
    for (method, status) in [("PUT", 403), ("MOVE", 405)] {
        let server = Server::start(move |_, request| {
            match request.method == method && request.path.contains("starport-upload") {
                true => Quirk::Instead(answer(status, "")),
                false => Quirk::Nothing,
            }
        })
        .await;
        let session = server.session();
        let (_dir, source, data) = local(LARGE);
        for name in ["/dav/a", "/dav/b"] {
            upload(&session, &source, &name.into(), Expect::Absent, |_| {}).await.unwrap();
            assert!(server.contents(name) == data);
        }
        // Deleting it goes on in the background.
        for _ in 0..100 {
            if server.files().len() == 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(server.files(), ["a", "b"]);
        // Learned once and for all.
        let puts = server.requests().iter().filter(|request| request.method == "PUT").count();
        assert_eq!(puts, 3);
    }
}

#[tokio::test]
async fn downloads_continue_even_if_the_server_starts_over() {
    for has_ranges in [true, false] {
        let server = Server::start(|_, _| Quirk::Nothing).await;
        let data: String = noise(LARGE).iter().map(|byte| char::from(byte % 64 + 48)).collect();
        server.put("/dav/file", &data);
        // Slow enough for most of it to be still on its way.
        let link = Link { bytes_per_second: Some(6_000_000), ..Link::default() };
        let proxy = Proxy::start(server.port, link).await;
        server.state.lock().unwrap().lacks_ranges = !has_ranges;
        let session = Server { port: proxy.port, state: server.state.clone() }.session();
        let dir = tempfile::tempdir().unwrap();
        let copy = dir.path().join("copy");
        let is_cut = AtomicBool::new(false);
        let cut = |progress: Progress| {
            if progress.transferred > 500_000 && !is_cut.swap(true, SeqCst) {
                proxy.cut();
            }
        };
        download(&session, &"/dav/file".into(), &copy, cut).await.unwrap();
        assert!(fs::read_to_string(&copy).unwrap() == data);
        let requests = server.requests();
        let ranges = requests.iter().filter(|request| !request.header("range").is_empty());
        assert_eq!(ranges.count(), 1);
    }
}

#[tokio::test]
async fn servers_that_are_busy_or_hang_up() {
    let server = Server::start(|number, _| match number {
        number if number % 3 == 0 => Quirk::Instead(answer(503, "")),
        _ => Quirk::HangUp,
    })
    .await;
    let session = server.session();
    let (_dir, source, data) = local(LARGE);
    session.make_dir(&"/dav/a".into()).await.unwrap();
    upload(&session, &source, &"/dav/a/b".into(), Expect::Absent, |_| {}).await.unwrap();
    assert!(server.contents("/dav/a/b") == data);
    assert_eq!(session.list(&"/dav/a".into()).await.unwrap().len(), 1);
}

#[tokio::test]
async fn refusals_say_why() {
    let reason = "<d:error xmlns:d=\"DAV:\" xmlns:s=\"http://sabredav.org/ns\">\
                  <s:message>No colons, please</s:message></d:error>";
    let locked = "<D:multistatus xmlns:D=\"DAV:\"><D:response><D:href>/dav/full/a</D:href>\
                  <D:status>HTTP/1.1 423 Locked</D:status></D:response></D:multistatus>";
    let server = Server::start(move |_, request| match (request.method.as_str(), &*request.path) {
        ("PUT", _) => Quirk::Instead(answer(400, reason)),
        ("DELETE", _) => Quirk::Instead(answer(207, locked)),
        _ => Quirk::Nothing,
    })
    .await;
    server.make_dir("/dav/full");
    let session = server.session();
    let (_dir, source, _) = local(SMALL);
    let error = upload(&session, &source, &"/dav/a:b".into(), Expect::Anything, |_| {}).await;
    assert!(error.unwrap_err().message.contains("No colons, please"));
    let error = session.remove_dir(&"/dav/full".into()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::PermissionDenied, "{error}");
    assert!(error.message.starts_with("/dav/full/a: someone else"), "{error}");
    let error = session.remove_dir(&"/".into()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unsupported, "{error}");
}

#[tokio::test]
async fn rejected_uploads_do_not_overwrite_prefix_or_empty_files() {
    for existing in ["abc", ""] {
        let server = Server::start(move |_, request| match request.method.as_str() {
            "PUT" => Quirk::Change("/dav/file", existing.into()),
            _ => Quirk::Nothing,
        })
        .await;
        let session = server.session();
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        fs::write(&source, "abcdef").unwrap();
        let error = upload(&session, &source, &"/dav/file".into(), Expect::Absent, |_| {})
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::AlreadyExists, "{error}");
        assert_eq!(server.contents("/dav/file"), existing.as_bytes());
        assert_eq!(server.methods().iter().filter(|method| *method == "PUT").count(), 1);
    }

    // Same for Expect::Unchanged when another client replaced the file with a prefix of ours.
    let server = Server::start(|_, request| match request.method.as_str() {
        "PUT" => Quirk::Change("/dav/file", "abc".into()),
        _ => Quirk::Nothing,
    })
    .await;
    server.put("/dav/file", "original");
    let session = server.session();
    let expect = Expect::Unchanged(session.fingerprint(&"/dav/file".into()).await.unwrap());
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    fs::write(&source, "abcdef").unwrap();
    let error = upload(&session, &source, &"/dav/file".into(), expect, |_| {}).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::RemoteChanged, "{error}");
    assert_eq!(server.contents("/dav/file"), b"abc");

    // An empty file left behind after an interruption cannot establish ownership.
    let server = Server::start(|_, _| Quirk::Nothing).await;
    server.state.lock().unwrap().cut = Some(0);
    let session = server.session();
    let error =
        upload(&session, &source, &"/dav/empty".into(), Expect::Absent, |_| {}).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::AlreadyExists, "{error}");
    assert_eq!(server.contents("/dav/empty"), b"");
}

#[tokio::test]
async fn discovered_webdav_root_cannot_be_deleted() {
    let server = Server::start(|_, request| match request.path.trim_end_matches('/') {
        "" => Quirk::Instead(answer(405, "")),
        _ => Quirk::Nothing,
    })
    .await;
    server.make_dir("/remote.php");
    server.make_dir("/remote.php/webdav");
    server.put("/remote.php/webdav/report", "important");
    let session = server.session_in("", None, &Script::silent());
    let home = session.home().await.unwrap();
    assert_eq!(home, "/remote.php/webdav".into());
    let error = remove_tree(&session, &home, &Tally::default()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unsupported, "{error}");
    assert_eq!(server.contents("/remote.php/webdav/report"), b"important");
    assert!(!server.methods().iter().any(|method| method == "DELETE"));
}

#[tokio::test]
async fn incomplete_listings_refuse_collection_deletion() {
    let forbidden_child = "<D:multistatus xmlns:D=\"DAV:\">\
        <D:response><D:href>/dav/dir/</D:href><D:propstat><D:prop>\
        <D:resourcetype><D:collection/></D:resourcetype></D:prop>\
        <D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>\
        <D:response><D:href>/dav/dir/secret</D:href>\
        <D:status>HTTP/1.1 403 Forbidden</D:status></D:response>\
        </D:multistatus>";
    let server = Server::start(move |_, request| {
        if request.method == "PROPFIND" && request.header("depth") == "1" {
            Quirk::Instead(answer(207, forbidden_child))
        } else {
            Quirk::Nothing
        }
    })
    .await;
    server.make_dir("/dav/dir");
    server.put("/dav/dir/secret", "hidden");
    let session = server.session();
    assert_eq!(
        session.list(&"/dav/dir".into()).await.unwrap_err().kind,
        ErrorKind::PermissionDenied
    );
    let error = session.remove_dir(&"/dav/dir".into()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::PermissionDenied, "{error}");
    let error =
        remove_tree(&session, &"/dav/dir".into(), &Tally::default()).await.map(|_| ()).unwrap_err();
    assert_eq!(error.kind, ErrorKind::PermissionDenied, "{error}");
    assert!(!server.methods().iter().any(|method| method == "DELETE"));
    assert_eq!(server.contents("/dav/dir/secret"), b"hidden");
}

#[tokio::test]
async fn file_deletion_does_not_follow_redirect_to_folder() {
    let server =
        Server::start(|_, request| match (request.method.as_str(), request.path.as_str()) {
            ("DELETE", "/dav/name") => Quirk::Instead(with_header(301, "location", "/dav/name/")),
            _ => Quirk::Nothing,
        })
        .await;
    server.put("/dav/name", "was a file");
    let session = server.session();
    let error = session.remove_file(&"/dav/name".into()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::RemoteChanged, "{error}");
    let deletes: Vec<_> =
        server.requests().into_iter().filter(|request| request.method == "DELETE").collect();
    assert_eq!(deletes.len(), 1);
    assert_eq!(deletes[0].path, "/dav/name");
}

#[tokio::test]
async fn resumed_downloads_verify_content_range() {
    for bad_range in [Some("bytes 0-2/6"), Some("bytes 3-5/9"), None] {
        let is_first = AtomicBool::new(true);
        let server = Server::start(move |_, request| match request.method.as_str() {
            // Send half of the 6-byte file and cut the connection.
            "GET" if is_first.swap(false, SeqCst) => Quirk::Short(3),
            "GET" => {
                let headers = bad_range.map(|value| ("content-range", value.to_owned()));
                let headers = headers.into_iter().collect();
                Quirk::Instead(Answer { headers, ..answer(206, "abc") })
            }
            _ => Quirk::Nothing,
        })
        .await;
        server.put("/dav/file", "abcdef");
        let session = server.session();
        let dir = tempfile::tempdir().unwrap();
        let copy = dir.path().join("copy");
        let error = download(&session, &"/dav/file".into(), &copy, |_| {}).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Server, "{bad_range:?}: {error}");
        assert!(!copy.exists(), "{bad_range:?} should not have saved a corrupted file");
    }
}

#[tokio::test]
async fn malformed_multistatus_fails_delete_and_move() {
    let truncated = "<D:multistatus xmlns:D=\"DAV:\"><D:response><D:href>/dav/a</D:href>\
                     <D:status>HTTP/1.1 423 Locked</D:status></D:response>";
    let server = Server::start(move |_, request| match request.method.as_str() {
        "DELETE" | "MOVE" => Quirk::Instead(answer(207, truncated)),
        _ => Quirk::Nothing,
    })
    .await;
    server.put("/dav/a", "data");
    let session = server.session();
    let error = session.remove_file(&"/dav/a".into()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Server, "{error}");
    let error = session.rename(&"/dav/a".into(), &"/dav/b".into(), false).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Server, "{error}");
}

#[tokio::test]
async fn login_probe_is_reused_for_initial_upload_and_download() {
    for use_digest in [false, true] {
        // 1. Tiny upload on a fresh session: unauth PROPFIND -> auth PROPFIND -> PUT -> PROPFIND.
        let server = Server::start(move |_, request| {
            let auth = request.header("authorization");
            let ok = match use_digest {
                false => auth == "Basic YWxpY2U6d29uZGVybGFuZA==",
                true => auth.starts_with("Digest ") && auth.contains("nonce=\"once\""),
            };
            if ok {
                Quirk::Nothing
            } else if use_digest {
                digest("once")
            } else {
                Quirk::Instead(with_header(401, "www-authenticate", "Basic realm=\"files\""))
            }
        })
        .await;
        let script = Script::new(&["wonderland"], None);
        let session = server.session_in("/dav", Some("alice"), &script);
        let (_dir, source, data) = local(SMALL);
        let file = RemotePath::from("/dav/tiny.bin");
        let stored = upload(&session, &source, &file, Expect::Absent, |_| {}).await.unwrap();
        assert_eq!(stored.size, Some(SMALL as u64));
        assert_eq!(server.contents("/dav/tiny.bin"), data);
        let requests = server.requests();
        let summaries: Vec<_> = requests.iter().map(Request::summary).collect();
        assert_eq!(
            summaries,
            [
                "PROPFIND /dav/tiny.bin",
                "PROPFIND /dav/tiny.bin",
                "PUT /dav/tiny.bin",
                "PROPFIND /dav/tiny.bin",
            ],
            "digest={use_digest}"
        );
        if use_digest {
            assert!(
                requests.iter().all(|r| {
                    let a = r.header("authorization");
                    a.is_empty() || a.starts_with("Digest ")
                }),
                "password sent as Basic"
            );
        }

        // 2. Single-file download via `download_tree` on a fresh session: unauth PROPFIND -> auth
        //    PROPFIND -> GET, all on one TCP connection (no duplicate PROPFIND or second Digest 401).
        let proxy = Proxy::start(server.port, Link::default()).await;
        let dl_requests_before = server.requests().len();
        let target = WebdavTarget {
            host: "127.0.0.1".into(),
            port: Some(proxy.port),
            user: Some("alice".into()),
            folder: "/dav/tiny.bin".into(),
            encrypted: false,
        };
        let dl_session = Session::new(
            WebdavConnector::new(target, Script::new(&["wonderland"], None)).unwrap(),
            4,
        );
        let out_dir = tempfile::tempdir().unwrap();
        let copy = out_dir.path().join("tiny.bin");
        let (_, problems) =
            download_tree(&dl_session, &file, &copy, Existing::Fail, &Ledger::default())
                .await
                .unwrap();
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(fs::read(&copy).unwrap(), data);
        assert_eq!(
            proxy.connections(),
            1,
            "download opened extra TCP connection (digest={use_digest})"
        );
        let dl_requests: Vec<_> = server.requests()[dl_requests_before..].to_vec();
        let dl_summaries: Vec<_> = dl_requests.iter().map(Request::summary).collect();
        assert_eq!(
            dl_summaries,
            ["PROPFIND /dav/tiny.bin", "PROPFIND /dav/tiny.bin", "GET /dav/tiny.bin"],
            "digest={use_digest}"
        );
    }
}

#[tokio::test]
async fn connect_does_not_leave_stale_login_stat_cache() {
    let server = Server::start(|_, _| Quirk::Nothing).await;
    server.put("/dav/file", "v1");
    let session = server.session_in("/dav/file", None, &Script::silent());
    session.connect().await.unwrap();

    // Another client replaces the file after `connect()` released its lease.
    server.put("/dav/file", "version two");
    let meta = session.stat(&"/dav/file".into()).await.unwrap();
    assert_eq!(meta.size, Some(11));

    // And an upload expecting absence must still notice a file created after `connect()`.
    let session2 = server.session_in("/dav/new", None, &Script::silent());
    session2.connect().await.unwrap();
    server.put("/dav/new", "created meanwhile");
    let (_dir, source, _) = local(SMALL);
    let error =
        upload(&session2, &source, &"/dav/new".into(), Expect::Absent, |_| {}).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::AlreadyExists, "{error}");
    assert_eq!(server.contents("/dav/new"), b"created meanwhile");
}

#[tokio::test]
async fn login_falls_back_to_folder_when_headed_probe_is_rejected_or_hides_digest() {
    // 1. Server rejects an illegal child filename with 400 even before auth; login must still
    //    succeed against the configured folder and surface the 400 on the upload itself.
    let reason = "<d:error xmlns:d=\"DAV:\" xmlns:s=\"http://sabredav.org/ns\">\
                  <s:message>No colons</s:message></d:error>";
    let server = Server::start(move |_, request| {
        if request.path == "/dav/a%3Ab" {
            return Quirk::Instead(answer(400, reason));
        }
        Quirk::Nothing
    })
    .await;
    let session = server.session();
    let (_dir, source, _) = local(SMALL);
    let error =
        upload(&session, &source, &"/dav/a:b".into(), Expect::Absent, |_| {}).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Server, "{error}");
    assert!(error.message.contains("No colons"), "{error}");

    // 2. Server checks existence before auth on missing child paths (404 without WWW-Authenticate),
    //    while requiring Digest auth on the folder and on PUT. Login must still discover Digest
    //    via the configured folder and never reveal the password with Basic auth.
    let server = Server::start(|_, request| {
        let auth = request.header("authorization");
        if auth.starts_with("Digest ") && auth.contains("nonce=\"secret\"") {
            return Quirk::Nothing;
        }
        if request.method == "PROPFIND" && request.path == "/dav/new.bin" {
            return Quirk::Instead(answer(404, ""));
        }
        digest("secret")
    })
    .await;
    let script = Script::new(&["wonderland"], None);
    let session = server.session_in("/dav", Some("alice"), &script);
    let (_dir, source, data) = local(SMALL);
    upload(&session, &source, &"/dav/new.bin".into(), Expect::Absent, |_| {}).await.unwrap();
    assert_eq!(server.contents("/dav/new.bin"), data);
    assert!(
        server.requests().iter().all(|r| {
            let auth = r.header("authorization");
            auth.is_empty() || auth.starts_with("Digest ")
        }),
        "password must never be sent with Basic auth"
    );
}
