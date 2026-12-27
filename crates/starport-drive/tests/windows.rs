//! What Windows does to a drive that is really there. This needs WinFsp, and fails
//! without it, so that nobody believes that drives were tested.
#![cfg(windows)]

mod memory;
#[path = "../../starport-client/tests/nobody/mod.rs"]
mod nobody;

use std::{
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read, Seek, SeekFrom, Write},
    os::windows::{
        ffi::OsStrExt,
        fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use memory::Server;
use nobody::Nobody;
use starport_client::{Client, wait};
use starport_core::{Expect, RemotePath, Secret, Session, upload, vault};
use starport_drive::{Drive, Observer, Pace};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_DISPOSITION_INFO, FileDispositionInfo, GetDiskFreeSpaceExW, MoveFileExW,
    SetFileInformationByHandle,
};

impl Observer for Nobody {
    fn folder_changed(&self, _: &RemotePath) {}
    fn moved(&self, _: &RemotePath, _: &RemotePath, _: bool) {}
    fn status_changed(&self) {}
    fn kept_both(&self, file: &RemotePath, _: &RemotePath) {
        panic!("nobody else has changed {file}");
    }
}

const PACE: Pace = Pace {
    closed: Duration::from_millis(200),
    empty: Duration::from_millis(400),
    open: Duration::from_secs(30),
    retry: Duration::from_millis(300),
    keep: Duration::from_secs(60),
};

struct Setup {
    server: Server,
    client: Arc<Client>,
    drive: Drive,
    root: PathBuf,
    storage: tempfile::TempDir,
}

fn setup(prepare: impl FnOnce(&Server)) -> Setup {
    setup_with_pace(PACE, prepare)
}

fn setup_with_pace(pace: Pace, prepare: impl FnOnce(&Server)) -> Setup {
    assert!(starport_drive::is_driver_installed(), "these tests need WinFsp, see docs/build.md");
    let server = Server::default();
    prepare(&server);
    let client = Client::with_session(Session::new(server.clone(), 4), Arc::new(Nobody));
    let client = Arc::new(client);
    let storage = tempfile::tempdir().unwrap();
    let drive = start(&client, storage.path(), pace);
    let root = wait(drive.mount("Test: server", None)).unwrap().into();
    Setup { server, client, drive, root, storage }
}

fn start(client: &Arc<Client>, storage: &Path, pace: Pace) -> Drive {
    let start = Drive::start(client.clone(), "/".into(), storage, pace, Arc::new(Nobody));
    wait(start).unwrap()
}

impl Setup {
    fn at(&self, path: &str) -> PathBuf {
        self.root.join(path)
    }

    fn arrives(&self, path: &str, content: &[u8]) {
        until(path, || self.server.content(path).is_some_and(|found| found == content));
    }

    fn settles(&self) {
        until("all is uploaded", || self.drive.report().files.is_empty());
    }
}

fn until(what: &str, is_true: impl Fn() -> bool) {
    let start = Instant::now();
    while !is_true() {
        assert!(start.elapsed() < Duration::from_secs(20), "that never happened: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn names(folder: &Path) -> Vec<String> {
    let entries = fs::read_dir(folder).unwrap();
    entries.map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect()
}

/// How much fits on a drive, and how much is left, as File Explorer shows it.
#[allow(unsafe_code)]
fn space(root: &Path) -> (u64, u64) {
    let root: Vec<u16> = root.as_os_str().encode_wide().chain([0]).collect();
    let (mut available, mut total) = (0, 0);
    // SAFETY: The path ends with a zero.
    let is_known = unsafe {
        GetDiskFreeSpaceExW(root.as_ptr(), &mut available, &mut total, std::ptr::null_mut())
    };
    assert_ne!(is_known, 0, "{}", std::io::Error::last_os_error());
    (total, available)
}

#[test]
fn space_is_that_of_the_server() {
    let setup = setup(|server| server.set_space(8 << 30, 3 << 30));
    assert_eq!(space(&setup.root), (8 << 30, 3 << 30));
}

#[test]
fn space_is_made_up_if_the_server_does_not_say() {
    let setup = setup(|_| {});
    assert_eq!(space(&setup.root), (1 << 50, 1 << 50));
}

fn noise(size: usize) -> Vec<u8> {
    let mut seed = 1u32;
    let next = || {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (seed >> 24) as u8
    };
    std::iter::repeat_with(next).take(size).collect()
}

fn cmd(command: &str) -> bool {
    use std::os::windows::process::CommandExt;
    Command::new("cmd").raw_arg(format!("/d /c {command}")).status().unwrap().success()
}

#[allow(unsafe_code)]
fn move_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    let wide = |path: &Path| path.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    let (from, to) = (wide(from), wide(to));
    // SAFETY: Both paths are NUL-terminated UTF-16 strings.
    let ok = unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) };
    if ok != 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

