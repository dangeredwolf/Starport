//! WinSCP and FileZilla, with the settings that they come with.

use std::{
    env,
    fmt::Write,
    fs,
    io::{self, Error},
    path::{Path, PathBuf},
};

use tokio::process::Command;

use crate::{
    common::{Sshd, names, remote, slashed},
    files::Direction,
};

const FILEZILLA_SCRIPT: &str = include_str!("filezilla.ps1");

/// Neither installer adds its folder to PATH.
pub fn find(program: &str) -> Option<PathBuf> {
    let folder = if program == "filezilla" { "FileZilla FTP Client" } else { "WinSCP" };
    // WinSCP.exe has no console.
    let file = if program == "filezilla" { "filezilla.exe" } else { "WinSCP.com" };
    let installed = [("ProgramFiles", ""), ("ProgramFiles(x86)", ""), ("LOCALAPPDATA", "Programs")];
    env::split_paths(&env::var_os("PATH").unwrap_or_default())
        .chain(installed.iter().filter_map(|(variable, below)| {
            Some(Path::new(&env::var_os(variable)?).join(below).join(folder))
        }))
        .map(|dir| dir.join(file))
        .find(|path| path.is_file())
}

fn found(program: &str) -> io::Result<PathBuf> {
    find(program).ok_or_else(|| Error::other(format!("{program} is not installed")))
}

fn user() -> io::Result<String> {
    env::var("USERNAME").map_err(Error::other)
}

/// WinSCP only takes keys in the format of PuTTY.
pub fn prepare_winscp(server: &Sshd) -> io::Result<()> {
    let root = server.root();
    let output = std::process::Command::new(found("winscp")?)
        .arg("/keygen")
        .arg(root.join("key"))
        .arg(format!("/output={}", root.join("key.ppk").display()))
        .arg("/changepassphrase=")
        .stdin(std::process::Stdio::null())
        .output()?;
    if !root.join("key.ppk").is_file() {
        return Err(Error::other(String::from_utf8_lossy(&output.stdout).into_owned()));
    }
    Ok(())
}

pub fn winscp(
    server: &Sshd,
    port: u16,
    direction: Direction,
    source: &Path,
    dest: &Path,
) -> io::Result<Command> {
    let root = server.root();
    let fingerprint = std::process::Command::new(Sshd::tool("ssh-keygen"))
        .arg("-lf")
        .arg(root.join("host.pub"))
        .output()?;
    let fingerprint = String::from_utf8_lossy(&fingerprint.stdout);
    let fingerprint = fingerprint
        .split_whitespace()
        .find_map(|word| word.strip_prefix("SHA256:"))
        .ok_or_else(|| Error::other("no fingerprint"))?;
    let transfer = match direction {
        Direction::Upload => format!("put \"{}\" \"{}\"", source.display(), remote(dest)),
        Direction::Download => format!("get \"{}\" \"{}\"", remote(source), dest.display()),
    };
    let script = root.join("winscp.txt");
    fs::write(
        &script,
        format!(
            "option batch abort\noption confirm off\n\
             open sftp://{}@127.0.0.1:{port}/ -hostkey=\"ssh-ed25519 255 {fingerprint}\" \
             -privatekey=\"{}\"\n{transfer}\nexit\n",
            user()?,
            root.join("key.ppk").display(),
        ),
    )?;
    let mut command = Command::new(found("winscp")?);
    command.arg("/ini=nul").arg(format!("/script={}", script.display()));
    Ok(command)
}

fn copy(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for name in names(from) {
        let (from, to) = (from.join(&name), to.join(&name));
        if from.is_dir() { copy(&from, &to)? } else { fs::copy(from, to).map(drop)? }
    }
    Ok(())
}

fn xml(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;")
}

/// It looks for the folder with its settings in a file beside the program. A copy keeps it away
/// from the user's settings.
pub fn prepare_filezilla(server: &Sshd) -> io::Result<()> {
    let root = server.root();
    let program = root.join("filezilla");
    copy(found("filezilla")?.parent().unwrap(), &program)?;
    fs::write(root.join("filezilla.ps1"), FILEZILLA_SCRIPT)?;
    fs::write(
        program.join("fzdefaults.xml"),
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<FileZilla3><Settings>\
             <Setting name=\"Config Location\">{}</Setting>\
             <Setting name=\"Disable update check\">1</Setting></Settings></FileZilla3>\n",
            xml(&slashed(&root.join("filezilla-settings"))),
        ),
    )
}

/// Each file with its size and the folder that it is in, relative to `root`.
fn walk(root: &Path, below: &Path, files: &mut Vec<(PathBuf, String, u64)>) -> io::Result<()> {
    for name in names(&root.join(below)) {
        let path = root.join(below).join(&name);
        if path.is_dir() {
            walk(root, &below.join(name), files)?;
        } else {
            files.push((below.to_owned(), name, path.metadata()?.len()));
        }
    }
    Ok(())
}

