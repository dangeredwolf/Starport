//! From one server to another, both of them real OpenSSH servers on this machine.
#![cfg(unix)]

mod common;

use std::{
    fs,
    num::NonZeroUsize,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    time::Duration,
};

use common::*;
use nfs3_server::{
    memfs::{MemFs, MemFsConfig},
    tcp::{Builder, NFSTcp},
};
use starport_core::{
    CopyLedger, EntryKind, ErrorKind, Existing, Origin, Problem, RemotePath, Result, Session,
    copy_entry, is_temporary_name, move_entry,
    nfs::{NfsConnector, NfsTarget},
};

struct Server {
    sshd: Sshd,
    proxy: Proxy,
    session: Session,
}

impl Server {
    async fn start(options: &str, link: Link) -> Self {
        let sshd = Sshd::start(options).await;
        let proxy = Proxy::start(sshd.port, link).await;
        sshd.introduce(proxy.port);
        let session = sshd.session(proxy.port, "", &Script::silent());
        Self { sshd, proxy, session }
    }

    async fn pair() -> (Self, Self) {
        tokio::join!(Self::start("", Link::default()), Self::start("", Link::default()))
    }

    fn files(&self) -> PathBuf {
        self.sshd.files()
    }

    /// Another connection to the same server, which does not know that it is.
    fn again(&self) -> Session {
        self.sshd.session(self.proxy.port, "", &Script::silent())
    }
}

async fn send(
    from: &Session,
    path: &Path,
    to: &Session,
    folder: &Path,
    existing: Existing,
    is_move: bool,
    ledger: &CopyLedger,
) -> Result<(RemotePath, Vec<Problem>)> {
    let link = path.symlink_metadata().unwrap().file_type();
    let kind = match link {
        kind if kind.is_symlink() => EntryKind::Symlink,
        kind if kind.is_dir() => EntryKind::Directory,
        _ => EntryKind::File,
    };
    let (path, folder) = (remote(path), remote(folder));
    let origin = Origin { session: from, path: &path, kind };
    match is_move {
        true => move_entry(origin, to, &folder, existing, ledger).await,
        false => copy_entry(origin, to, &folder, existing, ledger).await,
    }
}

/// Without anything to complain about.
async fn sent(
    from: &Session,
    path: &Path,
    to: &Session,
    folder: &Path,
    existing: Existing,
    is_move: bool,
) -> String {
    let ledger = CopyLedger::default();
    let result = send(from, path, to, folder, existing, is_move, &ledger).await;
    let (copy, problems) = result.unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    let totals = ledger.totals();
    assert!(totals.counted && totals.files == totals.files_done, "{totals:?}");
    assert_eq!(totals.bytes, totals.bytes_done);
    String::from_utf8(copy.file_name().unwrap().to_vec()).unwrap()
}

fn make_site(parent: &Path, large: usize) -> PathBuf {
    let site = parent.join("site");
    fs::create_dir_all(site.join("css/deep/er")).unwrap();
    fs::create_dir(site.join("empty")).unwrap();
    fs::write(site.join("index.html"), "<html>").unwrap();
    fs::write(site.join("nothing"), "").unwrap();
    fs::write(site.join("css/main.css"), noise(large)).unwrap();
    for n in 0..20 {
        fs::write(site.join(format!("css/deep/er/{n}")), n.to_string()).unwrap();
    }
    site
}

#[tokio::test]
async fn folders_are_copied_and_moved() {
    let (a, b) = Server::pair().await;
    let site = make_site(&a.files(), 3_000_000);
    let original = contents(&site);
    let name = sent(&a.session, &site, &b.session, &b.files(), Existing::Fail, false).await;
    assert_eq!(name, "site");
    assert!(contents(&b.files().join("site")) == original);
    assert!(contents(&site) == original, "a copy leaves the original alone");

    let error = send(
        &a.session,
        &site,
        &b.session,
        &b.files(),
        Existing::Fail,
        true,
        &CopyLedger::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::AlreadyExists);
    assert!(contents(&site) == original);

    let name = sent(&a.session, &site, &b.session, &b.files(), Existing::KeepBoth, true).await;
    assert_eq!(name, "site 2");
    assert!(contents(&b.files().join("site 2")) == original);
    assert!(names(&a.files()).is_empty(), "the original is gone");
    assert_eq!(names(&b.files()), ["site", "site 2"]);
}