#[allow(unsafe_code)]
fn set_delete(file: &File, delete: bool) -> std::io::Result<()> {
    let info = FILE_DISPOSITION_INFO { DeleteFile: delete };
    // SAFETY: `file` is a valid handle and `info` matches `FileDispositionInfo`.
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            (&raw const info).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
    if ok != 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

#[test]
fn shows_what_is_on_the_server() {
    let content = noise(5_000_000);
    let setup = setup(|server| {
        server.add_folder("/Folder");
        server.add("/Folder/large", &content);
        server.add("/empty", "");
        server.add("/12:30", "time");
        server.add("/README", "upper");
        server.add("/readme", "lower");
        server.add_folder("/Dir");
        server.add_folder("/dir");
        server.add("/dir/README", "nested upper");
        server.add("/dir/readme", "nested lower");
        server.add("/.a.12345678.starport-upload", "half");
        server.add_folder("/many");
        for number in 0..3000 {
            server.add(format!("/many/a file with quite a long name {number:05}").as_str(), "x");
        }
    });
    // Before any drive enumeration, `place` must already resolve case collisions in every segment.
    let place = |path: &str| setup.drive.place(&path.into()).map(PathBuf::from);
    assert_eq!(place("/"), Some(setup.root.clone()));
    assert_eq!(place("/readme"), Some(setup.at("\u{f072}eadme")));
    assert_eq!(place("/dir/readme"), Some(setup.at("\u{f064}ir\\\u{f072}eadme")));
    assert_eq!(place("/Folder/what?"), Some(setup.at("Folder\\what\u{f03f}")));

    assert_eq!(
        names(&setup.root),
        ["12\u{f03a}30", "Dir", "empty", "Folder", "many", "README", "\u{f064}ir", "\u{f072}eadme"]
    );
    let read = |path: &str| fs::read_to_string(setup.at(path)).unwrap();
    assert_eq!(read("12\u{f03a}30"), "time");
    assert_eq!((read("ReadMe"), read("\u{f072}eadme")), ("upper".into(), "lower".into()));
    assert_eq!(fs::read_to_string(place("/dir/readme").unwrap()).unwrap(), "nested lower");
    assert_eq!(read("empty"), "");
    assert_eq!(names(&setup.at("many")).len(), 3000);

    assert_eq!(fs::read(setup.at("FOLDER\\Large")).unwrap(), content);
    let mut file = File::open(setup.at("Folder\\large")).unwrap();
    let mut piece = [0; 1000];
    file.seek(SeekFrom::Start(4_321_000)).unwrap();
    file.read_exact(&mut piece).unwrap();
    assert_eq!(piece, content[4_321_000..4_322_000]);
    let metadata = file.metadata().unwrap();
    assert!(metadata.is_file() && metadata.len() == 5_000_000);
    let since = metadata.modified().unwrap().duration_since(SystemTime::UNIX_EPOCH).unwrap();
    assert!((1_700_000_001..1_700_000_009).contains(&since.as_secs()));

    let missing = |path: &str| fs::metadata(setup.at(path)).unwrap_err();
    assert_eq!(missing("nothing").kind(), ErrorKind::NotFound);
    assert_eq!(missing("nothing\\at all").raw_os_error(), Some(3));
    assert_eq!(missing("empty\\file").raw_os_error(), Some(3));
}

#[test]
fn files_that_are_copied_there_arrive() {
    let setup = setup(|server| {
        server.add("/existing", "something longer");
        server.add("/log", "one\n");
    });
    let source = tempfile::tempdir().unwrap();
    let content = noise(3_000_000);
    fs::write(source.path().join("a.bin"), &content).unwrap();
    fs::create_dir_all(source.path().join("tree\\Übung")).unwrap();
    fs::write(source.path().join("tree\\Übung\\b"), "b").unwrap();
    fs::write(source.path().join("tree\\empty"), "").unwrap();

    fs::copy(source.path().join("a.bin"), setup.at("a.bin")).unwrap();
    assert_eq!(fs::read(setup.at("a.bin")).unwrap(), content);
    setup.arrives("/a.bin", &content);

    let from = source.path().join("tree");
    let (from, to) = (from.display(), setup.at("tree"));
    // Everything below 8 is a success to it.
    assert!(cmd(&format!(
        "robocopy \"{from}\" {} /e /njh /njs /nfl /ndl & if errorlevel 8 exit 1 & exit 0",
        to.display()
    )));
    setup.arrives("/tree/Übung/b", b"b");
    setup.arrives("/tree/empty", b"");

    fs::write(setup.at("EXISTING"), "short").unwrap();
    setup.arrives("/existing", b"short");
    let mut log = OpenOptions::new().append(true).open(setup.at("log")).unwrap();
    log.write_all(b"two\n").unwrap();
    drop(log);
    setup.arrives("/log", b"one\ntwo\n");
    let mut file = OpenOptions::new().write(true).open(setup.at("log")).unwrap();
    file.write_all(b"ONE").unwrap();
    file.set_len(5).unwrap();
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_234_567_890);
    file.set_modified(time).unwrap();
    drop(file);
    setup.arrives("/log", b"ONE\nt");
    setup.settles();
    assert_eq!(fs::metadata(setup.at("log")).unwrap().modified().unwrap(), time);
    assert!(!setup.server.has("/EXISTING"));
}

