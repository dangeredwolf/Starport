//! Time CLI transfers or repeated downloads on a Starport session. See docs/benchmarks.md.
#[path = "../../../starport-core/tests/common/mod.rs"]
mod common;
mod files;
mod jitter;
mod suite;
#[cfg(windows)]
mod windows;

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
