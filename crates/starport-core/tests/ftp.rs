//! What only some FTP servers do. A made-up one does it here; see servers.rs for real ones.

mod common;

use std::{
    collections::{BTreeMap, BTreeSet},
    net::Ipv4Addr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
};

use common::*;
use starport_core::{
    EntryKind, ErrorKind, Exchange, Existing, Ledger, Session, Site, download_tree,
    ftp::{FtpConnector, FtpTarget, Security},
    upload_tree,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};

const HOME: &str = "/home/alice";
/// Listing these goes on until the client hangs up.
const ENDLESS_LINES: &str = "/endless-lines";
const ENDLESS_LINE: &str = "/endless-line";
/// Takes options for names here, and does not say that there is no such file.
const LITERAL: &str = "/literal";
/// The only file.
const DATED: &str = "/dated/file";

/// Has nothing but folders and perhaps a single file, and does not delete the one that a session is in.
struct Server {
    port: u16,
    state: Arc<State>,
}

struct State {
    folders: Mutex<BTreeSet<String>>,
    commands: Mutex<Vec<String>>,
    crash_listing: Mutex<Option<String>>,
    refuse_login: std::sync::atomic::AtomicBool,
    has_facts: bool,
    knows_home: bool,
    /// The hour at which [`DATED`] was changed. Listings are in another time zone, and leave out the seconds.
    changed: Mutex<Option<u32>>,
}

impl Server {
    async fn start(folders: &[&str], has_facts: bool, knows_home: bool) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let folders = ["/", "/home", HOME].iter().chain(folders).map(ToString::to_string);
        let state = Arc::new(State {
            folders: Mutex::new(folders.collect()),
            commands: Mutex::default(),
            crash_listing: Mutex::default(),
            refuse_login: Default::default(),
            has_facts,
            knows_home,
            changed: Mutex::default(),
        });
        let shared = state.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let state = shared.clone();
                tokio::spawn(async move { drop(state.serve(stream).await) });
            }
        });
        Self { port, state }
    }

    /// With a single connection, so that everything happens on the same one.
    fn session(&self) -> Session {
        let target = FtpTarget {
            host: "127.0.0.1".into(),
            port: Some(self.port),
            user: None,
            security: Security::None,
        };
        Session::new(FtpConnector::new(target, Script::silent()).unwrap(), 1)
    }

    fn count(&self, verb: &str) -> usize {
        let commands = self.state.commands.lock().unwrap();
        commands.iter().filter(|line| line.split(' ').next() == Some(verb)).count()
    }
}

