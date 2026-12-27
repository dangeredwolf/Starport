//! Compare non-SFTP transfers against tests/servers. See docs/benchmarks.md.
#[cfg(unix)]
mod clients;
#[cfg(unix)]
#[path = "../../../starport-core/tests/common/mod.rs"]
mod common;
#[cfg(unix)]
#[path = "../transfers/files.rs"]
mod files;
#[cfg(unix)]
mod servers;
#[cfg(unix)]
mod suite;

#[cfg(not(unix))]
fn main() {
    eprintln!("The protocol benchmarks need macOS or Linux.");
}

#[cfg(unix)]
#[tokio::main]
async fn main() -> std::io::Result<()> {
    // cargo test --all-targets also runs harness-free benches, without --bench.
    if !std::env::args().any(|arg| arg == "--bench") {
        return Ok(());
    }
    tokio::select! {
        result = suite::run() => result,
        _ = tokio::signal::ctrl_c() => Err(std::io::Error::other("interrupted")),
    }
}
