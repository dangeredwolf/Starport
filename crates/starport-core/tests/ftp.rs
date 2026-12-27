//! What only some FTP servers do. A made-up one does it here; see servers.rs for real ones.

mod common;

use std::{
    collections::BTreeSet,
    net::Ipv4Addr,
    sync::{Arc, Mutex},
};

use common::*;
use starport_core::{
    EntryKind, ErrorKind, Existing, Ledger, Session, download_tree,
    ftp::{FtpConnector, FtpTarget, Security},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};

const HOME: &str = "/home/alice";
/// Listing these goes on until the client hangs up.
const ENDLESS_LINES: &str = "/endless-lines";
const ENDLESS_LINE: &str = "/endless-line";
/// Takes options for names here, and does not say that there is no such file.
const LITERAL: &str = "/literal";

/// Has nothing but folders, and does not delete the one that a session is in.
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
                _ => "502 what?".into(),
            };
            write.write_all(format!("{reply}\r\n").as_bytes()).await?;
        }
        Ok(())
    }

    fn listing(&self, folder: &str, verb: &str) -> String {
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
