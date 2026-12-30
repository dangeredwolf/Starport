//! Against a real OpenSSH server on this machine.
#![cfg(unix)]

#[path = "../../starport-core/tests/common/mod.rs"]
mod common;

use std::{
    fs,
    future::poll_fn,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    sync::Arc,
    task::Poll,
    time::{Duration, SystemTime},
};

use common::*;
use starport_core::{ErrorKind, Result, Session};
use starport_sync::{
    Action, Conflicts, End, Memory, Meter, Mode, Options, Pair, Plan, Report, Site, Why, apply,
    compare,
};

struct Setup {
    server: Sshd,
    session: Session,
    local: tempfile::TempDir,
    pair: Pair,
    options: Options,
    /// Whether the first side is on the server too.
    is_remote_only: bool,
}

impl Setup {
    async fn new(mode: Mode) -> Self {
        let server = Sshd::start("").await;
        server.introduce(server.port);
        let session = server.session(server.port, "", &Script::silent());
        let local = tempfile::tempdir().unwrap();
        fs::create_dir(local.path().join("one")).unwrap();
        fs::create_dir(server.files().join("two")).unwrap();
        let pair = Memory::open(&local.path().join("Syncs.db")).unwrap().pair("one", "two");
        let options = Options::new(mode);
        Self { server, session, local, pair, options, is_remote_only: false }
    }

    fn one(&self) -> PathBuf {
        self.local.path().join("one")
    }

    fn two(&self) -> PathBuf {
        self.server.files().join("two")
    }

    fn sites(&self) -> [Site; 2] {
        let there = |path: &Path| Site::There(self.session.clone(), remote(path));
        let first = match self.is_remote_only {
            true => there(&self.one()),
            false => Site::Here(self.one()),
        };
        [first, there(&self.two())]
    }

    async fn compare(&self) -> Result<Plan> {
        compare(self.sites(), &self.pair, &self.options, &Arc::new(Meter::default())).await
    }

    async fn apply(&self, plan: &Plan) -> Result<Report> {
        apply(plan, &self.pair, &Meter::default()).await
    }

    async fn sync(&self) -> Plan {
        let plan = self.compare().await.unwrap();
        let report = self.apply(&plan).await.unwrap();
        assert!(report.problems.is_empty(), "{report:?}");
        plan
    }

    /// Both are the same, and everybody knows.
    #[track_caller]
    fn assert_same(&self, expected: &[&str]) {
        assert_eq!(contents(&self.one()), contents(&self.two()));
        assert_eq!(all(&self.one()), expected);
    }

    async fn assert_done(&self) {
        let plan = self.compare().await.unwrap();
        assert!(plan.steps().is_empty(), "{:?}", steps(&plan));
    }
}

fn all(root: &Path) -> Vec<String> {
    contents(root).into_iter().map(|(name, _)| name).collect()
}

fn steps(plan: &Plan) -> Vec<(String, Action)> {
    plan.steps().iter().map(|step| (step.name(), step.action)).collect()
}

/// Written a while ago, so that it is settled.
fn put(root: &Path, name: &str, contents: &str, age: u64) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, contents).unwrap();
    let at = SystemTime::now() - Duration::from_secs(age);
    fs::File::options().write(true).open(&path).unwrap().set_modified(at).unwrap();
}

async fn goes_both_ways(is_remote_only: bool) {
    let setup = Setup { is_remote_only, ..Setup::new(Mode::Both).await };
    let (one, two) = (setup.one(), setup.two());
    put(&one, "a", "a", 100);
    put(&one, "x/y/b", "b", 100);
    put(&one, "same", "same", 100);
    put(&two, "same", "same", 900);
    put(&two, "c", "", 100);
    put(&two, "z/d", &"d".repeat(3_000_000), 100);
    fs::create_dir(one.join("empty")).unwrap();
    setup.sync().await;
    setup.assert_same(&["a", "c", "empty", "same", "x", "x/y", "x/y/b", "z", "z/d"]);
    setup.assert_done().await;

    put(&one, "a", "changed", 50);
    put(&two, "z/d", "changed too", 50);
    fs::remove_dir_all(two.join("x")).unwrap();
    fs::remove_file(one.join("c")).unwrap();
    fs::rename(one.join("same"), one.join("moved")).unwrap();
    let plan = setup.sync().await;
    assert_eq!(plan.removals(End::First) + plan.removals(End::Second), 5);
    setup.assert_same(&["a", "empty", "moved", "z", "z/d"]);
    assert_eq!(fs::read(two.join("a")).unwrap(), b"changed");
    assert_eq!(fs::read(one.join("z/d")).unwrap(), b"changed too");
    setup.assert_done().await;
}