#[test]
fn things_can_be_renamed() {
    let setup = setup(|server| {
        server.add_folder("/folder");
        server.add("/folder/a", "a");
        server.add("/folder/b", "b");
        server.add("/c", "c");
        server.add("/README", "upper");
        server.add("/readme", "lower");
    });
    let rename = |from: &str, to: &str| fs::rename(setup.at(from), setup.at(to));
    rename("folder\\a", "folder\\A").unwrap();
    assert_eq!(names(&setup.at("folder")), ["A", "b"]);
    rename("folder", "Folder 2").unwrap();
    assert_eq!(fs::read(setup.at("folder 2\\a")).unwrap(), b"a");
    rename("Folder 2\\A", "moved").unwrap();
    // This one replaces, unlike the one in Explorer.
    rename("moved", "C").unwrap();
    assert_eq!(setup.server.content("/c").unwrap(), b"a");
    assert!(!cmd(&format!(
        "move /-y {} {} <nul >nul 2>nul",
        setup.at("c").display(),
        setup.at("Folder 2\\b").display()
    )));
    assert_eq!(setup.server.names(), ["/Folder 2", "/Folder 2/b", "/README", "/c", "/readme"]);

    // Case-only rename must not overwrite a colliding sibling on the server.
    assert!(move_no_replace(&setup.at("README"), &setup.at("readme")).is_err());
    assert!(rename("README", "readme").is_err());
    assert_eq!(setup.server.content("/README").unwrap(), b"upper");
    assert_eq!(setup.server.content("/readme").unwrap(), b"lower");
    assert_eq!(fs::read(setup.at("README")).unwrap(), b"upper");
    assert_eq!(fs::read(setup.at("\u{f072}eadme")).unwrap(), b"lower");

    // This is how editors save.
    fs::write(setup.at("c.tmp"), "new").unwrap();
    rename("c.tmp", "c").unwrap();
    assert_eq!(fs::read(setup.at("c")).unwrap(), b"new");
    setup.arrives("/c", b"new");
    setup.settles();
    assert_eq!(setup.server.names(), ["/Folder 2", "/Folder 2/b", "/README", "/c", "/readme"]);
}