fn sql(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// How FileZilla stores a folder on a server: the kind of path, the length of a prefix, and then
/// each part with its length.
fn stored(path: &Path) -> String {
    let mut stored = "1 0".to_string();
    let path = slashed(path);
    for part in path.split('/').filter(|part| !part.is_empty()) {
        write!(stored, " {} {part}", part.encode_utf16().count()).unwrap();
    }
    stored
}

/// It has no command line for transfers, so they are in its queue when it starts. It closes once
/// that is empty. It is spared from listing the folders to download.
pub fn filezilla(
    server: &Sshd,
    port: u16,
    direction: Direction,
    source: &Path,
    dest: &Path,
) -> io::Result<Command> {
    let root = server.root();
    let settings = root.join("filezilla-settings");
    if settings.exists() {
        fs::remove_dir_all(&settings)?;
    }
    fs::create_dir(&settings)?;
    fs::write(
        settings.join("filezilla.xml"),
        // It would greet the user after an update.
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<FileZilla3 platform=\"windows\"><Settings>\
         <Setting name=\"Greeting version\">999.0.0</Setting>\
         <Setting name=\"Queue completion action\">3</Setting></Settings></FileZilla3>\n",
    )?;
    let key = fs::read_to_string(root.join("host.pub"))?;
    fs::write(
        settings.join("hostkeys.xml"),
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<FileZilla3 platform=\"windows\">\
             <Server Host=\"127.0.0.1\" Port=\"{port}\"><Hostkey>{}</Hostkey></Server></FileZilla3>\n",
            key.split_whitespace().nth(1).unwrap(),
        ),
    )?;

    // As FileZilla 3.72 creates it. Later versions know how to upgrade it.
    let mut statements = format!(
        "BEGIN; PRAGMA user_version = 9;
        CREATE TABLE servers (id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL, host TEXT NOT NULL, port INTEGER, user TEXT, password TEXT, account TEXT, keyfile TEXT, protocol INTEGER, type INTEGER, logontype INTEGER, timezone_offset INTEGER, max_connections INTEGER, encoding TEXT, bypass_proxy INTEGER, post_login_commands TEXT, name TEXT, parameters TEXT, site_path TEXT DEFAULT NULL);
        CREATE TABLE files (id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL, server INTEGER NOT NULL, source_file TEXT, target_file TEXT, local_path INTEGER, remote_path INTEGER, size INTEGER, error_count INTEGER, priority INTEGER, flags INTEGER, default_exists_action INTEGER, extra_flags TEXT, persistent_state BLOB);
        CREATE INDEX server_index ON files (server);
        CREATE TABLE local_paths (id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL, path TEXT NOT NULL);
        CREATE TABLE remote_paths (id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL, path TEXT NOT NULL);
        INSERT INTO servers (id, host, port, user, keyfile, protocol, type, logontype, timezone_offset, max_connections, encoding, bypass_proxy)
        VALUES (1, '127.0.0.1', {port}, {}, {}, 1, 0, 5, 0, 0, 'Auto', 0);\n",
        sql(&user()?),
        sql(&root.join("key").display().to_string()),
    );
    let mut files = Vec::new();
    if source.is_dir() {
        walk(source, Path::new(""), &mut files)?;
    } else {
        let name = source.file_name().unwrap().to_str().unwrap().to_owned();
        files.push((PathBuf::new(), name, source.metadata()?.len()));
    }
    let (from, to) = if source.is_dir() {
        (source, dest)
    } else {
        (source.parent().unwrap(), dest.parent().unwrap())
    };
    let (local, on_server, flags) = match direction {
        Direction::Upload => (from, to, 0),
        Direction::Download => (to, from, 16),
    };
    let mut folders = Vec::new();
    for (folder, name, size) in files {
        let id = folders.iter().position(|known| *known == folder).unwrap_or_else(|| {
            let local = local.components().chain(folder.components()).collect::<PathBuf>();
            let on_server = on_server.components().chain(folder.components()).collect::<PathBuf>();
            let id = folders.len() + 1;
            writeln!(
                statements,
                "INSERT INTO local_paths VALUES ({id}, {}); INSERT INTO remote_paths VALUES ({id}, {});",
                sql(&format!("{}\\", local.display())),
                sql(&stored(&on_server)),
            )
            .unwrap();
            folders.push(folder);
            id - 1
        }) + 1;
        writeln!(
            statements,
            "INSERT INTO files (server, source_file, target_file, local_path, remote_path, size, error_count, priority, flags, default_exists_action) VALUES (1, {0}, {0}, {id}, {id}, {size}, 0, 2, {flags}, 0);",
            sql(&name),
        )
        .unwrap();
    }
    statements.push_str("COMMIT;");
    fs::write(root.join("filezilla.sql"), statements)?;

    let mut command = Command::new("powershell");
    command
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(root.join("filezilla.ps1"))
        .arg(root.join("filezilla/filezilla.exe"))
        .arg(settings.join("queue.sqlite3"))
        .arg(root.join("filezilla.sql"));
    Ok(command)
}
