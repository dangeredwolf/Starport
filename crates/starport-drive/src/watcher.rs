//! Puts a drive away if we end without doing so, such as in a crash.

use std::{
    os::unix::process::CommandExt,
    path::Path,
    process::{Child, Command, Stdio},
};

#[cfg(target_os = "linux")]
const PUT_AWAY: &str = r#"fusermount3 -u -z -- "$1" || fusermount -u -z -- "$1""#;
#[cfg(target_os = "macos")]
const PUT_AWAY: &str = r#"/sbin/umount -f "$1""#;

/// Another process, so that nobody has to look at a drive that does not work once we are gone. FUSE has an
/// option for that, `auto_unmount`, but Ubuntu does not let it do its work. Does nothing any more once it
/// is dropped.
pub struct Watcher(Child);

impl Watcher {
    /// For what is mounted at `place`.
    pub fn new(place: &Path) -> Option<Self> {
        // There is nothing to read but the end, which comes once we are gone. Whoever tells everything that
        // belongs to us to end, such as systemd, also tells this, which still has to wait for us.
        let script = format!("trap '' HUP INT TERM; read -r _ || {PUT_AWAY}");
        let mut shell = Command::new("/bin/sh");
        shell.args(["-c", &script, "starport-drive"]).arg(place).stdin(Stdio::piped());
        // Not to be stopped along with us by whoever uses a terminal.
        shell.stdout(Stdio::null()).stderr(Stdio::null()).process_group(0);
        shell
            .spawn()
            .inspect_err(|error| tracing::warn!(%error, "nobody watches a drive"))
            .ok()
            .map(Self)
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
