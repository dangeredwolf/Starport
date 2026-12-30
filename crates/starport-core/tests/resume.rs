//! Transfers that go on after the app has ended, with nothing but what they have written down. Against a
//! real OpenSSH server on this machine.
#![cfg(unix)]

mod common;
#[path = "common/journal.rs"]
mod journal;

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, atomic::Ordering::SeqCst},
    time::Duration,
};

use common::*;
use journal::Memory;
use starport_core::{
    CopyLedger, EntryKind, ErrorKind, Existing, Journal, Ledger, NoteKind, Origin, Part, Problem,
    RemotePath, Result, Session, copy_entry, download_tree, move_entry, upload_tree,
};

const SEED: u64 = 7;

fn ledger_of(journal: &Arc<Memory>) -> Ledger<RemotePath> {
    Ledger::kept(journal.clone(), SEED, Path::new("/"), journal.all())
}

fn local_ledger_of(journal: &Arc<Memory>) -> Ledger<PathBuf> {
    Ledger::kept(journal.clone(), SEED, Path::new("/"), journal.all())
}

async fn server() -> (Sshd, Session) {
    let server = Sshd::start("").await;
    server.introduce(server.port);
    let session = server.session(server.port, "", &Script::silent());
    (server, session)
}

/// Goes by a link that is slow enough to be stopped half way through.
async fn slow(server: &Sshd) -> (Proxy, Session) {
    let link = Link { bytes_per_second: Some(2_000_000), ..Link::default() };
    let proxy = Proxy::start(server.port, link).await;
    let known = fs::read_to_string(server.root().join("known_hosts")).unwrap();
    server.introduce(proxy.port);
    let both = known + &fs::read_to_string(server.root().join("known_hosts")).unwrap();
    fs::write(server.root().join("known_hosts"), both).unwrap();
    let session = server.session(proxy.port, "", &Script::silent());
    (proxy, session)
}

/// Backdates a file, as going on with one that was only just changed is not safe.
fn settle(path: &Path) {
    let time = std::time::SystemTime::now() - Duration::from_secs(3600);
    fs::File::options().write(true).open(path).unwrap().set_modified(time).unwrap();
}

fn hidden(folder: &Path) -> Vec<String> {
    names(folder).into_iter().filter(|name| name.starts_with('.')).collect()
}

/// Sets `flag` while the transfer is still running, so that it is in effect when that is dropped.
async fn stop_when(is_true: impl Fn() -> bool, flag: &std::sync::atomic::AtomicBool) {
    until(is_true).await;
    flag.store(true, SeqCst);
}

