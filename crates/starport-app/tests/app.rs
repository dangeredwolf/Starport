//! The app without its windows, against a real SSH server.

#[path = "../../starport-core/tests/common/bastion.rs"]
mod bastion;
#[path = "../../starport-core/tests/common/mod.rs"]
mod common;

use std::{
    collections::{HashMap, VecDeque},
    fs,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use bastion::Bastion;
use common::{Link, Proxy, Sshd, make_key, names, noise, until};
use starport_app::{
    App, Change, ClearRule, ConflictRule, Connection, End, FileItem, Host, Jump, ModeEdit, Need,
    Phase, Picked, Presence, Question, SavedServer, SavedTunnel, SecretAnswer, SecretPurpose,
    SecretQuestion, SecretStore, SettingChange, Side, SyncMode, SyncOptions, Transfer, TunnelPhase,
    route, status,
};
use starport_core::{
    EntryKind, ErrorKind, Existing, Forward, ForwardKind, RemotePath, Secret, vault,
};

/// Takes the place of the windows, and of the keyring.
#[derive(Default)]
struct Desktop {
    secrets: Mutex<VecDeque<&'static str>>,
    picks: Mutex<VecDeque<Picked>>,
    asked: Mutex<Vec<String>>,
    changes: Mutex<Vec<Change>>,
    keyring: Mutex<HashMap<SecretPurpose, String>>,
    /// Leave questions open until they are taken back.
    is_away: bool,
    /// Who the system says is there, one after another.
    presence: Mutex<VecDeque<Presence>>,
}

#[async_trait]
impl Host for Desktop {
    fn changed(&self, change: Change) {
        self.changes.lock().unwrap().push(change);
    }

    async fn secret(&self, question: SecretQuestion) -> Option<SecretAnswer> {
        self.asked.lock().unwrap().push(question.title);
        let secret = self.secrets.lock().unwrap().pop_front()?;
        Some(SecretAnswer { secret: Secret::new(secret.into()), remember: question.can_remember })
    }

    async fn choose(&self, question: Question) -> Option<Picked> {
        self.asked.lock().unwrap().push(question.title);
        if self.is_away {
            std::future::pending::<()>().await;
        }
        self.picks.lock().unwrap().pop_front()
    }

    async fn confirm_presence(&self) -> Presence {
        self.asked.lock().unwrap().push("Is it you?".into());
        self.presence.lock().unwrap().pop_front().unwrap_or(Presence::Declined)
    }
}

#[async_trait]
impl SecretStore for Desktop {
    async fn load(&self, purpose: &SecretPurpose) -> Option<Secret> {
        self.keyring.lock().unwrap().get(purpose).cloned().map(Secret::new)
    }

    async fn save(&self, purpose: &SecretPurpose, secret: &Secret) {
        self.keyring.lock().unwrap().insert(purpose.clone(), secret.to_string());
    }
}

struct Setup {
    server: Sshd,
    desktop: Arc<Desktop>,
    app: App,
    connection: Arc<Connection>,
}

const GO_ON: Picked = Picked { index: 0, option: false };

impl Setup {
    /// A server that is known already.
    async fn new() -> Self {
        let server = Sshd::start("").await;
        server.introduce(server.port);
        Self::with(server, Desktop::default(), "", None)
    }

    fn with(server: Sshd, desktop: Desktop, options: &str, port: Option<u16>) -> Self {
        let desktop = Arc::new(desktop);
        let config = server.target(port.unwrap_or(server.port), options).config_file;
        let settings = server.root().join("settings");
        let app = App::new(settings, config, desktop.clone(), desktop.clone());
        let saved = SavedServer {
            host: "test".into(),
            folder: server.files().to_string_lossy().into(),
            ..Default::default()
        };
        app.save_server(saved.clone()).unwrap();
        let connection = app.open(&saved).unwrap();
        Self { server, desktop, app, connection }
    }

    fn folder(&self) -> RemotePath {
        RemotePath::new(self.server.files().to_str().unwrap())
    }

    async fn list(&self) -> starport_core::Result<Arc<Vec<FileItem>>> {
        self.connection.clone().contents(self.folder(), true).await
    }

    fn asked(&self) -> Vec<String> {
        std::mem::take(&mut self.desktop.asked.lock().unwrap())
    }

    fn pick(&self, picks: &[Picked]) {
        self.desktop.picks.lock().unwrap().extend(picks);
    }

    /// Files next to the server's, to be uploaded.
    fn local(&self, files: &[(&str, &str)]) -> Vec<PathBuf> {
        let folder = self.server.root().join("local");
        fs::create_dir_all(&folder).unwrap();
        let write = |(name, content): &(&str, &str)| {
            fs::write(folder.join(name), content).unwrap();
            folder.join(name)
        };
        files.iter().map(write).collect()
    }

    fn has_changed(&self, matches: impl Fn(&Change) -> bool) -> bool {
        self.desktop.changes.lock().unwrap().iter().any(matches)
    }
}

#[tokio::test]
async fn some_servers_want_to_know_who_is_there() {
    let setup = Setup::new().await;
    let app = &setup.app;
    let says = |presence: &[Presence]| setup.desktop.presence.lock().unwrap().extend(presence);
    let open = setup.connection.server();
    let guarded = SavedServer { requires_presence: true, ..open.clone() };

    // Turning it on takes one try, so that nobody locks themselves out.
    says(&[Presence::Unavailable, Presence::Declined, Presence::Confirmed]);
    app.may_change_server(open.id, Some(&guarded)).await.unwrap_err();
    assert!(!app.may_change_server(open.id, Some(&guarded)).await.unwrap());
    assert!(app.may_change_server(open.id, Some(&guarded)).await.unwrap());
    app.save_server(guarded.clone()).unwrap();
    assert_eq!(setup.asked().len(), 3);

    app.close(&setup.connection);
    let connection = app.open(&guarded).unwrap();
    let list = || connection.clone().contents(setup.folder(), true);
    says(&[Presence::Declined, Presence::Confirmed]);
    assert_eq!(list().await.unwrap_err().kind, ErrorKind::Cancelled);
    list().await.unwrap();
    list().await.unwrap();
    assert_eq!(setup.asked().len(), 2, "not again until the user disconnects");

    // Entering the same server once more is not a way around it.
    let twin = SavedServer { host: "TEST".into(), ..open.clone() };
    let twin = SavedServer { id: SavedServer::default().id, ..twin };
    let error = app.open(&twin).unwrap().contents(setup.folder(), true).await.unwrap_err();
    assert_eq!((error.kind, setup.asked().len()), (ErrorKind::Cancelled, 1));

    // Neither is changing or removing it, but what does not matter needs no confirmation.
    let renamed = SavedServer { name: "Secret".into(), ..guarded.clone() };
    assert!(app.may_change_server(open.id, Some(&renamed)).await.unwrap());
    assert!(setup.asked().is_empty());
    let moved = SavedServer { host: "elsewhere".into(), ..guarded.clone() };
    for replacement in [None, Some(&open), Some(&moved)] {
        assert!(!app.may_change_server(open.id, replacement).await.unwrap());
        says(&[Presence::Unavailable]);
        assert!(app.may_change_server(open.id, replacement).await.unwrap());
        assert_eq!(setup.asked().len(), 2);
    }
}

async fn ended(transfer: &Transfer) {
    for item in transfer.items() {
        let _ = item.end().await;
    }
    until(|| !transfer.is_active()).await;
}

#[tokio::test]
async fn takes_over_servers_from_other_apps() {
    let folder = tempfile::tempdir().unwrap();
    let desktop = Arc::new(Desktop::default());
    let app = App::new(folder.path().join("settings"), None, desktop.clone(), desktop.clone());
    let file = folder.path().join("WinSCP.ini");
    fs::write(&file, "[Sessions\\a/Bakery]\nHostName=bakery.example.com\nUserName=me\n").unwrap();
    let bookmarks = app.read_bookmarks(vec![file.clone()]).await.unwrap();
    app.import_bookmarks(bookmarks.found).unwrap();
    let servers = app.servers();
    assert_eq!(
        (servers[0].title(), &servers[0].subtitle()[..]),
        ("Bakery", "me@bakery.example.com")
    );
    assert!(desktop.changes.lock().unwrap().iter().any(|change| matches!(change, Change::Servers)));
    let again = app.read_bookmarks(vec![file]).await.unwrap();
    assert!(again.found.is_empty() && again.note().contains("already"));
}

#[tokio::test]
async fn asks_about_new_servers_once() {
    let server = Sshd::start("").await;
    fs::write(server.files().join("page.html"), "hello").unwrap();
    let setup = Setup::with(server, Desktop::default(), "", None);

    let error = setup.list().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Untrusted, "{error}");
    assert_eq!(setup.asked().len(), 1);
    assert!(!setup.connection.is_established());

    setup.pick(&[GO_ON]);
    let items = setup.list().await.unwrap();
    assert_eq!(items[0].name, "page.html");
    assert_eq!(items[0].size, Some(5));
    assert_eq!(setup.asked(), ["Trust the server “test” (127.0.0.1)?"].map(String::from));
    assert!(setup.connection.is_established());
    assert_eq!(setup.connection.last_known_contents(&setup.folder()), Some(items));

    setup.list().await.unwrap();
    assert!(setup.asked().is_empty());
}

