//! `starport sync`

use std::{
    io::{IsTerminal, Write},
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use starport_core::{Error, ErrorKind, Result, Site};
use starport_sync::{
    Action, Conflicts, End, Memory, Meter, Mode, Options, Plan, Reading, Reason, Step, Why, apply,
    compare, local_identity,
};

use crate::{answer, invalid, parse_location, report};

#[derive(clap::Args)]
pub struct Arguments {
    /// A folder on this computer, or a location on a server
    pub first: String,
    /// The other one
    pub second: String,
    /// Make SECOND the same as FIRST. Whatever only SECOND has is deleted
    #[arg(long, conflicts_with = "update")]
    mirror: bool,
    /// Send what is new or newer in FIRST to SECOND, and delete nothing
    #[arg(long)]
    update: bool,
    /// What to do with files that were changed on both sides
    #[arg(long, value_enum, default_value_t = Rule::Skip)]
    conflicts: Rule,
    /// Leave these alone, like `*.log`, `cache/`, or `build/*.o`. Can be repeated
    #[arg(long, value_name = "PATTERN")]
    exclude: Vec<String>,
    /// Take files of the same size for the same, instead of reading them if nothing else tells
    #[arg(long)]
    size_only: bool,
    /// Only show what would happen
    #[arg(long, short = 'n')]
    dry_run: bool,
    /// Do not ask
    #[arg(long, short = 'y')]
    yes: bool,
    /// With --yes, go ahead even if all files on one side would be deleted, or most of them
    #[arg(long, requires = "yes")]
    delete_many: bool,
    /// Where to keep track of what both sides had the last time
    #[arg(long, value_name = "FILE")]
    state: Option<PathBuf>,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum Rule {
    /// Report them, and touch neither
    Skip,
    /// Keep the newer one, if the dates tell
    Newer,
    First,
    Second,
}

pub fn is_remote(place: &str) -> bool {
    place.contains("://")
}

pub fn local(place: &str) -> Result<PathBuf> {
    absolute(Path::new(place))
}

fn absolute(path: &Path) -> Result<PathBuf> {
    std::path::absolute(path)
        .map_err(|error| Error::new(ErrorKind::LocalIo, format!("{}: {error}", path.display())))
}

impl Arguments {
    /// Whether only one server is involved, so that there is no question whose password it is.
    pub fn is_one_server(&self) -> Result<bool> {
        Ok(match [&self.first, &self.second].map(|place| is_remote(place)) {
            [true, true] => {
                parse_location(&self.first)?.is_same_server(&parse_location(&self.second)?)
            }
            _ => true,
        })
    }

    fn mode(&self) -> Mode {
        let to = End::Second;
        match (self.mirror, self.update) {
            (true, _) => Mode::Mirror { to },
            (_, true) => Mode::Update { to },
            _ => Mode::Both,
        }
    }
}

/// What tells a folder apart from any other, wherever that is.
fn name(place: &str, site: &Site, jump: Option<&str>) -> Result<String> {
    let path = match site {
        Site::Here(path) => return Ok(local_identity(path)),
        Site::There(_, path) => path,
    };
    let server = parse_location(place)?;
    let (host, path) = (server.host.to_lowercase(), path.as_bytes().escape_ascii().to_string());
    // The same address may be another computer behind the jump host. With quotes around each of them, no part
    // can be taken for another.
    Ok(format!("{} {:?} {host:?} {:?} {jump:?} {path:?}", server.scheme, server.user, server.port))
}

/// Without links and `..`, as far as it exists, so that it can be compared with others.
fn resolved(path: &Path) -> PathBuf {
    let mut resolved = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            part => resolved.push(part),
        }
        // The letter of a drive alone would stand for the folder that is current there.
        if let (Component::Normal(_), Ok(real)) = (part, resolved.canonicalize()) {
            resolved = real;
        }
    }
    resolved
}

fn state_file() -> Result<PathBuf> {
    let folder = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    let found = folder("STARPORT_SETTINGS").or_else(|| {
        if cfg!(windows) {
            Some(folder("LOCALAPPDATA")?.join("Starport"))
        } else if cfg!(target_os = "macos") {
            Some(folder("HOME")?.join("Library/Application Support/Starport"))
        } else {
            let data = folder("XDG_DATA_HOME").filter(|path| path.is_absolute());
            Some(data.or_else(|| Some(folder("HOME")?.join(".local/share")))?.join("starport"))
        }
    });
    let folder = found.ok_or_else(|| invalid("say where to keep track of files with --state"))?;
    Ok(folder.join("Syncs.db"))
}

