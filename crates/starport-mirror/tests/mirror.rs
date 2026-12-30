//! Against a real OpenSSH server on this machine.
#![cfg(unix)]

#[path = "../../starport-core/tests/common/mod.rs"]
mod common;

use std::{
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    time::Duration,
};

use common::*;
use starport_core::{ErrorKind, Session, Tally};
use starport_mirror::{Item, ItemId, Mirror, ROOT};

struct Setup {
    server: Sshd,
    session: Session,
    mirror: Mirror,
    /// For files on this side.
    local: tempfile::TempDir,
}

impl Setup {
    async fn new() -> Self {
        let server = Sshd::start("").await;
        server.introduce(server.port);
        let session = server.session(server.port, "", &Script::silent());
        let local = tempfile::tempdir().unwrap();
        let start = server.files().to_str().unwrap().to_owned();
        let mirror = Mirror::open(&local.path().join("mirror"), "test", &start).unwrap();
        Self { server, session, mirror, local }
    }

    fn put(&self, name: &str, contents: &str) -> PathBuf {
        let path = self.server.files().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, contents).unwrap();
        path
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.server.files().join(name)).unwrap()
    }

    fn write_local(&self, contents: &str) -> PathBuf {
        let path = self.local.path().join("edited");
        fs::write(&path, contents).unwrap();
        path
    }

    async fn refresh(&self, folder: ItemId) -> bool {
        self.mirror.refresh(&self.session, folder).await.unwrap()
    }

    fn find(&self, folder: ItemId, name: &str) -> Option<Item> {
        let children = self.mirror.children(folder).unwrap().unwrap();
        children.into_iter().find(|item| item.name == name.as_bytes())
    }

    fn names(&self, folder: ItemId) -> Vec<String> {
        let children = self.mirror.children(folder).unwrap().unwrap();
        let mut names: Vec<_> =
            children.iter().map(|item| String::from_utf8_lossy(&item.name).into_owned()).collect();
        names.sort();
        names
    }

    async fn fetch(&self, id: ItemId) -> (Item, String) {
        let target = self.local.path().join("fetched");
        let tally = Tally::default();
        let item = self.mirror.fetch(&self.session, id, &target, &tally).await.unwrap();
        (item, fs::read_to_string(target).unwrap())
    }
}

fn touch_later(path: &Path) {
    let later = fs::metadata(path).unwrap().modified().unwrap() + Duration::from_secs(5);
    fs::File::options().write(true).open(path).unwrap().set_modified(later).unwrap();
}

#[tokio::test]
async fn opening_and_saving_a_file() {
    let setup = Setup::new().await;
    setup.put("site/index.html", "old");
    assert!(setup.mirror.children(ROOT).unwrap().is_none());
    assert!(setup.refresh(ROOT).await);
    let site = setup.find(ROOT, "site").unwrap();
    assert!(site.is_folder);
    setup.refresh(site.id).await;

    let listed = setup.find(site.id, "index.html").unwrap();
    let (fetched, contents) = setup.fetch(listed.id).await;
    assert_eq!((contents.as_str(), fetched.size), ("old", Some(3)));

    let edited = setup.write_local("newer");
    let tally = Tally::default();
    let updated = setup
        .mirror
        .update(&setup.session, listed.id, &edited, &fetched.version, None, &tally)
        .await
        .unwrap();
    assert_eq!(updated.kept_as, None);
    assert_ne!(updated.item.version, fetched.version);
    assert_eq!(setup.read("site/index.html"), "newer");

    // What came from here is not news.
    assert!(!setup.refresh(site.id).await);
    // And can be saved again without looking at the server first.
    let edited = setup.write_local("newest");
    let again = setup
        .mirror
        .update(&setup.session, listed.id, &edited, &updated.item.version, None, &tally)
        .await
        .unwrap();
    assert_eq!((again.kept_as, setup.read("site/index.html").as_str()), (None, "newest"));
}

#[tokio::test]
async fn when_both_sides_changed_a_file_both_are_kept() {
    let setup = Setup::new().await;
    let theirs = setup.put("notes.txt", "original");
    setup.refresh(ROOT).await;
    let (item, _) = setup.fetch(setup.find(ROOT, "notes.txt").unwrap().id).await;
    fs::write(&theirs, "theirs").unwrap();
    touch_later(&theirs);

    let mine = setup.write_local("mine");
    let anchor = setup.mirror.anchor().unwrap();
    let updated = setup
        .mirror
        .update(&setup.session, item.id, &mine, &item.version, None, &Tally::default())
        .await
        .unwrap();
    assert_eq!(updated.kept_as.as_deref(), Some(&b"notes 2.txt"[..]));
    assert_eq!(updated.item.id, item.id);
    assert_eq!(setup.read("notes.txt"), "theirs");
    assert_eq!(setup.read("notes 2.txt"), "mine");
    let changes = setup.mirror.changes(anchor).unwrap().unwrap();
    assert_eq!(changes.updated.len(), 2, "{changes:?}");
    assert_eq!(setup.fetch(item.id).await.1, "theirs");
    assert!(!setup.refresh(ROOT).await);
}

