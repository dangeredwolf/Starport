//! What goes on around a session, against a real SSH server.

#[path = "../../starport-core/tests/common/mod.rs"]
mod common;
mod nobody;

use std::{
    collections::VecDeque,
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use common::{Link, Proxy, Sshd, names, noise, until};
use nobody::Nobody;
use starport_client::{
    Address, Answer, Attempt, Client, ConflictAnswer, Conflicts, Measured, ModeEdit, Prompter,
    Resolution, Search, SecretPurpose, SshSetup, State, Transfer, Work,
};
use starport_core::{
    EntryKind, ErrorKind, Existing, RemotePath, Secret, SecretRequest, TrustDecision, TrustQuestion,
};

#[tokio::test]
async fn sudo_keychain_only_prefills_a_confirmation_for_the_resolved_login() {
    #[derive(Default)]
    struct Keychain(Mutex<Vec<SecretPurpose>>);

    #[async_trait]
    impl Prompter for Keychain {
        async fn saved_secret(&self, purpose: &SecretPurpose) -> Option<Secret> {
            let mut requests = self.0.lock().unwrap();
            requests.push(purpose.clone());
            match requests.len() {
                1 => None,
                2 => Some(Secret::new("login".into())),
                3 => Some(Secret::new("sudo".into())),
                _ => panic!("unexpected keychain lookup"),
            }
        }
        async fn save_secret(&self, _: &SecretPurpose, _: &Secret) {
            panic!("no approval")
        }
        async fn secret(&self, _: SecretRequest, _: Option<String>) -> Option<Answer> {
            panic!("unexpected login")
        }
        async fn is_trusted(&self, _: &TrustQuestion) -> bool {
            false
        }
        async fn trust(&self, _: TrustQuestion, _: Option<String>) -> TrustDecision {
            TrustDecision::Reject
        }
        async fn connected(&self) {}
    }

    // Without commands, sudo cannot turn out to be passwordless, which it is on some computers.
    let server = Sshd::start("ForceCommand internal-sftp").await;
    server.introduce(server.port);
    let address = Address::parse("sftp://test").unwrap();
    let ssh = SshSetup { config_file: server.target(server.port, "").config_file, own: None };
    let keychain = Arc::new(Keychain::default());
    let client = Client::new(&address, ssh, keychain.clone()).unwrap();
    client.home().await.unwrap();
    let user = std::env::var("USER").unwrap();
    let host = "127.0.0.1".to_owned();
    let port = server.port;
    let first = client.prepare_sudo().await.unwrap();
    assert_eq!(first.account(), user);
    assert_eq!(first.user(), user);
    assert!(!first.is_passwordless);
    assert_eq!(first.password.as_ref().unwrap().as_str(), "login");
    drop(first); // Cancel without sending the prefilled password.
    let second = client.prepare_sudo().await.unwrap();
    assert_eq!(second.password.as_ref().unwrap().as_str(), "sudo");
    drop(second);
    let sudo = SecretPurpose::Sudo { user: user.clone(), host: host.clone(), port };
    let login = SecretPurpose::Password { user, host, port, scheme: starport_client::Scheme::Sftp };
    assert_eq!(*keychain.0.lock().unwrap(), [sudo.clone(), login, sudo]);
    client.home().await.unwrap();
}

#[tokio::test]
async fn a_login_saves_what_was_entered_for_it() {
    #[derive(Default)]
    struct Keychain {
        answers: Mutex<VecDeque<&'static str>>,
        saved: Mutex<Vec<(SecretPurpose, String)>>,
    }

    #[async_trait]
    impl Prompter for Keychain {
        async fn saved_secret(&self, _: &SecretPurpose) -> Option<Secret> {
            None
        }
        async fn save_secret(&self, purpose: &SecretPurpose, secret: &Secret) {
            self.saved.lock().unwrap().push((purpose.clone(), secret.to_string()));
        }
        async fn secret(&self, _: SecretRequest, _: Option<String>) -> Option<Answer> {
            let secret = self.answers.lock().unwrap().pop_front()?;
            Some(Answer { secret: Secret::new(secret.into()), remember: true })
        }
        async fn is_trusted(&self, _: &TrustQuestion) -> bool {
            false
        }
        async fn trust(&self, _: TrustQuestion, _: Option<String>) -> TrustDecision {
            TrustDecision::Reject
        }
        async fn connected(&self) {}
    }

    let server = Sshd::start("").await;
    server.introduce(server.port);
    let locked = server.root().join("locked");
    common::make_key(&locked, "sesame");
    fs::copy(locked.with_extension("pub"), server.root().join("authorized_keys")).unwrap();
    let options = format!("IdentityFile {}", locked.display());
    let config_file = server.target(server.port, &options).config_file;
    let keychain = Arc::new(Keychain::default());
    *keychain.answers.lock().unwrap() = ["wrong", "sesame"].into();
    let address = Address::parse("sftp://test").unwrap();
    let ssh = SshSetup { config_file, own: None };
    let client = Client::new(&address, ssh, keychain.clone()).unwrap();
    client.home().await.unwrap();
    for _ in 0..400 {
        if !keychain.saved.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let expected =
        (SecretPurpose::KeyFile { path: locked.display().to_string() }, "sesame".to_owned());
    assert_eq!(*keychain.saved.lock().unwrap(), [expected]);
}

/// Answers from a script. Without one, the question stays open.
#[derive(Default)]
struct Script {
    answers: Mutex<VecDeque<ConflictAnswer>>,
    asked: Mutex<Vec<usize>>,
}

#[async_trait]
impl Conflicts for Script {
    async fn resolve(&self, item: usize) -> ConflictAnswer {
        self.asked.lock().unwrap().push(item);
        let answer = self.answers.lock().unwrap().pop_front();
        match answer {
            Some(answer) => answer,
            None => std::future::pending().await,
        }
    }
}

struct Setup {
    server: Sshd,
    proxy: Proxy,
    client: Arc<Client>,
    script: Arc<Script>,
    ended: Arc<Mutex<Vec<(String, bool)>>>,
    transfer: Arc<Transfer>,
}

impl Setup {
    async fn new(bytes_per_second: Option<u64>) -> Self {
        let server = Sshd::start("").await;
        let proxy = Proxy::start(server.port, Link { bytes_per_second, ..Link::default() }).await;
        server.introduce(proxy.port);
        let address = Address::parse("sftp://test").unwrap();
        let config_file = server.target(proxy.port, "").config_file;
        let ssh = SshSetup { config_file, own: None };
        let client = Arc::new(Client::new(&address, ssh, Arc::new(Nobody)).unwrap());
        let (script, ended) = (Arc::new(Script::default()), Arc::new(Mutex::new(Vec::new())));
        let log = ended.clone();
        let transfer = Transfer::new(client.clone(), script.clone(), move |item, is_last| {
            log.lock().unwrap().push((item.name.clone(), is_last));
        });
        Self { server, proxy, client, script, ended, transfer }
    }

    fn folder(&self) -> RemotePath {
        RemotePath::new(self.server.files().to_str().unwrap())
    }

    fn local(&self, name: &str) -> PathBuf {
        let folder = self.server.root().join("local");
        fs::create_dir_all(&folder).unwrap();
        folder.join(name)
    }

    fn upload(&self, name: &str) {
        fs::write(self.local(name), "new").unwrap();
        let (local, folder) = (self.local(name), self.folder());
        self.transfer.add(
            name.into(),
            false,
            Work::Upload { local, folder, existing: Existing::Fail },
        );
    }

    async fn states(&self) -> Vec<State> {
        let mut states = Vec::new();
        for item in self.transfer.items() {
            states.push(item.ended().await);
        }
        states
    }
}

fn answer(resolution: Resolution, for_all: bool) -> ConflictAnswer {
    ConflictAnswer { resolution, for_all }
}

#[tokio::test]
async fn what_the_system_stops_can_go_on_but_not_what_the_user_stops() {
    let setup = Setup::new(Some(4_000_000)).await;
    let content = noise(6_000_000);
    fs::write(setup.server.files().join("large"), &content).unwrap();
    let work = Work::Download {
        remote: setup.folder().join("large"),
        kind: EntryKind::File,
        local: setup.local("large"),
        existing: Existing::Fail,
    };
    let transfer = &setup.transfer;
    transfer.add("large".into(), false, work);
    let has_begun = || transfer.totals().bytes_done > 0;
    until(has_begun).await;
    transfer.suspend();
    assert!(matches!(setup.states().await[..], [State::Interrupted]));
    assert!(transfer.was_interrupted() && !transfer.was_cancelled() && !transfer.has_failed());
    assert!(transfer.can_resume());

    assert_eq!(transfer.retry(true), [0]);
    assert!(transfer.is_active() && transfer.retry(true).is_empty(), "only once at a time");
    until(has_begun).await;
    transfer.cancel();
    transfer.suspend();
    assert!(matches!(setup.states().await[..], [State::Cancelled]), "the user has the last word");
    assert!(transfer.can_retry() && !transfer.can_resume());
    assert!(transfer.retry(true).is_empty());

    assert_eq!(transfer.retry(false), [0]);
    let states = setup.states().await;
    assert!(matches!(&states[..], [State::Done { problems, .. }] if problems.is_empty()));
    assert_eq!(fs::read(setup.local("large")).unwrap(), content);
    assert!(!transfer.can_retry());
    until(|| setup.ended.lock().unwrap().len() == 3).await;
    assert!(setup.ended.lock().unwrap().iter().all(|(_, is_last)| *is_last));
}

#[tokio::test]
async fn a_lost_connection_is_no_reason_to_replace_or_delete_twice() {
    let setup = Setup::new(None).await;
    fs::write(setup.server.files().join("a"), "old").unwrap();
    setup.client.home().await.unwrap();
    setup.proxy.kill();
    let transfer = &setup.transfer;
    let path = setup.server.files().join("a");
    let remote = RemotePath::new(path.to_str().unwrap());
    transfer.add("a".into(), false, Work::Delete { path: remote, kind: EntryKind::File });
    for item in transfer.items() {
        let State::Failed(error) = item.ended().await else { panic!("there is no server") };
        assert!(
            matches!(error.kind, ErrorKind::Unreachable | ErrorKind::ConnectionLost),
            "{error}"
        );
    }
    assert!(transfer.has_failed() && transfer.can_retry() && !transfer.can_resume());
}

#[tokio::test]
async fn retrying_a_denied_folder_keeps_unrelated_errors_visible() {
    let setup = Setup::new(None).await;
    let files = setup.server.files();
    let locked = files.join("locked");
    fs::write(&locked, "private").unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    fs::write(files.join("page"), "new").unwrap();
    let local = setup.local("saved");
    // A file cannot replace a local directory, even with more rights on the server.
    fs::create_dir_all(local.join("page")).unwrap();
    let item = setup.transfer.add(
        "files".into(),
        true,
        Work::Download {
            remote: setup.folder(),
            kind: EntryKind::Directory,
            local: local.clone(),
            existing: Existing::Replace,
        },
    );
    let State::Done { problems, .. } = item.ended().await else { panic!() };
    assert_eq!(problems.len(), 2, "{problems:?}");
    assert!(problems.iter().any(|p| p.error.kind == ErrorKind::LocalIo));
    assert_eq!(setup.transfer.denied(), [0]);
    assert!(!setup.transfer.was_only_denied());

    fs::remove_dir(local.join("page")).unwrap();
    assert_eq!(setup.transfer.retry(false), [0]);
    item.ended().await;
    assert_eq!(setup.transfer.denied(), [0]);
    assert!(setup.transfer.was_only_denied());
    assert_eq!(fs::read(local.join("page")).unwrap(), b"new");
}

#[tokio::test]
async fn one_answer_can_be_for_all() {
    let setup = Setup::new(None).await;
    for name in ["a", "b", "c"] {
        fs::write(setup.server.files().join(name), "old").unwrap();
    }
    setup.script.answers.lock().unwrap().push_back(answer(Resolution::Skip, true));
    for name in ["a", "b", "c", "d"] {
        setup.upload(name);
    }
    setup.states().await;
    assert_eq!(setup.script.asked.lock().unwrap().len(), 1);
    assert_eq!((setup.transfer.skipped(), setup.transfer.totals().files), (3, 1));
    assert_eq!(names(&setup.server.files()), ["a", "b", "c", "d"]);
    assert_eq!(fs::read_to_string(setup.server.files().join("a")).unwrap(), "old");
    assert!(!setup.transfer.has_failed() && !setup.transfer.can_retry());
}

#[tokio::test]
async fn stopping_ends_everything_and_open_questions_go_away() {
    let setup = Setup::new(None).await;
    for name in ["a", "b"] {
        fs::write(setup.server.files().join(name), "old").unwrap();
        setup.upload(name);
    }
    until(|| !setup.script.asked.lock().unwrap().is_empty()).await;
    setup.transfer.suspend();
    assert!(setup.states().await.iter().all(|state| matches!(state, State::Interrupted)));

    setup.script.answers.lock().unwrap().push_back(answer(Resolution::Stop, true));
    assert_eq!(setup.transfer.retry(false), [0, 1]);
    assert!(setup.states().await.iter().all(|state| matches!(state, State::Cancelled)));

    // To stop is not an answer that is good for the next time.
    let answers = [answer(Resolution::Replace, false), answer(Resolution::KeepBoth, false)];
    setup.script.answers.lock().unwrap().extend(answers);
    setup.transfer.retry(false);
    assert!(setup.states().await.iter().all(|state| matches!(state, State::Done { .. })));
    assert_eq!(names(&setup.server.files()).len(), 3);
}

#[tokio::test]
async fn a_bug_while_asking_does_not_leave_a_transfer_running() {
    struct Broken;

    #[async_trait]
    impl Conflicts for Broken {
        async fn resolve(&self, _: usize) -> ConflictAnswer {
            panic!("broken")
        }
    }

    let mut setup = Setup::new(None).await;
    let log = setup.ended.clone();
    setup.transfer = Transfer::new(setup.client.clone(), Arc::new(Broken), move |item, is_last| {
        log.lock().unwrap().push((item.name.clone(), is_last));
    });
    for name in ["a", "b"] {
        fs::write(setup.server.files().join(name), "old").unwrap();
        setup.upload(name);
    }
    let states = tokio::time::timeout(Duration::from_secs(20), setup.states()).await.unwrap();
    for state in states {
        let State::Failed(error) = state else { panic!("{state:?}") };
        assert_eq!(error.message, "internal error: broken");
    }
    until(|| setup.ended.lock().unwrap().len() == 2).await;
    assert!(setup.ended.lock().unwrap().iter().any(|(_, is_last)| *is_last));
    assert!(!setup.transfer.is_active() && setup.transfer.can_retry());
}

#[tokio::test]
async fn symlink_only_invalidates_the_listing_on_success() {
    let setup = Setup::new(None).await;
    let folder = setup.folder();
    let path = folder.join("link");
    setup.client.contents(&folder, false).await.unwrap();
    let before = setup.client.changes(&folder);
    setup.client.symlink(&path, b"missing").await.unwrap();
    assert!(setup.client.changes(&folder) > before);
    let listing = setup.client.contents(&folder, false).await.unwrap();
    assert_eq!(listing.items[0].kind, EntryKind::Symlink);
    let after = setup.client.changes(&folder);
    assert_eq!(
        setup.client.symlink(&path, b"other").await.unwrap_err().kind,
        ErrorKind::AlreadyExists
    );
    assert_eq!(setup.client.changes(&folder), after);
}

#[tokio::test]
async fn unsupported_symlinks_do_not_connect() {
    let address = Address::parse("ftp://example.invalid/").unwrap();
    let client = Client::new(&address, SshSetup::default(), Arc::new(Nobody)).unwrap();
    assert!(!client.session().supports_symlinks());
    let error = client.symlink(&"/link".into(), b"target").await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unsupported);
    let error = client.resolve(&"/link".into()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unsupported);
}

#[tokio::test]
async fn resolving_a_symlink_returns_its_target_and_rejects_broken_links() {
    let setup = Setup::new(None).await;
    let folder = setup.folder();
    let dir = setup.server.files().join("nested");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("real.txt"), "hi").unwrap();
    setup.client.symlink(&folder.join("to-file"), b"nested/real.txt").await.unwrap();
    setup.client.symlink(&folder.join("chained"), b"to-file").await.unwrap();
    setup.client.symlink(&folder.join("to-dir"), b"nested").await.unwrap();
    setup.client.symlink(&folder.join("broken"), b"nested/missing.txt").await.unwrap();

    assert_eq!(
        setup.client.resolve(&folder.join("to-file")).await.unwrap(),
        folder.join("nested").join("real.txt")
    );
    assert_eq!(
        setup.client.resolve(&folder.join("chained")).await.unwrap(),
        folder.join("nested").join("real.txt")
    );
    assert_eq!(setup.client.resolve(&folder.join("to-dir")).await.unwrap(), folder.join("nested"));
    assert_eq!(
        setup.client.resolve(&folder.join("broken")).await.unwrap_err().kind,
        ErrorKind::NotFound
    );
}

