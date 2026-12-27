//! Cryptomator vaults, on a real OpenSSH server on this machine.
//!
//! Those in `vaults` were made by the library that Cryptomator itself uses, see tests/cryptomator. The tests
//! that run that one need a container: `cargo test -p starport-core --test vaults -- --ignored`
#![cfg(unix)]

mod common;

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::{Duration, Instant},
};

use common::*;
use starport_core::{
    CopyLedger, EntryKind, ErrorKind, Existing, Expect, Ledger, Origin, RemotePath, Secret,
    SecretRequest, Session, copy_entry, download, download_tree, move_entry, remove_tree, upload,
    upload_tree, vault,
};

const PASSWORD: &str = "pässword";

struct Server {
    sshd: Sshd,
    script: Arc<Script>,
    session: Session,
}

impl Server {
    async fn start(secrets: &[&str]) -> Self {
        let sshd = Sshd::start("").await;
        sshd.introduce(sshd.port);
        let script = Script::new(secrets, None);
        let session = sshd.session(sshd.port, "", &script);
        session.ask_through(script.clone());
        Self { sshd, script, session }
    }

    /// One of those from Cryptomator. Returns where its contents are.
    fn unpack(&self, name: &str) -> RemotePath {
        let archive =
            Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/vaults/{name}.tar.gz"));
        run(Command::new("tar").arg("-xzf").arg(archive).arg("-C").arg(self.sshd.files()));
        vault::contents_of(&remote(&self.sshd.files().join(name)))
    }

    /// A new one.
    async fn vault(&self) -> RemotePath {
        let folder = remote(&self.sshd.files().join("vault"));
        self.session.create_vault(&folder, Secret::new(PASSWORD.into())).await.unwrap();
        vault::contents_of(&folder)
    }

    /// Names on the server.
    fn files(&self) -> Vec<String> {
        contents(&self.sshd.files()).into_iter().map(|(name, _)| name).collect()
    }

    async fn put(&self, path: &RemotePath, data: &[u8]) {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("file");
        fs::write(&local, data).unwrap();
        upload(&self.session, &local, path, Expect::Anything, |_| {}).await.unwrap();
    }

    async fn get(&self, path: &RemotePath) -> Vec<u8> {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("file");
        download(&self.session, path, &local, |_| {}).await.unwrap();
        fs::read(&local).unwrap()
    }

    async fn names(&self, dir: &RemotePath) -> Vec<String> {
        let entries = self.session.list(dir).await.unwrap();
        let mut names: Vec<_> =
            entries.iter().map(|e| String::from_utf8_lossy(&e.name).into_owned()).collect();
        names.sort();
        names
    }
}

fn pattern(size: usize) -> Vec<u8> {
    (0..size).map(|at| (at % 251) as u8).collect()
}

/// What Cryptomator puts in there, see Vault.java.
fn from_cryptomator() -> Vec<(String, Option<Vec<u8>>)> {
    let deep = "d".repeat(180);
    let mut files = vec![
        ("hello.txt".into(), Some(b"Hello from Cryptomator\n".to_vec())),
        ("empty".into(), Some(vec![])),
        ("folder".into(), None),
        ("folder/inner".into(), None),
        ("folder/inner/Grüße 🦀.txt".into(), Some("ü".into())),
        (format!("{}.txt", "n".repeat(200)), Some(b"long".to_vec())),
        (deep.clone(), None),
        (format!("{deep}/in a long folder"), Some(b"deep".to_vec())),
    ];
    for size in [32768, 32769, 100_000] {
        files.push((format!("folder/{size}.bin"), Some(pattern(size))));
    }
    files.sort();
    files
}

async fn check_from_cryptomator(server: &Server, folder: &RemotePath) {
    let copy = server.sshd.root().join("copy");
    let _ = fs::remove_dir_all(&copy);
    let (_, problems) =
        download_tree(&server.session, folder, &copy, Existing::Fail, &Ledger::default())
            .await
            .unwrap();
    // Downloads leave out links to folders.
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(problems[0].path, folder.join("link").to_string());
    let link = server.session.resolve(&folder.join("link")).await.unwrap();
    assert_eq!(server.names(&link).await, ["Grüße 🦀.txt"]);
    let found = contents(&copy);
    let names =
        |files: &[(String, _)]| files.iter().map(|(name, _)| name.clone()).collect::<Vec<_>>();
    let expected = from_cryptomator();
    assert_eq!(names(&found), names(&expected));
    assert!(found == expected);
}

