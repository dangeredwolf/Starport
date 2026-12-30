//! What is left of transfers after the app has ended, against real SSH servers. Some of these run this
//! very program a second time as the app, and kill it.

#[path = "../../starport-core/tests/common/mod.rs"]
mod common;

use std::{
    collections::{HashMap, VecDeque},
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
    time::Duration,
};

use async_trait::async_trait;
use common::{Link, Proxy, Sshd, contents, names, noise, until};
use starport_client::{
    Address, Answer, AppSettings, Client, ConflictAnswer, Direction, HistoryRule, HostClient, Item,
    Need, Prompter, Queue, QueueHost, Resolution, Roots, Rules, SecretPurpose, ServerRef, SshSetup,
    Status, Transfer, Work,
};
use starport_core::{
    EntryKind, Existing, RemotePath, Secret, SecretRequest, TrustDecision, TrustQuestion,
};

/// Somebody with one password, who counts how often they are asked for it.
#[derive(Default)]
struct User {
    password: Mutex<Option<String>>,
    asked: AtomicUsize,
}

#[async_trait]
impl Prompter for User {
    async fn saved_secret(&self, _: &SecretPurpose) -> Option<Secret> {
        None
    }
    async fn save_secret(&self, _: &SecretPurpose, _: &Secret) {}
    async fn secret(&self, _: SecretRequest, _: Option<String>) -> Option<Answer> {
        self.asked.fetch_add(1, SeqCst);
        let secret = Secret::new(self.password.lock().unwrap().clone()?);
        Some(Answer { secret, remember: false })
    }
    async fn is_trusted(&self, _: &TrustQuestion) -> bool {
        false
    }
    async fn trust(&self, _: TrustQuestion, _: Option<String>) -> TrustDecision {
        TrustDecision::Reject
    }
    async fn connected(&self) {}
}

#[derive(Default)]
struct App {
    servers: Mutex<HashMap<String, (ServerRef, PathBuf)>>,
    user: Arc<User>,
    answers: Mutex<VecDeque<Resolution>>,
    conflicts: AtomicUsize,
    over: Mutex<Vec<u64>>,
    /// What the queue got.
    lent: Mutex<Vec<Arc<Client>>>,
    /// The user is connected as well.
    shares: AtomicBool,
}

impl App {
    fn client(&self, server: &ServerRef) -> Option<(ServerRef, Arc<Client>)> {
        let (server, config) = self.servers.lock().unwrap().get(&server.id)?.clone();
        let ssh = SshSetup { config_file: Some(config), own: None };
        let client = Client::new(&server.address, ssh, self.user.clone()).unwrap();
        Some((server, Arc::new(client)))
    }

    fn knows(&self, server: &ServerRef, config: &Path) {
        self.servers.lock().unwrap().insert(server.id.clone(), (server.clone(), config.into()));
    }
}

#[async_trait]
impl QueueHost for App {
    async fn client(&self, server: ServerRef) -> Option<HostClient> {
        let (server, client) = App::client(self, &server)?;
        self.lent.lock().unwrap().push(client.clone());
        let is_only_for_transfers = !self.shares.load(SeqCst);
        Some(HostClient { server, client, is_only_for_transfers })
    }
    async fn resolve(&self, _: Arc<Transfer>, _: usize) -> ConflictAnswer {
        self.conflicts.fetch_add(1, SeqCst);
        let answer = self.answers.lock().unwrap().pop_front();
        match answer {
            Some(resolution) => ConflictAnswer { resolution, for_all: false },
            None => std::future::pending().await,
        }
    }
    fn ended(&self, transfer: Arc<Transfer>, _: Arc<Item>, is_over: bool) {
        if is_over {
            self.over.lock().unwrap().push(transfer.id());
        }
    }
    fn changed(&self) {}
}

fn rules() -> Rules {
    Rules { history: HistoryRule::Forever, ..Rules::from(&AppSettings::default()) }
}

/// A server, and how to get there.
struct Place {
    sshd: Sshd,
    server: ServerRef,
    config: PathBuf,
}

impl Place {
    async fn new(id: &str) -> Self {
        Self::with("", id).await
    }

    async fn with(options: &str, id: &str) -> Self {
        let sshd = Sshd::start(options).await;
        let config = sshd.root().join("queue_config");
        let port = sshd.port;
        let address = Address::parse(&format!("sftp://{id}")).unwrap();
        let server = ServerRef { id: id.into(), name: id.to_uppercase(), address };
        let place = Self { sshd, server, config };
        place.goes_through(port);
        place
    }

    /// Also for connections that are made from now on.
    fn goes_through(&self, port: u16) {
        self.sshd.introduce(port);
        let root = self.sshd.root().display().to_string();
        let config = format!(
            "Host *\nHostName 127.0.0.1\nPort {port}\nIdentityAgent none\nIdentityFile {root}/key\n\
             UserKnownHostsFile {root}/known_hosts\nGlobalKnownHostsFile none\n"
        );
        fs::write(&self.config, config).unwrap();
    }

    async fn slowly(&self, bytes_per_second: u64) -> Proxy {
        let link = Link { bytes_per_second: Some(bytes_per_second), ..Link::default() };
        let proxy = Proxy::start(self.sshd.port, link).await;
        self.goes_through(proxy.port);
        proxy
    }

    fn files(&self) -> PathBuf {
        self.sshd.files()
    }

    fn folder(&self) -> RemotePath {
        common::remote(&self.files())
    }
}

/// The app, with a place for its files.
struct Session {
    app: Arc<App>,
    queue: Arc<Queue>,
}

impl Session {
    async fn start(home: &Path, places: &[&Place], rules: Rules) -> Self {
        let app = Arc::new(App::default());
        for place in places {
            app.knows(&place.server, &place.config);
        }
        Self::with(app, home, rules).await
    }

    async fn with(app: Arc<App>, home: &Path, rules: Rules) -> Self {
        let staging = Some(home.join("staging"));
        let queue = Queue::open(Some(home), Roots::default(), staging, rules, app.clone());
        queue.loaded().await;
        Self { app, queue }
    }

    fn begin(&self, direction: Direction, place: &Place) -> Arc<Transfer> {
        let end = self.app.client(&place.server).unwrap();
        self.queue.begin(direction, "there".into(), end, None)
    }

    fn upload(&self, place: &Place, local: &Path, existing: Existing) -> Arc<Transfer> {
        let transfer = self.begin(Direction::Upload, place);
        add_upload(&transfer, place, local, existing);
        transfer.ready();
        transfer
    }

    fn download(&self, place: &Place, name: &str, to: &Path, existing: Existing) -> Arc<Transfer> {
        let transfer = self.begin(Direction::Download, place);
        let remote = place.folder().join(name);
        let kind = match place.files().join(name).is_dir() {
            true => EntryKind::Directory,
            false => EntryKind::File,
        };
        let is_folder = kind == EntryKind::Directory;
        let work = Work::Download { remote, kind, local: to.into(), existing };
        transfer.add(name.into(), is_folder, work);
        transfer.ready();
        transfer
    }

