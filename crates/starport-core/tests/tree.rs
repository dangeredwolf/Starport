//! Whole folders, against a real OpenSSH server on this machine.
#![cfg(unix)]

mod common;
#[macro_use]
#[path = "common/stub.rs"]
mod stub;

use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    pin::Pin,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
    task::{Context, Poll},
    time::Duration,
};

use async_trait::async_trait;
use common::*;
use starport_core::{
    Capabilities, Connector, Entry, EntryKind, Error, ErrorKind, Existing, Ledger, Metadata,
    Problem, Purpose, Remote, RemotePath, RemoteReader, RemoteWriter, Result, Session, Tally,
    download_file, download_tree, is_temporary_name, remove_tree, upload_tree,
};
use tokio::{
    io::{AsyncRead, ReadBuf},
    sync::Semaphore,
    time::Instant,
};

async fn connected(options: &str) -> (Sshd, Session) {
    let server = Sshd::start(options).await;
    server.introduce(server.port);
    let session = server.session(server.port, "", &Script::silent());
    (server, session)
}

/// A folder called `site` with a bit of everything in it.
fn make_site(parent: &Path) -> PathBuf {
    let site = parent.join("site");
    fs::create_dir_all(site.join("css/deep/er")).unwrap();
    fs::create_dir(site.join("empty")).unwrap();
    fs::write(site.join("index.html"), "<html>").unwrap();
    fs::write(site.join("css/main.css"), noise(700_000)).unwrap();
    for n in 0..20 {
        fs::write(site.join(format!("css/deep/er/{n}")), n.to_string()).unwrap();
    }
    site
}

#[tokio::test]
async fn folders_make_the_round_trip() {
    let (server, session) = connected("").await;
    let site = make_site(&server.root());
    let original = contents(&site);
    let size: usize = original.iter().filter_map(|(_, data)| Some(data.as_ref()?.len())).sum();

    let up = Ledger::default();
    let (uploaded, problems) =
        upload_tree(&session, &site, &remote(&server.files()), Existing::Fail, &up).await.unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(uploaded, remote(&server.files().join("site")));
    assert_eq!(contents(&server.files().join("site")), original);

    let down = Ledger::default();
    let copy = server.root().join("copy");
    let (saved, problems) =
        download_tree(&session, &uploaded, &copy, Existing::Fail, &down).await.unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(saved, copy);
    assert_eq!(contents(&copy), original);

    for totals in [up.tally.totals(), down.tally.totals()] {
        assert_eq!((totals.files, totals.files_done), (22, 22));
        assert_eq!((totals.bytes, totals.bytes_done), (size as u64, size as u64));
        assert!(totals.counted);
    }

    let tally = Tally::default();
    assert!(remove_tree(&session, &uploaded, &tally).await.unwrap().is_empty());
    assert!(names(&server.files()).is_empty());
    assert_eq!(tally.totals().files_done, 22);
}

#[tokio::test]
async fn special_files_and_links_are_neither_followed_blindly_nor_ignored_silently() {
    let (server, session) = connected("").await;
    let outside = server.root().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("precious"), "keep").unwrap();
    for (parent, folder) in [(server.root(), "up"), (server.files(), "down")] {
        let folder = parent.join(folder);
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("real"), "data").unwrap();
        fs::write(folder.join(".DS_Store"), "junk").unwrap();
        symlink("real", folder.join("to-file")).unwrap();
        symlink(".", folder.join("to-itself")).unwrap();
        symlink(&outside, folder.join("to-outside")).unwrap();
        // Opening one of these to read it would wait forever.
        run(Command::new("mkfifo").arg(folder.join("pipe")));
    }

    let (up, problems) = upload_tree(
        &session,
        &server.root().join("up"),
        &remote(&server.files()),
        Existing::Fail,
        &Ledger::default(),
    )
    .await
    .unwrap();
    let skipped = |problems: Vec<starport_core::Problem>| {
        let mut names: Vec<_> =
            problems.iter().map(|p| p.path.rsplit('/').next().unwrap().to_owned()).collect();
        names.sort();
        names
    };
    assert_eq!(skipped(problems), ["pipe", "to-itself", "to-outside"]);
    assert_eq!(names(&server.files().join("up")), ["real", "to-file"]);

    let saved = server.root().join("saved");
    let down = remote(&server.files().join("down"));
    let (_, problems) =
        download_tree(&session, &down, &saved, Existing::Fail, &Ledger::default()).await.unwrap();
    assert_eq!(skipped(problems), ["pipe", "to-itself", "to-outside"]);
    assert_eq!(names(&saved), [".DS_Store", "real", "to-file"]);

    assert!(remove_tree(&session, &down, &Tally::default()).await.unwrap().is_empty());
    assert!(remove_tree(&session, &up, &Tally::default()).await.unwrap().is_empty());
    assert_eq!(names(&outside), ["precious"]);
}

#[tokio::test]
async fn a_link_that_was_asked_for_is_followed() {
    let (server, session) = connected("").await;
    let site = make_site(&server.files());
    symlink("site", server.files().join("current")).unwrap();
    let link = remote(&server.files().join("current"));
    let saved = server.root().join("current");
    download_tree(&session, &link, &saved, Existing::Fail, &Ledger::default()).await.unwrap();
    assert_eq!(contents(&saved), contents(&site));

    // A folder replaced by a link after selection must never be traversed.
    let error =
        starport_core::remove_entry(&session, &link, EntryKind::Directory, &Tally::default())
            .await
            .unwrap_err();
    assert_eq!(error.kind, ErrorKind::RemoteChanged);

    // But deleting it leaves alone what it leads to.
    remove_tree(&session, &link, &Tally::default()).await.unwrap();
    assert_eq!(names(&server.files()), ["site"]);
    assert_eq!(names(&site), ["css", "empty", "index.html"]);
}