/// What an app can do to a vault, one thing at a time.
async fn use_vault(server: &Server, top: &RemotePath) {
    let session = &server.session;
    let long = |letter: &str| top.join(letter.repeat(240));
    let at = |path: &str| top.join(path);

    for path in ["made", "made/within"] {
        session.make_dir(&at(path)).await.unwrap();
    }
    session.make_dir(&long("f")).await.unwrap();
    for size in [0, 1, 32767, 32768, 32769, 65536, 300_000] {
        let path = at("made").join(size.to_string());
        server.put(&path, &noise(size)).await;
        assert_eq!(server.get(&path).await, noise(size), "{size}");
        let metadata = session.stat(&path).await.unwrap();
        assert_eq!((metadata.kind, metadata.size), (EntryKind::File, Some(size as u64)));
    }
    server.put(&long("a"), b"long").await;
    server.put(&long("f").join("short"), b"short").await;
    server.put(&long("f").join("b".repeat(230)), b"both").await;

    // Replaced, by something shorter.
    server.put(&at("made/300000"), b"replaced").await;
    assert_eq!(server.get(&at("made/300000")).await, b"replaced");

    // From short to long and back, and from one folder to another.
    session.rename(&at("made/1"), &long("c"), false).await.unwrap();
    session.rename(&long("a"), &at("made/within/was long"), false).await.unwrap();
    session.rename(&long("c"), &long("e"), false).await.unwrap();
    session.rename(&long("f"), &at("folder that was long"), false).await.unwrap();
    session.rename(&at("made/within"), &long("w"), false).await.unwrap();
    assert_eq!(server.get(&long("e")).await, noise(1));
    assert_eq!(server.get(&long("w").join("was long")).await, b"long");
    assert_eq!(server.get(&at("folder that was long/short")).await, b"short");
    assert_eq!(server.get(&at("folder that was long").join("b".repeat(230))).await, b"both");
    let error = session.rename(&at("made/0"), &at("made/300000"), false).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::AlreadyExists);
    let error = session.rename(&at("made"), &at("folder that was long"), false).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::AlreadyExists);
    let error = session.make_dir(&at("made")).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::AlreadyExists);
    session.rename(&at("made/32767"), &at("made/300000"), true).await.unwrap();
    assert_eq!(server.get(&at("made/300000")).await, noise(32767));

    // Links are encrypted as well.
    session.symlink(&at("to made"), b"made").await.unwrap();
    session.symlink(&at("folder that was long/up"), b"../made/32769").await.unwrap();
    session.symlink(&long("l"), b"/made/0").await.unwrap();
    assert_eq!(session.stat(&at("to made")).await.unwrap().kind, EntryKind::Symlink);
    assert_eq!(session.follow(&at("to made")).await.unwrap().kind, EntryKind::Directory);
    assert_eq!(session.follow(&long("l")).await.unwrap().size, Some(0));
    assert_eq!(server.get(&at("to made/32768")).await, noise(32768));
    assert_eq!(server.get(&at("folder that was long/up")).await, noise(32769));

    session.set_mode(&at("made/0"), 0o600).await.unwrap();
    assert_eq!(session.stat(&at("made/0")).await.unwrap().mode, Some(0o600));

    let error = session.remove_dir(&at("made")).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::NotEmpty);
    session.remove_file(&at("made/32769")).await.unwrap();
    let error = session.stat(&at("made/32769")).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::NotFound);
    assert!(!error.to_string().contains(".c9r"), "{error}");
}

