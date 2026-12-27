//! Through other SSH servers on this machine. Whether something goes through them shows where the destination
//! goes by a name that only they know.
#![cfg(unix)]

#[path = "common/bastion.rs"]
mod bastion;
mod common;

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use bastion::{Bastion, Running};
use common::*;
use starport_core::{
    ErrorKind, Expect, Route, SecretRequest, Session, TrustDecision, download,
    ftp::{FtpConnector, FtpTarget, Security},
    s3::{S3Connector, S3Target},
    sftp::{SftpConnector, SshTarget},
    smb::{SmbConnector, SmbTarget},
    upload,
    webdav::{WebdavConnector, WebdavTarget},
};
use tokio::net::TcpListener;

/// A host in the SSH configuration.
struct Host<'a> {
    name: &'a str,
    server: &'a Sshd,
    /// Where to find it, if not directly.
    port: u16,
    options: &'a str,
}

impl<'a> Host<'a> {
    fn new(name: &'a str, server: &'a Sshd, options: &'a str) -> Self {
        Self { name, server, port: server.port, options }
    }
}

/// Of which the last is where to go.
fn target(folder: &Path, hosts: &[Host]) -> SshTarget {
    let (mut config, mut known) = (String::new(), String::new());
    for Host { name, server, port, options } in hosts {
        let root = server.root();
        let root = root.display();
        config += &format!(
            "Host {name}\n{options}\nHostName 127.0.0.1\nPort {port}\nIdentityFile {root}/key\n"
        );
        let key = fs::read_to_string(server.root().join("host.pub")).unwrap();
        known += &format!("[127.0.0.1]:{port} {key}");
    }
    let known_hosts = folder.join("known_hosts");
    fs::write(&known_hosts, known).unwrap();
    config += &format!(
        "Host *\nIdentityAgent none\nUserKnownHostsFile {}\nGlobalKnownHostsFile none\n",
        known_hosts.display()
    );
    let file = folder.join("ssh_config");
    fs::write(&file, config).unwrap();
    let host = hosts.last().unwrap().name.into();
    SshTarget { host, config_file: Some(file), ..Default::default() }
}

fn session(target: SshTarget, script: &Arc<Script>) -> Session {
    Session::new(SftpConnector::new(target, script.clone()), 2)
}

fn jumps(target: SshTarget, jumps: &str) -> SshTarget {
    SshTarget { jumps: SshTarget::parse_jumps(jumps).unwrap(), ..target }
}

async fn round_trip(session: &Session, server: &Sshd) {
    let data = noise(3_000_000);
    let local = tempfile::tempdir().unwrap();
    let (source, copy) = (local.path().join("source"), local.path().join("copy"));
    fs::write(&source, &data).unwrap();
    let file = remote(&server.files().join("file"));
    upload(session, &source, &file, Expect::Absent, |_| {}).await.unwrap();
    download(session, &file, &copy, |_| {}).await.unwrap();
    assert!(fs::read(copy).unwrap() == data);
}

/// Its name means nothing on this machine, so no way there leads around the bastion.
fn hidden(folder: &Path, server: &Sshd, bastion: &Running) -> SshTarget {
    let root = server.root();
    let key = fs::read_to_string(root.join("host.pub")).unwrap();
    let known_hosts = folder.join("known_hosts");
    fs::write(&known_hosts, format!("files.internal {key}")).unwrap();
    let config = format!(
        "Host files.internal\nIdentityFile {}/key\nProxyJump guest@bastion\n\
         Host bastion\nHostName 127.0.0.1\nPort {}\nIdentityFile none\n\
         Host *\nIdentityAgent none\nUserKnownHostsFile {}\nGlobalKnownHostsFile none\n",
        root.display(),
        bastion.port,
        known_hosts.display()
    );
    let file = folder.join("ssh_config");
    fs::write(&file, config).unwrap();
    SshTarget { host: "files.internal".into(), config_file: Some(file), ..Default::default() }
}