#[tokio::test]
async fn remembers_what_the_server_accepted() {
    let server = Sshd::start("").await;
    server.introduce(server.port);
    fs::remove_file(server.root().join("key")).unwrap();
    make_key(&server.root().join("key"), "open sesame");
    fs::copy(server.root().join("key.pub"), server.root().join("authorized_keys")).unwrap();
    let desktop = Desktop::default();
    desktop.secrets.lock().unwrap().extend(["wrong", "open sesame"]);
    let setup = Setup::with(server, desktop, "", None);

    setup.list().await.unwrap();
    let expected = ["Passphrase for your SSH key", "That passphrase was not correct"];
    assert_eq!(setup.asked(), expected.map(String::from));
    until(|| !setup.desktop.keyring.lock().unwrap().is_empty()).await;
    let saved: Vec<_> = setup.desktop.keyring.lock().unwrap().values().cloned().collect();
    assert_eq!(saved, ["open sesame"], "and not the wrong one");

    setup.app.close(&setup.connection);
    let again = setup.app.open(&setup.connection.server()).unwrap();
    again.contents(setup.folder(), false).await.unwrap();
    assert!(setup.asked().is_empty());
}

#[tokio::test]
async fn disconnecting_takes_questions_back() {
    let server = Sshd::start("").await;
    let desktop = Desktop { is_away: true, ..Default::default() };
    let setup = Setup::with(server, desktop, "", None);
    let waiting = tokio::spawn(setup.connection.clone().contents(setup.folder(), false));
    until(|| !setup.desktop.asked.lock().unwrap().is_empty()).await;
    setup.app.close(&setup.connection);
    let result = tokio::time::timeout(Duration::from_secs(2), waiting).await;
    assert_eq!(result.expect("ends").unwrap().unwrap_err().kind, ErrorKind::Cancelled);
    assert!(setup.app.connections().is_empty());
}

#[tokio::test]
async fn windows_share_a_listing() {
    let server = Sshd::start("").await;
    let link = Link { delay: Duration::from_millis(40), ..Default::default() };
    let proxy = Proxy::start(server.port, link).await;
    server.introduce(proxy.port);
    let setup = Setup::with(server, Desktop::default(), "", Some(proxy.port));
    let ask = |fresh| setup.connection.clone().contents(setup.folder(), fresh);
    let (a, b) = tokio::join!(ask(false), ask(false));
    assert!(Arc::ptr_eq(&a.unwrap(), &b.unwrap()));

    // Going elsewhere before the answer is there does not throw the connection away.
    let before = proxy.connections();
    for _ in 0..5 {
        let _ = tokio::time::timeout(Duration::from_millis(5), ask(true)).await;
    }
    ask(true).await.unwrap();
    assert_eq!(proxy.connections(), before);
}

#[tokio::test]
async fn uploads_downloads_and_deletes() {
    let setup = Setup::new().await;
    let files = setup.local(&[("a.txt", "one"), ("b.txt", "three")]);
    let transfer = setup.app.upload(files, &setup.folder(), &setup.connection);
    ended(&transfer).await;
    assert_eq!(names(&setup.server.files()), ["a.txt", "b.txt"]);
    let said = status(&transfer);
    assert_eq!(said.title, "Uploaded 2 items to “files”");
    assert_eq!(said.detail, "2 files, 8 bytes");
    let folder = setup.folder();
    until(|| setup.has_changed(|c| matches!(c, Change::Folder(_, path) if *path == folder))).await;

    let items = setup.list().await.unwrap();
    let all: Vec<_> =
        items.iter().map(|item| (folder.join(&item.raw_name), item.clone())).collect();
    let target = setup.server.root().join("downloads");
    fs::create_dir(&target).unwrap();
    let transfer = setup.app.download(all.clone(), &setup.connection, &target, Existing::KeepBoth);
    ended(&transfer).await;
    assert_eq!(names(&target), ["a.txt", "b.txt"]);
    assert_eq!(transfer.saved_files().len(), 2);
    assert!(!transfer.can_retry());

    ended(&setup.app.delete(all, &setup.connection)).await;
    assert!(names(&setup.server.files()).is_empty());
    assert_eq!(setup.app.transfers().len(), 3);
    setup.app.clear_finished_transfers();
    assert!(setup.app.transfers().is_empty());
    assert!(setup.asked().is_empty());
}

#[tokio::test]
#[ignore = "needs tests/servers"]
async fn what_was_denied_can_be_done_with_sudo() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("ssh_config");
    let known = dir.path().join("known_hosts");
    fs::write(&config, format!("Host *\n  UserKnownHostsFile {}\n", known.display())).unwrap();
    let desktop = Arc::new(Desktop::default());
    desktop.picks.lock().unwrap().push_back(GO_ON);
    desktop.secrets.lock().unwrap().push_back("wonderland");
    let settings = dir.path().join("settings");
    let app = App::new(settings, Some(config), desktop.clone(), desktop.clone());
    let saved = SavedServer {
        host: "127.0.0.1".into(),
        port: Some(2125),
        user: "alice".into(),
        ..Default::default()
    };
    let ordinary = app.open(&saved).unwrap();
    ordinary.clone().contents("/tmp".into(), true).await.unwrap();
    let elevated = || async {
        let prompt = ordinary.prepare_sudo().await.unwrap();
        ordinary.clone().elevated(prompt, Secret::new("wonderland".into()), false).await.unwrap()
    };

    // One folder that belongs to root, and one that does not.
    let shared = RemotePath::from("/tmp").join(format!("test-{}", std::process::id()));
    let (theirs, ours) = (shared.join("theirs"), shared.join("ours"));
    ordinary.make_folder(&shared).await.unwrap();
    ordinary.make_folder(&ours).await.unwrap();
    let root = elevated().await;
    root.make_folder(&theirs).await.unwrap();
    root.make_folder(&theirs.join("inner")).await.unwrap();

    let edit = ModeEdit::parse("711").unwrap();
    let paths = [ours.clone(), theirs.clone()];
    let error = ordinary.set_modes(&paths, edit).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::PermissionDenied, "{error}");
    root.set_modes(&paths, edit).await.unwrap();
    assert_eq!(root.modes(&paths).await.unwrap(), edit);

    // Only the owner can look into these, and only root owns one of them.
    let search = ordinary.search(shared.clone(), "INNER", false, None);
    let done = || async {
        let mut state = search.state();
        while state.is_running {
            state = search.changed(state.revision).await.unwrap();
        }
        state
    };
    let state = done().await;
    assert!(state.was_denied && state.missed == 1 && state.hits.is_empty(), "{state:?}");
    root.go_on_searching(&search);
    let state = done().await;
    assert_eq!((state.missed, state.hits.len()), (0, 1), "{state:?}");
    assert_eq!(state.hits[0].path, theirs.join("inner"));
    drop(search);
    root.end_sudo();

    let items = ordinary.clone().contents(shared.clone(), true).await.unwrap();
    let all = items.iter().map(|item| (shared.join(&item.raw_name), item.clone())).collect();
    let first = app.delete(all, &ordinary);
    first.ended().await;
    let denied: Vec<_> = first.denied().iter().map(|item| item.name.clone()).collect();
    assert_eq!(denied, ["theirs"]);
    let root = elevated().await;
    let retry = app.redo_denied(&first, &root).unwrap();
    retry.ended().await;
    assert!(retry.problems().is_empty(), "{:?}", retry.problems());
    assert!(app.redo_denied(&first, &root).is_none(), "it is done already");
    assert_eq!(app.transfers().len(), 1, "it takes the place of the first");

    // The same for uploads, of which one may be fine.
    root.make_folder(&theirs).await.unwrap();
    let local = dir.path().join("folder");
    fs::create_dir(&local).unwrap();
    fs::write(local.join("file"), "text").unwrap();
    let first = app.upload(vec![local], &theirs, &ordinary);
    first.ended().await;
    assert_eq!(first.denied().len(), 1, "{:?}", first.problems());
    let retry = app.redo_denied(&first, &root).unwrap();
    retry.ended().await;
    assert!(retry.problems().is_empty(), "{:?}", retry.problems());
    let there = root.clone().contents(theirs.join("folder"), true).await.unwrap();
    assert_eq!(there.iter().map(|item| item.name.as_str()).collect::<Vec<_>>(), ["file"]);
    let items = ordinary.clone().contents(shared.clone(), true).await.unwrap();
    let all = items.iter().map(|item| (shared.join(&item.raw_name), item.clone())).collect();
    app.delete(all, &root).ended().await;

    assert!(!root.is_sudo_over() && !ordinary.is_sudo_over(), "it was just used");
    root.end_sudo();
    assert!(ordinary.clone().contents(shared.clone(), true).await.unwrap().is_empty());
}