impl State {
    async fn serve(&self, stream: TcpStream) -> std::io::Result<()> {
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        let mut current = HOME.to_owned();
        let mut passive = None;
        write.write_all(b"220 hello\r\n").await?;
        while let Some(line) = lines.next_line().await? {
            self.commands.lock().unwrap().push(line.clone());
            let (verb, argument) = line.split_once(' ').unwrap_or((&line, ""));
            let path = absolute(&current, argument);
            let exists = self.folders.lock().unwrap().contains(&path);
            let reply = match verb {
                "USER" => "331 go on".into(),
                "PASS" if self.refuse_login.load(std::sync::atomic::Ordering::Relaxed) => {
                    return write.write_all(b"500 OOPS: vsftpd: refusing writable root\r\n").await;
                }
                "PASS" => "230 welcome".into(),
                "FEAT" if self.has_facts => {
                    "211-features\r\n MLST type*;\r\n EPSV\r\n211 end".into()
                }
                "FEAT" if self.changed.lock().unwrap().is_some() => {
                    "211-features\r\n MDTM\r\n EPSV\r\n211 end".into()
                }
                "MDTM" | "DELE" if path == DATED => {
                    let mut changed = self.changed.lock().unwrap();
                    match (verb, *changed) {
                        (_, None) => "550 no such file".into(),
                        ("MDTM", Some(hour)) => format!("213 20240101{hour:02}0042"),
                        _ => {
                            *changed = None;
                            "250 fine".into()
                        }
                    }
                }
                "FEAT" => "211-features\r\n EPSV\r\n211 end".into(),
                "OPTS" | "TYPE" | "NOOP" => "200 fine".into(),
                "PWD" if self.knows_home => format!("257 \"{current}\" is where you are"),
                "CWD" if exists => {
                    current = path;
                    "250 fine".into()
                }
                "RMD" if path == current => "550 it is in use".into(),
                "RMD" if exists => {
                    self.folders.lock().unwrap().remove(&path);
                    "250 fine".into()
                }
                "CWD" | "RMD" => "550 no such folder".into(),
                "EPSV"
                    if self
                        .crash_listing
                        .lock()
                        .unwrap()
                        .take_if(|dir| *dir == current)
                        .is_some() =>
                {
                    return write.write_all(b"500 OOPS: vsf_sysutil_bind\r\n").await;
                }
                "EPSV" => {
                    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
                    let port = listener.local_addr()?.port();
                    passive = Some(listener);
                    format!("229 go ahead (|||{port}|)")
                }
                "MLSD" | "LIST" => {
                    let (mut data, _) = passive.take().unwrap().accept().await?;
                    write.write_all(b"150 here it comes\r\n").await?;
                    let endless = match current.as_str() {
                        ENDLESS_LINES => Some("; a\n"),
                        ENDLESS_LINE => Some("aaaa"),
                        _ => None,
                    };
                    if let Some(piece) = endless {
                        let piece = piece.repeat(16 << 10);
                        while data.write_all(piece.as_bytes()).await.is_ok() {}
                    }
                    if current != LITERAL || argument != "-a" {
                        data.write_all(self.listing(&current, verb).as_bytes()).await?;
                    }
                    data.shutdown().await?;
                    "226 done".into()
                }
                "RETR" if path == DATED => {
                    let exists = self.changed.lock().unwrap().is_some();
                    if !exists {
                        passive.take();
                        "550 no such file".into()
                    } else {
                        let (mut data, _) = passive.take().unwrap().accept().await?;
                        write.write_all(b"150 here it comes\r\n").await?;
                        data.write_all(b"12345678").await?;
                        data.shutdown().await?;
                        "226 done".into()
                    }
                }
                _ => "502 what?".into(),
            };
            write.write_all(format!("{reply}\r\n").as_bytes()).await?;
        }
        Ok(())
    }

    fn listing(&self, folder: &str, verb: &str) -> String {
        if DATED.rsplit_once('/').is_some_and(|(parent, _)| parent == folder) {
            let line =
                |hour| format!("-rw-r--r-- 1 alice alice 8 Jan 01 {:02}:00 file\r\n", hour + 2);
            return self.changed.lock().unwrap().map(line).unwrap_or_default();
        }
        let folders = self.folders.lock().unwrap();
        let names = folders.iter().filter_map(|path| {
            let (parent, name) = path.rsplit_once('/')?;
            let parent = if parent.is_empty() { "/" } else { parent };
            (parent == folder && !name.is_empty()).then_some(name)
        });
        names
            .map(|name| match verb {
                "MLSD" => format!("type=dir; {name}\r\n"),
                _ => format!("drwxr-xr-x 2 alice alice 4096 Jan 01 2024 {name}\r\n"),
            })
            .collect()
    }
}

fn absolute(current: &str, path: &str) -> String {
    let mut parts = Vec::new();
    let base = if path.starts_with('/') { "" } else { current };
    for part in base.split('/').chain(path.split('/')) {
        match part {
            "" | "." => {}
            ".." => drop(parts.pop()),
            part => parts.push(part),
        }
    }
    format!("/{}", parts.join("/"))
}

fn names(entries: Vec<starport_core::Entry>) -> Vec<String> {
    entries.into_iter().map(|entry| String::from_utf8(entry.name).unwrap()).collect()
}