    fn only(&self) -> Arc<Transfer> {
        let transfers = self.queue.transfers();
        assert_eq!(transfers.len(), 1);
        transfers[0].clone()
    }

    async fn quit(self) {
        self.queue.close(Duration::from_secs(5)).await;
    }
}

fn add_upload(transfer: &Arc<Transfer>, place: &Place, local: &Path, existing: Existing) {
    let name = local.file_name().unwrap().to_str().unwrap().to_owned();
    let work = Work::Upload { local: local.into(), folder: place.folder(), existing };
    transfer.add(name, local.is_dir(), work);
}

async fn reaches(transfer: &Transfer, status: Status) {
    for _ in 0..3000 {
        if transfer.status() == status {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let (now, problems, trouble) = (transfer.status(), transfer.problems(), transfer.trouble());
    panic!("still {now:?} instead of {status:?}: {problems:?} {trouble:?}");
}

fn home() -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    fs::create_dir(home.path().join("staging")).unwrap();
    home
}

/// Runs this program again as an app that does one thing until it is killed.
struct Victim(std::process::Child);

impl Victim {
    fn start(home: &Path, place: &Place, what: &str, path: &Path) -> Self {
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "is_the_app_that_gets_killed", "--nocapture"])
            .env("STARPORT_VICTIM", what)
            .env("VICTIM_HOME", home)
            .env("VICTIM_CONFIG", &place.config)
            .env("VICTIM_SERVER", &place.server.id)
            .env("VICTIM_FILES", place.files())
            .env("VICTIM_PATH", path)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        Self(child)
    }

    /// Like this, nothing in there gets to do anything any more.
    fn kill(mut self) {
        self.0.kill().unwrap();
        self.0.wait().unwrap();
    }
}

#[tokio::test]
async fn is_the_app_that_gets_killed() {
    let Ok(what) = std::env::var("STARPORT_VICTIM") else { return };
    let var = |name: &str| std::env::var(name).unwrap();
    let id = var("VICTIM_SERVER");
    let address = Address::parse(&format!("sftp://{id}")).unwrap();
    let server = ServerRef { id: id.clone(), name: id, address };
    let app = Arc::new(App::default());
    app.knows(&server, Path::new(&var("VICTIM_CONFIG")));
    let path = PathBuf::from(var("VICTIM_PATH"));
    let files = PathBuf::from(var("VICTIM_FILES"));
    let session = Session::with(app, Path::new(&var("VICTIM_HOME")), rules()).await;
    let name = path.file_name().unwrap().to_str().unwrap().to_owned();
    let folder = common::remote(&files);
    let end = session.app.client(&server).unwrap();
    let work = match &*what {
        // Whatever there is already.
        "resume" => std::future::pending().await,
        "download" | "download-both" => {
            let existing = match &*what {
                "download" => Existing::Fail,
                _ => Existing::KeepBoth,
            };
            let kind = match files.join(&name).is_dir() {
                true => EntryKind::Directory,
                false => EntryKind::File,
            };
            let remote = folder.join(&name);
            Work::Download { remote, kind, local: path.clone(), existing }
        }
        _ => {
            let existing = match &*what {
                "upload" => Existing::Fail,
                "replace" => Existing::Replace,
                "keep-both" => Existing::KeepBoth,
                _ => panic!("no idea how to {what}"),
            };
            Work::Upload { local: path.clone(), folder, existing }
        }
    };
    let direction =
        if what.starts_with("download") { Direction::Download } else { Direction::Upload };
    let transfer = session.queue.begin(direction, "there".into(), end, None);
    let is_folder = path.is_dir() || files.join(&name).is_dir();
    transfer.add(name, is_folder, work);
    transfer.ready();
    std::future::pending::<()>().await;
}

/// A folder with many files in it, and what they are.
fn tree(root: &Path, files: usize, size: usize) -> Vec<(String, Option<Vec<u8>>)> {
    for index in 0..files {
        let folder = root.join(format!("part {}", index % 20));
        fs::create_dir_all(&folder).unwrap();
        let data = noise(size + index % 7);
        let file = folder.join(format!("file {index}"));
        fs::write(&file, data).unwrap();
        // What has only just changed may do so again without anybody noticing, so that is sent again.
        let earlier = std::time::SystemTime::now() - Duration::from_secs(3600);
        fs::File::options().append(true).open(file).unwrap().set_modified(earlier).unwrap();
    }
    contents(root)
}

/// Which file is which, no matter what it is called or what is in it.
fn identities(root: &Path) -> HashMap<PathBuf, (u64, i64, i64)> {
    let mut found = HashMap::new();
    let mut folders = vec![root.to_owned()];
    while let Some(folder) = folders.pop() {
        let Ok(entries) = fs::read_dir(folder) else { continue };
        for path in entries.map(|entry| entry.unwrap().path()) {
            let Ok(meta) = fs::metadata(&path) else { continue };
            match meta.is_dir() {
                true => folders.push(path),
                // Many are begun at once, so some are empty for a while.
                false if meta.len() > 0 && !path.to_string_lossy().contains(".starport-") => {
                    let _ = found.insert(path, (meta.ino(), meta.ctime(), meta.ctime_nsec()));
                }
                false => {}
            }
        }
    }
    found
}

fn largest_part(folder: &Path) -> u64 {
    let entries = fs::read_dir(folder).unwrap().flatten();
    let parts = entries.filter(|entry| entry.file_name().to_string_lossy().contains(".starport-"));
    parts.filter_map(|part| Some(part.metadata().ok()?.len())).max().unwrap_or(0)
}