#[tokio::test]
async fn transfers_outdate_listings() {
    let setup = Setup::new(None).await;
    let (folder, age) = (setup.folder(), Duration::from_secs(60));
    setup.client.contents(&folder, false).await.unwrap();
    assert!(setup.client.recent(&folder, age).is_some());
    setup.upload("a");
    setup.states().await;
    assert!(setup.client.recent(&folder, age).is_none() && setup.client.known(&folder).is_some());
    assert_eq!(setup.client.contents(&folder, false).await.unwrap().items.len(), 1);

    setup.client.make_folder(&folder.join("old")).await.unwrap();
    assert!(setup.client.recent(&folder, age).is_none());
    setup.client.contents(&folder.join("old"), false).await.unwrap();
    setup
        .client
        .rename(&folder.join("old"), EntryKind::Directory, &folder.join("new"))
        .await
        .unwrap();
    assert!(setup.client.known(&folder.join("old")).is_none());
}

#[tokio::test]
async fn permissions_can_be_changed_for_several_files_at_once() {
    let setup = Setup::new(None).await;
    let files = setup.server.files();
    let mode = |name: &str| files.join(name).metadata().unwrap().permissions().mode() & 0o7777;
    // Files in /tmp can inherit a group we do not belong to on macOS.
    // The system silently clears setgid in that case, even for a successful chmod.
    #[cfg(target_os = "macos")]
    {
        let id = std::process::Command::new("id").arg("-g").output().unwrap();
        assert!(id.status.success());
        let gid = std::str::from_utf8(&id.stdout).unwrap().trim().parse().unwrap();
        std::os::unix::fs::chown(&files, None, Some(gid)).unwrap();
    }
    for (name, mode) in [("plain", 0o644), ("script", 0o755), ("target", 0o600)] {
        fs::write(files.join(name), "").unwrap();
        fs::set_permissions(files.join(name), fs::Permissions::from_mode(mode)).unwrap();
    }
    symlink("target", files.join("link")).unwrap();
    let paths = |names: &[&str]| names.iter().map(|n| setup.folder().join(n)).collect::<Vec<_>>();

    // Whether or not they have been listed.
    for _ in 0..2 {
        let edit = setup.client.modes(&paths(&["plain", "script"])).await.unwrap();
        assert_eq!(edit, ModeEdit { on: 0o644, mixed: 0o111 });
        // Links have no permissions that would mean anything.
        let edit = setup.client.modes(&paths(&["link"])).await.unwrap();
        assert_eq!(edit.octal().as_deref(), Some("600"));
        setup.client.contents(&setup.folder(), true).await.unwrap();
    }

    let edit = ModeEdit::of([0o644, 0o755]).with(0o020, true);
    setup.client.set_modes(&paths(&["plain", "script"]), edit).await.unwrap();
    assert_eq!((mode("plain"), mode("script")), (0o664, 0o775));
    assert!(setup.client.recent(&setup.folder(), Duration::from_secs(60)).is_none(), "outdated");

    let all = paths(&["plain", "missing", "link", "script"]);
    let edit = ModeEdit::parse("2750").unwrap();
    let error = setup.client.set_modes(&all, edit).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::NotFound, "{error}");
    assert!(error.message.starts_with("1 of 4 were not changed. /"), "{error}");
    assert_eq!(["plain", "target", "script"].map(mode), [0o2750; 3], "the others were changed");
    assert!(files.join("link").symlink_metadata().unwrap().is_symlink());
}