#[tokio::test]
async fn looking_around_does_not_move_home() {
    for has_facts in [true, false] {
        let folders = ["/srv", "/srv/www", "/home/alice/a", "/home/alice/a/b"];
        let server = Server::start(&folders, has_facts, true).await;
        let session = server.session();
        assert_eq!(names(session.list(&"/srv".into()).await.unwrap()), ["www"]);
        assert_eq!(session.home().await.unwrap(), HOME.into());
        session.stat(&"/".into()).await.unwrap();
        assert_eq!(session.home().await.unwrap(), HOME.into());

        // Each from the same place, not from where the last one led.
        assert_eq!(names(session.list(&"a".into()).await.unwrap()), ["b"]);
        assert_eq!(names(session.list(&"a".into()).await.unwrap()), ["b"]);
        assert_eq!(names(session.list(&"a/b".into()).await.unwrap()), [""; 0]);
        assert_eq!(names(session.list(&".".into()).await.unwrap()), ["a"]);
        assert_eq!(session.stat(&"a/b".into()).await.unwrap().kind, EntryKind::Directory);
        session.remove_dir(&"a/b".into()).await.unwrap();
        assert_eq!(session.stat(&"a/b".into()).await.unwrap_err().kind, ErrorKind::NotFound);
    }
}

#[tokio::test]
async fn deletes_a_folder_it_has_just_listed() {
    let folders = ["/srv", "/srv/one", "/srv/two", "/srv/three"];
    let server = Server::start(&folders, true, true).await;
    let session = server.session();
    session.list(&"/srv/one".into()).await.unwrap();
    let before = server.count("CWD");
    for name in ["/srv/one", "/srv/two", "/srv/three"] {
        session.remove_dir(&name.into()).await.unwrap();
    }
    assert_eq!(server.count("CWD") - before, 1, "leaving it once is enough");
    assert_eq!(names(session.list(&"/srv".into()).await.unwrap()), [""; 0]);
}

#[tokio::test]
async fn works_without_knowing_where_home_is() {
    let server = Server::start(&["/srv", "/srv/www"], true, false).await;
    let session = server.session();
    assert_eq!(names(session.list(&"/srv".into()).await.unwrap()), ["www"]);
    assert_eq!(session.home().await.unwrap_err().kind, ErrorKind::Unsupported);
    session.remove_dir(&"/srv/www".into()).await.unwrap();
}

#[tokio::test]
async fn gives_up_on_a_listing_that_never_ends() {
    for has_facts in [true, false] {
        let server = Server::start(&[ENDLESS_LINES, ENDLESS_LINE, "/srv"], has_facts, true).await;
        let session = server.session();
        for folder in [ENDLESS_LINES, ENDLESS_LINE] {
            let error = session.list(&folder.into()).await.unwrap_err();
            assert_eq!(error.kind, ErrorKind::ConnectionLost);
            assert!(error.message.contains("never ends"), "{error}");
        }
        // Once more on a new connection each time, but not with another command.
        assert_eq!(server.count("MLSD") + server.count("LIST"), 4);
        assert_eq!(names(session.list(&"/srv".into()).await.unwrap()), [""; 0]);
    }
}

#[tokio::test]
async fn options_that_pass_for_names_do_not_make_folders_look_empty() {
    let server = Server::start(&[LITERAL, "/literal/a", "/literal/b"], false, true).await;
    assert_eq!(names(server.session().list(&LITERAL.into()).await.unwrap()), ["a", "b"]);
}

#[tokio::test]
async fn fatal_passive_error_reconnects_in_the_middle_of_a_tree() {
    let server = Server::start(&["/src", "/src/branch", "/src/branch/leaf"], true, true).await;
    *server.state.crash_listing.lock().unwrap() = Some("/src/branch".into());
    let local = tempfile::tempdir().unwrap();
    let copy = local.path().join("copy");
    let session = server.session();
    session.connect().await.unwrap();
    let (_, problems) =
        download_tree(&session, &"/src".into(), &copy, Existing::Fail, &Ledger::default())
            .await
            .unwrap();
    assert!(problems.is_empty());
    assert!(copy.join("branch/leaf").is_dir());
    assert_eq!(server.count("PASS"), 2);
}