#[tokio::test]
async fn one_bad_file_does_not_stop_the_rest_and_a_second_run_sends_only_that() {
    let (server, session) = connected("").await;
    let site = make_site(&server.root());
    let locked = site.join("css/deep/er/7");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let ledger = Ledger::default();
    let folder = remote(&server.files());
    let run = || upload_tree(&session, &site, &folder, Existing::Fail, &ledger);
    let (uploaded, problems) = run().await.unwrap();
    assert_eq!(problems.len(), 1);
    assert_eq!(problems[0].path, locked.display().to_string());
    assert_eq!(problems[0].error.kind, ErrorKind::LocalIo);
    let totals = ledger.tally.totals();
    assert_eq!((totals.files, totals.files_done), (22, 21));

    fs::set_permissions(&locked, fs::Permissions::from_mode(0o600)).unwrap();
    // Would be replaced if it were sent again.
    let index = server.files().join("site/index.html");
    fs::write(&index, "edited on the server").unwrap();
    let (again, problems) = run().await.unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(again, uploaded);
    assert_eq!(fs::read_to_string(index).unwrap(), "edited on the server");
    assert_eq!(fs::read_to_string(server.files().join("site/css/deep/er/7")).unwrap(), "7");
    assert_eq!(ledger.tally.totals().files_done, 22);
}

/// Two files that cannot be read yet. One is small enough to be sent in one go.
fn make_locked(parent: &Path) -> PathBuf {
    let site = parent.join("site");
    fs::create_dir(&site).unwrap();
    fs::write(site.join("fine"), "fine").unwrap();
    for (name, size) in [("small.txt", 1000), ("large.txt", 700_000)] {
        fs::write(site.join(name), noise(size)).unwrap();
    }
    lock(&site, true);
    site
}

fn lock(site: &Path, is_locked: bool) {
    let mode = if is_locked { 0o000 } else { 0o600 };
    for name in ["small.txt", "large.txt"] {
        fs::set_permissions(site.join(name), fs::Permissions::from_mode(mode)).unwrap();
    }
}

/// Runs a transfer of what [`make_locked`] made to `there`, where files of the same names appear before
/// it is tried again.
async fn try_again_with_new_files_in_the_way<F: Future<Output = Vec<Problem>>>(
    site: &Path,
    there: &Path,
    existing: Existing,
    run: impl Fn() -> F,
) {
    assert_eq!(run().await.len(), 2);
    assert_eq!(names(there), ["fine"]);
    lock(site, false);
    // One is even the beginning of what will be sent, and still not ours.
    fs::write(there.join("small.txt"), "").unwrap();
    fs::write(there.join("large.txt"), "theirs").unwrap();

    let problems = run().await;
    let is_untouched = || {
        fs::read(there.join("small.txt")).unwrap().is_empty()
            && fs::read(there.join("large.txt")).unwrap() == b"theirs"
    };
    assert!(is_untouched(), "{existing:?} replaced a file");
    if existing == Existing::Fail {
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(problems.iter().all(|problem| problem.error.kind == ErrorKind::AlreadyExists));
        assert_eq!(names(there), ["fine", "large.txt", "small.txt"]);
        for name in ["small.txt", "large.txt"] {
            fs::remove_file(there.join(name)).unwrap();
        }
        assert!(run().await.is_empty());
        assert_eq!(contents(there), contents(site));
        return;
    }
    assert!(problems.is_empty(), "{problems:?}");
    let all = ["fine", "large 2.txt", "large.txt", "small 2.txt", "small.txt"];
    // There is nothing left to do, unless a copy is gone. The file that has its name is another one.
    for deleted in [None, Some("small 2.txt"), Some("large 2.txt")] {
        if let Some(name) = deleted {
            fs::remove_file(there.join(name)).unwrap();
        }
        assert!(run().await.is_empty());
        assert!(is_untouched());
        assert_eq!(names(there), all);
    }
    for (name, copy) in [("small.txt", "small 2.txt"), ("large.txt", "large 2.txt")] {
        assert!(fs::read(there.join(copy)).unwrap() == fs::read(site.join(name)).unwrap());
    }
}

#[tokio::test]
async fn trying_a_download_again_replaces_nothing_that_appeared() {
    for existing in [Existing::KeepBoth, Existing::Fail] {
        let (server, session) = connected("").await;
        let site = make_locked(&server.files());
        let (path, saved) = (remote(&site), server.root().join("saved"));
        let ledger = Ledger::default();
        try_again_with_new_files_in_the_way(&site, &saved, existing, async || {
            download_tree(&session, &path, &saved, existing, &ledger).await.unwrap().1
        })
        .await;
    }
}

#[tokio::test]
async fn trying_an_upload_again_replaces_nothing_that_appeared() {
    for existing in [Existing::KeepBoth, Existing::Fail] {
        let (server, session) = connected("").await;
        let site = make_locked(&server.root());
        let (folder, there) = (remote(&server.files()), server.files().join("site"));
        let ledger = Ledger::default();
        try_again_with_new_files_in_the_way(&site, &there, existing, async || {
            upload_tree(&session, &site, &folder, existing, &ledger).await.unwrap().1
        })
        .await;
    }
}