#[tokio::test]
async fn asks_before_replacing() {
    let setup = Setup::new().await;
    let on_server = |name: &str| fs::read_to_string(setup.server.files().join(name)).unwrap();
    for name in ["a", "b", "c"] {
        fs::write(setup.server.files().join(name), "old").unwrap();
    }
    let files = setup.local(&[("a", "new"), ("b", "new"), ("c", "new")]);
    let upload =
        |files: &[PathBuf]| setup.app.upload(files.to_vec(), &setup.folder(), &setup.connection);

    // One answer for all.
    setup.pick(&[Picked { index: 1, option: true }]);
    ended(&upload(&files)).await;
    assert_eq!(setup.asked().len(), 1);
    assert_eq!(names(&setup.server.files()), ["a", "a 2", "b", "b 2", "c", "c 2"]);
    assert_eq!((on_server("a"), on_server("a 2")), ("old".into(), "new".into()));

    setup.pick(&[GO_ON]);
    ended(&upload(&files[..1])).await;
    assert_eq!(on_server("a"), "new");

    // To cancel is not a failure. With nothing else to go on with, it is not to skip either.
    setup.pick(&[Picked { index: 2, option: false }]);
    let transfer = upload(&files[1..2]);
    ended(&transfer).await;
    assert_eq!(on_server("b"), "old");
    assert!(transfer.problems().is_empty() && !transfer.has_failed());
    assert_eq!(status(&transfer).title, "Stopped: “b”");

    setup.pick(&[Picked { index: 2, option: true }]);
    let transfer = upload(&files[1..]);
    ended(&transfer).await;
    assert_eq!(status(&transfer).title, "Skipped 2 items");
    assert_eq!(transfer.totals().files, 0);
    assert!(transfer.problems().is_empty() && !transfer.can_retry());

    let mixed = setup.local(&[("b", "new"), ("d", "new")]);
    setup.pick(&[Picked { index: 2, option: false }]);
    let transfer = upload(&mixed);
    ended(&transfer).await;
    assert_eq!(status(&transfer).title, "Uploaded “d” to “files”");
    assert_eq!(status(&transfer).detail, "1 file, 3 bytes – 1 skipped");

    // Dismissing the question stops everything.
    let transfer = upload(&files[1..]);
    ended(&transfer).await;
    assert!(transfer.was_cancelled());
    assert_eq!((on_server("b"), on_server("c")), ("old".into(), "old".into()));
}

#[tokio::test]
async fn does_not_ask_if_the_answer_is_known() {
    let setup = Setup::new().await;
    let files = setup.server.files();
    fs::write(files.join("a.txt"), "theirs").unwrap();
    let upload = async |value| {
        setup.app.change_setting(SettingChange::Conflicts { value });
        let local = setup.local(&[("a.txt", "ours")]);
        let transfer = setup.app.upload(local, &setup.folder(), &setup.connection);
        ended(&transfer).await;
        status(&transfer).title
    };
    let theirs = || fs::read_to_string(files.join("a.txt")).unwrap();
    assert_eq!(upload(ConflictRule::Skip).await, "Skipped “a.txt”");
    assert_eq!(theirs(), "theirs");
    upload(ConflictRule::KeepBoth).await;
    assert_eq!(names(&files), ["a 2.txt", "a.txt"]);
    assert_eq!(theirs(), "theirs");
    upload(ConflictRule::Replace).await;
    assert_eq!(theirs(), "ours");
    assert!(setup.asked().is_empty());
}

#[tokio::test]
async fn clears_what_is_done() {
    let setup = Setup::new().await;
    let upload = |files| setup.app.upload(files, &setup.folder(), &setup.connection);
    let failed = upload(vec![setup.server.root().join("missing")]);
    let old = upload(setup.local(&[("old", "")]));
    ended(&old).await;
    ended(&failed).await;
    assert_eq!(setup.app.transfers().len(), 2);

    // Also what is there already, but not what the user should know about.
    setup.app.change_setting(SettingChange::ClearTransfers { value: ClearRule::WhenDone });
    let new = upload(setup.local(&[("new", "")]));
    ended(&new).await;
    assert!(setup.app.transfers().iter().any(|transfer| transfer.id == new.id));
    until(|| setup.app.transfers().len() == 1).await;
    assert_eq!(setup.app.transfers()[0].id, failed.id);
    // Those who were told before that there are more have to hear of it.
    assert!(setup.has_changed(|change| matches!(change, Change::Transfers)));
}

#[tokio::test]
async fn tries_again_what_failed() {
    let setup = Setup::new().await;
    let files = setup.local(&[("a", "one")]);
    let missing = setup.folder().join("missing");
    let transfer = setup.app.upload(files, &missing, &setup.connection);
    ended(&transfer).await;
    assert!(transfer.has_failed() && transfer.can_retry());
    let said = status(&transfer);
    assert_eq!(said.title, "Couldn't upload “a” to “missing”");
    assert!(said.is_problem);
    until(|| setup.has_changed(|change| matches!(change, Change::Failed(_)))).await;

    fs::create_dir(setup.server.files().join("missing")).unwrap();
    transfer.retry();
    ended(&transfer).await;
    assert!(transfer.problems().is_empty(), "{:?}", transfer.problems());
    assert_eq!(names(&setup.server.files().join("missing")), ["a"]);
}

/// Not every file system can have both, and in object storage they may even be called the same.
#[tokio::test]
async fn downloads_do_not_replace_each_other() {
    let setup = Setup::new().await;
    fs::write(setup.server.files().join("one"), "first").unwrap();
    fs::write(setup.server.files().join("two"), "second").unwrap();
    let folder = setup.folder();
    let items = setup.list().await.unwrap();
    let mut files: Vec<_> =
        items.iter().map(|item| (folder.join(&item.raw_name), item.clone())).collect();
    files.sort_by(|(one, _), (other, _)| one.as_bytes().cmp(other.as_bytes()));
    for ((_, item), name) in files.iter_mut().zip(["README.md", "readme.md"]) {
        item.raw_name = name.into();
    }
    let target = setup.server.root().join("downloads");
    fs::create_dir(&target).unwrap();
    ended(&setup.app.download(files, &setup.connection, &target, Existing::Replace)).await;
    assert_eq!(fs::read_to_string(target.join("README.md")).unwrap(), "first");
    assert_eq!(fs::read_to_string(target.join("readme 2.md")).unwrap(), "second");
}

#[tokio::test]
async fn stops_and_reports_progress() {
    let server = Sshd::start("").await;
    let link = Link { bytes_per_second: Some(2_000_000), ..Default::default() };
    let proxy = Proxy::start(server.port, link).await;
    server.introduce(proxy.port);
    fs::write(server.files().join("large"), noise(20_000_000)).unwrap();
    let setup = Setup::with(server, Desktop::default(), "", Some(proxy.port));
    let large = setup.list().await.unwrap()[0].clone();
    let target = setup.server.root().join("downloads");
    fs::create_dir(&target).unwrap();
    let file = vec![(setup.folder().join("large"), large)];
    let transfer = setup.app.download(file, &setup.connection, &target, Existing::Fail);
    until(|| transfer.progress().speed.is_some()).await;
    assert!(setup.has_changed(|change| matches!(change, Change::Progress)));
    assert!(status(&transfer).progress.unwrap() < 1.0);

    transfer.cancel();
    ended(&transfer).await;
    assert!(transfer.was_cancelled() && transfer.can_retry());
    until(|| names(&target).is_empty()).await;
}

#[tokio::test]
async fn goes_on_once_the_user_connects_again() {
    let server = Sshd::start("").await;
    let link = Link { bytes_per_second: Some(4_000_000), ..Default::default() };
    let proxy = Proxy::start(server.port, link).await;
    server.introduce(proxy.port);
    let data = noise(8_000_000);
    fs::write(server.files().join("large"), &data).unwrap();
    let setup = Setup::with(server, Desktop::default(), "", Some(proxy.port));
    let large = setup.list().await.unwrap()[0].clone();
    let target = setup.server.root().join("downloads");
    fs::create_dir(&target).unwrap();
    let file = vec![(setup.folder().join("large"), large)];
    let transfer = setup.app.download(file, &setup.connection, &target, Existing::Fail);
    until(|| transfer.totals().bytes_done > 0).await;
    #[cfg(target_os = "linux")]
    assert_eq!(setup.app.quit_warning(), None);
    let saved = setup.connection.server();
    setup.app.close(&setup.connection);
    until(|| transfer.phase() == Phase::WaitingForConnection).await;
    assert!(status(&transfer).detail.starts_with("Waiting for “test”"), "{:?}", status(&transfer));
    setup.app.clear_finished_transfers();
    assert_eq!(setup.app.transfers().len(), 1);

    let connection = setup.app.open(&saved).unwrap();
    connection.clone().contents(setup.folder(), true).await.unwrap();
    assert!(transfer.involves(&connection));
    ended(&transfer).await;
    assert!(fs::read(target.join("large")).unwrap() == data);
}

