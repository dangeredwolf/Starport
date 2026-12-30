//! What the system does to a drive, and what becomes of it on a real SSH server.
#![cfg(unix)]

#[path = "../../starport-core/tests/common/mod.rs"]
mod common;
#[cfg(target_os = "linux")]
mod linux;
#[path = "../../starport-client/tests/nobody/mod.rs"]
mod nobody;
mod system;

use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use common::{Link, Proxy, Sshd, names, noise};
use nobody::Nobody;
use starport_client::{Address, Client, SshSetup};
use starport_core::{EntryKind, ErrorKind, Expect, RemotePath, Secret, download, upload, vault};
use starport_drive::{Drive, Observer, Pace};
use system::*;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
};

#[derive(Default)]
struct Log(Mutex<Vec<String>>);

impl Log {
    fn has(&self, entry: &str) -> bool {
        self.0.lock().unwrap().iter().any(|other| other == entry)
    }

    fn add(&self, entry: String) {
        self.0.lock().unwrap().push(entry);
    }
}

impl Observer for Log {
    fn folder_changed(&self, folder: &RemotePath) {
        self.add(format!("changed {}", String::from_utf8_lossy(folder.file_name().unwrap())));
    }
    fn moved(&self, from: &RemotePath, to: &RemotePath, _: bool) {
        let name = |path: &RemotePath| {
            String::from_utf8_lossy(path.file_name().unwrap_or_default()).into_owned()
        };
        self.add(format!("moved {} {}", name(from), name(to)));
    }
    fn status_changed(&self) {}
    fn kept_both(&self, _: &RemotePath, copy: &RemotePath) {
        self.add(format!("kept {}", String::from_utf8_lossy(copy.file_name().unwrap())));
    }
    fn ejected(&self) {
        self.add("ejected".into());
    }
}

const PACE: Pace = Pace {
    closed: Duration::from_millis(200),
    empty: Duration::from_millis(400),
    open: Duration::from_secs(30),
    retry: Duration::from_millis(300),
    keep: Duration::from_secs(60),
};

struct Setup {
    server: Sshd,
    proxy: Proxy,
    log: Arc<Log>,
    client: Arc<Client>,
    drive: Drive,
    system: System,
}

impl Setup {
    async fn new(prepare: impl FnOnce(&Path)) -> Self {
        Self::slow(None, PACE, prepare).await
    }

    async fn slow(speed: Option<u64>, pace: Pace, prepare: impl FnOnce(&Path)) -> Self {
        Self::linked(Link { bytes_per_second: speed, ..Link::default() }, pace, prepare).await
    }

    async fn linked(link: Link, pace: Pace, prepare: impl FnOnce(&Path)) -> Self {
        Self::on(Sshd::start("").await, link, pace, prepare).await
    }

    async fn on(server: Sshd, link: Link, pace: Pace, prepare: impl FnOnce(&Path)) -> Self {
        let (proxy, log, client, drive) = set_up(&server, link, pace, prepare).await;
        let system = System::new(&drive).await;
        Self { server, proxy, log, client, drive, system }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.server.files().join(name)
    }

    async fn arrives(&self, name: &str, content: &[u8]) {
        until(name, || fs::read(self.file(name)).is_ok_and(|found| found == content)).await;
    }

    /// What is kept on this computer, by extension.
    fn kept(&self, extension: &str) -> usize {
        let all = names(&self.server.root().join("storage"));
        all.iter().filter(|name| name.ends_with(extension)).count()
    }

    async fn settles(&self) {
        until("all is uploaded", || self.drive.report().files.is_empty()).await;
    }
}

/// Everything but what looks at the drive.
async fn set_up(
    server: &Sshd,
    link: Link,
    pace: Pace,
    prepare: impl FnOnce(&Path),
) -> (Proxy, Arc<Log>, Arc<Client>, Drive) {
    prepare(&server.files());
    let proxy = Proxy::start(server.port, link).await;
    server.introduce(proxy.port);
    let log = Arc::<Log>::default();
    let client = client(server, &proxy);
    let drive = start(server, &client, pace, &log).await.unwrap();
    (proxy, log, client, drive)
}

fn client(server: &Sshd, proxy: &Proxy) -> Arc<Client> {
    let ssh = SshSetup { config_file: server.target(proxy.port, "").config_file, own: None };
    let address = Address::parse("sftp://test").unwrap();
    Arc::new(Client::new(&address, ssh, Arc::new(Nobody)).unwrap())
}

async fn start(
    server: &Sshd,
    client: &Arc<Client>,
    pace: Pace,
    log: &Arc<Log>,
) -> starport_core::Result<Drive> {
    let folder = RemotePath::new(server.files().to_str().unwrap());
    let storage = server.root().join("storage");
    Drive::start(client.clone(), folder, &storage, pace, log.clone()).await
}