/// Runs a transfer of what [`make_locked`] made to `there`, and again after what did arrive was deleted.
async fn try_again_after_deleting<F: Future<Output = Vec<Problem>>>(
    site: &Path,
    there: &Path,
    ledger: &Tally,
    run: impl Fn() -> F,
) {
    let check = || {
        let missing: Vec<_> =
            names(site).into_iter().filter(|name| !there.join(name).exists()).collect();
        assert!(contents(there) == contents(site), "{missing:?} of {:?}", ledger.totals());
        let (totals, size) = (ledger.totals(), 4 + 1000 + 700_000);
        assert_eq!((totals.files, totals.files_done), (3, 3));
        assert_eq!((totals.bytes, totals.bytes_done), (size, size));
    };
    assert_eq!(run().await.len(), 2);
    assert_eq!(names(there), ["fine"]);
    lock(site, false);
    fs::remove_dir_all(there).unwrap();
    let problems = run().await;
    assert!(problems.is_empty(), "{problems:?}");
    check();

    // Now only some of it, both what is sent in one go and what is not.
    for name in ["small.txt", "large.txt"] {
        fs::remove_file(there.join(name)).unwrap();
        let problems = run().await;
        assert!(problems.is_empty(), "{problems:?}");
        check();
    }

    // Something else that has the name does not count.
    fs::remove_file(there.join("fine")).unwrap();
    fs::create_dir(there.join("fine")).unwrap();
    assert_eq!(run().await.len(), 1);
    assert_eq!(ledger.totals().files_done, 2);
}

#[tokio::test]
async fn trying_a_download_again_brings_back_what_was_deleted() {
    for existing in [Existing::Fail, Existing::Replace] {
        let (server, session) = connected("").await;
        let site = make_locked(&server.files());
        let (path, saved) = (remote(&site), server.root().join("saved"));
        let ledger = Ledger::default();
        try_again_after_deleting(&site, &saved, &ledger.tally, async || {
            download_tree(&session, &path, &saved, existing, &ledger).await.unwrap().1
        })
        .await;
    }
}

#[tokio::test]
async fn trying_an_upload_again_brings_back_what_was_deleted() {
    for existing in [Existing::Fail, Existing::Replace] {
        let (server, session) = connected("").await;
        let site = make_locked(&server.root());
        let (folder, there) = (remote(&server.files()), server.files().join("site"));
        let ledger = Ledger::default();
        try_again_after_deleting(&site, &there, &ledger.tally, async || {
            upload_tree(&session, &site, &folder, existing, &ledger).await.unwrap().1
        })
        .await;
    }
}

/// Without the temporary files that are being cleaned up in the background. Only the names if the
/// contents are as they should be.
fn finished(root: &Path) -> Vec<(String, bool)> {
    let found = contents(root)
        .into_iter()
        .filter(|(path, _)| !is_temporary_name(path.rsplit('/').next().unwrap().as_bytes()));
    found
        .map(|(path, data)| {
            let size =
                path.rsplit('/').next().unwrap().parse().map_or(500_000, |n: usize| 20_000 + n);
            (path, data.is_none_or(|data| data == noise(size)))
        })
        .collect()
}

/// What was cut off may be there in part, or without us having heard of it. That is nobody else's.
#[tokio::test]
async fn an_interrupted_transfer_does_not_get_in_its_own_way() {
    let server = Sshd::start("").await;
    let link = Link { bytes_per_second: Some(1_000_000), ..Link::default() };
    let proxy = Proxy::start(server.port, link).await;
    server.introduce(proxy.port);
    let session = server.session(proxy.port, "", &Script::silent());
    let site = server.root().join("site");
    fs::create_dir_all(site.join("deep")).unwrap();
    for n in 0..60 {
        fs::write(site.join(format!("deep/{n}")), noise(20_000 + n)).unwrap();
    }
    fs::write(site.join("large"), noise(500_000)).unwrap();

    let (up, down) = (Ledger::default(), Ledger::default());
    let (folder, saved) = (remote(&server.files()), server.root().join("saved"));
    let there = server.files().join("site");
    let wait = Duration::from_millis(400);
    let mut interruptions = 0;
    let problems = loop {
        let upload = upload_tree(&session, &site, &folder, Existing::Fail, &up);
        match tokio::time::timeout(wait * (1 + interruptions), upload).await {
            Ok(result) => break result.unwrap().1,
            Err(_) => interruptions += 1,
        }
    };
    assert!(problems.is_empty() && interruptions > 0, "{interruptions}, {problems:?}");
    assert_eq!(finished(&there), finished(&site));

    let mut interruptions = 0;
    let path = remote(&there);
    let problems = loop {
        let download = download_tree(&session, &path, &saved, Existing::Fail, &down);
        match tokio::time::timeout(wait * (1 + interruptions), download).await {
            Ok(result) => break result.unwrap().1,
            Err(_) => interruptions += 1,
        }
    };
    assert!(problems.is_empty() && interruptions > 0, "{interruptions}, {problems:?}");
    assert_eq!(finished(&saved), finished(&site));
}