#[tokio::test]
async fn changes_go_both_ways_between_here_and_a_server() {
    goes_both_ways(false).await;
}

#[tokio::test]
async fn changes_go_both_ways_between_servers() {
    goes_both_ways(true).await;
}

#[tokio::test]
async fn a_change_right_after_the_last_one_is_noticed() {
    let setup = Setup::new(Mode::Both).await;
    fs::write(setup.two().join("a"), "one").unwrap();
    setup.sync().await;
    // Of the same size, and most likely within the same second, which is all that the server tells.
    fs::write(setup.two().join("a"), "two").unwrap();
    let plan = setup.sync().await;
    assert_eq!(steps(&plan), [("a".into(), Action::Copy { to: End::First })]);
    assert_eq!(fs::read(setup.one().join("a")).unwrap(), b"two");
}

/// Files here have precise dates, so there is no doubt about those.
#[tokio::test]
async fn what_was_just_written_here_can_be_changed_and_deleted_there() {
    let setup = Setup::new(Mode::Both).await;
    let (one, two) = (setup.one(), setup.two());
    fs::write(one.join("a"), "one").unwrap();
    fs::write(one.join("b"), "one").unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    setup.sync().await;
    fs::write(two.join("a"), "changed").unwrap();
    fs::remove_file(two.join("b")).unwrap();
    let plan = setup.sync().await;
    assert_eq!(plan.conflicts(), 0);
    setup.assert_same(&["a"]);
    assert_eq!(fs::read(one.join("a")).unwrap(), b"changed");
}

#[tokio::test]
async fn mirrors_and_updates() {
    let to = End::Second;
    let mut setup = Setup::new(Mode::Update { to }).await;
    let (one, two) = (setup.one(), setup.two());
    put(&one, "new", "new", 100);
    put(&one, "x/newer", "newer", 100);
    put(&two, "x/newer", "old", 900);
    put(&one, "older", "older", 900);
    put(&two, "older", "changed there", 100);
    put(&two, "y/extra", "extra", 100);
    setup.sync().await;
    assert_eq!(all(&two), ["new", "older", "x", "x/newer", "y", "y/extra"]);
    assert_eq!(all(&one), ["new", "older", "x", "x/newer"]);
    assert_eq!(fs::read(two.join("older")).unwrap(), b"changed there");
    assert_eq!(fs::read(two.join("x/newer")).unwrap(), b"newer");

    setup.options.mode = Mode::Mirror { to };
    fs::write(two.join("y/.DS_Store"), "").unwrap();
    let before = contents(&one);
    setup.sync().await;
    assert_eq!(contents(&one), before);
    setup.assert_same(&["new", "older", "x", "x/newer"]);
    setup.assert_done().await;
}

#[tokio::test]
async fn a_folder_is_created_if_there_is_none_yet() {
    let setup = Setup::new(Mode::Mirror { to: End::Second }).await;
    put(&setup.one(), "x/a", "a", 100);
    fs::remove_dir(setup.two()).unwrap();
    setup.sync().await;
    setup.assert_same(&["x", "x/a"]);
    // But not if there was one, as that hardly is on purpose.
    fs::rename(setup.one(), setup.local.path().join("elsewhere")).unwrap();
    assert_eq!(setup.compare().await.err().unwrap().kind, ErrorKind::NotFound);
    assert_eq!(all(&setup.two()), ["x", "x/a"]);
}

