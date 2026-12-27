//! Compare the same download path with different parts of the session already open.

use std::{
    fs::File,
    io::{self, Error, Seek, SeekFrom},
    path::Path,
    sync::Mutex,
    time::{Duration, Instant},
};

use starport_core::{
    Connector, Existing, Ledger, Purpose, Session, download_tree,
    sftp::{SftpConnector, SshTarget},
};

use super::{Args, MIB, median, ssh_counts, verify};
use crate::{
    common::{Script, Sshd, remote},
    jitter::Jitter,
};

#[derive(Clone, Copy, Debug)]
enum Stage {
    First,
    Preconnected,
    Repeat,
}

struct Sample {
    seconds: f64,
    connections: usize,
    channels: usize,
}

async fn download(session: &Session, source: &Path, log: &mut File) -> io::Result<Sample> {
    let input = source.parent().unwrap();
    let out = tempfile::tempdir_in(input.parent().unwrap())?;
    let dest = out.path().join(source.file_name().unwrap());
    let path = remote(source);
    let ledger = Ledger::default();
    log.seek(SeekFrom::End(0))?;
    let start = Instant::now();
    let (_, problems) = tokio::time::timeout(
        Duration::from_secs(600),
        download_tree(session, &path, &dest, Existing::Fail, &ledger),
    )
    .await?
    .map_err(Error::other)?;
    let seconds = start.elapsed().as_secs_f64();
    if let Some(problem) = problems.into_iter().next() {
        return Err(Error::other(problem.error));
    }
    let (connections, channels) = ssh_counts(log)?;
    verify(input, out.path())?;
    Ok(Sample { seconds, connections, channels })
}

pub(super) async fn run(
    args: &Args,
    server: &Sshd,
    target: SshTarget,
    jitter: &Mutex<Jitter>,
) -> io::Result<()> {
    let mut log = File::open(server.root().join("sshd.log"))?;
    println!(
        "workload,stage,rtt_ms,jitter_ms,round,files,bytes,seconds,mib_s,files_s,new_ssh_connections,new_sftp_channels"
    );
    for &workload in &args.workloads {
        let input = tempfile::tempdir_in(server.files())?;
        let (source, files, bytes) =
            workload.prepare(input.path(), args.mib.get(), args.files.get())?;
        let mut first = Vec::new();
        let mut preconnected = Vec::new();
        let mut repeat = Vec::new();
        let mut differences = Vec::new();
        eprintln!("\n{workload:?} download ({files} files, {bytes} bytes)");
        for round in 0..u64::from(args.warmups) + u64::from(args.runs.get()) {
            let seed = round.wrapping_sub(args.warmups.into());
            // Alternate the independent control with the first/repeat pair.
            let control_first = round % 2 == 1;
            for control in [control_first, !control_first] {
                let connector = SftpConnector::new(target.clone(), Script::silent());
                log.seek(SeekFrom::End(0))?;
                if control {
                    // Retain the authenticated SSH transport, but discard the SFTP
                    // channel. Neither the transfer lane nor bulk limits are primed.
                    drop(connector.open(Purpose::Transfers).await.map_err(Error::other)?);
                }
                let session = Session::new(connector, 2);
                session.connect().await.map_err(Error::other)?;
                let (logins, _) = ssh_counts(&mut log)?;
                let expected = if control { 2..=2 } else { 1..=2 };
                if !expected.contains(&logins) {
                    return Err(Error::other(format!("unexpected setup login count: {logins}")));
                }
                let stages: &[_] =
                    if control { &[Stage::Preconnected] } else { &[Stage::First, Stage::Repeat] };
                for &stage in stages {
                    if args.jitter_ms != 0 {
                        *jitter.lock().unwrap() = Jitter::new(seed);
                    }
                    let Sample { seconds, connections, channels } =
                        download(&session, &source, &mut log).await?;
                    if round < args.warmups.into() {
                        continue;
                    }
                    match stage {
                        Stage::First => first.push(seconds),
                        Stage::Preconnected => preconnected.push(seconds),
                        Stage::Repeat => repeat.push(seconds),
                    }
                    println!(
                        "{workload:?},{stage:?},{},{},{},{files},{bytes},{seconds:.9},{:.3},{:.3},{connections},{channels}",
                        args.rtt_ms,
                        args.jitter_ms,
                        seed + 1,
                        bytes as f64 / MIB as f64 / seconds,
                        files as f64 / seconds
                    );
                }
                session.disconnect().await;
            }
            if round >= args.warmups.into() {
                differences.push(first.last().unwrap() - preconnected.last().unwrap());
            }
        }
        eprintln!(
            "  Median with browsing ready {:.2} ms, both SSH connections ready {:.2} ms, repeat {:.2} ms",
            median(&mut first) * 1000.,
            median(&mut preconnected) * 1000.,
            median(&mut repeat) * 1000.
        );
        eprintln!(
            "  Median paired difference for second SSH connection: {:.2} ms",
            median(&mut differences) * 1000.
        );
    }
    Ok(())
}