#[tokio::test]
async fn transfers_are_there_the_next_time() {
    let setup = Setup::new().await;
    let files = setup.local(&[("a", "one"), ("b", "two")]);
    let transfer = setup.app.upload(files, &setup.folder(), &setup.connection);
    transfer.pause();
    until(|| transfer.phase() == Phase::Paused || transfer.is_over()).await;
    fs::write(setup.server.files().join("c"), "").unwrap();
    let paused =
        setup.app.upload(setup.local(&[("c", "three")]), &setup.folder(), &setup.connection);
    paused.pause();
    until(|| paused.phase() == Phase::Paused).await;
    setup.app.stop_transfers().await;

    let desktop = Arc::new(Desktop::default());
    let config = setup.server.target(setup.server.port, "").config_file;
    let folder = setup.server.root().join("settings");
    let app = App::new(folder, config, desktop.clone(), desktop.clone());
    app.transfers_loaded().await;
    let paused = app.transfer(paused.id).unwrap();
    assert_eq!(status(&paused).title, "Uploading “c” to “files”");
    assert_eq!(status(&paused).detail, "Paused");
    assert_eq!(route(&paused), "To “files” on “test”");
    assert!(app.connections().is_empty());
    desktop.picks.lock().unwrap().push_back(Picked { index: 1, option: false });
    paused.retry();
    ended(&paused).await;
    assert_eq!(status(&paused).title, "Uploaded “c” to “files”");
    assert!(names(&setup.server.files()).contains(&"c 2".to_owned()));
    assert!(app.connections().is_empty(), "nobody has opened it");
    let parts = paused.parts(10).await;
    assert_eq!((parts.parts.len(), parts.others), (1, 0));
    assert_eq!(parts.parts[0].status.detail, "Done");
}

/// Two servers in one app, with a folder and a file on the first. Also the connection to the second.
async fn with_another(bytes_per_second: Option<u64>) -> (Setup, Sshd, Arc<Connection>) {
    let (server, other) = tokio::join!(Sshd::start(""), Sshd::start(""));
    let link = Link { bytes_per_second, ..Default::default() };
    let proxy = Proxy::start(server.port, link).await;
    server.introduce(proxy.port);
    other.introduce(other.port);
    fs::create_dir(server.files().join("site")).unwrap();
    fs::write(server.files().join("site/index.html"), "hello").unwrap();
    fs::write(server.files().join("large"), noise(6_000_000)).unwrap();
    let setup = Setup::with(server, Desktop::default(), "", Some(proxy.port));
    // Both are in the same configuration file, by different names.
    let config = setup.server.target(proxy.port, "").config_file.unwrap();
    let more = fs::read_to_string(other.target(other.port, "").config_file.unwrap()).unwrap();
    let mut all = fs::read_to_string(&config).unwrap();
    all += &more.replacen("Host test", "Host other", 1);
    fs::write(&config, all).unwrap();
    let saved = SavedServer {
        host: "other".into(),
        folder: other.files().to_string_lossy().into(),
        ..Default::default()
    };
    let connection = setup.app.open(&saved).unwrap();
    // It has to outlive the connections.
    std::mem::forget(proxy);
    (setup, other, connection)
}

#[tokio::test]
async fn copies_and_moves_to_another_server() {
    let (setup, other, connection) = with_another(None).await;
    let (from, to) = (setup.folder(), RemotePath::new(other.files().to_str().unwrap()));
    let items = setup.list().await.unwrap();
    let all: Vec<_> = items.iter().map(|item| (from.join(&item.raw_name), item.clone())).collect();
    let run = async |is_move| {
        let files = all.clone();
        let transfer = setup.app.copy(files, &setup.connection, &to, &connection, is_move);
        ended(&transfer).await;
        assert!(transfer.problems().is_empty(), "{:?}", transfer.problems());
        status(&transfer)
    };
    assert_eq!(run(false).await.title, "Copied 2 items to “files”");
    assert_eq!(names(&setup.server.files()), ["large", "site"]);
    assert_eq!(names(&other.files()), ["large", "site"]);
    let is_seen = |connection: &Arc<Connection>, folder: &RemotePath| {
        setup.has_changed(|change| {
            matches!(change, Change::Folder(c, path)
                if Arc::ptr_eq(c, connection) && path == folder)
        })
    };
    until(|| is_seen(&connection, &to)).await;
    assert!(!is_seen(&setup.connection, &from));

    // The second time, the names are taken.
    setup.pick(&[Picked { index: 0, option: true }]);
    let said = run(true).await;
    assert_eq!(said.title, "Moved 2 items to “files”");
    assert_eq!(said.detail, "2 files, 6.0 MB");
    assert_eq!(setup.asked().len(), 1);
    assert!(names(&setup.server.files()).is_empty());
    assert_eq!(fs::read_to_string(other.files().join("site/index.html")).unwrap(), "hello");
    until(|| is_seen(&setup.connection, &from)).await;
}

#[tokio::test]
async fn disconnecting_from_either_server_stops_a_move() {
    for is_source in [true, false] {
        let (setup, other, connection) = with_another(Some(1_000_000)).await;
        let to = RemotePath::new(other.files().to_str().unwrap());
        let items = setup.list().await.unwrap();
        let large = items.iter().find(|item| item.name == "large").unwrap().clone();
        let files = vec![(setup.folder().join("large"), large)];
        let transfer = setup.app.copy(files, &setup.connection, &to, &connection, true);
        until(|| transfer.totals().bytes_done > 0).await;
        assert_eq!(status(&transfer).title, "Moving “large” to “files”");
        setup.app.close(if is_source { &setup.connection } else { &connection });
        until(|| transfer.phase() == Phase::WaitingForConnection).await;
        assert_eq!(names(&setup.server.files()), ["large", "site"]);
        assert!(!names(&other.files()).contains(&"large".into()));
        // Connecting again does not take that for consent to delete anything.
        let gone = if is_source { &setup.connection } else { &connection };
        let folder = if is_source { setup.folder() } else { to.clone() };
        let again = setup.app.open(&gone.server()).unwrap();
        again.contents(folder, true).await.unwrap();
        until(|| transfer.need() == Some(Need::Consent)).await;
        transfer.cancel();
        ended(&transfer).await;
        assert!(transfer.was_cancelled());
        until(|| names(&other.files()).is_empty()).await;
    }
}

#[tokio::test]
async fn creating_a_symlink_notifies_the_folder() {
    let setup = Setup::new().await;
    let folder = setup.folder();
    fs::create_dir(setup.server.files().join("dir")).unwrap();
    let link = folder.join("link");
    assert!(setup.connection.supports_symlinks());
    setup.connection.symlink(&link, "dir").await.unwrap();
    assert!(
        setup.has_changed(|change| matches!(change, Change::Folder(_, path) if path == &folder))
    );
    assert!(setup.connection.is_folder(&link).await.unwrap());
    assert_eq!(setup.connection.resolve(&link).await.unwrap(), folder.join("dir"));
}

#[tokio::test]
async fn renames_without_replacing() {
    let setup = Setup::new().await;
    let folder = setup.folder();
    fs::create_dir(setup.server.files().join("old")).unwrap();
    fs::write(setup.server.files().join("taken"), "").unwrap();
    setup.connection.clone().contents(folder.join("old"), false).await.unwrap();
    let error = setup
        .connection
        .rename(&folder.join("old"), EntryKind::Directory, &folder.join("taken"))
        .await;
    assert_eq!(error.unwrap_err().kind, ErrorKind::AlreadyExists);

    setup
        .connection
        .rename(&folder.join("old"), EntryKind::Directory, &folder.join("new"))
        .await
        .unwrap();
    assert_eq!(names(&setup.server.files()), ["new", "taken"]);
    assert!(setup.connection.last_known_contents(&folder.join("old")).is_none());
    assert!(setup.has_changed(
        |change| matches!(change, Change::Moved(_, _, to) if *to == folder.join("new"))
    ));

    setup.connection.make_folder(&folder.join("more")).await.unwrap();
    assert!(setup.connection.is_folder(&folder.join("more")).await.unwrap());
    assert!(!setup.connection.is_folder(&folder.join("taken")).await.unwrap());
}

#[tokio::test]
async fn permissions_are_shown_again_once_they_are_changed() {
    use std::os::unix::fs::PermissionsExt;

    let setup = Setup::new().await;
    let file = setup.server.files().join("script");
    fs::write(&file, "").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(setup.connection.has_permissions());
    let paths = [setup.folder().join("script")];
    let edit = setup.connection.modes(&paths).await.unwrap().with(0o111, true);
    setup.connection.set_modes(&paths, edit).await.unwrap();
    assert!(setup.has_changed(
        |change| matches!(change, Change::Folder(_, folder) if *folder == setup.folder())
    ));
    assert_eq!(setup.list().await.unwrap()[0].permissions().as_deref(), Some("rwxr-xr-x"));
}