#[test]
fn things_can_be_deleted() {
    let setup = setup(|server| {
        server.add_folder("/folder");
        server.add_folder("/folder/inner");
        server.add("/folder/inner/a", "a");
        server.add("/b", "b");
        server.add("/c", "c");
        server.add("/precious", "p");
        server.guard("/precious");
    });
    fs::remove_file(setup.at("b")).unwrap();
    assert!(!setup.server.has("/b") && !setup.at("b").exists());
    let error = fs::remove_dir(setup.at("folder")).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::DirectoryNotEmpty);
    fs::remove_dir_all(setup.at("folder")).unwrap();
    assert!(!setup.server.has("/folder"));

    // Deletion is deferred to cleanup, so clearing the disposition before closing keeps the file.
    {
        let handle = OpenOptions::new().read(true).access_mode(DELETE).open(setup.at("c")).unwrap();
        set_delete(&handle, true).unwrap();
        set_delete(&handle, false).unwrap();
    }
    assert_eq!(fs::read(setup.at("c")).unwrap(), b"c");
    assert_eq!(setup.server.content("/c").unwrap(), b"c");

    // Server refusal at cleanup leaves the original file intact and readable.
    let _ = fs::remove_file(setup.at("precious"));
    assert_eq!(fs::read(setup.at("precious")).unwrap(), b"p");
    assert_eq!(setup.server.content("/precious").unwrap(), b"p");

    // Whoever still has it open can go on.
    let mut open = File::open(setup.at("c")).unwrap();
    fs::remove_file(setup.at("c")).unwrap();
    let mut content = String::new();
    open.read_to_string(&mut content).unwrap();
    assert_eq!(content, "c");
    drop(open);
    until("it is gone", || !setup.server.has("/c"));
    assert_eq!(setup.server.names(), ["/precious"]);

    // Something that was never there for long.
    fs::write(setup.at("new"), "x").unwrap();
    fs::remove_file(setup.at("new")).unwrap();
    let options = OpenOptions::new().write(true).create(true).custom_flags(0x0400_0000).clone();
    let mut temporary = options.open(setup.at("temporary")).unwrap();
    temporary.write_all(b"x").unwrap();
    drop(temporary);
    assert_eq!(names(&setup.root), ["precious"]);
    setup.settles();
    assert_eq!(setup.server.names(), ["/precious"]);
}

#[test]
fn links_lead_somewhere_but_are_deleted_by_themselves() {
    let setup = setup(|server| {
        server.add_folder("/target");
        server.add("/target/file", "content");
        for folder in ["/one", "/two"] {
            server.add_folder(folder);
            server.add_link(format!("{folder}/to folder").as_str(), "/target");
            server.add_link(format!("{folder}/to file").as_str(), "/target/file");
            server.add_link(format!("{folder}/to nothing").as_str(), "/nowhere");
        }
    });
    let one = setup.at("one");
    assert_eq!(names(&one), ["to file", "to folder", "to nothing"]);
    assert_eq!(names(&one.join("to folder")), ["file"]);
    assert_eq!(fs::read(one.join("to folder\\file")).unwrap(), b"content");
    assert_eq!(fs::read(one.join("to file")).unwrap(), b"content");
    assert_eq!(fs::metadata(one.join("to file")).unwrap().file_size(), 7);
    assert_eq!(File::open(one.join("to nothing")).unwrap_err().kind(), ErrorKind::NotFound);
    let kind = |name: &str| fs::symlink_metadata(one.join(name)).unwrap().file_type();
    assert!(kind("to folder").is_symlink_dir() && kind("to file").is_symlink_file());
    assert_eq!(fs::read_link(one.join("to file")).unwrap(), Path::new("..\\target\\file"));

    // Writing goes where the link leads.
    fs::write(one.join("to file"), "changed").unwrap();
    setup.arrives("/target/file", b"changed");
    setup.settles();

    fs::remove_dir_all(&one).unwrap();
    assert!(cmd(&format!("rd /s /q {}", setup.at("two").display())));
    assert!(!setup.at("two").exists());
    assert_eq!(setup.server.names(), ["/target", "/target/file"]);
}