/// How far a transfer was when it was first seen to have anything.
async fn first_progress(tally: &starport_core::Tally) -> u64 {
    for _ in 0..3000 {
        let done = tally.totals().bytes_done;
        if done > 0 {
            return done;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    0
}

/// Whatever nobody has heard of yet is not written down either, and is sent again after a crash.
#[tokio::test]
async fn hears_of_small_files_soon_after_they_have_arrived() {
    let (server, _) = server().await;
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("many");
    fs::create_dir(&source).unwrap();
    for index in 0..1500 {
        fs::write(source.join(format!("{index}")), noise(5000)).unwrap();
    }
    let folder = remote(&server.files());
    let ledger = ledger_of(&Arc::new(Memory::default()));
    let (_proxy, slow) = slow(&server).await;
    let there = server.files().join("many");
    let arrived = || {
        let entries = fs::read_dir(&there).into_iter().flatten().flatten();
        entries.filter(|entry| entry.metadata().is_ok_and(|found| found.len() == 5000)).count()
    };
    let mut most = 0;
    let watch = async {
        loop {
            let arrived = arrived() as u64;
            tokio::time::sleep(Duration::from_millis(50)).await;
            most = most.max(arrived.saturating_sub(ledger.tally.totals().files_done));
        }
    };
    tokio::select! {
        result = upload_tree(&slow, &source, &folder, Existing::Fail, &ledger) => {
            assert!(result.unwrap().1.is_empty());
        }
        () = watch => unreachable!(),
    }
    assert_eq!(arrived(), 1500);
    // It is between 90 and 350 if nobody listens while there is more to send.
    assert!(most < 60, "{most} files had arrived without anybody noticing");
}

/// They have arrived, but there was no time to write that down.
#[tokio::test]
async fn small_files_that_have_arrived_are_not_sent_again() {
    let (server, session) = server().await;
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("many");
    fs::create_dir(&source).unwrap();
    for index in 0..50 {
        fs::write(source.join(format!("{index}")), noise(1000 * index)).unwrap();
    }
    let folder = remote(&server.files());
    let there = server.files().join("many");
    let journal = Arc::new(Memory::default());
    upload_tree(&session, &source, &folder, Existing::Fail, &ledger_of(&journal)).await.unwrap();
    let forgetful = Arc::new(Memory::default());
    for note in journal.all().into_iter().filter(|note| note.kind != NoteKind::File) {
        forgetful.note(note);
    }
    // This one was cut off.
    fs::File::options().write(true).open(there.join("7")).unwrap().set_len(3000).unwrap();
    let whole = || modified(&there).into_iter().filter(|(name, ..)| name != "7");
    let before: Vec<_> = whole().collect();

    let ledger = ledger_of(&forgetful);
    let (_, problems) =
        upload_tree(&session, &source, &folder, Existing::Fail, &ledger).await.unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert!(whole().eq(before));
    assert!(contents(&there) == contents(&source));
    assert_eq!(ledger.tally.totals().files_done, 50);
    assert_eq!(forgetful.count(NoteKind::File), 50);
}

#[tokio::test]
async fn a_large_upload_goes_on_after_being_killed() {
    let (server, _) = server().await;
    let (_dir, source, data) = local(60_000_000);
    settle(&source);
    let folder = remote(&server.files());
    let journal = Arc::new(Memory::default());
    let ledger = ledger_of(&journal);
    {
        let (proxy, slow) = slow(&server).await;
        let up = upload_tree(&slow, &source, &folder, Existing::Fail, &ledger);
        // How much there is of the file does not tell, as there may be gaps in it.
        let is_enough = || {
            let part = journal.all().into_iter().find(|note| note.kind == NoteKind::Part);
            let part = part.and_then(|note| Part::from_bytes(&note.value?, Path::new("/")));
            matches!(part, Some(Part::Remote { arrived, .. }) if arrived >= 4_000_000)
        };
        tokio::select! {
            result = up => panic!("{result:?}"),
            () = stop_when(is_enough, &journal.is_dead) => {
                proxy.kill();
            }
        }
    }
    assert_eq!(hidden(&server.files()).len(), 1);
    // Both go by the same configuration file.
    let session = server.session(server.port, "", &Script::silent());
    let (journal, _) = journal.restarted();
    assert_eq!(journal.count(NoteKind::Part), 1);
    let ledger = ledger_of(&journal);
    let (result, first) = tokio::join!(
        upload_tree(&session, &source, &folder, Existing::Fail, &ledger),
        first_progress(&ledger.tally)
    );
    assert_eq!(result.unwrap().0, folder.join("source"));
    assert!(first >= 4_000_000, "went on from {first}");
    assert!(fs::read(server.files().join("source")).unwrap() == data);
    assert_eq!(names(&server.files()), ["source"]);
    assert_eq!(journal.count(NoteKind::Part), 0);
}

#[tokio::test]
async fn a_large_download_goes_on_after_being_killed() {
    for is_changed in [false, true] {
        let (server, _) = server().await;
        let there = server.files().join("large");
        let mut data = noise(30_000_000);
        fs::write(&there, &data).unwrap();
        settle(&there);
        let (path, saved) = (remote(&there), server.root().join("large"));
        let journal = Arc::new(Memory::default());
        {
            let ledger = local_ledger_of(&journal);
            let (proxy, slow) = slow(&server).await;
            let down = download_tree(&slow, &path, &saved, Existing::Fail, &ledger);
            tokio::select! {
                result = down => panic!("{result:?}"),
                () = stop_when(|| ledger.tally.totals().bytes_done > 12_000_000, &journal.is_dead) => {
                    proxy.kill();
                }
            }
        }
        if is_changed {
            data = noise(30_000_001).split_off(1);
            fs::write(&there, &data).unwrap();
        }
        let session = server.session(server.port, "", &Script::silent());
        let (journal, _) = journal.restarted();
        assert_eq!(journal.count(NoteKind::Part), 1);
        let ledger = local_ledger_of(&journal);
        let (result, first) = tokio::join!(
            download_tree(&session, &path, &saved, Existing::Fail, &ledger),
            first_progress(&ledger.tally)
        );
        assert_eq!(result.unwrap().0, saved);
        assert_eq!(first >= 6_000_000, !is_changed, "went on from {first}");
        assert!(fs::read(&saved).unwrap() == data);
        assert_eq!(hidden(&server.root()), [""; 0]);
        assert_eq!(journal.count(NoteKind::Part), 0);
    }
}

#[tokio::test]
async fn an_upload_starts_over_if_the_file_has_changed() {
    let (server, session) = server().await;
    let (_dir, source, _) = local(9_000_000);
    settle(&source);
    let folder = remote(&server.files());
    let journal = Arc::new(Memory::default());
    {
        let ledger = ledger_of(&journal);
        let (_proxy, slow) = slow(&server).await;
        tokio::select! {
            result = upload_tree(&slow, &source, &folder, Existing::Fail, &ledger) => {
                panic!("{result:?}")
            }
            () = until(|| ledger.tally.totals().bytes_done > 4_000_000) => {}
        }
    }
    // Stopped in an orderly way, so there is no need to wait until it is written down.
    assert_eq!(journal.count(NoteKind::Part), 1);
    let data = noise(9_000_001).split_off(1);
    fs::write(&source, &data).unwrap();
    let (journal, _) = journal.restarted();
    upload_tree(&session, &source, &folder, Existing::Fail, &ledger_of(&journal)).await.unwrap();
    let stored = fs::read(server.files().join("source")).unwrap();
    let same = stored.iter().zip(&data).take_while(|(a, b)| a == b).count();
    assert!(stored == data, "same up to {same} of {}", stored.len());
    assert_eq!(names(&server.files()), ["source"]);
}

#[tokio::test]
async fn nothing_is_left_of_what_is_cancelled() {
    let (server, _) = server().await;
    let (_dir, source, _) = local(9_000_000);
    settle(&source);
    let (_proxy, session) = slow(&server).await;
    let folder = remote(&server.files());
    let up = Arc::new(Memory::default());
    let ledger = ledger_of(&up);
    tokio::select! {
        result = upload_tree(&session, &source, &folder, Existing::Fail, &ledger) => {
            panic!("{result:?}")
        }
        () = stop_when(|| ledger.tally.totals().bytes_done > 3_000_000, &up.is_cancelled) => {
        }
    }
    until(|| names(&server.files()).is_empty()).await;
    until(|| up.count(NoteKind::Part) == 0).await;

    let (path, saved) = (remote(&source), server.root().join("saved"));
    let down = Arc::new(Memory::default());
    let ledger = local_ledger_of(&down);
    tokio::select! {
        result = download_tree(&session, &path, &saved, Existing::Fail, &ledger) => {
            panic!("{result:?}")
        }
        () = stop_when(|| ledger.tally.totals().bytes_done > 3_000_000, &down.is_cancelled) => {
        }
    }
    until(|| hidden(&server.root()).is_empty()).await;
    assert_eq!(down.count(NoteKind::Part), 0);
}

fn modified(folder: &Path) -> Vec<(String, std::time::SystemTime, u64)> {
    use std::os::unix::fs::MetadataExt;
    let version = |name: String| {
        let found = fs::metadata(folder.join(&name)).unwrap();
        (name, found.modified().unwrap(), found.ino())
    };
    names(folder).into_iter().map(version).collect()
}

/// Stops half way through a folder with many files. What is done already must not be touched again.
#[tokio::test]
async fn only_the_rest_of_a_folder_is_transferred() {
    let (server, session) = server().await;
    let many = server.root().join("many");
    fs::create_dir(&many).unwrap();
    for n in 0..3000 {
        fs::write(many.join(n.to_string()), noise(1000 + n)).unwrap();
    }
    let folder = remote(&server.files());
    let there = server.files().join("many");
    let journal = Arc::new(Memory::default());
    {
        let ledger = ledger_of(&journal);
        let up = upload_tree(&session, &many, &folder, Existing::KeepBoth, &ledger);
        tokio::select! {
            result = up => panic!("{result:?}"),
            () = stop_when(|| journal.count(NoteKind::File) > 1000, &journal.is_dead) => {
            }
        }
    }
    let (journal, notes) = journal.restarted();
    let is_done = |name: &String| {
        notes.iter().any(|note| note.kind == NoteKind::File && note.key == name.as_bytes())
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    let before: Vec<_> = modified(&there).into_iter().filter(|(name, ..)| is_done(name)).collect();
    assert!(before.len() > 1000 && before.len() < 3000, "{} were done", before.len());
    let ledger = ledger_of(&journal);
    let (up, problems) =
        upload_tree(&session, &many, &folder, Existing::KeepBoth, &ledger).await.unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(up, remote(&there));
    assert!(contents(&there) == contents(&many));
    let after: Vec<_> = modified(&there).into_iter().filter(|(name, ..)| is_done(name)).collect();
    assert_eq!(before, after);
    assert_eq!(names(&server.files()), ["many"]);

    let saved = server.root().join("saved");
    let journal = Arc::new(Memory::default());
    {
        let ledger = local_ledger_of(&journal);
        let down = download_tree(&session, &up, &saved, Existing::KeepBoth, &ledger);
        tokio::select! {
            result = down => panic!("{result:?}"),
            () = stop_when(|| journal.count(NoteKind::File) > 1000, &journal.is_dead) => {
            }
        }
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let before = modified(&saved);
    let (journal, _) = journal.restarted();
    let ledger = local_ledger_of(&journal);
    let (down, problems) =
        download_tree(&session, &up, &saved, Existing::KeepBoth, &ledger).await.unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(down, saved);
    assert!(contents(&saved) == contents(&many));
    let after = modified(&saved);
    let kept = before.iter().filter(|file| after.contains(file)).count();
    assert!(kept > 1000, "only {kept} of {} were kept", before.len());
}

/// Ends the app right after the server has the file, and before that is written down.
async fn unnoticed<F: Future<Output = Result<(String, Vec<Problem>)>>>(
    run: impl Fn(Arc<Memory>) -> F,
) -> Arc<Memory> {
    let journal = Arc::new(Memory::default());
    let watched = journal.clone();
    let watch = async {
        // Where it goes is known, and what happens next is not.
        until(|| watched.count(NoteKind::Begun) == 1).await;
    };
    let (result, ()) = tokio::join!(run(journal.clone()), watch);
    result.unwrap();
    journal.restarted().0
}

#[tokio::test]
async fn files_that_arrived_unnoticed_are_not_sent_twice() {
    for size in [1000, 700_000] {
        for existing in [Existing::Fail, Existing::KeepBoth, Existing::Replace] {
            let (server, session) = server().await;
            let (_dir, source, data) = local(size);
            settle(&source);
            let folder = remote(&server.files());
            let there = server.files().join("source");
            let expected: &[&str] = match existing {
                Existing::Fail => &["source"],
                Existing::KeepBoth => {
                    fs::write(&there, "theirs").unwrap();
                    &["source", "source 2"]
                }
                Existing::Replace => {
                    fs::write(&there, "old").unwrap();
                    &["source"]
                }
            };
            let run = |journal: Arc<Memory>| {
                let (session, source, folder) = (&session, &source, &folder);
                async move {
                    let ledger = ledger_of(&journal);
                    let (up, problems) =
                        upload_tree(session, source, folder, existing, &ledger).await?;
                    Ok((up.to_string(), problems))
                }
            };
            let journal = unnoticed(&run).await;
            let (up, _) = run(journal.clone()).await.unwrap();
            assert_eq!(names(&server.files()), expected, "{existing:?}");
            assert_eq!(up, remote(&server.files().join(expected.last().unwrap())).to_string());
            let stored = server.files().join(expected.last().unwrap());
            assert!(fs::read(&stored).unwrap() == data);

            // By now it is somebody else's, and nobody has agreed to replace that.
            fs::write(&stored, "edited").unwrap();
            let result = run(journal.restarted().0).await;
            assert_eq!(fs::read_to_string(&stored).unwrap(), "edited", "{existing:?}");
            match existing {
                Existing::KeepBoth => assert!(result.is_ok()),
                _ => assert_eq!(result.unwrap_err().kind, ErrorKind::AlreadyExists),
            }
        }
    }
}

/// Small files are written under their real name, which is taken from the moment they are made.
#[tokio::test]
async fn files_that_have_only_just_begun_to_arrive_are_finished() {
    for arrived in [0, 400] {
        for existing in [Existing::Fail, Existing::KeepBoth] {
            let (server, session) = server().await;
            let (_dir, source, data) = local(1000);
            let folder = remote(&server.files());
            let mut expected = vec!["source"];
            if existing == Existing::KeepBoth {
                fs::write(server.files().join("source"), "theirs").unwrap();
                expected.push("source 2");
            }
            let stored = server.files().join(expected.last().unwrap());
            let journal = Arc::new(Memory::default());
            upload_tree(&session, &source, &folder, existing, &ledger_of(&journal)).await.unwrap();
            fs::write(&stored, &data[..arrived]).unwrap();
            let ledger = ledger_of(&journal.restarted().0);
            upload_tree(&session, &source, &folder, existing, &ledger).await.unwrap();
            assert_eq!(names(&server.files()), expected, "{existing:?}, {arrived}");
            assert!(fs::read(&stored).unwrap() == data, "{existing:?}, {arrived}");
        }
    }
}

#[tokio::test]
async fn files_that_were_saved_unnoticed_are_not_saved_twice() {
    for existing in [Existing::Fail, Existing::KeepBoth, Existing::Replace] {
        let (server, session) = server().await;
        let there = server.files().join("a");
        fs::write(&there, "new contents").unwrap();
        settle(&there);
        let (path, saved) = (remote(&there), server.root().join("a"));
        if existing != Existing::Fail {
            fs::write(&saved, "old").unwrap();
        }
        let run = |journal: Arc<Memory>| {
            let (session, path, saved) = (&session, &path, &saved);
            async move {
                let ledger = local_ledger_of(&journal);
                let (down, problems) =
                    download_tree(session, path, saved, existing, &ledger).await?;
                Ok((down.display().to_string(), problems))
            }
        };
        let part = Arc::new(std::sync::Mutex::new(None));
        let journal = unnoticed(|journal| {
            let (part, folder, run) = (part.clone(), server.root().to_owned(), run(journal));
            async move {
                let look = async {
                    // It is not there for long.
                    while hidden(&folder).is_empty() {
                        tokio::task::yield_now().await;
                    }
                    *part.lock().unwrap() = hidden(&folder).pop();
                };
                let (result, ()) = tokio::join!(run, look);
                result
            }
        })
        .await;
        let name = if existing == Existing::KeepBoth { "a 2" } else { "a" };
        // For a moment, a file has both names.
        let part = server.root().join(part.lock().unwrap().take().unwrap());
        fs::hard_link(server.root().join(name), &part).unwrap();
        let (down, _) = run(journal.clone()).await.unwrap();
        assert!(!part.exists());
        assert_eq!(down, server.root().join(name).display().to_string());
        assert!(!server.root().join("a 3").exists());

        fs::write(server.root().join(name), "edited").unwrap();
        let result = run(journal.restarted().0).await;
        assert_eq!(fs::read_to_string(server.root().join(name)).unwrap(), "edited");
        match existing {
            Existing::KeepBoth => assert!(result.is_ok()),
            _ => assert_eq!(result.unwrap_err().kind, ErrorKind::AlreadyExists),
        }
    }
}

/// What changed on one side since it was transferred is transferred again, but never over what somebody
/// has changed on the other.
#[tokio::test]
async fn changes_in_a_folder_are_noticed() {
    let (server, session) = server().await;
    let site = server.root().join("site");
    fs::create_dir(&site).unwrap();
    for name in ["changed", "both", "same"] {
        fs::write(site.join(name), noise(500_000)).unwrap();
        settle(&site.join(name));
    }
    let folder = remote(&server.files());
    let journal = Arc::new(Memory::default());
    let ledger = ledger_of(&journal);
    upload_tree(&session, &site, &folder, Existing::Fail, &ledger).await.unwrap();
    let there = server.files().join("site");
    for name in ["changed", "both"] {
        fs::write(site.join(name), "mine").unwrap();
    }
    fs::write(there.join("both"), "theirs").unwrap();
    let ledger = ledger_of(&journal.restarted().0);
    let (_, problems) =
        upload_tree(&session, &site, &folder, Existing::Fail, &ledger).await.unwrap();
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(problems[0].path.ends_with("both"));
    assert_eq!(fs::read_to_string(there.join("changed")).unwrap(), "mine");
    assert_eq!(fs::read_to_string(there.join("both")).unwrap(), "theirs");
    assert!(fs::read(there.join("same")).unwrap() == noise(500_000));
}

#[tokio::test]
async fn copies_between_servers_go_on() {
    let (from, there) = server().await;
    let (to, session) = server().await;
    let site = from.files().join("site");
    fs::create_dir(&site).unwrap();
    for n in 0..2000 {
        fs::write(site.join(n.to_string()), noise(1000 + n)).unwrap();
        settle(&site.join(n.to_string()));
    }
    let path = remote(&site);
    let folder = remote(&to.files());
    let origin = Origin { session: &there, path: &path, kind: EntryKind::Directory };
    let journal = Arc::new(Memory::default());
    {
        let ledger = CopyLedger::kept(journal.clone(), SEED, []);
        tokio::select! {
            result = copy_entry(origin, &session, &folder, Existing::Fail, &ledger) => {
                panic!("{result:?}")
            }
            () = stop_when(|| journal.count(NoteKind::File) > 50, &journal.is_dead) => {
            }
        }
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    // And now all of it is to be moved, for which it has to be known what was copied.
    let (journal, notes) = journal.restarted();
    let ledger = CopyLedger::kept(journal.clone(), SEED, notes);
    let original = contents(&site);
    let (copy, problems) =
        move_entry(origin, &session, &folder, Existing::Fail, &ledger).await.unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(copy, folder.join("site"));
    assert!(contents(&to.files().join("site")) == original);
    assert_eq!(names(&from.files()), [""; 0]);
    assert_eq!(journal.count(NoteKind::Copied), 1);
}

/// After a power cut, a new file can have its name and nothing else.
#[tokio::test]
async fn files_that_a_power_cut_has_emptied_are_fetched_again() {
    let (server, session) = server().await;
    let site = server.files().join("site");
    fs::create_dir(&site).unwrap();
    for (name, size) in [("small", 1000), ("large", 500_000), ("edited", 1000), ("empty", 0)] {
        fs::write(site.join(name), noise(size)).unwrap();
    }
    let saved = server.root().join("saved");
    let journal = Arc::new(Memory::default());
    let path = remote(&site);
    let ledger = local_ledger_of(&journal);
    download_tree(&session, &path, &saved, Existing::Fail, &ledger).await.unwrap();
    for name in ["small", "large"] {
        fs::write(saved.join(name), "").unwrap();
    }
    fs::write(saved.join("edited"), "mine").unwrap();
    let ledger = local_ledger_of(&journal.restarted().0);
    let (_, problems) =
        download_tree(&session, &path, &saved, Existing::Fail, &ledger).await.unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert!(fs::read(saved.join("small")).unwrap() == noise(1000));
    assert!(fs::read(saved.join("large")).unwrap() == noise(500_000));
    assert_eq!(fs::read_to_string(saved.join("edited")).unwrap(), "mine");
    assert_eq!(names(&saved), ["edited", "empty", "large", "small"]);
}

#[tokio::test]
async fn a_large_copy_between_servers_resumes_the_recorded_part() {
    let (from, there) = server().await;
    let (to, _) = server().await;
    let large = from.files().join("large");
    fs::write(&large, noise(60_000_000)).unwrap();
    settle(&large);
    let path = remote(&large);
    let folder = remote(&to.files());
    let origin = Origin { session: &there, path: &path, kind: EntryKind::File };
    let journal = Arc::new(Memory::default());
    {
        let (proxy, slow) = slow(&to).await;
        let ledger = CopyLedger::kept(journal.clone(), SEED, []);
        let is_enough = || {
            let part = journal.all().into_iter().find(|note| note.kind == NoteKind::Part);
            let part = part.and_then(|note| Part::from_bytes(&note.value?, Path::new("/")));
            matches!(part, Some(Part::Remote { arrived, .. }) if arrived >= 4_000_000)
        };
        tokio::select! {
            result = copy_entry(origin, &slow, &folder, Existing::Fail, &ledger) => panic!("{result:?}"),
            () = stop_when(is_enough, &journal.is_dead) => proxy.kill(),
        }
    }
    let session = to.session(to.port, "", &Script::silent());
    let (journal, notes) = journal.restarted();
    let ledger = CopyLedger::kept(journal.clone(), SEED, notes);
    let (result, first) = tokio::join!(
        copy_entry(origin, &session, &folder, Existing::Fail, &ledger),
        first_progress(&ledger.tally())
    );
    result.unwrap();
    assert_eq!(names(&to.files()), ["large"]);
    assert!(first >= 4_000_000, "went on from {first}");
}
