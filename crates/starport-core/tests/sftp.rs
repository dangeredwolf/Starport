//! Against a real OpenSSH server on this machine.
#![cfg(unix)]

mod common;

use std::{
    fs,
    io::Write,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::Path,
    process::Command,
    sync::{Arc, OnceLock},
    time::{Duration, Instant, SystemTime},
};

use common::*;
use starport_core::{
    AttemptOutcome, Connector, EntryKind, Error, ErrorKind, Existing, Expect, HashAlgorithm,
    Ledger, Metadata, Progress, Purpose, Secret, SecretRequest, Session, TrustDecision, download,
    hash_file, remove_tree,
    sftp::{HeldKey, KeyKind, KeyRing, OwnFiles, SftpConnector, SshTarget, describe_key, generate_key},
    upload, upload_tree,
};
use tokio::io::AsyncReadExt;

async fn connected() -> (Sshd, Session, Arc<Script>) {
    let server = Sshd::start("").await;
    server.introduce(server.port);
    let script = Script::silent();
    let session = server.session(server.port, "", &script);
    (server, session, script)
}

#[tokio::test]
async fn forced_sftp_is_not_an_elevated_shell() {
    let server = Sshd::start("ForceCommand internal-sftp").await;
    server.introduce(server.port);
    let script = Script::silent();
    let session = server.session(server.port, "", &script);
    session.connect().await.unwrap();
    let request = session.prepare_sudo().await.unwrap();
    assert!(!request.is_passwordless("root").await);
    let error = request.confirm("root", &Secret::default()).await.err().unwrap();
    assert!(matches!(error.kind, ErrorKind::PermissionDenied | ErrorKind::Unsupported));
    session.home().await.unwrap();
}

#[tokio::test]
async fn remembers_being_denied() {
    let (server, session, _script) = connected().await;
    let dir = remote(&server.files());
    session.list(&dir).await.unwrap();
    assert_eq!(session.list(&dir.join("no")).await.unwrap_err().kind, ErrorKind::NotFound);
    assert!(!session.was_denied());

    let locked = server.files().join("locked");
    fs::create_dir_all(locked.join("sub")).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
    // Deletes in bulk, which takes another way than single steps.
    let problems = remove_tree(&session, &remote(&locked), &Default::default()).await.unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(problems[0].error.kind, ErrorKind::PermissionDenied);
    assert!(session.was_denied());
}

#[tokio::test]
async fn knows_how_long_it_was_idle() {
    let (server, session, _script) = connected().await;
    let pause = Duration::from_millis(300);
    session.home().await.unwrap();
    tokio::time::sleep(pause).await;
    assert!(session.idle() >= pause);

    // Not while something is going on, however long that takes.
    let local = tempfile::tempdir().unwrap();
    let source = local.path().join("large");
    fs::write(&source, noise(20_000_000)).unwrap();
    let target = remote(&server.files().join("large"));
    let seen = std::sync::Mutex::new(Vec::new());
    let look = |_| seen.lock().unwrap().push(session.idle());
    upload(&session, &source, &target, Expect::Absent, look).await.unwrap();
    let seen = seen.into_inner().unwrap();
    assert!(!seen.is_empty() && seen.iter().all(Duration::is_zero), "{seen:?}");
    assert!(session.idle() < pause);
}

#[tokio::test]
async fn everyday_operations() {
    let (server, session, script) = connected().await;
    let files = server.files();
    fs::write(files.join("a.txt"), "hello").unwrap();
    symlink("a.txt", files.join("link")).unwrap();

    let dir = remote(&files);
    session.make_dir(&dir.join("sub")).await.unwrap();
    let error = session.make_dir(&dir.join("sub")).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::AlreadyExists, "{error}");

    let mut entries = session.list(&dir).await.unwrap();
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let seen: Vec<_> = entries.iter().map(|e| (e.name.as_slice(), e.metadata.kind)).collect();
    assert_eq!(
        seen,
        [
            (&b"a.txt"[..], EntryKind::File),
            (b"link", EntryKind::Symlink),
            (b"sub", EntryKind::Directory)
        ]
    );
    assert_eq!(entries[0].metadata.size, Some(5));

    fs::write(files.join("b.txt"), "other").unwrap();
    let (a, b) = (dir.join("a.txt"), dir.join("b.txt"));
    assert_eq!(session.rename(&a, &b, false).await.unwrap_err().kind, ErrorKind::AlreadyExists);
    session.rename(&a, &b, true).await.unwrap();
    assert_eq!(fs::read_to_string(files.join("b.txt")).unwrap(), "hello");

    session.remove_file(&b).await.unwrap();
    session.remove_dir(&dir.join("sub")).await.unwrap();
    assert_eq!(session.stat(&b).await.unwrap_err().kind, ErrorKind::NotFound);
    assert_eq!(session.list(&dir.join("nope")).await.unwrap_err().kind, ErrorKind::NotFound);
    assert!(script.asked().is_empty());
}

#[tokio::test]
async fn symlink_preserves_the_target_and_never_replaces_a_name() {
    let (server, session, _) = connected().await;
    assert!(session.supports_symlinks());
    let files = server.files();
    let dir = remote(&files);
    session.make_dir(&dir.join("sub")).await.unwrap();
    let link = dir.join("sub/link");
    session.symlink(&link, b"../later").await.unwrap();
    assert_eq!(fs::read_link(files.join("sub/link")).unwrap(), Path::new("../later"));
    assert_eq!(session.stat(&link).await.unwrap().kind, EntryKind::Symlink);
    assert_eq!(session.symlink(&link, b"other").await.unwrap_err().kind, ErrorKind::AlreadyExists);

    fs::write(files.join("later"), "hello").unwrap();
    assert_eq!(session.follow(&link).await.unwrap().size, Some(5));
    let file = dir.join("later");
    assert_eq!(session.symlink(&file, b"other").await.unwrap_err().kind, ErrorKind::AlreadyExists);
    assert_eq!(fs::read(files.join("later")).unwrap(), b"hello");

    let target = dir.join(b"missing\xff");
    let mut raw = target.as_bytes().to_vec();
    raw.push(b'/');
    session.symlink(&dir.join("absolute"), &raw).await.unwrap();
    assert_eq!(fs::read_link(files.join("absolute")).unwrap().as_os_str().as_encoded_bytes(), raw);
    for invalid in [&b""[..], b"bad\0target"] {
        assert_eq!(
            session.symlink(&dir.join("bad"), invalid).await.unwrap_err().kind,
            ErrorKind::InvalidInput
        );
    }
}

/// As on a phone, where the app has to bring everything itself.
fn own(server: &Sshd, keys: &KeyRing, script: &Arc<Script>) -> Session {
    own_with(server, keys, None, script)
}

fn own_with(server: &Sshd, keys: &KeyRing, key: Option<&str>, script: &Arc<Script>) -> Session {
    let target = SshTarget {
        host: "127.0.0.1".into(),
        user: Some(std::env::var("USER").unwrap()),
        port: Some(server.port),
        key: key.map(Into::into),
        config_file: None,
        own: Some(OwnFiles {
            known_hosts: server.root().join("own/known_hosts"),
            keys: keys.clone(),
        }),
        jumps: vec![],
    };
    Session::new(SftpConnector::new(target, script.clone()), 2)
}

fn held(path: &Path) -> HeldKey {
    HeldKey {
        id: "key-phone".into(),
        name: "My Phone".into(),
        text: Secret::new(fs::read_to_string(path).unwrap()),
    }
}

#[tokio::test]
async fn an_app_can_bring_its_own_keys_and_known_hosts() {
    let server = Sshd::start("").await;
    let keys = KeyRing::default();
    let script = Script::new(&[], Some(TrustDecision::Always));
    let session = own(&server, &keys, &script);

    // Nothing in this computer's own `~/.ssh` is tried.
    let error = session.connect().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::AuthenticationFailed, "{error}");
    assert!(!error.message.contains(".ssh"), "{error}");

    // The same session uses a key that was added later.
    keys.replace(vec![held(&server.root().join("key"))]);
    session.connect().await.unwrap();
    assert_eq!(script.asked(), ["host"]);

    // The answer about the host is in the file of the app.
    let again = Script::silent();
    own(&server, &keys, &again).connect().await.unwrap();
    assert!(again.asked().is_empty());
}