#[test]
fn links_point_to_the_right_case_variant() {
    let setup = setup(|server| {
        server.add_folder("/Dir");
        server.add("/Dir/README", "upper dir upper file");
        server.add_folder("/dir");
        server.add("/dir/README", "lower dir upper file");
        server.add("/dir/readme", "lower dir lower file");
        server.add_folder("/links");
        server.add_link("/links/to-lower-file", "/dir/readme");
        server.add_link("/links/to-lower-dir", "/dir");
    });
    let links = setup.at("links");
    assert_eq!(
        fs::read_link(links.join("to-lower-file")).unwrap(),
        Path::new("..\\\u{f064}ir\\\u{f072}eadme")
    );
    assert_eq!(fs::read_link(links.join("to-lower-dir")).unwrap(), Path::new("..\\\u{f064}ir"));
    assert_eq!(fs::read(links.join("to-lower-file")).unwrap(), b"lower dir lower file");
    assert_eq!(fs::read(links.join("to-lower-dir\\\u{f072}eadme")).unwrap(), b"lower dir lower file");
}

#[test]
fn removing_a_directory_symlink_preserves_pending_writes() {
    let pace = Pace { closed: Duration::from_secs(1), ..PACE };
    let setup = setup_with_pace(pace, |server| {
        server.add_folder("/target");
        server.add("/target/existing", "old");
        server.add_link("/link", "/target");
    });
    fs::write(setup.at("link\\new"), "created").unwrap();
    fs::write(setup.at("link\\existing"), "edited").unwrap();
    assert!(!setup.server.has("/target/new"), "upload has not started yet");
    assert_eq!(setup.server.content("/target/existing").unwrap(), b"old");

    fs::remove_dir(setup.at("link")).unwrap();
    assert!(!setup.server.has("/link"));
    setup.arrives("/target/new", b"created");
    setup.arrives("/target/existing", b"edited");
    setup.settles();
    assert_eq!(fs::read(setup.at("target\\new")).unwrap(), b"created");
    assert_eq!(fs::read(setup.at("target\\existing")).unwrap(), b"edited");
}

#[test]
fn what_windows_keeps_for_itself_stays_here() {
    let setup = setup(|server| server.add("/a", "a"));
    fs::write(setup.at("Desktop.ini"), "[x]").unwrap();
    fs::create_dir(setup.at("folder")).unwrap();
    fs::write(setup.at("folder\\Thumbs.db"), "x").unwrap();
    assert_eq!(fs::read(setup.at("desktop.ini")).unwrap(), b"[x]");
    assert!(fs::create_dir(setup.at("$RECYCLE.BIN")).is_err());
    fs::write(setup.at("b"), "b").unwrap();
    setup.arrives("/b", b"b");
    std::thread::sleep(PACE.empty * 2);
    assert_eq!(setup.server.names(), ["/a", "/b", "/folder"]);
    fs::remove_dir_all(setup.at("folder")).unwrap();
    assert!(!setup.server.has("/folder"));
}

#[test]
fn slow_servers_are_only_slow() {
    let content = noise(300_000);
    let setup = setup(|server| server.add("/a", &content));
    // Longer than one question may take.
    setup.server.slow_down(Duration::from_secs(5));
    fs::create_dir(setup.at("folder")).unwrap();
    assert_eq!(fs::read(setup.at("a")).unwrap(), content);
    fs::remove_dir(setup.at("folder")).unwrap();
    assert_eq!(setup.server.names(), ["/a"]);
}