/// Whole folders at once.
async fn use_folders(server: &Server, top: &RemotePath) {
    let session = &server.session;
    let site = server.sshd.root().join("site");
    fs::create_dir_all(site.join("deep/er")).unwrap();
    fs::write(site.join("large"), noise(3_000_000)).unwrap();
    fs::write(site.join("none"), "").unwrap();
    fs::write(site.join("L".repeat(230)), "long").unwrap();
    for n in 0..30 {
        fs::write(site.join(format!("deep/er/{n}")), noise(n * 1000)).unwrap();
    }
    let original = contents(&site);

    let (uploaded, problems) =
        upload_tree(session, &site, top, Existing::Fail, &Ledger::default()).await.unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    let copy = server.sshd.root().join("site from the vault");
    let _ = fs::remove_dir_all(&copy);
    download_tree(session, &uploaded, &copy, Existing::Fail, &Ledger::default()).await.unwrap();
    assert!(contents(&copy) == original);

    // Within it, out of it and back into it.
    let outside = remote(&server.sshd.files());
    let within = top.join("copies");
    session.make_dir(&within).await.unwrap();
    let origin = Origin { session, path: &uploaded, kind: EntryKind::Directory };
    let ledger = CopyLedger::default();
    let (second, problems) =
        copy_entry(origin, session, &within, Existing::Fail, &ledger).await.unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    let origin = Origin { session, path: &second, kind: EntryKind::Directory };
    let ledger = CopyLedger::default();
    let (third, problems) =
        move_entry(origin, session, &outside, Existing::Fail, &ledger).await.unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert!(contents(&server.sshd.files().join("site")) == original);
    assert_eq!(session.stat(&second).await.unwrap_err().kind, ErrorKind::NotFound);
    let origin = Origin { session, path: &third, kind: EntryKind::Directory };
    let ledger = CopyLedger::default();
    let (_, problems) =
        move_entry(origin, session, &within, Existing::Fail, &ledger).await.unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert!(!server.sshd.files().join("site").exists());
    let error = session.rename(&uploaded, &outside.join("site"), false).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unsupported);

    let before = server.files().len();
    let problems = remove_tree(session, &uploaded, &Default::default()).await.unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    // For each folder: what names it with its ID in it, and what it contains, with a copy of its ID. For each
    // file, one, except that a long name takes four. The two levels of folders may be shared.
    let gone = before - server.files().len();
    assert!(gone >= 3 * 4 + 30 + 2 + 3, "{gone}");
    assert_eq!(session.stat(&uploaded).await.unwrap_err().kind, ErrorKind::NotFound);
    let _ = fs::remove_dir_all(site);
}

async fn open(name: &str) {
    let server = Server::start(&["wrong", PASSWORD]).await;
    let top = server.unpack(name);
    check_from_cryptomator(&server, &top).await;
    assert_eq!(server.script.asked(), ["vault", "vault"]);
    let requests: Vec<_> = std::mem::take(&mut *server.script.requests.lock().unwrap());
    let [
        SecretRequest::Vault { folder, id, retry: false },
        SecretRequest::Vault { id: same, retry: true, .. },
    ] = &requests[..]
    else {
        panic!("{requests:?}");
    };
    assert_eq!((folder.as_str(), id), (top.parent().to_string().as_str(), same));
    use_vault(&server, &top).await;
    use_folders(&server, &top).await;
}

#[tokio::test]
async fn opens_a_current_vault() {
    open("gcm").await;
}

#[tokio::test]
async fn opens_an_older_vault() {
    open("ctrmac").await;
}

#[tokio::test]
async fn opens_a_vault_from_before_there_was_a_configuration() {
    open("format7").await;
}

#[tokio::test]
async fn new_vaults_work() {
    let server = Server::start(&[]).await;
    let top = server.vault().await;
    assert_eq!(server.names(&top).await, [] as [&str; 0]);
    use_vault(&server, &top).await;
    use_folders(&server, &top).await;
    let error = server.session.create_vault(&top.parent(), Secret::new(PASSWORD.into())).await;
    assert_eq!(error.unwrap_err().kind, ErrorKind::AlreadyExists);
    let error = server.session.create_vault(&top.join("x"), Secret::new(PASSWORD.into())).await;
    assert_eq!(error.unwrap_err().kind, ErrorKind::Unsupported);
    // The server has no idea what is in there.
    for (name, data) in contents(&server.sshd.files()) {
        for word in ["made", "within", "site", "deep", "short"] {
            assert!(!name.contains(word), "{name}");
        }
        assert!(data.is_none_or(|data| data != b"replaced" && data != b"short"), "{name}");
    }
}