#[tokio::test]
async fn fatal_login_error_keeps_the_reason_and_does_not_retry() {
    let server = Server::start(&[], true, true).await;
    server.state.refuse_login.store(true, std::sync::atomic::Ordering::Relaxed);
    let error = server.session().connect().await.unwrap_err();
    assert!(!error.is_transient());
    assert!(error.message.contains("OOPS: vsftpd: refusing writable root"));
    assert_eq!(server.count("PASS"), 1);
}

#[tokio::test]
async fn changes_show_whatever_time_zone_listings_are_in() {
    let server = Server::start(&["/dated"], false, true).await;
    let change = |hour| *server.state.changed.lock().unwrap() = Some(hour);
    change(1);
    let local = tempfile::tempdir().unwrap();
    let sites =
        [Site::There(server.session(), DATED.into()), Site::Here(local.path().join("file"))];
    let Site::There(session, _) = &sites[0] else { unreachable!() };
    let listed = session.list(&"/dated".into()).await.unwrap().remove(0).metadata;
    let known = listed.fingerprint();
    let exchange = Exchange::open([&sites[0], &sites[1]]).await.unwrap();

    // Now the exact time is what the listing said before.
    change(3);
    let error = exchange.remove_file(0, &sites[0], &known).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::RemoteChanged);
    let sent = exchange.send(1, &sites[0], &sites[1], &listed, None, |_| {}).await;
    assert_eq!(sent.unwrap_err().kind, ErrorKind::RemoteChanged);
    assert_eq!(server.count("DELE"), 0);
    assert!(!local.path().join("file").exists());

    change(1);
    assert!(server.count("MDTM") > 0, "nothing was more precise than the listing");
    exchange.remove_file(0, &sites[0], &known).await.unwrap();
    assert!(server.state.changed.lock().unwrap().is_none());
}

/// Minimal in-memory FTP server with files, folders, and an optional connection limit.
struct FileServer {
    port: u16,
    state: Arc<FileState>,
}

struct FileState {
    folders: Mutex<BTreeSet<String>>,
    files: Mutex<BTreeMap<String, Vec<u8>>>,
    /// Dangling symlinks (`path -> target`) visible in `LIST` / `MLST`, missed by `SIZE` / `CWD`.
    dangling_links: Mutex<BTreeMap<String, String>>,
    commands: Mutex<Vec<String>>,
    active: AtomicUsize,
    max_connections: usize,
    has_facts: bool,
    vsftpd: bool,
    /// Optional `(path, bytes)` injected into `files` the moment its parent folder is created via
    /// `MKD`, simulating another writer placing a file in a freshly created directory.
    inject_on_mkd: Mutex<Option<(String, Vec<u8>)>>,
    /// When set, the next `RETR` truncates its payload to this many bytes before replying `226`.
    truncate_next_retr: Mutex<Option<usize>>,
}

impl FileServer {
    async fn start(max_connections: usize, has_facts: bool) -> Self {
        Self::start_with(max_connections, has_facts, false).await
    }

    async fn start_with(max_connections: usize, has_facts: bool, vsftpd: bool) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let folders = ["/", "/home", HOME].into_iter().map(ToString::to_string).collect();
        let state = Arc::new(FileState {
            folders: Mutex::new(folders),
            files: Mutex::default(),
            dangling_links: Mutex::default(),
            commands: Mutex::default(),
            active: AtomicUsize::new(0),
            max_connections,
            has_facts,
            vsftpd,
            inject_on_mkd: Mutex::default(),
            truncate_next_retr: Mutex::default(),
        });
        let shared = state.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let state = shared.clone();
                tokio::spawn(async move {
                    let prev = state.active.fetch_add(1, SeqCst);
                    struct DropActive(Arc<FileState>);
                    impl Drop for DropActive {
                        fn drop(&mut self) {
                            self.0.active.fetch_sub(1, SeqCst);
                        }
                    }
                    let _guard = DropActive(state.clone());
                    let _ = state.serve(stream, prev >= state.max_connections).await;
                });
            }
        });
        Self { port, state }
    }

    fn session(&self) -> Session {
        let target = FtpTarget {
            host: "127.0.0.1".into(),
            port: Some(self.port),
            user: None,
            security: Security::None,
        };
        Session::batch(FtpConnector::new(target, Script::silent()).unwrap(), 4)
    }

    fn count(&self, verb: &str) -> usize {
        self.state
            .commands
            .lock()
            .unwrap()
            .iter()
            .filter(|line| line.split(' ').next() == Some(verb))
            .count()
    }
}