fn copy(from: &Setup, to: &Setup, name: &str, kind: EntryKind, is_move: bool) -> Work {
    let (path, folder) = (from.folder().join(name), to.folder());
    let from = from.client.clone();
    Work::Copy { from: from.into(), path, kind, folder, existing: Existing::Fail, is_move }
}

#[tokio::test]
async fn moves_from_one_server_to_another() {
    let (a, b) = tokio::join!(Setup::new(None), Setup::new(None));
    fs::create_dir(a.server.files().join("site")).unwrap();
    fs::write(a.server.files().join("site/page"), "new").unwrap();
    for name in ["kept", "taken"] {
        fs::write(a.server.files().join(name), "new").unwrap();
    }
    fs::write(b.server.files().join("taken"), "old").unwrap();
    let (from, to, age) = (a.folder(), b.folder(), Duration::from_secs(60));
    a.client.contents(&from, false).await.unwrap();
    a.client.contents(&from.join("site"), false).await.unwrap();
    b.client.contents(&to, false).await.unwrap();

    b.transfer.add("kept".into(), false, copy(&a, &b, "kept", EntryKind::File, false));
    b.states().await;
    assert!(a.client.recent(&from, age).is_some(), "nothing has changed there");
    assert!(b.client.recent(&to, age).is_none());
    assert!(b.transfer.items()[0].empties().is_none());

    b.script.answers.lock().unwrap().push_back(answer(Resolution::KeepBoth, false));
    b.transfer.add("taken".into(), false, copy(&a, &b, "taken", EntryKind::File, true));
    b.transfer.add("site".into(), true, copy(&a, &b, "site", EntryKind::Directory, true));
    let states = b.states().await;
    assert!(states.iter().all(|state| matches!(state, State::Done { .. })), "{states:?}");
    assert_eq!(*b.script.asked.lock().unwrap(), [1]);
    assert_eq!(names(&a.server.files()), ["kept"]);
    assert_eq!(names(&b.server.files()), ["kept", "site", "taken", "taken 2"]);
    assert_eq!(fs::read_to_string(b.server.files().join("taken")).unwrap(), "old");
    assert_eq!(b.transfer.totals().files_done, 3);
    let (client, folder) = b.transfer.items()[2].empties().unwrap();
    assert!(Arc::ptr_eq(&client, &a.client) && folder == from);
    assert!(a.client.recent(&from, age).is_none());
    assert!(a.client.known(&from.join("site")).is_none());
}