#[tokio::test]
async fn locked_vaults_get_nothing_unencrypted() {
    let server = Server::start(&[]).await;
    let top = server.vault().await;
    server.put(&top.join("file"), b"secret").await;
    server.session.lock(&top.parent());
    assert!(server.session.is_locked(&top.join("file")));
    let before = server.files();

    // Nobody answers with a password.
    let (_dir, local, _) = local(1000);
    let refused = upload(&server.session, &local, &top.join("new"), Expect::Absent, |_| {}).await;
    assert_eq!(refused.unwrap_err().kind, ErrorKind::Cancelled);
    assert_eq!(
        server.session.make_dir(&top.join("new")).await.unwrap_err().kind,
        ErrorKind::Cancelled
    );
    assert!(server.session.list(&top).await.is_err());
    assert_eq!(server.files(), before);

    // Nor if there is no vault at all.
    let nowhere = vault::contents_of(&remote(&server.sshd.files()));
    let refused =
        upload(&server.session, &local, &nowhere.join("new"), Expect::Absent, |_| {}).await;
    assert_eq!(refused.unwrap_err().kind, ErrorKind::NotFound);
    assert_eq!(server.files(), before);

    let wrong = server.session.unlock(&top.parent(), Secret::new("password".into())).await;
    assert!(!wrong.unwrap());
    assert!(server.session.unlock(&top.parent(), Secret::new(PASSWORD.into())).await.unwrap());
    assert_eq!(server.get(&top.join("file")).await, b"secret");
}

#[tokio::test]
async fn everybody_who_waits_is_asked_once() {
    let server = Server::start(&[PASSWORD]).await;
    let top = server.unpack("gcm");
    let (hello, folder) = (top.join("hello.txt"), top.join("folder"));
    let all = tokio::join!(
        server.session.list(&top),
        server.session.stat(&hello),
        server.session.list(&folder),
    );
    assert!(all.0.is_ok() && all.1.is_ok() && all.2.is_ok());
    assert_eq!(server.script.asked(), ["vault"]);
}

#[tokio::test]
async fn damaged_files_are_not_mistaken_for_good_ones() {
    let server = Server::start(&[]).await;
    let top = server.vault().await;
    let is_file = |path: &PathBuf| fs::metadata(path).unwrap().len() > 100_000;
    server.put(&top.join("file"), &noise(100_000)).await;
    let sealed =
        contents(&server.sshd.files()).into_iter().map(|(name, _)| server.sshd.files().join(name));
    let sealed = sealed.filter(|path| path.is_file()).find(is_file).unwrap();
    let good = fs::read(&sealed).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("copy");

    // Changed, cut in the middle of a chunk, and with two chunks the other way round.
    let mut changed = good.clone();
    changed[50_000] ^= 1;
    let chunk = 32768 + 28;
    let mut swapped = good.clone();
    let (first, second) = swapped[68..].split_at_mut(chunk);
    first.swap_with_slice(&mut second[..chunk]);
    for bad in [&changed, &good[..80_000], &swapped] {
        fs::write(&sealed, bad).unwrap();
        let error = download(&server.session, &top.join("file"), &local, |_| {}).await.unwrap_err();
        assert!(error.to_string().contains("file"), "{error}");
        assert!(!error.to_string().contains(".c9r"), "{error}");
        assert!(!local.exists());
    }
    fs::write(&sealed, &good).unwrap();
    assert_eq!(server.get(&top.join("file")).await, noise(100_000));
}