pub async fn run(arguments: Arguments, sites: [Site; 2], jump: Option<&str>) -> Result<()> {
    let is_asking = !arguments.yes && !arguments.dry_run;
    if is_asking && !(std::io::stdin().is_terminal() && std::io::stderr().is_terminal()) {
        return Err(invalid("there is nobody to ask. Use --yes, or --dry-run to only have a look"));
    }
    let names =
        [name(&arguments.first, &sites[0], jump)?, name(&arguments.second, &sites[1], jump)?];
    let state = arguments.state.clone().map_or_else(state_file, Ok)?;
    for site in &sites {
        // Or else keeping track in there would create it, and it would seem to be empty.
        if let Site::Here(folder) = site
            && !folder.exists()
            && resolved(&absolute(&state)?).starts_with(resolved(folder))
        {
            return Err(Error::new(ErrorKind::NotFound, format!("{site}: no such folder")));
        }
    }
    let pair = Memory::open(&state)?.pair(&names[0], &names[1]);
    let options = Options {
        mode: arguments.mode(),
        conflicts: match arguments.conflicts {
            Rule::Skip => Conflicts::Leave,
            Rule::Newer => Conflicts::KeepNewer,
            Rule::First => Conflicts::Keep(End::First),
            Rule::Second => Conflicts::Keep(End::Second),
        },
        excludes: arguments.exclude.clone(),
        trusts_size: arguments.size_only,
    };

    let meter = Arc::new(Meter::default());
    let plan = shown(&meter, compared, compare(sites.clone(), &pair, &options, &meter)).await?;
    for (end, site) in [End::First, End::Second].into_iter().zip(&sites) {
        if plan.is_missing(end) {
            println!("{} create {}", arrow(end), crate::visible(site));
        }
    }
    for step in plan.steps() {
        println!("{}", crate::visible(described(step)));
    }
    for note in &plan.notes {
        let name = note.name();
        eprintln!("left alone: {}: {}", crate::visible(name), crate::visible(explained(&note.why)));
    }
    println!("{}", summary(&plan));
    if arguments.dry_run {
        return unresolved(&plan);
    }
    let is_drastic = plan
        .is_drastic()
        .map(|end| format!("this deletes all files in {}, or most of them", plan.site(end)));
    if arguments.yes {
        if let Some(warning) = is_drastic.filter(|_| !arguments.delete_many) {
            return Err(invalid(format!("{warning}. If that is right, add --delete-many")));
        }
    } else if !plan.is_empty() {
        if let Some(warning) = is_drastic {
            eprintln!("Careful: {}.", crate::visible(warning));
        }
        eprint!("Go ahead? [y]es, [N]o: ");
        if !matches!(answer().await.as_str(), "y" | "yes") {
            return Err(crate::cancelled());
        }
    }

    // Even if there is nothing to do, there may be something to remember.
    let meter = Meter::default();
    let done = shown(&meter, sent, apply(&plan, &pair, &meter)).await?;
    if !plan.is_empty() {
        println!(
            "copied {} files, created {} folders, deleted {} files and folders",
            done.copied, done.created, done.removed
        );
    }
    report(&done.problems)?;
    unresolved(&plan)
}

/// Fails if both sides are not the same even once everything was done, except for what is never synchronized.
fn unresolved(plan: &Plan) -> Result<()> {
    let is_fine = |why: &Why| matches!(why, Why::Link | Why::NotAFile | Why::Own);
    let left = plan.notes.iter().filter(|note| !is_fine(&note.why)).count();
    match (plan.conflicts(), left) {
        (0, 0) => Ok(()),
        (0, count) => Err(Error::new(ErrorKind::Server, format!("{count} had to be left alone"))),
        (count, _) => {
            let message = format!("{count} files were changed on both sides. See --conflicts");
            Err(Error::new(ErrorKind::RemoteChanged, message))
        }
    }
}

fn arrow(to: End) -> &'static str {
    if to == End::Second { "->" } else { "<-" }
}

fn described(step: &Step) -> String {
    let slash = if step.is_folder { "/" } else { "" };
    let (sign, what) = match step.action {
        Action::MakeFolder { on } => (arrow(on), "create"),
        Action::Copy { to } if step.version(to).is_some() => (arrow(to), "replace"),
        Action::Copy { to } => (arrow(to), "copy"),
        Action::Remove { from } => (arrow(from), "delete"),
        Action::Conflict => ("??", "changed on both sides"),
    };
    let why = match step.reason {
        Reason::ReplacesNewer => " (replaces one that is newer, or was changed as well)",
        Reason::ChangedAndDeleted => " (was deleted there, but has changed since)",
        _ => "",
    };
    format!("{sign} {what} {}{slash}{why}", step.name())
}

fn explained(why: &Why) -> String {
    match why {
        Why::Unreadable(error) => error.to_string(),
        Why::Link => "a link".into(),
        Why::NotAFile => "neither a file nor a folder".into(),
        Why::SameName => "there are several by that name".into(),
        Why::Unseen => "seems to lead back to a folder that it is in".into(),
        Why::OtherKind => "a file on one side, and a folder on the other".into(),
        Why::ImpossibleName => "this computer does not allow such a name".into(),
        Why::Own => "this is where Starport keeps track of what both sides had".into(),
    }
}