#[tokio::test]
async fn only_the_user_starts_a_move_again() {
    let (a, b) = tokio::join!(Setup::new(Some(4_000_000)), Setup::new(None));
    let content = noise(6_000_000);
    fs::write(a.server.files().join("large"), &content).unwrap();
    let transfer = &b.transfer;
    transfer.add("large".into(), false, copy(&a, &b, "large", EntryKind::File, true));
    until(|| transfer.totals().bytes_done > 0).await;
    a.proxy.kill();
    let states = b.states().await;
    assert!(matches!(states[0], State::Failed(_)), "{states:?}");
    assert!(transfer.can_retry() && !transfer.can_resume());
    assert_eq!(fs::read(a.server.files().join("large")).unwrap(), content);
}

#[tokio::test]
async fn attempts_remember_what_they_have_done() {
    let (a, b) = tokio::join!(Setup::new(None), Setup::new(None));
    let (existing, client) = (Existing::Fail, &a.client);
    let done = |attempt: &Attempt| (attempt.totals().files_done, attempt.totals().bytes_done);
    fs::create_dir(a.local("site")).unwrap();
    fs::write(a.local("site").join("page"), "new").unwrap();
    let stored = a.folder().join("site");

    let upload = Work::Upload { local: a.local("site"), folder: a.folder(), existing };
    let download = Work::Download {
        remote: stored.clone(),
        kind: EntryKind::Directory,
        local: a.local("saved"),
        existing,
    };
    let copied = copy(&a, &b, "site", EntryKind::Directory, false);
    let attempts = [&upload, &download, &copied].map(|work| Attempt::new(work.clone()));
    let clients = [client, client, &b.client];
    let expected = [
        (None, Some(stored.clone())),
        (Some(a.local("saved")), None),
        (None, Some(b.folder().join("site"))),
    ];
    // The names are taken the second time, but by what the same attempt has done.
    for _ in 0..2 {
        for ((attempt, client), expected) in attempts.iter().zip(clients).zip(&expected) {
            let finished = attempt.run(client).await.unwrap();
            assert_eq!((finished.saved, finished.stored), *expected);
            assert!(finished.problems.is_empty());
            assert_eq!(done(attempt), (1, 3));
        }
    }
    for (work, client) in [upload, download, copied].into_iter().zip(clients) {
        let error = Attempt::new(work).run(client).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::AlreadyExists);
    }

    let fetch = Work::Fetch { remote: stored.join("page"), local: a.local("fetched") };
    let delete = Work::Delete { path: stored, kind: EntryKind::Directory };
    for work in [fetch, delete] {
        let attempt = Attempt::new(work);
        let finished = attempt.run(client).await.unwrap();
        assert_eq!((finished.saved, finished.stored), (None, None));
        assert_eq!(attempt.totals().files_done, 1);
    }
    assert_eq!(fs::read_to_string(a.local("fetched")).unwrap(), "new");
    assert!(names(&a.server.files()).is_empty());
}