#[tokio::test]
async fn a_held_key_with_a_passphrase_goes_by_its_name() {
    let server = Sshd::start("").await;
    let locked = server.root().join("locked");
    make_key(&locked, "sesame");
    fs::copy(locked.with_extension("pub"), server.root().join("authorized_keys")).unwrap();
    let keys = KeyRing::default();
    keys.replace(vec![held(&locked)]);
    let script = Script::new(&["wrong", "sesame"], Some(TrustDecision::Once));
    let session = own(&server, &keys, &script);
    session.connect().await.unwrap();
    assert_eq!(script.asked(), ["host", "passphrase", "passphrase"]);
    let SecretRequest::KeyPassphrase { path, id, .. } = &script.requests.lock().unwrap()[0] else {
        panic!("asked for something else")
    };
    assert_eq!(path, Path::new("My Phone"));
    assert_eq!(id.as_deref(), Some("key-phone"));
}

#[tokio::test]
async fn a_new_key_is_accepted_by_openssh() {
    let server = Sshd::start("").await;
    let post_quantum = has_post_quantum_keys().then_some(KeyKind::MlDsa);
    for kind in [KeyKind::Ed25519].into_iter().chain(post_quantum) {
        let text = generate_key("phone", kind).unwrap();
        let line = describe_key(&text).unwrap().public.unwrap().line;
        fs::write(server.root().join("authorized_keys"), line).unwrap();
        let keys = KeyRing::default();
        keys.replace(vec![HeldKey { id: "key-1".into(), name: "phone".into(), text }]);
        let script = Script::new(&[], Some(TrustDecision::Once));
        own(&server, &keys, &script).connect().await.unwrap();
    }
}

#[tokio::test]
async fn other_keys_of_a_known_host_are_learned() {
    let extra = tempfile::tempdir().unwrap();
    let host = extra.path().join("newer");
    let kind = if has_post_quantum_keys() { "mldsa44-ed25519" } else { "ecdsa" };
    make_key_of_type(kind, &host, "");
    let server = Sshd::start(&format!("HostKey \"{}\"", host.display())).await;
    let file = server.root().join("known_hosts");
    let blob = |path: &Path| {
        let line = fs::read_to_string(path.with_extension("pub")).unwrap();
        line.split(' ').nth(1).unwrap().to_owned()
    };
    let (old, new) = (blob(&server.root().join("host")), blob(&host));
    let learned = async || {
        for _ in 0..40 {
            if fs::read_to_string(&file).unwrap_or_default().contains(&new) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        false
    };

    // Not if the configuration is against it, nor if the host is only trusted for now.
    server.introduce(server.port);
    let session = server.session(server.port, "UpdateHostKeys no", &Script::silent());
    session.connect().await.unwrap();
    assert!(!learned().await);
    fs::remove_file(&file).unwrap();
    let once = Script::new(&[], Some(TrustDecision::Once));
    let session = server.session(server.port, "UpdateHostKeys yes", &once);
    session.connect().await.unwrap();
    assert!(!learned().await);

    server.introduce(server.port);
    let session = server.session(server.port, "UpdateHostKeys yes", &Script::silent());
    session.connect().await.unwrap();
    assert!(learned().await);
    session.disconnect().await;
    let known = fs::read_to_string(&file).unwrap();
    assert!(known.contains(&old));
    assert_eq!(known.lines().count(), 2, "{known}");
    // The new one is enough from now on.
    let rest: String = known.lines().filter(|l| !l.contains(&old)).map(|l| format!("{l}\n")).collect();
    fs::write(&file, rest).unwrap();
    server.session(server.port, "UpdateHostKeys no", &Script::silent()).connect().await.unwrap();
}

#[tokio::test]
async fn post_quantum_keys_log_in() {
    if !has_post_quantum_keys() {
        return;
    }
    const KIND: &str = "mldsa44-ed25519";
    let server = Sshd::start("").await;
    server.introduce(server.port);
    let root = server.root();
    for (name, passphrase) in [("pq", ""), ("locked", "sesame")] {
        make_key_of_type(KIND, &root.join(name), passphrase);
    }
    let connect = async |name: &str, options: &str, script: &Arc<Script>| {
        let key = Some(root.join(name).to_str().unwrap().to_owned());
        let target = SshTarget { key, ..server.target(server.port, options) };
        Session::new(SftpConnector::new(target, script.clone()), 2).connect().await
    };

    // From a file, and from one with a passphrase.
    fs::copy(root.join("pq.pub"), root.join("authorized_keys")).unwrap();
    connect("pq", "", &Script::silent()).await.unwrap();
    fs::copy(root.join("locked.pub"), root.join("authorized_keys")).unwrap();
    let script = Script::new(&["wrong", "sesame"], None);
    connect("locked", "", &script).await.unwrap();
    assert_eq!(script.asked(), ["passphrase", "passphrase"]);

    // From an agent.
    let agent = SshAgent::start(&root, &[root.join("pq")]);
    fs::rename(root.join("pq"), root.join("elsewhere")).unwrap();
    fs::copy(root.join("pq.pub"), root.join("authorized_keys")).unwrap();
    let options = format!("IdentityAgent {}", agent.socket.display());
    connect("pq", &options, &Script::silent()).await.unwrap();
}

#[tokio::test]
async fn post_quantum_certificates_of_an_agent_log_in() {
    if !has_post_quantum_keys() {
        return;
    }
    let server = Sshd::start("").await;
    server.introduce(server.port);
    let root = server.root();
    make_key_of_type("mldsa44-ed25519", &root.join("ca"), "");
    make_key_of_type("mldsa44-ed25519", &root.join("pq"), "");
    let user = String::from_utf8(Command::new("id").arg("-un").output().unwrap().stdout).unwrap();
    run(Command::new(Sshd::tool("ssh-keygen"))
        .args(["-q", "-I", "test", "-n", user.trim(), "-s"])
        .args([root.join("ca"), root.join("pq.pub")]));
    // Only the certificate is good for anything.
    let ca = fs::read_to_string(root.join("ca.pub")).unwrap();
    fs::write(root.join("authorized_keys"), format!("cert-authority {ca}")).unwrap();
    let agent = SshAgent::start(&root, &[root.join("pq")]);
    let options = format!("IdentityAgent {}", agent.socket.display());
    server.session(server.port, &options, &Script::silent()).connect().await.unwrap();
}

#[tokio::test]
async fn post_quantum_host_keys_are_remembered() {
    if !has_post_quantum_keys() {
        return;
    }
    let extra = tempfile::tempdir().unwrap();
    let host = extra.path().join("pq");
    make_key_of_type("mldsa44-ed25519", &host, "");
    let server = Sshd::start(&format!("HostKey \"{}\"", host.display())).await;
    let script = Script::new(&[], Some(TrustDecision::Always));
    server.session(server.port, "", &script).connect().await.unwrap();
    assert_eq!(script.asked(), ["host"]);
    let known = fs::read_to_string(server.root().join("known_hosts")).unwrap();
    assert!(known.contains(" ssh-mldsa44-ed25519 "), "{known}");
    let again = Script::silent();
    server.session(server.port, "", &again).connect().await.unwrap();
    assert!(again.asked().is_empty());
}

#[tokio::test]
async fn a_chosen_key_is_the_only_one_offered() {
    let server = Sshd::start("").await;
    server.introduce(server.port);
    let root = server.root();
    for name in ["chosen", "agent0"] {
        make_key(&root.join(name), "");
    }
    let agent = SshAgent::start(&root, &[root.join("agent0")]);
    let options = format!("IdentityAgent {}", agent.socket.display());
    let choose = |name: &str| {
        let key = Some(root.join(name).to_str().unwrap().to_owned());
        let target = SshTarget { key, ..server.target(server.port, &options) };
        Session::new(SftpConnector::new(target, Script::silent()), 2)
    };

    // The configured key would work, but it is not the one that was asked for.
    let error = choose("chosen").connect().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::AuthenticationFailed);
    assert!(error.message.contains("chosen: refused by the server"), "{error}");
    assert_eq!(error.message.matches("refused").count(), 1, "{error}");

    fs::copy(root.join("chosen.pub"), root.join("authorized_keys")).unwrap();
    choose("chosen").connect().await.unwrap();
    choose("chosen.pub").connect().await.unwrap();

    // The agent has the other half of this one.
    fs::remove_file(root.join("agent0")).unwrap();
    fs::copy(root.join("agent0.pub"), root.join("authorized_keys")).unwrap();
    choose("agent0").connect().await.unwrap();
    choose("agent0.pub").connect().await.unwrap();

    // Neither here nor in the agent, whichever half was chosen.
    make_key(&root.join("lonely"), "");
    fs::remove_file(root.join("lonely")).unwrap();
    fs::copy(root.join("lonely.pub"), root.join("authorized_keys")).unwrap();
    for name in ["lonely", "lonely.pub"] {
        let error = choose(name).connect().await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::AuthenticationFailed);
        assert!(error.message.contains("the SSH agent does not have it"), "{name}: {error}");
    }
}

