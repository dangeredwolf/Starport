use std::{
    env,
    fs::{self, File},
    io::{self, Error, Read, Seek, SeekFrom},
    num::NonZeroU32,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

use clap::{Parser, ValueEnum};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::Command,
};

use crate::{
    common::{Link, Proxy, Sshd, remote, slashed},
    files::{Direction, MIB, Workload, median, verify},
    jitter::Jitter,
};

#[path = "warm.rs"]
mod warm;

#[cfg(windows)]
use crate::windows;

#[derive(Parser)]
#[command(bin_name = "cargo bench -p starport-cli --bench transfers --")]
struct Args {
    #[arg(long, hide = true)]
    bench: bool,
    /// Clients to compare. By default, all that are installed.
    #[arg(long, value_delimiter = ',')]
    clients: Vec<Client>,
    /// A 1-byte file, a large file or a tree of 16 KiB files.
    #[arg(long, value_delimiter = ',', default_value = "tiny,large,tree")]
    workloads: Vec<Workload>,
    /// Measured rounds per workload and direction.
    #[arg(long, default_value = "3")]
    runs: NonZeroU32,
    /// Unmeasured rounds before each comparison.
    #[arg(long, default_value_t = 1)]
    warmups: u32,
    /// Size of the large file in MiB.
    #[arg(long, default_value = "256")]
    mib: NonZeroU32,
    /// Number of files in the tree.
    #[arg(long, default_value = "256")]
    files: NonZeroU32,
    /// Compare Starport downloads with browsing ready, both SSH connections ready, and on repeat.
    #[arg(long, conflicts_with_all = ["clients", "exclude_startup"])]
    warm_downloads: bool,
    /// Start timing when sshd opens the first SFTP or remote command session.
    #[arg(long)]
    exclude_startup: bool,
    /// Extra round-trip delay in milliseconds. Zero bypasses the proxy.
    #[arg(long, default_value_t = 0)]
    rtt_ms: u32,
    /// Maximum variation either side of the added RTT, in milliseconds.
    #[arg(long, default_value_t = 0)]
    jitter_ms: u32,
}

#[derive(Clone, Copy, ValueEnum, Debug, PartialEq, Eq)]
enum Client {
    Starport,
    Sftp,
    Duck,
    Rclone,
    Rsync,
    #[cfg(windows)]
    #[value(name = "winscp")]
    WinScp,
    #[cfg(windows)]
    #[value(name = "filezilla")]
    FileZilla,
}

impl Client {
    /// Where it is, unless it is not installed.
    fn find(self) -> Option<PathBuf> {
        let name = match self {
            Self::Starport => return Some(env!("CARGO_BIN_EXE_starport").into()),
            // The same version as the server.
            Self::Sftp => return Some(Sshd::tool("sftp")),
            Self::Duck => "duck",
            Self::Rclone => "rclone",
            Self::Rsync => "rsync",
            #[cfg(windows)]
            Self::WinScp => return windows::find("winscp"),
            #[cfg(windows)]
            Self::FileZilla => return windows::find("filezilla"),
        };
        env::split_paths(&env::var_os("PATH").unwrap_or_default())
            .map(|dir| dir.join(format!("{name}{}", env::consts::EXE_SUFFIX)))
            .find(|path| path.is_file())
    }

    /// Whether a script starts it, which should not count.
    fn has_script(self) -> bool {
        #[cfg(windows)]
        return self == Self::FileZilla;
        #[cfg(not(windows))]
        false
    }