#[tokio::test]
async fn names_already_in_use() {
    let (server, session) = connected("").await;
    let folder = remote(&server.files());
    let site = make_site(&server.root());
    let file = server.root().join("a.txt");
    fs::write(&file, "new").unwrap();
    fs::write(server.files().join("a.txt"), "old").unwrap();
    fs::create_dir(server.files().join("site")).unwrap();
    fs::write(server.files().join("site/index.html"), "old").unwrap();
    fs::write(server.files().join("site/theirs"), "untouched").unwrap();

    let upload = async |local: &Path, existing| {
        let result = upload_tree(&session, local, &folder, existing, &Ledger::default()).await;
        result.map(|(path, problems)| {
            assert!(problems.is_empty(), "{problems:?}");
            String::from_utf8(path.file_name().unwrap().to_vec()).unwrap()
        })
    };
    for local in [&file, &site] {
        let error = upload(local, Existing::Fail).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::AlreadyExists);
    }
    assert_eq!(upload(&file, Existing::KeepBoth).await.unwrap(), "a 2.txt");
    assert_eq!(upload(&file, Existing::KeepBoth).await.unwrap(), "a 3.txt");
    assert_eq!(upload(&site, Existing::KeepBoth).await.unwrap(), "site 2");
    assert_eq!(fs::read_to_string(server.files().join("a.txt")).unwrap(), "old");
    assert_eq!(names(&server.files().join("site")), ["index.html", "theirs"]);

    assert_eq!(upload(&file, Existing::Replace).await.unwrap(), "a.txt");
    assert_eq!(upload(&site, Existing::Replace).await.unwrap(), "site");
    assert_eq!(fs::read_to_string(server.files().join("a.txt")).unwrap(), "new");
    let merged = server.files().join("site");
    assert_eq!(names(&merged), ["css", "empty", "index.html", "theirs"]);
    assert_eq!(fs::read_to_string(merged.join("index.html")).unwrap(), "<html>");

    // The other way round.
    let path = folder.join("a.txt");
    let saved = server.root().join("b.txt");
    for expected in ["b.txt", "b 2.txt", "b 3.txt"] {
        let (at, _) =
            download_tree(&session, &path, &saved, Existing::KeepBoth, &Ledger::default())
                .await
                .unwrap();
        assert_eq!(at, server.root().join(expected));
    }
    let error = download_tree(&session, &path, &saved, Existing::Fail, &Ledger::default())
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::AlreadyExists);
}

/// Some file systems, such as most on Linux, tell `é` from an `e` with an accent after it.
#[tokio::test]
async fn names_that_differ_only_in_how_accents_are_written_stay_apart() {
    let (server, session) = connected("").await;
    let site = server.root().join("site");
    let (combined, separate) = ("caf\u{e9}", "cafe\u{301}");
    let large = |name: &str| [name.as_bytes(), &noise(700_000)].concat();
    for name in [combined, separate] {
        fs::create_dir_all(site.join(name)).unwrap();
        fs::write(site.join(name).join("inside"), name).unwrap();
        fs::write(site.join(format!("{name}.txt")), name).unwrap();
        fs::write(site.join(format!("{name}.bin")), large(name)).unwrap();
    }
    // Is not to be replaced by the one that needs another name.
    fs::write(site.join(format!("{combined} 2.txt")), "second").unwrap();
    let tells_apart = names(&site).len() == 7;

    let folder = remote(&server.files());
    let there = server.files().join("site");
    let ledger = Ledger::default();
    // Trying again finds everything where it was, and so does another transfer.
    for ledger in [&ledger, &ledger, &Ledger::default()] {
        let (_, problems) =
            upload_tree(&session, &site, &folder, Existing::Replace, ledger).await.unwrap();
        assert!(problems.is_empty(), "{problems:?}");
        let (count, mut expected) = if tells_apart {
            let all = vec![
                (combined.to_owned(), None),
                (format!("{combined}/inside"), Some(combined.into())),
                (format!("{combined}.txt"), Some(combined.into())),
                (format!("{combined}.bin"), Some(large(combined))),
                (format!("{combined} 2.txt"), Some("second".into())),
                (format!("{combined} 2"), None),
                (format!("{combined} 2/inside"), Some(separate.into())),
                (format!("{combined} 3.txt"), Some(separate.into())),
                (format!("{combined} 2.bin"), Some(large(separate))),
            ];
            (7, all)
        } else {
            // There is only one of each, which was written twice.
            let all = vec![
                (combined.to_owned(), None),
                (format!("{combined}/inside"), Some(separate.into())),
                (format!("{combined}.txt"), Some(separate.into())),
                (format!("{combined}.bin"), Some(large(separate))),
                (format!("{combined} 2.txt"), Some("second".into())),
            ];
            (4, all)
        };
        let totals = ledger.tally.totals();
        assert_eq!((totals.files, totals.files_done), (count, count));
        expected.sort();
        let (found, wanted) = (contents(&there), expected);
        let names = |all: &[(String, _)]| all.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>();
        assert_eq!(names(&found), names(&wanted));
        assert!(found == wanted, "something has the contents of another file");
    }
}

#[tokio::test]
async fn survives_a_bad_network() {
    let server = Sshd::start("").await;
    // More than what an upload sends ahead of the server's replies. Otherwise a slow server may not have
    // confirmed anything by then, which looks as if there was no progress.
    let link = Link { cut_after: Some(8_000_000), ..Default::default() };
    let proxy = Proxy::start(server.port, link).await;
    server.introduce(proxy.port);
    let session = server.session(proxy.port, "", &Script::silent());
    let site = make_site(&server.root());
    fs::write(site.join("css/main.css"), noise(18_000_000)).unwrap();
    let (uploaded, problems) =
        upload_tree(&session, &site, &remote(&server.files()), Existing::Fail, &Ledger::default())
            .await
            .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    let copy = server.root().join("copy");
    download_tree(&session, &uploaded, &copy, Existing::Fail, &Ledger::default()).await.unwrap();
    assert!(contents(&copy) == contents(&site));
    // Each way takes three connections, of which one can be the same.
    assert!(proxy.connections() >= 5, "{}", proxy.connections());
}