#[tokio::test]
async fn a_chosen_key_that_is_missing_is_mentioned() {
    let server = Sshd::start("").await;
    server.introduce(server.port);
    let key = Some(server.root().join("nowhere").to_str().unwrap().to_owned());
    let target = SshTarget { key, ..server.target(server.port, "") };
    let session = Session::new(SftpConnector::new(target, Script::silent()), 2);
    let error = session.connect().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::AuthenticationFailed);
    assert!(error.message.contains("nowhere: there is no such file"), "{error}");
}

#[tokio::test]
async fn one_of_the_keys_of_an_app_can_be_chosen() {
    let server = Sshd::start("").await;
    make_key(&server.root().join("other"), "");
    let right = held(&server.root().join("key"));
    let wrong = HeldKey {
        id: "key-other".into(),
        name: "Other".into(),
        ..held(&server.root().join("other"))
    };
    let keys = KeyRing::default();
    keys.replace(vec![wrong, right]);
    let script = Script::new(&[], Some(TrustDecision::Always));
    own_with(&server, &keys, Some("key-phone"), &script).connect().await.unwrap();

    let error = own_with(&server, &keys, Some("key-other"), &script).connect().await.unwrap_err();
    assert!(error.message.contains("Other: refused by the server"), "{error}");
    assert!(!error.message.contains("My Phone"), "{error}");

    let error = own_with(&server, &keys, Some("deleted"), &script).connect().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::AuthenticationFailed);
    assert!(error.message.contains("no longer on this device"), "{error}");
}

#[tokio::test]
async fn unknown_host_is_asked_about_once_and_remembered() {
    let server = Sshd::start("").await;
    let script = Script::new(&[], Some(TrustDecision::Always));
    server.session(server.port, "", &script).connect().await.unwrap();
    assert_eq!(script.asked(), ["host"]);

    let again = Script::silent();
    server.session(server.port, "", &again).connect().await.unwrap();
    assert!(again.asked().is_empty());
}

#[tokio::test]
async fn rejected_host_gets_no_credentials() {
    let server = Sshd::start("").await;
    let script = Script::new(&[], Some(TrustDecision::Reject));
    let error = server.session(server.port, "", &script).connect().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Untrusted);
    assert!(!server.root().join("known_hosts").exists());
}

#[tokio::test]
async fn changed_host_key_is_refused_without_offering_to_continue() {
    let server = Sshd::start("").await;
    make_key(&server.root().join("impostor"), "");
    fs::copy(server.root().join("impostor.pub"), server.root().join("host.pub")).unwrap();
    server.introduce(server.port);
    let script = Script::new(&[], Some(TrustDecision::Always));
    let error = server.session(server.port, "", &script).connect().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Untrusted);
    assert!(error.message.contains("changed"), "{error}");
    assert!(script.asked().is_empty());
}

#[tokio::test]
async fn another_type_of_host_key_is_refused_as_well() {
    let server = Sshd::start("").await;
    let known = server.root().join("known_hosts");
    let made = std::process::Command::new("ssh-keygen")
        .args(["-q", "-t", "ecdsa", "-N", "", "-f"])
        .arg(server.root().join("former"))
        .status();
    assert!(made.unwrap().success());
    fs::copy(server.root().join("former.pub"), server.root().join("host.pub")).unwrap();
    server.introduce(server.port);
    let before = fs::read_to_string(&known).unwrap();
    let script = Script::new(&[], Some(TrustDecision::Always));
    let error = server.session(server.port, "", &script).connect().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Untrusted);
    assert!(error.message.contains("changed"), "{error}");
    assert!(script.asked().is_empty());
    assert_eq!(fs::read_to_string(&known).unwrap(), before);
}

#[tokio::test]
async fn a_refused_key_is_explained_and_no_password_is_asked_for_in_vain() {
    let server = Sshd::start("").await;
    server.introduce(server.port);
    fs::write(server.root().join("authorized_keys"), "").unwrap();
    let script = Script::silent();
    let error = server.session(server.port, "", &script).connect().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::AuthenticationFailed);
    assert!(error.message.contains("key: refused by the server"), "{error}");
    assert!(error.message.contains("the server allows: publickey"), "{error}");
    assert!(script.asked().is_empty());
}

#[tokio::test]
async fn a_password_prompt_says_what_happened_to_the_keys() {
    let server = Sshd::start("PasswordAuthentication yes").await;
    server.introduce(server.port);
    fs::write(server.root().join("authorized_keys"), "").unwrap();
    let script = Script::silent();
    let error = server.session(server.port, "", &script).connect().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Cancelled);
    assert_eq!(script.asked(), ["password"]);
    let requests = script.requests.lock().unwrap();
    let SecretRequest::Password { attempts, port, retry: false, .. } = &requests[0] else {
        panic!()
    };
    assert_eq!(*port, server.port);
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].outcome, AttemptOutcome::Refused);
}

#[tokio::test]
async fn a_key_that_works_never_leads_to_a_password_prompt() {
    let server = Sshd::start("PasswordAuthentication yes").await;
    server.introduce(server.port);
    let script = Script::silent();
    server.session(server.port, "", &script).connect().await.unwrap();
    assert!(script.asked().is_empty());
}

#[tokio::test]
async fn passphrase_is_asked_once_and_survives_reconnects() {
    let server = Sshd::start("").await;
    let proxy = Proxy::start(server.port, Link::default()).await;
    server.introduce(proxy.port);
    let root = server.root();
    make_key(&root.join("locked"), "sesame");
    fs::copy(root.join("locked.pub"), root.join("authorized_keys")).unwrap();
    // `key` is also configured, but no longer authorised.
    let options = format!("IdentityFile {}/locked", root.display());
    let script = Script::new(&["wrong", "sesame"], None);
    let session = server.session(proxy.port, &options, &script);

    session.connect().await.unwrap();
    assert_eq!(script.asked(), ["passphrase", "passphrase"]);
    for _ in 0..2 {
        proxy.cut();
        session.list(&remote(&server.files())).await.unwrap();
    }
    assert!(proxy.connections() >= 3, "{}", proxy.connections());
    assert_eq!(script.asked().len(), 2);
}

#[tokio::test]
async fn passphrase_is_not_asked_for_a_key_the_server_does_not_want() {
    let server = Sshd::start("").await;
    server.introduce(server.port);
    let root = server.root();
    make_key(&root.join("locked"), "sesame");
    fs::write(root.join("authorized_keys"), "").unwrap();
    let script = Script::silent();
    let options = format!("IdentityFile {}/locked", root.display());
    let error = server.session(server.port, &options, &script).connect().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::AuthenticationFailed);
    assert!(script.asked().is_empty());
}

#[tokio::test]
async fn the_right_key_is_found_in_a_crowded_agent() {
    // OpenSSH hangs up after six wrong keys. The right one is ninth.
    let server = Sshd::start("PasswordAuthentication yes").await;
    server.introduce(server.port);
    let root = server.root();
    let mut keys: Vec<_> = (0..8).map(|n| root.join(format!("agent{n}"))).collect();
    keys.iter().for_each(|key| make_key(key, ""));
    keys.push(root.join("agent_right"));
    make_key(&keys[8], "");
    fs::copy(root.join("agent_right.pub"), root.join("authorized_keys")).unwrap();
    let agent = SshAgent::start(&root, &keys);

    let options = format!("IdentityAgent {}", agent.socket.display());
    let script = Script::silent();
    let session = server.session(server.port, &options, &script);
    session.connect().await.unwrap();
    assert!(script.asked().is_empty());
}

#[tokio::test]
async fn a_dead_agent_does_not_get_in_the_way() {
    let (server, _, script) = connected().await;
    let options = format!("IdentityAgent {}/nothing-here", server.root().display());
    server.session(server.port, &options, &script).connect().await.unwrap();
    assert!(script.asked().is_empty());
}

#[tokio::test]
async fn a_connection_lost_during_login_is_not_an_authentication_failure() {
    let server = Sshd::start("PasswordAuthentication yes").await;
    // Enough for the key exchange, not for the login.
    for cut_after in [2500, 2800, 3100] {
        let link = Link { cut_after: Some(cut_after), ..Default::default() };
        let proxy = Proxy::start(server.port, link).await;
        server.introduce(proxy.port);
        let script = Script::silent();
        let result = server.session(proxy.port, "", &script).connect().await;
        assert!(script.asked().is_empty(), "asked {:?} at {cut_after}", script.asked());
        if let Err(error) = result {
            assert_eq!(error.kind, ErrorKind::ConnectionLost, "at {cut_after}: {error}");
        }
    }
}