    fn protocol(self) -> &'static str {
        match self {
            Self::Rsync => "rsync/ssh",
            _ => "sftp",
        }
    }

    fn command(
        self,
        server: &Sshd,
        port: u16,
        direction: Direction,
        source: &Path,
        out: &Path,
    ) -> io::Result<Command> {
        let root = server.root();
        let config = root.join("ssh_config");
        let dest = out.join(source.file_name().unwrap());
        let upload = matches!(direction, Direction::Upload);
        let mut cmd = match self {
            Self::Starport => {
                let mut cmd = Command::new(env!("CARGO_BIN_EXE_starport"));
                cmd.arg("-F").arg(config).env_remove("STARPORT_LOG");
                if upload {
                    cmd.arg("put").arg(source).arg(format!("sftp://test{}", remote(out)));
                } else {
                    cmd.arg("get").arg(format!("sftp://test{}", remote(source))).arg(&dest);
                }
                cmd
            }
            Self::Sftp => {
                let batch = root.join("batch");
                let flags = if source.is_dir() { "-R " } else { "" };
                let transfer = if upload {
                    format!("put {flags}{} {}\n", slashed(source), remote(&dest))
                } else {
                    format!("get {flags}{} {}\n", remote(source), slashed(&dest))
                };
                fs::write(&batch, transfer)?;
                let mut cmd = Command::new(Sshd::tool("sftp"));
                cmd.arg("-F").arg(config).arg("-b").arg(batch).arg("test");
                cmd
            }
            Self::Duck => {
                let file = remote(if upload { &dest } else { source });
                let slash = if source.is_dir() { "/" } else { "" };
                let url = format!("sftp://{}@127.0.0.1:{port}{file}{slash}", user()?);
                let mut cmd = Command::new("duck");
                // Point the JVM's ~/.ssh/known_hosts at the same pinned key as OpenSSH.
                cmd.env("HOME", &root)
                    .env("JAVA_TOOL_OPTIONS", format!("-Duser.home={}", root.display()))
                    // There is no JVM on Windows, but preferences can be set like this.
                    .env("ssh.knownhosts", root.join(".ssh").join("known_hosts"))
                    .args(["--quiet", "--nokeychain", "--retry", "0", "-i"])
                    .arg(root.join("key"))
                    .arg(if upload { "--upload" } else { "--download" })
                    .arg(url)
                    .arg(if upload { source } else { out });
                cmd
            }
            Self::Rclone => {
                let mut cmd = Command::new("rclone");
                // Use SFTP only. No shell-based hash probes or user remotes.
                let nothing = if cfg!(windows) { "NUL" } else { "/dev/null" };
                cmd.args(["copyto", "--config", nothing, "--sftp-host", "127.0.0.1"])
                    .args(["--sftp-user", &user()?])
                    .arg("--sftp-port")
                    .arg(port.to_string())
                    .arg("--sftp-key-file")
                    .arg(root.join("key"))
                    .arg("--sftp-known-hosts-file")
                    .arg(root.join("known_hosts"))
                    .args(["--sftp-shell-type", "none", "--sftp-disable-hashcheck"]);
                if upload {
                    cmd.arg(source).arg(format!(":sftp:{}", remote(&dest)));
                } else {
                    cmd.arg(format!(":sftp:{}", remote(source))).arg(&dest);
                }
                cmd
            }
            Self::Rsync => {
                let mut cmd = Command::new("rsync");
                cmd.args(["-r", "-e"]).arg(format!("ssh -F {}", config.display()));
                if upload {
                    cmd.arg(source).arg(format!("test:{}/", out.display()));
                } else {
                    cmd.arg(format!("test:{}", source.display())).arg(out);
                }
                cmd
            }
            #[cfg(windows)]
            Self::WinScp => windows::winscp(server, port, direction, source, &dest)?,
            #[cfg(windows)]
            Self::FileZilla => windows::filezilla(server, port, direction, source, &dest)?,
        };
        cmd.env_remove("SSH_AUTH_SOCK").stdin(Stdio::null()).kill_on_drop(true);
        Ok(cmd)
    }
}

fn user() -> io::Result<String> {
    env::var(if cfg!(windows) { "USERNAME" } else { "USER" }).map_err(Error::other)
}

// The server is private and clients run serially. Ignore earlier sessions, including
// those of warmups. Count any additional connections made during this transfer.
fn watch_session(mut log: File) -> (mpsc::Sender<()>, thread::JoinHandle<io::Result<Instant>>) {
    let (stop, done) = mpsc::channel();
    let watcher = thread::spawn(move || {
        let mut lines = String::new();
        loop {
            // Before reading, so that nothing is missed in the end.
            let stopped = matches!(done.try_recv(), Err(mpsc::TryRecvError::Disconnected));
            if log.read_to_string(&mut lines)? != 0 && lines.contains("Starting session:") {
                return Ok(Instant::now());
            }
            // Stop polling on command failure, cancellation or an unexpected sshd log format.
            if stopped {
                return Err(Error::other("missed OpenSSH session start"));
            }
            // Waiting for the channel instead would take 16 ms on Windows.
            thread::sleep(Duration::from_micros(250));
        }
    });
    (stop, watcher)
}