#[tokio::test]
async fn an_update_that_nobody_heard_of_is_no_conflict() {
    let setup = Setup::new().await;
    setup.put("notes.txt", "original");
    setup.refresh(ROOT).await;
    let (item, _) = setup.fetch(setup.find(ROOT, "notes.txt").unwrap().id).await;
    let tally = Tally::default();
    let update = async |contents: &str, base: &str| {
        let file = setup.write_local(contents);
        setup.mirror.update(&setup.session, item.id, &file, base, None, &tally).await.unwrap()
    };
    let first = update("mine, edited", &item.version).await;
    // The same once more, still based on what was there before.
    let again = update("mine, edited", &item.version).await;
    assert_eq!((again.kept_as, &again.item.version), (None, &first.item.version));
    // Who knows the new version can go on from there. Who does not gets a copy.
    let next = update("mine, edited again", &again.item.version).await;
    assert_eq!(next.kept_as, None);
    let stale = update("mine, edited once more", &item.version).await;
    assert_eq!(stale.kept_as.as_deref(), Some(&b"notes 2.txt"[..]));
}

#[tokio::test]
async fn a_file_that_was_deleted_there_and_changed_here_is_back() {
    let setup = Setup::new().await;
    let file = setup.put("notes.txt", "original");
    setup.refresh(ROOT).await;
    let (item, _) = setup.fetch(setup.find(ROOT, "notes.txt").unwrap().id).await;
    fs::remove_file(file).unwrap();
    let mine = setup.write_local("mine");
    let updated = setup
        .mirror
        .update(&setup.session, item.id, &mine, &item.version, None, &Tally::default())
        .await
        .unwrap();
    assert_eq!((updated.item.id, updated.kept_as), (item.id, None));
    assert_eq!(setup.read("notes.txt"), "mine");
}

#[tokio::test]
async fn conflict_with_requested_move_moves_users_copy_and_keeps_theirs() {
    let setup = Setup::new().await;
    let theirs = setup.put("notes.txt", "original");
    setup.put("archive/keep.txt", "keep");
    setup.refresh(ROOT).await;
    let archive = setup.find(ROOT, "archive").unwrap();
    let (item, _) = setup.fetch(setup.find(ROOT, "notes.txt").unwrap().id).await;
    fs::write(&theirs, "theirs").unwrap();
    touch_later(&theirs);

    let mine = setup.write_local("mine");
    let updated = setup
        .mirror
        .update(
            &setup.session,
            item.id,
            &mine,
            &item.version,
            Some((archive.id, b"final.txt")),
            &Tally::default(),
        )
        .await
        .unwrap();
    assert_eq!(updated.kept_as.as_deref(), Some(&b"final.txt"[..]));
    assert_eq!(updated.item.id, item.id);
    assert_eq!(updated.item.parent, ROOT);
    assert_eq!(updated.item.name, b"notes.txt");
    assert_eq!(setup.read("notes.txt"), "theirs");
    assert_eq!(setup.read("archive/final.txt"), "mine");
    assert!(!setup.server.files().join("notes 2.txt").exists());
}

#[tokio::test]
async fn new_files_never_replace_others() {
    let setup = Setup::new().await;
    setup.put("taken.txt", "theirs");
    setup.refresh(ROOT).await;
    let tally = Tally::default();
    let create = async |name: &str, contents: &str| {
        let file = setup.write_local(contents);
        setup.mirror.create(&setup.session, ROOT, name.as_bytes(), &file, &tally).await
    };
    let item = create("new.txt", "mine").await.unwrap();
    assert_eq!(setup.read("new.txt"), "mine");
    assert_eq!(setup.find(ROOT, "new.txt"), Some(item.clone()));
    // The system may not have heard that it worked, and try once more.
    assert_eq!(create("new.txt", "mine").await.unwrap().id, item.id);

    let error = create("taken.txt", "mine").await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::AlreadyExists);
    assert_eq!(setup.read("taken.txt"), "theirs");
    for name in ["", "..", "a/b"] {
        assert_eq!(create(name, "mine").await.unwrap_err().kind, ErrorKind::InvalidInput);
    }
    assert!(!setup.refresh(ROOT).await);
}