#[tokio::test]
async fn conflicts_wait_for_a_decision() {
    let setup = Setup::new(Mode::Both).await;
    let (one, two) = (setup.one(), setup.two());
    put(&one, "a", "from one", 100);
    put(&two, "a", "from two, later", 50);
    let mut plan = setup.sync().await;
    assert_eq!(plan.conflicts(), 1);
    assert_eq!(fs::read(one.join("a")).unwrap(), b"from one");
    plan.resolve(0, Some(End::First));
    setup.apply(&plan).await.unwrap();
    assert_eq!(fs::read(two.join("a")).unwrap(), b"from one");
    setup.assert_done().await;

    let options = Options { conflicts: Conflicts::KeepNewer, ..setup.options.clone() };
    let setup = Setup { options, ..setup };
    put(&one, "a", "one again", 40);
    put(&two, "a", "two again, later", 20);
    setup.sync().await;
    setup.assert_same(&["a"]);
    assert_eq!(fs::read(one.join("a")).unwrap(), b"two again, later");
}

#[tokio::test]
async fn what_has_changed_since_somebody_looked_is_left_alone() {
    let setup = Setup::new(Mode::Mirror { to: End::Second }).await;
    let (one, two) = (setup.one(), setup.two());
    for name in ["replaced", "kept"] {
        put(&one, name, "mirrored", 100);
    }
    put(&two, "replaced", "old", 900);
    put(&two, "extra", "old", 900);
    let plan = setup.compare().await.unwrap();
    put(&two, "replaced", "precious", 1);
    put(&two, "extra", "precious", 1);
    put(&two, "kept", "precious", 1);
    let report = setup.apply(&plan).await.unwrap();
    let mut names: Vec<_> = report.problems.iter().map(|problem| problem.path.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, ["extra", "kept", "replaced"]);
    for name in names {
        assert_eq!(fs::read(two.join(name)).unwrap(), b"precious", "{name}");
    }

    // The same the other way around.
    let setup = Setup::new(Mode::Mirror { to: End::First }).await;
    let one = setup.one();
    put(&setup.two(), "replaced", "mirrored", 100);
    put(&one, "replaced", "old", 900);
    put(&one, "extra", "old", 900);
    let plan = setup.compare().await.unwrap();
    put(&one, "replaced", "precious", 1);
    put(&one, "extra", "precious", 1);
    let report = setup.apply(&plan).await.unwrap();
    assert_eq!((report.problems.len(), report.copied, report.removed), (2, 0, 0));
    assert_eq!(contents(&one).len(), 2);
}