#[tokio::test]
async fn the_configuration_leads_through_a_jump_host() {
    let folder = tempfile::tempdir().unwrap();
    // It has no files to offer.
    let bastion = Sshd::start("ForceCommand /bin/false").await;
    let server = Sshd::start("").await;
    let script = Script::silent();
    let hosts =
        [Host::new("bastion", &bastion, ""), Host::new("web", &server, "ProxyJump bastion")];
    let session = session(target(folder.path(), &hosts), &script);
    round_trip(&session, &server).await;
    assert!(script.asked().is_empty());
    assert!(bastion.guests() > 0, "that is how it got there");

    session.disconnect().await;
    drop(session);
    let end = Instant::now() + Duration::from_secs(5);
    while bastion.guests() + server.guests() > 0 {
        assert!(Instant::now() < end, "still connected");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn several_jump_hosts_in_a_row() {
    let folder = tempfile::tempdir().unwrap();
    let (one, two, server) =
        tokio::join!(Sshd::start("ForceCommand /bin/false"), Sshd::start(""), Sshd::start(""));
    let options = ["ProxyJump two", "ProxyJump one,two"];
    for options in options {
        // In the first case, that of the second one leads on to the first.
        let own = if options.contains("one") { "" } else { "ProxyJump one" };
        let hosts = [
            Host::new("one", &one, ""),
            Host::new("two", &two, own),
            Host::new("web", &server, options),
        ];
        let session = session(target(folder.path(), &hosts), &Script::silent());
        session.list(&remote(&server.files())).await.unwrap();
        assert!(one.guests() > 0 && two.guests() > 0, "{options}");
        session.disconnect().await;
    }

    // Those that the user names come first.
    let hosts = [
        Host::new("one", &one, ""),
        Host::new("two", &two, "ProxyJump nowhere.invalid"),
        Host::new("web", &server, "ProxyJump nowhere.invalid"),
    ];
    let target = jumps(target(folder.path(), &hosts), "one,two");
    round_trip(&session(target, &Script::silent()), &server).await;
}

#[tokio::test]
async fn each_host_has_its_own_questions_and_answers() {
    let folder = tempfile::tempdir().unwrap();
    let server = Sshd::start("").await;
    let bastion = Bastion::start("sesame", &[("files.internal", server.port)]).await;
    let guard = Script::new(&["wrong", "sesame"], Some(TrustDecision::Always));
    let script = Script::silent();
    script.jumps.lock().unwrap().insert("bastion".into(), guard.clone());
    let session = session(hidden(folder.path(), &server, &bastion), &script);
    round_trip(&session, &server).await;
    assert_eq!(guard.asked(), ["host", "password", "password"]);
    assert!(script.asked().is_empty(), "it had a key");
    let requests = guard.requests.lock().unwrap().clone();
    let SecretRequest::Password { user, host, port, .. } = &requests[0] else { panic!() };
    assert_eq!((user.as_str(), host.as_str(), *port), ("guest", "127.0.0.1", bastion.port));

    // The name was looked up over there, and nowhere else.
    let opened = bastion.bastion.opened.lock().unwrap().clone();
    assert!(!opened.is_empty() && opened.iter().all(|name| name == "files.internal:22"));

    // Whoever comes next does not have to log in again.
    let other = Script::silent();
    let target = hidden(folder.path(), &server, &bastion);
    let host = format!("[127.0.0.1]:{} ", bastion.port);
    let known = fs::read_to_string(folder.path().join("known_hosts")).unwrap();
    assert!(!known.contains(&host), "it was just written anew");
    let second = Session::new(SftpConnector::new(target, other.clone()), 2);
    second.home().await.unwrap();
    assert!(other.asked().is_empty());
    // And is not disturbed by the first one leaving.
    session.disconnect().await;
    drop(session);
    second.list(&remote(&server.files())).await.unwrap();
}

#[tokio::test]
async fn says_which_host_refused() {
    let folder = tempfile::tempdir().unwrap();
    let server = Sshd::start("").await;
    let bastion = Bastion::start("sesame", &[]).await;
    let target = || hidden(folder.path(), &server, &bastion);

    // Its identity comes first.
    let script = Script::new(&["sesame"], None);
    let error = session(target(), &script).connect().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Untrusted);
    assert!(error.message.contains("jump host bastion"), "{error}");
    assert_eq!(script.asked(), ["host"], "no password for somebody unknown");

    let script = Script::new(&["a", "b", "c"], Some(TrustDecision::Once));
    let error = session(target(), &script).connect().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::AuthenticationFailed);
    assert!(error.message.contains("jump host bastion"), "{error}");
    assert!(bastion.bastion.opened.lock().unwrap().is_empty());

    // It does not know any such host.
    let script = Script::new(&["sesame"], Some(TrustDecision::Once));
    let error = session(target(), &script).connect().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unreachable);
    assert!(error.message.contains("bastion cannot connect to files.internal:22"), "{error}");
}