#[tokio::test]
async fn files_of_all_sizes_and_links_to_them() {
    let (a, b) = Server::pair().await;
    for size in [0, 1, 524_288, 524_289, 5_000_001] {
        let (file, data) = (a.files().join("file"), noise(size));
        fs::write(&file, &data).unwrap();
        sent(&a.session, &file, &b.session, &b.files(), Existing::Replace, false).await;
        assert!(fs::read(b.files().join("file")).unwrap() == data, "corrupt at {size}");
    }
    let link = a.files().join("link");
    symlink("file", &link).unwrap();
    sent(&a.session, &link, &b.session, &b.files(), Existing::Fail, true).await;
    assert_eq!(fs::read(b.files().join("link")).unwrap().len(), 5_000_001);
    assert_eq!(names(&a.files()), ["file"], "only the link is gone");
    assert_eq!(names(&b.files()), ["file", "link"], "no temporary files");
}

#[tokio::test]
async fn merging_keeps_what_only_the_other_server_has() {
    let (a, b) = Server::pair().await;
    let site = make_site(&a.files(), 700_000);
    let original = contents(&site);
    fs::create_dir(b.files().join("site")).unwrap();
    fs::write(b.files().join("site/index.html"), "old").unwrap();
    fs::write(b.files().join("site/theirs"), "untouched").unwrap();
    sent(&a.session, &site, &b.session, &b.files(), Existing::Replace, true).await;
    assert_eq!(fs::read_to_string(b.files().join("site/theirs")).unwrap(), "untouched");
    fs::remove_file(b.files().join("site/theirs")).unwrap();
    assert!(contents(&b.files().join("site")) == original);
    assert!(names(&a.files()).is_empty());
    assert_eq!(names(&b.files()), ["site"], "nothing else is left behind");
}

#[tokio::test]
async fn survives_bad_networks_on_both_ends() {
    let link = |cut_after| Link { cut_after: Some(cut_after), ..Link::default() };
    let (a, b) =
        tokio::join!(Server::start("", link(7_000_000)), Server::start("", link(6_000_000)));
    let site = make_site(&a.files(), 20_000_000);
    let original = contents(&site);
    sent(&a.session, &site, &b.session, &b.files(), Existing::Fail, true).await;
    assert!(contents(&b.files().join("site")) == original);
    assert!(names(&a.files()).is_empty());
    for server in [&a, &b] {
        assert!(server.proxy.connections() > 3, "{}", server.proxy.connections());
    }
}

/// Each copy takes a connection to both servers, of which there are only two or even one.
#[tokio::test]
async fn copies_in_both_directions_do_not_wait_for_each_other_forever() {
    for options in ["", "MaxSessions 1"] {
        let (a, b) = tokio::join!(
            Server::start(options, Link::default()),
            Server::start(options, Link::default())
        );
        let (out, back) = (a.sshd.root().join("in"), b.sshd.root().join("in"));
        for folder in [&out, &back] {
            fs::create_dir(folder).unwrap();
        }
        for n in 0..8 {
            fs::write(a.files().join(format!("a{n}")), noise(1_000_000)).unwrap();
            fs::write(b.files().join(format!("b{n}")), noise(1_000_000)).unwrap();
        }
        let copies = futures_util::future::join_all((0..8).map(|n| {
            let (a, b, out, back) = (&a, &b, &out, &back);
            async move {
                let (there, here) =
                    (a.files().join(format!("a{n}")), b.files().join(format!("b{n}")));
                tokio::join!(
                    sent(&a.session, &there, &b.session, back, Existing::Fail, false),
                    sent(&b.session, &here, &a.session, out, Existing::Fail, false),
                );
            }
        }));
        tokio::time::timeout(Duration::from_secs(45), copies).await.expect("they are stuck");
        assert_eq!((names(&out).len(), names(&back).len()), (8, 8));
    }
}

