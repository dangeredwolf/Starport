//! Drives that are really mounted, and used by programs that know nothing about them.
//!
//! Everybody may do that on Linux, as long as there is FUSE.

use std::{
    io::Write,
    os::unix::{fs::DirBuilderExt, net::UnixStream, process::CommandExt},
    process::Stdio,
};

use super::*;

/// How long anything may take.
const LIMIT: Duration = Duration::from_secs(40);

struct Mounted {
    server: Sshd,
    proxy: Proxy,
    log: Arc<Log>,
    client: Arc<Client>,
    drive: Arc<Drive>,
    place: PathBuf,
}

impl Mounted {
    async fn new(prepare: impl FnOnce(&Path)) -> Self {
        Self::linked(Link::default(), PACE, prepare).await
    }

    async fn linked(link: Link, pace: Pace, prepare: impl FnOnce(&Path)) -> Self {
        let server = Sshd::start("").await;
        let (proxy, log, client, drive) = set_up(&server, link, pace, prepare).await;
        let drive = Arc::new(drive);
        let folder = server.root().join("drives");
        let place = drive.mount(&folder, "My Server", "me@test").await.unwrap();
        Self { server, proxy, log, client, drive, place }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.server.files().join(name)
    }

    /// In a shell, with the drive as the current folder and `$L` for one that is not on it.
    async fn run(&self, script: &str) -> String {
        let (is_fine, output) = self.try_to(script).await;
        assert!(is_fine, "{script}: {output}");
        output
    }

    async fn try_to(&self, script: &str) -> (bool, String) {
        let local = self.server.root().join("local");
        fs::create_dir_all(&local).unwrap();
        let mut command = tokio::process::Command::new("/bin/bash");
        command.args(["-euo", "pipefail", "-c", script]).current_dir(&self.place);
        let output = command.env("L", &local).env("LC_ALL", "C.UTF-8").kill_on_drop(true).output();
        let output = tokio::time::timeout(LIMIT, output).await.expect(script).unwrap();
        let text = if output.status.success() { &output.stdout } else { &output.stderr };
        (output.status.success(), String::from_utf8_lossy(text).trim().to_owned())
    }

    /// Everything the server should get is there.
    async fn finish(&self) {
        tokio::time::timeout(LIMIT, self.drive.finish()).await.expect("in time");
        assert!(self.drive.report().files.is_empty(), "{:?}", self.drive.report());
    }
}

fn is_mounted(place: &Path) -> bool {
    let place = place.display().to_string().replace(' ', "\\040");
    fs::read_to_string("/proc/self/mountinfo").unwrap().contains(&format!(" {place} "))
}

#[tokio::test(flavor = "multi_thread")]
async fn symlinks_can_be_created_with_ln() {
    let setup = Mounted::new(|files| fs::write(files.join("file"), "content").unwrap()).await;
    assert_eq!(setup.run("mkdir sub; ln -s ../file sub/link; cat sub/link").await, "content");
    assert_eq!(fs::read_link(setup.file("sub/link")).unwrap(), Path::new("../file"));
    assert!(!setup.try_to("ln -s other sub/link").await.0);
    setup.run("rm sub/link").await;
    assert_eq!(fs::read(setup.file("file")).unwrap(), b"content");
}

#[tokio::test(flavor = "multi_thread")]
async fn ordinary_tools_can_use_it() {
    let large = noise(20_000_000);
    let setup = Mounted::new(|files| {
        fs::create_dir_all(files.join("site/img")).unwrap();
        fs::write(files.join("site/index.html"), "<h1>hello</h1>\n").unwrap();
        fs::write(files.join("large"), &large).unwrap();
        symlink("site/index.html", files.join("link")).unwrap();
        symlink("/etc/hosts", files.join("hosts")).unwrap();
    })
    .await;
    assert_eq!(setup.run("ls").await, "hosts\nlarge\nlink\nsite");
    assert_eq!(setup.run("cat link; head -c 4 hosts | wc -c").await, "<h1>hello</h1>\n4");
    setup.run("cp large $L/large").await;
    assert!(fs::read(setup.server.root().join("local/large")).unwrap() == large);
    // From several places at once.
    setup.run("for at in 3 11 17; do cmp -i ${at}000000 large $L/large & done; wait").await;

    setup
        .run("mkdir -p $L/tree/deep/er; for n in {1..150}; do echo $n > $L/tree/deep/$n; done")
        .await;
    setup
        .run("printf '#!/bin/sh\necho ran\n' > $L/tree/deep/er/run; chmod 755 $L/tree/deep/er/run")
        .await;
    setup.run("cp -a $L/tree . && diff -r $L/tree tree").await;
    assert_eq!(setup.run("ls tree/deep | wc -l").await, "151");
    assert_eq!(setup.run("tree/deep/er/run").await, "ran");
    setup.run("cp $L/large copy && cmp $L/large copy").await;
    setup.run("echo more >> site/index.html; sed -i s/hello/bye/ site/index.html").await;
    assert_eq!(setup.run("cat site/index.html").await, "<h1>bye</h1>\nmore");
    setup.run("mkdir new; mv tree/deep/1 new/one; mv new newer; rm link; rm -r tree").await;
    setup.finish().await;
    assert_eq!(names(&setup.server.files()), ["copy", "hosts", "large", "newer", "site"]);
    assert!(fs::read(setup.file("copy")).unwrap() == large);
    assert_eq!(fs::read(setup.file("newer/one")).unwrap(), b"1\n");
    assert_eq!(fs::read(setup.file("site/index.html")).unwrap(), b"<h1>bye</h1>\nmore\n");

    // Nothing is replaced by those who do not want that.
    assert!(!setup.try_to("set -C; echo x > copy").await.0);
    assert!(!setup.try_to("mkdir site").await.0);
    assert!(!setup.try_to("rmdir site").await.0);
    assert!(!setup.try_to("ln -s large copy").await.0);
    setup.run("df . | tail -1 | grep '^me@test:/'").await;
    setup.drive.unmount(false).await.unwrap();
}