impl FileState {
    async fn serve(&self, mut stream: TcpStream, refuse: bool) -> std::io::Result<()> {
        if refuse {
            return stream.write_all(b"421 Too many connections from this IP\r\n").await;
        }
        let (read, mut write) = stream.into_split();
        let mut lines = BufReader::new(read).lines();
        let mut current = HOME.to_owned();
        let mut passive: Option<TcpListener> = None;
        let mut rename_from: Option<String> = None;
        let greeting =
            if self.vsftpd { b"220 (vsFTPd 3.0.5)\r\n".as_slice() } else { b"220 hello\r\n" };
        write.write_all(greeting).await?;
        while let Some(line) = lines.next_line().await? {
            self.commands.lock().unwrap().push(line.clone());
            let (verb, argument) = line.split_once(' ').unwrap_or((&line, ""));
            let path = absolute(&current, argument);
            let reply = match verb {
                "USER" => "331 go on".into(),
                "PASS" => "230 welcome".into(),
                "FEAT" if self.has_facts => {
                    "211-features\r\n MLST type*;size*;\r\n EPSV\r\n SIZE\r\n211 end".into()
                }
                "FEAT" => "211-features\r\n EPSV\r\n SIZE\r\n211 end".into(),
                "OPTS" | "TYPE" | "NOOP" => "200 fine".into(),
                "PWD" => format!("257 \"{current}\" is where you are"),
                "SIZE" => match self.files.lock().unwrap().get(&path) {
                    Some(data) => format!("213 {}", data.len()),
                    None => "550 Could not get file size.".into(),
                },
                "CWD" => {
                    if self.folders.lock().unwrap().contains(&path) {
                        current = path;
                        "250 fine".into()
                    } else {
                        "550 no such folder".into()
                    }
                }
                "MKD" => {
                    let mut folders = self.folders.lock().unwrap();
                    let file_exists = self.files.lock().unwrap().contains_key(&path);
                    if folders.contains(&path) || file_exists {
                        "550 file exists".into()
                    } else {
                        folders.insert(path.clone());
                        if let Some((injected, bytes)) = self.inject_on_mkd.lock().unwrap().clone()
                            && injected.rsplit_once('/').map(|(p, _)| p) == Some(path.as_str())
                        {
                            self.files.lock().unwrap().insert(injected, bytes);
                        }
                        format!("257 \"{path}\" created")
                    }
                }
                "DELE" => match self.files.lock().unwrap().remove(&path) {
                    Some(_) => "250 deleted".into(),
                    None => "550 no such file".into(),
                },
                "RNFR" => {
                    if self.files.lock().unwrap().contains_key(&path) {
                        rename_from = Some(path);
                        "350 ready".into()
                    } else {
                        "550 no such file".into()
                    }
                }
                "RNTO" => match rename_from.take() {
                    Some(from) => {
                        let mut files = self.files.lock().unwrap();
                        if let Some(data) = files.remove(&from) {
                            files.insert(path, data);
                            "250 renamed".into()
                        } else {
                            "550 no such file".into()
                        }
                    }
                    None => "503 need RNFR".into(),
                },
                "MLST" if self.has_facts => {
                    if self.folders.lock().unwrap().contains(&path) {
                        let name = path.rsplit('/').next().unwrap_or("");
                        format!("250-Listing\r\n type=dir; {name}\r\n250 End")
                    } else if let Some(data) = self.files.lock().unwrap().get(&path) {
                        let name = path.rsplit('/').next().unwrap_or("");
                        format!("250-Listing\r\n type=file;size={}; {name}\r\n250 End", data.len())
                    } else {
                        "550 no such file".into()
                    }
                }
                "EPSV" => {
                    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
                    let port = listener.local_addr()?.port();
                    passive = Some(listener);
                    format!("229 go ahead (|||{port}|)")
                }
                "STOR" => {
                    let (mut data, _) = passive.take().unwrap().accept().await?;
                    write.write_all(b"150 ok\r\n").await?;
                    let mut buf = Vec::new();
                    data.read_to_end(&mut buf).await?;
                    self.files.lock().unwrap().insert(path, buf);
                    "226 done".into()
                }
                "RETR" => {
                    let body = self.files.lock().unwrap().get(&path).cloned();
                    match body {
                        Some(body) => {
                            let (mut data, _) = passive.take().unwrap().accept().await?;
                            write.write_all(b"150 ok\r\n").await?;
                            let send = match self.truncate_next_retr.lock().unwrap().take() {
                                Some(limit) => &body[..limit.min(body.len())],
                                None => &body[..],
                            };
                            data.write_all(send).await?;
                            data.shutdown().await?;
                            "226 done".into()
                        }
                        None => {
                            passive.take();
                            "550 no such file".into()
                        }
                    }
                }
                "MLSD" | "LIST" => {
                    let (mut data, _) = passive.take().unwrap().accept().await?;
                    write.write_all(b"150 ok\r\n").await?;
                    let listing = self.listing(&current, verb);
                    data.write_all(listing.as_bytes()).await?;
                    data.shutdown().await?;
                    "226 done".into()
                }
                _ => "502 what?".into(),
            };
            write.write_all(format!("{reply}\r\n").as_bytes()).await?;
        }
        Ok(())
    }