/// What a file manager does while something is dragged over it, and then dropped.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn other_apps_can_read_what_is_dragged() {
    use std::os::unix::fs::MetadataExt;

    let setup = Setup::new().await;
    let files = setup.server.files();
    let large = noise(3_000_000);
    fs::write(files.join("large file.bin"), &large).unwrap();
    fs::write(files.join("empty"), "").unwrap();
    fs::create_dir_all(files.join("site/images")).unwrap();
    fs::write(files.join("site/index.html"), "<html>").unwrap();
    fs::write(files.join("site/images/a.png"), "png").unwrap();
    std::os::unix::fs::symlink("index.html", files.join("site/link.html")).unwrap();
    std::os::unix::fs::symlink("..", files.join("site/loop")).unwrap();
    std::os::unix::fs::symlink("site", files.join("current")).unwrap();
    std::os::unix::fs::symlink("site/index.html", files.join("top-link.html")).unwrap();
    std::os::unix::fs::symlink("missing", files.join("broken")).unwrap();
    let items = setup.list().await.unwrap();
    let all: Vec<_> =
        items.iter().map(|item| (setup.folder().join(&item.raw_name), item.clone())).collect();
    let paths = setup.app.offer(all, &setup.connection).unwrap();
    let app = setup.app.clone();
    let target = setup.server.root().join("dropped");
    let link_target = setup.server.root().join("dropped-link");

    let folder = tokio::task::spawn_blocking(move || {
        let path = |name: &str| paths.iter().find(|path| path.ends_with(name)).unwrap().clone();
        let metadata = fs::metadata(path("large file.bin")).unwrap();
        assert_eq!((metadata.len(), metadata.mode() & 0o777), (3_000_000, 0o644));
        assert_eq!(names(&path("site")), ["images", "index.html", "link.html"]);
        assert!(fs::metadata(path("current")).unwrap().is_dir());
        let top_link = fs::metadata(path("top-link.html")).unwrap();
        assert!(top_link.is_file());
        assert_eq!(top_link.len(), 6);
        assert_eq!(fs::metadata(path("broken")).unwrap_err().kind(), std::io::ErrorKind::NotFound);
        fs::File::open(path("large file.bin")).unwrap();
        assert!(app.transfers().is_empty(), "nothing is downloaded for merely looking");

        assert_eq!(fs::read(path("large file.bin")).unwrap(), large);
        assert_eq!(fs::read(path("empty")).unwrap(), b"");
        assert_eq!(fs::read(path("top-link.html")).unwrap(), b"<html>");
        common::run(std::process::Command::new("cp").arg("-r").arg(path("site")).arg(&target));
        assert_eq!(names(&target), ["images", "index.html", "link.html"]);
        assert_eq!(fs::read_to_string(target.join("images/a.png")).unwrap(), "png");
        common::run(
            std::process::Command::new("cp").arg("-r").arg(path("current")).arg(&link_target),
        );
        assert_eq!(names(&link_target), ["images", "index.html", "link.html"]);
        assert_eq!(fs::read_to_string(link_target.join("images/a.png")).unwrap(), "png");
        assert_eq!(app.transfers().len(), 1, "it was all dragged at once");
        assert!(
            app.transfers()[0].saved_files().is_empty(),
            "offered files are temporary and deleted after opening"
        );
        assert!(fs::write(path("empty"), "no").is_err());

        paths[0].parent().unwrap().parent().unwrap().to_owned()
    })
    .await
    .unwrap();

    // Drag two files from different expanded folders in the same selection.
    let mut selected = Vec::new();
    for name in ["one", "two"] {
        let dir = files.join(name);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("note.txt"), name).unwrap();
        let remote = setup.folder().join(name);
        let items = setup.connection.clone().contents(remote.clone(), true).await.unwrap();
        selected.push((remote.join("note.txt"), items[0].clone()));
    }
    let notes = setup.app.offer(selected, &setup.connection).unwrap();
    assert!(notes[0].ends_with("note.txt"));
    assert!(notes[1].ends_with("note 2.txt"));
    assert_eq!(tokio::fs::read_to_string(&notes[0]).await.unwrap(), "one");
    let first = setup.app.transfers()[0].clone();
    ended(&first).await;
    setup.app.clear_finished_transfers();
    assert!(setup.app.transfers().is_empty());
    assert_eq!(tokio::fs::read_to_string(&notes[1]).await.unwrap(), "two");
    let transfers = setup.app.transfers();
    assert_eq!(transfers.len(), 1);
    assert_ne!(transfers[0].id, first.id);
    assert_eq!(transfers[0].items().len(), 1);

    assert!(folder.exists());
    setup.app.withdraw_offers();
    assert!(!folder.exists());
}

#[tokio::test]
async fn editing_start_folder_keeps_connection_and_transfers() {
    let server = Sshd::start("").await;
    let link = Link { bytes_per_second: Some(4_000_000), ..Default::default() };
    let proxy = Proxy::start(server.port, link).await;
    server.introduce(proxy.port);
    let setup = Setup::with(server, Desktop::default(), "", Some(proxy.port));
    let sub = setup.server.files().join("sub");
    fs::create_dir(&sub).unwrap();
    let large = noise(4_000_000);
    fs::write(setup.server.files().join("large"), &large).unwrap();
    let items = setup.list().await.unwrap();
    let item = items.iter().find(|item| item.name == "large").unwrap().clone();
    let target = setup.server.root().join("downloads");
    fs::create_dir(&target).unwrap();
    let file = vec![(setup.folder().join("large"), item)];
    let transfer = setup.app.download(file, &setup.connection, &target, Existing::Fail);
    until(|| transfer.totals().bytes_done > 0).await;

    let mut edited = setup.connection.server();
    edited.name = "Renamed".into();
    edited.folder = sub.to_string_lossy().into();
    setup.app.save_server(edited.clone()).unwrap();
    let reopened = setup.app.open(&edited).unwrap();
    assert!(Arc::ptr_eq(&setup.connection, &reopened));
    assert_eq!(reopened.server().title(), "Renamed");
    assert_eq!(reopened.start_folder().await.unwrap(), RemotePath::new(sub.to_str().unwrap()));
    assert_eq!(setup.app.server(edited.id), Some(edited));

    assert!(transfer.is_active(), "it was not over before");
    ended(&transfer).await;
    assert!(!transfer.was_cancelled() && transfer.problems().is_empty());
    assert_eq!(fs::read(target.join("large")).unwrap(), large);
}

#[cfg(target_os = "linux")]
mod drives {
    use std::path::Path;

    use starport_app::{DriveMode, DriveNote, DriveNoteKind, LaunchMode};

    use super::*;

    impl Setup {
        fn drives(&self) -> PathBuf {
            fs::canonicalize(self.server.root()).unwrap().join("Starport")
        }

        fn drive(&self) -> PathBuf {
            self.drives().join("test")
        }

        fn is_mounted(&self) -> bool {
            is_mounted(&self.drive())
        }

        /// As if the app had been quit before it could upload this.
        fn leave(&self, content: &str, path: &str, slot: usize) {
            self.leave_for(&self.connection.server(), content, path, slot);
        }

        fn leave_for(&self, saved: &SavedServer, content: &str, path: &str, slot: usize) {
            let storage = self.storage_for(saved, slot);
            fs::create_dir_all(&storage).unwrap();
            let record =
                format!(r#"{{"path":{:?},"base":null,"mode":null}}"#, path.as_bytes().to_vec());
            fs::write(storage.join("00000000000000aa.data"), content).unwrap();
            fs::write(storage.join("00000000000000aa.json"), record).unwrap();
        }

        fn storage_for(&self, saved: &SavedServer, slot: usize) -> PathBuf {
            let identity = serde_json::to_vec(&saved.address().identity()).unwrap();
            let digest = <sha2::Sha256 as sha2::Digest>::digest(identity);
            let name: String = digest[..10].iter().map(|byte| format!("{byte:02x}")).collect();
            self.server.root().join(format!("settings/Drives/{name}-{slot}"))
        }

        fn said(&self) -> Vec<String> {
            self.app.drive_notes().into_iter().map(|note| note.status.title).collect()
        }

        fn news(&self) -> Vec<DriveNote> {
            let changes = self.desktop.changes.lock().unwrap();
            let news = changes.iter().filter_map(|change| match change {
                Change::DriveNews(note) => Some(note.clone()),
                _ => None,
            });
            news.collect()
        }
    }

    fn is_mounted(place: &Path) -> bool {
        let mounts = fs::read_to_string("/proc/self/mountinfo").unwrap();
        mounts.contains(&format!(" {} ", place.display().to_string().replace(' ', "\\040")))
    }