/// Shared hosts commonly allow only a few connections per user.
#[tokio::test]
async fn makes_do_with_fewer_connections_than_it_would_like() {
    let (server, session) = connected("MaxSessions 1").await;
    let site = make_site(&server.root());
    let (_, problems) =
        upload_tree(&session, &site, &remote(&server.files()), Existing::Fail, &Ledger::default())
            .await
            .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(contents(&server.files().join("site")), contents(&site));

    let dir = remote(&server.files());
    let (a, b, c) = tokio::join!(session.list(&dir), session.list(&dir), session.list(&dir));
    for listing in [a, b, c] {
        assert_eq!(listing.unwrap().len(), 1);
    }
}

#[tokio::test]
async fn cancelling_stops_the_transfer_and_later_work_is_unaffected() {
    let server = Sshd::start("").await;
    let link = Link { bytes_per_second: Some(1_000_000), ..Default::default() };
    let proxy = Proxy::start(server.port, link).await;
    server.introduce(proxy.port);
    let session = server.session(proxy.port, "", &Script::silent());
    let big = server.root().join("big");
    fs::write(&big, noise(20_000_000)).unwrap();
    let folder = remote(&server.files());
    let task = {
        let (session, folder) = (session.clone(), folder.clone());
        // Also shows that these futures can move between threads, which the app relies on.
        tokio::spawn(async move {
            upload_tree(&session, &big, &folder, Existing::Fail, &Ledger::default()).await
        })
    };
    tokio::time::sleep(Duration::from_secs(1)).await;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let started = std::time::Instant::now();
    session.list(&folder).await.unwrap();
    session.make_dir(&folder.join("after")).await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
}

/// Claims to contain files outside of the folder being listed, and takes only so many connections.
#[derive(Clone)]
struct Awkward {
    limit: usize,
    /// What it takes to notice that somebody has left.
    slowness: Duration,
    /// Files are sent only while this has permits.
    gate: Arc<Semaphore>,
    /// Everyone connected holds a copy.
    guests: Arc<()>,
    /// Connections since the beginning.
    opened: Arc<AtomicUsize>,
}

impl Awkward {
    fn new(limit: usize) -> Self {
        let gate = Arc::new(Semaphore::new(1));
        Self { limit, slowness: Duration::ZERO, gate, guests: Arc::new(()), opened: Arc::default() }
    }
}

impl Drop for Awkward {
    fn drop(&mut self) {
        let (guest, slowness) = (self.guests.clone(), self.slowness);
        if !slowness.is_zero() {
            tokio::spawn(async move {
                tokio::time::sleep(slowness).await;
                drop(guest);
            });
        }
    }
}

#[async_trait]
impl Connector for Awkward {
    async fn open(&self, _: Purpose) -> Result<Box<dyn Remote>> {
        if Arc::strong_count(&self.guests) > self.limit {
            return Err(Error::new(ErrorKind::Server, "421 Too many connections"));
        }
        self.opened.fetch_add(1, SeqCst);
        Ok(Box::new(self.clone()))
    }
}

stub_remote!(Awkward {
    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }
    async fn list(&mut self, _: &RemotePath) -> Result<Vec<Entry>> {
        let names: [&[u8]; 5] = [b"../evil", b"..", b".", b"", b"/tmp/evil"];
        let metadata = self.stat(&"/folder".into()).await?;
        Ok(names.map(|name| Entry { name: name.into(), metadata: metadata.clone() }).into())
    }
    async fn stat(&mut self, path: &RemotePath) -> Result<Metadata> {
        let (kind, size) = match path.file_name() {
            Some(b"file") => (EntryKind::File, Some(5)),
            Some(b"unknown") => (EntryKind::File, None),
            // As for links on FTP servers, which do not say where they lead.
            Some(b"link") => (EntryKind::Symlink, Some(1)),
            _ => (EntryKind::Directory, None),
        };
        Ok(Metadata { size, ..Metadata::new(kind) })
    }
    async fn home(&mut self) -> Result<RemotePath> {
        unreachable!()
    }
    async fn remove_file(&mut self, _: &RemotePath) -> Result<()> {
        unreachable!()
    }
    async fn remove_dir(&mut self, _: &RemotePath) -> Result<()> {
        unreachable!()
    }
    async fn read(&mut self, _: &RemotePath, _: u64) -> Result<Box<dyn RemoteReader>> {
        let _ = self.gate.acquire().await;
        Ok(Box::new(Hello(&b"hello"[..])))
    }
});

struct Hello(&'static [u8]);

impl AsyncRead for Hello {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_read(context, buffer)
    }
}

#[async_trait]
impl RemoteReader for Hello {
    async fn finish(self: Box<Self>) -> Result<()> {
        Ok(())
    }
    fn explain(&self, _: std::io::Error) -> Error {
        unreachable!()
    }
}

struct OfflineUntil(Instant);

#[async_trait]
impl Connector for OfflineUntil {
    async fn open(&self, _: Purpose) -> Result<Box<dyn Remote>> {
        if Instant::now() < self.0 {
            return Err(Error::new(ErrorKind::Unreachable, "no route to host"));
        }
        Ok(Box::new(Awkward::new(2)))
    }
}