    fn listing(&self, folder: &str, verb: &str) -> String {
        fn child_of<'a>(folder: &str, path: &'a str) -> Option<&'a str> {
            let (parent, name) = path.rsplit_once('/')?;
            let parent = if parent.is_empty() { "/" } else { parent };
            (parent == folder && !name.is_empty()).then_some(name)
        }
        let mut out = String::new();
        for path in self.folders.lock().unwrap().iter() {
            if let Some(name) = child_of(folder, path) {
                if verb == "MLSD" {
                    out.push_str(&format!("type=dir; {name}\r\n"));
                } else {
                    out.push_str(&format!("drwxr-xr-x 2 alice alice 4096 Jan 01 2024 {name}\r\n"));
                }
            }
        }
        for (path, data) in self.files.lock().unwrap().iter() {
            if let Some(name) = child_of(folder, path) {
                if verb == "MLSD" {
                    out.push_str(&format!("type=file;size={}; {name}\r\n", data.len()));
                } else {
                    out.push_str(&format!(
                        "-rw-r--r-- 1 alice alice {} Jan 01 2024 {name}\r\n",
                        data.len()
                    ));
                }
            }
        }
        for (path, target) in self.dangling_links.lock().unwrap().iter() {
            if let Some(name) = child_of(folder, path) {
                if verb == "MLSD" {
                    out.push_str(&format!("type=OS.unix=slink:; {name}\r\n"));
                } else {
                    out.push_str(&format!(
                        "lrwxrwxrwx 1 alice alice 8 Jan 01 2024 {name} -> {target}\r\n"
                    ));
                }
            }
        }
        out
    }
}

#[tokio::test]
async fn bulk_pool_caps_concurrency_when_server_refuses_extra_logins() {
    let server = FileServer::start(2, true).await;
    let session = server.session();
    let local = tempfile::tempdir().unwrap();
    let tree = local.path().join("tree");
    for d in 0..4 {
        let dir = tree.join(d.to_string());
        std::fs::create_dir_all(&dir).unwrap();
        for f in 0..4 {
            std::fs::write(dir.join(format!("f{f}.bin")), noise(4096 + d * 100 + f)).unwrap();
        }
    }
    let (uploaded, problems) =
        upload_tree(&session, &tree, &HOME.into(), Existing::Fail, &Ledger::default())
            .await
            .unwrap();
    assert!(problems.is_empty(), "{problems:?}");

    let downloaded = local.path().join("downloaded");
    let (_, problems) =
        download_tree(&session, &uploaded, &downloaded, Existing::Fail, &Ledger::default())
            .await
            .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(contents(&downloaded), contents(&tree));
}