#[tokio::test]
async fn recovers_when_the_connection_silently_dies() {
    // If the app was told (wake from sleep, change of network), it takes at most one short check. If not,
    // it is found out by not getting an answer.
    let recovers = async |is_told: bool, limit| {
        let server = Sshd::start("").await;
        let proxy = Proxy::start(server.port, Link::default()).await;
        server.introduce(proxy.port);
        let script = Script::silent();
        let session = server.session(proxy.port, "", &script);
        let dir = remote(&server.files());
        session.list(&dir).await.unwrap();

        proxy.freeze();
        if is_told {
            session.network_changed();
        }
        let started = Instant::now();
        session.list(&dir).await.unwrap();
        assert!(started.elapsed() < Duration::from_secs(limit), "{:?}", started.elapsed());
        assert!(script.asked().is_empty());
    };
    tokio::join!(recovers(true, 7), recovers(false, 25));
}

#[tokio::test]
async fn an_unresponsive_server_is_reported() {
    // Accepts connections and never says a word.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = Sshd::start("").await;
    let started = Instant::now();
    let error = server.session(port, "", &Script::silent()).connect().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::TimedOut, "{error}");
    assert!(started.elapsed() < Duration::from_secs(17));
}

#[tokio::test]
async fn browsing_stays_quick_during_a_transfer() {
    let server = Sshd::start("").await;
    let link = Link {
        delay: Duration::from_millis(20),
        bytes_per_second: Some(2_000_000),
        ..Default::default()
    };
    let proxy = Proxy::start(server.port, link).await;
    server.introduce(proxy.port);
    let script = Script::silent();
    let session = server.session(proxy.port, "", &script);
    let files = server.files();
    fs::write(files.join("big"), noise(60_000_000)).unwrap();
    let big = remote(&files.join("big"));
    let local = server.root().join("copy");

    let transfer = tokio::spawn({
        let session = session.clone();
        async move { download(&session, &big, &local, |_| {}).await }
    });
    tokio::time::sleep(Duration::from_secs(3)).await;
    let mut slowest = Duration::ZERO;
    for _ in 0..5 {
        let started = Instant::now();
        session.list(&remote(&files)).await.unwrap();
        slowest = slowest.max(started.elapsed());
    }
    assert!(!transfer.is_finished());
    transfer.abort();
    println!("slowest listing during a transfer: {slowest:?}");
    assert!(slowest < Duration::from_secs(1), "{slowest:?}");
}

#[tokio::test]
async fn transfers_resume_across_dropped_connections() {
    let server = Sshd::start("").await;
    let link = Link { cut_after: Some(6_000_000), ..Default::default() };
    let proxy = Proxy::start(server.port, link).await;
    server.introduce(proxy.port);
    let session = server.session(proxy.port, "", &Script::silent());
    let data = noise(25_000_003);
    let local = server.root().join("local");
    fs::write(&local, &data).unwrap();
    let path = server.files().join("remote");

    let stored = upload(&session, &local, &remote(&path), Expect::Absent, |_| {}).await.unwrap();
    assert!(proxy.connections() > 3, "the connection was never cut");
    assert_eq!(stored.size, Some(data.len() as u64));
    assert!(fs::read(&path).unwrap() == data, "upload is corrupt");
    assert_eq!(names(&server.files()), ["remote"]);

    let copy = server.root().join("copy");
    download(&session, &remote(&path), &copy, |_| {}).await.unwrap();
    assert!(fs::read(&copy).unwrap() == data, "download is corrupt");
    assert_eq!(copy.metadata().unwrap().mtime(), path.metadata().unwrap().mtime());
    assert!(!names(&server.root()).iter().any(|name| name.contains("starport-part")));
}

/// Small files are made under their real name. The next try finds it taken, by nobody else.
#[tokio::test]
async fn a_small_upload_survives_losing_the_answer_to_its_first_request() {
    // While the answer is on its way, and once the data is.
    let (soon, later) = (Duration::ZERO, Duration::from_millis(225));
    tokio::join!(
        lose_the_answer(soon, Existing::Fail),
        lose_the_answer(soon, Existing::KeepBoth),
        lose_the_answer(later, Existing::Fail),
        lose_the_answer(later, Existing::KeepBoth),
    );
}

async fn lose_the_answer(wait: Duration, existing: Existing) {
    let server = Sshd::start("").await;
    let link = Link { delay: Duration::from_millis(150), ..Default::default() };
    let proxy = Proxy::start(server.port, link).await;
    server.introduce(proxy.port);
    let session = server.session(proxy.port, "", &Script::silent());
    let folder = remote(&server.files());
    session.list(&folder).await.unwrap();
    let local = server.root().join("small");
    fs::write(&local, "all of it").unwrap();
    let path = server.files().join("small");
    let ledger = Ledger::default();
    let cut = async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        tokio::time::sleep(wait).await;
        assert_eq!(fs::read(&path).unwrap(), b"", "it was too late");
        proxy.cut();
    };
    let (result, ()) = tokio::join!(upload_tree(&session, &local, &folder, existing, &ledger), cut);
    result.unwrap();
    assert_eq!(names(&server.files()), ["small"], "{existing:?}, {wait:?}");
    assert_eq!(fs::read(&path).unwrap(), b"all of it");
}

#[tokio::test]
async fn an_empty_file_that_was_there_before_is_not_ours() {
    let delay = Duration::from_millis(150);
    let server = Sshd::start("").await;
    let proxy = Proxy::start(server.port, Link { delay, ..Default::default() }).await;
    server.introduce(proxy.port);
    let session = server.session(proxy.port, "", &Script::silent());
    session.list(&remote(&server.files())).await.unwrap();
    let local = server.root().join("small");
    fs::write(&local, "mine").unwrap();
    let path = server.files().join("small");
    let theirs = fs::File::create(&path).unwrap();
    theirs.set_modified(SystemTime::now() - Duration::from_secs(60)).unwrap();
    let before = proxy.connections();
    let cut = async {
        tokio::time::sleep(delay * 3 / 2).await;
        proxy.cut();
    };
    let remote = remote(&path);
    let (result, ()) = tokio::join!(upload(&session, &local, &remote, Expect::Absent, |_| {}), cut);
    assert_eq!(result.unwrap_err().kind, ErrorKind::AlreadyExists);
    assert!(proxy.connections() > before, "the connection was never cut");
    assert_eq!(fs::read(&path).unwrap(), b"");
}

#[tokio::test]
async fn transfers_resume_when_the_old_network_goes_silent() {
    let server = Sshd::start("").await;
    let proxy = Proxy::start(server.port, Link::default()).await;
    server.introduce(proxy.port);
    let script = Script::silent();
    let session = server.session(proxy.port, "", &script);
    let local = server.root().join("local");
    // Larger than the 18 MiB freeze point plus SFTP's ~24 MiB read-ahead window so the download
    // genuinely stalls mid-transfer instead of finishing from already-buffered bytes.
    let data = noise(50_000_003);
    fs::write(&local, &data).unwrap();
    let path = remote(&server.files().join("remote"));
    let copy = server.root().join("copy");

    for sending in [true, false] {
        let change = OnceLock::new();
        let resumed = OnceLock::new();
        let progress = |p: Progress| {
            if let Some(&before) = change.get() {
                if proxy.connections() > before {
                    resumed.get_or_init(|| p.transferred);
                }
            } else if p.transferred >= 18_000_000 {
                change.set(proxy.connections()).unwrap();
                proxy.freeze();
                session.network_changed();
            }
        };
        let transfer = async {
            if sending {
                upload(&session, &local, &path, Expect::Absent, progress).await
            } else {
                download(&session, &path, &copy, progress).await
            }
        };
        tokio::time::timeout(Duration::from_secs(15), transfer)
            .await
            .expect("waited for the old connection to time out")
            .unwrap();
        let offset = resumed.into_inner().expect("did not reconnect");
        assert!(offset > 0, "started over instead of resuming");
    }
    assert!(fs::read(&copy).unwrap() == data, "corrupt after changing networks");
    assert_eq!(names(&server.files()), ["remote"]);
    assert!(script.asked().is_empty());
}