#[tokio::test]
async fn streams_start_anywhere() {
    let server = Server::start(&[]).await;
    let top = server.vault().await;
    let data = noise(200_000);
    server.put(&top.join("film"), &data).await;
    for offset in [0, 1, 32767, 32768, 100_000, 199_999, 200_000] {
        let (metadata, mut stream) =
            server.session.stream(&top.join("film"), offset as u64).await.unwrap();
        assert_eq!(metadata.size, Some(200_000));
        let (mut read, mut buffer) = (vec![], vec![0; 9000]);
        while let n @ 1.. = stream.read(&mut buffer).await.unwrap() {
            read.extend_from_slice(&buffer[..n]);
        }
        assert!(read == data[offset..], "{offset}");
    }
}

/// Goes on where it was, although the connection drops every now and then.
#[tokio::test]
async fn transfers_resume() {
    let server = Server::start(&[]).await;
    let top = server.vault().await;
    let (dir, source, data) = local(12_000_000);
    let link = Link { cut_after: Some(5_000_000), ..Default::default() };
    let proxy = Proxy::start(server.sshd.port, link).await;
    let session = server.sshd.session(proxy.port, "", &server.script);
    server.sshd.introduce(proxy.port);
    assert!(session.unlock(&top.parent(), Secret::new(PASSWORD.into())).await.unwrap());

    upload(&session, &source, &top.join("file"), Expect::Absent, |_| {}).await.unwrap();
    let copy = dir.path().join("copy");
    download(&session, &top.join("file"), &copy, |_| {}).await.unwrap();
    assert!(fs::read(&copy).unwrap() == data);
    assert!(proxy.connections() >= 5, "{}", proxy.connections());
    assert_eq!(server.names(&top).await, ["file"]);
}

#[tokio::test]
async fn deleting_a_vault_takes_no_password() {
    let server = Server::start(&[PASSWORD]).await;
    // But only as a whole.
    let top = server.unpack("ctrmac");
    let error = remove_tree(&server.session, &top, &Default::default()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unsupported);
    check_from_cryptomator(&server, &top).await;
    server.session.lock(&top.parent());
    let problems = remove_tree(&server.session, &top.parent(), &Default::default()).await.unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(server.files(), [] as [&str; 0]);
}

fn cryptomator(arguments: &[&str]) -> Vec<String> {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/cryptomator/run.sh");
    let output = Command::new(script).args(arguments).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let lines = String::from_utf8(output.stdout).unwrap();
    lines.lines().filter_map(|line| Some(line.strip_prefix("| ")?.to_owned())).collect()
}

/// It reads what we wrote, and the other way round.
#[tokio::test]
#[ignore = "needs a container"]
async fn cryptomator_agrees() {
    use sha2::{Digest, Sha256};

    let server = Server::start(&[]).await;
    let top = server.vault().await;
    use_vault(&server, &top).await;
    use_folders(&server, &top).await;
    let folder = server.sshd.files().join("vault");
    let folder = folder.to_str().unwrap();
    cryptomator(&["change", folder, PASSWORD]);
    check_from_cryptomator(&server, &top.join("from cryptomator")).await;

    // Everything that we see there, it sees as well.
    let mut lines = vec!["folder /".to_owned()];
    let mut folders = vec![(top.clone(), String::new())];
    while let Some((folder, shown)) = folders.pop() {
        for entry in server.session.list(&folder).await.unwrap() {
            let path = folder.join(&entry.name);
            let shown = format!("{shown}/{}", String::from_utf8_lossy(&entry.name));
            match entry.metadata.kind {
                EntryKind::Directory => {
                    lines.push(format!("folder {shown}"));
                    folders.push((path, shown));
                }
                EntryKind::Symlink => lines.push(format!("link {shown}")),
                _ => {
                    let data = server.get(&path).await;
                    assert_eq!(entry.metadata.size, Some(data.len() as u64));
                    let hash = data_encoding::HEXLOWER.encode(&Sha256::digest(&data));
                    lines.push(format!("file {shown} {} {hash}", data.len()));
                }
            }
        }
    }
    let mut theirs = cryptomator(&["show", folder, PASSWORD]);
    for line in &mut theirs {
        if line.starts_with("link ") {
            line.truncate(line.find(" -> ").unwrap());
        }
    }
    lines.sort();
    theirs.sort();
    assert_eq!(lines, theirs);
}
