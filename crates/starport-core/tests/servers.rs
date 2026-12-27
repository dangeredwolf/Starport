//! Against real FTP, S3, SMB, WebDAV and NFS servers, and an SSH server that only takes passwords.
//! They run in containers: use tests/servers/run.sh

#[path = "common/bastion.rs"]
mod bastion;
mod common;

use std::{
    fs,
    path::Path,
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering::Relaxed},
    },
    time::Duration,
};

use common::*;
use starport_core::{
    Connector, CopyLedger, Entry, EntryKind, Error, ErrorKind, Existing, Expect, Ledger, Metadata,
    Origin, Progress, Purpose, RemotePath, Route, Secret, SecretRequest, Session, Tally,
    TrustDecision, copy_entry, download, download_tree,
    ftp::{FtpConnector, FtpTarget, Security},
    move_entry,
    nfs::{NfsConnector, NfsTarget},
    remove_tree,
    s3::{S3Connector, S3Target},
    sftp::{SftpConnector, SshTarget},
    smb::{SmbConnector, SmbTarget},
    upload, upload_tree, vault,
    webdav::{WebdavConnector, WebdavTarget},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const VSFTPD: u16 = 2121;
const PROFTPD: u16 = 2122;
const PUREFTPD: u16 = 2123;
const PLAIN: u16 = 2124;
const OPENSSH: u16 = 2125;

fn ftp(port: u16, security: Security, script: &Arc<Script>) -> Session {
    let target = FtpTarget {
        host: "127.0.0.1".into(),
        port: Some(port),
        user: Some("alice".into()),
        security,
    };
    Session::new(FtpConnector::new(target, script.clone()).unwrap(), 2)
}

fn willing() -> Arc<Script> {
    Script::new(&["wonderland"], Some(TrustDecision::Once))
}

async fn workspace(session: &Session, name: &str) -> RemotePath {
    connect(session).await;
    let mut home = session.home().await.unwrap();
    // S3 has no home, but we made a bucket. With NFS, the shares are in there.
    for place in ["/files", SHARE] {
        if session.stat(&place.into()).await.is_ok() {
            home = place.into();
        }
    }
    // Some tests do the same thing on the same server.
    static COUNT: AtomicU32 = AtomicU32::new(0);
    let count = COUNT.fetch_add(1, Relaxed);
    let dir = home.join(format!("{name}-{:08x}-{count}", std::process::id()));
    session.make_dir(&dir).await.unwrap();
    dir
}

async fn connect(session: &Session) {
    // The containers may have only just started.
    for _ in 0..50 {
        match session.connect().await {
            Err(error) if error.is_transient() => {
                tokio::time::sleep(Duration::from_millis(200)).await
            }
            result => {
                result.unwrap();
                return;
            }
        }
    }
    panic!("the server did not start");
}

async fn exercise(session: Session, script: Arc<Script>, questions: &[&str]) {
    let dir = workspace(&session, "exercise").await;
    let local = tempfile::tempdir().unwrap();
    let source = local.path().join("source");
    let data = noise(3_000_001);
    fs::write(&source, &data).unwrap();

    let error = session.make_dir(&dir).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::AlreadyExists, "{error}");

    let file = dir.join("with space.bin");
    let stored = upload(&session, &source, &file, Expect::Absent, |_| {}).await.unwrap();
    assert_eq!(stored.size, Some(data.len() as u64));
    let entries = session.list(&dir).await.unwrap();
    let seen: Vec<_> = entries.iter().map(|e| (e.name.as_slice(), e.metadata.kind)).collect();
    assert_eq!(seen, [(&b"with space.bin"[..], EntryKind::File)], "temporary files left behind?");

    let copy = local.path().join("copy");
    let fetched = download(&session, &file, &copy, |_| {}).await.unwrap();
    assert!(fs::read(&copy).unwrap() == data, "corrupt download");
    assert_eq!(fetched.fingerprint(), stored.fingerprint());

    // Replace it, keeping its permissions.
    let restricted = session.set_mode(&file, 0o640).await.is_ok();
    fs::write(&source, "smaller").unwrap();
    let current = session.stat(&file).await.unwrap();
    let expect = Expect::Unchanged(current.fingerprint());
    let replaced = upload(&session, &source, &file, expect, |_| {}).await.unwrap();
    assert_eq!(replaced.size, Some(7));
    if restricted {
        assert_eq!(replaced.mode, Some(0o640));
    }
    fs::write(&source, "another").unwrap();
    let error = upload(&session, &source, &file, expect, |_| {}).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::RemoteChanged, "{error}");
    download(&session, &file, &copy, |_| {}).await.unwrap();
    assert_eq!(fs::read(&copy).unwrap(), b"smaller");

    let odd = dir.join(b"caf\xe9 \xc3\xbc.txt");
    fs::write(&source, "").unwrap();
    match upload(&session, &source, &odd, Expect::Absent, |_| {}).await {
        Ok(_) => {
            let entries = session.list(&dir).await.unwrap();
            assert!(entries.iter().any(|e| e.name == b"caf\xe9 \xc3\xbc.txt"), "{entries:?}");
            session.remove_file(&odd).await.unwrap();
        }
        // Some servers refuse names that are not UTF-8, and so does S3 as such.
        Err(error) => assert!(
            error.kind == ErrorKind::InvalidInput
                || error.message.contains("needs names to be UTF-8"),
            "{error}"
        ),
    }

    match session.list(&dir.join("missing")).await {
        // In object storage, there is no difference.
        Ok(entries) => assert!(entries.is_empty() && dir.as_bytes().starts_with(b"/files/")),
        Err(error) => assert_eq!(error.kind, ErrorKind::NotFound, "{error}"),
    }
    session.rename(&file, &dir.join("renamed"), false).await.unwrap();
    session.remove_file(&dir.join("renamed")).await.unwrap();
    exercise_vault(&session, &dir.join("vault")).await;
    session.remove_dir(&dir).await.unwrap();
    assert_eq!(session.stat(&dir).await.unwrap_err().kind, ErrorKind::NotFound);
    assert_eq!(script.asked(), questions);
}