#[test]
fn is_only_taken_away_when_nobody_uses_it() {
    let mut setup = setup(|server| server.add("/a", "a"));
    let mut open = OpenOptions::new().append(true).open(setup.at("a")).unwrap();
    open.write_all(b"b").unwrap();
    assert!(wait(setup.drive.unmount(false)).is_err());
    assert_eq!(setup.drive.mounted().map(PathBuf::from), Some(setup.root.clone()));
    wait(setup.drive.unmount(true)).unwrap();
    assert!(!setup.root.exists() && setup.drive.mounted().is_none());
    drop(open);
    setup.arrives("/a", b"ab");

    // What was not uploaded goes on the next time, and with the same letter.
    let letter = setup.root.to_str().unwrap().chars().next();
    let root = wait(setup.drive.mount("Test", letter)).unwrap();
    fs::write(Path::new(&root).join("c"), "c").unwrap();
    setup.server.guard("/c");
    wait(setup.drive.unmount(false)).unwrap();
    setup.drive.close();
    let left = fs::read_dir(setup.storage.path()).unwrap().map(|file| file.unwrap().path());
    let left: Vec<_> = left.filter(|file| file.extension().is_some_and(|e| e == "data")).collect();
    assert_eq!(left.len(), 1, "a copy of what the server has: {left:?}");
    setup.drive = start(&setup.client, setup.storage.path(), PACE);
    assert_eq!(setup.drive.report().files.len(), 1);
}

#[test]
fn two_servers_may_have_the_same_name() {
    let (one, two) = (setup(|_| {}), setup(|_| {}));
    assert_ne!(one.root, two.root);
    fs::write(two.at("a"), "a").unwrap();
    two.arrives("/a", b"a");
    assert!(names(&one.root).is_empty());
}

/// Windows would do so for several seconds, each time that Explorer wants to know about the network.
#[test]
fn nobody_looks_for_it_in_the_network() {
    let setup = setup(|server| server.add("/a", "a"));
    wait(setup.drive.unmount(true)).unwrap();
    // It remembers the names that it has seen before.
    let title = format!("Test {}", std::process::id());
    wait(setup.drive.mount(&title, None)).unwrap();
    let start = Instant::now();
    assert_eq!(fs::read(format!("\\\\Starport.~\\{title}\\a")).unwrap(), b"a");
    assert!(start.elapsed() < Duration::from_secs(1), "{:?}", start.elapsed());
}

/// Otherwise, SmartScreen and Office would trust whatever is on a server.
#[test]
fn files_count_as_from_the_internet() {
    let setup = setup(|server| server.add("/a.exe", "a"));
    wait(setup.drive.unmount(true)).unwrap();
    // The other tests have drives as well, and this one has to be known by its name.
    let title = format!("Zone {}", std::process::id());
    let root = PathBuf::from(wait(setup.drive.mount(&title, None)).unwrap());
    for path in [root.join("a.exe"), format!("\\\\Starport.~\\{title}\\a.exe").into()] {
        assert!(path.exists(), "{path:?}");
        let script = format!(
            "[Security.Policy.Zone]::CreateFromUrl('{}').SecurityZone.ToString()",
            path.display()
        );
        let output = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "Internet", "{path:?}");
    }
}

#[test]
fn locking_a_vault_also_hides_what_was_seen_before() {
    let setup = setup(|_| {});
    let session = setup.client.session().clone();
    let folder = RemotePath::from("/vault");
    let contents = vault::contents_of(&folder);
    let password = || Secret::new("wonderland".into());
    let source = setup.storage.path().join("source");
    fs::write(&source, noise(300_000)).unwrap();
    wait(async {
        session.create_vault(&folder, password()).await.unwrap();
        upload(&session, &source, &contents.join("file"), Expect::Absent, |_| {}).await.unwrap();
        setup.client.changed(&"/".into());
    });
    let within = setup.at("vault").join(vault::DECRYPTED);
    until("the vault is there", || within.is_dir());
    assert_eq!(names(&within), ["file"]);
    let mut open = File::open(within.join("file")).unwrap();
    let mut data = Vec::new();
    open.read_to_end(&mut data).unwrap();
    assert!(data == noise(300_000));

    // Long before anything of it is out of date.
    setup.client.lock_vault(&folder);
    assert!(fs::read_dir(&within).and_then(Iterator::collect::<Result<Vec<_>, _>>).is_err());
    assert!(fs::read(within.join("file")).is_err());
    open.seek(SeekFrom::Start(0)).unwrap();
    assert!(open.read(&mut [0; 1000]).is_err());

    assert!(wait(session.unlock(&folder, password())).unwrap());
    assert!(fs::read(within.join("file")).unwrap() == noise(300_000));
}