#[tokio::test]
async fn the_original_stays_until_everything_has_arrived() {
    let (a, b) = Server::pair().await;
    let site = make_site(&a.files(), 700_000);
    let original = contents(&site);
    let locked = site.join("css/deep/er/7");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let ledger = CopyLedger::default();
    let folder = b.files();
    let run = || send(&a.session, &site, &b.session, &folder, Existing::Fail, true, &ledger);
    let (_, problems) = run().await.unwrap();
    assert_eq!(problems.len(), 2, "{problems:?}");
    assert_eq!(problems[0].path, locked.display().to_string());
    assert_eq!(problems[0].error.kind, ErrorKind::PermissionDenied);
    assert!(problems[1].error.message.contains("kept the original"), "{problems:?}");
    assert_eq!(names(&site).len(), 4);

    fs::set_permissions(&locked, fs::Permissions::from_mode(0o600)).unwrap();
    let (_, problems) = run().await.unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert!(contents(&b.files().join("site")) == original);
    assert!(names(&a.files()).is_empty());
}

#[tokio::test]
async fn the_original_stays_if_the_upload_disappears() {
    let link = Link { bytes_per_second: Some(2_000_000), ..Link::default() };
    let (a, b) = tokio::join!(Server::start("", link), Server::start("", Link::default()));
    let (original, copy) = (a.files().join("file"), b.files().join("file"));
    let new = noise(2_000_000);
    let old = vec![0; new.len()];
    fs::write(&original, &new).unwrap();
    fs::write(&copy, &old).unwrap();

    let ledger = CopyLedger::default();
    let folder = b.files();
    let moving = send(&a.session, &original, &b.session, &folder, Existing::Replace, true, &ledger);
    let meddling = async {
        loop {
            // It is empty until the data arrives.
            let temporary = names(&folder).into_iter().find(|name| name.ends_with("-upload"));
            if let Some(temporary) = temporary.map(|name| folder.join(name))
                && fs::metadata(&temporary).is_ok_and(|found| found.len() > 0)
            {
                return fs::remove_file(temporary).unwrap();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let (result, ()) = tokio::join!(moving, meddling);
    assert!(result.is_err() || !result.unwrap().1.is_empty());
    assert!(fs::read(&original).unwrap() == new);
    assert!(fs::read(&copy).unwrap() == old);
}

#[tokio::test]
async fn what_appears_during_a_move_is_not_deleted() {
    let slow = Link { bytes_per_second: Some(4_000_000), ..Link::default() };
    let (a, b) = tokio::join!(Server::start("", Link::default()), Server::start("", slow));
    let site = make_site(&a.files(), 6_000_000);
    let ledger = CopyLedger::default();
    let folder = b.files();
    let moving = send(&a.session, &site, &b.session, &folder, Existing::Fail, true, &ledger);
    let adding = async {
        while !(ledger.totals().counted && ledger.totals().bytes_done > 1_000_000) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        fs::write(site.join("css/late"), "new").unwrap();
    };
    let (result, ()) = tokio::join!(moving, adding);
    let (_, problems) = result.unwrap();
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(problems[0].path, site.join("css/late").display().to_string());
    assert_eq!(contents(&site), [("css".into(), None), ("css/late".into(), Some(b"new".into()))]);
    assert!(!b.files().join("site/css/late").exists());
}

#[tokio::test]
async fn nothing_is_copied_onto_or_into_itself() {
    let a = Server::start("", Link::default()).await;
    let again = a.again();
    let site = make_site(&a.files(), 700_000);
    fs::create_dir(site.join("site")).unwrap();
    let original = contents(&a.files());
    let file = site.join("index.html");
    // By another path as well, as if it were a share.
    let alias = a.sshd.root().join("alias");
    symlink(a.files(), &alias).unwrap();
    // One in which the name of the folder does not come up.
    let shortcut = a.sshd.root().join("shortcut");
    symlink(site.join("css"), &shortcut).unwrap();
    for is_move in [false, true] {
        for (path, folder) in [
            (&file, &site),
            (&file, &alias.join("site")),
            (&site, &a.files()),
            (&site.join("site"), &a.files()),
            (&site, &site),
            (&site, &site.join("css")),
            (&site, &alias.join("site/css/deep")),
            (&site, &shortcut),
            (&site, &shortcut.join("deep")),
        ] {
            let ledger = CopyLedger::default();
            let error = send(&a.session, path, &again, folder, Existing::Replace, is_move, &ledger)
                .await
                .unwrap_err();
            assert_eq!(error.kind, ErrorKind::InvalidInput, "{error}");
            assert!(contents(&a.files()) == original, "{path:?} to {folder:?}");
        }
    }
    // But elsewhere on the same server is fine, also by the very same session.
    fs::create_dir(a.files().join("else")).unwrap();
    let target = a.files().join("else");
    sent(&a.session, &site, &again, &target, Existing::Replace, false).await;
    assert!(contents(&target.join("site")) == contents(&site));
    let name = sent(&a.session, &file, &a.session, &site, Existing::KeepBoth, false).await;
    assert_eq!(name, "index 2.html");
}

#[tokio::test]
async fn names_that_the_other_server_cannot_tell_apart_replace_nothing() {
    let mut config = MemFsConfig::default();
    for folder in ["/site", "/site/Docs", "/site/docs"] {
        config.add_dir(folder);
    }
    for (path, content) in [
        ("/site/README", "upper"),
        ("/site/readme", "lower"),
        ("/site/Docs/a", "upper"),
        ("/site/docs/a", "lower"),
        ("/site/other", "other"),
    ] {
        config.add_file(path, content.as_bytes().to_vec());
    }
    let listener = Builder::new()
        .filesystem(MemFs::new(config).unwrap())
        .export_name("/")
        .max_rpc_record_size(NonZeroUsize::new(4 * 1024 * 1024).unwrap())
        .bind((std::net::Ipv4Addr::LOCALHOST, 0).into())
        .await
        .unwrap();
    let port = Some(listener.get_listen_port());
    tokio::spawn(async move { listener.handle_forever().await });
    let target = NfsTarget { host: "127.0.0.1".into(), port, ..Default::default() };
    let from = Session::new(NfsConnector::new(target), 4);

    let b = Server::start("", Link::default()).await;
    fs::write(b.files().join("probe"), "").unwrap();
    let tells_apart = !b.files().join("PROBE").exists();
    fs::remove_file(b.files().join("probe")).unwrap();

    let path = RemotePath::from("/site");
    let origin = Origin { session: &from, path: &path, kind: EntryKind::Directory };
    let ledger = CopyLedger::default();
    let folder = remote(&b.files());
    let (_, problems) =
        move_entry(origin, &b.session, &folder, Existing::Fail, &ledger).await.unwrap();
    let copied = names(&b.files().join("site"));
    if tells_apart {
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(copied, ["Docs", "README", "docs", "other", "readme"]);
        assert_eq!(from.stat(&path).await.unwrap_err().kind, ErrorKind::NotFound);
    } else {
        assert_eq!(problems.len(), 3, "{problems:?}");
        assert_eq!(copied.len(), 3);
        // Whichever came first is what it is, and nothing is lost.
        assert_eq!(from.list(&path).await.unwrap().len(), 5);
    }
}

#[tokio::test]
async fn retry_preserves_new_contents() {
    let (a, b) = Server::pair().await;
    let folder = b.files();
    let site = a.files().join("site");
    fs::create_dir(&site).unwrap();
    let locked = site.join("locked");
    let edited = site.join("edited");
    fs::write(&locked, "locked").unwrap();
    fs::write(&edited, "first").unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let ledger = CopyLedger::default();
    let run = || send(&a.session, &site, &b.session, &folder, Existing::Fail, true, &ledger);
    let (_, problems) = run().await.unwrap();
    assert!(problems.iter().any(|p| p.error.kind == ErrorKind::PermissionDenied));
    let copied = folder.join("site/edited");
    assert_eq!(fs::read_to_string(&copied).unwrap(), "first");
    fs::write(&edited, "second version").unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o600)).unwrap();
    let result = run().await;
    let original = fs::read_to_string(&edited).ok();
    let dest = fs::read_to_string(&copied).ok();
    assert!(
        original.as_deref() == Some("second version") || dest.as_deref() == Some("second version"),
        "source {original:?}, destination {dest:?}, move {result:?}"
    );
}

#[tokio::test]
async fn trying_again_replaces_nothing_that_appeared() {
    for existing in [Existing::KeepBoth, Existing::Fail] {
        let (a, b) = Server::pair().await;
        let (folder, site) = (b.files(), a.files().join("site"));
        fs::create_dir(&site).unwrap();
        let files = [("small.txt", noise(1000)), ("large.txt", noise(700_000))];
        for (name, data) in &files {
            fs::write(site.join(name), data).unwrap();
            fs::set_permissions(site.join(name), fs::Permissions::from_mode(0o000)).unwrap();
        }
        let ledger = CopyLedger::default();
        let run = || send(&a.session, &site, &b.session, &folder, existing, true, &ledger);
        assert!(!run().await.unwrap().1.is_empty());
        let there = folder.join("site");
        for (name, _) in &files {
            fs::set_permissions(site.join(name), fs::Permissions::from_mode(0o600)).unwrap();
            fs::write(there.join(name), "").unwrap();
        }
        // So that there is something left to do after that.
        fs::set_permissions(&site, fs::Permissions::from_mode(0o555)).unwrap();
        let (_, problems) = run().await.unwrap();
        for (name, _) in &files {
            assert!(fs::read(there.join(name)).unwrap().is_empty(), "{existing:?} replaced {name}");
        }
        fs::set_permissions(&site, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!problems.is_empty());
        if existing == Existing::Fail {
            assert!(problems.iter().any(|p| p.error.kind == ErrorKind::AlreadyExists));
            assert_eq!(names(&site).len(), 2, "the original stays");
            continue;
        }
        let (_, problems) = run().await.unwrap();
        assert!(problems.is_empty(), "{problems:?}");
        assert!(!site.exists());
        assert_eq!(names(&there), ["large 2.txt", "large.txt", "small 2.txt", "small.txt"]);
        assert!(fs::read(there.join("small 2.txt")).unwrap() == files[0].1);
        assert!(fs::read(there.join("large 2.txt")).unwrap() == files[1].1);
    }
}

/// What was cut off may be there in part, or without us having heard of it. That is nobody else's.
#[tokio::test]
async fn an_interrupted_copy_does_not_get_in_its_own_way() {
    let link = Link { bytes_per_second: Some(1_000_000), ..Link::default() };
    let (a, b) = tokio::join!(Server::start("", Link::default()), Server::start("", link));
    let site = a.files().join("site");
    fs::create_dir(&site).unwrap();
    for n in 0..60 {
        fs::write(site.join(n.to_string()), noise(20_000 + n)).unwrap();
    }
    let (folder, ledger) = (b.files(), CopyLedger::default());
    let mut interruptions = 0;
    let problems = loop {
        let copy = send(&a.session, &site, &b.session, &folder, Existing::KeepBoth, false, &ledger);
        match tokio::time::timeout(Duration::from_millis(400) * (1 + interruptions), copy).await {
            Ok(result) => break result.unwrap().1,
            Err(_) => interruptions += 1,
        }
    };
    assert!(problems.is_empty() && interruptions > 0, "{interruptions}, {problems:?}");
    // Temporary files are cleaned up in the background.
    let mut copied = contents(&folder.join("site"));
    copied.retain(|(name, _)| !is_temporary_name(name.as_bytes()));
    let names: Vec<_> = copied.iter().map(|(name, _)| name).collect();
    assert_eq!(names.len(), 60, "{names:?}");
    assert!(copied == contents(&site));
}

/// A folder with two files that was copied, but couldn't be deleted.
struct Undeleted {
    a: Server,
    b: Server,
    site: PathBuf,
    ledger: CopyLedger,
}

impl Undeleted {
    async fn new() -> Self {
        let (a, b) = Server::pair().await;
        let site = a.files().join("site");
        fs::create_dir(&site).unwrap();
        for name in ["one", "two"] {
            fs::write(site.join(name), name).unwrap();
            age(&site.join(name), 1000);
        }
        let this = Self { a, b, site, ledger: CopyLedger::default() };
        this.lock(true);
        let problems = this.run().await;
        assert!(!problems.is_empty());
        assert!(problems.iter().all(|p| p.error.kind == ErrorKind::PermissionDenied));
        assert_eq!(contents(&this.copy()), contents(&this.site));
        this.lock(false);
        this
    }

    fn lock(&self, is_locked: bool) {
        let mode = if is_locked { 0o555 } else { 0o755 };
        fs::set_permissions(&self.site, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn copy(&self) -> PathBuf {
        self.b.files().join("site")
    }

    async fn run(&self) -> Vec<Problem> {
        let (from, to) = (&self.a.session, &self.b.session);
        let folder = self.b.files();
        send(from, &self.site, to, &folder, Existing::Fail, true, &self.ledger).await.unwrap().1
    }
}

/// Makes a file look as if it was last changed that many seconds ago.
fn age(file: &Path, seconds: u64) {
    let time = std::time::SystemTime::now() - Duration::from_secs(seconds);
    fs::File::options().write(true).open(file).unwrap().set_modified(time).unwrap();
}

fn read(path: PathBuf) -> String {
    fs::read_to_string(path).unwrap()
}

#[tokio::test]
async fn deleting_the_original_can_be_tried_again() {
    let moved = Undeleted::new().await;
    // Nothing is sent again, or these would change.
    let modified = |name| fs::metadata(moved.copy().join(name)).unwrap().modified().unwrap();
    let before = (modified("one"), modified("two"));
    let problems = moved.run().await;
    assert!(problems.is_empty(), "{problems:?}");
    assert!(names(&moved.a.files()).is_empty());
    assert_eq!(read(moved.copy().join("one")), "one");
    assert_eq!((modified("one"), modified("two")), before);
    // As if we had not heard that it worked.
    let origin = remote(&moved.site);
    let origin = Origin { session: &moved.a.session, path: &origin, kind: EntryKind::Directory };
    let folder = remote(&moved.b.files());
    let again = move_entry(origin, &moved.b.session, &folder, Existing::Fail, &moved.ledger).await;
    assert!(again.unwrap().1.is_empty());
}

#[tokio::test]
async fn what_changed_before_the_original_is_deleted_is_copied_again() {
    let moved = Undeleted::new().await;
    // Of the same size, so only the time tells.
    fs::write(moved.site.join("one"), "ONE").unwrap();
    age(&moved.site.join("one"), 500);
    fs::write(moved.site.join("three"), "three").unwrap();
    fs::create_dir(moved.site.join("empty")).unwrap();
    fs::remove_file(moved.copy().join("two")).unwrap();
    let problems = moved.run().await;
    assert!(problems.is_empty(), "{problems:?}");
    assert!(names(&moved.a.files()).is_empty());
    assert_eq!(names(&moved.copy()), ["empty", "one", "three", "two"]);
    for (name, expected) in [("one", "ONE"), ("two", "two"), ("three", "three")] {
        assert_eq!(read(moved.copy().join(name)), expected);
    }
}

#[tokio::test]
async fn a_copy_that_was_deleted_is_made_again() {
    let moved = Undeleted::new().await;
    fs::remove_dir_all(moved.copy()).unwrap();
    let problems = moved.run().await;
    assert!(problems.is_empty(), "{problems:?}");
    assert!(names(&moved.a.files()).is_empty());
    assert_eq!((read(moved.copy().join("one")), read(moved.copy().join("two"))), {
        ("one".into(), "two".into())
    });
}

#[tokio::test]
async fn retry_restores_an_empty_folder_before_deleting_its_original() {
    let (a, b) = Server::pair().await;
    let (site, folder) = (a.files().join("site"), b.files());
    fs::create_dir_all(site.join("empty")).unwrap();
    let ledger = CopyLedger::default();
    let run = || send(&a.session, &site, &b.session, &folder, Existing::Fail, true, &ledger);

    // Prevent cleanup of the child, then remove only its copy.
    fs::set_permissions(&site, fs::Permissions::from_mode(0o555)).unwrap();
    let result = run().await;
    fs::set_permissions(&site, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(result.unwrap().1.iter().any(|p| p.error.kind == ErrorKind::PermissionDenied));
    let copy = folder.join("site/empty");
    fs::remove_dir(&copy).unwrap();
    let (_, problems) = run().await.unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert!(copy.is_dir());
    assert!(!site.exists());
}

#[tokio::test]
async fn a_copy_that_somebody_replaced_is_not_the_copy() {
    let moved = Undeleted::new().await;
    for (name, text) in [("one", "111"), ("two", "something else")] {
        fs::write(moved.copy().join(name), text).unwrap();
        age(&moved.copy().join(name), 500);
    }
    // And again, as it does not get better by itself.
    for _ in 0..2 {
        let problems = moved.run().await;
        let changed = problems.iter().filter(|p| p.error.kind == ErrorKind::RemoteChanged);
        assert_eq!(changed.count(), 2, "{problems:?}");
        assert_eq!((read(moved.site.join("one")), read(moved.site.join("two"))), {
            ("one".into(), "two".into())
        });
        assert_eq!(read(moved.copy().join("one")), "111");
        assert_eq!(read(moved.copy().join("two")), "something else");
    }
    // Until there is room for it.
    fs::remove_file(moved.copy().join("one")).unwrap();
    fs::remove_file(moved.copy().join("two")).unwrap();
    let problems = moved.run().await;
    assert!(problems.is_empty(), "{problems:?}");
    assert!(names(&moved.a.files()).is_empty());
}

/// The same for the part of a folder that was copied before something else went wrong.
#[tokio::test]
async fn going_on_with_a_move_checks_what_is_there() {
    let (a, b) = Server::pair().await;
    let (site, folder) = (a.files().join("site"), b.files());
    fs::create_dir(&site).unwrap();
    for name in ["locked", "edited", "lost", "replaced", "same"] {
        fs::write(site.join(name), name).unwrap();
        age(&site.join(name), 1000);
    }
    fs::set_permissions(site.join("locked"), fs::Permissions::from_mode(0o000)).unwrap();
    let ledger = CopyLedger::default();
    let run = || send(&a.session, &site, &b.session, &folder, Existing::Fail, true, &ledger);
    assert_eq!(run().await.unwrap().1.len(), 2);
    fs::set_permissions(site.join("locked"), fs::Permissions::from_mode(0o600)).unwrap();

    let copy = folder.join("site");
    fs::write(site.join("edited"), "EDITED").unwrap();
    age(&site.join("edited"), 500);
    fs::remove_file(copy.join("lost")).unwrap();
    fs::write(copy.join("replaced"), "REPLACED").unwrap();
    age(&copy.join("replaced"), 500);
    let same = fs::metadata(copy.join("same")).unwrap().modified().unwrap();
    let (_, problems) = run().await.unwrap();
    assert_eq!(problems.len(), 2, "{problems:?}");
    assert_eq!(problems[0].path, site.join("replaced").display().to_string());
    assert_eq!(problems[0].error.kind, ErrorKind::RemoteChanged);
    assert_eq!(names(&site).len(), 5, "the original stays");
    assert_eq!(read(copy.join("edited")), "EDITED");
    assert_eq!(read(copy.join("lost")), "lost");
    assert_eq!(read(copy.join("replaced")), "REPLACED");
    assert_eq!(fs::metadata(copy.join("same")).unwrap().modified().unwrap(), same);
}

#[tokio::test]
async fn single_files_are_checked_as_well() {
    let (a, b) = Server::pair().await;
    let (parent, folder) = (a.files().join("parent"), b.files());
    fs::create_dir(&parent).unwrap();
    let file = parent.join("file");
    fs::write(&file, "first").unwrap();
    age(&file, 1000);
    let lock = |mode| fs::set_permissions(&parent, fs::Permissions::from_mode(mode)).unwrap();
    let ledger = CopyLedger::default();
    let run = || send(&a.session, &file, &b.session, &folder, Existing::Fail, true, &ledger);
    lock(0o555);
    let (_, problems) = run().await.unwrap();
    assert_eq!(problems[0].error.kind, ErrorKind::PermissionDenied, "{problems:?}");
    lock(0o755);

    let copy = folder.join("file");
    fs::write(&copy, "other").unwrap();
    age(&copy, 500);
    assert_eq!(run().await.unwrap_err().kind, ErrorKind::RemoteChanged);
    assert_eq!((read(file.clone()), read(copy.clone())), ("first".into(), "other".into()));

    fs::remove_file(&copy).unwrap();
    fs::write(&file, "later").unwrap();
    let (_, problems) = run().await.unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert!(!file.exists());
    assert_eq!(read(copy), "later");
    assert_eq!(names(&folder), ["file"]);
}

#[tokio::test]
async fn changes_and_folders_that_appear_during_a_move_are_not_deleted() {
    let slow = Link { bytes_per_second: Some(4_000_000), ..Link::default() };
    let (a, b) = tokio::join!(Server::start("", Link::default()), Server::start("", slow));
    let site = make_site(&a.files(), 6_000_000);
    age(&site.join("index.html"), 1000);
    symlink("index.html", site.join("link")).unwrap();
    let ledger = CopyLedger::default();
    let folder = b.files();
    let moving = send(&a.session, &site, &b.session, &folder, Existing::Fail, true, &ledger);
    let adding = async {
        let started = || {
            let totals = ledger.totals();
            totals.counted && totals.bytes_done > 1_000_000
        };
        while !(started() && folder.join("site/index.html").exists()) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        fs::create_dir(site.join("css/late")).unwrap();
        fs::write(site.join("index.html"), "<HTML>").unwrap();
    };
    let moving =
        tokio::time::timeout(Duration::from_secs(45), async { tokio::join!(moving, adding).0 });
    let (_, mut problems) = moving.await.expect("it is stuck").unwrap();
    problems.sort_by(|a, b| a.path.cmp(&b.path));
    let paths: Vec<_> = problems.iter().map(|problem| PathBuf::from(&problem.path)).collect();
    assert_eq!(paths, [site.join("css/late"), site.join("index.html")], "{problems:?}");
    assert_eq!(problems[1].error.kind, ErrorKind::RemoteChanged);
    assert_eq!(
        contents(&site),
        [
            ("css".into(), None),
            ("css/late".into(), None),
            ("index.html".into(), Some(b"<HTML>".into())),
        ]
    );

    let (_, problems) =
        send(&a.session, &site, &b.session, &folder, Existing::Fail, true, &ledger).await.unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert!(names(&a.files()).is_empty());
    assert_eq!(read(folder.join("site/index.html")), "<HTML>");
    assert!(folder.join("site/css/late").is_dir());
}

/// What it leads to is not deleted with a link, but where it leads is.
#[tokio::test]
async fn a_link_that_was_replaced_is_copied_again() {
    let (a, b) = Server::pair().await;
    let site = a.files().join("site");
    fs::create_dir(&site).unwrap();
    for name in ["one", "two"] {
        fs::write(a.files().join(name), name).unwrap();
        age(&a.files().join(name), 1000);
    }
    let link = site.join("link");
    symlink("../one", &link).unwrap();
    let lock = |mode| fs::set_permissions(&site, fs::Permissions::from_mode(mode)).unwrap();
    // As part of a folder, and by itself.
    for path in [&site, &link] {
        let ledger = CopyLedger::default();
        let folder = b.files();
        let run = || send(&a.session, path, &b.session, &folder, Existing::Fail, true, &ledger);
        lock(0o555);
        let (_, problems) = run().await.unwrap();
        assert_eq!(problems[0].error.kind, ErrorKind::PermissionDenied, "{problems:?}");
        lock(0o755);

        fs::remove_file(&link).unwrap();
        // It would have to be changed in the same second to not show.
        tokio::time::sleep(Duration::from_millis(1100)).await;
        symlink("../two", &link).unwrap();
        let (copy, problems) = run().await.unwrap();
        assert!(problems.is_empty(), "{problems:?}");
        assert!(link.symlink_metadata().is_err());
        let copy = PathBuf::from(copy.to_string());
        assert_eq!(read(if path == &site { copy.join("link") } else { copy }), "two");
        fs::create_dir_all(&site).unwrap();
        symlink("../one", &link).unwrap();
    }
}