#[tokio::test]
async fn a_failed_upload_leaves_the_original_alone() {
    let server = Sshd::start("").await;
    let link = Link { bytes_per_second: Some(4_000_000), ..Default::default() };
    let proxy = Proxy::start(server.port, link).await;
    server.introduce(proxy.port);
    let session = server.session(proxy.port, "", &Script::silent());
    let path = server.files().join("site.html");
    fs::write(&path, "original").unwrap();
    let local = server.root().join("local");
    fs::write(&local, noise(20_000_000)).unwrap();

    let target = remote(&path);
    let transfer = upload(&session, &local, &target, Expect::Anything, |_| {});
    let interruption = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        proxy.kill();
    };
    let (result, ()) = tokio::join!(transfer, interruption);
    assert!(result.unwrap_err().is_transient());
    assert_eq!(fs::read_to_string(&path).unwrap(), "original");
}

#[tokio::test]
async fn replacing_a_file_keeps_its_permissions_and_symlinks() {
    let (server, session, _) = connected().await;
    let files = server.files();
    let local = server.root().join("local");
    fs::write(&local, "new").unwrap();
    fs::write(files.join("real"), "old").unwrap();
    fs::set_permissions(files.join("real"), fs::Permissions::from_mode(0o750)).unwrap();
    symlink("real", files.join("link")).unwrap();

    let link = remote(&files.join("link"));
    upload(&session, &local, &link, Expect::Anything, |_| {}).await.unwrap();
    assert!(files.join("link").symlink_metadata().unwrap().is_symlink());
    assert_eq!(fs::read_to_string(files.join("real")).unwrap(), "new");
    assert_eq!(files.join("real").metadata().unwrap().mode() & 0o7777, 0o750);
    assert_eq!(names(&files), ["link", "real"]);
}

#[tokio::test]
async fn a_file_in_a_read_only_folder_can_still_be_replaced() {
    let (server, session, _) = connected().await;
    let files = server.files();
    let local = server.root().join("local");
    fs::write(&local, "new").unwrap();
    fs::write(files.join("file"), "longer than new").unwrap();
    fs::set_permissions(&files, fs::Permissions::from_mode(0o555)).unwrap();
    let result =
        upload(&session, &local, &remote(&files.join("file")), Expect::Anything, |_| {}).await;
    fs::set_permissions(&files, fs::Permissions::from_mode(0o755)).unwrap();
    result.unwrap();
    assert_eq!(fs::read_to_string(files.join("file")).unwrap(), "new");
}

#[tokio::test]
async fn never_overwrites_somebody_elses_changes() {
    let (server, session, _) = connected().await;
    let path = server.files().join("shared");
    let local = server.root().join("local");
    fs::write(&path, "version 1").unwrap();
    let opened = download(&session, &remote(&path), &local, |_| {}).await.unwrap();

    fs::write(&local, "my edit").unwrap();
    let mine = Expect::Unchanged(opened.fingerprint());
    let saved = upload(&session, &local, &remote(&path), mine, |_| {}).await.unwrap();

    fs::write(&path, "their edit").unwrap();
    let mine = Expect::Unchanged(saved.fingerprint());
    let error = upload(&session, &local, &remote(&path), mine, |_| {}).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::RemoteChanged);
    assert_eq!(fs::read_to_string(&path).unwrap(), "their edit");

    let error = upload(&session, &local, &remote(&path), Expect::Absent, |_| {}).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::AlreadyExists);
    assert_eq!(names(&server.files()), ["shared"]);
}

/// An upload may succeed without us hearing of it: the connection drops, or the app is killed.
#[tokio::test]
async fn what_is_already_there_is_not_a_conflict() {
    let (server, session, _) = connected().await;
    let path = server.files().join("shared");
    let local = server.root().join("local");
    fs::write(&path, "version 1").unwrap();
    let opened = session.fingerprint(&remote(&path)).await.unwrap();
    let mine = Expect::Unchanged(opened);

    let data = noise(1_000_001);
    fs::write(&local, &data).unwrap();
    let first = upload(&session, &local, &remote(&path), mine, |_| {}).await.unwrap();
    let inode = path.metadata().unwrap().ino();
    let again = upload(&session, &local, &remote(&path), mine, |_| {}).await.unwrap();
    assert_eq!(first.fingerprint(), again.fingerprint());
    assert_eq!(session.fingerprint(&remote(&path)).await.unwrap(), again.fingerprint());
    assert_eq!(path.metadata().unwrap().ino(), inode, "uploaded for nothing");

    // The same size alone does not count.
    let mut other = data.clone();
    *other.last_mut().unwrap() ^= 1;
    fs::write(&local, &other).unwrap();
    let error = upload(&session, &local, &remote(&path), mine, |_| {}).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::RemoteChanged);
    assert!(fs::read(&path).unwrap() == data);
    assert_eq!(names(&server.files()), ["shared"]);

    fs::remove_file(&path).unwrap();
    let error = upload(&session, &local, &remote(&path), mine, |_| {}).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::RemoteChanged);
    assert!(error.message.contains("deleted"), "{error}");
}

/// Uploads "new" over "old", and does `meddle` with the temporary file and the target once everything
/// was sent, but before it is put in place.
async fn upload_with(meddle: fn(&Path, &Path)) -> (Result<Metadata, Error>, String) {
    let (server, session, _) = connected().await;
    let files = server.files();
    let path = files.join("file");
    let local = server.root().join("local");
    fs::write(&path, "old").unwrap();
    fs::write(&local, "new").unwrap();
    let progress = |progress: Progress| {
        if progress.transferred == 3 {
            let temporary = names(&files).into_iter().find(|name| name != "file").unwrap();
            meddle(&files.join(temporary), &path);
        }
    };
    let result = upload(&session, &local, &remote(&path), Expect::Anything, progress).await;
    assert_eq!(names(&files), ["file"]);
    (result, fs::read_to_string(&path).unwrap())
}

#[tokio::test]
async fn an_upload_that_disappeared_did_not_succeed() {
    // What is there has the same size, but is not what was sent.
    let (result, found) = upload_with(|temporary, _| fs::remove_file(temporary).unwrap()).await;
    let error = result.unwrap_err();
    assert!(error.message.contains("disappeared"), "{error}");
    assert_eq!(found, "old");
}

/// As if the connection dropped before we heard that renaming it worked.
#[tokio::test]
async fn an_upload_that_is_already_in_place_succeeded() {
    let (result, found) = upload_with(|from, to| fs::rename(from, to).unwrap()).await;
    assert_eq!(result.unwrap().size, Some(3));
    assert_eq!(found, "new");
}

#[tokio::test]
async fn saving_does_not_wait_for_transfers() {
    for options in ["", "MaxSessions 2"] {
        let server = Sshd::start(options).await;
        let link = Link { bytes_per_second: Some(3_000_000), ..Default::default() };
        let proxy = Proxy::start(server.port, link).await;
        server.introduce(proxy.port);
        let session = server.session(proxy.port, "", &Script::silent());
        let files = server.files();
        let mut transfers = Vec::new();
        let (ready, mut opened) = tokio::sync::watch::channel([false; 2]);
        for (i, name) in ["one", "two"].into_iter().enumerate() {
            fs::write(files.join(name), noise(9_000_000)).unwrap();
            let (session, path) = (session.clone(), remote(&files.join(name)));
            let local = server.root().join(name);
            let ready = ready.clone();
            transfers.push(tokio::spawn(async move {
                download(&session, &path, &local, |progress| {
                    if progress.transferred == 0 {
                        ready.send_modify(|open| open[i] = true);
                    }
                })
                .await
            }));
        }
        drop(ready);
        // Each download reports its initial position once it holds a channel.
        opened.wait_for(|open| open.iter().all(|&active| active)).await.unwrap();

        let local = server.root().join("page.html");
        fs::write(&local, "<html>").unwrap();
        let target = remote(&files.join("page.html"));
        let edits = session.for_edits();
        upload(&edits, &local, &target, Expect::Absent, |_| {}).await.unwrap();
        let waited = transfers.iter().any(|transfer| transfer.is_finished());
        // Where the server allows no further connection, waiting is all that is left.
        assert_eq!(waited, !options.is_empty(), "{options}");
        assert_eq!(fs::read(files.join("page.html")).unwrap(), b"<html>");
        for transfer in transfers {
            transfer.await.unwrap().unwrap();
        }
    }
}