#[tokio::test]
async fn a_changed_host_key_ends_it_wherever_it_is() {
    let folder = tempfile::tempdir().unwrap();
    let bastion = Sshd::start("").await;
    let server = Sshd::start("").await;
    for (name, port) in [("bastion", bastion.port), ("web", server.port)] {
        let hosts =
            [Host::new("bastion", &bastion, ""), Host::new("web", &server, "ProxyJump bastion")];
        let target = target(folder.path(), &hosts);
        let known_hosts = folder.path().join("known_hosts");
        let known = fs::read_to_string(&known_hosts).unwrap();
        let other = fs::read_to_string(server.root().join("key.pub")).unwrap();
        let host = format!("[127.0.0.1]:{port} ");
        let changed: String = known
            .lines()
            .map(|line| {
                if line.starts_with(&host) { format!("{host}{other}") } else { format!("{line}\n") }
            })
            .collect();
        fs::write(&known_hosts, changed).unwrap();
        let script = Script::new(&[], Some(TrustDecision::Always));
        let error = session(target, &script).connect().await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Untrusted, "{error}");
        assert_eq!(error.message.contains("jump host bastion"), name == "bastion", "{error}");
        assert!(script.asked().is_empty());
    }
}

#[tokio::test]
async fn never_goes_there_directly_instead() {
    let folder = tempfile::tempdir().unwrap();
    let server = Sshd::start("").await;
    let watched = Proxy::start(server.port, Link::default()).await;
    let mut there = Host::new("web", &server, "ProxyJump bastion");
    there.port = watched.port;

    let strict = Sshd::start("AllowTcpForwarding no").await;
    let hosts = [Host::new("bastion", &strict, ""), there];
    let target = target(folder.path(), &hosts);
    let error = session(target.clone(), &Script::silent()).connect().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unsupported);
    assert!(error.message.contains("SSH server bastion does not allow"), "{error}");

    drop(strict);
    let error = session(target, &Script::silent()).connect().await.unwrap_err();
    assert!(error.is_transient(), "{error}");
    assert!(error.message.contains("jump host bastion"), "{error}");
    assert_eq!(watched.connections(), 0);
}

#[tokio::test]
async fn neither_do_other_protocols() {
    let folder = tempfile::tempdir().unwrap();
    let strict = Sshd::start("AllowTcpForwarding no").await;
    let jumps = vec![target(folder.path(), &[Host::new("bastion", &strict, "")])];
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = Some(listener.local_addr().unwrap().port());
    let host = || "127.0.0.1".to_owned();
    let user = || Some("alice".to_owned());
    let route = || Route::through(jumps.clone());
    let script = || Script::new(&["wonderland"], None);

    let ftp = FtpTarget { host: host(), port, user: user(), security: Security::None };
    let smb = SmbTarget { host: host(), port, user: user(), encrypted: true };
    let webdav =
        WebdavTarget { host: host(), port, user: user(), folder: "/".into(), encrypted: false };
    let s3 = S3Target { host: host(), port, access_key: user(), region: None, encrypted: false };
    for session in [
        Session::new(FtpConnector::through(route(), ftp, script()).unwrap(), 1),
        Session::new(SmbConnector::through(route(), smb, script()), 1),
        Session::new(WebdavConnector::through(route(), webdav, script()).unwrap(), 1),
        Session::new(S3Connector::through(route(), s3, script()).unwrap(), 1),
    ] {
        let error = session.connect().await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Unsupported, "{error}");
        assert!(error.message.contains("SSH server bastion does not allow"), "{error}");
    }
    let accepted = tokio::time::timeout(Duration::from_millis(50), listener.accept()).await;
    assert!(accepted.is_err(), "somebody came around the jump host");
}

#[tokio::test]
async fn notices_circles() {
    let folder = tempfile::tempdir().unwrap();
    let server = Sshd::start("").await;
    let other = Sshd::start("").await;
    let hosts =
        [Host::new("one", &other, "ProxyJump two"), Host::new("two", &server, "ProxyJump one")];
    let error =
        session(target(folder.path(), &hosts), &Script::silent()).connect().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidInput);
    assert!(error.message.contains("circle"), "{error}");
}

#[tokio::test]
async fn recovers_when_the_jump_host_is_lost() {
    let folder = tempfile::tempdir().unwrap();
    let server = Sshd::start("").await;
    let bastion = Sshd::start("").await;
    let link = Proxy::start(bastion.port, Link::default()).await;
    let mut on_the_way = Host::new("bastion", &bastion, "");
    on_the_way.port = link.port;
    let hosts = [on_the_way, Host::new("web", &server, "ProxyJump bastion")];
    let session = session(target(folder.path(), &hosts), &Script::silent());
    let files = remote(&server.files());
    session.list(&files).await.unwrap();

    link.cut();
    session.list(&files).await.unwrap();

    // As after the computer was asleep.
    link.freeze();
    session.network_changed();
    let start = Instant::now();
    session.list(&files).await.unwrap();
    assert!(start.elapsed() < Duration::from_secs(7), "{:?}", start.elapsed());
    round_trip(&session, &server).await;
}