#[tokio::test(start_paused = true)]
async fn a_transfer_waits_for_the_new_route_and_wakes_as_soon_as_it_returns() {
    let online = Instant::now() + Duration::from_secs(10);
    let session = Session::new(OfflineUntil(online), 1);
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("copy");
    session.network_changed();
    let route = async {
        tokio::time::sleep_until(online).await;
        session.network_changed();
    };
    let path = "/file".into();
    let ledger = Ledger::default();
    let transfer = download_tree(&session, &path, &copy, Existing::Fail, &ledger);
    let (result, ()) = tokio::join!(transfer, route);
    result.unwrap();
    assert!(online.elapsed() < Duration::from_secs(1), "slept through the change");
    assert_eq!(fs::read(&copy).unwrap(), b"hello");
}

#[tokio::test(start_paused = true)]
async fn a_network_change_does_not_make_a_transfer_wait_forever() {
    let start = Instant::now();
    let session = Session::new(OfflineUntil(start + Duration::from_secs(600)), 1);
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("copy");
    session.network_changed();
    let error =
        download_file(&session, &"/file".into(), &copy, None, &Tally::default()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unreachable);
    assert!((60..70).contains(&start.elapsed().as_secs()));
    assert!(names(dir.path()).is_empty());
}

#[tokio::test]
async fn files_above_the_limit_are_left_alone() {
    let server = Awkward::new(1);
    let opened = server.opened.clone();
    let session = Session::new(server, 1);
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("copy");
    let fetch = async |name: &str, limit| {
        download_file(&session, &name.into(), &local, limit, &Tally::default()).await
    };
    // Nothing was sent yet, so the connection is as good as before.
    assert_eq!(fetch("/file", Some(4)).await.unwrap_err().kind, ErrorKind::TooLarge);
    assert_eq!(opened.load(SeqCst), 1);
    // Here it only turns out along the way.
    for name in ["/unknown", "/link"] {
        let before = opened.load(SeqCst);
        assert_eq!(fetch(name, Some(4)).await.unwrap_err().kind, ErrorKind::TooLarge, "{name}");
        assert!(names(dir.path()).is_empty());
        fetch(name, Some(5)).await.unwrap();
        assert_eq!(opened.load(SeqCst), before + 1, "{name}: used a connection in mid-sentence");
        assert_eq!(fs::read(&local).unwrap(), b"hello");
        fs::remove_file(&local).unwrap();
    }
}

/// Some servers allow a single connection, and one for browsing is usually lying around.
#[tokio::test]
async fn an_idle_connection_makes_room_for_another() {
    let mut server = Awkward::new(1);
    server.slowness = Duration::from_millis(500);
    let session = Session::new(server, 2);
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("file");
    for session in [session.clone(), session.for_edits()] {
        session.list(&"/folder".into()).await.unwrap();
        download_file(&session, &"/file".into(), &local, None, &Tally::default()).await.unwrap();
        assert_eq!(fs::read_to_string(&local).unwrap(), "hello");
    }
}

#[tokio::test]
async fn disconnecting_and_connecting_again_works_on_crowded_servers() {
    // Each session counts as well.
    let mut server = Awkward::new(2);
    server.slowness = Duration::from_millis(500);
    let sessions = [Session::new(server.clone(), 1), Session::new(server, 1)];
    for session in sessions {
        session.list(&"/folder".into()).await.unwrap();
    }
}

#[tokio::test]
async fn transfers_and_edits_leave_a_connection_for_browsing() {
    let server = Awkward::new(3);
    let gate = server.gate.clone();
    let closed = gate.acquire().await.unwrap();
    let session = Session::new(server, 2);
    let folder = "/folder".into();
    session.list(&folder).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let files = ["a", "b", "c"].map(|name| dir.path().join(name));
    let downloads: Vec<_> = [session.clone(), session.clone(), session.for_edits()]
        .into_iter()
        .zip(files.clone())
        .map(|(session, local)| {
            tokio::spawn(async move {
                download_file(&session, &"/file".into(), &local, None, &Tally::default()).await
            })
        })
        .collect();
    // Until they have what they can get.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let listing = session.list(&folder);
    tokio::time::timeout(Duration::from_secs(5), listing).await.unwrap().unwrap();
    drop(closed);
    for download in downloads {
        download.await.unwrap().unwrap();
    }
    assert!(files.iter().all(|file| fs::read_to_string(file).unwrap() == "hello"));
}

#[tokio::test]
async fn a_hostile_server_cannot_write_outside_of_the_download() {
    let session = Session::new(Awkward::new(9), 1);
    let dir = tempfile::tempdir().unwrap();
    let saved = dir.path().join("inner");
    download_tree(&session, &"/x".into(), &saved, Existing::Fail, &Ledger::default())
        .await
        .unwrap();
    assert_eq!(names(dir.path()), ["inner"]);
    assert!(names(&saved).is_empty());
}