#[tokio::test]
async fn nothing_happens_where_nobody_can_look() {
    let setup = Setup::new(Mode::Both).await;
    let (one, two) = (setup.one(), setup.two());
    put(&one, "x/a", "a", 100);
    put(&one, "b", "b", 100);
    setup.sync().await;
    fs::set_permissions(two.join("x"), fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read_dir(two.join("x")).is_ok() {
        return; // Root can look anywhere.
    }
    for mode in [Mode::Both, Mode::Mirror { to: End::First }, Mode::Mirror { to: End::Second }] {
        let options = Options::new(mode);
        let meter = Arc::new(Meter::default());
        let plan = compare(setup.sites(), &setup.pair, &options, &meter).await.unwrap();
        assert!(plan.steps().is_empty(), "{:?}", steps(&plan));
        assert!(matches!(plan.notes[0].why, Why::Unreadable(_)));
        setup.apply(&plan).await.unwrap();
    }
    fs::set_permissions(two.join("x"), fs::Permissions::from_mode(0o755)).unwrap();
    setup.assert_done().await;
    setup.assert_same(&["b", "x", "x/a"]);
}

#[tokio::test]
async fn links_and_what_is_excluded_stay_as_they_are() {
    let mut setup = Setup::new(Mode::Mirror { to: End::Second }).await;
    setup.options.excludes = vec!["*.log".into(), "cache/".into()];
    let (one, two) = (setup.one(), setup.two());
    let outside = setup.server.files().join("outside");
    put(&outside, "precious", "precious", 100);
    symlink(&outside, two.join("link")).unwrap();
    symlink("/", one.join("everything")).unwrap();
    put(&one, "a.log", "a", 100);
    put(&two, "gone/b.log", "b", 100);
    put(&two, "gone/c", "c", 100);
    put(&two, "cache/d", "d", 100);
    let plan = setup.sync().await;
    assert_eq!(steps(&plan), [("gone/c".into(), Action::Remove { from: End::Second })]);
    assert_eq!(plan.notes.iter().filter(|note| matches!(note.why, Why::Link)).count(), 2);
    assert!(two.join("gone/b.log").exists() && two.join("cache/d").exists());
    assert!(two.join("link/precious").exists());
    assert!(fs::symlink_metadata(two.join("everything")).is_err());
}

#[tokio::test]
async fn a_folder_is_not_synchronized_with_itself() {
    let setup = Setup::new(Mode::Mirror { to: End::Second }).await;
    put(&setup.one(), "a", "a", 100);
    let there = |path: PathBuf| Site::There(setup.session.clone(), remote(&path));
    symlink(setup.one(), setup.server.files().join("alias")).unwrap();
    for second in [setup.one(), setup.one().join("inner"), setup.server.files().join("alias/inner")]
    {
        let sites = [Site::Here(setup.one()), there(second.clone())];
        let meter = Arc::new(Meter::default());
        let mut plan = compare(sites, &setup.pair, &setup.options, &meter).await.unwrap();
        if plan.is_empty() {
            // It is the same already, but the next change would not be.
            continue;
        }
        plan.set(0, true);
        assert!(setup.apply(&plan).await.is_err(), "{second:?}");
        assert_eq!(all(&setup.one()), ["a"]);
    }
}

#[tokio::test]
async fn what_was_done_is_remembered_if_it_is_interrupted() {
    let setup = Setup::new(Mode::Both).await;
    let (one, two) = (setup.one(), setup.two());
    for number in 0..40 {
        put(&one, &format!("{number}"), &"x".repeat(300_000), 100);
    }
    let plan = setup.compare().await.unwrap();
    let meter = Meter::default();
    {
        let mut applying = std::pin::pin!(apply(&plan, &setup.pair, &meter));
        // Stop between polls, counting only completed copies, not temporary uploads.
        poll_fn(|cx| {
            if let Poll::Ready(result) = applying.as_mut().poll(cx) {
                panic!("sync finished before interruption: {result:?}");
            }
            if meter.read().files_done > 5 { Poll::Ready(()) } else { Poll::Pending }
        })
        .await;
    }
    setup.session.swept().await;
    setup.sync().await;
    let expected = names(&one);
    assert_eq!(names(&two), expected);
    for name in expected {
        assert!(fs::read(one.join(&name)).unwrap() == fs::read(two.join(&name)).unwrap(), "{name}");
    }
    setup.assert_done().await;
}

/// How names are written makes no difference, and whatever is new goes to the folder that is there.
#[tokio::test]
async fn accents_are_the_same_either_way() {
    let setup = Setup::new(Mode::Both).await;
    let (one, two) = (setup.one(), setup.two());
    put(&one, "e\u{301}te\u{301}/a", "a", 100);
    put(&two, "\u{e9}t\u{e9}/b", "b", 100);
    setup.sync().await;
    assert_eq!(all(&one), ["e\u{301}te\u{301}", "e\u{301}te\u{301}/a", "e\u{301}te\u{301}/b"]);
    assert_eq!(all(&two), ["\u{e9}t\u{e9}", "\u{e9}t\u{e9}/a", "\u{e9}t\u{e9}/b"]);
    setup.assert_done().await;
}

#[tokio::test]
async fn a_source_that_has_changed_since_somebody_looked_is_not_sent() {
    for (is_remote_only, large) in [(false, false), (false, true), (true, false), (true, true)] {
        let setup = Setup { is_remote_only, ..Setup::new(Mode::Mirror { to: End::Second }).await };
        let (one, two) = (setup.one(), setup.two());
        let contents = |letter: &str| letter.repeat(if large { 3_000_000 } else { 3 });
        put(&one, "new", &contents("a"), 100);
        put(&one, "replaced", &contents("a"), 100);
        put(&two, "replaced", "old", 900);
        let plan = setup.compare().await.unwrap();
        // Of the same size.
        put(&one, "new", &contents("b"), 50);
        put(&one, "replaced", &contents("b"), 50);
        let report = setup.apply(&plan).await.unwrap();
        assert_eq!((report.problems.len(), report.copied), (2, 0), "{report:?}");
        assert_eq!(all(&two), ["replaced"]);
        assert_eq!(fs::read(two.join("replaced")).unwrap(), b"old");
        setup.sync().await;
        setup.assert_same(&["new", "replaced"]);
    }
}

#[tokio::test]
async fn what_is_back_is_not_deleted() {
    for mode in [Mode::Both, Mode::Mirror { to: End::Second }] {
        let setup = Setup::new(Mode::Both).await;
        let (one, two) = (setup.one(), setup.two());
        put(&one, "a", "a", 100);
        put(&one, "b", "b", 100);
        setup.sync().await;
        let setup = Setup { options: Options::new(mode), ..setup };
        fs::remove_file(one.join("a")).unwrap();
        fs::remove_file(one.join("b")).unwrap();
        let plan = setup.compare().await.unwrap();
        assert_eq!(plan.removals(End::Second), 2);
        put(&one, "a", "again", 10);
        let report = setup.apply(&plan).await.unwrap();
        assert_eq!((report.problems.len(), report.removed), (1, 1), "{report:?}");
        assert_eq!(all(&two), ["a"]);
        setup.sync().await;
        setup.assert_same(&["a"]);
    }
}

/// As on a disk that does not tell the case of names, where the other name is in the way.
#[tokio::test]
async fn what_is_in_the_way_of_another_name_is_not_deleted() {
    let setup = Setup::new(Mode::Mirror { to: End::Second }).await;
    let (one, two) = (setup.one(), setup.two());
    put(&one, "Readme", "new", 100);
    put(&one, "Docs/a", "a", 100);
    put(&two, "README", "old", 900);
    put(&two, "docs/a", "a", 100);
    if two.join("DOCS").exists() {
        // Both names lead to the same file here, so there is no way to put another one in the way.
        return;
    }
    let plan = setup.compare().await.unwrap();
    fs::write(two.join("Readme"), "").unwrap();
    fs::create_dir(two.join("Docs")).unwrap();
    let report = setup.apply(&plan).await.unwrap();
    assert_eq!((report.problems.len(), report.removed), (2, 0), "{report:?}");
    assert!(two.join("README").exists() && two.join("docs/a").exists());

    // Where it makes a difference, nothing is in the way.
    fs::remove_file(two.join("Readme")).unwrap();
    fs::remove_dir(two.join("Docs")).unwrap();
    setup.sync().await;
    setup.assert_same(&["Docs", "Docs/a", "Readme"]);
}

#[tokio::test]
async fn our_own_files_are_left_alone() {
    let setup = Setup::new(Mode::Mirror { to: End::Second }).await;
    let one = setup.one();
    put(&one, "a", "a", 100);
    let pair = Memory::open(&one.join("data/Syncs.db")).unwrap().pair("one", "two");
    let setup = Setup { pair, ..setup };
    let plan = setup.sync().await;
    assert!(plan.notes.iter().any(|note| matches!(note.why, Why::Own)));
    assert_eq!(all(&setup.two()), ["a", "data"]);
}

#[tokio::test]
async fn litter_that_is_excluded_or_a_link_stays() {
    let mut setup = Setup::new(Mode::Mirror { to: End::Second }).await;
    setup.options.excludes = vec!["*.ini".into()];
    let two = setup.two();
    put(&setup.one(), "a", "a", 100);
    put(&two, "x/desktop.ini", "", 100);
    fs::create_dir(two.join("y")).unwrap();
    symlink("/", two.join("y/.DS_Store")).unwrap();
    setup.sync().await;
    assert!(two.join("x/desktop.ini").exists());
    assert!(fs::symlink_metadata(two.join("y/.DS_Store")).is_ok());
}

/// The first time all was well, but a link on the server leads elsewhere by now.
#[tokio::test]
async fn folders_have_to_be_apart_each_time() {
    let setup = Setup::new(Mode::Both).await;
    let one = setup.one();
    let alias = setup.server.files().join("alias");
    symlink(setup.two(), &alias).unwrap();
    put(&one, "inner/b", "b", 100);
    let sites = [Site::Here(one.clone()), Site::There(setup.session.clone(), remote(&alias))];
    let compared = async || {
        let meter = Arc::new(Meter::default());
        compare(sites.clone(), &setup.pair, &setup.options, &meter).await.unwrap()
    };
    let report = setup.apply(&compared().await).await.unwrap();
    assert_eq!((report.copied, report.created), (1, 1));
    fs::remove_file(&alias).unwrap();
    symlink(one.join("inner"), &alias).unwrap();
    let plan = compared().await;
    assert!(!plan.is_empty());
    assert!(setup.apply(&plan).await.is_err());
    assert_eq!(all(&one), ["inner", "inner/b"]);
}

#[tokio::test]
async fn audit_history() {
    let mut s = Setup::new(Mode::Both).await;
    put(&s.one(), "file", "original", 900);
    s.sync().await;
    s.options.excludes.push("file".into());
    put(&s.one(), "other", "force work", 905);
    s.sync().await;
    fs::remove_file(s.one().join("file")).unwrap();
    s.options.excludes.clear();
    let p = s.compare().await.unwrap();
    eprintln!("After exclusion {:?}",steps(&p));
    assert_eq!(steps(&p), [("file".to_string(), Action::Copy{to:End::First})]);
}
#[tokio::test]
async fn audit_update() {
    let s = Setup::new(Mode::Update{to:End::Second}).await;
    put(&s.one(), "file", "original", 900);
    s.sync().await;
    put(&s.one(), "file", "much older restore", 4000);
    let p = s.sync().await;
    eprintln!("Update {:?} {:?}",steps(&p),p.steps()[0].reason);
    assert_eq!(fs::read(s.two().join("file")).unwrap(), b"much older restore");
}
#[test]
fn audit_permissions() {
    let t=tempfile::tempdir().unwrap();
    let p=t.path().join("support/Syncs.db");
    let _db=Memory::open(&p).unwrap();
    for entry in std::iter::once(p.parent().unwrap().to_owned()).chain(fs::read_dir(p.parent().unwrap()).unwrap().map(|e|e.unwrap().path())){
        eprintln!("mode {:?} {:o}",entry.file_name().unwrap(),fs::metadata(&entry).unwrap().permissions().mode()&0o777);
    }
}
#[derive(Debug)]
struct Notes;
impl starport_core::Journal for Notes {
    fn note(&self,_:starport_core::Note){}
    fn will_go_on(&self)->bool{true}
}
#[tokio::test]
async fn audit_resume() {
    use starport_core::{Ledger,Note,NoteKind,Existing,download_tree};
    let s=Setup::new(Mode::Both).await;
    put(&s.two(),"report","real",900);
    put(&s.one(),"report","mine",900);
    let ledger=Ledger::kept(Arc::new(Notes),1,&s.one(),[Note{kind:NoteKind::Begun,key:vec![],value:Some(vec![])}]);
    let (path,issues)=download_tree(&s.session,&remote(&s.two().join("report")),&s.one().join("report"),Existing::KeepBoth,&ledger).await.unwrap();
    eprintln!("resumed {:?} {:?} {:?}",path.file_name(),issues,fs::read_to_string(&path));
    assert!(issues.is_empty());
    assert_eq!(fs::read(path).unwrap(),b"mine");
    assert_eq!(all(&s.one()),["report"]);
}