/// The names of everything that was found once the search is done, and how many folders were missed.
async fn found(search: &Search) -> (Vec<String>, usize) {
    let mut state = search.state();
    while state.is_running {
        state = search.changed(state.revision).await.unwrap();
    }
    assert!(state.error.is_none(), "{:?}", state.error);
    let mut names: Vec<_> =
        state.hits.iter().map(|hit| format!("{}/{}", hit.location, hit.item.name)).collect();
    names.sort();
    (names, state.missed)
}

#[tokio::test]
async fn measures_everything_in_folders() {
    let setup = Setup::new(None).await;
    let files = setup.server.files();
    for folder in ["a/b/empty", "private", ".git"] {
        fs::create_dir_all(files.join(folder)).unwrap();
    }
    for (file, size) in [("top", 1), ("a/x", 10), ("a/b/y", 100), (".git/z", 1000)] {
        fs::write(files.join(file), vec![0; size]).unwrap();
    }
    // Would go on forever.
    symlink(&files, files.join("a/loop")).unwrap();
    let mode = |mode| fs::Permissions::from_mode(mode);
    fs::set_permissions(files.join("private"), mode(0o000)).unwrap();

    let (client, folder) = (&setup.client, setup.folder());
    let done = async |items: Vec<(RemotePath, EntryKind, Option<u64>)>| {
        let items = items.into_iter().map(|(path, kind, size)| Measured { path, kind, size });
        let measure = client.measure(items.collect());
        let mut state = measure.state();
        while state.is_running {
            state = measure.changed(state.revision).await.unwrap();
        }
        assert!(state.error.is_none(), "{:?}", state.error);
        state
    };
    let all = done(vec![(folder.clone(), EntryKind::Directory, Some(4096))]).await;
    assert_eq!((all.bytes, all.files, all.folders, all.missed), (1111, 5, 5, 1));
    assert!(all.was_denied);

    let several = vec![
        (folder.join("top"), EntryKind::File, Some(1)),
        (folder.join("a"), EntryKind::Directory, None),
        (folder.join("a").join("x"), EntryKind::File, Some(10)),
    ];
    let several = done(several).await;
    assert_eq!((several.bytes, several.files, several.folders), (111, 4, 3));

    let file = done(vec![(folder.join("top"), EntryKind::File, Some(1))]).await;
    assert_eq!((file.revision, file.bytes, file.files, file.folders), (0, 1, 1, 0));
    let gone = done(vec![(folder.join("gone"), EntryKind::Directory, None)]).await;
    assert_eq!((gone.missed, gone.was_denied), (1, false));
    fs::set_permissions(files.join("private"), mode(0o755)).unwrap();
}