    async fn off_the_main_thread<T: Send + 'static>(
        work: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        tokio::task::spawn_blocking(work).await.unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn servers_are_there_while_connected() {
        let setup = Setup::new().await;
        fs::write(setup.server.files().join("a.txt"), "a").unwrap();
        setup.app.start_drives(setup.drives());
        setup.list().await.unwrap();
        until(|| setup.is_mounted()).await;

        // What the user is looking at.
        let folder = setup.folder();
        let reveal = |paths: Vec<_>, folder| setup.app.reveal(paths, folder, &setup.connection);
        assert_eq!(reveal(vec![], None).await.unwrap(), [setup.drive()]);
        let shown = reveal(vec![], Some(folder.clone())).await.unwrap().remove(0);
        let file = reveal(vec![folder.join("a.txt")], None).await.unwrap().remove(0);
        assert_eq!(file, shown.join("a.txt"));

        // Each side hears of what the other one does.
        off_the_main_thread(move || {
            assert_eq!(fs::read(&file).unwrap(), b"a");
            fs::write(shown.join("b.txt"), "b").unwrap();
            fs::rename(shown.join("b.txt"), shown.join("c.txt")).unwrap();
        })
        .await;
        until(|| names(&setup.server.files()) == ["a.txt", "c.txt"]).await;
        until(|| setup.has_changed(|c| matches!(c, Change::Folder(_, path) if *path == folder)))
            .await;
        until(|| setup.app.drive_notes().is_empty()).await;
        assert!(setup.app.unsent_files().is_empty());
        let shown = reveal(vec![], Some(folder.clone())).await.unwrap().remove(0);
        setup.connection.make_folder(&folder.join("new")).await.unwrap();
        off_the_main_thread(move || assert!(shown.join("new").is_dir())).await;

        setup.app.close(&setup.connection);
        until(|| !setup.is_mounted() && !setup.drives().exists()).await;
        // And again, under the same name, however soon that is.
        for _ in 0..3 {
            let again = setup.app.open(&setup.connection.server()).unwrap();
            again.clone().contents(setup.folder(), true).await.unwrap();
            until(|| setup.is_mounted()).await;
            setup.app.close(&again);
        }
        setup.app.stop_drives().await.unwrap();
        assert!(!setup.drives().exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn drives_are_what_the_user_makes_of_them() {
        let setup = Setup::new().await;
        fs::create_dir(setup.server.files().join("sub")).unwrap();
        fs::write(setup.server.files().join("sub/a.txt"), "a").unwrap();
        setup.app.start_drives(setup.drives());
        setup.list().await.unwrap();
        until(|| setup.is_mounted()).await;
        let list = |place: PathBuf| off_the_main_thread(move || names(&place));
        assert_eq!(list(setup.drive()).await, ["sub"]);

        // Another name, while it is in use.
        let mut server = setup.connection.server();
        let open = setup.drive().join("sub/a.txt");
        let open = off_the_main_thread(move || fs::File::open(open).unwrap()).await;
        server.name = "My Server".into();
        setup.app.save_server(server.clone()).unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(setup.is_mounted(), "whoever uses it is not disturbed");
        off_the_main_thread(move || drop(open)).await;
        let renamed = setup.drives().join("My Server");
        // The system takes a moment to let go of the file.
        let renaming = async {
            while !is_mounted(&renamed) {
                let _ = setup.app.reveal(vec![], None, &setup.connection).await;
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), renaming).await.expect("it is renamed");
        assert!(!setup.is_mounted());

        // Another folder. What is outside of it can still be reached.
        server.folder = setup.server.files().join("sub").to_str().unwrap().into();
        setup.app.save_server(server).unwrap();
        let reveal = |folder| setup.app.reveal(vec![], folder, &setup.connection);
        assert_eq!(reveal(None).await.unwrap(), [renamed.clone()]);
        assert_eq!(list(renamed.clone()).await, ["a.txt"]);
        assert_eq!(reveal(Some(setup.folder().join("sub"))).await.unwrap(), [renamed.clone()]);
        let above = reveal(Some(setup.folder())).await.unwrap().remove(0);
        assert_eq!(list(above).await, ["sub"]);
        assert!(is_mounted(&renamed) && setup.app.drive_notes().is_empty());
        setup.app.stop_drives().await.unwrap();
        assert!(!setup.drives().exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn not_everybody_wants_that() {
        let setup = Setup::new().await;
        let want = |is_wanted| {
            let value = if is_wanted { DriveMode::Mount } else { DriveMode::OnRequest };
            setup.app.change_setting(SettingChange::Drives { value });
        };
        want(false);
        setup.app.start_drives(setup.drives());
        setup.list().await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!setup.drives().exists());
        want(true);
        until(|| setup.is_mounted()).await;
        want(false);
        until(|| !setup.is_mounted()).await;
        // Unless they ask for it.
        setup.app.reveal(vec![], None, &setup.connection).await.unwrap();
        assert!(setup.is_mounted());

        // Like a file manager does. It stays that way, whatever else is changed.
        want(true);
        // The desktop has a look at whatever is new, so it may be busy for a moment.
        let eject = || std::process::Command::new("umount").arg(setup.drive()).status().unwrap();
        until(|| eject().success()).await;
        until(|| !setup.drive().exists()).await;
        setup.app.change_setting(SettingChange::ShowHiddenFiles { value: true });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!setup.is_mounted() && setup.app.drive_notes().is_empty());
        setup.app.reveal(vec![], None, &setup.connection).await.unwrap();
        setup.app.stop_drives().await.unwrap();
        assert!(!setup.is_mounted());
        let error = setup.app.reveal(vec![], None, &setup.connection).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Cancelled);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn uploads_go_on_the_next_time() {
        let setup = Setup::new().await;
        let path = setup.server.files().join("a.txt");
        // Something else was using the first place at the time.
        setup.leave("work", path.to_str().unwrap(), 2);
        setup.app.change_setting(SettingChange::Drives { value: DriveMode::OnRequest });
        // Nobody has to open the server for that.
        setup.app.start_drives(setup.drives());
        until(|| fs::read(&path).is_ok_and(|content| content == b"work")).await;
        until(|| setup.app.drive_notes().is_empty()).await;
        assert!(!setup.drives().exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_user_decides_what_the_server_does_not_want() {
        let setup = Setup::new().await;
        setup.leave("work", "/nowhere/b.txt", 1);
        setup.app.start_drives(setup.drives());
        until(|| setup.news().len() == 1).await;
        assert_eq!(setup.app.unsent_files(), ["b.txt"]);
        let warning = setup.app.quit_warning().unwrap();
        assert!(warning.starts_with("“b.txt” is not on the server yet."), "{warning}");
        let note = setup.app.drive_notes().remove(0);
        assert_eq!(note.status.title, "“b.txt” couldn't be saved to the server");
        assert!(note.status.is_problem && !note.is_finished() && note.is_same(&setup.news()[0]));
        assert_eq!((note.kind, note.file_name().as_str()), (DriveNoteKind::Stuck, "b.txt"));
        note.retry();
        until(|| setup.news().len() == 2).await;

        let copy = setup.server.root().join("copy.txt");
        let existing_temp = setup.server.root().join(format!(".copy.txt.{}", std::process::id()));
        fs::write(&copy, "old").unwrap();
        fs::write(&existing_temp, "untouched").unwrap();
        note.save(copy.clone()).await.unwrap();
        assert_eq!(fs::read(&copy).unwrap(), b"work");
        assert_eq!(fs::read(&existing_temp).unwrap(), b"untouched");

        let error = note.discard(|_| Err(std::io::Error::other("full"))).await.unwrap_err();
        assert!(error.message.ends_with("full"), "{error}");
        assert_eq!(setup.app.unsent_files(), ["b.txt"]);
        let trash = setup.server.root().join("trashed.txt");
        let to = trash.clone();
        note.discard(move |file| {
            assert!(file.ends_with("b.txt"));
            fs::rename(file, to)
        })
        .await
        .unwrap();
        assert_eq!(fs::read(trash).unwrap(), b"work");
        assert!(setup.app.drive_notes().is_empty() && setup.app.quit_warning().is_none());
        assert!(!setup.server.root().join("settings/Discarded").exists());
        setup.app.stop_drives().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn what_is_left_is_not_forgotten() {
        let setup = Setup::new().await;
        setup.leave("work", "/nowhere/b.txt", 1);
        setup.app.start_drives(setup.drives());
        until(|| setup.news().len() == 1 && setup.is_mounted()).await;
        setup.app.close(&setup.connection);
        assert_eq!(setup.said(), ["“b.txt” is not on “test” yet"]);
        assert!(setup.app.unsent_files().is_empty(), "nothing can be done about it now");
        until(|| !setup.is_mounted()).await;
        until(|| {
            setup.app.clear_finished_drives();
            setup.app.drive_notes().is_empty()
        })
        .await;
        // It is still there.
        let again = setup.app.open(&setup.connection.server()).unwrap();
        again.contents(setup.folder(), true).await.unwrap();
        until(|| setup.news().len() == 2).await;
        setup.app.stop_drives().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn says_so_if_it_does_not_work() {
        let setup = Setup::new().await;
        fs::write(setup.drives(), "not a folder").unwrap();
        setup.app.start_drives(setup.drives());
        setup.list().await.unwrap();
        until(|| !setup.said().is_empty()).await;
        assert_eq!(setup.said(), ["“test” couldn't be shown in other apps"]);
        let note = setup.app.drive_notes().remove(0);
        assert_eq!(note.kind, DriveNoteKind::Failure);
        assert!(note.status.detail.starts_with("Couldn't mount"), "{}", note.status.detail);
        fs::remove_file(setup.drives()).unwrap();
        note.retry();
        until(|| setup.is_mounted()).await;
        assert!(setup.said().is_empty());
        setup.app.stop_drives().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn file_managers_only_open_if_asked_to() {
        let setup = Setup::new().await;
        let opened = |change: &Change| matches!(change, Change::Mounted(_));
        setup.app.start_drives(setup.drives());
        setup.list().await.unwrap();
        until(|| setup.is_mounted()).await;
        // This is about servers that are connected from now on.
        setup.app.change_setting(SettingChange::Drives { value: DriveMode::MountAndOpen });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(setup.is_mounted() && !setup.has_changed(opened));

        setup.app.close(&setup.connection);
        let again = setup.app.open(&setup.connection.server()).unwrap();
        again.clone().contents(setup.folder(), true).await.unwrap();
        until(|| setup.has_changed(opened)).await;
        assert!(setup.is_mounted());
        setup.app.stop_drives().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn starts_when_the_user_logs_in() {
        let setup = Setup::new().await;
        let folder = setup.server.root().join("autostart");
        let file = folder.join("test.starport.desktop");
        let manage = |app: &App| {
            app.manage_autostart(
                folder.clone(),
                "/opt/My Starport/starport".into(),
                "test.starport",
            );
        };
        let set = |app: &App, value| app.change_setting(SettingChange::Launch { value });
        manage(&setup.app);
        assert!(!file.exists());
        set(&setup.app, LaunchMode::Window);
        let entry = fs::read_to_string(&file).unwrap();
        assert!(entry.contains("\nExec=\"/opt/My Starport/starport\"\n"), "{entry}");
        set(&setup.app, LaunchMode::Background);
        let entry = fs::read_to_string(&file).unwrap();
        assert!(entry.contains("\nExec=\"/opt/My Starport/starport\" --background\n"), "{entry}");
        assert!(setup.app.settings().stay_in_background);

        // Desktops have their own ways to turn it off, which count as well.
        let again = |entry: &str| {
            fs::write(&file, entry).unwrap();
            let settings = setup.server.root().join("settings");
            let app = App::new(settings, None, setup.desktop.clone(), setup.desktop.clone());
            manage(&app);
            app
        };
        assert_eq!(again(&entry).settings().launch, LaunchMode::Background);
        let app = again(&entry.replace("enabled=true", "enabled=false"));
        assert_eq!(app.settings().launch, LaunchMode::Never);
        assert!(!file.exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn retries_manual_mount_when_automatic_mounting_is_off() {
        let setup = Setup::new().await;
        setup.app.change_setting(SettingChange::Drives { value: DriveMode::OnRequest });
        fs::write(setup.drives(), "not a folder").unwrap();
        setup.app.start_drives(setup.drives());
        setup.list().await.unwrap();
        assert!(setup.app.reveal(vec![], None, &setup.connection).await.is_err());
        until(|| !setup.said().is_empty()).await;
        let note = setup.app.drive_notes().remove(0);
        assert_eq!(note.kind, DriveNoteKind::Failure);
        fs::remove_file(setup.drives()).unwrap();
        note.retry();
        until(|| setup.is_mounted()).await;
        assert!(setup.said().is_empty());
        setup.app.stop_drives().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn resumes_pending_files_from_every_available_slot() {
        let setup = Setup::new().await;
        let uploaded = setup.server.files().join("from-slot-2.txt");
        setup.leave("stuck-1", "/nowhere/stuck-1.txt", 1);
        setup.leave("from-slot-2", uploaded.to_str().unwrap(), 2);
        setup.leave("stuck-3", "/nowhere/stuck-3.txt", 3);
        setup.app.start_drives(setup.drives());
        until(|| fs::read(&uploaded).is_ok_and(|content| content == b"from-slot-2")).await;
        until(|| setup.is_mounted()).await;
        until(|| {
            setup.app.drive_notes().iter().filter(|note| note.kind == DriveNoteKind::Stuck).count()
                == 2
        })
        .await;
        assert_eq!(setup.app.unsent_files(), ["stuck-1.txt", "stuck-3.txt"]);
        // Mounted only once even though multiple slots were opened.
        let mounts: Vec<_> = fs::read_dir(setup.drives())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
            .collect();
        assert_eq!(mounts.len(), 1);
        // Stuck notes from different slots save and discard their own file even with the same draft id.
        let notes = setup.app.drive_notes();
        let third = notes.iter().find(|note| note.file_name() == "stuck-3.txt").unwrap();
        let copy = setup.server.root().join("slot3-copy.txt");
        third.save(copy.clone()).await.unwrap();
        assert_eq!(fs::read(&copy).unwrap(), b"stuck-3");
        let trash = setup.server.root().join("slot3-trash.txt");
        let to = trash.clone();
        third.discard(move |file| fs::rename(file, to)).await.unwrap();
        assert_eq!(fs::read(&trash).unwrap(), b"stuck-3");
        assert_eq!(setup.app.unsent_files(), ["stuck-1.txt"]);
        setup.app.stop_drives().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn distinct_sftp_connections_do_not_resume_each_others_drafts() {
        let setup = Setup::new().await;
        let alias = setup.connection.server();
        let explicit_port = SavedServer { port: Some(22), ..alias.clone() };
        let with_key = SavedServer { ssh_key: Some("/tmp/other-key".into()), ..alias.clone() };
        let own = setup.server.files().join("own.txt");
        let foreign_port = setup.server.files().join("foreign-port.txt");
        let foreign_key = setup.server.files().join("foreign-key.txt");
        setup.leave_for(&alias, "own", own.to_str().unwrap(), 1);
        setup.leave_for(&explicit_port, "port22", foreign_port.to_str().unwrap(), 1);
        setup.leave_for(&with_key, "keyed", foreign_key.to_str().unwrap(), 1);
        setup.app.change_setting(SettingChange::Drives { value: DriveMode::OnRequest });
        setup.app.start_drives(setup.drives());
        until(|| fs::read(&own).is_ok_and(|content| content == b"own")).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!foreign_port.exists(), "explicit port 22 draft must not be claimed by SSH alias");
        assert!(
            !foreign_key.exists(),
            "keyed SFTP draft must not be claimed by unkeyed connection"
        );
        assert!(setup.storage_for(&explicit_port, 1).join("00000000000000aa.json").exists());
        assert!(setup.storage_for(&with_key, 1).join("00000000000000aa.json").exists());
        setup.app.stop_drives().await.unwrap();
    }
}

/// Everything that the windows need of vaults.
#[tokio::test]
async fn vaults_open_lock_and_take_things_in() {
    let setup = Setup::new().await;
    fs::write(setup.server.files().join("plain.txt"), "secret").unwrap();
    fs::create_dir(setup.server.files().join("folder")).unwrap();
    fs::write(setup.server.files().join("folder/inner"), "too").unwrap();
    let (vault, connection) = (setup.folder().join("Vault"), &setup.connection);
    let contents = vault::contents_of(&vault);
    let names = async |folder: &RemotePath| {
        let items = connection.clone().contents(folder.clone(), true).await?;
        let mut names: Vec<_> = items.iter().map(|item| item.name.clone()).collect();
        names.sort();
        Ok::<_, starport_core::Error>(names)
    };

    connection.create_vault(&vault, Secret::new("correct horse".into()), false).await.unwrap();
    let shown = names(&vault).await.unwrap();
    assert_eq!(shown, ["d", vault::DECRYPTED, "masterkey.cryptomator", "vault.cryptomator"]);
    assert_eq!(connection.open_vault(&contents.join("x")), Some(vault.clone()));
    assert_eq!(connection.open_vault(&vault), None);

    // Moving is all it takes to encrypt something, under another name or not.
    let (file, folder) = (setup.folder().join("plain.txt"), setup.folder().join("folder"));
    connection.rename(&file, EntryKind::File, &contents.join("moved.txt")).await.unwrap();
    connection.rename(&folder, EntryKind::Directory, &contents.join("folder")).await.unwrap();
    assert_eq!(names(&contents).await.unwrap(), ["folder", "moved.txt"]);
    assert_eq!(common::names(&setup.server.files()), ["Vault"]);
    connection.rename(&contents.join("moved.txt"), EntryKind::File, &file).await.unwrap();
    let text = fs::read_to_string(setup.server.files().join("plain.txt")).unwrap();
    assert_eq!(text, "secret");
    let taken = connection.rename(&file, EntryKind::File, &contents.join("folder")).await;
    assert_eq!(taken.unwrap_err().kind, ErrorKind::AlreadyExists);
    ended(&setup.app.delete(
        with_paths(
            &setup.connection.clone().contents(contents.clone(), true).await.unwrap(),
            &contents,
        ),
        connection,
    ))
    .await;
    assert_eq!(names(&contents).await.unwrap(), [] as [&str; 0]);

    connection.lock_vault(&vault);
    assert!(setup.has_changed(|c| matches!(c, Change::Locked(_, path) if *path == vault)));
    assert_eq!(connection.open_vault(&contents), None);
    assert_eq!(connection.last_known_contents(&contents), None);
    assert_eq!(names(&contents).await.unwrap_err().kind, ErrorKind::Cancelled);
    assert_eq!(setup.asked(), ["Password for the vault “Vault”"].map(String::from));

    // Only the right one is saved, and then nobody is asked again.
    setup.desktop.secrets.lock().unwrap().extend(["wrong horse", "correct horse"]);
    names(&contents).await.unwrap();
    let expected = ["Password for the vault “Vault”", "That password was not correct"];
    assert_eq!(setup.asked(), expected.map(String::from));
    until(|| !setup.desktop.keyring.lock().unwrap().is_empty()).await;
    let saved: Vec<_> = setup.desktop.keyring.lock().unwrap().values().cloned().collect();
    assert_eq!(saved, ["correct horse"]);
    connection.lock_vault(&vault);
    names(&contents).await.unwrap();
    assert!(setup.asked().is_empty());
}

fn with_paths(items: &[FileItem], folder: &RemotePath) -> Vec<(RemotePath, FileItem)> {
    items.iter().map(|item| (folder.join(&item.raw_name), item.clone())).collect()
}

/// What a saved bastion with a password of its own looks like, next to the server behind it.
fn behind(setup: &Setup, port: u16) -> (SavedServer, SavedServer) {
    let bastion = SavedServer {
        name: "Bastion".into(),
        host: "127.0.0.1".into(),
        port: Some(port),
        user: "me".into(),
        ..Default::default()
    };
    let inner = SavedServer {
        id: SavedServer::default().id,
        name: "Inner".into(),
        through: vec![Jump::saved(bastion.id.to_string())],
        ..setup.connection.server()
    };
    (bastion, inner)
}

#[tokio::test]
async fn goes_through_a_saved_server_and_says_who_asks() {
    let setup = Setup::new().await;
    let gate = Bastion::start("sesame", &[("127.0.0.1", 0)]).await;
    let (mut bastion, inner) = behind(&setup, gate.port);
    let app = &setup.app;
    let cannot = async || {
        let connection = app.open(&inner).unwrap();
        connection.contents(setup.folder(), true).await.unwrap_err().kind
    };
    assert_eq!(cannot().await, ErrorKind::InvalidInput, "nobody knows how to get there yet");
    app.save_server(bastion.clone()).unwrap();
    app.save_server(inner.clone()).unwrap();
    assert_eq!(app.route(&inner).unwrap(), "Bastion → Inner");
    let choices = app.jump_choices(&inner);
    assert_eq!(choices.choices[choices.selected].title, "Bastion");
    let command = app.shell_command(&inner).unwrap().join(" ");
    assert!(command.contains(&format!("me@127.0.0.1:{}", gate.port)), "{command}");

    setup.pick(&[GO_ON]);
    setup.desktop.secrets.lock().unwrap().push_back("sesame");
    let connection = app.open(&inner).unwrap();
    connection.clone().contents(setup.folder(), true).await.unwrap();
    let asked = setup.asked();
    assert_eq!(asked.len(), 2, "{asked:?}");
    assert!(asked[0].starts_with("Trust the jump host “Bastion”"), "{asked:?}");
    assert_eq!(asked[1], "Password for me on “Bastion”");
    until(|| !setup.desktop.keyring.lock().unwrap().is_empty()).await;

    // The bastion is somewhere else now, so the connection through the old one will not do.
    assert!(Arc::ptr_eq(&connection, &app.open(&inner).unwrap()));
    bastion.host = "localhost".into();
    app.save_server(bastion.clone()).unwrap();
    assert!(!Arc::ptr_eq(&connection, &app.open(&inner).unwrap()));
    app.remove_server(bastion.id).unwrap();
    assert_eq!(cannot().await, ErrorKind::InvalidInput, "never without it");
}

#[tokio::test]
async fn tunnels_ask_like_servers_do() {
    let setup = Setup::new().await;
    let gate = Bastion::start("sesame", &[("db", setup.server.port)]).await;
    let (bastion, _) = behind(&setup, gate.port);
    setup.app.save_server(bastion.clone()).unwrap();
    let mut tunnel = SavedTunnel {
        id: "1".into(),
        name: "Database".into(),
        through: vec![Jump::saved(bastion.id.to_string())],
        forwards: vec![Forward::parse(ForwardKind::Local, "", "db:22").unwrap()],
        starts_with_app: true,
    };
    setup.app.save_tunnel(tunnel.clone()).unwrap();
    setup.pick(&[GO_ON]);
    setup.desktop.secrets.lock().unwrap().push_back("sesame");
    setup.app.start_wanted_tunnels();
    until(|| setup.app.tunnels()[0].phase == TunnelPhase::Connected).await;
    assert!(setup.asked()[1].contains("“Bastion”"));
    assert!(setup.has_changed(|change| matches!(change, Change::Tunnels)));
    let address = setup.app.tunnels()[0].local_address.clone().unwrap();
    tokio::net::TcpStream::connect(&address).await.unwrap();
    // It goes on with the new settings, and with what is known already.
    tunnel.forwards.push(Forward::parse(ForwardKind::Dynamic, "", "").unwrap());
    until(|| !setup.desktop.keyring.lock().unwrap().is_empty()).await;
    setup.app.save_tunnel(tunnel).unwrap();
    until(|| {
        let report = &setup.app.tunnels()[0];
        report.phase == TunnelPhase::Connected && report.summary.contains("SOCKS")
    })
    .await;
    assert!(setup.asked().is_empty());
    setup.app.stop_tunnels().await.unwrap();
    until(|| setup.app.tunnels()[0].phase == TunnelPhase::Stopped).await;
}

#[tokio::test]
async fn synchronizes_folders() {
    let setup = Setup::new().await;
    let (app, connection) = (&setup.app, &setup.connection);
    let local = tempfile::tempdir().unwrap();
    fs::create_dir_all(local.path().join("inner")).unwrap();
    fs::write(local.path().join("inner/a"), "from here").unwrap();
    let there = setup.server.files().join("b");
    fs::write(&there, "from there").unwrap();
    // Otherwise it could have changed again without a trace, as the server only tells the second.
    let before = std::time::SystemTime::now() - Duration::from_secs(60);
    fs::File::options().write(true).open(there).unwrap().set_modified(before).unwrap();
    let folder = common::remote(&setup.server.files());
    assert_eq!(app.synced_with(connection, &folder), None);
    let sides =
        [Side::There(connection.clone(), folder.clone()), Side::Here(local.path().to_owned())];
    let options = || SyncOptions::new(SyncMode::Both);

    let plan = app.compare(sides.clone(), options()).result.await.unwrap();
    assert_eq!(plan.steps().len(), 3);
    assert!(!app.is_syncing());
    let work = app.synchronize(sides.clone(), plan);
    assert!(app.is_syncing());
    #[cfg(target_os = "linux")]
    assert!(app.quit_warning().is_some());
    let progress = work.progress();
    let report = work.result.await.unwrap();
    assert_eq!((report.copied, report.problems.len()), (2, 0));
    assert_eq!(progress().files_done, 2);
    until(|| !app.is_syncing()).await;
    assert_eq!(fs::read(local.path().join("b")).unwrap(), b"from there");
    assert_eq!(fs::read(setup.server.files().join("inner/a")).unwrap(), b"from here");
    let changed = setup
        .desktop
        .changes
        .lock()
        .unwrap()
        .iter()
        .any(|change| matches!(change, Change::Folder(_, changed) if *changed == folder));
    assert!(changed, "whoever shows the folder has to look again");
    assert_eq!(app.synced_with(connection, &folder).as_deref(), Some(local.path()));

    // The other way around, they are still the same two folders.
    let [there, here] = sides;
    fs::remove_file(local.path().join("b")).unwrap();
    let plan = app.compare([here, there], options()).result.await.unwrap();
    assert_eq!(plan.removals(End::Second), 1);
}