fn summary(plan: &Plan) -> String {
    let mut said = Vec::new();
    for (end, name) in [(End::Second, "second"), (End::First, "first")] {
        let ((files, bytes), removed) = (plan.copies(end), plan.removals(end));
        if files > 0 {
            said.push(format!("{files} files ({} KiB) to the {name}", bytes.div_ceil(1024)));
        }
        if plan.folders(end) > 0 {
            said.push(format!("{} new folders in the {name}", plan.folders(end)));
        }
        if removed > 0 {
            said.push(format!("{removed} deleted from the {name}"));
        }
    }
    if plan.conflicts() > 0 {
        said.push(format!("{} changed on both sides", plan.conflicts()));
    }
    said.push(format!("{} are the same already", plan.same));
    said.join(", ")
}

fn compared(now: &Reading) -> String {
    match now.is_reading {
        true => format!("comparing {}/{} files", now.files_done, now.files),
        false => format!("found {}", now.found),
    }
}

fn sent(now: &Reading) -> String {
    let (done, all) = (now.bytes_done / 1024, now.bytes / 1024);
    format!("{}/{} files, {done}/{all} KiB", now.files_done, now.files)
}

/// Shows progress while `work` runs.
async fn shown<T>(
    meter: &Meter,
    say: fn(&Reading) -> String,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    let is_visible = std::io::stderr().is_terminal();
    let show = async {
        loop {
            tokio::time::sleep(Duration::from_millis(100)).await;
            eprint!("\r\x1b[K{}", say(&meter.read()));
            let _ = std::io::stderr().flush();
        }
    };
    let result = tokio::select! {
        result = work => result,
        () = show, if is_visible => unreachable!(),
    };
    if is_visible {
        eprint!("\r\x1b[K");
    }
    result
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    fn parsed(arguments: &[&str]) -> std::result::Result<Arguments, clap::Error> {
        let all = [&["starport", "sync"], arguments].concat();
        match crate::Arguments::try_parse_from(all)?.command {
            crate::Command::Sync(arguments) => Ok(arguments),
            _ => unreachable!(),
        }
    }

    #[test]
    fn the_second_one_changes_if_only_one_does() {
        let mode = |arguments: &[&str]| parsed(arguments).unwrap().mode();
        assert_eq!(mode(&["a", "sftp://host/b"]), Mode::Both);
        assert_eq!(mode(&["a", "sftp://host/b", "--mirror"]), Mode::Mirror { to: End::Second });
        assert_eq!(mode(&["a", "sftp://host/b", "--update"]), Mode::Update { to: End::Second });
        assert!(parsed(&["a", "sftp://host/b", "--update", "--mirror"]).is_err());
        assert!(parsed(&["a", "sftp://host/b", "--delete-many"]).is_err());
    }

    #[test]
    fn servers_are_told_apart() {
        let through = |place: &str, folder: &str, jump| {
            let connector = starport_core::ftp::FtpConnector::new(
                starport_core::ftp::FtpTarget {
                    host: "localhost".into(),
                    port: None,
                    user: None,
                    security: starport_core::ftp::Security::None,
                },
                std::sync::Arc::new(crate::Terminal::default()),
            );
            let session = starport_core::Session::new(connector.unwrap(), 1);
            super::name(place, &Site::There(session, folder.into()), jump).unwrap()
        };
        let name = |place: &str| through(place, "/data", None);
        assert_ne!(name("sftp://[2001:db8::1]:2222/data"), name("sftp://[2001:db8::1:2222]/data"));
        assert_eq!(name("sftp://HOST/data"), name("sftp://host/data"));
        let place = "sftp://host/data";
        let inside = through(place, "/data", Some("bastion"));
        assert_ne!(inside, through(place, "/data", None));
        assert_ne!(inside, through(place, "/data through bastion", None));
        assert_ne!(inside, through(place, "/data", Some("other")));
    }

    #[test]
    fn paths_are_resolved_as_far_as_they_exist() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        std::fs::create_dir(base.join("pad")).unwrap();
        let missing = base.join("missing/inner");
        assert_eq!(resolved(&base.join("pad/../missing/./inner")), missing);
        assert_eq!(resolved(&base.join("missing/other/../inner")), missing);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&base, base.join("pad/link")).unwrap();
            assert_eq!(resolved(&base.join("pad/link/missing/inner")), missing);
        }
    }

    #[test]
    fn two_servers_do_not_share_a_password() {
        let is_one = |first, second| parsed(&[first, second]).unwrap().is_one_server();
        assert!(is_one("a", "sftp://me@host/b").unwrap());
        assert!(is_one("sftp://me@host/a", "sftp://me@host/b").unwrap());
        assert!(!is_one("sftp://me@host/a", "sftp://me@other/b").unwrap());
        assert!(is_one("sftp://me:hunter2@host/a", "sftp://me@other/b").is_err());
    }
}