#[tokio::test]
async fn things_keep_their_identity_when_moved() {
    let setup = Setup::new().await;
    setup.put("a/b/deep.txt", "deep");
    setup.put("other.txt", "other");
    setup.refresh(ROOT).await;
    let a = setup.find(ROOT, "a").unwrap();
    setup.refresh(a.id).await;
    let b = setup.find(a.id, "b").unwrap();
    setup.refresh(b.id).await;
    let deep = setup.find(b.id, "deep.txt").unwrap();

    let (mirror, session) = (&setup.mirror, &setup.session);
    let moved = mirror.rename(session, b.id, ROOT, b"c").await.unwrap();
    assert_eq!((moved.id, moved.parent), (b.id, ROOT));
    assert_eq!(setup.read("c/deep.txt"), "deep");
    assert_eq!(setup.fetch(deep.id).await.1, "deep");
    setup.refresh(ROOT).await;
    assert_eq!(setup.names(ROOT), ["a", "c", "other.txt"]);
    assert_eq!(setup.find(ROOT, "c").unwrap().id, b.id);

    let error = mirror.rename(session, deep.id, ROOT, b"other.txt").await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::AlreadyExists);
    assert_eq!(setup.read("other.txt"), "other");
    let error = mirror.rename(session, a.id, a.id, b"a").await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidInput);

    let made = mirror.make_folder(session, ROOT, b"new").await.unwrap();
    assert!(setup.server.files().join("new").is_dir());
    assert_eq!(mirror.make_folder(session, ROOT, b"new").await.unwrap(), made);
    let error = mirror.make_folder(session, ROOT, b"other.txt").await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::AlreadyExists);
}

#[tokio::test]
async fn only_what_the_user_has_seen_is_deleted() {
    let setup = Setup::new().await;
    let file = setup.put("notes.txt", "original");
    setup.put("full/inside.txt", "");
    setup.refresh(ROOT).await;
    let item = setup.find(ROOT, "notes.txt").unwrap();
    let full = setup.find(ROOT, "full").unwrap();
    let remove = async |item: &Item, recursive| {
        let base = (!item.is_folder).then_some(item.version.as_str());
        let tally = Tally::default();
        setup.mirror.remove(&setup.session, item.id, base, recursive, &tally).await
    };

    fs::write(&file, "somebody else's work").unwrap();
    assert_eq!(remove(&item, false).await.unwrap_err().kind, ErrorKind::RemoteChanged);
    assert_eq!(setup.read("notes.txt"), "somebody else's work");
    assert!(setup.refresh(ROOT).await);
    let updated = setup.find(ROOT, "notes.txt").unwrap();
    // Same-size edit only seconds later must also reject a stale delete on SFTP.
    let same_len = "x".repeat("somebody else's work".len());
    fs::write(&file, &same_len).unwrap();
    touch_later(&file);
    assert_eq!(remove(&updated, false).await.unwrap_err().kind, ErrorKind::RemoteChanged);
    assert_eq!(setup.read("notes.txt"), same_len);
    assert!(setup.refresh(ROOT).await);
    remove(&setup.find(ROOT, "notes.txt").unwrap(), false).await.unwrap();
    assert!(!file.exists());

    assert_eq!(remove(&full, false).await.unwrap_err().kind, ErrorKind::NotEmpty);
    assert!(setup.server.files().join("full/inside.txt").exists());
    remove(&full, true).await.unwrap();
    assert!(!setup.server.files().join("full").exists());
    // Twice is not an error.
    remove(&full, true).await.unwrap();
    assert!(setup.names(ROOT).is_empty());
}

#[tokio::test]
async fn links_are_what_they_lead_to() {
    let setup = Setup::new().await;
    let elsewhere = setup.server.root().join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    fs::write(elsewhere.join("inside.txt"), "inside").unwrap();
    setup.put("folder/real.txt", "real");
    let files = setup.server.files();
    symlink(&elsewhere, files.join("current")).unwrap();
    symlink("folder/real.txt", files.join("link.txt")).unwrap();
    symlink("nowhere", files.join("broken")).unwrap();
    // Going through all folders would never end.
    symlink("..", files.join("folder/up")).unwrap();
    fs::write(files.join(".x.txt.0123abcd.starport-upload"), "half").unwrap();

    setup.refresh(ROOT).await;
    assert_eq!(setup.names(ROOT), ["current", "folder", "link.txt"]);
    let link = setup.find(ROOT, "link.txt").unwrap();
    assert_eq!((link.is_link, link.is_folder, link.size), (true, false, Some(4)));
    assert_eq!(setup.fetch(link.id).await.1, "real");
    let folder = setup.find(ROOT, "folder").unwrap();
    setup.refresh(folder.id).await;
    assert_eq!(setup.names(folder.id), ["real.txt"]);

    let current = setup.find(ROOT, "current").unwrap();
    setup.refresh(current.id).await;
    assert_eq!(setup.names(current.id), ["inside.txt"]);
    // Only the link goes, not what it leads to.
    let tally = Tally::default();
    setup.mirror.remove(&setup.session, current.id, None, true, &tally).await.unwrap();
    assert!(!files.join("current").exists());
    assert!(elsewhere.join("inside.txt").exists());
}