#[tokio::test(flavor = "multi_thread")]
async fn goes_on_with_a_large_upload_after_the_app_was_killed() {
    let (home, place) = (home(), Place::new("a").await);
    let local = home.path().join("large.bin");
    let data = noise(12_000_000);
    fs::write(&local, &data).unwrap();
    let _slow = place.slowly(4_000_000).await;
    let victim = Victim::start(home.path(), &place, "upload", &local);
    until(|| largest_part(&place.files()) > 6_000_000).await;
    victim.kill();
    let quick = Proxy::start(place.sshd.port, Link::default()).await;
    place.goes_through(quick.port);
    let session = Session::start(home.path(), &[&place], rules()).await;
    let transfer = session.only();
    reaches(&transfer, Status::Completed).await;
    assert_eq!(names(&place.files()), ["large.bin"], "no copies, and nothing left over");
    assert!(fs::read(place.files().join("large.bin")).unwrap() == data);
    assert_eq!(session.app.conflicts.load(SeqCst), 0);
    assert_eq!(session.app.over.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn goes_on_with_a_large_download_after_the_app_was_killed() {
    let (home, place) = (home(), Place::new("a").await);
    let data = noise(12_000_000);
    fs::write(place.files().join("large.bin"), &data).unwrap();
    let to = home.path().join("to");
    fs::create_dir(&to).unwrap();
    let _slow = place.slowly(4_000_000).await;
    let victim = Victim::start(home.path(), &place, "download", &to.join("large.bin"));
    // How large it is says nothing here, as pieces may arrive in any order.
    until(|| !names(&to).is_empty()).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    victim.kill();
    place.goes_through(place.sshd.port);
    let session = Session::start(home.path(), &[&place], rules()).await;
    let transfer = session.only();
    reaches(&transfer, Status::Completed).await;
    assert_eq!(names(&to), ["large.bin"]);
    assert!(fs::read(to.join("large.bin")).unwrap() == data);
    assert_eq!(transfer.saved_files(), [to.join("large.bin")]);
}

#[tokio::test(flavor = "multi_thread")]
async fn does_not_repeat_files_of_a_folder_however_often_the_app_is_killed() {
    let (home, place) = (home(), Place::new("a").await);
    let local = home.path().join("many");
    let expected = tree(&local, 3000, 5000);
    let there = place.files().join("many");
    let slow = place.slowly(300_000).await;
    let mut before = HashMap::new();
    for (what, enough) in [("upload", 600), ("resume", 1400)] {
        let victim = Victim::start(home.path(), &place, what, &local);
        until(|| identities(&there).len() > enough).await;
        victim.kill();
        // The server may still be at work on what it was sent.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let now = identities(&there);
        let repeated = before.iter().filter(|(path, id)| now.get(*path) != Some(id)).count();
        // Only what was cut off. What arrived just before that is not written down yet, but it is found to
        // be complete.
        assert!(repeated < 20, "{repeated} of {}", before.len());
        before = now;
    }
    drop(slow);
    place.goes_through(place.sshd.port);
    let session = Session::start(home.path(), &[&place], rules()).await;
    let transfer = session.only();
    reaches(&transfer, Status::Completed).await;
    let after = identities(&there);
    let repeated = before.iter().filter(|(path, id)| after.get(*path) != Some(id)).count();
    assert!(repeated < 20, "{repeated} of {}", before.len());
    assert!(contents(&there) == expected, "all of it, and nothing else");
    assert_eq!(names(&place.files()), ["many"]);
    assert_eq!(transfer.totals().files_done, 3000);
    let files = transfer.items()[0].files(10, 5).await;
    assert_eq!(files.done.len(), 5, "{files:?}");
    assert!(files.done[0].starts_with("part "), "{files:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn keeps_the_name_that_was_free_across_restarts() {
    let (home, place) = (home(), Place::new("a").await);
    let local = home.path().join("many");
    let expected = tree(&local, 400, 2000);
    fs::create_dir(place.files().join("many")).unwrap();
    let _slow = place.slowly(400_000).await;
    let victim = Victim::start(home.path(), &place, "keep-both", &local);
    let copy = place.files().join("many 2");
    until(|| identities(&copy).len() > 50).await;
    victim.kill();
    place.goes_through(place.sshd.port);
    let session = Session::start(home.path(), &[&place], rules()).await;
    reaches(&session.only(), Status::Completed).await;
    assert_eq!(names(&place.files()), ["many", "many 2"]);
    assert!(contents(&copy) == expected);
}

/// The file has arrived, but there was no time to write that down.
#[tokio::test(flavor = "multi_thread")]
async fn does_not_store_a_second_copy_of_what_has_just_arrived() {
    for (what, times) in [("keep-both", 5), ("download-both", 5)] {
        for _ in 0..times {
            let (home, place) = (home(), Place::new("a").await);
            let here = home.path().join("here");
            fs::create_dir(&here).unwrap();
            fs::write(here.join("a.txt"), "ours").unwrap();
            fs::write(place.files().join("a.txt"), "theirs").unwrap();
            let to = if what == "keep-both" { place.files() } else { here.clone() };
            let mut victim = Victim::start(home.path(), &place, what, &here.join("a.txt"));
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !to.join("a 2.txt").exists() {
                if let Some(status) = victim.0.try_wait().unwrap() {
                    panic!("victim exited before {what} created a 2.txt: {status}");
                }
                if std::time::Instant::now() >= deadline {
                    victim.kill();
                    panic!("timed out waiting for {what} to create a 2.txt");
                }
                tokio::time::sleep(Duration::from_micros(200)).await;
            }
            victim.kill();
            let session = Session::start(home.path(), &[&place], rules()).await;
            reaches(&session.only(), Status::Completed).await;
            assert_eq!(names(&to), ["a 2.txt", "a.txt"], "{what}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn asks_before_merging_folders_again() {
    let (home, place) = (home(), Place::new("a").await);
    let local = home.path().join("many");
    let expected = tree(&local, 400, 2000);
    let there = place.files().join("many");
    fs::create_dir(&there).unwrap();
    let _slow = place.slowly(400_000).await;
    let victim = Victim::start(home.path(), &place, "replace", &local);
    until(|| identities(&there).len() > 50).await;
    victim.kill();
    tokio::time::sleep(Duration::from_millis(300)).await;
    place.goes_through(place.sshd.port);
    let before = identities(&there);
    let session = Session::start(home.path(), &[&place], rules()).await;
    let transfer = session.only();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(transfer.status(), Status::WaitingForUser);
    assert_eq!(transfer.need(), Some(Need::Consent));
    assert_eq!(identities(&there), before);
    transfer.resume();
    reaches(&transfer, Status::Completed).await;
    assert!(contents(&there) == expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn does_not_replace_what_has_changed_since() {
    let (home, place) = (home(), Place::new("a").await);
    let local = home.path().join("notes.bin");
    fs::write(&local, noise(8_000_000)).unwrap();
    let there = place.files().join("notes.bin");
    fs::write(&there, "old").unwrap();
    let _slow = place.slowly(3_000_000).await;
    let victim = Victim::start(home.path(), &place, "replace", &local);
    until(|| largest_part(&place.files()) > 2_000_000).await;
    victim.kill();
    fs::write(&there, "somebody else was here").unwrap();
    place.goes_through(place.sshd.port);
    let session = Session::start(home.path(), &[&place], rules()).await;
    let transfer = session.only();
    reaches(&transfer, Status::WaitingForUser).await;
    assert_eq!(transfer.need(), Some(Need::Conflict));
    session.quit().await;
    // Nobody has answered yet.
    let session = Session::start(home.path(), &[&place], rules()).await;
    let transfer = session.only();
    reaches(&transfer, Status::WaitingForUser).await;
    assert_eq!(fs::read(&there).unwrap(), b"somebody else was here");
    session.quit().await;
    let session = Session::start(home.path(), &[&place], rules()).await;
    session.app.answers.lock().unwrap().push_back(Resolution::Replace);
    reaches(&session.only(), Status::Completed).await;
    assert!(fs::read(&there).unwrap() == fs::read(&local).unwrap());
    assert_eq!(names(&place.files()), ["notes.bin"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn asks_again_if_what_a_download_replaces_has_changed() {
    for answer in [Resolution::Replace, Resolution::KeepBoth, Resolution::Skip] {
        let (home, place) = (home(), Place::new("a").await);
        let data = noise(8_000_000);
        fs::write(place.files().join("notes.bin"), &data).unwrap();
        let to = home.path().join("to");
        fs::create_dir(&to).unwrap();
        let here = to.join("notes.bin");
        fs::write(&here, "old").unwrap();
        let _slow = place.slowly(4_000_000).await;
        let session = Session::start(home.path(), &[&place], rules()).await;
        let transfer = session.download(&place, "notes.bin", &here, Existing::Replace);
        until(|| transfer.totals().bytes_done > 1_000_000).await;
        transfer.pause();
        reaches(&transfer, Status::Paused).await;
        fs::write(&here, "edited").unwrap();
        transfer.resume();
        reaches(&transfer, Status::WaitingForUser).await;
        assert_eq!(transfer.need(), Some(Need::Conflict));
        transfer.pause();
        reaches(&transfer, Status::Paused).await;
        assert_eq!(fs::read(&here).unwrap(), b"edited");
        session.app.answers.lock().unwrap().push_back(answer);
        transfer.resume();
        reaches(&transfer, Status::Completed).await;
        let is_new = |name: &str| fs::read(to.join(name)).unwrap() == data;
        match answer {
            Resolution::Replace => assert!(names(&to) == ["notes.bin"] && is_new("notes.bin")),
            Resolution::KeepBoth => {
                assert_eq!(names(&to), ["notes 2.bin", "notes.bin"]);
                assert!(is_new("notes 2.bin"));
            }
            _ => assert_eq!(names(&to), ["notes.bin"]),
        }
        if answer != Resolution::Replace {
            assert_eq!(fs::read(&here).unwrap(), b"edited");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn uploads_what_the_source_is_now() {
    let (home, place) = (home(), Place::new("a").await);
    let local = home.path().join("large.bin");
    fs::write(&local, noise(8_000_000)).unwrap();
    let _slow = place.slowly(3_000_000).await;
    let victim = Victim::start(home.path(), &place, "upload", &local);
    until(|| largest_part(&place.files()) > 3_000_000).await;
    victim.kill();
    let data: Vec<u8> = noise(8_000_000).into_iter().rev().collect();
    fs::write(&local, &data).unwrap();
    place.goes_through(place.sshd.port);
    let session = Session::start(home.path(), &[&place], rules()).await;
    reaches(&session.only(), Status::Completed).await;
    assert!(fs::read(place.files().join("large.bin")).unwrap() == data, "not a mix of both");
    assert_eq!(names(&place.files()), ["large.bin"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn stays_paused_until_somebody_resumes_it() {
    let (home, place) = (home(), Place::new("a").await);
    let local = home.path().join("large.bin");
    let data = noise(6_000_000);
    fs::write(&local, &data).unwrap();
    let _slow = place.slowly(3_000_000).await;
    let session = Session::start(home.path(), &[&place], rules()).await;
    let transfer = session.upload(&place, &local, Existing::Fail);
    until(|| largest_part(&place.files()) > 1_000_000).await;
    transfer.pause();
    reaches(&transfer, Status::Paused).await;
    session.quit().await;
    place.goes_through(place.sshd.port);
    for _ in 0..2 {
        let session = Session::start(home.path(), &[&place], rules()).await;
        session.queue.network_changed();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(session.only().status(), Status::Paused);
        assert!(session.only().totals().bytes_done > 0);
        session.quit().await;
    }
    let session = Session::start(home.path(), &[&place], rules()).await;
    session.queue.clear_finished();
    session.only().resume();
    reaches(&session.only(), Status::Completed).await;
    assert!(fs::read(place.files().join("large.bin")).unwrap() == data);
}

/// Starts an upload and cancels it without a connection, so that what there is of it stays on the server.
async fn leaves_an_upload_behind(home: &Path, place: &Place, local: &Path) {
    fs::write(local, noise(9_000_000)).unwrap();
    // The name of a partial file is only the same again if the source has not changed just now.
    let earlier = std::time::SystemTime::now() - Duration::from_secs(3600);
    fs::File::options().append(true).open(local).unwrap().set_modified(earlier).unwrap();
    let slow = place.slowly(3_000_000).await;
    let session = Session::start(home, &[place], rules()).await;
    let transfer = session.upload(place, local, Existing::Fail);
    until(|| largest_part(&place.files()) > 1_000_000).await;
    slow.kill();
    transfer.cancel();
    reaches(&transfer, Status::Cancelled).await;
    session.quit().await;
    assert_eq!(names(&place.files()).len(), 1, "an unfinished upload");
    place.goes_through(place.sshd.port);
}

#[tokio::test(flavor = "multi_thread")]
async fn cleans_up_after_what_is_not_in_the_history() {
    let (home, place) = (home(), Place::new("a").await);
    leaves_an_upload_behind(home.path(), &place, &home.path().join("large.bin")).await;
    let rules = Rules { history: HistoryRule::UntilQuit, ..rules() };
    let session = Session::start(home.path(), &[&place], rules).await;
    assert!(session.queue.transfers().is_empty());
    let other = home.path().join("other");
    fs::write(&other, "x").unwrap();
    reaches(&session.upload(&place, &other, Existing::Fail), Status::Completed).await;
    until(|| names(&place.files()) == ["other"]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cleaning_up_does_not_get_in_the_way_of_trying_again() {
    let (home, place) = (home(), Place::new("a").await);
    let local = home.path().join("large.bin");
    leaves_an_upload_behind(home.path(), &place, &local).await;
    let old = names(&place.files());
    let _slow = place.slowly(6_000_000).await;
    let session = Session::start(home.path(), &[&place], rules()).await;
    let transfer = session.only();
    assert_eq!(transfer.retry(false), [0]);
    // The old one may be removed at any time, so this must not be the same.
    until(|| names(&place.files()).iter().any(|name| !old.contains(name))).await;
    assert!(!place.files().join("large.bin").exists(), "it is still on its way");
    reaches(&transfer, Status::Completed).await;
    assert!(fs::read(place.files().join("large.bin")).unwrap() == fs::read(&local).unwrap());
    until(|| names(&place.files()) == ["large.bin"]).await;
}

/// Without a restart in between, whoever was sending it may still be cleaning up.
#[tokio::test(flavor = "multi_thread")]
async fn can_be_tried_again_right_after_cancelling() {
    let (home, place) = (home(), Place::new("a").await);
    let (staged, there) = (home.path().join("staging/1"), place.files().join("shared.bin"));
    fs::create_dir(&staged).unwrap();
    let local = staged.join("shared.bin");
    let data = noise(9_000_000);
    fs::write(&local, &data).unwrap();
    let _slow = place.slowly(4_000_000).await;
    let session = Session::start(home.path(), &[&place], rules()).await;
    let transfer = session.begin(Direction::Upload, &place);
    transfer.add_baggage(staged.clone());
    add_upload(&transfer, &place, &local, Existing::Fail);
    transfer.ready();
    until(|| largest_part(&place.files()) > 1_000_000).await;
    transfer.cancel();
    reaches(&transfer, Status::Cancelled).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(local.exists(), "it takes this to try again");
    assert_eq!(transfer.retry(false), [0]);
    reaches(&transfer, Status::Completed).await;
    assert!(fs::read(there).unwrap() == data);
    until(|| !staged.exists() && names(&place.files()) == ["shared.bin"]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn what_was_cancelled_does_not_come_back() {
    let (home, place) = (home(), Place::new("a").await);
    let local = home.path().join("large.bin");
    fs::write(&local, noise(9_000_000)).unwrap();
    let slow = place.slowly(3_000_000).await;
    let session = Session::start(home.path(), &[&place], rules()).await;
    let transfer = session.upload(&place, &local, Existing::Fail);
    until(|| largest_part(&place.files()) > 1_000_000).await;
    // No chance to clean up right away.
    slow.kill();
    transfer.cancel();
    reaches(&transfer, Status::Cancelled).await;
    session.quit().await;
    assert_eq!(names(&place.files()).len(), 1, "an unfinished upload");
    place.goes_through(place.sshd.port);
    let session = Session::start(home.path(), &[&place], rules()).await;
    let transfer = session.only();
    session.queue.network_changed();
    session.queue.resume_all();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(transfer.status(), Status::Cancelled);
    // What is left of it goes as soon as there is a connection for some other reason.
    let other = home.path().join("other");
    fs::write(&other, "x").unwrap();
    reaches(&session.upload(&place, &other, Existing::Fail), Status::Completed).await;
    until(|| names(&place.files()) == ["other"]).await;
    session.queue.clear_finished();
    assert!(session.queue.transfers().is_empty());
    session.quit().await;
    let session = Session::start(home.path(), &[&place], rules()).await;
    assert!(session.queue.transfers().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn waits_for_a_server_without_keeping_others_waiting() {
    let (home, near, far) = (home(), Place::new("near").await, Place::new("far").await);
    let proxy = Proxy::start(far.sshd.port, Link::default()).await;
    far.goes_through(proxy.port);
    proxy.kill();
    let session = Session::start(home.path(), &[&near, &far], rules()).await;
    let file = home.path().join("a.txt");
    fs::write(&file, "hello").unwrap();
    let stuck: Vec<_> = (0..8).map(|_| session.upload(&far, &file, Existing::KeepBoth)).collect();
    let fine = session.upload(&near, &file, Existing::Fail);
    reaches(&fine, Status::Completed).await;
    for transfer in &stuck {
        reaches(transfer, Status::WaitingForConnection).await;
    }
    assert!(stuck[0].trouble().is_some());
    assert!(proxy.connections() < 20, "{}", proxy.connections());
    far.goes_through(far.sshd.port);
    // The user connects by themselves.
    let (server, client) = session.app.client(&far.server).unwrap();
    client.home().await.unwrap();
    session.queue.connected(&server, &client);
    for transfer in &stuck {
        reaches(transfer, Status::Completed).await;
    }
    assert_eq!(names(&far.files()).len(), 8);
}

#[tokio::test(flavor = "multi_thread")]
async fn one_that_connects_wakes_up_the_others() {
    let (home, place) = (home(), Place::new("a").await);
    let proxy = Proxy::start(place.sshd.port, Link::default()).await;
    place.goes_through(proxy.port);
    proxy.kill();
    let rules = Rules { at_once_per_server: 1, ..rules() };
    let session = Session::start(home.path(), &[&place], rules).await;
    let file = home.path().join("a.txt");
    fs::write(&file, "hello").unwrap();
    let stuck: Vec<_> = (0..4).map(|_| session.upload(&place, &file, Existing::KeepBoth)).collect();
    for transfer in &stuck {
        reaches(transfer, Status::WaitingForConnection).await;
    }
    assert!(stuck[1].retries_in().is_some_and(|left| left > Duration::from_secs(4)));
    proxy.revive();
    stuck[0].resume();
    let all = async {
        for transfer in &stuck {
            reaches(transfer, Status::Completed).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(3), all).await.expect("they were woken up");
}

#[tokio::test(flavor = "multi_thread")]
async fn tries_again_when_the_connection_breaks_off() {
    let (home, place) = (home(), Place::new("a").await);
    let local = home.path().join("large.bin");
    let data = noise(6_000_000);
    fs::write(&local, &data).unwrap();
    let slow = place.slowly(3_000_000).await;
    let session = Session::start(home.path(), &[&place], rules()).await;
    let transfer = session.upload(&place, &local, Existing::Fail);
    until(|| largest_part(&place.files()) > 1_000_000).await;
    slow.kill();
    reaches(&transfer, Status::WaitingForConnection).await;
    assert!(transfer.retries_in().is_some());
    slow.revive();
    session.queue.network_changed();
    reaches(&transfer, Status::Completed).await;
    assert!(fs::read(place.files().join("large.bin")).unwrap() == data);
}

#[tokio::test(flavor = "multi_thread")]
async fn disconnecting_is_not_the_same_as_pausing() {
    let (home, place) = (home(), Place::new("a").await);
    let local = home.path().join("large.bin");
    fs::write(&local, noise(6_000_000)).unwrap();
    let _slow = place.slowly(3_000_000).await;
    let session = Session::start(home.path(), &[&place], rules()).await;
    let transfer = session.upload(&place, &local, Existing::Fail);
    until(|| largest_part(&place.files()) > 1_000_000).await;
    session.queue.disconnected(&place.server);
    reaches(&transfer, Status::WaitingForConnection).await;
    session.queue.network_changed();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(transfer.status(), Status::WaitingForConnection, "nobody wants to be connected");
    place.goes_through(place.sshd.port);
    let (server, client) = session.app.client(&place.server).unwrap();
    session.queue.connected(&server, &client);
    reaches(&transfer, Status::Completed).await;
}

/// On a phone, there may be no time between leaving an app and coming back.
#[tokio::test(flavor = "multi_thread")]
async fn goes_on_even_if_it_was_about_to_wait() {
    let (home, place) = (home(), Place::new("a").await);
    let local = home.path().join("large.bin");
    let data = noise(6_000_000);
    fs::write(&local, &data).unwrap();
    let _slow = place.slowly(3_000_000).await;
    let session = Session::start(home.path(), &[&place], rules()).await;
    let transfer = session.upload(&place, &local, Existing::Fail);
    until(|| largest_part(&place.files()) > 1_000_000).await;
    transfer.suspend();
    transfer.retry(true);
    reaches(&transfer, Status::Completed).await;
    assert!(fs::read(place.files().join("large.bin")).unwrap() == data);

    let other = home.path().join("other.bin");
    fs::write(&other, &data).unwrap();
    let transfer = session.upload(&place, &other, Existing::Fail);
    until(|| largest_part(&place.files()) > 1_000_000).await;
    transfer.pause();
    transfer.retry(true);
    reaches(&transfer, Status::Paused).await;
}

/// Quitting, disconnecting and what phones do to apps all make it wait, but not go on by itself later.
#[tokio::test(flavor = "multi_thread")]
async fn stays_paused_even_if_it_had_no_time_to_stop() {
    for way in ["quit", "disconnect", "suspend"] {
        let (home, place) = (home(), Place::new("a").await);
        let local = home.path().join("large.bin");
        fs::write(&local, noise(6_000_000)).unwrap();
        let _slow = place.slowly(3_000_000).await;
        let session = Session::start(home.path(), &[&place], rules()).await;
        let transfer = session.upload(&place, &local, Existing::Fail);
        until(|| largest_part(&place.files()) > 1_000_000).await;
        transfer.pause();
        match way {
            "disconnect" => session.queue.disconnected(&place.server),
            "suspend" => transfer.suspend(),
            _ => {}
        }
        session.quit().await;
        let session = Session::start(home.path(), &[&place], rules()).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(session.only().status(), Status::Paused, "{way}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn only_closes_connections_that_nobody_else_uses() {
    let (home, place) = (home(), Place::new("a").await);
    let local = home.path().join("a.txt");
    fs::write(&local, "a").unwrap();
    for is_shared in [false, true] {
        let session = Session::start(home.path(), &[&place], rules()).await;
        let transfer = session.upload(&place, &local, Existing::KeepBoth);
        transfer.pause();
        session.quit().await;

        let session = Session::start(home.path(), &[&place], rules()).await;
        session.app.shares.store(is_shared, SeqCst);
        let transfer = session.queue.transfers()[0].clone();
        transfer.resume();
        reaches(&transfer, Status::Completed).await;
        let client = session.app.lent.lock().unwrap().last().unwrap().clone();
        match is_shared {
            false => until(|| client.is_closed()).await,
            true => {
                tokio::time::sleep(Duration::from_millis(300)).await;
                assert!(!client.is_closed());
            }
        }
        session.queue.clear_finished();
        session.quit().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn asks_for_a_password_only_when_somebody_is_there() {
    let (home, place) = (home(), Place::new("a").await);
    let root = place.sshd.root();
    fs::remove_file(root.join("key")).unwrap();
    fs::remove_file(root.join("key.pub")).unwrap();
    common::make_key(&root.join("key"), "sesame");
    fs::copy(root.join("key.pub"), root.join("authorized_keys")).unwrap();
    let file = home.path().join("a.txt");
    fs::write(&file, "hello").unwrap();
    let session = Session::start(home.path(), &[&place], rules()).await;
    let transfer = session.upload(&place, &file, Existing::Fail);
    // Nobody wants to enter it.
    reaches(&transfer, Status::WaitingForUser).await;
    assert_eq!(transfer.need(), Some(Need::SignIn));
    session.quit().await;
    let session = Session::start(home.path(), &[&place], rules()).await;
    let transfer = session.only();
    *session.app.user.password.lock().unwrap() = Some("sesame".into());
    reaches(&transfer, Status::WaitingForUser).await;
    assert_eq!(transfer.need(), Some(Need::SignIn));
    session.queue.network_changed();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(session.app.user.asked.load(SeqCst), 0, "out of the blue");
    transfer.resume();
    reaches(&transfer, Status::Completed).await;
    assert_eq!(session.app.user.asked.load(SeqCst), 1);
    // Nothing of that ends up on the disk.
    session.quit().await;
    for entry in fs::read_dir(home.path()).unwrap().flatten() {
        let data = fs::read(entry.path()).unwrap_or_default();
        assert!(!data.windows(6).any(|window| window == b"sesame"), "{:?}", entry.path());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_is_gone_or_elsewhere_takes_the_user() {
    let (home, place) = (home(), Place::new("a").await);
    let other = Place::new("b").await;
    let file = home.path().join("a.txt");
    fs::write(&file, "hello").unwrap();
    let session = Session::start(home.path(), &[&place], rules()).await;
    session.upload(&place, &file, Existing::Fail).pause();
    session.quit().await;
    let session = Session::start(home.path(), &[], rules()).await;
    let transfer = session.only();
    transfer.resume();
    reaches(&transfer, Status::WaitingForUser).await;
    assert_eq!(transfer.need(), Some(Need::Server));
    session.quit().await;
    // Now it has another address.
    let app = Arc::new(App::default());
    let moved = ServerRef { id: place.server.id.clone(), ..other.server.clone() };
    app.knows(&moved, &place.config);
    let session = Session::with(app, home.path(), rules()).await;
    let transfer = session.only();
    reaches(&transfer, Status::WaitingForUser).await;
    assert_eq!(transfer.need(), Some(Need::Server));
    assert!(names(&place.files()).is_empty());
    transfer.resume();
    reaches(&transfer, Status::Completed).await;
    assert_eq!(transfer.server(), Some(moved));
}

#[tokio::test(flavor = "multi_thread")]
async fn only_does_over_what_has_failed() {
    let (home, place) = (home(), Place::new("a").await);
    let session = Session::start(home.path(), &[&place], rules()).await;
    let transfer = session.begin(Direction::Upload, &place);
    let paths: Vec<_> = ["a", "b", "c"].map(|name| home.path().join(name)).into();
    fs::write(&paths[0], "a").unwrap();
    fs::write(&paths[2], "c").unwrap();
    for path in &paths {
        add_upload(&transfer, &place, path, Existing::Fail);
    }
    transfer.ready();
    reaches(&transfer, Status::Failed).await;
    assert_eq!(names(&place.files()), ["a", "c"]);
    session.queue.clear_finished();
    assert_eq!(session.queue.transfers().len(), 1, "it can still be finished");
    session.quit().await;
    let before = identities(&place.files());
    fs::write(&paths[1], "b").unwrap();
    let session = Session::start(home.path(), &[&place], rules()).await;
    let transfer = session.only();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(transfer.status(), Status::Failed, "trying again by itself is no use");
    assert_eq!(transfer.retry(false), [1]);
    reaches(&transfer, Status::Completed).await;
    let after = identities(&place.files());
    assert!(before.iter().all(|(path, id)| after[path] == *id));
    assert_eq!(after.len(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_that_is_gone_does_not_lose_the_transfer() {
    let (home, place) = (home(), Place::new("a").await);
    fs::write(place.files().join("a.txt"), "hello").unwrap();
    // Like a drive that is not plugged in.
    let drive = home.path().join("drive");
    fs::create_dir(&drive).unwrap();
    let session = Session::start(home.path(), &[&place], rules()).await;
    let transfer = session.download(&place, "a.txt", &drive.join("a.txt"), Existing::Fail);
    transfer.pause();
    session.quit().await;
    fs::remove_dir_all(&drive).unwrap();
    let session = Session::start(home.path(), &[&place], rules()).await;
    let transfer = session.only();
    transfer.resume();
    reaches(&transfer, Status::Failed).await;
    assert!(!drive.exists(), "it would be hidden once the drive is back");
    fs::create_dir(&drive).unwrap();
    transfer.retry(false);
    reaches(&transfer, Status::Completed).await;
    assert_eq!(fs::read(drive.join("a.txt")).unwrap(), b"hello");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_open_question_is_asked_again() {
    for (answer, expected) in
        [(Resolution::Skip, vec!["a.txt"]), (Resolution::KeepBoth, vec!["a 2.txt", "a.txt"])]
    {
        let (home, place) = (home(), Place::new("a").await);
        let file = home.path().join("a.txt");
        fs::write(&file, "new").unwrap();
        fs::write(place.files().join("a.txt"), "old").unwrap();
        let session = Session::start(home.path(), &[&place], rules()).await;
        let transfer = session.upload(&place, &file, Existing::Fail);
        let id = transfer.id();
        reaches(&transfer, Status::WaitingForUser).await;
        assert_eq!(transfer.need(), Some(Need::Conflict));
        session.quit().await;

        let app = Arc::new(App::default());
        app.knows(&place.server, &place.config);
        app.answers.lock().unwrap().push_back(answer);
        let session = Session::with(app, home.path(), rules()).await;
        let resumed = session.only();
        assert_eq!(resumed.id(), id);
        reaches(&resumed, Status::Completed).await;
        assert_eq!(session.app.conflicts.load(SeqCst), 1);
        assert_eq!(names(&place.files()), expected);
        assert_eq!(fs::read(place.files().join("a.txt")).unwrap(), b"old");
        if answer == Resolution::KeepBoth {
            assert_eq!(fs::read(place.files().join("a 2.txt")).unwrap(), b"new");
        }
        session.quit().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn begins_in_order_within_the_limits() {
    let (home, one, two) = (home(), Place::new("one").await, Place::new("two").await);
    let _slow = (one.slowly(500_000).await, two.slowly(500_000).await);
    let file = home.path().join("a.bin");
    fs::write(&file, noise(400_000)).unwrap();
    let rules = Rules { at_once: 3, at_once_per_server: 2, ..rules() };
    let session = Session::start(home.path(), &[&one, &two], rules).await;
    let first: Vec<_> = (0..5).map(|_| session.upload(&one, &file, Existing::KeepBoth)).collect();
    let second: Vec<_> = (0..2).map(|_| session.upload(&two, &file, Existing::KeepBoth)).collect();
    let is_active = |transfer: &Arc<Transfer>| transfer.is_active();
    let active = [&first, &second].map(|all| all.iter().map(is_active).collect::<Vec<_>>());
    assert_eq!(active[0], [true, true, false, false, false]);
    assert_eq!(active[1], [true, false]);
    session.queue.move_before(first[4].id(), Some(first[2].id()));
    let order = |session: &Session| -> Vec<u64> {
        session.queue.transfers().iter().map(|transfer| transfer.id()).collect()
    };
    let ids: Vec<_> = first.iter().map(|transfer| transfer.id()).collect();
    let waiting: Vec<_> = order(&session).into_iter().filter(|id| ids.contains(id)).collect();
    assert_eq!(waiting, [ids[0], ids[1], ids[4], ids[2], ids[3]]);
    session.queue.prioritize(ids[3], true);
    session.queue.pause_all();
    for transfer in first.iter().chain(&second) {
        reaches(transfer, Status::Paused).await;
    }
    let before = order(&session);
    session.quit().await;
    let session = Session::start(home.path(), &[&one, &two], rules).await;
    assert_eq!(order(&session), before);
    assert_eq!(before[0], ids[3]);
    session.queue.resume_all();
    let is_too_much = Arc::new(AtomicBool::new(false));
    while session.queue.transfers().iter().any(|t| t.status() != Status::Completed) {
        let running = session.queue.transfers().iter().filter(|t| t.is_active()).count();
        is_too_much.fetch_or(running > 3, SeqCst);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(!is_too_much.load(SeqCst));
    assert_eq!((names(&one.files()).len(), names(&two.files()).len()), (5, 2));
}

#[tokio::test(flavor = "multi_thread")]
async fn temporary_sources_stay_until_they_are_not_needed() {
    let (home, place) = (home(), Place::new("a").await);
    let staged = home.path().join("staging/1");
    fs::create_dir(&staged).unwrap();
    fs::write(staged.join("shared.txt"), "hello").unwrap();
    let precious = home.path().join("precious");
    fs::write(&precious, "mine").unwrap();
    let session = Session::start(home.path(), &[&place], rules()).await;
    let transfer = session.begin(Direction::Upload, &place);
    transfer.add_baggage(staged.clone());
    transfer.add_baggage(precious.clone());
    add_upload(&transfer, &place, &staged.join("shared.txt"), Existing::Fail);
    transfer.pause();
    transfer.ready();
    session.quit().await;
    let session = Session::start(home.path(), &[&place], rules()).await;
    let baggage = session.queue.baggage().await.unwrap();
    assert!(baggage.contains(&staged) && baggage.len() == 2);
    assert!(staged.exists());
    session.only().resume();
    reaches(&session.only(), Status::Completed).await;
    until(|| !staged.exists()).await;
    assert!(precious.exists(), "it was never ours to remove");
    assert_eq!(names(&place.files()), ["shared.txt"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_never_happens_by_itself_again() {
    let (home, place) = (home(), Place::new("a").await);
    fs::write(place.files().join("a.txt"), "hello").unwrap();
    let session = Session::start(home.path(), &[&place], rules()).await;
    let transfer = session.begin(Direction::Delete, &place);
    let path = place.folder().join("a.txt");
    transfer.add("a.txt".into(), false, Work::Delete { path, kind: EntryKind::File });
    transfer.pause();
    transfer.ready();
    session.quit().await;
    let session = Session::start(home.path(), &[&place], rules()).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(session.queue.transfers().is_empty());
    assert!(place.files().join("a.txt").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn moves_wait_for_the_user_once_they_have_begun() {
    let (home, from, to) = (home(), Place::new("from").await, Place::new("to").await);
    fs::write(from.files().join("large.bin"), noise(6_000_000)).unwrap();
    let slow = from.slowly(2_000_000).await;
    let session = Session::start(home.path(), &[&from, &to], rules()).await;
    let ends = [&to, &from].map(|place| session.app.client(&place.server).unwrap());
    let [there, source] = ends;
    let transfer =
        session.queue.begin(Direction::Move, "there".into(), there, Some(source.clone()));
    let work = Work::Copy {
        from: source.1.into(),
        path: from.folder().join("large.bin"),
        kind: EntryKind::File,
        folder: to.folder(),
        existing: Existing::Fail,
        is_move: true,
    };
    transfer.add("large.bin".into(), false, work);
    transfer.ready();
    until(|| largest_part(&to.files()) > 1_000_000).await;
    session.quit().await;
    drop(slow);
    from.goes_through(from.sshd.port);
    let session = Session::start(home.path(), &[&from, &to], rules()).await;
    let transfer = session.only();
    assert_eq!(transfer.need(), Some(Need::Consent));
    assert!(from.files().join("large.bin").exists());
    transfer.resume();
    reaches(&transfer, Status::Completed).await;
    assert!(names(&from.files()).is_empty());
    assert_eq!(names(&to.files()), ["large.bin"]);
    assert!(fs::read(to.files().join("large.bin")).unwrap() == noise(6_000_000));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_damaged_list_does_not_keep_the_app_from_working() {
    let (home, place) = (home(), Place::new("a").await);
    fs::write(home.path().join("Transfers.db"), noise(20_000)).unwrap();
    let file = home.path().join("a.txt");
    fs::write(&file, "hello").unwrap();
    let session = Session::start(home.path(), &[&place], rules()).await;
    assert!(session.queue.transfers().is_empty());
    reaches(&session.upload(&place, &file, Existing::Fail), Status::Completed).await;
    session.quit().await;
    let session = Session::start(home.path(), &[&place], rules()).await;
    assert_eq!(session.only().status(), Status::Completed);
    assert!(home.path().join("Transfers (damaged).db").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn does_what_the_settings_say() {
    let (home, place) = (home(), Place::new("a").await);
    let proxy = Proxy::start(place.sshd.port, Link::default()).await;
    place.goes_through(proxy.port);
    proxy.kill();
    let file = home.path().join("a.txt");
    fs::write(&file, "hello").unwrap();
    let rules = Rules { retry: false, resume: false, ..rules() };
    let session = Session::start(home.path(), &[&place], rules).await;
    let transfer = session.upload(&place, &file, Existing::Fail);
    reaches(&transfer, Status::Failed).await;
    assert!(transfer.can_retry() && !transfer.is_clearable());
    let held = session.upload(&place, &file, Existing::KeepBoth);
    reaches(&held, Status::Failed).await;
    session.queue.set_rules(Rules { retry: true, ..rules });
    held.resume();
    reaches(&held, Status::WaitingForConnection).await;
    session.quit().await;
    place.goes_through(place.sshd.port);
    let session = Session::start(home.path(), &[&place], rules).await;
    let held = session.queue.transfer(held.id()).unwrap();
    assert_eq!(held.status(), Status::Paused, "nothing goes on by itself");
    held.resume();
    reaches(&held, Status::Completed).await;
    session.quit().await;
    let rules = Rules { history: HistoryRule::UntilQuit, ..rules };
    let session = Session::start(home.path(), &[&place], rules).await;
    assert_eq!(session.only().id(), transfer.id(), "only what is done is forgotten");
}

/// Inside of something that has a small disk of its own, as only root can have one otherwise.
#[tokio::test(flavor = "multi_thread")]
async fn a_full_disk_does_not_lose_anything() {
    let Ok(disk) = std::env::var("STARPORT_SMALL_DISK") else {
        let disk = home();
        let me = std::env::current_exe().unwrap();
        let script = "mount -t tmpfs -o size=4m none \"$STARPORT_SMALL_DISK\" || exit 77; \
                      exec \"$0\" --exact a_full_disk_does_not_lose_anything --nocapture";
        let mut command = Command::new("unshare");
        command.args([
            "--user",
            "--map-current-user",
            "--mount",
            "--keep-caps",
            "sh",
            "-c",
            script,
        ]);
        command.arg(me).env("STARPORT_SMALL_DISK", disk.path());
        match command.output() {
            Ok(output) if output.status.code() == Some(77) || output.status.code() == Some(1) => {
                eprintln!("skipped, as this computer does not allow it: {output:?}");
            }
            Ok(output) => assert!(output.status.success(), "{output:?}"),
            Err(error) => eprintln!("skipped: {error}"),
        }
        return;
    };
    let (home, place, disk) = (home(), Place::new("a").await, PathBuf::from(disk));
    let data = noise(3_000_000);
    fs::write(place.files().join("large.bin"), &data).unwrap();
    fs::write(disk.join("filler"), noise(2_500_000)).unwrap();
    let session = Session::start(home.path(), &[&place], rules()).await;
    let transfer = session.download(&place, "large.bin", &disk.join("large.bin"), Existing::Fail);
    reaches(&transfer, Status::Failed).await;
    assert!(!disk.join("large.bin").exists());
    assert!(transfer.retries_in().is_none(), "that does not make room");
    session.quit().await;
    fs::remove_file(disk.join("filler")).unwrap();
    let session = Session::start(home.path(), &[&place], rules()).await;
    let transfer = session.only();
    assert_eq!(transfer.status(), Status::Failed);
    transfer.retry(false);
    reaches(&transfer, Status::Completed).await;
    assert!(fs::read(disk.join("large.bin")).unwrap() == data);
    assert_eq!(names(&disk), ["large.bin"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn permission_problems_do_not_go_on_forever() {
    let (home, place) = (home(), Place::new("a").await);
    let locked = place.files().join("locked");
    fs::create_dir(&locked).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
    let file = home.path().join("a.txt");
    fs::write(&file, "hello").unwrap();
    let session = Session::start(home.path(), &[&place], rules()).await;
    let transfer = session.begin(Direction::Upload, &place);
    let folder = place.folder().join("locked");
    let work = Work::Upload { local: file, folder, existing: Existing::Fail };
    transfer.add("a.txt".into(), false, work);
    transfer.ready();
    reaches(&transfer, Status::Failed).await;
    assert!(transfer.items()[0].was_denied());
    assert!(transfer.retries_in().is_none());
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
}

#[tokio::test(flavor="multi_thread")]
async fn audit_queue() {
    let (h,p)=(home(),Place::new("a").await);
    let file=h.path().join("Transfers.db");
    Session::start(h.path(),&[&p],rules()).await.quit().await;
    let db=rusqlite::Connection::open(&file).unwrap();
    db.execute_batch("CREATE TRIGGER refuse BEFORE INSERT ON transfers BEGIN SELECT RAISE(ABORT, 'simulated disk failure'); END;").unwrap();
    drop(db);
    fs::set_permissions(&file,fs::Permissions::from_mode(0o644)).unwrap();
    let s=Session::start(h.path(),&[&p],rules()).await;
    let local=h.path().join("demo");
    fs::write(&local,b"test").unwrap();
    let t=s.upload(&p,&local,Existing::Fail);
    reaches(&t,Status::Completed).await;
    assert_eq!(fs::read(p.files().join("demo")).unwrap(),b"test");
    s.quit().await;
    let rows:i64=rusqlite::Connection::open(&file).unwrap().query_row("select count(*) from transfers",[],|row|row.get(0)).unwrap();
    eprintln!("completed upload, rows {rows}, existing db mode {:o}",fs::metadata(file).unwrap().mode()&0o777);
    assert_eq!(rows,0);
}
#[test]
fn audit_identity() {
    let mut a=Address::parse("sftp://alice@host").unwrap();
    let path=RemotePath::from("/site");
    a.ssh_key=Some("key1".into());
    let mut b=a.clone();
    b.ssh_key=Some("key2".into());
    assert!(!a.is_same_connection(&b));
    assert_eq!(a.folder_identity(&path),b.folder_identity(&path));
    eprintln!("identical key for distinct connections {:?}",a.folder_identity(&path));
}
#[test]
fn audit_store() {
    use starport_client::store;
    let h=home();
    let p=h.path().join("Servers.json");
    fs::write(&p,"[\"old\"]").unwrap();
    fs::set_permissions(&p,fs::Permissions::from_mode(0o000)).unwrap();
    let mut list=store::load::<Vec<String>>(h.path(),"Servers");
    assert!(list.is_empty());
    list.push("new".to_owned());
    store::save(h.path(),"Servers",&list).unwrap();
    eprintln!("after read error {:?}",fs::read_to_string(&p));
    assert_eq!(store::load::<Vec<String>>(h.path(),"Servers"),["new"]);
}