/// See vaults.rs for more on these. Here it is about whether they need anything that not all servers have.
async fn exercise_vault(session: &Session, folder: &RemotePath) {
    session.create_vault(folder, Secret::new("wonderland".into())).await.unwrap();
    let top = vault::contents_of(folder);
    let local = tempfile::tempdir().unwrap();
    let (source, copy) = (local.path().join("source"), local.path().join("copy"));
    let data = noise(12_000_000);
    fs::write(&source, &data).unwrap();
    let get = async |path: &RemotePath| {
        download(session, path, &copy, |_| {}).await.unwrap();
        fs::read(&copy).unwrap()
    };

    let long = "n".repeat(200);
    for path in [top.join("file"), top.join(&long)] {
        let stored = upload(session, &source, &path, Expect::Absent, |_| {}).await.unwrap();
        assert_eq!(stored.size, Some(data.len() as u64));
        assert!(get(&path).await == data, "corrupt download");
        // Saved again after it was edited.
        fs::write(&source, "smaller").unwrap();
        let expect = Expect::Unchanged(stored.fingerprint());
        upload(session, &source, &path, expect, |_| {}).await.unwrap();
        assert_eq!(get(&path).await, b"smaller");
        fs::write(&source, &data).unwrap();
        let error = upload(session, &source, &path, expect, |_| {}).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::RemoteChanged, "{error}");
    }

    let site = local.path().join("site");
    fs::create_dir_all(site.join("deep/er")).unwrap();
    for n in 0..5 {
        fs::write(site.join(format!("deep/er/{n}")), noise(n * 40_000)).unwrap();
    }
    let ledger = Ledger::default();
    let (site_there, problems) =
        upload_tree(session, &site, &top, Existing::Fail, &ledger).await.unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    let moved = top.join("m".repeat(200));
    session.rename(&site_there, &moved, false).await.unwrap();
    session.rename(&top.join(&long), &moved.join("short"), false).await.unwrap();
    let entries = session.list(&top).await.unwrap();
    let mut seen: Vec<_> = entries.iter().map(|e| (e.name.len(), e.metadata.kind)).collect();
    seen.sort_by_key(|(length, _)| *length);
    assert_eq!(seen, [(4, EntryKind::File), (200, EntryKind::Directory)]);
    assert_eq!(get(&moved.join("short")).await, b"smaller");
    session.remove_file(&moved.join("short")).await.unwrap();
    let site_copy = local.path().join("site copy");
    let ledger = Ledger::default();
    download_tree(session, &moved, &site_copy, Existing::Fail, &ledger).await.unwrap();
    assert!(contents(&site_copy) == contents(&site));

    // Some protocols have shortcuts for whole files and folders, none of which may lead past the encryption.
    let marker = b"nobody else may read this ";
    let site = local.path().join("secrets");
    fs::create_dir_all(site.join("empty/within")).unwrap();
    for (name, size) in [("tiny", 1), ("small", 10_000), ("large", 60_000), ("larger", 400_000)] {
        fs::write(site.join(name), marker.repeat(size)).unwrap();
    }
    for source in [site.join("larger"), site.join("tiny"), site.clone()] {
        let ledger = Ledger::default();
        let (there, problems) =
            upload_tree(session, &source, &top, Existing::Fail, &ledger).await.unwrap();
        assert!(problems.is_empty(), "{problems:?}");
        let back = local.path().join("back");
        let ledger = Ledger::default();
        download_tree(session, &there, &back, Existing::Fail, &ledger).await.unwrap();
        if source.is_dir() {
            assert!(contents(&back) == contents(&source));
            assert_eq!(session.list(&there.join("empty")).await.unwrap().len(), 1);
            fs::remove_dir_all(&back).unwrap();
        } else {
            assert!(fs::read(&back).unwrap() == fs::read(&source).unwrap());
            fs::remove_file(&back).unwrap();
        }
    }
    let raw = local.path().join("raw");
    let ledger = Ledger::default();
    download_tree(session, folder, &raw, Existing::Fail, &ledger).await.unwrap();
    let stored = contents(&raw);
    assert!(stored.iter().filter(|(_, data)| data.is_some()).count() > 6);
    for (name, data) in stored {
        let is_plain = |data: Vec<u8>| data.windows(marker.len()).any(|part| part == marker);
        assert!(!data.is_some_and(is_plain), "{name} is not encrypted");
        assert!(name != "decrypted.cryptomator" && !name.contains("larger"), "{name}");
    }

    // In S3, a folder goes away with what was in it.
    let problems = remove_tree(session, &moved, &Tally::default()).await.unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(session.stat(&moved).await.unwrap_err().kind, ErrorKind::NotFound);
    let problems = remove_tree(session, folder, &Tally::default()).await.unwrap();
    assert!(problems.is_empty(), "{problems:?}");
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn vsftpd_with_tls() {
    let script = willing();
    exercise(ftp(VSFTPD, Security::Explicit, &script), script, &["password", "certificate"]).await;
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn proftpd_with_tls() {
    let script = willing();
    exercise(ftp(PROFTPD, Security::Explicit, &script), script, &["password", "certificate"]).await;
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn pureftpd_with_tls() {
    let script = willing();
    exercise(ftp(PUREFTPD, Security::Explicit, &script), script, &["password", "certificate"])
        .await;
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn vsftpd_without_tls() {
    let script = willing();
    exercise(ftp(PLAIN, Security::None, &script), script, &["password"]).await;
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn openssh_with_password() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config");
    let known_hosts = dir.path().join("known_hosts");
    fs::write(
        &config,
        format!(
            "Host *\nIdentityAgent none\nIdentityFile none\nUserKnownHostsFile {}\n\
             GlobalKnownHostsFile none\n",
            known_hosts.display()
        ),
    )
    .unwrap();
    let target = SshTarget {
        host: "127.0.0.1".into(),
        user: Some("alice".into()),
        port: Some(OPENSSH),
        key: None,
        config_file: Some(config),
        own: None,
        jumps: vec![],
    };
    let script = Script::new(&["mistyped", "wonderland"], Some(TrustDecision::Always));
    let session = Session::new(SftpConnector::new(target, script.clone()), 2);
    exercise(session, script, &["host", "password", "password"]).await;
    assert!(known_hosts.exists());
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn sudo_is_separate_and_never_reconnects() {
    let dir = tempfile::tempdir().unwrap();
    let script = willing();
    let target = SshTarget {
        host: "127.0.0.1".into(),
        user: Some("alice".into()),
        port: Some(OPENSSH),
        own: Some(starport_core::sftp::OwnFiles {
            known_hosts: dir.path().join("known_hosts"),
            keys: Default::default(),
        }),
        ..Default::default()
    };
    let normal = Session::new(SftpConnector::new(target, script), 2);
    normal.connect().await.unwrap();
    let request = normal.prepare_sudo().await.unwrap();
    assert_eq!((&*request.user, &*request.host, request.port), ("alice", "127.0.0.1", OPENSSH));
    assert!(!request.is_passwordless("root").await);
    assert!(request.is_passwordless("nobody").await);
    assert!(!request.is_passwordless("nosuchuser").await);
    assert!(!normal.was_denied());
    let wrong = request.confirm("root", &"wrong".to_string().into()).await;
    assert_eq!(wrong.err().unwrap().kind, ErrorKind::AuthenticationFailed);
    let root = normal
        .prepare_sudo()
        .await
        .unwrap()
        .confirm("root", &"wonderland".to_string().into())
        .await
        .unwrap();
    let folder = RemotePath::from("/root").join(format!("test-{}", std::process::id()));
    assert_eq!(normal.make_dir(&folder).await.unwrap_err().kind, ErrorKind::PermissionDenied);
    assert!(normal.was_denied() && !root.was_denied());
    root.make_dir(&folder).await.unwrap();
    let local = dir.path().join("large");
    fs::write(&local, noise(5_000_000)).unwrap();
    let file = folder.join("file");
    upload(&root, &local, &file, Expect::Absent, |_| {}).await.unwrap();
    assert_eq!(root.stat(&file).await.unwrap().owner.unwrap().0, 0);
    assert!(normal.stat(&file).await.is_err());
    let link = folder.join("link");
    root.symlink(&link, b"file").await.unwrap();
    assert_eq!(root.stat(&link).await.unwrap().kind, EntryKind::Symlink);
    root.remove_file(&link).await.unwrap();
    root.remove_file(&file).await.unwrap();
    root.remove_dir(&folder).await.unwrap();

    // What belongs to root, in a folder where everybody may look.
    let folder = RemotePath::from("/srv").join(format!("test-{}", std::process::id()));
    let (inner, file) = (folder.join("inner"), folder.join("inner").join("file"));
    root.make_dir(&folder).await.unwrap();
    root.make_dir(&inner).await.unwrap();
    upload(&root, &local, &file, Expect::Absent, |_| {}).await.unwrap();
    assert_eq!(normal.set_mode(&file, 0o600).await.unwrap_err().kind, ErrorKind::PermissionDenied);
    root.set_mode(&file, 0o600).await.unwrap();
    assert_eq!(root.stat(&file).await.unwrap().mode.unwrap() & 0o7777, 0o600);
    let refusal = match remove_tree(&normal, &folder, &Tally::default()).await {
        Ok(problems) => problems.into_iter().next().unwrap().error,
        Err(error) => error,
    };
    assert_eq!(refusal.kind, ErrorKind::PermissionDenied);
    root.stat(&file).await.unwrap();
    assert!(remove_tree(&root, &folder, &Tally::default()).await.unwrap().is_empty());
    assert_eq!(root.stat(&folder).await.unwrap_err().kind, ErrorKind::NotFound);
    root.disconnect().await;
    assert!(root.list(&"/root".into()).await.is_err());
    normal.home().await.unwrap();
    let other =
        normal.prepare_sudo().await.unwrap().confirm("nobody", &Default::default()).await.unwrap();
    assert!(other.list(&"/root".into()).await.is_err());
    other.list(&"/tmp".into()).await.unwrap();
    normal.disconnect().await;
    assert!(other.list(&"/tmp".into()).await.is_err());
}

/// Servers accept a data connection only from the client that opened the control connection. They
/// recognize it by its TLS session, of which there is one per control connection.
#[tokio::test]
#[ignore = "needs tests/servers"]
async fn several_connections_at_once() {
    for server in [VSFTPD, PROFTPD, PUREFTPD] {
        let session = ftp(server, Security::Explicit, &willing());
        let dir = workspace(&session, "several").await;
        let local = tempfile::tempdir().unwrap();
        let source = local.path().join("source");
        fs::write(&source, noise(300_000)).unwrap();
        let started = std::time::Instant::now();
        for round in 0..5 {
            let [a, b] = ["a", "b"].map(|name| dir.join(format!("{name}{round}")));
            let (a, b, listing) = tokio::join!(
                upload(&session, &source, &a, Expect::Absent, |_| {}),
                upload(&session, &source, &b, Expect::Absent, |_| {}),
                session.list(&dir),
            );
            let failed = |what: &str| format!("{what} in round {round} on port {server}");
            a.unwrap_or_else(|e| panic!("{}: {e}", failed("first upload")));
            b.unwrap_or_else(|e| panic!("{}: {e}", failed("second upload")));
            listing.unwrap_or_else(|e| panic!("{}: {e}", failed("listing")));
        }
        // Refusals do not show otherwise, as what was refused is tried again after a while.
        let took = started.elapsed();
        assert!(took < Duration::from_secs(8), "took {took:?} on port {server}");
        for entry in session.list(&dir).await.unwrap() {
            session.remove_file(&dir.join(entry.name)).await.unwrap();
        }
        session.remove_dir(&dir).await.unwrap();
    }
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn never_falls_back_to_plain_text() {
    let script = willing();
    let error = ftp(PLAIN, Security::Explicit, &script).connect().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unsupported, "{error}");
    assert!(error.message.contains("doesn't support encryption"), "{error}");
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn ftp_transfers_resume_when_the_connection_drops() {
    for server in [VSFTPD, PROFTPD, PUREFTPD, PLAIN] {
        // Only the control connection runs through the proxy. Servers end a transfer without it.
        let proxy = Proxy::start(server, Link::default()).await;
        let script = willing();
        let security = if server == PLAIN { Security::None } else { Security::Explicit };
        let session = ftp(proxy.port, security, &script);
        let dir = workspace(&session, "resume").await;
        let local = tempfile::tempdir().unwrap();
        let source = local.path().join("source");
        let data = noise(40_000_003);
        fs::write(&source, &data).unwrap();

        let interruptions = Interruptions::new(&proxy, &session);
        let interrupt = |progress| interruptions.note(progress);
        interruptions.plan(10_000_000, 25_000_000);
        let file = dir.join("file");
        upload(&session, &source, &file, Expect::Anything, interrupt).await.unwrap();
        assert!(interruptions.are_over());
        interruptions.plan(10_000_000, 25_000_000);
        let copy = local.path().join("copy");
        download(&session, &file, &copy, interrupt).await.unwrap();
        assert!(fs::read(&copy).unwrap() == data, "corrupt after resuming on port {server}");
        if server == PLAIN {
            assert_eq!(script.asked(), ["password"]);
        } else {
            assert_eq!(script.asked(), ["password", "certificate"]);
        }
        session.remove_file(&file).await.unwrap();
        session.remove_dir(&dir).await.unwrap();
    }
}

const VERSITYGW: u16 = 2126;
const GARAGE: u16 = 2127;

/// Server, region, access key and secret key.
type Storage = (u16, &'static str, &'static str, &'static str);
const VERSITY_STORAGE: Storage = (VERSITYGW, "wonderland-1", "alice", "wonderland");
const GARAGE_STORAGE: Storage = (
    GARAGE,
    "garage",
    "GK0123456789abcdef01234567",
    "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
);
const STORAGES: [Storage; 2] = [VERSITY_STORAGE, GARAGE_STORAGE];

fn s3(storage: Storage, port: u16, script: &Arc<Script>) -> Session {
    let target = S3Target {
        host: "127.0.0.1".into(),
        port: Some(port),
        access_key: Some(storage.2.into()),
        // It has to find out by itself.
        region: None,
        encrypted: storage.0 == VERSITYGW,
    };
    Session::new(S3Connector::new(target, script.clone()).unwrap(), 8)
}

fn trusting(storage: Storage) -> Arc<Script> {
    Script::new(&[storage.3], Some(TrustDecision::Once))
}

fn questions(storage: Storage) -> &'static [&'static str] {
    if storage.0 == VERSITYGW { &["certificate", "password"] } else { &["password"] }
}

/// Somebody else's client. Returns the head and the body of the answer.
fn curl(
    (port, region, access_key, secret_key, ..): Storage,
    options: &[&str],
    what: &str,
) -> String {
    let scheme = if port == VERSITYGW { "https" } else { "http" };
    let output = Command::new("curl")
        .args(["--silent", "--show-error", "--fail-with-body", "--insecure", "--include"])
        .args(["--aws-sigv4", &format!("aws:amz:{region}:s3")])
        .args(["--user", &format!("{access_key}:{secret_key}")])
        .args(options)
        .arg(format!("{scheme}://127.0.0.1:{port}{what}"))
        .output()
        .unwrap();
    let answer = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(output.status.success(), "{options:?} {what}: {answer}");
    answer
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn s3_versitygw_with_tls() {
    let script = trusting(VERSITY_STORAGE);
    let session = s3(VERSITY_STORAGE, VERSITYGW, &script);
    exercise(session, script, questions(VERSITY_STORAGE)).await;
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn s3_garage_without_encryption() {
    let script = trusting(GARAGE_STORAGE);
    let session = s3(GARAGE_STORAGE, GARAGE, &script);
    exercise(session, script, questions(GARAGE_STORAGE)).await;
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn s3_secret_keys_are_checked_right_away() {
    for storage in STORAGES {
        let (port, .., access_key, secret_key) = storage;
        connect(&s3(storage, port, &trusting(storage))).await;

        let script = Script::new(&["mistyped", secret_key], Some(TrustDecision::Always));
        s3(storage, port, &script).connect().await.unwrap();
        assert_eq!(script.asked().iter().filter(|asked| *asked == "password").count(), 2);

        let script = Script::new(&["a", "b", "c", "d"], Some(TrustDecision::Always));
        let error = s3(storage, port, &script).connect().await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::AuthenticationFailed, "{error}");
        assert!(error.message.contains(access_key), "{error}");
        assert_eq!(script.secrets.lock().unwrap().len(), 1, "asked too often, or gave up early");

        let stranger = (port, storage.1, "GK76543210fedcba9876543210", secret_key);
        let script = Script::new(&[secret_key; 4], Some(TrustDecision::Always));
        let error = s3(stranger, port, &script).connect().await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::AuthenticationFailed, "{error}");
    }
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn s3_transfers_resume_when_the_connection_drops() {
    for storage in STORAGES {
        let proxy = Proxy::start(storage.0, Link::default()).await;
        let script = trusting(storage);
        let session = s3(storage, proxy.port, &script);
        let dir = workspace(&session, "resume").await;
        let local = tempfile::tempdir().unwrap();
        let source = local.path().join("source");
        let data = noise(60_000_003);
        fs::write(&source, &data).unwrap();

        let interruptions = Interruptions::new(&proxy, &session);
        let interrupt = |progress| interruptions.note(progress);
        let file = dir.join("file");
        for expect in [Expect::Absent, Expect::Anything] {
            interruptions.plan(25_000_000, 45_000_000);
            let stored = upload(&session, &source, &file, expect, interrupt).await.unwrap();
            assert_eq!(stored.size, Some(data.len() as u64));
            assert!(interruptions.are_over());
            // In parts of 16 MiB, and those that made it are not sent again.
            assert_eq!(interruptions.restarts(), [16 << 20, 32 << 20]);
        }
        interruptions.plan(25_000_000, 45_000_000);
        let copy = local.path().join("copy");
        download(&session, &file, &copy, interrupt).await.unwrap();
        assert!(fs::read(&copy).unwrap() == data, "corrupt after resuming on {}", storage.0);
        let restarts = interruptions.restarts();
        assert!(restarts.iter().all(|at| *at > 16 << 20), "{restarts:?}");
        assert_eq!(script.asked(), questions(storage));
        remove_tree(&session, &dir, &Default::default()).await.unwrap();
    }
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn s3_transfers_into_vaults_resume_when_the_connection_drops() {
    for storage in STORAGES {
        let proxy = Proxy::start(storage.0, Link::default()).await;
        let script = trusting(storage);
        let session = s3(storage, proxy.port, &script);
        let dir = workspace(&session, "resume-vault").await;
        let local = tempfile::tempdir().unwrap();
        let source = local.path().join("source");
        let data = noise(60_000_003);
        fs::write(&source, &data).unwrap();

        let interruptions = Interruptions::new(&proxy, &session);
        let interrupt = |progress| interruptions.note(progress);
        let folder = dir.join("vault");
        session.create_vault(&folder, Secret::new("wonderland".into())).await.unwrap();
        let file = vault::contents_of(&folder).join("file");
        for expect in [Expect::Absent, Expect::Anything] {
            interruptions.plan(25_000_000, 45_000_000);
            let stored = upload(&session, &source, &file, expect, interrupt).await.unwrap();
            assert_eq!(stored.size, Some(data.len() as u64));
            assert!(interruptions.are_over());
            // The parts end in the middle of what is encrypted at once.
            let restarts = interruptions.restarts();
            assert_eq!(restarts.len(), 2);
            assert!((15 << 20..16 << 20).contains(&restarts[0]), "{restarts:?}");
            assert!((31 << 20..32 << 20).contains(&restarts[1]), "{restarts:?}");
        }
        interruptions.plan(25_000_000, 45_000_000);
        let copy = local.path().join("copy");
        download(&session, &file, &copy, interrupt).await.unwrap();
        assert!(fs::read(&copy).unwrap() == data, "corrupt after resuming on {}", storage.0);
        let restarts = interruptions.restarts();
        assert!(restarts.iter().all(|at| *at > 16 << 20), "{restarts:?}");
        assert_eq!(script.asked(), questions(storage));
        remove_tree(&session, &dir, &Default::default()).await.unwrap();
    }
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn s3_links_work_without_logging_in() {
    for storage in STORAGES {
        let session = s3(storage, storage.0, &trusting(storage));
        let dir = workspace(&session, "links").await;
        let local = tempfile::tempdir().unwrap();
        let source = local.path().join("source");
        fs::write(&source, "for everyone").unwrap();
        let file = dir.join("ünï & cödé+?.txt");
        upload(&session, &source, &file, Expect::Absent, |_| {}).await.unwrap();
        let fetch = |link: &str| {
            let options = ["--silent", "--insecure", "--write-out", "%{http_code}"];
            let output = Command::new("curl").args(options).arg(link).output().unwrap();
            String::from_utf8_lossy(&output.stdout).into_owned()
        };
        let link = session.link(&file, Duration::from_secs(2)).await.unwrap();
        assert_eq!(fetch(&link), "for everyone200", "{link}");
        assert!(fetch(link.split_once('?').unwrap().0).ends_with("403"));
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(!fetch(&link).ends_with("200"), "still works on {}", storage.0);
        remove_tree(&session, &dir, &Default::default()).await.unwrap();
    }
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn s3_unfinished_uploads_are_not_left_behind() {
    for storage in STORAGES {
        let session = s3(storage, storage.0, &trusting(storage));
        let dir = workspace(&session, "unfinished").await;
        let local = tempfile::tempdir().unwrap();
        let source = local.path().join("source");
        fs::write(&source, noise(60_000_000)).unwrap();
        let file = dir.join("file");
        // The names of the folders tell the tests apart.
        let is_known = || curl(storage, &[], "/files?uploads=").contains("unfinished-");

        // Cancelled, as when a transfer is stopped in the app.
        let reached = tokio::sync::Notify::new();
        let progress = |progress: Progress| {
            if progress.transferred > 20_000_000 {
                assert!(is_known());
                reached.notify_one();
            }
        };
        tokio::select! {
            result = upload(&session, &source, &file, Expect::Absent, progress) => panic!("{result:?}"),
            () = reached.notified() => {}
        }
        for _ in 0..50 {
            if !is_known() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(!is_known(), "left behind on {}", storage.0);

        // An editor saves again while we are at it.
        let progress = |progress: Progress| {
            if progress.transferred == 60_000_000 {
                fs::write(&source, "something else").unwrap();
            }
        };
        let error = upload(&session, &source, &file, Expect::Absent, progress).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::LocalChanged, "{error}");
        assert_eq!(session.stat(&file).await.unwrap_err().kind, ErrorKind::NotFound);
        remove_tree(&session, &dir, &Default::default()).await.unwrap();
    }
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn s3_edits_keep_what_belongs_to_the_file() {
    for storage in STORAGES {
        let session = s3(storage, storage.0, &trusting(storage));
        let dir = workspace(&session, "edits").await;
        let local = tempfile::tempdir().unwrap();
        let source = local.path().join("source");
        let file = dir.join("page.txt");
        let headers = |file: &RemotePath| {
            let head = curl(storage, &["--head"], &file.to_string()).to_lowercase();
            let wanted = ["content-type", "cache-control", "content-language", "x-amz-meta-"];
            let is_wanted = |line: &&str| wanted.iter().any(|name| line.starts_with(name));
            let mut lines: Vec<_> = head.lines().map(str::trim).filter(is_wanted).collect();
            lines.sort_unstable();
            lines.join("\n")
        };

        // New files get a type by their name.
        fs::write(&source, "new").unwrap();
        upload(&session, &source, &file, Expect::Absent, |_| {}).await.unwrap();
        assert_eq!(headers(&file), "content-type: text/plain");

        curl(
            storage,
            &[
                "--request",
                "PUT",
                "--data-raw",
                "by somebody else",
                "--header",
                "content-type: text/x-special",
                "--header",
                "cache-control: max-age=60",
                "--header",
                "content-language: de",
                "--header",
                "x-amz-meta-color: green",
            ],
            &file.to_string(),
        );
        let before = headers(&file);
        assert_eq!(before.lines().count(), 4, "{before}");
        // Both in one go and in parts.
        for size in [10, 2_000_000, 20_000_000] {
            let version = session.stat(&file).await.unwrap().fingerprint();
            fs::write(&source, noise(size)).unwrap();
            let expect = Expect::Unchanged(version);
            upload(&session, &source, &file, expect, |_| {}).await.unwrap();
            assert_eq!(headers(&file), before, "after storing {size} bytes on {}", storage.0);
        }
        let renamed = dir.join("renamed.txt");
        session.rename(&file, &renamed, false).await.unwrap();
        assert_eq!(headers(&renamed), before, "after renaming on {}", storage.0);
        remove_tree(&session, &dir, &Default::default()).await.unwrap();
    }
}

/// Two changes within the same second and of the same size are still told apart.
#[tokio::test]
#[ignore = "needs tests/servers"]
async fn s3_edits_do_not_overwrite_the_work_of_others() {
    for storage in STORAGES {
        let session = s3(storage, storage.0, &trusting(storage));
        let dir = workspace(&session, "conflict").await;
        let local = tempfile::tempdir().unwrap();
        let source = local.path().join("source");
        for size in [100, 3_000_000] {
            let file = dir.join(format!("file{size}"));
            let theirs = noise(size + 8)[8..].to_vec();
            let other = local.path().join("other");
            fs::write(&other, &theirs).unwrap();
            fs::write(&source, vec![b'x'; size]).unwrap();
            let original = upload(&session, &source, &file, Expect::Absent, |_| {}).await.unwrap();
            fs::write(&source, vec![b'y'; size]).unwrap();

            let expect = Expect::Unchanged(original.fingerprint());
            // Changed while ours is on its way, after we looked. Garage has no conditions for small
            // files, so what counts is what was there when we began.
            if storage.0 == VERSITYGW || size > 1 << 20 {
                let store = |progress: Progress| {
                    if progress.transferred == size as u64 {
                        let data = format!("@{}", other.display());
                        let options = ["--request", "PUT", "--data-binary", &data];
                        curl(storage, &options, &file.to_string());
                    }
                };
                let result = upload(&session, &source, &file, expect, store).await;
                let copy = local.path().join("copy");
                download(&session, &file, &copy, |_| {}).await.unwrap();
                let survived = fs::read(&copy).unwrap() == theirs;
                assert_eq!(result.unwrap_err().kind, ErrorKind::RemoteChanged);
                assert!(survived);
            }
            curl(storage, &["--request", "PUT", "--data-raw", "theirs"], &file.to_string());

            // And before.
            let error = upload(&session, &source, &file, expect, |_| {}).await.unwrap_err();
            assert_eq!(error.kind, ErrorKind::RemoteChanged, "{error}");
            let error = upload(&session, &source, &file, Expect::Absent, |_| {}).await.unwrap_err();
            assert_eq!(error.kind, ErrorKind::AlreadyExists, "{error}");
        }
        remove_tree(&session, &dir, &Default::default()).await.unwrap();
    }
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn s3_folders() {
    for storage in STORAGES {
        exercise_folders(s3(storage, storage.0, &trusting(storage))).await;
    }
}

async fn exercise_folders(session: Session) {
    let dir = workspace(&session, "folders").await;
    let local = tempfile::tempdir().unwrap();
    let tree = local.path().join("tree");
    let names = ["a.txt", "b/ü c+d.txt", "b/e/100%.txt", "b/e/?&#=.txt", "f/'\"<>.txt"];
    for name in names {
        let path = tree.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, name).unwrap();
    }
    fs::create_dir(tree.join("empty")).unwrap();
    let is_complete = |root: &Path| {
        root.join("empty").is_dir()
            && names
                .iter()
                .all(|name| fs::read(root.join(name)).is_ok_and(|s| s == name.as_bytes()))
    };

    let there = dir.join("tree");
    let (_, problems) =
        upload_tree(&session, &tree, &dir, Existing::Fail, &Default::default()).await.unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    let mut entries: Vec<_> = session.list(&there).await.unwrap();
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let seen: Vec<_> = entries
        .iter()
        .map(|e| {
            (String::from_utf8_lossy(&e.name).into_owned(), e.metadata.kind == EntryKind::Directory)
        })
        .collect();
    let expected = [("a.txt", false), ("b", true), ("empty", true), ("f", true)];
    assert_eq!(seen, expected.map(|(name, is_folder)| (name.to_owned(), is_folder)));

    // Everything goes along, and nothing stays behind.
    let error = session.rename(&there, &there.join("b/inside"), false).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidInput, "{error}");
    session.make_dir(&dir.join("taken")).await.unwrap();
    let error = session.rename(&there, &dir.join("taken"), false).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::AlreadyExists, "{error}");
    let moved = dir.join("moved");
    session.rename(&there, &moved, false).await.unwrap();
    assert_eq!(session.stat(&there).await.unwrap_err().kind, ErrorKind::NotFound);
    let copy = local.path().join("copy");
    let (_, problems) =
        download_tree(&session, &moved, &copy, Existing::Fail, &Default::default()).await.unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert!(is_complete(&copy));

    let error = session.remove_dir(&moved).await.unwrap_err();
    assert!(error.message.contains("not empty"), "{error}");
    let problems = remove_tree(&session, &moved, &Default::default()).await.unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(session.stat(&moved).await.unwrap_err().kind, ErrorKind::NotFound);
    remove_tree(&session, &dir, &Default::default()).await.unwrap();
    assert_eq!(session.stat(&dir).await.unwrap_err().kind, ErrorKind::NotFound);
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn s3_long_folders_are_listed_in_full() {
    for storage in STORAGES {
        let session = s3(storage, storage.0, &trusting(storage));
        let dir = workspace(&session, "long").await;
        let local = tempfile::tempdir().unwrap();
        let tree = local.path().join("tree");
        fs::create_dir(&tree).unwrap();
        // One page has a thousand.
        for number in 0..1100 {
            fs::write(tree.join(format!("{number}")), "").unwrap();
        }
        let there = dir.join("tree");
        upload_tree(&session, &tree, &dir, Existing::Fail, &Default::default()).await.unwrap();
        assert_eq!(session.list(&there).await.unwrap().len(), 1100);
        let moved = dir.join("moved");
        session.rename(&there, &moved, false).await.unwrap();
        assert_eq!(session.list(&moved).await.unwrap().len(), 1100);
        remove_tree(&session, &dir, &Default::default()).await.unwrap();
        assert_eq!(session.stat(&dir).await.unwrap_err().kind, ErrorKind::NotFound);
    }
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn s3_buckets_are_left_alone() {
    for storage in STORAGES {
        let session = s3(storage, storage.0, &trusting(storage));
        let dir = workspace(&session, "buckets").await;
        let local = tempfile::tempdir().unwrap();
        let source = local.path().join("source");
        fs::write(&source, "content").unwrap();
        let file = dir.join("file");
        upload(&session, &source, &file, Expect::Absent, |_| {}).await.unwrap();

        let buckets = session.list(&"/".into()).await.unwrap();
        let files = buckets.iter().find(|bucket| bucket.name == b"files").unwrap();
        assert_eq!(files.metadata.kind, EntryKind::Directory);
        assert!(files.metadata.modified.is_some());
        assert_eq!(
            session.stat(&"/files".into()).await.unwrap(),
            Metadata::new(EntryKind::Directory)
        );

        let bucket = "/files".into();
        let unsupported = |error: starport_core::Error| {
            assert_eq!(error.kind, ErrorKind::Unsupported, "{error}");
        };
        unsupported(session.make_dir(&"/other".into()).await.unwrap_err());
        unsupported(session.remove_dir(&bucket).await.unwrap_err());
        unsupported(session.rename(&bucket, &"/other".into(), false).await.unwrap_err());
        unsupported(remove_tree(&session, &bucket, &Default::default()).await.unwrap_err());
        unsupported(
            upload(&session, &source, &"/x".into(), Expect::Absent, |_| {}).await.unwrap_err(),
        );
        assert_eq!(session.stat(&file).await.unwrap().size, Some(7), "this must not be deleted");
        for path in ["/other", "/other/folder"] {
            let error = session.list(&path.into()).await.unwrap_err();
            assert_eq!(error.kind, ErrorKind::NotFound, "{error}");
        }
        remove_tree(&session, &dir, &Default::default()).await.unwrap();
    }
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn s3_errors_say_what_is_wrong() {
    // Not an S3 server at all, and one that expects encryption.
    for (port, encrypted) in [(OPENSSH, false), (VERSITYGW, false), (GARAGE, true)] {
        let target = S3Target {
            host: "127.0.0.1".into(),
            port: Some(port),
            access_key: Some("alice".into()),
            region: None,
            encrypted,
        };
        let script = Script::new(&["a", "b", "c"], Some(TrustDecision::Once));
        let session = Session::new(S3Connector::new(target, script.clone()).unwrap(), 2);
        let error = session.connect().await.unwrap_err();
        println!("{port}: {error}");
        assert_ne!(error.kind, ErrorKind::AuthenticationFailed, "{error}");
        let hint = if port == OPENSSH { "not an S3 server" } else { "HTTPS" };
        assert!(error.message.contains(hint), "{error}");
        assert!(script.asked().len() <= 1, "{:?}", script.asked());
    }
}

const SAMBA: u16 = 2128;
/// Like an old network drive: no encryption, and guests are welcome.
const SAMBA_PLAIN: u16 = 2129;

fn smb(server: u16, port: u16, user: Option<&str>, script: &Arc<Script>) -> Session {
    let target = SmbTarget {
        host: "127.0.0.1".into(),
        port: Some(port),
        user: user.map(Into::into),
        encrypted: server == SAMBA,
    };
    Session::new(SmbConnector::new(target, script.clone()), 4)
}

fn alice(server: u16) -> Session {
    smb(server, server, Some("alice"), &willing())
}

fn sorted_names(entries: &[Entry]) -> Vec<String> {
    let mut names: Vec<_> =
        entries.iter().map(|e| String::from_utf8_lossy(&e.name).into_owned()).collect();
    names.sort();
    names
}

/// Encrypted, and with a login that does not reveal the password.
const APACHE: u16 = 2130;
const APACHE_PLAIN: u16 = 2131;
/// Ignores conditions.
const RCLONE: u16 = 2132;
const DAV_SERVERS: [u16; 3] = [APACHE, APACHE_PLAIN, RCLONE];

fn webdav(server: u16, port: u16, script: &Arc<Script>) -> Session {
    let target = WebdavTarget {
        host: "127.0.0.1".into(),
        port: Some(port),
        user: Some("alice".into()),
        folder: "/files".into(),
        encrypted: server == APACHE,
    };
    Session::new(WebdavConnector::new(target, script.clone()).unwrap(), 6)
}

fn dav_questions(server: u16) -> &'static [&'static str] {
    if server == APACHE { &["certificate", "password"] } else { &["password"] }
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn smb_with_encryption() {
    let script = willing();
    exercise(smb(SAMBA, SAMBA, Some("alice"), &script), script, &["password"]).await;
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn smb_without_encryption() {
    let script = willing();
    let session = smb(SAMBA_PLAIN, SAMBA_PLAIN, Some(r"WORKGROUP\alice"), &script);
    exercise(session, script, &["password"]).await;
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn smb_never_falls_back_to_plain_text() {
    connect(&alice(SAMBA_PLAIN)).await;
    let error = smb(SAMBA, SAMBA_PLAIN, Some("alice"), &willing()).connect().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unsupported, "{error}");
    assert!(error.message.contains("does not support encryption"), "{error}");
    let error = smb(SAMBA, SAMBA_PLAIN, None, &willing()).connect().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unsupported, "{error}");
    assert!(error.message.contains("guests cannot use encryption"), "{error}");
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn smb_passwords_are_asked_for_again() {
    // One refuses wrong passwords, and the other takes anyone who has one for a guest.
    for server in [SAMBA, SAMBA_PLAIN] {
        connect(&alice(server)).await;
        let script = Script::new(&["mistyped", "wonderland"], None);
        smb(server, server, Some("alice"), &script).connect().await.unwrap();
        let retries: Vec<_> = script
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| match request {
                SecretRequest::Password { retry, .. } => *retry,
                _ => panic!("{request:?}"),
            })
            .collect();
        assert_eq!(retries, [false, true]);

        let script = Script::new(&["a", "b", "c", "d"], None);
        let error = smb(server, server, Some("alice"), &script).connect().await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::AuthenticationFailed, "{error}");
        assert_eq!(script.asked().len(), 3);
    }
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn smb_guests_see_what_is_open_to_them() {
    let script = Script::silent();
    let session = smb(SAMBA_PLAIN, SAMBA_PLAIN, None, &script);
    connect(&session).await;
    let shares = session.list(&"/".into()).await.unwrap();
    assert_eq!(sorted_names(&shares), ["files", "open"]);

    let local = tempfile::tempdir().unwrap();
    let source = local.path().join("source");
    fs::write(&source, "hello").unwrap();
    let file = RemotePath::from("/open").join(format!("guest-{:08x}", std::process::id()));
    upload(&session, &source, &file, Expect::Absent, |_| {}).await.unwrap();
    session.remove_file(&file).await.unwrap();
    let error = session.list(&"/files".into()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::PermissionDenied, "{error}");
    assert!(script.asked().is_empty());

    connect(&alice(SAMBA)).await;
    let target =
        SmbTarget { host: "127.0.0.1".into(), port: Some(SAMBA), user: None, encrypted: false };
    let picky = Session::new(SmbConnector::new(target, Script::silent()), 1);
    // They may get in, but not anywhere.
    match picky.connect().await {
        Ok(()) => {
            let error = picky.list(&"/files".into()).await.unwrap_err();
            assert_eq!(error.kind, ErrorKind::PermissionDenied, "{error}");
        }
        Err(error) => assert_eq!(error.kind, ErrorKind::AuthenticationFailed, "{error}"),
    }
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn smb_shares_are_left_alone() {
    let session = alice(SAMBA);
    let dir = workspace(&session, "shares").await;
    assert_eq!(session.home().await.unwrap(), "/".into());
    let shares = session.list(&"/".into()).await.unwrap();
    assert_eq!(sorted_names(&shares), ["files", "locked", "other"]);
    assert!(shares.iter().all(|share| share.metadata.kind == EntryKind::Directory));
    for folder in ["/", "/files"] {
        assert_eq!(session.stat(&folder.into()).await.unwrap().kind, EntryKind::Directory);
    }

    let refused = |result: Result<(), Error>, kind| {
        let error = result.unwrap_err();
        assert_eq!(error.kind, kind, "{error}");
    };
    let missing = RemotePath::from("/missing");
    refused(session.stat(&missing).await.map(drop), ErrorKind::NotFound);
    refused(session.list(&missing).await.map(drop), ErrorKind::NotFound);
    refused(session.list(&"/locked".into()).await.map(drop), ErrorKind::PermissionDenied);
    refused(session.make_dir(&missing).await, ErrorKind::Unsupported);
    refused(session.make_dir(&"/files".into()).await, ErrorKind::AlreadyExists);
    refused(session.remove_dir(&"/other".into()).await, ErrorKind::Unsupported);
    let removed = remove_tree(&session, &"/other".into(), &Default::default()).await;
    refused(removed.map(drop), ErrorKind::Unsupported);
    refused(session.rename(&"/other".into(), &missing, false).await, ErrorKind::Unsupported);
    let elsewhere = RemotePath::from("/other/moved");
    refused(session.rename(&dir, &elsewhere, false).await, ErrorKind::Unsupported);
    session.remove_dir(&dir).await.unwrap();
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn smb_transfers_resume_with_encryption() {
    smb_transfers_resume(SAMBA).await;
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn smb_transfers_resume_without_encryption() {
    smb_transfers_resume(SAMBA_PLAIN).await;
}

async fn smb_transfers_resume(server: u16) {
    // Slow enough for some of it to be confirmed before the first cut.
    let link = Link { bytes_per_second: Some(20_000_000), ..Default::default() };
    let proxy = Proxy::start(server, link).await;
    let script = willing();
    let session = smb(server, proxy.port, Some("alice"), &script);
    let dir = workspace(&session, "resume").await;
    let local = tempfile::tempdir().unwrap();
    let source = local.path().join("source");
    let data = noise(20_000_003);
    fs::write(&source, &data).unwrap();

    let interruptions = Interruptions::new(&proxy, &session);
    let interrupt = |progress| interruptions.note(progress);
    let file = dir.join("file");
    for expect in [Expect::Absent, Expect::Anything] {
        interruptions.plan(8_000_000, 16_000_000);
        let stored = upload(&session, &source, &file, expect, interrupt).await.unwrap();
        assert_eq!(stored.size, Some(data.len() as u64));
        assert!(interruptions.are_over());
        let restarts = interruptions.restarts();
        println!("upload to {server} continued from {restarts:?}");
        assert!(restarts.len() == 2 && restarts.iter().all(|at| *at > 0), "{restarts:?}");
    }
    interruptions.plan(8_000_000, 16_000_000);
    let copy = local.path().join("copy");
    download(&session, &file, &copy, interrupt).await.unwrap();
    assert!(fs::read(&copy).unwrap() == data, "corrupt after resuming on {server}");
    let restarts = interruptions.restarts();
    assert!(restarts.iter().all(|at| *at > 4_000_000), "{restarts:?}");
    assert_eq!(script.asked(), ["password"]);
    remove_tree(&session, &dir, &Default::default()).await.unwrap();
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn smb_folders() {
    for server in [SAMBA, SAMBA_PLAIN] {
        let session = alice(server);
        let dir = workspace(&session, "folders").await;
        let local = tempfile::tempdir().unwrap();
        let tree = local.path().join("tree");
        // Servers count names that start with a dot as hidden. The others are not possible on
        // Windows, so they are stored under other names.
        let odd = [".hidden", "a:b?.txt", "ends with a dot.", "back\\slash", "caf\u{e9}", "empty"];
        for folder in ["", "one", "one/two", "empty folder"] {
            fs::create_dir_all(tree.join(folder)).unwrap();
        }
        for number in 0..300 {
            fs::write(tree.join(format!("one/{number}")), noise(number * 7)).unwrap();
        }
        for name in odd {
            fs::write(tree.join("one/two").join(name), if name == "empty" { "" } else { name })
                .unwrap();
        }
        fs::write(tree.join("large"), noise(1_000_000)).unwrap();

        let compare = |copy: &Path| {
            assert_eq!(names(copy), names(&tree));
            assert_eq!(names(&copy.join("one/two")), names(&tree.join("one/two")));
            for path in ["large", "one/1", "one/299", "one/two/.hidden", "one/two/empty"] {
                assert!(fs::read(copy.join(path)).unwrap() == fs::read(tree.join(path)).unwrap());
            }
            assert_eq!(names(&copy.join("one")).len(), 301);
        };
        // The second time everything is there already.
        for (round, existing) in [Existing::Fail, Existing::Replace].into_iter().enumerate() {
            fs::write(tree.join("one/two/.hidden"), format!("version {round}")).unwrap();
            fs::write(tree.join("one/299"), format!("version {round}")).unwrap();
            let ledger = Default::default();
            let (there, problems) =
                upload_tree(&session, &tree, &dir, existing, &ledger).await.unwrap();
            assert!(problems.is_empty(), "{problems:?}");
            let copy = local.path().join(format!("copy{round}"));
            let (_, problems) =
                download_tree(&session, &there, &copy, Existing::Fail, &Default::default())
                    .await
                    .unwrap();
            assert!(problems.is_empty(), "{problems:?}");
            compare(&copy);
        }

        // Hidden files can be replaced on their own as well.
        let hidden = dir.join("tree/one/two/.hidden");
        let source = local.path().join("source");
        fs::write(&source, "by itself").unwrap();
        upload(&session, &source, &hidden, Expect::Anything, |_| {}).await.unwrap();
        let copy = local.path().join("copy");
        download(&session, &hidden, &copy, |_| {}).await.unwrap();
        assert_eq!(fs::read(&copy).unwrap(), b"by itself");

        let moved = dir.join("moved");
        session.rename(&dir.join("tree"), &moved, false).await.unwrap();
        let error = session.remove_dir(&moved).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::NotEmpty, "{error}");
        let [a, b] = ["large", "one/1"].map(|name| moved.join(name));
        let error = session.rename(&a, &b, false).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::AlreadyExists, "{error}");
        session.rename(&a, &b, true).await.unwrap();
        assert_eq!(session.stat(&b).await.unwrap().size, Some(1_000_000));
        let problems = remove_tree(&session, &dir, &Default::default()).await.unwrap();
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(session.stat(&dir).await.unwrap_err().kind, ErrorKind::NotFound);
    }
}

fn exec(service: &str, script: &str) -> String {
    let compose = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/servers/compose.yaml");
    let output = Command::new("docker")
        .args(["compose", "-f"])
        .arg(&compose)
        .args(["exec", "-T", service, "sh", "-eu", "-c", script])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "docker exec on {service} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn smb_recursive_delete_does_not_follow_directory_symlinks() {
    for (server, service) in [(SAMBA, "samba"), (SAMBA_PLAIN, "samba-plain")] {
        let session = alice(server);
        let dir = workspace(&session, "symlink-rm").await;
        let folder = dir.to_string();
        let rel = folder.strip_prefix("/files/").unwrap();
        exec(
            service,
            &format!(
                "mkdir -p /home/alice/{rel}/safe /home/alice/{rel}/test && \
                 printf keep > /home/alice/{rel}/safe/keep && \
                 ln -s ../safe /home/alice/{rel}/test/shortcut && \
                 chown -R alice /home/alice/{rel}"
            ),
        );

        let problems = remove_tree(&session, &dir.join("test"), &Default::default()).await.unwrap();
        assert!(problems.is_empty(), "on {service}: {problems:?}");
        assert_eq!(session.stat(&dir.join("test")).await.unwrap_err().kind, ErrorKind::NotFound);
        let local = tempfile::tempdir().unwrap();
        let copy = local.path().join("keep");
        download(&session, &dir.join("safe/keep"), &copy, |_| {}).await.unwrap();
        assert_eq!(fs::read(&copy).unwrap(), b"keep", "sibling contents destroyed on {service}");

        remove_tree(&session, &dir, &Default::default()).await.unwrap();
    }
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn smb_downloads_do_not_follow_directory_symlinks() {
    for (server, service) in [(SAMBA, "samba"), (SAMBA_PLAIN, "samba-plain")] {
        let session = alice(server);
        let dir = workspace(&session, "symlink-get").await;
        let folder = dir.to_string();
        let rel = folder.strip_prefix("/files/").unwrap();
        exec(
            service,
            &format!(
                "cd /home/alice/{rel} && mkdir -p safe test/sub && printf keep > safe/keep && \
                 printf file > test/sub/file && ln -s ../safe test/shortcut && \
                 ln -s . test/loop && ln -s sub/file test/to-file && chown -R alice ."
            ),
        );

        let local = tempfile::tempdir().unwrap();
        let (test, to) = (dir.join("test"), local.path().join("test"));
        let ledger = Ledger::default();
        let (saved, problems) =
            download_tree(&session, &test, &to, Existing::Fail, &ledger).await.unwrap();
        let mut names: Vec<_> =
            fs::read_dir(&saved).unwrap().map(|entry| entry.unwrap().file_name()).collect();
        names.sort_unstable();
        assert_eq!(names, ["sub", "to-file"], "on {service}");
        assert_eq!(fs::read(saved.join("sub/file")).unwrap(), b"file");
        assert_eq!(fs::read(saved.join("to-file")).unwrap(), b"file");
        let mut paths: Vec<_> = problems.into_iter().map(|problem| problem.path).collect();
        paths.sort_unstable();
        assert_eq!(paths, ["loop", "shortcut"].map(|name| test.join(name).to_string()));

        remove_tree(&session, &dir, &Default::default()).await.unwrap();
    }
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn smb_long_unicode_filename_uploads_cleanly() {
    for server in [SAMBA, SAMBA_PLAIN] {
        let session = alice(server);
        let dir = workspace(&session, "unicode-name").await;
        let local = tempfile::tempdir().unwrap();
        let source = local.path().join("source");
        fs::write(&source, b"unicode payload").unwrap();

        let name = format!("{}.txt", "日".repeat(67));
        let remote = dir.join(&name);
        let stored = upload(&session, &source, &remote, Expect::Absent, |_| {}).await.unwrap();
        assert_eq!(stored.size, Some(15));
        let copy = local.path().join("copy");
        download(&session, &remote, &copy, |_| {}).await.unwrap();
        assert_eq!(fs::read(&copy).unwrap(), b"unicode payload");

        remove_tree(&session, &dir, &Default::default()).await.unwrap();
    }
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn smb_resume_detects_replacement_files_on_upload_and_download() {
    let link = Link { bytes_per_second: Some(12_000_000), ..Default::default() };
    let proxy = Proxy::start(SAMBA, link).await;
    let script = willing();
    let session = smb(SAMBA, proxy.port, Some("alice"), &script);
    let dir = workspace(&session, "resume-swap").await;
    let rel = dir.to_string().strip_prefix("/files/").unwrap().to_owned();
    let local = tempfile::tempdir().unwrap();

    // 1. Interrupted in-place `put --replace` when the remote file is replaced mid-upload.
    let size = 24 * 1024 * 1024;
    let initial = vec![b'A'; size];
    let replacement = vec![b'B'; size];
    let mine = vec![b'C'; size];
    let source = local.path().join("mine");
    fs::write(&source, &mine).unwrap();
    let target = dir.join("inplace.bin");
    let seed = local.path().join("initial");
    fs::write(&seed, &initial).unwrap();
    upload(&alice(SAMBA), &seed, &target, Expect::Absent, |_| {}).await.unwrap();

    // Prepare the replacement file inside the container so swapping it is atomic.
    let repl_local = local.path().join("replacement");
    fs::write(&repl_local, &replacement).unwrap();
    upload(&alice(SAMBA), &repl_local, &dir.join("replacement.bin"), Expect::Absent, |_| {})
        .await
        .unwrap();

    let swapped = Mutex::new(false);
    let rel_upload = rel.clone();
    let error = upload(&session, &source, &target, Expect::Anything, |progress| {
        let mut done = swapped.lock().unwrap();
        if !*done && progress.transferred > 14 * 1024 * 1024 {
            *done = true;
            proxy.cut();
            exec(
                "samba",
                &format!(
                    "mv -f /home/alice/{rel_upload}/replacement.bin /home/alice/{rel_upload}/inplace.bin"
                ),
            );
        }
    })
    .await
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::RemoteChanged, "{error}");
    assert!(*swapped.lock().unwrap());
    let check = local.path().join("check-upload");
    download(&alice(SAMBA), &target, &check, |_| {}).await.unwrap();
    assert!(
        fs::read(&check).unwrap() == replacement,
        "replacement file was corrupted during resumed upload"
    );

    // 2. Interrupted download when the remote file is swapped for a different file with the exact
    //    same size and modification time.
    let old_file = dir.join("download.bin");
    let new_file = dir.join("download-new.bin");
    upload(&alice(SAMBA), &seed, &old_file, Expect::Absent, |_| {}).await.unwrap();
    upload(&alice(SAMBA), &source, &new_file, Expect::Absent, |_| {}).await.unwrap();

    let swapped_dl = Mutex::new(false);
    let rel_download = rel.clone();
    let dest = local.path().join("downloaded");
    download(&session, &old_file, &dest, |progress| {
        let mut done = swapped_dl.lock().unwrap();
        if !*done && progress.transferred > 12 * 1024 * 1024 {
            *done = true;
            proxy.cut();
            // Copy exact mtime from old_file to new_file, then atomically replace it.
            exec(
                "samba",
                &format!(
                    "touch -r /home/alice/{rel_download}/download.bin /home/alice/{rel_download}/download-new.bin && \
                     mv -f /home/alice/{rel_download}/download-new.bin /home/alice/{rel_download}/download.bin"
                ),
            );
        }
    })
    .await
    .unwrap();
    assert!(*swapped_dl.lock().unwrap());
    assert!(
        fs::read(&dest).unwrap() == mine,
        "download spliced old prefix with replacement suffix"
    );

    remove_tree(&alice(SAMBA), &dir, &Default::default()).await.unwrap();
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn webdav_files() {
    for server in DAV_SERVERS {
        let script = willing();
        let session = webdav(server, server, &script);
        exercise(session, script, dav_questions(server)).await;
    }
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn webdav_folders() {
    for server in DAV_SERVERS {
        exercise_folders(webdav(server, server, &willing())).await;
    }
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn webdav_passwords_are_checked_right_away() {
    for server in DAV_SERVERS {
        connect(&webdav(server, server, &willing())).await;
        let script = Script::new(&["mistyped", "wonderland"], Some(TrustDecision::Once));
        webdav(server, server, &script).connect().await.unwrap();
        assert_eq!(script.asked(), [dav_questions(server), &["password"]].concat());
        let script = Script::new(&["a", "b", "c", "d"], Some(TrustDecision::Once));
        let error = webdav(server, server, &script).connect().await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::AuthenticationFailed, "{error}");
    }
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn webdav_transfers_survive_when_the_connection_drops() {
    for server in DAV_SERVERS {
        let proxy = Proxy::start(server, Link::default()).await;
        let script = willing();
        let session = webdav(server, proxy.port, &script);
        let dir = workspace(&session, "resume").await;
        let local = tempfile::tempdir().unwrap();
        let source = local.path().join("source");
        let data = noise(40_000_003);
        fs::write(&source, &data).unwrap();

        let mut interruptions = Interruptions::new(&proxy, &session);
        if server == RCLONE {
            interruptions = interruptions.only_cuts();
        }
        let interrupt = |progress| interruptions.note(progress);
        let file = dir.join("file");
        for is_new in [true, false] {
            let expect = match is_new {
                true => Expect::Absent,
                false => {
                    fs::write(&source, "short").unwrap();
                    let expect = Expect::Anything;
                    upload(&session, &source, &file, expect, |_| {}).await.unwrap();
                    fs::write(&source, &data).unwrap();
                    Expect::Unchanged(session.fingerprint(&file).await.unwrap())
                }
            };
            interruptions.plan(10_000_000, 25_000_000);
            let stored = upload(&session, &source, &file, expect, interrupt)
                .await
                .unwrap_or_else(|e| panic!("on port {server}, new: {is_new}: {e}"));
            assert_eq!(stored.size, Some(data.len() as u64));
            assert!(interruptions.are_over());
        }
        interruptions.plan(10_000_000, 25_000_000);
        let copy = local.path().join("copy");
        download(&session, &file, &copy, interrupt).await.unwrap();
        assert!(fs::read(&copy).unwrap() == data, "corrupt after resuming on port {server}");
        let names: Vec<_> = session.list(&dir).await.unwrap().into_iter().map(|e| e.name).collect();
        assert_eq!(names, [b"file"], "temporary files left behind?");
        assert_eq!(script.asked(), dav_questions(server));
        remove_tree(&session, &dir, &Default::default()).await.unwrap();
    }
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn webdav_edits_do_not_overwrite_the_work_of_others() {
    for server in DAV_SERVERS {
        let session = webdav(server, server, &willing());
        let other = webdav(server, server, &willing());
        let dir = workspace(&session, "conflict").await;
        let local = tempfile::tempdir().unwrap();
        let (source, theirs) = (local.path().join("source"), local.path().join("theirs"));
        fs::write(&source, "original").unwrap();
        fs::write(&theirs, "theirs").unwrap();
        let file = dir.join("file");
        let original = upload(&session, &source, &file, Expect::Absent, |_| {}).await.unwrap();
        // The same version however and whenever we look.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(session.fingerprint(&file).await.unwrap(), original.fingerprint());
        assert_eq!(session.list(&dir).await.unwrap()[0].metadata, original);

        fs::write(&source, "ours").unwrap();
        let expect = Expect::Unchanged(original.fingerprint());
        upload(&other, &theirs, &file, expect, |_| {}).await.unwrap();
        let error = upload(&session, &source, &file, expect, |_| {}).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::RemoteChanged, "{error}");
        let error = upload(&session, &source, &file, Expect::Absent, |_| {}).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::AlreadyExists, "{error}");
        let copy = local.path().join("copy");
        download(&session, &file, &copy, |_| {}).await.unwrap();
        assert_eq!(fs::read(&copy).unwrap(), b"theirs");
        remove_tree(&session, &dir, &Default::default()).await.unwrap();
    }
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn webdav_errors_say_what_is_wrong() {
    // No files at the top, one that expects encryption, and one that has none.
    let connect = async |port, folder: &str, encrypted| {
        let target = WebdavTarget {
            host: "127.0.0.1".into(),
            port: Some(port),
            user: Some("alice".into()),
            folder: folder.into(),
            encrypted,
        };
        let script = willing();
        let session = Session::new(WebdavConnector::new(target, script.clone()).unwrap(), 2);
        let error = session.connect().await.unwrap_err();
        assert!(!script.asked().contains(&"password".to_owned()), "{error}");
        error
    };
    self::connect(&webdav(APACHE, APACHE, &willing())).await;
    self::connect(&webdav(APACHE_PLAIN, APACHE_PLAIN, &willing())).await;
    let error = connect(APACHE, "", true).await;
    assert!(error.message.contains("Enter the folder"), "{error}");
    let error = connect(APACHE, "/files", false).await;
    assert!(error.message.contains("HTTPS"), "{error}");
    let error = connect(APACHE_PLAIN, "/files", true).await;
    assert!(error.message.contains("choose WebDAV without encryption"), "{error}");
}

/// The ports of the server and of what opens its shares.
const NFS_KERNEL: [u16; 2] = [2140, 2141];
const NFS_GANESHA: [u16; 2] = [2142, 2143];
/// These do not speak version 3, and the second not even 4.0.
const NFS_KERNEL_4: [u16; 2] = [2144, 0];
const NFS_KERNEL_4_1: [u16; 2] = [2145, 0];
const NFS_GANESHA_4: [u16; 2] = [2146, 0];
/// Everything but the shares themselves is in another place in version 4, so that one can tell.
const NFS_GANESHA_BOTH: [u16; 2] = [2147, 2148];
const NFS_ALL: [[u16; 2]; 5] =
    [NFS_KERNEL, NFS_GANESHA, NFS_KERNEL_4, NFS_KERNEL_4_1, NFS_GANESHA_4];
const SHARE: &str = "/srv/data";

fn nfs_connector(user: &str, [port, mount_port]: [u16; 2]) -> NfsConnector {
    let target = NfsTarget {
        host: "127.0.0.1".into(),
        port: Some(port),
        mount_port: Some(mount_port).filter(|port| *port != 0),
        user: Some(user.into()),
    };
    NfsConnector::new(target)
}

fn nfs_as(user: &str, port: u16, mount_port: u16) -> Session {
    Session::new(nfs_connector(user, [port, mount_port]), 4)
}

fn nfs([port, mount_port]: [u16; 2]) -> Session {
    nfs_as("1000:1000", port, mount_port)
}

fn names_of(entries: &[Entry]) -> Vec<String> {
    let mut names: Vec<_> =
        entries.iter().map(|entry| String::from_utf8_lossy(&entry.name).into_owned()).collect();
    names.sort();
    names
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn nfs_kernel() {
    exercise(nfs(NFS_KERNEL), Script::silent(), &[]).await;
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn nfs_ganesha() {
    exercise(nfs(NFS_GANESHA), Script::silent(), &[]).await;
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn nfs_kernel_4() {
    exercise(nfs(NFS_KERNEL_4), Script::silent(), &[]).await;
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn nfs_kernel_4_1() {
    exercise(nfs(NFS_KERNEL_4_1), Script::silent(), &[]).await;
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn nfs_ganesha_4() {
    exercise(nfs(NFS_GANESHA_4), Script::silent(), &[]).await;
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn nfs_prefers_version_3() {
    let session = nfs(NFS_GANESHA_BOTH);
    connect(&session).await;
    assert_eq!(session.home().await.unwrap(), "/srv".into());
    // Without what opens shares, there is only version 4.
    let session = nfs([NFS_GANESHA_BOTH[0], 0]);
    assert_eq!(session.home().await.unwrap(), "/four".into());
    assert_eq!(names_of(&session.list(&"/four/data/inner".into()).await.unwrap()), ["inside"]);
    let error = session.list(&"/srv/data".into()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::NotFound, "{error}");
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn nfs_shares_and_links_lead_where_they_do_on_the_server() {
    for server in NFS_ALL {
        let session = nfs(server);
        connect(&session).await;
        let home = session.home().await.unwrap();
        assert_eq!(home, "/srv".into());
        let shares = names_of(&session.list(&home).await.unwrap());
        // This one does not even say that there are others.
        let strict = if server == NFS_GANESHA_4 { "data" } else { "strict" };
        for share in ["data", "readonly", strict] {
            assert!(shares.iter().any(|name| name == share), "{shares:?}");
        }
        let share = RemotePath::from(SHARE);
        // One share in another, which is empty when seen from the outer one.
        let inner = names_of(&session.list(&share.join("inner")).await.unwrap());
        assert!(inner.iter().any(|name| name == "inside"), "{inner:?}");
        assert_eq!(session.stat(&"/srv/data/inner/inside".into()).await.unwrap().size, Some(6));

        let links = share.join("links");
        let entries = session.list(&links).await.unwrap();
        assert_eq!(entries.len(), 6);
        assert!(entries.iter().all(|entry| entry.metadata.kind == EntryKind::Symlink));
        let resolve = async |name: &str| {
            session.resolve(&links.join(name)).await.map(|path| path.to_string())
        };
        assert_eq!(resolve("relative").await.unwrap(), "/srv/data/folder/file");
        assert_eq!(resolve("absolute").await.unwrap(), "/srv/data/folder");
        assert_eq!(resolve("elsewhere").await.unwrap(), "/srv/readonly/file");
        assert_eq!(resolve("broken").await.unwrap(), "/srv/data/links/nothing");
        assert_eq!(resolve("absolute/../links/relative").await.unwrap(), "/srv/data/folder/file");
        assert!(resolve("circle").await.unwrap_err().message.contains("circles"));
        let error = resolve("outside").await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::NotFound, "{error}");
        assert_eq!(names_of(&session.list(&links.join("absolute")).await.unwrap()), ["file"]);

        let local = tempfile::tempdir().unwrap();
        let copy = local.path().join("copy");
        for (name, content) in [("relative", "linked\n"), ("elsewhere", "readonly\n")] {
            download(&session, &links.join(name), &copy, |_| {}).await.unwrap();
            assert_eq!(fs::read_to_string(&copy).unwrap(), content);
        }

        // Uploads go through links as well, and leave them alone.
        let dir = workspace(&session, "links").await;
        let link = dir.join("new");
        session.symlink(&link, b"target").await.unwrap();
        assert_eq!(session.stat(&link).await.unwrap().kind, EntryKind::Symlink);
        assert_eq!(
            session.symlink(&link, b"other").await.unwrap_err().kind,
            ErrorKind::AlreadyExists
        );
        fs::write(&copy, "new content").unwrap();
        upload(&session, &copy, &dir.join("target"), Expect::Absent, |_| {}).await.unwrap();
        let target = dir.join("target");
        let through = links.join("../").join(dir.file_name().unwrap()).join("target");
        assert_eq!(session.resolve(&link).await.unwrap(), target);
        assert_eq!(session.resolve(&through).await.unwrap(), target);
        remove_tree(&session, &dir, &Default::default()).await.unwrap();
    }
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn nfs_errors_say_what_is_wrong() {
    for server in NFS_ALL {
        let session = nfs(server);
        connect(&session).await;
        let local = tempfile::tempdir().unwrap();
        let source = local.path().join("source");
        fs::write(&source, "content").unwrap();

        let private = download(&session, &"/srv/data/private".into(), &source, |_| {}).await;
        let error = private.unwrap_err();
        assert_eq!(error.kind, ErrorKind::PermissionDenied, "{error}");
        assert!(error.message.contains("user number 1000"), "{error}");

        let file = "/srv/readonly/new".into();
        let error = upload(&session, &source, &file, Expect::Absent, |_| {}).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::PermissionDenied, "{error}");
        assert!(error.message.contains("read-only"), "{error}");

        let file = "/srv/new".into();
        let error = upload(&session, &source, &file, Expect::Absent, |_| {}).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Unsupported, "{error}");
        let error = session.make_dir(&"/srv/new".into()).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Unsupported, "{error}");
        for share in ["/srv/data", "/srv/data/inner", "/srv/data/links/absolute/../inner"] {
            let error =
                remove_tree(&session, &share.into(), &Default::default()).await.unwrap_err();
            assert_eq!(error.kind, ErrorKind::Unsupported, "{share}: {error}");
        }
        assert_eq!(session.stat(&"/srv/data/inner/inside".into()).await.unwrap().size, Some(6));
        // Listing the outer share must not cache its mountpoint handle for the nested share.
        session.list(&"/srv/data".into()).await.unwrap();
        let nested =
            RemotePath::from("/srv/data/inner").join(format!("nested-{:08x}", std::process::id()));
        session.make_dir(&nested).await.unwrap();
        let fresh = nfs(server);
        assert!(
            names_of(&fresh.list(&"/srv/data/inner".into()).await.unwrap())
                .iter()
                .any(|name| name.as_bytes() == nested.file_name().unwrap())
        );
        fresh.remove_dir(&nested).await.unwrap();
        let error = session.list(&"/home".into()).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::NotFound, "{error}");
        let error = session
            .rename(&"/srv/data/folder/file".into(), &"/srv/data/inner/file".into(), false)
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Unsupported, "{error}");
        assert!(error.message.contains("another share"), "{error}");
    }

    // Ganesha says that there is no such share.
    for server in [NFS_KERNEL_4, NFS_KERNEL_4_1] {
        let session = nfs(server);
        let error = session.list(&"/srv/strict".into()).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::PermissionDenied, "{error}");
        assert!(error.message.contains("does not share this with your device"), "{error}");
    }
    for server in NFS_ALL {
        let error = nfs(server).list(&"/srv/kerberos".into()).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Unsupported, "{error}");
        assert!(error.message.contains("needs a Kerberos login"), "{error}");
    }

    let session = nfs(NFS_KERNEL);
    let error = session.list(&"/srv/private".into()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::PermissionDenied, "{error}");
    // The kernel lets everybody open it, and complains later.
    let error = session.list(&"/srv/strict".into()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::PermissionDenied, "{error}");
    assert!(error.message.contains("does not share this with your device"), "{error}");
    let error = nfs([OPENSSH, OPENSSH]).connect().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::ConnectionLost, "{error}");
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn nfs_transfers_resume_when_the_connection_drops() {
    for [port, mount_port] in NFS_ALL {
        let proxy = Proxy::start(port, Link::default()).await;
        let session = nfs([proxy.port, mount_port]);
        let dir = workspace(&session, "resume").await;
        let local = tempfile::tempdir().unwrap();
        let source = local.path().join("source");
        let data = noise(80_000_003);
        fs::write(&source, &data).unwrap();

        let interruptions = Interruptions::new(&proxy, &session);
        let interrupt = |progress| interruptions.note(progress);
        interruptions.plan(20_000_000, 50_000_000);
        let file = dir.join("file");
        upload(&session, &source, &file, Expect::Anything, interrupt).await.unwrap();
        assert!(interruptions.are_over());
        interruptions.plan(20_000_000, 50_000_000);
        let copy = local.path().join("copy");
        download(&session, &file, &copy, interrupt).await.unwrap();
        assert!(interruptions.are_over());
        assert!(fs::read(&copy).unwrap() == data, "corrupt after resuming on port {port}");
        remove_tree(&session, &dir, &Default::default()).await.unwrap();
    }
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn nfs_folders_survive_interruptions() {
    for [port, mount_port] in NFS_ALL {
        let link = Link { delay: Duration::from_millis(10), ..Default::default() };
        let proxy = Proxy::start(port, link).await;
        let session = nfs([proxy.port, mount_port]);
        let dir = workspace(&session, "folders").await;
        let local = tempfile::tempdir().unwrap();
        let tree = local.path().join("tree");
        for folder in 0..4 {
            let folder = tree.join(format!("{folder}"));
            fs::create_dir_all(&folder).unwrap();
            for file in 0..300 {
                fs::write(folder.join(format!("{file}")), noise(file * 7)).unwrap();
            }
        }
        fs::write(tree.join("large"), noise(5_000_000)).unwrap();
        let disturb = async {
            for _ in 0..3 {
                tokio::time::sleep(Duration::from_millis(300)).await;
                proxy.cut();
            }
            std::future::pending::<()>().await;
        };
        let back = local.path().join("back");
        let there = dir.join("tree");
        let work = async {
            let ledger = Default::default();
            upload_tree(&session, &tree, &dir, Existing::Fail, &ledger).await.unwrap();
            // Again, over what is there.
            let ledger = Default::default();
            upload_tree(&session, &tree, &dir, Existing::Replace, &ledger).await.unwrap();
            let ledger = Default::default();
            download_tree(&session, &there, &back, Existing::Fail, &ledger).await.unwrap();
        };
        tokio::select! {
            () = work => {}
            () = disturb => {}
        }
        for folder in 0..4 {
            for file in 0..300 {
                let path = format!("{folder}/{file}");
                assert!(fs::read(back.join(&path)).unwrap() == noise(file * 7), "{path}");
            }
            assert_eq!(session.list(&there.join(format!("{folder}"))).await.unwrap().len(), 300);
        }
        assert!(fs::read(back.join("large")).unwrap() == noise(5_000_000));
        remove_tree(&session, &dir, &Default::default()).await.unwrap();
    }
}

/// Folders are remembered for a while by what the server calls them, not by their path.
#[tokio::test]
#[ignore = "needs tests/servers"]
async fn nfs_folders_may_be_replaced_by_others() {
    for server in NFS_ALL {
        let (session, other) = (nfs(server), nfs(server));
        let dir = workspace(&session, "replaced").await;
        let folder = dir.join("folder");
        session.make_dir(&folder).await.unwrap();
        session.list(&folder).await.unwrap();
        other.remove_dir(&folder).await.unwrap();
        other.make_dir(&folder).await.unwrap();
        other.make_dir(&folder.join("new")).await.unwrap();
        assert_eq!(names_of(&session.list(&folder).await.unwrap()), ["new"]);
        session.make_dir(&folder.join("newer")).await.unwrap();
        remove_tree(&session, &dir, &Default::default()).await.unwrap();
    }
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn nfs_works_over_slow_links() {
    let servers = [NFS_KERNEL, NFS_KERNEL_4, NFS_KERNEL_4_1];
    futures_util::future::join_all(servers.map(works_over_slow_links)).await;
}

async fn works_over_slow_links([port, mount_port]: [u16; 2]) {
    let link = Link {
        delay: Duration::from_millis(40),
        bytes_per_second: Some(200_000),
        ..Default::default()
    };
    let proxy = Proxy::start(port, link).await;
    let session = nfs([proxy.port, mount_port]);
    let dir = workspace(&session, "slow").await;
    let local = tempfile::tempdir().unwrap();
    let source = local.path().join("source");
    let data = noise(2_000_003);
    fs::write(&source, &data).unwrap();
    let file = dir.join("file");
    let started = std::time::Instant::now();
    upload(&session, &source, &file, Expect::Absent, |_| {}).await.unwrap();
    let copy = local.path().join("copy");
    download(&session, &file, &copy, |_| {}).await.unwrap();
    assert!(fs::read(&copy).unwrap() == data);
    let took = started.elapsed();
    assert!(took < Duration::from_secs(30), "took {took:?}");
    assert!(proxy.connections() < 8, "{} connections", proxy.connections());
    remove_tree(&session, &dir, &Default::default()).await.unwrap();
}

/// Which kinds of access to files with this name clients have been given and not returned.
fn left_open(service: &str, name: &str) -> usize {
    // The server's own list. It is empty if there are no clients at all.
    let script =
        format!("cat /proc/fs/nfsd/clients/*/states 2>/dev/null | grep -c '{name}' || true");
    exec(service, &script).trim().parse().unwrap()
}

/// Servers of version 4 forget those they do not hear of. These do so after 10 seconds.
#[tokio::test]
#[ignore = "needs tests/servers"]
async fn nfs_4_files_stay_open_while_they_are_used() {
    let services = [
        (NFS_KERNEL_4, Some("nfs-kernel-4")),
        (NFS_KERNEL_4_1, Some("nfs-kernel-4-1")),
        (NFS_GANESHA_4, None),
    ];
    futures_util::future::join_all(services.map(async |(server, service)| {
        let session = nfs(server);
        let dir = workspace(&session, "lease").await;
        let name = format!("{}-lease", dir.to_string().rsplit('/').next().unwrap());
        let file = dir.join(&name);
        let pause = Duration::from_secs(25);
        // Ganesha does not say what is open. That files can still be used has to be enough there.
        let assert_open = |is_open: bool| {
            if let Some(service) = service {
                assert_eq!(left_open(service, &name) > 0, is_open, "on {service}");
            }
        };

        let mut remote = nfs_connector("1000:1000", server).open(Purpose::Transfers).await.unwrap();
        let mut writer = remote.write(&file, 0).await.unwrap();
        writer.write_all(b"before ").await.unwrap();
        writer.flush().await.unwrap();
        assert_open(true);
        tokio::time::sleep(pause).await;
        writer.write_all(b"after").await.unwrap();
        writer.finish().await.unwrap();
        assert_open(false);

        let mut reader = remote.read(&file, 0).await.unwrap();
        assert_eq!(reader.read_u8().await.unwrap(), b'b');
        assert_open(true);
        tokio::time::sleep(pause).await;
        let mut rest = String::new();
        reader.read_to_string(&mut rest).await.unwrap();
        assert_eq!(rest, "efore after");
        reader.finish().await.unwrap();
        assert_open(false);

        // Those who stop half way do not say so.
        drop(remote.read(&file, 0).await.unwrap());
        drop(remote.write(&file, 0).await.unwrap());
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_open(false);
        remove_tree(&session, &dir, &Default::default()).await.unwrap();
    }))
    .await;
}

/// It no longer knows us then, and for a while only lets those open files who had them open before.
#[tokio::test]
#[ignore = "needs tests/servers"]
async fn nfs_4_transfers_continue_when_the_server_restarts() {
    let services = [([2149, 0], "nfs-kernel-4-restarted"), ([2150, 0], "nfs-kernel-4-1-restarted")];
    futures_util::future::join_all(services.map(async |(server, service)| {
        let session = nfs(server);
        let dir = workspace(&session, "restart").await;
        let local = tempfile::tempdir().unwrap();
        let (source, copy) = (local.path().join("source"), local.path().join("copy"));
        let data = noise(80_000_003);
        fs::write(&source, &data).unwrap();
        let is_restarted = AtomicBool::new(false);
        let restart = |progress: Progress| {
            if progress.transferred > 30_000_000 && !is_restarted.swap(true, Relaxed) {
                exec(service, "rpc.nfsd 0; start-nfsd");
            }
        };
        let file = dir.join("file");
        upload(&session, &source, &file, Expect::Absent, restart).await.unwrap();
        assert!(is_restarted.swap(false, Relaxed));
        download(&session, &file, &copy, restart).await.unwrap();
        assert!(is_restarted.load(Relaxed));
        assert!(fs::read(&copy).unwrap() == data, "corrupt after a restart of {service}");
        // Also while nothing is going on.
        exec(service, "rpc.nfsd 0; start-nfsd");
        session.make_dir(&dir.join("folder")).await.unwrap();
        remove_tree(&session, &dir, &Default::default()).await.unwrap();
    }))
    .await;
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn nfs_changes_what_others_may_do_and_takes_any_name() {
    for server in NFS_ALL {
        let session = nfs(server);
        let dir = workspace(&session, "names").await;
        // Not every server of version 4 takes names that are not text, but it has to say so.
        let name = b"not \xff text";
        match session.make_dir(&dir.join(name)).await {
            Ok(()) => assert_eq!(session.list(&dir).await.unwrap()[0].name, name),
            Err(error) => assert_eq!(error.kind, ErrorKind::Unsupported, "{error}"),
        }
        let file = dir.join("file");
        let local = tempfile::tempdir().unwrap();
        let source = local.path().join("source");
        fs::write(&source, "content").unwrap();
        upload(&session, &source, &file, Expect::Absent, |_| {}).await.unwrap();
        session.set_mode(&file, 0o640).await.unwrap();
        let metadata = session.stat(&file).await.unwrap();
        assert_eq!(metadata.mode, Some(0o640));
        assert_eq!(metadata.owner, Some((1000, 1000)));
        let mut remote = nfs_connector("1000:1000", server).open(Purpose::Browsing).await.unwrap();
        remote.set_owner(&file, (1000, 1000)).await.unwrap();
        let error = remote.set_owner(&file, (1001, 1000)).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::PermissionDenied, "{error}");
        remove_tree(&session, &dir, &Default::default()).await.unwrap();
    }
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn nfs_lists_long_folders_completely() {
    for server in NFS_ALL {
        let session = nfs(server);
        let dir = workspace(&session, "long").await;
        let local = tempfile::tempdir().unwrap();
        let tree = local.path().join("tree");
        fs::create_dir(&tree).unwrap();
        for number in 0..3000 {
            fs::write(tree.join(format!("a name that is not short {number}")), "").unwrap();
        }
        upload_tree(&session, &tree, &dir, Existing::Fail, &Default::default()).await.unwrap();
        let mut names = names_of(&session.list(&dir.join("tree")).await.unwrap());
        names.dedup();
        assert_eq!(names.len(), 3000);
        remove_tree(&session, &dir, &Default::default()).await.unwrap();
        assert_eq!(session.stat(&dir).await.unwrap_err().kind, ErrorKind::NotFound);
    }
}

/// Around in a circle, so that every protocol gets to be on either end.
#[tokio::test]
#[ignore = "needs tests/servers"]
async fn folders_move_from_protocol_to_protocol() {
    let stops = [
        ("ftp", ftp(VSFTPD, Security::Explicit, &willing())),
        ("s3", s3(VERSITY_STORAGE, VERSITYGW, &trusting(VERSITY_STORAGE))),
        ("smb", alice(SAMBA)),
        ("garage", s3(GARAGE_STORAGE, GARAGE, &trusting(GARAGE_STORAGE))),
        ("webdav", webdav(APACHE, APACHE, &willing())),
        ("nfs", nfs(NFS_KERNEL)),
        ("pureftpd", ftp(PUREFTPD, Security::Explicit, &willing())),
    ];
    let local = tempfile::tempdir().unwrap();
    let site = local.path().join("site");
    fs::create_dir_all(site.join("deep/er")).unwrap();
    fs::create_dir(site.join("empty")).unwrap();
    // Large enough for S3 to take it in parts.
    for (name, size) in [("large", 20_000_003), ("deep/er/ü 1", 70_000), ("none", 0), ("tiny", 1)]
    {
        fs::write(site.join(name), noise(size)).unwrap();
    }
    let mut folders = Vec::new();
    for (name, session) in &stops {
        folders.push(workspace(session, &format!("between-{name}")).await);
    }
    let ledger = Ledger::default();
    let (mut at, _) =
        upload_tree(&stops[0].1, &site, &folders[0], Existing::Fail, &ledger).await.unwrap();
    for n in 0..stops.len() {
        let next = (n + 1) % stops.len();
        let (from, to) = (&stops[n], &stops[next]);
        let what = format!("{} to {}", from.0, to.0);
        let started = std::time::Instant::now();
        let origin = Origin { session: &from.1, path: &at, kind: EntryKind::Directory };
        let ledger = CopyLedger::default();
        let moved = move_entry(origin, &to.1, &folders[next], Existing::Fail, &ledger).await;
        let (path, problems) = moved.unwrap_or_else(|error| panic!("{what}: {error}"));
        assert!(problems.is_empty(), "{what}: {problems:?}");
        assert_eq!((ledger.totals().files, ledger.totals().files_done), (4, 4), "{what}");
        assert!(from.1.list(&folders[n]).await.unwrap().is_empty(), "{what}: still there");

        // Replacing works out that these are not the same server.
        let origin = Origin { session: &to.1, path: &path.join("tiny"), kind: EntryKind::File };
        let folder = &folders[n];
        for existing in [Existing::Fail, Existing::Replace] {
            let ledger = CopyLedger::default();
            copy_entry(origin, &from.1, folder, existing, &ledger).await.unwrap();
        }
        from.1.remove_file(&folder.join("tiny")).await.unwrap();
        assert!(from.1.list(folder).await.unwrap().is_empty(), "{what}: something is left");
        println!("{what} took {:.1?}", started.elapsed());
        at = path;
    }
    let copy = local.path().join("copy");
    let ledger = Ledger::default();
    download_tree(&stops[0].1, &at, &copy, Existing::Fail, &ledger).await.unwrap();
    for name in ["large", "deep/er/ü 1", "none", "tiny"] {
        assert!(fs::read(copy.join(name)).unwrap() == fs::read(site.join(name)).unwrap(), "{name}");
    }
    assert!(copy.join("empty").is_dir());
    for ((_, session), folder) in stops.iter().zip(&folders) {
        remove_tree(session, folder, &Tally::default()).await.unwrap();
    }
}

/// Servers whose name means nothing on this machine, so nothing can get to them in any other way than through
/// this. That goes for all of their connections.
struct Behind {
    _bastion: bastion::Running,
    _folder: tempfile::TempDir,
    jump: SshTarget,
    /// Answers for the jump host.
    guard: Arc<Script>,
    route: Route,
}

impl Behind {
    async fn start() -> Self {
        let bastion = bastion::Bastion::start("sesame", &[("files.internal", 0)]).await;
        let folder = tempfile::tempdir().unwrap();
        let config = folder.path().join("ssh_config");
        let options = format!(
            "Host *\nIdentityAgent none\nIdentityFile none\nUserKnownHostsFile {}\n\
             GlobalKnownHostsFile none\n",
            folder.path().join("known_hosts").display()
        );
        fs::write(&config, options).unwrap();
        let jump = SshTarget {
            host: "127.0.0.1".into(),
            user: Some("guest".into()),
            port: Some(bastion.port),
            config_file: Some(config),
            ..Default::default()
        };
        let guard = Script::new(&["sesame"], Some(TrustDecision::Always));
        let route = Route::through(vec![jump.clone()]);
        Self { _bastion: bastion, _folder: folder, jump, guard, route }
    }

    fn script(&self) -> Arc<Script> {
        let script = willing();
        script.jumps.lock().unwrap().insert(self.jump.host.clone(), self.guard.clone());
        script
    }

    fn check(&self) {
        assert_eq!(self.guard.asked(), ["host", "password"], "all of them share one login");
    }
}

fn hidden() -> String {
    "files.internal".into()
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn ftp_goes_through_jump_hosts() {
    let behind = Behind::start().await;
    for (port, security, questions) in [
        (VSFTPD, Security::Explicit, &["password", "certificate"][..]),
        (PROFTPD, Security::Explicit, &["password", "certificate"]),
        (PUREFTPD, Security::Explicit, &["password", "certificate"]),
        (PLAIN, Security::None, &["password"]),
    ] {
        let script = behind.script();
        let user = Some("alice".into());
        let target = FtpTarget { host: hidden(), port: Some(port), user, security };
        let route = behind.route.clone();
        let connector = FtpConnector::through(route, target, script.clone()).unwrap();
        exercise(Session::new(connector, 2), script, questions).await;
    }
    behind.check();
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn smb_goes_through_jump_hosts() {
    let behind = Behind::start().await;
    for port in [SAMBA, SAMBA_PLAIN] {
        let script = behind.script();
        let (user, encrypted) = (Some("alice".into()), port == SAMBA);
        let target = SmbTarget { host: hidden(), port: Some(port), user, encrypted };
        let connector = SmbConnector::through(behind.route.clone(), target, script.clone());
        exercise(Session::new(connector, 4), script, &["password"]).await;
    }
    behind.check();
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn webdav_goes_through_jump_hosts() {
    let behind = Behind::start().await;
    for port in DAV_SERVERS {
        let script = behind.script();
        let target = WebdavTarget {
            host: hidden(),
            port: Some(port),
            user: Some("alice".into()),
            folder: "/files".into(),
            encrypted: port == APACHE,
        };
        let route = behind.route.clone();
        let connector = WebdavConnector::through(route, target, script.clone()).unwrap();
        exercise(Session::new(connector, 6), script, dav_questions(port)).await;
    }
    behind.check();
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn s3_goes_through_jump_hosts() {
    let behind = Behind::start().await;
    let script = behind.script();
    let target = S3Target {
        host: hidden(),
        port: Some(VERSITYGW),
        access_key: Some("alice".into()),
        region: None,
        encrypted: true,
    };
    let connector = S3Connector::through(behind.route.clone(), target, script.clone()).unwrap();
    exercise(Session::new(connector, 8), script, questions(VERSITY_STORAGE)).await;
    behind.check();
}