#[tokio::test]
async fn transfers_run_side_by_side() {
    let folder = tempfile::tempdir().unwrap();
    let server = Sshd::start("").await;
    let bastion = Sshd::start("").await;
    let hosts =
        [Host::new("bastion", &bastion, ""), Host::new("web", &server, "ProxyJump bastion")];
    let session = Arc::new(session(target(folder.path(), &hosts), &Script::silent()));
    session.list(&remote(&server.files())).await.unwrap();
    let local = tempfile::tempdir().unwrap();
    let mut transfers = tokio::task::JoinSet::new();
    for number in 0..6 {
        let data = noise(5_000_000 + number);
        let source: PathBuf = local.path().join(format!("{number}"));
        fs::write(&source, &data).unwrap();
        let file = remote(&server.files().join(format!("{number}")));
        let session = session.clone();
        transfers.spawn(async move {
            upload(&session, &source, &file, Expect::Absent, |_| {}).await.unwrap();
            let copy = source.with_extension("copy");
            download(&session, &file, &copy, |_| {}).await.unwrap();
            assert!(fs::read(copy).unwrap() == data);
        });
    }
    while let Some(done) = transfers.join_next().await {
        done.unwrap();
    }
    // Browsing does not share its connection with transfers, all the way.
    assert!(bastion.guests() >= 2, "{}", bastion.guests());
}

#[tokio::test]
async fn can_be_cancelled_on_the_way() {
    let folder = tempfile::tempdir().unwrap();
    let server = Sshd::start("").await;
    let bastion = Bastion::start_as("sesame", &[], true).await;
    let script = Script::new(&["sesame"], Some(TrustDecision::Once));
    let target = hidden(folder.path(), &server, &bastion);
    let first = session(target.clone(), &script);
    let attempt = tokio::spawn(async move { first.connect().await.is_ok() });
    while !script.asked().contains(&"password".to_owned()) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    attempt.abort();
    assert!(attempt.await.unwrap_err().is_cancelled());

    // Whoever tries again is not held up by that.
    let again = Script::new(&[], Some(TrustDecision::Once));
    let error = session(target, &again).connect().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Cancelled, "{error}");
    assert_eq!(again.asked(), ["host", "password"]);
}

#[tokio::test]
async fn commands_run_only_with_consent() {
    let folder = tempfile::tempdir().unwrap();
    let server = Sshd::start("").await;
    let marker = folder.path().join("ran");
    // What stands in for `nc` here.
    let relay = "python3 -c 'import socket,sys,os,threading\n\
                 s=socket.create_connection((sys.argv[1],int(sys.argv[2])))\n\
                 def up():\n  \
                 while True:\n    \
                 d=os.read(0,65536)\n    \
                 if not d: break\n    \
                 s.sendall(d)\n  \
                 s.shutdown(1)\n\
                 threading.Thread(target=up,daemon=True).start()\n\
                 while True:\n  \
                 d=s.recv(65536)\n  \
                 if not d: break\n  \
                 os.write(1,d)\n' \"$@\"";
    let program = folder.path().join("relay.sh");
    fs::write(&program, format!("#!/bin/sh\ntouch {}\n{relay}\n", marker.display())).unwrap();
    run(std::process::Command::new("chmod").arg("+x").arg(&program));
    let options = format!("ProxyCommand {} %h %p", program.display());
    let target = target(folder.path(), &[Host::new("web", &server, &options)]);

    let script = Script::silent();
    let error = session(target.clone(), &script).connect().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Untrusted, "{error}");
    assert_eq!(script.asked(), ["command"]);
    assert!(!marker.exists());

    let script = Script::new(&[], Some(TrustDecision::Once));
    let session = session(target, &script);
    round_trip(&session, &server).await;
    assert_eq!(script.asked(), ["command"], "once is enough");
    assert!(marker.exists());
    session.disconnect().await;
    let running = || {
        let name = program.display().to_string();
        std::process::Command::new("pgrep").args(["-f", &name]).status().unwrap().success()
    };
    let end = Instant::now() + Duration::from_secs(5);
    while running() {
        assert!(Instant::now() < end, "left something running");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn a_failing_command_says_why() {
    let folder = tempfile::tempdir().unwrap();
    let server = Sshd::start("").await;
    let options = "ProxyCommand sh -c 'echo no way >&2; exit 1'";
    let target = target(folder.path(), &[Host::new("web", &server, options)]);
    let script = Script::new(&[], Some(TrustDecision::Once));
    let error = session(target, &script).connect().await.unwrap_err();
    assert!(error.message.contains("no way"), "{error}");
}