#[tokio::test]
async fn hears_about_changes_in_every_known_folder() {
    let setup = Setup::new().await;
    setup.put("a/one.txt", "1");
    setup.put("b/two.txt", "2");
    setup.refresh(ROOT).await;
    let (a, b) = (setup.find(ROOT, "a").unwrap(), setup.find(ROOT, "b").unwrap());
    setup.refresh(a.id).await;
    let anchor = setup.mirror.anchor().unwrap();
    setup.put("a/new.txt", "new");
    setup.put("b/new.txt", "new");

    let known = async |within| {
        setup.mirror.refresh_known(&setup.session, Duration::from_secs(within), 10).await.unwrap()
    };
    assert!(!known(60).await, "it was listed just now");
    assert!(known(0).await);
    let changes = setup.mirror.changes(anchor).unwrap().unwrap();
    let names: Vec<_> = changes.updated.iter().map(|item| item.name.as_slice()).collect();
    assert!(names.contains(&&b"new.txt"[..]));
    assert!(setup.mirror.children(b.id).unwrap().is_none(), "nobody has looked in there");

    fs::remove_dir_all(setup.server.files().join("a")).unwrap();
    assert!(known(0).await);
    assert_eq!(setup.names(ROOT), ["b"]);
}

#[tokio::test]
async fn rename_to_missing_destination_parent_keeps_existing_source() {
    let setup = Setup::new().await;
    setup.put("source.txt", "hello");
    setup.put("dest/keep.txt", "keep");
    setup.refresh(ROOT).await;
    let source = setup.find(ROOT, "source.txt").unwrap();
    let dest = setup.find(ROOT, "dest").unwrap();

    fs::remove_dir_all(setup.server.files().join("dest")).unwrap();
    let error =
        setup.mirror.rename(&setup.session, source.id, dest.id, b"moved.txt").await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::NotFound);
    // Source still exists on the server and stays in the mirror; missing destination is forgotten.
    assert_eq!(setup.mirror.item(source.id).unwrap().id, source.id);
    assert_eq!(setup.mirror.item(dest.id).unwrap_err().kind, ErrorKind::NotFound);
}

#[tokio::test]
async fn refresh_known_rotates_fairly_without_starving_older_folders() {
    let setup = Setup::new().await;
    for name in ["f1", "f2", "f3"] {
        setup.put(&format!("{name}/a.txt"), "1");
    }
    setup.refresh(ROOT).await;
    let mut ids = Vec::new();
    for name in ["f1", "f2", "f3"] {
        let id = setup.find(ROOT, name).unwrap().id;
        setup.refresh(id).await;
        ids.push((name, id));
    }
    // Mutate only the last folder; with limit = 2 across calls, every folder must get refreshed.
    setup.put("f3/b.txt", "2");
    let mut saw_change = false;
    for _ in 0..3 {
        saw_change |= setup.mirror.refresh_known(&setup.session, Duration::ZERO, 2).await.unwrap();
    }
    assert!(saw_change);
    assert!(setup.find(ids[2].1, "b.txt").is_some());
}

#[tokio::test]
async fn a_locked_vault_does_not_block_other_folders() {
    use starport_core::{RemotePath, Secret};

    let setup = Setup::new().await;
    setup.put("plain/one", "first");
    let vault = RemotePath::new(setup.server.files().join("vault").to_str().unwrap());
    setup.session.create_vault(&vault, Secret::new("wonderland".into())).await.unwrap();
    // The mirror uses the raw server listing. Publish the vault entry there too.
    fs::create_dir(setup.server.files().join("vault/decrypted.cryptomator")).unwrap();
    setup.refresh(ROOT).await;
    let folder = setup.find(ROOT, "vault").unwrap().id;
    let plain = setup.find(ROOT, "plain").unwrap().id;
    setup.refresh(folder).await;
    let decrypted = setup.find(folder, "decrypted.cryptomator").unwrap().id;
    setup.refresh(decrypted).await;
    setup.refresh(plain).await;
    // Make the locked folder the first one due and its sibling the second.
    setup.refresh(ROOT).await;
    setup.refresh(folder).await;
    setup.session.lock(&vault);
    setup.put("plain/two", "second");
    assert!(setup.mirror.refresh_known(&setup.session, Duration::ZERO, 2).await.unwrap());
    assert!(setup.find(plain, "two").is_some());
}