#[tokio::test]
async fn searches_below_a_folder_and_goes_on_where_it_was_denied() {
    let setup = Setup::new(None).await;
    let files = setup.server.files();
    for folder in ["a/b/notes", "private/deep", ".git/notes"] {
        fs::create_dir_all(files.join(folder)).unwrap();
    }
    for file in ["Notes.txt", "a/other", "a/b/my notes", "private/deep/notes", ".git/notes/1"] {
        fs::write(files.join(file), "").unwrap();
    }
    // Would go on forever.
    symlink(&files, files.join("a/loop")).unwrap();
    let mode = |mode| fs::Permissions::from_mode(mode);
    fs::set_permissions(files.join("private"), mode(0o000)).unwrap();

    let (client, folder) = (&setup.client, setup.folder());
    client.contents(&folder, true).await.unwrap();
    let search = client.search(folder.clone(), "not", false, None);
    let first = search.state();
    assert!(first.is_running && first.hits.len() == 1, "what is known is there right away");
    let shallow = ["files/Notes.txt", "files/a/b/my notes", "files/a/b/notes"].map(String::from);
    assert_eq!(found(&search).await, (shallow.to_vec(), 1));
    assert!(search.state().was_denied && client.was_denied());

    // Entering more of the name does not start over.
    let narrow = client.search(folder.clone(), "note", false, Some(&search));
    assert!(!narrow.state().is_running);
    assert_eq!(found(&narrow).await, (shallow.to_vec(), 1));
    drop(search);

    // As sudo mode would.
    fs::set_permissions(files.join("private"), mode(0o755)).unwrap();
    narrow.go_on(client);
    assert_eq!(narrow.state().hits.len(), 3, "nothing goes away in the meantime");
    let mut all = shallow.to_vec();
    all.push("files/private/deep/notes".into());
    assert_eq!(found(&narrow).await, (all.clone(), 0));

    // What we do elsewhere shows.
    let inner = folder.join("a").join("b");
    client.rename(&inner.join("my notes"), EntryKind::File, &inner.join("gone")).await.unwrap();
    until(|| narrow.state().hits.len() == 3).await;
    client.make_folder(&folder.join("a").join("new notes")).await.unwrap();
    until(|| narrow.state().hits.len() == 4).await;
    client.rename(&inner, EntryKind::Directory, &folder.join("c")).await.unwrap();
    until(|| narrow.state().hits.len() == 3).await;

    let hidden = client.search(folder.clone(), "NOTES", true, None);
    assert!(found(&hidden).await.0.contains(&"files/.git/notes".into()));
    let none = client.search(folder, "nothing like it", true, None);
    none.stop();
    assert!(!none.state().is_running);
    client.close();
}