#[tokio::test]
async fn bulk_upload_checks_existence_without_listing_and_protects_existing_files() {
    let server = FileServer::start_with(8, false, true).await;
    // Simulate another writer placing a file in a freshly created folder right after `MKD`.
    let injected = "/home/alice/site/sub/0.txt";
    *server.state.inject_on_mkd.lock().unwrap() = Some((injected.into(), b"concurrent".to_vec()));
    let session = server.session();
    let local = tempfile::tempdir().unwrap();
    let tree = local.path().join("site");
    std::fs::create_dir_all(tree.join("sub")).unwrap();
    for i in 0..8 {
        std::fs::write(tree.join(format!("sub/{i}.txt")), format!("payload-{i}")).unwrap();
    }
    let (_, problems) =
        upload_tree(&session, &tree, &HOME.into(), Existing::Fail, &Ledger::default())
            .await
            .unwrap();
    // The concurrently created file in the fresh folder must be rejected and never overwritten.
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(problems[0].error.kind, ErrorKind::AlreadyExists);
    assert_eq!(server.state.files.lock().unwrap().get(injected).unwrap(), b"concurrent");
    // The 7 absent files probed via control-only SIZE+CWD and uploaded directly with STOR.
    assert_eq!(server.count("STOR"), 7);

    // Merging into the existing folder with KeepBoth must never overwrite what is already there.
    *server.state.inject_on_mkd.lock().unwrap() = None;
    let kept = "/home/alice/site/sub/1.txt";
    server.state.files.lock().unwrap().insert(kept.into(), b"original".to_vec());
    let (_, problems) =
        upload_tree(&session, &tree, &HOME.into(), Existing::KeepBoth, &Ledger::default())
            .await
            .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(server.state.files.lock().unwrap().get(kept).unwrap(), b"original");
}

#[tokio::test]
async fn bulk_upload_defers_large_files_on_single_connection_server() {
    let server = FileServer::start(1, true).await;
    let session = server.session();
    let local = tempfile::tempdir().unwrap();
    let tree = local.path().join("large_tree");
    std::fs::create_dir_all(&tree).unwrap();
    let payload = noise(300 * 1024);
    std::fs::write(tree.join("big.bin"), &payload).unwrap();

    let (uploaded, problems) =
        upload_tree(&session, &tree, &HOME.into(), Existing::Fail, &Ledger::default())
            .await
            .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(
        server.state.files.lock().unwrap().get(&format!("{uploaded}/big.bin")).unwrap(),
        &payload
    );
}

#[tokio::test]
async fn bulk_download_rejects_short_retr_and_refreshes_from_server() {
    let server = FileServer::start(4, true).await;
    let payload = noise(8192);
    server.state.folders.lock().unwrap().insert("/home/alice/bundle".into());
    server
        .state
        .files
        .lock()
        .unwrap()
        .insert("/home/alice/bundle/data.bin".into(), payload.clone());
    *server.state.truncate_next_retr.lock().unwrap() = Some(4096);

    let session = server.session();
    let local = tempfile::tempdir().unwrap();
    let downloaded = local.path().join("bundle");
    let (_, problems) = download_tree(
        &session,
        &"/home/alice/bundle".into(),
        &downloaded,
        Existing::Fail,
        &Ledger::default(),
    )
    .await
    .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(std::fs::read(downloaded.join("data.bin")).unwrap(), payload);
    assert!(server.count("RETR") >= 2, "short RETR must not be saved as complete");
}