#[tokio::test]
async fn a_reused_edit_channel_can_still_save_if_a_helper_is_refused() {
    let server = Sshd::start("").await;
    let proxy = Proxy::start(server.port, Link::default()).await;
    server.introduce(proxy.port);
    let script = Script::silent();
    let session = server.session(proxy.port, "", &script);
    let edits = session.for_edits();
    let local = server.root().join("local");
    fs::write(&local, "edited").unwrap();
    let first = remote(&server.files().join("first"));
    upload(&edits, &local, &first, Expect::Absent, |_| {}).await.unwrap();
    let (_, stream) = session.stream(&first, 0).await.unwrap();
    assert_eq!(proxy.connections(), 1);

    // Existing channels work, but the server will reject the extra login.
    fs::remove_file(server.root().join("authorized_keys")).unwrap();
    let second = server.files().join("second");
    upload(&edits, &local, &remote(&second), Expect::Absent, |_| {}).await.unwrap();
    assert_eq!(proxy.connections(), 2);
    assert!(script.asked().is_empty());
    assert_eq!(fs::read(second).unwrap(), b"edited");
    stream.abandon().await;
}

/// Even if something still holds on to the session.
#[tokio::test]
async fn disconnecting_leaves_nothing_behind() {
    let (server, session, _) = connected().await;
    let nobody_is_left = async || {
        for _ in 0..100 {
            if server.guests() == 0 {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    };
    let file = remote(&server.files()).join("file");
    let local = server.root().join("file");
    fs::write(&local, "hello").unwrap();
    upload(&session, &local, &file, Expect::Absent, |_| {}).await.unwrap();
    session.stat(&file).await.unwrap();
    assert_eq!(server.guests(), 2);

    session.disconnect().await;
    assert!(nobody_is_left().await);
    // Trying a transfer again still works.
    download(&session, &file, &server.root().join("back"), |_| {}).await.unwrap();
    assert!(nobody_is_left().await);
}

#[tokio::test]
async fn empty_files_and_odd_names() {
    let (server, session, _) = connected().await;
    let local = server.root().join("empty");
    fs::write(&local, "").unwrap();
    for name in ["a b", "-rf", "ünï", "quo\"te", "new\nline"] {
        let path = remote(&server.files()).join(name);
        upload(&session, &local, &path, Expect::Absent, |_| {}).await.unwrap();
        download(&session, &path, &server.root().join("back"), |_| {}).await.unwrap();
        session.remove_file(&path).await.unwrap();
    }
    assert!(names(&server.files()).is_empty());
}

#[tokio::test]
async fn reads_from_anywhere_and_keeps_the_connection() {
    let (server, session, _) = connected().await;
    let session = session.for_drive();
    let data = noise(3_000_000);
    fs::write(server.files().join("data"), &data).unwrap();
    symlink("data", server.files().join("link")).unwrap();
    let mut buffer = vec![0; 10_000];
    for (name, offset) in [("data", 0), ("link", 1_234_567), ("data", 2_990_000)] {
        let path = remote(&server.files().join(name));
        let (metadata, mut stream) = session.stream(&path, offset as u64).await.unwrap();
        assert_eq!(metadata.size, Some(data.len() as u64));
        let read = stream.read(&mut buffer).await.unwrap();
        assert_eq!(buffer[..read], data[offset..offset + read]);
        stream.abandon().await;
    }
    // All of that took one connection.
    assert_eq!(server.guests(), 1);
    let end = remote(&server.files().join("data"));
    for beyond in [0, 1] {
        let (_, mut stream) = session.stream(&end, data.len() as u64 + beyond).await.unwrap();
        assert_eq!(stream.read(&mut buffer).await.unwrap(), 0);
        stream.finish().await.unwrap();
    }
    let folder = session.stream(&remote(&server.files()), 0).await.err().unwrap();
    assert_eq!(folder.kind, ErrorKind::InvalidInput);
    let missing = session.stream(&end.join("nope"), 0).await.err().unwrap();
    assert!(!missing.is_transient(), "{missing}");
}

#[tokio::test]
async fn a_cancelled_upload_leaves_nothing_behind() {
    let server = Sshd::start("").await;
    let proxy =
        Proxy::start(server.port, Link { bytes_per_second: Some(2_000_000), ..Link::default() })
            .await;
    server.introduce(proxy.port);
    let session = server.session(proxy.port, "", &Script::silent());
    let local = server.root().join("local");
    fs::write(&local, noise(8_000_000)).unwrap();
    let path = remote(&server.files().join("file"));
    let (began, mut begun) = tokio::sync::watch::channel(false);
    let sending = tokio::spawn(async move {
        let progress = |progress: Progress| {
            began.send_if_modified(|began| {
                *began |= progress.transferred > 0;
                *began
            });
        };
        upload(&session, &local, &path, Expect::Absent, progress).await
    });
    begun.wait_for(|begun| *begun).await.unwrap();
    assert_eq!(names(&server.files()).len(), 1, "the temporary file");
    sending.abort();
    let _ = sending.await;
    for _ in 0..200 {
        if names(&server.files()).is_empty() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("left {:?}", names(&server.files()));
}

/// Connected over a link slow enough for large files to be striped.
async fn far_away() -> (Sshd, Proxy, SftpConnector) {
    let server = Sshd::start("").await;
    let link = Link { delay: Duration::from_millis(15), ..Link::default() };
    let proxy = Proxy::start(server.port, link).await;
    server.introduce(proxy.port);
    let connector = SftpConnector::new(server.target(proxy.port, ""), Script::silent());
    (server, proxy, connector)
}

#[tokio::test]
async fn small_files_that_grew_or_shrank_are_read_whole() {
    let server = Sshd::start("").await;
    server.introduce(server.port);
    let connector = SftpConnector::new(server.target(server.port, ""), Script::silent());
    let bulk = connector.open_bulk().await.unwrap().unwrap();
    let limit = bulk.small_file_limit() as usize;
    // What OpenSSH sends at once.
    let chunk = 256 * 1024 - 1024;
    let data = noise(limit + 1);
    let path = remote(&server.files().join("file"));
    let sizes = [0, 1, 5000, chunk - 1, chunk, chunk + 1, limit - 1, limit];
    for actual in sizes {
        fs::write(server.files().join("file"), &data[..actual]).unwrap();
        for listed in sizes.map(Some).into_iter().chain([None]) {
            let read = bulk.read_small(&path, listed.map(|size| size as u64)).await.unwrap();
            assert!(read == data[..actual], "{} of {actual}, listed as {listed:?}", read.len());
        }
    }
    // Too much to keep in memory, whether by one byte or by far.
    for actual in [limit + 1, 20_000_000] {
        fs::File::create(server.files().join("file")).unwrap().set_len(actual as u64).unwrap();
        for listed in sizes.map(Some).into_iter().chain([None, Some(actual)]) {
            let error = bulk.read_small(&path, listed.map(|size| size as u64)).await.err();
            let kind = error.map(|error| error.kind);
            assert_eq!(kind, Some(ErrorKind::TooLarge), "{actual}, listed as {listed:?}");
        }
    }
}

#[tokio::test]
async fn large_files_that_grew_or_shrank_are_read_whole() {
    let (server, proxy, connector) = far_away().await;
    let mut remote_files = connector.open(Purpose::Transfers).await.unwrap();
    let data = noise(20_000_000);
    let path = remote(&server.files().join("file"));
    let chunk = 256 * 1024 - 1024;
    let listed = 65 * chunk; // Just over 16 MiB, from which on files are striped.
    for (actual, offset) in [
        (listed, 0),
        (listed + 1, 0),
        (listed + chunk, 0),
        (data.len(), 0),
        (data.len(), 12_345),
        (listed - 1, 0),
        (5 * chunk, 0),
        (100, 0),
        (0, 0),
    ] {
        fs::write(server.files().join("file"), &data[..actual]).unwrap();
        let size = Some((listed + offset) as u64);
        let connections = proxy.connections();
        let mut reader = remote_files.read_sized(&path, offset as u64, size).await.unwrap();
        let mut read = Vec::new();
        reader.read_to_end(&mut read).await.unwrap();
        reader.finish().await.unwrap();
        assert!(read == data[offset..actual], "{} of {actual} from {offset}", read.len());
        assert!(actual < listed || proxy.connections() > connections, "{actual} was not striped");
    }
}

#[tokio::test]
async fn a_large_file_that_grows_meanwhile_is_read_whole() {
    let (server, proxy, connector) = far_away().await;
    let mut remote_files = connector.open(Purpose::Transfers).await.unwrap();
    // More than is read ahead, so that the end is still to come when the file grows.
    let (data, before) = (noise(72_000_000), 70_000_000);
    let file = server.files().join("file");
    fs::write(&file, &data[..before]).unwrap();
    let path = remote(&file);
    let connections = proxy.connections();
    let mut reader = remote_files.read_sized(&path, 0, Some(before as u64)).await.unwrap();
    let mut read = vec![0; 1000];
    reader.read_exact(&mut read).await.unwrap();
    fs::OpenOptions::new().append(true).open(&file).unwrap().write_all(&data[before..]).unwrap();
    reader.read_to_end(&mut read).await.unwrap();
    reader.finish().await.unwrap();
    assert!(read == data, "{} of {}", read.len(), data.len());
    assert!(proxy.connections() > connections, "it was not striped");
}

#[tokio::test]
async fn renaming_can_change_only_the_case() {
    let (server, session, _) = connected().await;
    let files = server.files();
    let (lower, upper) = (remote(&files.join("a.txt")), remote(&files.join("A.txt")));
    fs::write(files.join("a.txt"), "content").unwrap();
    session.rename(&lower, &upper, false).await.unwrap();
    assert_eq!(names(&files), ["A.txt"]);
    assert_eq!(fs::read_to_string(files.join("A.txt")).unwrap(), "content");

    // But not if there is another file by that name.
    fs::write(files.join("b.txt"), "other").unwrap();
    let error = session.rename(&upper, &remote(&files.join("b.txt")), false).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::AlreadyExists);
}

/// OpenSSH hangs up instead of answering when a password was one too many.
#[tokio::test]
async fn a_wrong_password_is_sent_only_once() {
    let server = Sshd::start("PasswordAuthentication yes\nMaxAuthTries 1").await;
    server.introduce(server.port);
    fs::remove_file(server.root().join("key")).unwrap();
    fs::remove_file(server.root().join("key.pub")).unwrap();
    let script = Script::new(&["wrong", "also wrong", "still wrong", "too much"], None);
    let error = server.session(server.port, "", &script).connect().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::AuthenticationFailed, "{error}");
    assert_eq!(script.asked(), ["password"; 3]);
    let retries: Vec<_> = script
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|request| matches!(request, SecretRequest::Password { retry: true, .. }))
        .collect();
    assert_eq!(retries, [false, true, true]);
}

