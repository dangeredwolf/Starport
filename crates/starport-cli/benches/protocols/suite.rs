use std::{
    io::{self, Error},
    num::NonZeroU32,
    path::Path,
    time::{Duration, Instant},
};

use clap::{Parser, ValueEnum};
use tokio::process::Command;

use crate::{
    clients::{Client, Job, location, starport},
    files::{Direction, MIB, Workload, median, verify},
    servers::{Address, Protocol, Servers},
};

/// Folders on the server: what is downloaded, and where uploads go.
const INPUT: &str = "bench-input";
const OUTPUT: &str = "bench-output";

#[derive(Parser)]
#[command(bin_name = "cargo bench -p starport-cli --bench protocols --")]
struct Args {
    #[arg(long, hide = true)]
    bench: bool,
    #[arg(long, value_delimiter = ',', default_value = "ftp,ftps,s3,webdav,smb,nfs")]
    protocols: Vec<Protocol>,
    /// Clients to compare, where they support the protocol. By default, all that are installed.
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
    /// Extra round-trip delay in milliseconds. Zero bypasses the proxy.
    #[arg(long, default_value_t = 0)]
    rtt_ms: u32,
}

async fn time(mut command: Command) -> io::Result<f64> {
    let start = Instant::now();
    let output = tokio::time::timeout(Duration::from_secs(600), command.output()).await??;
    let seconds = start.elapsed().as_secs_f64();
    if !output.status.success() {
        return Err(Error::other(format!(
            "{}\n{}{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(seconds)
}

/// Has Starport do something that is not timed.
async fn prepare(address: &Address, home: &Path, args: &[&str]) -> io::Result<()> {
    let mut command = Command::new(Client::Starport.program());
    command.env("HOME", home).kill_on_drop(true);
    starport(&mut command, address, home)?;
    command.args(args);
    time(command).await.map(drop)
}

/// The containers may have only just started.
async fn wait_for(address: &Address, home: &Path) -> io::Result<()> {
    let target = location(address, "");
    let mut result = Ok(());
    for _ in 0..50 {
        result = prepare(address, home, &["ls", &target]).await;
        if result.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    result
}

pub async fn run() -> io::Result<()> {
    let mut args = Args::parse();
    if args.clients.is_empty() {
        for &client in Client::value_variants() {
            if client.is_installed() {
                args.clients.push(client);
            } else {
                eprintln!("Skipping {} (not on PATH)", client.program());
            }
        }
    } else if let Some(client) = args.clients.iter().find(|client| !client.is_installed()) {
        return Err(Error::other(format!("{} is not on PATH", client.program())));
    }
    let home = tempfile::tempdir()?;
    let servers = Servers::start(&args.protocols)?;
    eprintln!(
        "{} ms added RTT, {} measured rounds, {} warmups",
        args.rtt_ms, args.runs, args.warmups
    );
    println!("workload,direction,client,protocol,rtt_ms,round,files,bytes,seconds,mib_s,files_s");
    let mut failures = 0;
    for &protocol in &args.protocols {
        // Not through the proxy, as this is not timed.
        let direct = Address::open(protocol, Duration::ZERO).await?;
        wait_for(&direct, home.path())
            .await
            .map_err(|e| Error::other(format!("{protocol:?}: {e}")))?;
        let delay = Duration::from_millis(args.rtt_ms.into()) / 2;
        let address = Address::open(protocol, delay).await?;
        for &workload in &args.workloads {
            failures += compare(&args, &servers, &direct, &address, workload, home.path()).await?;
        }
    }
    match failures {
        0 => Ok(()),
        count => Err(Error::other(format!("{count} transfers failed, see above"))),
    }
}

/// Returns how many transfers failed.
async fn compare(
    args: &Args,
    servers: &Servers,
    direct: &Address,
    address: &Address,
    workload: Workload,
    home: &Path,
) -> io::Result<u32> {
    let protocol = address.protocol;
    let mut failures = 0;
    let clients: Vec<_> =
        args.clients.iter().copied().filter(|c| c.supports(protocol, workload)).collect();
    let input = tempfile::tempdir()?;
    let (source, files, bytes) =
        workload.prepare(input.path(), args.mib.get(), args.files.get())?;
    let name = source.file_name().unwrap().to_str().unwrap();
    // Everybody downloads what was uploaded in the same way.
    let folder = location(direct, INPUT);
    prepare(direct, home, &["mkdir", &folder]).await?;
    prepare(direct, home, &["put", source.to_str().unwrap(), &folder]).await?;

    for direction in [Direction::Upload, Direction::Download] {
        eprintln!("\n{protocol:?} {workload:?} {direction:?} (files = {files}, bytes = {bytes})");
        let mut samples = vec![Vec::new(); clients.len()];
        let mut failed = vec![false; clients.len()];
        for round in 0..args.warmups + args.runs.get() {
            // Rotate who goes first to spread cache and thermal effects across clients.
            for offset in 0..clients.len() {
                let index = (round as usize + offset) % clients.len();
                let client = clients[index];
                if failed[index] {
                    continue;
                }
                let output = tempfile::tempdir()?;
                let destination = output.path().join(name);
                let upload = matches!(direction, Direction::Upload);
                let (local, remote) = if upload {
                    prepare(direct, home, &["mkdir", &location(direct, OUTPUT)]).await?;
                    (&source, format!("{OUTPUT}/{name}"))
                } else {
                    (&destination, format!("{INPUT}/{name}"))
                };
                let job = Job { address, direction, workload, local, remote: &remote, home };
                let result = async {
                    let seconds = time(client.command(&job)?).await?;
                    if upload {
                        servers.fetch(protocol, OUTPUT, output.path())?;
                        servers.remove(protocol, OUTPUT)?;
                    }
                    verify(input.path(), output.path())?;
                    Ok::<_, Error>(seconds)
                };
                let seconds = match result.await {
                    Ok(seconds) => seconds,
                    Err(error) => {
                        // The others can go on, but nobody should overlook it.
                        eprintln!("  {client:?} failed: {error}");
                        failures += 1;
                        failed[index] = true;
                        servers.remove(protocol, OUTPUT)?;
                        continue;
                    }
                };
                if round < args.warmups {
                    continue;
                }
                samples[index].push(seconds);
                println!(
                    "{workload:?},{direction:?},{client:?},{protocol:?},{},{},{files},{bytes},{seconds:.9},{:.3},{:.3}",
                    args.rtt_ms,
                    round + 1 - args.warmups,
                    bytes as f64 / MIB as f64 / seconds,
                    f64::from(files) / seconds,
                );
            }
        }
        for ((client, mut times), failed) in clients.iter().zip(samples).zip(failed) {
            if failed {
                eprintln!("  {:9}  failed", format!("{client:?}"));
                continue;
            }
            let median = median(&mut times);
            eprintln!(
                "  {:9}  median {median:7.3}s  [{:.3}–{:.3}]  {}",
                format!("{client:?}"),
                times[0],
                times[times.len() - 1],
                workload.rate(files, bytes, median),
            );
        }
    }
    servers.remove(protocol, INPUT)?;
    Ok(failures)
}