#[tokio::test]
async fn bulk_upload_protects_dangling_symlink_in_existing_vsftpd_folder() {
    let server = FileServer::start_with(4, false, true).await;
    server.state.folders.lock().unwrap().insert("/home/alice/existing".into());
    server
        .state
        .dangling_links
        .lock()
        .unwrap()
        .insert("/home/alice/existing/link.txt".into(), "nowhere.txt".into());

    let session = server.session();
    let local = tempfile::tempdir().unwrap();
    let payload = b"should-not-write";
    let local_file = local.path().join("link.txt");
    std::fs::write(&local_file, payload).unwrap();

    // Uploading into an existing folder with KeepBoth must see the dangling link via `LIST` and
    // place the file under a free sibling name instead of writing through the link.
    let (_, problems) = upload_tree(
        &session,
        &local_file,
        &"/home/alice/existing".into(),
        Existing::KeepBoth,
        &Ledger::default(),
    )
    .await
    .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert!(
        !server.state.files.lock().unwrap().contains_key("/home/alice/existing/link.txt"),
        "must not write through a dangling symlink"
    );
    assert_eq!(
        server.state.files.lock().unwrap().get("/home/alice/existing/link 2.txt").unwrap(),
        payload
    );

    // `FtpBulk::write_small(..., Onto::Nothing)` (used by Exchange/sync) in an existing vsftpd
    // folder must also detect the dangling symlink via `LIST` and fail with AlreadyExists.
    let sites = [
        Site::Here(local.path().to_owned()),
        Site::There(session.clone(), "/home/alice/existing".into()),
    ];
    let exchange = Exchange::open([&sites[0], &sites[1]]).await.unwrap();
    let meta = std::fs::metadata(&local_file).unwrap();
    let known = starport_core::Metadata {
        size: Some(meta.len()),
        modified: meta.modified().ok(),
        ..starport_core::Metadata::new(EntryKind::File)
    };
    let from = Site::Here(local_file);
    let to = Site::There(session, "/home/alice/existing/link.txt".into());
    let err = exchange.send(1, &from, &to, &known, None, |_| {}).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::AlreadyExists);
    assert!(!server.state.files.lock().unwrap().contains_key("/home/alice/existing/link.txt"));
}

#[tokio::test]
async fn bulk_pool_stays_active_in_exchange_when_server_allows_spare_connections() {
    let server = FileServer::start(4, true).await;
    server.state.folders.lock().unwrap().insert("/home/alice/sync".into());
    let local = tempfile::tempdir().unwrap();
    let payload = b"synced-via-bulk";
    let local_file = local.path().join("a.txt");
    std::fs::write(&local_file, payload).unwrap();
    let meta = std::fs::metadata(&local_file).unwrap();
    let known = starport_core::Metadata {
        size: Some(meta.len()),
        modified: meta.modified().ok(),
        ..starport_core::Metadata::new(EntryKind::File)
    };

    let session = server.session();
    let sites = [
        Site::Here(local.path().to_owned()),
        Site::There(session.clone(), "/home/alice/sync".into()),
    ];
    let exchange = Exchange::open([&sites[0], &sites[1]]).await.unwrap();
    let from = Site::Here(local_file);
    let to = Site::There(session, "/home/alice/sync/a.txt".into());
    exchange.send(1, &from, &to, &known, None, |_| {}).await.unwrap();
    assert_eq!(server.state.files.lock().unwrap().get("/home/alice/sync/a.txt").unwrap(), payload);
    // Bulk upload writes directly via STOR instead of temp+rename (RNFR).
    assert_eq!(server.count("RNFR"), 0);
    assert_eq!(server.count("STOR"), 1);

    // On a single-connection server, `is_crowded()` reports true so Exchange drops the bulk pool
    // and still completes cleanly via regular streaming leases.
    let single = FileServer::start(1, true).await;
    single.state.folders.lock().unwrap().insert("/home/alice/sync".into());
    let single_session = single.session();
    let single_sites = [
        Site::Here(local.path().to_owned()),
        Site::There(single_session.clone(), "/home/alice/sync".into()),
    ];
    let single_exchange = Exchange::open([&single_sites[0], &single_sites[1]]).await.unwrap();
    let single_to = Site::There(single_session, "/home/alice/sync/a.txt".into());
    single_exchange.send(1, &from, &single_to, &known, None, |_| {}).await.unwrap();
    assert_eq!(single.state.files.lock().unwrap().get("/home/alice/sync/a.txt").unwrap(), payload);
}