fn ssh_counts(log: &mut File) -> io::Result<(usize, usize)> {
    let mut lines = String::new();
    log.read_to_string(&mut lines)?;
    Ok((
        lines.matches("Accepted publickey for ").count(),
        lines.matches("Starting session:").count(),
    ))
}

struct Timing {
    total: f64,
    seconds: f64,
    connections: usize,
    sessions: usize,
}

/// Returns when the client started and exited, according to the script.
async fn run_script(mut cmd: Command) -> io::Result<(Instant, Instant)> {
    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut stderr = child.stderr.take().unwrap();
    let (mut started, mut exited) = (None, None);
    while let Some(line) = lines.next_line().await? {
        match line.as_str() {
            "started" => started = Some(Instant::now()),
            "exited" => exited = Some(Instant::now()),
            _ => {}
        }
    }
    let mut message = String::new();
    stderr.read_to_string(&mut message).await?;
    match (child.wait().await?.success(), started, exited) {
        (true, Some(started), Some(exited)) => Ok((started, exited)),
        _ => Err(Error::other(message)),
    }
}

async fn measure(
    client: Client,
    mut cmd: Command,
    server: &Sshd,
    exclude_startup: bool,
) -> io::Result<Timing> {
    let mut log = File::open(server.root().join("sshd.log"))?;
    let offset = log.seek(SeekFrom::End(0))?;
    let watcher = if exclude_startup { Some(watch_session(log.try_clone()?)) } else { None };
    let limit = Duration::from_secs(600);
    let (start, end) = if client.has_script() {
        tokio::time::timeout(limit, run_script(cmd)).await??
    } else {
        let start = Instant::now();
        let output = tokio::time::timeout(limit, cmd.output()).await??;
        let end = Instant::now();
        if !output.status.success() {
            return Err(Error::other(format!(
                "{}\n{}{}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )));
        }
        (start, end)
    };
    let session = match watcher {
        Some((stop, handle)) => {
            drop(stop);
            handle.join().map_err(|_| Error::other("session watcher failed"))??
        }
        None => start,
    };
    if !(start..end).contains(&session) {
        return Err(Error::other("session start outside transfer interval"));
    }
    // A new SFTP channel on an existing SSH connection does not require a new login.
    // The watcher shares the file offset, so rewind to the start of this invocation.
    log.seek(SeekFrom::Start(offset))?;
    let (connections, sessions) = ssh_counts(&mut log)?;
    if connections == 0 || sessions == 0 {
        return Err(Error::other("missing SSH login or session in the benchmark server log"));
    }
    Ok(Timing {
        total: (end - start).as_secs_f64(),
        seconds: (end - session).as_secs_f64(),
        connections,
        sessions,
    })
}

pub async fn run() -> io::Result<()> {
    let mut args = Args::parse();
    if args.jitter_ms > args.rtt_ms {
        return Err(Error::other("--jitter-ms cannot exceed --rtt-ms"));
    }
    if !args.warm_downloads && args.clients.is_empty() {
        for &client in Client::value_variants() {
            if client.find().is_some() {
                args.clients.push(client);
            } else {
                eprintln!("Skipping {client:?} (not installed)");
            }
        }
    }
    let server = Sshd::start("Compression no\nLogLevel VERBOSE").await;
    let delay = Duration::from_millis(args.rtt_ms.into()) / 2;
    let amplitude = Duration::from_millis(args.jitter_ms.into()) / 2;
    let jitter = Arc::new(Mutex::new(Jitter::new(0)));
    let port = if !amplitude.is_zero() {
        let trace = jitter.clone();
        Proxy::start_with_delay(server.port, Link::default(), move || {
            trace.lock().unwrap().delay(Instant::now(), delay, amplitude)
        })
        .await
        .port
    } else if !delay.is_zero() {
        Proxy::start(server.port, Link { delay, ..Default::default() }).await.port
    } else {
        server.port
    };
    server.introduce(port);
    let target =
        server.target(port, "BatchMode yes\nIdentitiesOnly yes\nStrictHostKeyChecking yes");
    if args.clients.iter().any(|c| matches!(c, Client::Duck)) {
        fs::create_dir(server.root().join(".ssh"))?;
        fs::copy(server.root().join("known_hosts"), server.root().join(".ssh/known_hosts"))?;
    }
    #[cfg(windows)]
    {
        if args.clients.contains(&Client::WinScp) {
            windows::prepare_winscp(&server)?;
        }
        if args.clients.contains(&Client::FileZilla) {
            windows::prepare_filezilla(&server)?;
        }
    }

    eprintln!(
        "Local OpenSSH, {} ms added RTT, {} measured rounds, {} warmups",
        args.rtt_ms, args.runs, args.warmups
    );
    if args.jitter_ms != 0 {
        eprintln!("Added RTT varies by up to ±{} ms", args.jitter_ms);
    }
    if args.warm_downloads {
        return warm::run(&args, &server, target, &jitter).await;
    }
    let extra = if args.exclude_startup {
        eprintln!("Timing from first SSH session start through client exit");
        ",startup_seconds,total_seconds"
    } else {
        ""
    };
    println!(
        "workload,direction,client,protocol,rtt_ms,round,files,bytes,seconds,mib_s,files_s{extra},jitter_ms,ssh_connections,ssh_sessions"
    );
    for &workload in &args.workloads {
        let input = tempfile::tempdir_in(server.files())?;
        let (source, files, bytes) =
            workload.prepare(input.path(), args.mib.get(), args.files.get())?;
        let mib = bytes as f64 / MIB as f64;
        for direction in [Direction::Upload, Direction::Download] {
            eprintln!("\n{workload:?} {direction:?} (files = {files}, bytes = {bytes})");
            let mut samples = vec![Vec::new(); args.clients.len()];
            for round in 0..u64::from(args.warmups) + u64::from(args.runs.get()) {
                // Rotate who goes first to spread cache and thermal effects across clients.
                for offset in 0..args.clients.len() {
                    let index = (round as usize + offset) % args.clients.len();
                    let client = args.clients[index];
                    let out = tempfile::tempdir_in(server.files())?;
                    let cmd = client.command(&server, port, direction, &source, out.path())?;
                    if args.jitter_ms != 0 {
                        // Every client gets the same trace for a given measured round.
                        *jitter.lock().unwrap() =
                            Jitter::new(round.wrapping_sub(args.warmups.into()));
                    }
                    let Timing { total, seconds, connections, sessions } =
                        measure(client, cmd, &server, args.exclude_startup)
                            .await
                            .map_err(|e| Error::other(format!("{client:?}: {e}")))?;
                    verify(input.path(), out.path())
                        .map_err(|e| Error::other(format!("{client:?}: {e}")))?;
                    if round >= args.warmups.into() {
                        let n = round + 1 - u64::from(args.warmups);
                        samples[index].push((seconds, total));
                        let extra = if args.exclude_startup {
                            format!(",{:.9},{total:.9}", total - seconds)
                        } else {
                            String::new()
                        };
                        println!(
                            "{workload:?},{direction:?},{client:?},{},{},{n},{files},{bytes},{seconds:.9},{:.3},{:.3}{extra},{},{connections},{sessions}",
                            client.protocol(),
                            args.rtt_ms,
                            mib / seconds,
                            files as f64 / seconds,
                            args.jitter_ms
                        );
                    }
                }
            }
            for (client, measurements) in args.clients.iter().zip(samples) {
                let (mut times, mut totals): (Vec<_>, Vec<_>) = measurements.into_iter().unzip();
                let last = times.len() - 1;
                let comparison = if args.exclude_startup {
                    format!("  (including startup {:.3}s)", median(&mut totals))
                } else {
                    String::new()
                };
                let median = median(&mut times);
                let rate = workload.rate(files, bytes, median);
                eprintln!(
                    "  {:9} {:9}  median {median:7.3}s  [{:.3}–{:.3}]  {rate}{comparison}",
                    format!("{client:?}"),
                    client.protocol(),
                    times[0],
                    times[last],
                );
            }
        }
    }
    Ok(())
}