async fn until(what: &str, is_true: impl Fn() -> bool) {
    for _ in 0..600 {
        if is_true() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("that never happened: {what}");
}

#[tokio::test]
async fn shows_what_is_on_the_server() {
    let content = noise(5_000_000);
    let setup = Setup::new(|files| {
        fs::create_dir(files.join("folder")).unwrap();
        fs::write(files.join("folder/large"), &content).unwrap();
        fs::write(files.join("empty"), "").unwrap();
        fs::write(files.join(".a.12345678.starport-upload"), "not yet").unwrap();
        fs::set_permissions(files.join("empty"), fs::Permissions::from_mode(0o555)).unwrap();
        for number in 0..60 {
            fs::write(files.join(format!("many {number}")), "x").unwrap();
        }
    })
    .await;
    let (system, root) = (&setup.system, &setup.system.root);
    let names = system.list(root).await;
    assert_eq!(names.len(), 62);
    assert!(names.contains(&"folder".into()) && names.contains(&"many 59".into()));
    let question = Message::default().bytes(root).u64(0).u64(0).u32(512).u32(130);
    assert_eq!(system.call(17, question).await.0, TOO_SMALL);

    let (empty, attributes) = system.find(root, "empty").await.unwrap();
    assert_eq!((attributes.kind, attributes.mode, attributes.size), (1, 0o755, 0));
    assert_eq!(system.read(&empty, 0, 10).await, Ok((vec![], true)));
    let modified = fs::metadata(setup.file("empty")).unwrap().mtime();
    assert_eq!(i64::from(attributes.modified.0), modified);

    let large = system.at("folder/large").await;
    assert_eq!(system.attributes(&large).await.unwrap().size, 5_000_000);
    assert!(system.read_all(&large).await == content);
    assert_eq!(system.read(&large, 4_999_990, 100).await.unwrap().0, content[4_999_990..]);
    assert_eq!(
        system.read(&large, 2_345_678, 1000).await.unwrap().0,
        content[2_345_678..2_346_678]
    );
    assert_eq!(system.read(&large, 5_000_000, 9).await, Ok((vec![], true)));

    assert_eq!(system.find(root, "missing").await.unwrap_err(), MISSING);
    let folder = system.at("folder").await;
    assert_eq!(system.find(&folder, "..").await.unwrap().0, *root);
}

#[tokio::test]
async fn notices_what_others_do() {
    let setup = Setup::new(|files| {
        fs::write(files.join("a"), "one").unwrap();
        fs::create_dir(files.join("folder")).unwrap();
        fs::write(files.join("folder/c"), "").unwrap();
    })
    .await;
    let (system, root) = (&setup.system, &setup.system.root);
    let before = system.attributes(root).await.unwrap();
    assert_eq!(system.list(root).await, ["a", "folder"]);
    let file = system.at("a").await;
    assert_eq!(system.read_all(&file).await, b"one");
    fs::write(setup.file("a"), "three").unwrap();
    fs::write(setup.file("b"), "").unwrap();
    tokio::time::sleep(Duration::from_millis(3200)).await;
    assert_eq!(system.list(root).await, ["a", "b", "folder"]);
    assert_ne!(system.attributes(root).await.unwrap().modified, before.modified);
    assert_eq!(system.attributes(&file).await.unwrap().size, 5);
    assert_eq!(system.read_all(&file).await, b"three");
    fs::remove_file(setup.file("a")).unwrap();
    let folder = system.at("folder").await;
    assert_eq!(system.list(&folder).await, ["c"]);
    fs::remove_dir_all(setup.file("folder")).unwrap();
    tokio::time::sleep(Duration::from_millis(3200)).await;
    let question = || Message::default().bytes(&folder).u64(0).u64(0).u32(512).u32(1024);
    for _ in 0..2 {
        assert_ne!(system.call(17, question()).await.0, 0, "it does not come back");
    }
    assert_eq!(system.list(root).await, ["b"]);
    assert_eq!(system.attributes(&file).await, Err(STALE));
}

#[tokio::test]
async fn hears_of_what_happens_in_our_own_windows() {
    let setup = Setup::new(|files| fs::write(files.join("a"), "").unwrap()).await;
    let (system, root) = (&setup.system, &setup.system.root);
    system.at("a").await;
    let folder = RemotePath::new(setup.server.files().to_str().unwrap());
    setup.client.rename(&folder.join("a"), EntryKind::File, &folder.join("b")).await.unwrap();
    // Without having to wait until the listing is too old.
    assert_eq!(system.find(root, "a").await.unwrap_err(), MISSING);
    system.at("b").await;
}

#[tokio::test]
async fn a_file_that_changes_while_it_is_read_is_never_a_mix() {
    let setup = Setup::new(|files| fs::write(files.join("a"), noise(9_000_000)).unwrap()).await;
    let system = &setup.system;
    let file = system.at("a").await;
    system.read(&file, 0, 1000).await.unwrap();
    let new = vec![7; 8_000_000];
    // Not into the same file, as the server would then really have a mix.
    fs::write(setup.file("b"), &new).unwrap();
    fs::rename(setup.file("b"), setup.file("a")).unwrap();
    let (tail, _) = system.read(&file, 7_000_000, 1000).await.unwrap();
    assert_eq!(tail, new[..1000]);
    assert_eq!(system.attributes(&file).await.unwrap().size, 8_000_000);
}

#[tokio::test]
async fn symlinks_can_be_created_on_the_drive() {
    let setup = Setup::new(|files| fs::write(files.join("file"), "content").unwrap()).await;
    let (system, root) = (&setup.system, &setup.system.root);
    let folder = system.make_folder(root, "sub").await.unwrap();
    let link = system.symlink(&folder, "link", "../file").await.unwrap();
    assert_eq!(fs::read_link(setup.file("sub/link")).unwrap(), Path::new("../file"));
    assert_eq!(system.attributes(&link).await.unwrap().kind, 5);
    assert_eq!(system.target(&link).await, "../file");
    assert_eq!(system.symlink(&folder, "link", "other").await, Err(EXISTS));
    assert_eq!(system.symlink(root, "file", "other").await, Err(EXISTS));
    assert_eq!(system.remove(&folder, "link").await, 0);
    assert_eq!(fs::read(setup.file("file")).unwrap(), b"content");
}

#[tokio::test]
async fn links_lead_to_where_they_do_on_the_server() {
    let setup = Setup::new(|files| {
        fs::create_dir_all(files.join("a/b")).unwrap();
        fs::write(files.join("a/file"), "content").unwrap();
        fs::write(files.parent().unwrap().join("outside"), "other").unwrap();
        symlink("../file", files.join("a/b/inside")).unwrap();
        symlink("../outside", files.join("link")).unwrap();
        symlink("a", files.join("folder")).unwrap();
        symlink("nowhere", files.join("broken")).unwrap();
    })
    .await;
    let (system, root) = (&setup.system, &setup.system.root);
    let link = system.at("a/b/inside").await;
    assert_eq!(system.attributes(&link).await.unwrap().kind, 5);
    assert_eq!(system.target(&link).await, "../../a/file");
    assert_eq!(system.target(&system.at("folder").await).await, "a");
    let outside = system.target(&system.at("link").await).await;
    assert!(outside.starts_with(".server/") && outside.ends_with("/outside"), "{outside}");
    assert_eq!(system.read_all(&system.at(&outside).await).await, b"other");
    let broken = system.target(&system.at("broken").await).await;
    assert_eq!(system.find(root, &broken).await.unwrap_err(), MISSING, "{broken}");
    assert!(!system.list(root).await.contains(&".server".into()));

    assert_eq!(system.remove(root, "folder").await, 0);
    assert!(!setup.file("folder").exists() && setup.file("a/file").exists());
}

#[tokio::test]
async fn is_for_nobody_else() {
    let mut setup = Setup::new(|files| fs::write(files.join("a"), "secret").unwrap()).await;
    let root = setup.system.root.clone();
    let mut wrong = root.clone();
    wrong[3] ^= 1;
    assert_eq!(setup.system.attributes(&wrong).await, Err(STALE));
    assert_eq!(setup.system.attributes(&vec![]).await, Err(STALE));
    setup.system.user += 1;
    assert!(setup.system.ask(1, &Message::default().bytes(&root)).await.is_none());
    setup.system.user = 0;
    assert!(setup.system.ask(1, &Message::default().bytes(&root)).await.is_some());
    let private = fs::metadata(setup.system.socket.parent().unwrap()).unwrap();
    assert_eq!(private.permissions().mode() & 0o777, 0o700);
    let storage = fs::metadata(setup.server.root().join("storage")).unwrap();
    assert_eq!(storage.permissions().mode() & 0o777, 0o700);
}

#[tokio::test]
async fn files_that_are_copied_there_arrive() {
    let setup = Setup::new(|_| {}).await;
    let (system, root) = (&setup.system, &setup.system.root);
    let content = noise(1_000_000);
    let folder = system.make_folder(root, "new").await.unwrap();
    assert!(setup.file("new").is_dir());
    let file = system.save(&folder, "large", &content).await;
    assert!(system.read_all(&file).await == content, "it can be used right away");
    let before = system.attributes(&file).await.unwrap();
    setup.arrives("new/large", &content).await;
    setup.settles().await;
    assert_eq!(system.attributes(&file).await.unwrap(), before, "nobody has touched it");
    assert_eq!(names(&setup.file("new")), ["large"]);

    // The end first, and a program.
    let script = system.create(root, "script", 0o755).await.unwrap();
    assert_eq!(system.write(&script, 5, b"world").await, 0);
    assert_eq!(system.write(&script, 0, b"hello").await, 0);
    system.close(&script).await;
    system.save(root, "empty", b"").await;
    setup.arrives("script", b"helloworld").await;
    setup.arrives("empty", b"").await;
    setup.settles().await;
    assert_eq!(fs::metadata(setup.file("script")).unwrap().mode() & 0o111, 0o111);
    until("others hear of it", || setup.log.has("changed new")).await;

    assert_eq!(system.create(root, "script", 0o644).await, Err(EXISTS));
    assert_eq!(system.make_folder(root, "new").await, Err(EXISTS));
    assert_eq!(system.create_any(root, "script").await, 0);
    assert_eq!(system.create_any(root, "new").await, IS_FOLDER);
    let all = tokio::join!(
        system.create(root, "one", 0o644),
        system.create(root, "one", 0o644),
        system.create(root, "one", 0o644),
        system.create(root, "one", 0o644)
    );
    let created = [all.0, all.1, all.2, all.3].iter().filter(|one| one.is_ok()).count();
    assert_eq!(created, 1, "only one of them was first");
}

#[tokio::test]
async fn what_is_secret_stays_secret() {
    let setup = Setup::new(|_| {}).await;
    let (system, root) = (&setup.system, &setup.system.root);
    let key = system.create(root, "key", 0o600).await.unwrap();
    assert_eq!(system.write(&key, 0, b"secret").await, 0);
    system.close(&key).await;
    setup.arrives("key", b"secret").await;
    setup.settles().await;
    assert_eq!(fs::metadata(setup.file("key")).unwrap().mode() & 0o777, 0o600);
    assert_eq!(system.change(&key, Some(0o640), None).await, 0);
    assert_eq!(fs::metadata(setup.file("key")).unwrap().mode() & 0o777, 0o640);
    assert_eq!(system.attributes(&key).await.unwrap().mode, 0o640);
    assert_eq!(setup.kept(".part"), 0);
}

#[tokio::test]
async fn what_cannot_be_secret_is_not_uploaded() {
    let server = Sshd::start("ForceCommand internal-sftp -P setstat,fsetstat").await;
    let setup = Setup::on(server, Link::default(), PACE, |_| {}).await;
    let (system, root) = (&setup.system, &setup.system.root);
    let key = system.create(root, "key", 0o600).await.unwrap();
    assert_eq!(system.write(&key, 0, b"secret").await, 0);
    system.close(&key).await;
    until("it is refused", || setup.drive.report().files.iter().any(|file| file.problem.is_some()))
        .await;
    let folder = Message::default().bytes(root).bytes(b"private").changes(Some(0o700), None);
    assert_eq!(system.call(9, folder).await.0, REFUSED);
    assert_eq!(system.find(root, "private").await.unwrap_err(), MISSING);
    assert_eq!(names(&setup.server.files()), [""; 0], "not even something empty");
    assert_eq!(system.read_all(&key).await, b"secret", "still here");
}

#[tokio::test]
async fn what_is_secret_stays_secret_when_the_connection_is_lost() {
    let delay = Duration::from_millis(100);
    let setup = Setup::linked(Link { delay, ..Link::default() }, PACE, |_| {}).await;
    let (system, root) = (&setup.system, &setup.system.root);
    let key = system.create(root, "key", 0o600).await.unwrap();
    assert_eq!(system.write(&key, 0, b"secret").await, 0);
    system.close(&key).await;
    until("it is created", || setup.file("key").exists()).await;
    // About when its permissions are changed.
    tokio::time::sleep(delay * 7 / 2).await;
    setup.proxy.cut();
    setup.arrives("key", b"secret").await;
    setup.settles().await;
    assert_eq!(names(&setup.server.files()), ["key"], "nothing but the file");
    assert_eq!(fs::metadata(setup.file("key")).unwrap().mode() & 0o777, 0o600);
}

/// Secret files are created before there is anything in them, which others could mistake for theirs.
#[tokio::test]
async fn what_is_secret_can_change_while_it_is_created() {
    let link = Link { delay: Duration::from_millis(30), ..Link::default() };
    let setup = Setup::linked(link, PACE, |_| {}).await;
    let (system, root) = (&setup.system, &setup.system.root);
    let mode = |name: &str| fs::metadata(setup.file(name)).unwrap().mode() & 0o777;

    let key = system.create(root, "key", 0o600).await.unwrap();
    assert_eq!(system.write(&key, 0, b"secret").await, 0);
    system.close(&key).await;
    until("it is created", || setup.file("key").exists()).await;
    assert_eq!(system.write(&key, 0, b"public").await, 0);
    system.close(&key).await;
    setup.arrives("key", b"public").await;
    setup.settles().await;
    assert_eq!(names(&setup.server.files()), ["key"], "nothing but the file");
    assert_eq!(mode("key"), 0o600);

    let other = system.create(root, "other", 0o600).await.unwrap();
    assert_eq!(system.write(&other, 0, b"secret").await, 0);
    system.close(&other).await;
    until("it is created", || setup.file("other").exists()).await;
    assert_eq!(system.rename((root, "other"), (root, "moved")).await, 0);
    setup.arrives("moved", b"secret").await;
    setup.settles().await;
    assert_eq!(names(&setup.server.files()), ["key", "moved"], "nothing but the files");
    assert_eq!(mode("moved"), 0o600);
}

#[tokio::test]
async fn changing_a_part_keeps_the_rest() {
    let content = noise(3_000_000);
    let setup = Setup::new(|files| {
        fs::write(files.join("a"), &content).unwrap();
        fs::write(files.join("b"), "something long").unwrap();
        fs::set_permissions(files.join("a"), fs::Permissions::from_mode(0o640)).unwrap();
    })
    .await;
    let system = &setup.system;
    let file = system.at("a").await;
    assert_eq!(system.write(&file, 1_000_000, b"changed").await, 0);
    system.close(&file).await;
    let mut expected = content.clone();
    expected[1_000_000..1_000_007].copy_from_slice(b"changed");
    setup.arrives("a", &expected).await;
    assert_eq!(fs::metadata(setup.file("a")).unwrap().mode() & 0o777, 0o640);

    // Again, and shorter.
    assert_eq!(system.change(&file, None, Some(10)).await, 0);
    system.close(&file).await;
    setup.arrives("a", &expected[..10]).await;

    // Most apps empty a file before they write it.
    let file = system.at("b").await;
    assert_eq!(system.change(&file, None, Some(0)).await, 0);
    assert_eq!(system.write(&file, 0, b"short").await, 0);
    system.close(&file).await;
    setup.arrives("b", b"short").await;
    setup.settles().await;
    assert!(names(&setup.server.files()) == ["a", "b"]);
}

#[tokio::test]
async fn saving_like_most_apps_do_leaves_nothing_behind() {
    let setup = Setup::new(|files| {
        fs::write(files.join("a.txt"), "old").unwrap();
        fs::set_permissions(files.join("a.txt"), fs::Permissions::from_mode(0o640)).unwrap();
    })
    .await;
    let (system, root) = (&setup.system, &setup.system.root);
    // The new one is written elsewhere, then replaces the old one.
    let temporary = system.make_folder(root, ".TemporaryItems").await.unwrap();
    let temporary = system.make_folder(&temporary, "x").await.unwrap();
    system.save(&temporary, "a.txt", b"new").await;
    assert_eq!(system.rename((&temporary, "a.txt"), (root, "a.txt")).await, 0);
    assert_eq!(system.read_all(&system.at("a.txt").await).await, b"new");
    setup.arrives("a.txt", b"new").await;
    setup.settles().await;
    assert_eq!(fs::metadata(setup.file("a.txt")).unwrap().mode() & 0o777, 0o640);

    // Or the old one is moved out of the way first.
    system.save(&temporary, "new", b"newer").await;
    assert_eq!(system.rename((root, "a.txt"), (&temporary, "old")).await, 0);
    assert_eq!(system.find(root, "a.txt").await.unwrap_err(), MISSING);
    let old = system.find(&temporary, "old").await.unwrap().0;
    assert_eq!(system.read_all(&old).await, b"new");
    assert_eq!(system.rename((&temporary, "new"), (root, "a.txt")).await, 0);
    assert_eq!(system.remove(&temporary, "old").await, 0);
    setup.arrives("a.txt", b"newer").await;
    setup.settles().await;
    assert_eq!(names(&setup.server.files()), ["a.txt"]);

    // Or the old one is replaced where it was moved to.
    system.save(&temporary, "new", b"never mind").await;
    assert_eq!(system.rename((root, "a.txt"), (&temporary, "old")).await, 0);
    assert_eq!(system.rename((&temporary, "new"), (&temporary, "old")).await, 0);
    let old = system.find(&temporary, "old").await.unwrap().0;
    assert_eq!(system.read_all(&old).await, b"never mind");
    assert_eq!(system.remove(&temporary, "old").await, 0);
    assert!(names(&setup.server.files()).is_empty(), "not even a backup");
    system.save(root, "a.txt", b"newer").await;
    setup.arrives("a.txt", b"newer").await;
    setup.settles().await;

    // Or it goes next to it, and is quickly renamed.
    system.save(root, "a.txt.sb-1", b"newest").await;
    assert_eq!(system.rename((root, "a.txt.sb-1"), (root, "a.txt")).await, 0);
    setup.arrives("a.txt", b"newest").await;
    setup.settles().await;
    assert_eq!(names(&setup.server.files()), ["a.txt"]);
}

#[tokio::test]
async fn what_only_macs_need_stays_here() {
    let setup = Setup::new(|files| fs::create_dir(files.join("a")).unwrap()).await;
    let (system, root) = (&setup.system, &setup.system.root);
    let folder = system.at("a").await;
    system.save(&folder, ".DS_Store", b"windows").await;
    system.save(&folder, "._file", b"tags").await;
    system.save(&folder, "file", b"content").await;
    setup.arrives("a/file", b"content").await;
    setup.settles().await;
    assert_eq!(system.list(&folder).await, [".DS_Store", "file"], "one is about another");
    system.find(&folder, "._file").await.unwrap();
    assert_eq!(names(&setup.file("a")), ["file"]);
    assert_eq!(system.make_folder(root, ".Trashes").await, Err(REFUSED));

    // Folders are moved along with it, and only empty ones can be deleted.
    assert_eq!(system.rename((root, "a"), (root, "b")).await, 0);
    assert_eq!(system.read_all(&system.at("b/.DS_Store").await).await, b"windows");
    assert_eq!(system.remove(&folder, "file").await, 0);
    assert_eq!(system.remove_folder(root, "b").await, NOT_EMPTY);
    assert_eq!(system.remove(&folder, ".DS_Store").await, 0);
    assert_eq!(system.remove(&folder, "._file").await, 0);
    assert_eq!(system.remove_folder(root, "b").await, 0);
    assert!(names(&setup.server.files()).is_empty());
}

#[tokio::test]
async fn a_folder_that_was_put_together_elsewhere_arrives_as_a_whole() {
    let setup = Setup::new(|files| {
        fs::create_dir(files.join("doc.pages")).unwrap();
        fs::write(files.join("doc.pages/old"), "old").unwrap();
    })
    .await;
    let (system, root) = (&setup.system, &setup.system.root);
    let temporary = system.make_folder(root, ".TemporaryItems").await.unwrap();
    let new = system.make_folder(&temporary, "doc.pages").await.unwrap();
    let inner = system.make_folder(&new, "inner").await.unwrap();
    system.save(&inner, "part", b"new").await;
    assert_eq!(system.rename((root, "doc.pages"), (&temporary, "backup")).await, 0);
    let old = system.find(&temporary, "backup").await.unwrap().0;
    assert_eq!(system.list(&old).await, ["old"]);
    assert_eq!(system.rename((&temporary, "doc.pages"), (root, "doc.pages")).await, 0);
    setup.arrives("doc.pages/inner/part", b"new").await;
    assert_eq!(system.remove(&old, "old").await, 0);
    assert_eq!(system.remove_folder(&temporary, "backup").await, 0);
    assert_eq!(system.list(root).await, [".TemporaryItems", "doc.pages"]);
    assert_eq!(names(&setup.server.files()), ["doc.pages"]);
    assert_eq!(names(&setup.file("doc.pages")), ["inner"]);
}

#[tokio::test]
async fn things_can_be_moved_and_deleted_while_they_are_on_their_way() {
    let pace = Pace { closed: Duration::from_secs(2), ..PACE };
    let setup = Setup::slow(Some(2_000_000), pace, |files| {
        fs::create_dir(files.join("a")).unwrap();
        fs::create_dir(files.join("scratch")).unwrap();
        fs::write(files.join("a/before"), "x").unwrap();
    })
    .await;
    let (system, root) = (&setup.system, &setup.system.root);
    let folder = system.at("a").await;
    let file = system.save(&folder, "file", b"moved").await;
    assert_eq!(system.rename((root, "a"), (root, "b")).await, 0);
    assert_eq!(system.rename((&folder, "file"), (root, "file")).await, 0);
    let changed = system.at("b/before").await;
    assert_eq!(system.write(&changed, 1, b"y").await, 0);
    system.close(&changed).await;
    assert_eq!(system.rename((&folder, "before"), (root, "after")).await, 0);
    assert_eq!(system.read_all(&file).await, b"moved");

    let content = noise(6_000_000);
    let scratch = system.at("scratch").await;
    system.save(&scratch, "large", &content).await;
    let is_uploading = || setup.drive.report().files.iter().any(|file| file.is_uploading);
    until("it is being uploaded", || is_uploading() && setup.drive.report().bytes_done > 100_000)
        .await;
    assert_eq!(system.remove(&scratch, "large").await, 0);
    // Like rm -r, remove the parent immediately, even if the upload was interrupted.
    assert_eq!(system.remove_folder(root, "scratch").await, 0);
    setup.arrives("file", b"moved").await;
    setup.arrives("after", b"xy").await;
    setup.settles().await;
    until("nothing else is left", || names(&setup.server.files()) == ["after", "b", "file"]).await;
    assert_eq!(system.list(root).await, ["after", "b", "file"]);
    until("others hear of it", || setup.log.has("moved a b")).await;
}

#[tokio::test]
async fn a_folder_is_not_lost_to_one_that_cannot_take_its_place() {
    let mode = |path: &Path, mode| fs::set_permissions(path, fs::Permissions::from_mode(mode));
    let setup = Setup::new(|files| {
        fs::create_dir_all(files.join("fixed/a")).unwrap();
        fs::write(files.join("fixed/a/file"), "x").unwrap();
        fs::create_dir(files.join("b")).unwrap();
        mode(&files.join("b"), 0o750).unwrap();
        // Nothing can be taken out of there.
        mode(&files.join("fixed"), 0o555).unwrap();
    })
    .await;
    let (system, root) = (&setup.system, &setup.system.root);
    let fixed = system.at("fixed").await;
    system.at("b").await;
    assert_ne!(system.rename((&fixed, "a"), (root, "b")).await, 0);
    assert_eq!(names(&setup.server.files()), ["b", "fixed"]);
    assert_eq!(fs::metadata(setup.file("b")).unwrap().mode() & 0o777, 0o750);
    assert_eq!(system.list(root).await, ["b", "fixed"]);
    assert_eq!(system.list(&fixed).await, ["a"]);

    // It still works once that is possible.
    mode(&setup.file("fixed"), 0o755).unwrap();
    assert_eq!(system.rename((&fixed, "a"), (root, "b")).await, 0);
    assert_eq!(names(&setup.file("b")), ["file"]);
    assert!(names(&setup.file("fixed")).is_empty());
    assert_eq!(system.list(root).await, ["b", "fixed"]);
}

#[tokio::test]
async fn nobody_loses_work_if_somebody_else_was_faster() {
    let setup = Setup::new(|files| {
        fs::write(files.join("a.txt"), "old").unwrap();
        fs::write(files.join("b"), "old").unwrap();
    })
    .await;
    let (system, root) = (&setup.system, &setup.system.root);
    let file = system.at("a.txt").await;
    assert_eq!(system.write(&file, 0, b"mine").await, 0);
    fs::write(setup.file("a.txt"), "theirs, which is longer").unwrap();
    system.close(&file).await;
    until("both are there", || names(&setup.server.files()).len() == 3).await;
    setup.settles().await;
    assert_eq!(fs::read(setup.file("a.txt")).unwrap(), b"theirs, which is longer");
    let all = names(&setup.server.files());
    let copy = all.iter().find(|name| *name != "a.txt" && *name != "b").unwrap();
    assert_eq!(fs::read(setup.file(copy)).unwrap(), b"mine");
    assert!(setup.log.has(&format!("kept {copy}")));
    assert_eq!(system.read_all(&file).await, b"theirs, which is longer");
    assert_eq!(system.list(root).await.len(), 3);

    // Deleting something is not a version of it.
    let file = system.at("b").await;
    assert_eq!(system.write(&file, 0, b"new").await, 0);
    fs::remove_file(setup.file("b")).unwrap();
    system.close(&file).await;
    setup.arrives("b", b"new").await;
    setup.settles().await;
}

#[tokio::test]
async fn writing_during_an_upload_starts_over() {
    let setup = Setup::slow(Some(2_000_000), PACE, |_| {}).await;
    let (system, root) = (&setup.system, &setup.system.root);
    let mut content = noise(4_000_000);
    let file = system.save(root, "a", &content).await;
    until("it is being uploaded", || setup.drive.report().bytes_done > 1_000_000).await;
    assert_eq!(system.write(&file, 0, b"later").await, 0);
    system.close(&file).await;
    content[..5].copy_from_slice(b"later");
    setup.arrives("a", &content).await;
    setup.settles().await;
    // The file is still here, so this does not have to download it.
    let started = std::time::Instant::now();
    assert_eq!(system.write(&file, 100, b"again").await, 0);
    assert!(started.elapsed() < Duration::from_secs(1));
    system.close(&file).await;
    content[100..105].copy_from_slice(b"again");
    setup.arrives("a", &content).await;
    setup.settles().await;
    assert_eq!(names(&setup.server.files()), ["a"], "nothing but the file");
}

#[tokio::test]
async fn the_user_decides_about_what_the_server_refuses() {
    let setup = Setup::new(|files| {
        fs::create_dir(files.join("a")).unwrap();
        fs::set_permissions(files.join("a"), fs::Permissions::from_mode(0o555)).unwrap();
    })
    .await;
    let (system, root) = (&setup.system, &setup.system.root);
    let folder = system.at("a").await;
    assert_eq!(system.make_folder(&folder, "x").await, Err(REFUSED));
    system.save(&folder, "b", b"work").await;
    system.save(&folder, "c", b"more work").await;
    let stuck = || setup.drive.report().files.iter().filter(|file| file.is_stuck).count();
    until("both are refused", || stuck() == 2).await;
    let files = setup.drive.report().files;
    assert_eq!(files[0].path.file_name(), Some(&b"b"[..]));
    assert_eq!(setup.drive.report().bytes, 0, "nothing is on its way");
    assert_eq!(files[0].problem.as_ref().unwrap().kind, ErrorKind::PermissionDenied);
    let copy = setup.server.root().join("copy");
    setup.drive.export(files[0].id, &copy).unwrap();
    assert_eq!(fs::read(copy).unwrap(), b"work");
    setup.drive.discard(files[0].id).await.unwrap();
    assert_eq!(system.list(&folder).await, ["c"]);
    fs::set_permissions(setup.file("a"), fs::Permissions::from_mode(0o755)).unwrap();
    setup.drive.retry(false);
    assert_eq!(stuck(), 1);
    setup.drive.retry(true);
    setup.arrives("a/c", b"more work").await;
    setup.settles().await;
    assert_eq!(system.list(root).await, ["a"]);
}

#[tokio::test]
async fn files_that_are_created_while_their_folder_is_moved_go_with_it() {
    let link = Link { delay: Duration::from_millis(30), ..Link::default() };
    let pace = Pace { closed: Duration::ZERO, ..PACE };
    let setup = Setup::linked(link, pace, |files| {
        fs::create_dir(files.join("a")).unwrap();
        fs::write(files.join("a/old"), "old").unwrap();
    })
    .await;
    let (system, root) = (&setup.system, &setup.system.root);
    let folder = system.at("a").await;
    system.list(&folder).await;
    let create = async {
        for number in 0..40 {
            system.save(&folder, &format!("new {number}"), b"x").await;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let old = system.find(&folder, "old").await.unwrap().0;
        assert_eq!(system.change(&old, None, Some(1)).await, 0);
        system.close(&old).await;
    };
    let rename = async {
        for (from, to) in [("a", "b"), ("b", "c"), ("c", "d")] {
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(system.rename((root, from), (root, to)).await, 0);
        }
    };
    tokio::join!(create, rename);
    setup.arrives("d/old", b"o").await;
    setup.settles().await;
    assert_eq!(names(&setup.server.files()), ["d"]);
    let arrived = names(&setup.file("d"));
    assert_eq!(arrived.len(), 41, "{arrived:?}");
    assert_eq!(setup.kept(".json"), 0);
}

/// Files are downloaded by name, and another one may have that name by the time the connection is back.
#[tokio::test]
async fn files_that_trade_places_while_they_are_fetched_are_not_mixed_up() {
    let (one, two) = (noise(3_000_000), vec![7; 2_000_000]);
    let setup = Setup::slow(Some(2_000_000), PACE, |files| {
        fs::write(files.join("a"), &one).unwrap();
        fs::write(files.join("c"), &two).unwrap();
    })
    .await;
    let (system, root) = (&setup.system, &setup.system.root);
    let file = system.at("a").await;
    let write = async {
        assert_eq!(system.write(&file, 0, b"changed").await, 0);
        system.close(&file).await;
    };
    let trade = async {
        // Not just when it is about to be, as the server would then look for it under its new name.
        let storage = setup.server.root().join("storage");
        let has_begun = |name: &String| {
            name.ends_with("starport-part")
                && fs::metadata(storage.join(name)).is_ok_and(|part| part.len() > 0)
        };
        until("it is being fetched", || names(&storage).iter().any(has_begun)).await;
        assert_eq!(system.rename((root, "a"), (root, "b")).await, 0);
        assert_eq!(system.rename((root, "c"), (root, "a")).await, 0);
        assert_eq!(setup.kept("starport-part"), 1, "it is still being fetched");
        setup.proxy.cut();
    };
    tokio::join!(write, trade);
    let mut expected = one.clone();
    expected[..7].copy_from_slice(b"changed");
    setup.settles().await;
    assert!(fs::read(setup.file("b")).unwrap() == expected);
    assert!(fs::read(setup.file("a")).unwrap() == two);
    assert_eq!(names(&setup.server.files()), ["a", "b"], "nobody else has changed anything");
    assert_eq!(setup.kept(".data"), 1, "nothing but the one that is still of use");
}

#[tokio::test]
async fn what_is_moved_away_does_not_come_back() {
    let pace = Pace { closed: Duration::from_secs(60), ..PACE };
    let setup = Setup::slow(None, pace, |_| {}).await;
    let (system, root) = (&setup.system, &setup.system.root);
    let temporary = system.make_folder(root, ".TemporaryItems").await.unwrap();
    system.save(root, "a", b"never mind").await;
    assert_eq!(setup.kept(".json"), 1);
    assert_eq!(system.rename((root, "a"), (&temporary, "a")).await, 0);
    assert_eq!(setup.kept(".json"), 0);
    let Setup { server, proxy, log, drive, .. } = setup;
    drop(drive);
    let drive = start(&server, &client(&server, &proxy), PACE, &log).await.unwrap();
    drive.finish().await;
    assert!(names(&server.files()).is_empty());
}

#[tokio::test]
async fn shows_everything_on_the_server() {
    let setup = Setup::new(|files| fs::write(files.join("a"), "x").unwrap()).await;
    let top = starport_drive::top_folder(&setup.client, "").await.unwrap();
    assert_eq!(top, "/".into());
    let storage = setup.server.root().join("other");
    let drive = Drive::start(setup.client.clone(), top, &storage, PACE, setup.log.clone());
    let drive = drive.await.unwrap();
    let system = System::new(&drive).await;
    assert!(system.list(&system.root).await.contains(&"usr".into()));
    let folder = setup.server.files().canonicalize().unwrap();
    let folder = system.at(folder.to_str().unwrap().trim_start_matches('/')).await;
    assert_eq!(system.list(&folder).await, ["a"]);
    system.save(&folder, "b", b"new").await;
    setup.arrives("b", b"new").await;
}

#[tokio::test]
async fn begins_where_the_user_wants() {
    let setup = Setup::new(|files| fs::create_dir(files.join("a")).unwrap()).await;
    let top = async |start: &str| starport_drive::top_folder(&setup.client, start).await.unwrap();
    let home = setup.client.home().await.unwrap();
    assert_eq!(top("some/folder/").await, home.join("some/folder"));
    // Whether it is there or not. It is not for us to show something else instead.
    assert_eq!(top("/nowhere").await, "/nowhere".into());

    let chosen = top(setup.file("a").to_str().unwrap()).await;
    let storage = setup.server.root().join("other");
    fs::create_dir(&storage).unwrap();
    // Left there when the drive began somewhere else.
    let path = setup.file("b").to_str().unwrap().as_bytes().to_vec();
    let record = format!(r#"{{"path":{path:?},"base":null,"mode":null}}"#);
    fs::write(storage.join("00000000000000aa.data"), "left").unwrap();
    fs::write(storage.join("00000000000000aa.json"), record).unwrap();
    let drive = Drive::start(setup.client.clone(), chosen, &storage, PACE, setup.log.clone());
    let drive = drive.await.unwrap();
    setup.arrives("b", b"left").await;
    let system = System::new(&drive).await;
    assert!(system.list(&system.root).await.is_empty());
    system.save(&system.root, "c", b"new").await;
    setup.arrives("a/c", b"new").await;
}

#[tokio::test]
async fn files_are_emptied_no_matter_how_long_it_takes() {
    let link = Link { delay: Duration::from_millis(300), ..Link::default() };
    let setup = Setup::linked(link, PACE, |files| fs::write(files.join("a"), "old").unwrap()).await;
    let system = &setup.system;
    let file = system.at("a").await;
    // Connecting again takes longer than the system waits.
    setup.proxy.cut();
    let question = Message::default().bytes(&file).changes(None, Some(0)).u32(0);
    let first = system.ask(2, &question).await.unwrap().u32();
    assert_eq!(first, LATER, "this is about coming back for the answer");
    // Even if that is late, and it has long been done.
    until("the server is going to hear of it", || setup.drive.report().files.len() == 1).await;
    assert_eq!(system.change(&file, None, Some(0)).await, 0);
}

#[tokio::test]
async fn survives_when_the_connection_does_not() {
    let content = noise(4_000_000);
    let setup = Setup::slow(Some(4_000_000), PACE, |files| {
        fs::write(files.join("a"), &content).unwrap();
    })
    .await;
    let (system, root) = (&setup.system, &setup.system.root);
    let file = system.at("a").await;
    system.read(&file, 0, 1000).await.unwrap();
    setup.proxy.cut();
    assert!(system.read_all(&file).await == content);
    let new = noise(3_000_000);
    system.save(root, "b", &new).await;
    until("it is being uploaded", || setup.drive.report().bytes_done > 500_000).await;
    setup.proxy.cut();
    setup.arrives("b", &new).await;
    setup.settles().await;
    assert_eq!(names(&setup.server.files()), ["a", "b"]);
}

#[tokio::test]
async fn whatever_was_not_uploaded_is_when_starport_is_back() {
    let pace = Pace { closed: Duration::from_secs(60), ..PACE };
    let setup = Setup::slow(None, pace, |files| fs::write(files.join("a"), "old").unwrap()).await;
    let (system, root) = (&setup.system, &setup.system.root);
    let file = system.at("a").await;
    assert_eq!(system.write(&file, 0, b"new").await, 0);
    system.close(&file).await;
    // Not even closed.
    let open = system.create(root, "b", 0o644).await.unwrap();
    assert_eq!(system.write(&open, 0, b"half").await, 0);
    system.save(root, ".DS_Store", b"x").await;
    let again = start(&setup.server, &setup.client, PACE, &setup.log).await;
    assert_eq!(again.err().unwrap().kind, ErrorKind::AlreadyExists, "one at a time");
    assert_eq!(setup.drive.report().files.len(), 2);

    let Setup { server, proxy, log, drive, .. } = setup;
    drop(drive);
    assert_eq!(fs::read(server.files().join("a")).unwrap(), b"old");
    let drive = start(&server, &client(&server, &proxy), PACE, &log).await.unwrap();
    let system = System::new(&drive).await;
    assert_eq!(system.read_all(&system.at("a").await).await, b"new");
    drive.finish().await;
    assert_eq!(fs::read(server.files().join("a")).unwrap(), b"new");
    assert_eq!(fs::read(server.files().join("b")).unwrap(), b"half");
    assert_eq!(names(&server.files()), ["a", "b"]);
}

/// Nobody looks at any files there, as the system would ask the user whether that is all right.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn the_system_accepts_it() {
    let setup = Setup::new(|files| fs::write(files.join("a"), "x").unwrap()).await;
    let mounted = |place: &Path| {
        let output = std::process::Command::new("/sbin/mount").output().unwrap();
        String::from_utf8_lossy(&output.stdout).contains(&format!(" on {} (nfs", place.display()))
    };
    // Finder shows both the folder and where it comes from.
    let is_named = |place: &Path| {
        let output = std::process::Command::new("/sbin/mount").output().unwrap();
        let name = place.file_name().unwrap().to_str().unwrap();
        // macOS prefixes the export with the local socket address.
        let line = format!(">:/{name} on {} (nfs", place.display());
        String::from_utf8_lossy(&output.stdout).lines().any(|other| other.contains(&line))
    };
    let folder = setup.server.root().join("volumes");
    // There may be a link on the way, as with `/tmp`.
    std::os::unix::fs::symlink(&folder, setup.server.root().join("link")).unwrap();
    let claim = starport_drive::claim_mounts(&folder).unwrap();
    assert!(claim.is_some() && starport_drive::claim_mounts(&folder).unwrap().is_none());
    let place =
        setup.drive.mount(&setup.server.root().join("link"), "My: Server", false).await.unwrap();
    assert_eq!(place, folder.join("My- Server"));
    assert!(mounted(&place) && is_named(&place));
    setup.drive.unmount(false).await.unwrap();
    assert!(!mounted(&place) && !place.exists() && setup.drive.mounted().is_none());

    // Two servers by the same name, at the same time.
    let (client, storage) = (setup.client.clone(), setup.server.root().join("other"));
    let files = RemotePath::new(setup.server.files().to_str().unwrap());
    let other = Drive::start(client, files, &storage, PACE, setup.log.clone()).await.unwrap();
    let (one, two) = tokio::join!(
        setup.drive.mount(&folder, "Same", false),
        other.mount(&folder, "Same", false)
    );
    let (one, two) = (one.unwrap(), two.unwrap());
    assert!(one != two && is_named(&one) && is_named(&two));
    other.unmount(false).await.unwrap();
    setup.drive.unmount(false).await.unwrap();

    // As if Starport had crashed: nobody answers any more, and the next one cleans up.
    let place = setup.drive.mount(&folder, "My Server", false).await.unwrap();
    setup.drive.close();
    drop(claim);
    let started = std::time::Instant::now();
    assert!(starport_drive::claim_mounts(&folder).unwrap().is_some());
    assert!(!mounted(&place) && !place.exists());
    assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
}

/// Run it with `--ignored`. macOS then asks whether the terminal may look at files on network volumes.
#[cfg(target_os = "macos")]
#[ignore = "somebody has to allow it"]
#[tokio::test(flavor = "multi_thread")]
async fn ordinary_tools_can_use_it() {
    let (large, local_large) = (noise(20_000_000), noise(20_000_000));
    let setup = Setup::new(|files| {
        fs::create_dir_all(files.join("site/img")).unwrap();
        fs::write(files.join("site/index.html"), "<h1>hello</h1>\n").unwrap();
        fs::write(files.join("large"), &large).unwrap();
        symlink("site/index.html", files.join("link")).unwrap();
        symlink("/etc/hosts", files.join("hosts")).unwrap();
    })
    .await;
    let local = setup.server.root().join("local");
    fs::create_dir_all(local.join("tree/deep/er")).unwrap();
    for number in 0..150 {
        fs::write(local.join(format!("tree/deep/{number}.txt")), number.to_string()).unwrap();
    }
    fs::write(local.join("tree/deep/er/run.sh"), "#!/bin/sh\necho ran\n").unwrap();
    fs::set_permissions(local.join("tree/deep/er/run.sh"), fs::Permissions::from_mode(0o755))
        .unwrap();
    let place = setup.drive.mount(&setup.server.root().join("v"), "Mac", false).await.unwrap();
    let (at, folder) = (place.clone(), local.clone());
    let run = async move |script: &str| {
        let started = std::time::Instant::now();
        let mut command = tokio::process::Command::new("/bin/bash");
        command.args(["-euo", "pipefail", "-c", script]).current_dir(&at);
        let output = command.env("L", &local).kill_on_drop(true).output();
        let output =
            tokio::time::timeout(Duration::from_secs(60), output).await.expect(script).unwrap();
        let errors = [&output.stderr[..], &output.stdout[..]].concat();
        let errors = String::from_utf8_lossy(&errors[..errors.len().min(400)]).into_owned();
        println!("{:>8.2?}  {script}", started.elapsed());
        assert!(output.status.success(), "{script}: {errors}");
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    };
    // Whatever happens, it must not stay there.
    let work = async move {
        assert_eq!(run("ls").await, "hosts\nlarge\nlink\nsite");
        assert_eq!(run("cat link; head -c 4 hosts | wc -c | tr -d ' '").await, "<h1>hello</h1>\n4");
        run("cp large $L/large").await;
        assert!(fs::read(folder.join("large")).unwrap() == local_large);
        run("cp -Rp $L/tree tree").await;
        run("diff -r -x '._*' $L/tree tree").await;
        assert_eq!(run("tree/deep/er/run.sh").await, "ran");
        run("ditto $L/large copy && cmp $L/large copy").await;
        run("echo more >> site/index.html && sed -i '' s/hello/bye/ site/index.html").await;
        run("mkdir new && mv tree/deep/1.txt new/one.txt && mv new newer").await;
        // How apps written for the Mac save.
        run("osascript -l JavaScript -e \"ObjC.import('Foundation'); const ok = \\$('safe').\
             writeToFileAtomicallyEncodingError('$PWD/site/index.html', true, 4, null); if (!ok) throw 1\"")
        .await;
        assert_eq!(run("cat site/index.html").await, "safe");
        run("python3 -c \"import os; f=open('large','r+b'); f.seek(7_000_000); f.write(b'patched'); f.close()\"")
            .await;
        run("rm link && rm -r tree").await;
        run("ln -s large link && cmp large link && rm link").await;
        run("xattr -w user.test value newer/one.txt && xattr -p user.test newer/one.txt").await;
        run("ls -la newer site; df -h . | tail -1").await
    };
    let result = tokio::time::timeout(Duration::from_secs(100), tokio::spawn(work)).await;
    println!("{result:?}");
    setup.drive.unmount(true).await.unwrap();
    result.expect("in time").unwrap();
    setup.drive.finish().await;
    assert_eq!(names(&setup.server.files()), ["copy", "hosts", "large", "newer", "site"]);
    assert_eq!(fs::read(setup.file("site/index.html")).unwrap(), b"safe");
    assert_eq!(fs::read(setup.file("newer/one.txt")).unwrap(), b"1");
    assert_eq!(names(&setup.file("newer")), ["one.txt"]);
    let mut patched = large;
    patched[7_000_000..7_000_007].copy_from_slice(b"patched");
    assert!(fs::read(setup.file("large")).unwrap() == patched);
}

#[tokio::test]
async fn letters_can_be_written_in_several_ways() {
    let setup = Setup::new(|files| fs::write(files.join("o\u{308}"), "x").unwrap()).await;
    let (system, root) = (&setup.system, &setup.system.root);
    let file = system.find(root, "ö").await.unwrap().0;
    assert_eq!(system.read_all(&file).await, b"x");
    assert_eq!(system.create(root, "ö", 0o644).await, Err(EXISTS));
    assert_eq!(system.remove(root, "ö").await, 0);
    assert!(names(&setup.server.files()).is_empty());
}

#[tokio::test]
async fn whoever_never_listens_is_not_heard_forever() {
    let setup = Setup::new(|files| fs::write(files.join("a"), "x").unwrap()).await;
    let mut stream = UnixStream::connect(&setup.system.socket).await.unwrap();
    // Asks for nothing, and does not say who it is.
    let mut question = Vec::new();
    for number in [1 << 31 | 40, 7, 0, 2, 100_003, 3, 0, 0, 0, 0, 0_u32] {
        question.extend(number.to_be_bytes());
    }
    let many = question.repeat(10_000);
    let mut sent = 0;
    // How much fits on the way there depends on the system.
    while let Ok(written) =
        tokio::time::timeout(Duration::from_secs(1), stream.write(&many[sent % question.len()..]))
            .await
    {
        sent += written.unwrap();
        assert!(sent < 200 * many.len(), "all was read");
    }
    // Others do not notice.
    let file = setup.system.at("a").await;
    assert_eq!(setup.system.read_all(&file).await, b"x");
    // It goes on once there is room again. Every answer is as long as this.
    let mut answers = vec![0; 28 * (sent / question.len())];
    let read = tokio::time::timeout(Duration::from_secs(20), stream.read_exact(&mut answers));
    read.await.expect("it is stuck").unwrap();
    assert!(answers.chunks(28).all(|answer| answer == &answers[..28]));
}

#[tokio::test]
async fn vaults_are_there_while_they_are_open() {
    let mut contents = RemotePath::from("/");
    let setup = Setup::new(|files| {
        fs::write(files.join("plain"), "plain").unwrap();
        contents = vault::contents_of(&RemotePath::new(files.join("vault").to_str().unwrap()));
    })
    .await;
    let (system, root, session) = (&setup.system, &setup.system.root, setup.client.session());
    let folder = contents.parent();
    let password = || Secret::new("wonderland".into());
    session.create_vault(&folder, password()).await.unwrap();
    setup.client.changed(&folder.parent());

    let within = system.at("vault/decrypted.cryptomator").await;
    let file = system.save(&within, "file", b"secret").await;
    setup.settles().await;
    assert_eq!(system.read_all(&file).await, b"secret");
    assert_eq!(session.stat(&contents.join("file")).await.unwrap().size, Some(6));
    system.make_folder(&within, "folder").await.unwrap();
    assert_eq!(system.rename((&within, "file"), (&within, "renamed")).await, 0);
    assert_eq!(system.list(&within).await.len(), 2);
    // Apps then copy it, as they do between disks.
    assert_eq!(system.rename((root, "plain"), (&within, "plain")).await, 18);

    // What was not uploaded yet waits, and nobody is asked for anything.
    let edited = system.at("vault/decrypted.cryptomator/renamed").await;
    setup.client.lock_vault(&folder);
    assert_eq!(system.write(&edited, 0, b"SECRET").await, 0);
    system.close(&edited).await;
    until("it has tried", || setup.drive.report().files.iter().any(|f| f.problem.is_some())).await;
    assert!(setup.drive.report().files.iter().all(|file| !file.is_stuck));
    assert!(session.unlock(&folder, password()).await.unwrap());
    setup.settles().await;
    let copy = setup.server.root().join("copy");
    download(session, &contents.join("renamed"), &copy, |_| {}).await.unwrap();
    assert_eq!(fs::read(&copy).unwrap(), b"SECRET");
}

#[tokio::test]
async fn locking_a_vault_also_hides_what_was_seen_before() {
    let setup = Setup::new(|_| {}).await;
    let (system, session) = (&setup.system, setup.client.session());
    let folder = RemotePath::new(setup.file("vault").to_str().unwrap());
    let contents = vault::contents_of(&folder);
    let password = || Secret::new("wonderland".into());
    session.create_vault(&folder, password()).await.unwrap();
    let source = setup.server.root().join("source");
    fs::write(&source, noise(300_000)).unwrap();
    session.make_dir(&contents.join("folder")).await.unwrap();
    upload(session, &source, &contents.join("file"), Expect::Absent, |_| {}).await.unwrap();
    session.symlink(&contents.join("link"), b"file").await.unwrap();
    setup.client.changed(&folder.parent());

    let within = system.at("vault/decrypted.cryptomator").await;
    let file = system.at("vault/decrypted.cryptomator/file").await;
    assert_eq!(system.list(&within).await.len(), 3);
    assert_eq!(system.read_all(&file).await, noise(300_000));

    // By the same handles, and long before anything of it is out of date.
    setup.client.lock_vault(&folder);
    assert_eq!(system.find(&within, "file").await.unwrap_err(), UNSUPPORTED);
    assert_eq!(system.attributes(&file).await.unwrap_err(), UNSUPPORTED);
    assert_eq!(system.read(&file, 0, 1000).await.unwrap_err(), UNSUPPORTED);

    assert!(session.unlock(&folder, password()).await.unwrap());
    assert_eq!(system.read_all(&file).await, noise(300_000));
}

#[tokio::test]
async fn locked_vaults_have_nothing_to_show() {
    let setup = Setup::new(|_| {}).await;
    let (system, root) = (&setup.system, &setup.system.root);
    let folder = RemotePath::new(setup.file("vault").to_str().unwrap());
    let password = Secret::new("wonderland".into());
    setup.client.session().create_vault(&folder, password).await.unwrap();
    setup.client.lock_vault(&folder);
    setup.client.changed(&folder.parent());
    let vault = system.at("vault").await;
    let mut names = system.list(&vault).await;
    names.sort();
    assert_eq!(names, ["d", "masterkey.cryptomator", "vault.cryptomator"]);
    assert_eq!(system.find(&vault, vault::DECRYPTED).await.unwrap_err(), MISSING);
    assert_eq!(system.list(root).await, ["vault"]);
}

#[tokio::test]
async fn writing_during_an_upload_in_place() {
    let setup = Setup::slow(Some(2_000_000), PACE, |files| {
        fs::create_dir(files.join("d")).unwrap();
        fs::write(files.join("d/a"), "the good old version").unwrap();
        fs::set_permissions(files.join("d"), fs::Permissions::from_mode(0o555)).unwrap();
    })
    .await;
    let system = &setup.system;
    let mut content = noise(4_000_000);
    let file = system.at("d/a").await;
    for (index, chunk) in content.chunks(100_000).enumerate() {
        assert_eq!(system.write(&file, index as u64 * 100_000, chunk).await, 0);
    }
    system.close(&file).await;
    until("it is being uploaded", || setup.drive.report().bytes_done > 1_000_000).await;
    assert_eq!(system.write(&file, 0, b"later").await, 0);
    system.close(&file).await;
    content[..5].copy_from_slice(b"later");
    setup.arrives("d/a", &content).await;
    setup.settles().await;
    fs::set_permissions(setup.file("d"), fs::Permissions::from_mode(0o755)).unwrap();
}

#[tokio::test]
async fn written_while_both_are_kept() {
    let link = Link { delay: Duration::from_millis(200), ..Link::default() };
    let setup =
        Setup::linked(link, PACE, |files| fs::write(files.join("a.txt"), "old").unwrap()).await;
    let system = &setup.system;
    let file = system.at("a.txt").await;
    assert_eq!(system.write(&file, 0, b"mine").await, 0);
    fs::write(setup.file("a.txt"), "theirs, which is longer").unwrap();
    system.close(&file).await;
    until("the copy is there", || {
        names(&setup.server.files()).iter().any(|name| name != "a.txt" && !name.starts_with('.'))
    })
    .await;
    assert_eq!(system.write(&file, 0, b"MINE").await, 0);
    system.close(&file).await;
    setup.settles().await;
    assert_eq!(fs::read(setup.file("a.txt")).unwrap(), b"theirs, which is longer");
    assert!(
        names(&setup.server.files())
            .iter()
            .any(|name| fs::read(setup.file(name)).unwrap() == b"MINE")
    );
}

#[tokio::test]
async fn quit_in_the_middle_of_a_second_save() {
    let pace = Pace { closed: Duration::from_secs(60), ..PACE };
    let setup =
        Setup::slow(None, pace, |files| fs::write(files.join("a"), "a good old file").unwrap())
            .await;
    let system = &setup.system;
    let file = system.at("a").await;
    assert_eq!(system.change(&file, None, Some(0)).await, 0);
    assert_eq!(system.write(&file, 0, b"a complete new file").await, 0);
    system.close(&file).await;
    // The app saves again, and everything ends in the middle of it.
    assert_eq!(system.change(&file, None, Some(0)).await, 0);
    assert_eq!(system.write(&file, 0, b"a co").await, 0);
    let Setup { server, proxy, log, drive, .. } = setup;
    drop(drive);
    let drive = start(&server, &client(&server, &proxy), PACE, &log).await.unwrap();
    drive.finish().await;
    assert_eq!(fs::read(server.files().join("a")).unwrap(), b"a good old file");
    let pending = drive.report().files;
    assert_eq!(pending.len(), 1);
    assert!(pending[0].is_stuck);
    let mut recovered = Vec::new();
    drive.export_to(pending[0].id, &mut recovered).unwrap();
    assert_eq!(recovered, b"a co");
}

#[tokio::test]
async fn permissions_changed_during_the_first_upload_are_applied() {
    let setup = Setup::slow(Some(2_000_000), PACE, |_| {}).await;
    let system = &setup.system;
    let file = system.save(&system.root, "a", &noise(2_000_000)).await;
    until("the upload has started", || setup.drive.report().bytes_done > 100_000).await;
    assert_eq!(system.change(&file, Some(0o600), None).await, 0);
    setup.settles().await;
    until("the file is private", || {
        fs::metadata(setup.file("a")).is_ok_and(|m| m.mode() & 0o777 == 0o600)
    })
    .await;
}