#[tokio::test]
async fn browsing_preconnects_transfer_connection_and_channel() {
    let server = Sshd::start("LogLevel VERBOSE").await;
    let proxy =
        Proxy::start(server.port, Link { delay: Duration::from_millis(25), ..Link::default() })
            .await;
    server.introduce(proxy.port);
    let log_path = server.root().join("sshd.log");
    let counts = || {
        let log = fs::read_to_string(&log_path).unwrap_or_default();
        (
            log.matches("Accepted publickey for ").count(),
            log.matches("Starting session:").count(),
        )
    };

    let files = server.files();
    fs::write(files.join("tiny"), b"x").unwrap();
    let folder = files.join("dir");
    fs::create_dir(&folder).unwrap();
    for i in 0..4 {
        fs::write(folder.join(format!("f{i}")), format!("file-{i}")).unwrap();
    }

    // 1. After browsing connects, both the transfer SSH connection and one transfer SFTP channel
    //    are preinitialized in the background without waiting for a transfer.
    let session = server.session(proxy.port, "", &Script::silent());
    session.connect().await.unwrap();
    until(|| {
        let (logins, channels) = counts();
        logins >= 2 && channels >= 2
    })
    .await;
    assert_eq!(counts(), (2, 2));

    // A first single-file download needs 0 new SSH logins and 0 new SFTP channels.
    let dest = server.root().join("tiny.out");
    let (_, problems) = starport_core::download_tree(
        &session,
        &remote(&files.join("tiny")),
        &dest,
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(fs::read(&dest).unwrap(), b"x");
    assert_eq!(counts(), (2, 2));

    // Disconnect cleanly closes both connections.
    session.disconnect().await;
    until(|| server.guests() == 0).await;

    // 2. Starting a download immediately after `connect()` deduplicates with the in-flight
    //    background preconnect instead of opening a third SSH connection.
    let (before_logins, _) = counts();
    let session2 = server.session(proxy.port, "", &Script::silent());
    session2.connect().await.unwrap();
    let dest2 = server.root().join("tiny2.out");
    let (_, problems) = starport_core::download_tree(
        &session2,
        &remote(&files.join("tiny")),
        &dest2,
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(fs::read(&dest2).unwrap(), b"x");
    assert_eq!(counts().0 - before_logins, 2);

    // 3. Disconnecting immediately after `connect()` aborts any in-flight preconnect cleanly.
    session2.disconnect().await;
    until(|| server.guests() == 0).await;
    let session3 = server.session(proxy.port, "", &Script::silent());
    session3.connect().await.unwrap();
    session3.disconnect().await;
    until(|| server.guests() == 0).await;
}

#[tokio::test]
async fn a_session_that_transfers_nothing_opens_no_connection_just_in_case() {
    let server = Sshd::start("LogLevel VERBOSE").await;
    server.introduce(server.port);
    let log = server.root().join("sshd.log");
    let count = |what: &str| fs::read_to_string(&log).unwrap_or_default().matches(what).count();

    let connector = SftpConnector::for_browsing(server.target(server.port, ""), Script::silent());
    let session = Session::new(connector, 2);
    session.make_dir(&remote(&server.files().join("new"))).await.unwrap();
    // Long enough for a second connection to have appeared.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(count("Connection from "), 1);

    // It can still transfer, should it have to.
    fs::write(server.files().join("tiny"), b"x").unwrap();
    session.list(&remote(&server.files())).await.unwrap();
    let to = server.root().join("tiny.out");
    let ledger = starport_core::Ledger::default();
    let from = remote(&server.files().join("tiny"));
    let fail = starport_core::Existing::Fail;
    starport_core::download_tree(&session, &from, &to, fail, &ledger).await.unwrap();
    assert_eq!(fs::read(&to).unwrap(), b"x");
    assert_eq!(count("Accepted publickey for "), 2);
}

#[tokio::test]
async fn small_single_file_reads_handle_size_changes_and_offsets() {
    let server = Sshd::start("").await;
    server.introduce(server.port);
    let connector = SftpConnector::new(server.target(server.port, ""), Script::silent());
    let mut remote_files = connector.open(Purpose::Transfers).await.unwrap();
    let data = noise(600_000);
    let path = remote(&server.files().join("file"));

    for (actual, listed, offset) in [
        (0, Some(0), 0),
        (0, Some(10), 0),
        (1, Some(1), 0),
        (1, Some(0), 0),
        (1, Some(100), 0),
        (100, Some(1), 0),
        (100, Some(50), 25),
        (16_384, Some(16_384), 0),
        (16_384, Some(8_192), 0),
        (16_384, Some(32_768), 0),
        (600_000, Some(1), 0),
        (600_000, Some(600_000), 0),
        (600_000, Some(100_000), 0),
        (600_000, Some(600_000), 123_456),
        (600_000, None, 0),
    ] {
        fs::write(server.files().join("file"), &data[..actual]).unwrap();
        let mut reader = remote_files.read_sized(&path, offset as u64, listed).await.unwrap();
        let mut read = Vec::new();
        reader.read_to_end(&mut read).await.unwrap();
        reader.finish().await.unwrap();
        assert!(
            read == data[offset..actual],
            "actual={actual} listed={listed:?} offset={offset}: got {} bytes",
            read.len()
        );
    }
}

#[tokio::test]
async fn follow_and_download_tree_work_on_symlinks_and_dangling_links() {
    let (server, session, _) = connected().await;
    let files = server.files();
    fs::write(files.join("target.txt"), "hello world").unwrap();
    symlink("target.txt", files.join("good_link")).unwrap();
    symlink("missing.txt", files.join("broken_link")).unwrap();

    let good = remote(&files.join("good_link"));
    let broken = remote(&files.join("broken_link"));
    let meta = session.follow(&good).await.unwrap();
    assert_eq!(meta.kind, EntryKind::File);
    assert_eq!(meta.size, Some(11));
    assert_eq!(
        session.fingerprint(&good).await.unwrap(),
        session.fingerprint(&remote(&files.join("target.txt"))).await.unwrap()
    );
    assert_eq!(session.follow(&broken).await.unwrap_err().kind, ErrorKind::NotFound);

    let dest = server.root().join("downloaded.txt");
    let (_, problems) = starport_core::download_tree(
        &session,
        &good,
        &dest,
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(fs::read_to_string(&dest).unwrap(), "hello world");
}

#[tokio::test]
async fn cold_downloads_use_a_single_ssh_connection_and_handle_fifos() {
    let server = Sshd::start("LogLevel VERBOSE").await;
    let proxy = Proxy::start(server.port, Link { delay: Duration::from_millis(20), ..Link::default() })
        .await;
    server.introduce(proxy.port);
    let counts = || {
        let log = fs::read_to_string(server.root().join("sshd.log")).unwrap();
        (
            log.matches("Accepted publickey for ").count(),
            log.matches("Starting session:").count(),
        )
    };

    let files = server.files();
    fs::write(files.join("tiny"), b"z").unwrap();
    let folder = files.join("tree");
    fs::create_dir_all(folder.join("sub")).unwrap();
    fs::write(folder.join("sub/a.txt"), "alpha").unwrap();
    fs::write(folder.join("sub/b.txt"), "beta").unwrap();

    // 1. Cold single-file download opens only 1 SSH connection and 1 SFTP session.
    let session1 = server.session(proxy.port, "", &Script::silent());
    let out_file = server.root().join("tiny.out");
    let (_, problems) = starport_core::download_tree(
        &session1,
        &remote(&files.join("tiny")),
        &out_file,
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(fs::read(&out_file).unwrap(), b"z");
    assert_eq!(counts(), (1, 1));
    session1.disconnect().await;

    // 2. Cold folder download opens only 1 SSH connection and reuses the pre-opened dir handle.
    let (before_logins, _) = counts();
    let session2 = server.session(proxy.port, "", &Script::silent());
    let out_dir = server.root().join("tree.out");
    let (_, problems) = starport_core::download_tree(
        &session2,
        &remote(&folder),
        &out_dir,
        starport_core::Existing::Fail,
        &starport_core::Ledger::default(),
    )
    .await
    .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(contents(&out_dir), contents(&folder));
    assert_eq!(counts().0 - before_logins, 1);
    session2.disconnect().await;

    // 3. Pipelined STAT + OPENDIR on a FIFO returns EntryKind::Other without blocking.
    let fifo = files.join("pipe");
    run(std::process::Command::new("mkfifo").arg(&fifo));
    let connector = SftpConnector::new(server.target(proxy.port, ""), Script::silent());
    let mut remote_files = connector.open(Purpose::Transfers).await.unwrap();
    let meta = tokio::time::timeout(
        Duration::from_secs(5),
        remote_files.follow_for_download(&remote(&fifo), None, true),
    )
    .await
    .expect("STAT+OPENDIR hung on FIFO")
    .unwrap();
    assert_eq!(meta.kind, EntryKind::Other);
}

#[tokio::test]
async fn small_new_upload_fast_path_preserves_safety_and_edge_cases() {
    let server = Sshd::start("").await;
    let proxy = Proxy::start(server.port, Link { delay: Duration::from_millis(20), ..Link::default() })
        .await;
    server.introduce(proxy.port);
    let session = server.session(proxy.port, "", &Script::silent());
    let dir = tempfile::tempdir().unwrap();

    // 0-byte and small files take the direct `Expect::Absent` fast path cleanly.
    for (name, bytes) in [("empty.bin", Vec::new()), ("small.bin", noise(16_384))] {
        let src = dir.path().join(name);
        fs::write(&src, &bytes).unwrap();
        let dest = remote(&server.files().join(name));
        let meta = upload(&session, &src, &dest, Expect::Absent, |_| {}).await.unwrap();
        assert_eq!(meta.size, Some(bytes.len() as u64));
        assert_eq!(fs::read(server.files().join(name)).unwrap(), bytes);

        // Uploading again with Expect::Absent fails with AlreadyExists and leaves original intact.
        let other = dir.path().join(format!("other_{name}"));
        fs::write(&other, b"different").unwrap();
        let err = upload(&session, &other, &dest, Expect::Absent, |_| {}).await.unwrap_err();
        assert_eq!(err.kind, ErrorKind::AlreadyExists);
        assert_eq!(fs::read(server.files().join(name)).unwrap(), bytes);
    }

    // Existing symlink (pointing to an existing file) is rejected with AlreadyExists and preserved.
    symlink("small.bin", server.files().join("live_link")).unwrap();
    let src = dir.path().join("payload.txt");
    fs::write(&src, b"hello").unwrap();
    let err = upload(
        &session,
        &src,
        &remote(&server.files().join("live_link")),
        Expect::Absent,
        |_| {},
    )
    .await
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::AlreadyExists);
    assert!(server.files().join("live_link").symlink_metadata().unwrap().is_symlink());

    // Dangling symlink at destination: `OPEN(CREATE|EXCLUDE)` returns `EEXIST` without touching
    // the link, falling back to `prepare` which writes through the symlink to create its target.
    symlink("nowhere.txt", server.files().join("dangling")).unwrap();
    let meta = upload(
        &session,
        &src,
        &remote(&server.files().join("dangling")),
        Expect::Absent,
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!(meta.size, Some(5));
    assert!(server.files().join("dangling").symlink_metadata().unwrap().is_symlink());
    assert_eq!(fs::read(server.files().join("nowhere.txt")).unwrap(), b"hello");

    // Existing folder at destination falls back to `prepare` and reports InvalidInput.
    fs::create_dir(server.files().join("folder")).unwrap();
    let err = upload(
        &session,
        &src,
        &remote(&server.files().join("folder")),
        Expect::Absent,
        |_| {},
    )
    .await
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::InvalidInput);
}

fn hash_of(program: &str, path: &Path) -> Option<String> {
    let output = Command::new(program).arg(path).output().ok()?;
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    Some(text.trim_start_matches('\\').split_whitespace().next()?.to_owned())
}

#[tokio::test]
async fn the_server_calculates_hashes() {
    let (server, session, _script) = connected().await;
    let names = ["plain", "it's; $(a) `b` \"c\"", "new\nline \\ *", "-rf"];
    for name in names {
        let path = server.files().join(name);
        fs::write(&path, noise(100_000)).unwrap();
        for (algorithm, program) in [
            (HashAlgorithm::Md5, "md5sum"),
            (HashAlgorithm::Sha1, "sha1sum"),
            (HashAlgorithm::Sha256, "sha256sum"),
            (HashAlgorithm::Sha512, "sha512sum"),
        ] {
            let progress = |_| panic!("nothing has to be downloaded");
            let hash = hash_file(&session, &remote(&path), algorithm, progress).await.unwrap();
            assert!(hash.by_server, "{name} {algorithm:?}");
            // Not every Mac has these.
            if let Some(expected) = hash_of(program, &path) {
                assert_eq!(hash.hex, expected, "{name}");
            }
        }
    }

    let link = server.files().join("link");
    symlink("plain", &link).unwrap();
    let followed = hash_file(&session, &remote(&link), HashAlgorithm::Md5, |_| {}).await.unwrap();
    let plain = remote(&server.files().join("plain"));
    assert_eq!(followed, hash_file(&session, &plain, HashAlgorithm::Md5, |_| {}).await.unwrap());

    let missing = remote(&server.files().join("missing"));
    let error = hash_file(&session, &missing, HashAlgorithm::Md5, |_| {}).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::NotFound);
    let folder = remote(&server.files());
    let error = hash_file(&session, &folder, HashAlgorithm::Md5, |_| {}).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidInput);
}

#[tokio::test]
async fn hashes_are_calculated_here_if_there_is_no_shell() {
    for options in ["ForceCommand internal-sftp", "MaxSessions 1"] {
        let server = Sshd::start(options).await;
        server.introduce(server.port);
        let session = server.session(server.port, "", &Script::silent());
        let path = server.files().join("a");
        fs::write(&path, "hello").unwrap();
        let hash = hash_file(&session, &remote(&path), HashAlgorithm::Sha1, |_| {}).await;
        let hash = hash.unwrap();
        assert_eq!(hash.hex, "aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d", "{options}");
        assert!(!hash.by_server, "{options}");
    }
}

/// Whoever gives up on a large file should not keep the server busy with it.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn giving_up_on_a_hash_ends_it_on_the_server() {
    let (server, session, _script) = connected().await;
    let path = server.files().join("huge");
    // Takes no space, but a long time to read.
    fs::File::create(&path).unwrap().set_len(1 << 42).unwrap();
    let readers = || {
        let is_open = |process: &fs::DirEntry| {
            fs::read_link(process.path().join("fd/0")).is_ok_and(|open| open == path)
        };
        fs::read_dir("/proc").unwrap().flatten().filter(is_open).count()
    };
    let path = remote(&path);
    let work = hash_file(&session, &path, HashAlgorithm::Sha256, |_| {});
    assert!(tokio::time::timeout(Duration::from_secs(2), work).await.is_err());
    assert_eq!(readers(), 1);
    let given_up = Instant::now();
    while readers() > 0 {
        assert!(given_up.elapsed() < Duration::from_secs(15), "it is still at it");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