/// Proves that downloading begins immediately as listing batches arrive, rather than waiting for
/// directory listing to finish first.
#[tokio::test]
async fn downloads_start_while_listing_is_still_running() {
    #[derive(Clone)]
    struct StreamingRemote {
        downloaded: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl Connector for StreamingRemote {
        async fn open(&self, _: Purpose) -> Result<Box<dyn Remote>> {
            Ok(Box::new(self.clone()))
        }
    }

    stub_remote!(StreamingRemote {
        fn capabilities(&self) -> Capabilities {
            Capabilities::default()
        }
        async fn home(&mut self) -> Result<RemotePath> {
            unreachable!()
        }
        async fn list(&mut self, _: &RemotePath) -> Result<Vec<Entry>> {
            unreachable!("download_tree should use list_stream")
        }
        async fn list_stream(
            &mut self,
            _: &RemotePath,
            on_batch: &mut (dyn FnMut(Vec<Entry>) + Send),
        ) -> Result<()> {
            let make = |name: &str| Entry {
                name: name.as_bytes().to_vec(),
                metadata: Metadata { size: Some(5), ..Metadata::new(EntryKind::File) },
            };
            // Emit batch 1, then block until at least one file from batch 1 has actually been read.
            let waiting = self.downloaded.notified();
            on_batch(vec![make("first_a.txt"), make("first_b.txt")]);
            tokio::time::timeout(Duration::from_secs(5), waiting)
                .await
                .expect("download did not start while listing was still in progress");
            on_batch(vec![make("second_a.txt"), make("second_b.txt")]);
            Ok(())
        }
        async fn stat(&mut self, path: &RemotePath) -> Result<Metadata> {
            if path.as_bytes() == b"/dir" {
                Ok(Metadata::new(EntryKind::Directory))
            } else {
                Ok(Metadata { size: Some(5), ..Metadata::new(EntryKind::File) })
            }
        }
        async fn remove_file(&mut self, _: &RemotePath) -> Result<()> {
            unreachable!()
        }
        async fn remove_dir(&mut self, _: &RemotePath) -> Result<()> {
            unreachable!()
        }
        async fn read(&mut self, _: &RemotePath, _: u64) -> Result<Box<dyn RemoteReader>> {
            self.downloaded.notify_waiters();
            Ok(Box::new(Hello(&b"hello"[..])))
        }
    });

    let remote = StreamingRemote { downloaded: Arc::new(tokio::sync::Notify::new()) };
    let session = Session::new(remote, 2);
    let dir = tempfile::tempdir().unwrap();
    let saved = dir.path().join("out");
    let ledger = Ledger::default();
    let (_, problems) = tokio::time::timeout(
        Duration::from_secs(5),
        download_tree(&session, &"/dir".into(), &saved, Existing::Fail, &ledger),
    )
    .await
    .expect("timed out waiting for streaming download")
    .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(names(&saved), ["first_a.txt", "first_b.txt", "second_a.txt", "second_b.txt"]);
    for name in names(&saved) {
        assert_eq!(fs::read(saved.join(name)).unwrap(), b"hello");
    }
    let totals = ledger.tally.totals();
    assert!(totals.counted);
    assert_eq!((totals.files, totals.files_done), (4, 4));
}

#[tokio::test]
async fn nested_folders_and_merging_small_files_round_trip() {
    let (server, session) = connected("").await;
    let src = server.root().join("tree");
    for d in 0..15 {
        let dir = src.join(format!("d{d:02}/nested/leaf"));
        fs::create_dir_all(&dir).unwrap();
        for f in 0..8 {
            let body = if f == 0 { String::new() } else { format!("d{d}-f{f}-payload") };
            fs::write(dir.join(format!("f{f}.txt")), body).unwrap();
        }
    }
    let original = contents(&src);

    let (uploaded, problems) =
        upload_tree(&session, &src, &remote(&server.files()), Existing::Fail, &Ledger::default())
            .await
            .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(contents(&server.files().join("tree")), original);

    // Download into a fresh folder.
    let copy = server.root().join("copy");
    let (_, problems) =
        download_tree(&session, &uploaded, &copy, Existing::Fail, &Ledger::default())
            .await
            .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(contents(&copy), original);

    // Merge over the existing remote folder: preserve permissions on replaced files, preserve
    // symlinks, keep untouched remote files, and add brand-new files.
    let target_file = server.files().join("tree/d00/nested/leaf/f1.txt");
    fs::set_permissions(&target_file, fs::Permissions::from_mode(0o750)).unwrap();
    fs::write(server.files().join("tree/real.txt"), "old-target").unwrap();
    symlink("real.txt", server.files().join("tree/link.txt")).unwrap();
    fs::write(src.join("d00/nested/leaf/f1.txt"), "updated-f1").unwrap();
    fs::write(src.join("d00/nested/leaf/brand_new.txt"), "new-file").unwrap();
    fs::write(src.join("link.txt"), "through-link").unwrap();

    let (_, problems) = upload_tree(
        &session,
        &src,
        &remote(&server.files()),
        Existing::Replace,
        &Ledger::default(),
    )
    .await
    .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(fs::read_to_string(&target_file).unwrap(), "updated-f1");
    assert_eq!(target_file.metadata().unwrap().permissions().mode() & 0o7777, 0o750);
    assert_eq!(
        fs::read_to_string(server.files().join("tree/d00/nested/leaf/brand_new.txt")).unwrap(),
        "new-file"
    );
    assert!(server.files().join("tree/link.txt").symlink_metadata().unwrap().is_symlink());
    assert_eq!(fs::read_to_string(server.files().join("tree/real.txt")).unwrap(), "through-link");

    // Delete the entire nested tree via bulk remove.
    let tally = Tally::default();
    let problems = remove_tree(&session, &uploaded, &tally).await.unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert!(names(&server.files()).is_empty());
}

#[tokio::test]
async fn bulk_sftp_small_files_survive_dropped_connections() {
    let server = Sshd::start("").await;
    // Cut connections after 60 KB so multiple cuts occur across 120 x 2 KB files (and helpers).
    let link = Link { cut_after: Some(60_000), ..Default::default() };
    let proxy = Proxy::start(server.port, link).await;
    server.introduce(proxy.port);
    let session = server.session(proxy.port, "", &Script::silent());

    let src = server.root().join("many");
    fs::create_dir(&src).unwrap();
    let payload = noise(2048);
    for i in 0..120 {
        fs::write(src.join(format!("item_{i:03}.bin")), &payload).unwrap();
    }
    let expected = contents(&src);

    let (uploaded, problems) =
        upload_tree(&session, &src, &remote(&server.files()), Existing::Fail, &Ledger::default())
            .await
            .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(contents(&server.files().join("many")), expected);

    let copy = server.root().join("copy");
    let (_, problems) =
        download_tree(&session, &uploaded, &copy, Existing::Fail, &Ledger::default())
            .await
            .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(contents(&copy), expected);
}

/// Others can be quick, and some servers say that they have made a folder that was there before.
#[tokio::test]
async fn files_that_appear_in_a_new_folder_are_not_replaced() {
    for existing in [Existing::KeepBoth, Existing::Fail] {
        let server = Sshd::start("").await;
        let link = Link { delay: Duration::from_millis(100), ..Link::default() };
        let proxy = Proxy::start(server.port, link).await;
        server.introduce(proxy.port);
        let session = server.session(proxy.port, "", &Script::silent());
        let site = server.root().join("site");
        fs::create_dir(&site).unwrap();
        for (name, size) in [("small.txt", 1000), ("large.txt", 700_000)] {
            fs::write(site.join(name), noise(size)).unwrap();
        }
        let (folder, there) = (remote(&server.files()), server.files().join("site"));
        let ledger = Ledger::default();
        let meddle = async {
            while !there.exists() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            for name in ["small.txt", "large.txt"] {
                fs::write(there.join(name), "theirs").unwrap();
            }
        };
        let sent = upload_tree(&session, &site, &folder, existing, &ledger);
        let (_, problems) = tokio::join!(sent, meddle).0.unwrap();
        for name in ["small.txt", "large.txt"] {
            assert_eq!(fs::read(there.join(name)).unwrap(), b"theirs", "{existing:?} {name}");
        }
        if existing == Existing::Fail {
            assert_eq!(problems.len(), 2, "{problems:?}");
            continue;
        }
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(names(&there), ["large 2.txt", "large.txt", "small 2.txt", "small.txt"]);
        assert!(fs::read(there.join("small 2.txt")).unwrap() == noise(1000));
        assert!(fs::read(there.join("large 2.txt")).unwrap() == noise(700_000));
    }
}

#[tokio::test]
async fn names_that_differ_only_in_case_do_not_replace_each_other() {
    let (server, session) = connected("").await;
    let local = tempfile::tempdir().unwrap();
    // Also if nothing in the path has a case.
    for folder in ["site", "123"] {
        let site = local.path().join(folder);
        for name in ["README", "readme", "Docs/a", "docs/a", "other"] {
            fs::create_dir_all(site.join(name).parent().unwrap()).unwrap();
            fs::write(site.join(name), name).unwrap();
        }
        // If not, each was written twice, so that there is nothing to keep apart on the way.
        let is_apart_here = names(&site).len() == 5;
        for existing in [Existing::Fail, Existing::Replace] {
            let there = server.files();
            let sent =
                upload_tree(&session, &site, &remote(&there), existing, &Ledger::default()).await;
            let (_, problems) = sent.unwrap();
            let copy = there.join(folder);
            let read = |name: &str| fs::read_to_string(copy.join(name)).unwrap();
            if !is_apart_here {
                assert!(problems.is_empty(), "{problems:?}");
                assert_eq!(names(&copy), ["Docs", "README", "other"]);
                assert_eq!((read("README"), read("Docs/a")), ("readme".into(), "docs/a".into()));
                fs::remove_dir_all(copy).unwrap();
                continue;
            }
            assert_eq!((read("README"), read("Docs/a")), ("README".into(), "Docs/a".into()));
            if names(&copy).len() == 5 {
                assert!(problems.is_empty(), "{problems:?}");
                assert_eq!((read("readme"), read("docs/a")), ("readme".into(), "docs/a".into()));
            } else {
                assert_eq!(names(&copy), ["Docs", "README", "other"]);
                let mut paths: Vec<_> = problems.iter().map(|p| PathBuf::from(&p.path)).collect();
                paths.sort();
                assert_eq!(paths, [site.join("docs"), site.join("readme")]);
            }
            fs::remove_dir_all(copy).unwrap();
        }
    }
}

#[tokio::test]
async fn pipelined_bulk_mkdir_handles_deep_trees_and_mixed_sizes_over_latency() {
    let server = Sshd::start("").await;
    let proxy = Proxy::start(server.port, Link { delay: Duration::from_millis(25), ..Link::default() })
        .await;
    server.introduce(proxy.port);
    let session = server.session(proxy.port, "", &Script::silent());

    // Deep nested folders with both small files (pipelined behind MKDIR) and a large file
    // (> 256 KiB, streamed on its own lease after waiting for the pipelined parent MKDIR).
    let src = server.root().join("deep");
    let leaf = src.join("a/b/c/d");
    fs::create_dir_all(&leaf).unwrap();
    for i in 0..8 {
        fs::write(leaf.join(format!("small_{i}.bin")), noise(4096)).unwrap();
    }
    fs::write(leaf.join("large.bin"), noise(400_000)).unwrap();
    let expected = contents(&src);

    let (uploaded, problems) =
        upload_tree(&session, &src, &remote(&server.files()), Existing::Fail, &Ledger::default())
            .await
            .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(contents(&server.files().join("deep")), expected);

    // Download back over the same high-latency link and verify byte-for-byte.
    let copy = server.root().join("deep_copy");
    let (_, problems) =
        download_tree(&session, &uploaded, &copy, Existing::Fail, &Ledger::default())
            .await
            .unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(contents(&copy), expected);
}