/// There are more ways to write than from beginning to end.
#[tokio::test(flavor = "multi_thread")]
async fn apps_write_in_their_own_ways() {
    let content = noise(3_000_000);
    let setup = Mounted::new(|files| {
        fs::write(files.join("a"), &content).unwrap();
        fs::write(files.join("b"), &content).unwrap();
    })
    .await;
    setup
        .run(
            "python3 -c \"
import mmap, os, sqlite3
with open('a', 'r+b') as f:
    f.seek(2_000_000); f.write(b'patched')
with open('b', 'r+b') as f:
    m = mmap.mmap(f.fileno(), 0)
m[1_000_000:1_000_006] = b'mapped'
m.close()
# Emptied, but only for those who open it after that.
with open('c', 'w+') as f:
    f.write('first'); f.flush(); f.seek(0); assert f.read() == 'first'
    os.truncate('c', 2); assert os.fstat(f.fileno()).st_size == 2
    os.fsync(f.fileno())
db = sqlite3.connect('db')
db.execute('create table t (x)')
for x in range(20):
    db.execute('insert into t values (?)', (x,)); db.commit()
db.close()
assert sqlite3.connect('db').execute('select sum(x) from t').fetchone() == (190,)
\"",
        )
        .await;
    setup.finish().await;
    let mut expected = content.clone();
    expected[2_000_000..2_000_007].copy_from_slice(b"patched");
    assert!(fs::read(setup.file("a")).unwrap() == expected);
    let mut expected = content;
    expected[1_000_000..1_000_006].copy_from_slice(b"mapped");
    assert!(fs::read(setup.file("b")).unwrap() == expected);
    assert_eq!(fs::read(setup.file("c")).unwrap(), b"fi");
    assert_eq!(names(&setup.server.files()), ["a", "b", "c", "db"]);
    assert!(fs::read(setup.file("db")).unwrap().starts_with(b"SQLite format 3"));

    setup.run("touch -d 2001-02-03T04:05:06Z a; chmod 600 a").await;
    assert_eq!(setup.run("stat -c '%Y %a' a").await, "981173106 600");
    until("the mode", || fs::metadata(setup.file("a")).unwrap().mode() & 0o777 == 0o600).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn deleted_files_stay_for_those_who_have_them_open() {
    let setup = Mounted::new(|files| {
        fs::write(files.join("old"), "content").unwrap();
        // Existing .nfs.* files must never be overwritten or deleted when unlinking open files.
        for number in 5..=8 {
            fs::write(files.join(format!(".nfs.{number}")), format!("keep-{number}")).unwrap();
        }
    })
    .await;
    let script = "exec 3< old 4<> new; echo secret >&4; rm old new
        cat <&3; echo more >&4; ls -A";
    let output = setup.run(script).await;
    assert_eq!(output, "content.nfs.5\n.nfs.6\n.nfs.7\n.nfs.8");
    until("old is gone on the server", || {
        names(&setup.server.files()) == [".nfs.5", ".nfs.6", ".nfs.7", ".nfs.8"]
    })
    .await;
    for number in 5..=8 {
        assert_eq!(
            fs::read(setup.file(&format!(".nfs.{number}"))).unwrap(),
            format!("keep-{number}").as_bytes()
        );
    }
    setup.settles().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn open_handles_survive_replacing_rename() {
    let setup = Mounted::new(|files| {
        fs::write(files.join("dest"), "original\n").unwrap();
        fs::write(files.join("remote_src"), "from-server\n").unwrap();
        fs::write(files.join("remote_dest"), "old-server\n").unwrap();
    })
    .await;
    // Atomic save replacing a server-backed file while a reader holds it open.
    let output = setup
        .run(
            "exec 4< dest; echo new > temp; mv -f temp dest
             printf 'fd4=%s\\ndest=%s\\n' \"$(cat <&4)\" \"$(cat dest)\"; exec 4<&-",
        )
        .await;
    assert_eq!(output, "fd4=original\ndest=new");
    // Replacing a server-backed file with another server-backed file while open.
    let output = setup
        .run(
            "exec 4< remote_dest; mv -f remote_src remote_dest
             printf 'fd4=%s\\ndest=%s\\n' \"$(cat <&4)\" \"$(cat remote_dest)\"; exec 4<&-",
        )
        .await;
    assert_eq!(output, "fd4=old-server\ndest=from-server");
    // Replacing a local draft while open.
    let output = setup
        .run(
            "echo draft-old > draft_dest; exec 4< draft_dest
             echo draft-new > draft_tmp; mv -f draft_tmp draft_dest
             printf 'fd4=%s\\ndest=%s\\n' \"$(cat <&4)\" \"$(cat draft_dest)\"; exec 4<&-",
        )
        .await;
    assert_eq!(output, "fd4=draft-old\ndest=draft-new");
    setup.finish().await;
    until("temporary backups are removed", || {
        names(&setup.server.files()) == ["dest", "draft_dest", "remote_dest"]
    })
    .await;
    assert_eq!(fs::read(setup.file("dest")).unwrap(), b"new\n");
    assert_eq!(fs::read(setup.file("remote_dest")).unwrap(), b"from-server\n");
    assert_eq!(fs::read(setup.file("draft_dest")).unwrap(), b"draft-new\n");
}

impl Mounted {
    async fn settles(&self) {
        until("all is uploaded", || self.drive.report().files.is_empty()).await;
    }
}

/// Those are for Macs, so whoever copies them here means it.
#[tokio::test(flavor = "multi_thread")]
async fn names_are_what_they_are() {
    let setup = Mounted::new(|_| {}).await;
    setup.run("echo x > ._a; echo y > a; echo z > .DS_Store; echo work > .nfs.notes").await;
    assert_eq!(setup.run("ls -A").await, ".DS_Store\n._a\n.nfs.notes\na");
    assert_eq!(setup.run("cat .nfs.notes").await, "work");
    // Whether an accent is a letter of its own makes a difference here.
    setup.run("echo 1 > $'\\u00f6'; echo 2 > $'o\\u0308'; mv $'o\\u0308' $'u\\u0308'").await;
    assert_eq!(setup.run("cat $'\\u00f6'").await, "1");
    setup.finish().await;
    let expected = [".DS_Store", "._a", ".nfs.notes", "a", "u\u{308}", "\u{f6}"];
    assert_eq!(names(&setup.server.files()), expected);
    assert_eq!(fs::read(setup.file(".nfs.notes")).unwrap(), b"work\n");
    // This is how file managers find out that there is no trash.
    assert!(!setup.try_to("mkdir .Trash-1000").await.0);
    setup.run("mkdir -p disk/.Trash-1000").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn is_there_until_somebody_puts_it_away() {
    let setup = Mounted::new(|files| fs::write(files.join("a"), "x").unwrap()).await;
    let folder = setup.server.root().join("drives");
    assert_eq!(setup.place, fs::canonicalize(&folder).unwrap().join("My Server"));
    assert_eq!(setup.drive.mounted().as_ref(), Some(&setup.place));

    // By the same name, and next to something else.
    fs::create_dir(folder.join("Same")).unwrap();
    fs::write(folder.join("Same/file"), "").unwrap();
    let storage = setup.server.root().join("other");
    let files = RemotePath::new(setup.server.files().to_str().unwrap());
    let other = Drive::start(setup.client.clone(), files, &storage, PACE, setup.log.clone());
    let other = other.await.unwrap();
    let place = other.mount(&folder, "Same", "test").await.unwrap();
    assert!(place.ends_with("Same 2") && is_mounted(&place));
    // It answers, so it is none of our business.
    starport_drive::clean_mounts(&folder);
    assert!(is_mounted(&place) && is_mounted(&setup.place));

    // Not while it is in use, unless we insist.
    let mut user = tokio::process::Command::new("cat");
    let user = user.stdin(Stdio::piped()).current_dir(&place).kill_on_drop(true).spawn().unwrap();
    assert!(other.unmount(false).await.is_err());
    assert!(is_mounted(&place) && other.mounted().is_some());
    other.unmount(true).await.unwrap();
    assert!(!is_mounted(&place) && !place.exists() && other.mounted().is_none());
    assert!(!setup.log.has("ejected"));
    drop(user);

    // What file managers do.
    let eject = || std::process::Command::new("umount").arg(&setup.place).status().unwrap();
    // The desktop has a look at whatever is new, so it may be busy for a moment.
    until("it can be ejected", || eject().success()).await;
    until("we hear of it", || setup.log.has("ejected")).await;
    assert!(setup.drive.mounted().is_none() && !setup.place.exists());
    // It can come back.
    let place = setup.drive.mount(&folder, "My Server", "test").await.unwrap();
    assert_eq!(place, setup.place);
    assert_eq!(fs::read(place.join("a")).unwrap(), b"x");
    setup.drive.close();
    assert!(!is_mounted(&place) && !place.exists());
}

#[tokio::test]
async fn cleans_up_after_a_crash() {
    let root = tempfile::tempdir().unwrap();
    let folder = fs::canonicalize(root.path()).unwrap().join("drives");
    let place = folder.join("My Server");
    let user_private = folder.join("Private");
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&place).unwrap();
    fs::DirBuilder::new().mode(0o700).create(&user_private).unwrap();
    // The system hands over the drive by way of this, and we do not take it.
    let (ours, theirs) = UnixStream::pair().unwrap();
    let mut mount = std::process::Command::new("fusermount3");
    mount.args(["-o", "nosuid,nodev,subtype=starport-drive", "--"]).arg(&place);
    mount.env("_FUSE_COMMFD", "0").stdin(std::os::fd::OwnedFd::from(theirs));
    assert!(mount.status().unwrap().success());
    drop((mount, ours));
    until("nobody answers", || fs::metadata(&place).is_err()).await;
    assert!(is_mounted(&place));
    starport_drive::clean_mounts(&folder);
    assert!(!is_mounted(&place));
    // Unrecorded directories — including 0700 user folders — are left alone.
    assert!(user_private.exists() && folder.exists());
}

/// Whatever ends us, nobody has to look at a drive that does not work.
#[tokio::test(flavor = "multi_thread")]
async fn goes_away_with_us() {
    const NOTE: &str = "STARPORT_TEST_NOTE";
    if let Some(note) = std::env::var_os(NOTE) {
        // This is the one that is ended below.
        let setup = Mounted::new(|_| {}).await;
        fs::write(note, setup.place.to_str().unwrap()).unwrap();
        return std::future::pending().await;
    }
    let root = tempfile::tempdir().unwrap();
    let note = root.path().join("note");
    let mut other = std::process::Command::new(std::env::current_exe().unwrap());
    other.args(["--exact", "linux::goes_away_with_us"]).env(NOTE, &note).process_group(0);
    let mut other = other.stdout(Stdio::null()).spawn().unwrap();
    until("mounted", || fs::read(&note).is_ok_and(|place| !place.is_empty())).await;
    let place = PathBuf::from(fs::read_to_string(&note).unwrap());
    assert!(is_mounted(&place));

    // Like systemd, which tells all of our processes to end, and not only the first.
    let watcher = format!("starport-drive {}$", place.display());
    let told = std::process::Command::new("pkill").args(["-TERM", "-f", &watcher]).status();
    assert!(told.unwrap().success());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(is_mounted(&place));

    let group = format!("-{}", other.id());
    let killed = std::process::Command::new("kill").args(["-KILL", "--", &group]).status();
    assert!(killed.unwrap().success());
    other.wait().unwrap();
    until("put away", || !is_mounted(&place)).await;
    fs::remove_dir_all(place.ancestors().nth(2).unwrap()).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn waits_for_the_connection_to_come_back() {
    let content = noise(4_000_000);
    let link = Link { bytes_per_second: Some(4_000_000), ..Link::default() };
    let setup = Mounted::linked(link, PACE, |files| {
        fs::write(files.join("a"), &content).unwrap();
    })
    .await;
    let place = setup.place.clone();
    let reading = tokio::task::spawn_blocking(move || fs::read(place.join("a")));
    tokio::time::sleep(Duration::from_millis(400)).await;
    setup.proxy.cut();
    assert!(reading.await.unwrap().unwrap() == content);

    let place = setup.place.clone();
    let writing = tokio::task::spawn_blocking(move || {
        let mut file = fs::File::create(place.join("b"))?;
        file.write_all(b"b")?;
        file.sync_all()
    });
    setup.proxy.cut();
    writing.await.unwrap().unwrap();
    setup.finish().await;
    assert_eq!(fs::read(setup.file("b")).unwrap(), b"b");
}
