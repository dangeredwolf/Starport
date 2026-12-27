//! `ProxyCommand` of the SSH configuration: a program that is connected to the server, in place of a network
//! connection. Runs only what that configuration says, and only if the user agrees.

use std::{
    io,
    pin::Pin,
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    task::{Context, Poll},
    time::Duration,
};

use futures_util::future::BoxFuture;
use starport_text::text;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf},
    process::{Child, ChildStdin, ChildStdout, Command},
    task::JoinHandle,
};

use crate::{Error, ErrorKind, Interaction, Result, TrustDecision, TrustQuestion};

/// Has the password of a server when the command line client runs, which is nothing that other programs should see.
pub(super) const PASSWORD_VARIABLE: &str = "STARPORT_PASSWORD";
/// How long to wait for what a program had to say after it has hung up.
const LAST_WORDS: Duration = Duration::from_millis(500);
/// How many characters of what a program had to say are of interest.
const LONGEST_COMPLAINT: usize = 300;

#[derive(Debug)]
pub(crate) struct ProxyCommand {
    /// The server it leads to.
    host: String,
    command: String,
    is_allowed: AtomicBool,
}

impl PartialEq for ProxyCommand {
    fn eq(&self, other: &Self) -> bool {
        (&self.host, &self.command) == (&other.host, &other.command)
    }
}

/// What the `%` in the configuration stand for.
pub(super) struct Names<'a> {
    pub given: &'a str,
    pub host: &'a str,
    pub port: u16,
    pub user: &'a str,
}

impl Names<'_> {
    /// These may come from a link that somebody has clicked, while `text` is about to be read by a shell. So
    /// nothing gets in there that could mean something to one.
    pub fn fill_in(&self, text: &str) -> Result<String> {
        let mut filled = String::new();
        let mut letters = text.chars();
        while let Some(letter) = letters.next() {
            if letter != '%' {
                filled.push(letter);
                continue;
            }
            let port;
            let name = match letters.next() {
                Some('h') => self.host,
                Some('n') => self.given,
                Some('r') => self.user,
                Some('p') => {
                    port = self.port.to_string();
                    &port
                }
                Some('%') | None => {
                    filled.push('%');
                    continue;
                }
                Some(other) => {
                    let what = format!("%{other}");
                    return Err(unsupported(text!(
                        "your SSH configuration uses {what} in a place where Starport does not know it"
                    )));
                }
            };
            // The shell of Windows would take two of them for a variable. Elsewhere, addresses may have one, like
            // `fe80::1%eth0`.
            let is_plain = |c: char| {
                c.is_ascii_alphanumeric() || "-_.:@+".contains(c) || c == '%' && !cfg!(windows)
            };
            if name.starts_with('-') || !name.chars().all(is_plain) {
                return Err(unsupported(text!(
                    "“{name}” has characters in it that cannot be used with the proxy in your SSH \
                     configuration"
                )));
            }
            filled.push_str(name);
        }
        Ok(filled)
    }
}

fn unsupported(message: String) -> Error {
    Error::new(ErrorKind::Unsupported, message)
}

impl ProxyCommand {
    pub fn new(host: &str, command: String) -> Arc<Self> {
        Arc::new(Self { host: host.to_owned(), command, is_allowed: AtomicBool::new(false) })
    }

    /// Whether it may run. Asks only once.
    pub async fn ask(&self, interaction: &dyn Interaction) -> Result<()> {
        if self.is_allowed.load(Relaxed) {
            return Ok(());
        }
        let (host, command) = (self.host.clone(), self.command.clone());
        match interaction.trust(TrustQuestion::Command { host, command_line: command }).await {
            TrustDecision::Reject => Err(Error::new(
                ErrorKind::Untrusted,
                text!("the command that leads to {host} was not allowed to run", host = self.host),
            )),
            TrustDecision::Once | TrustDecision::Always => {
                self.is_allowed.store(true, Relaxed);
                Ok(())
            }
        }
    }

    fn program(&self) -> Command {
        let mut command = shell(&self.command);
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        command.env_remove(PASSWORD_VARIABLE).kill_on_drop(true);
        // So that whatever it starts goes away with it.
        #[cfg(unix)]
        command.process_group(0);
        command
    }

    pub fn start(&self) -> Result<Process> {
        let mut child = self.program().spawn().map_err(|error| {
            let host = &self.host;
            Error::local(text!("cannot run the command that leads to {host}"), error)
        })?;
        let (Some(input), Some(output), Some(errors)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            unreachable!("all of them are pipes")
        };
        let complaint = Arc::new(Mutex::new(String::new()));
        let last = complaint.clone();
        let listening = tokio::spawn(listen(errors, last));
        Ok(Process { child, input, output, complaint, listening: Some(listening), ending: None })
    }
}

/// Reads for as long as there may be something, as a program that nobody listens to any more fails or gets
/// stuck. Keeps no more than the beginning of the last line that says something.
async fn listen(mut errors: impl AsyncRead + Unpin, last: Arc<Mutex<String>>) {
    let note = |line: &mut Vec<u8>| {
        let text = String::from_utf8_lossy(line);
        if !text.trim().is_empty() {
            *last.lock().unwrap() = text.trim().chars().take(LONGEST_COMPLAINT).collect();
        }
        line.clear();
    };
    let mut line = Vec::new();
    let mut piece = [0; 4096];
    while let Ok(length @ 1..) = errors.read(&mut piece).await {
        for part in piece[..length].split_inclusive(|byte| *byte == b'\n') {
            let part = if line.is_empty() { part.trim_ascii_start() } else { part };
            let room = LONGEST_COMPLAINT * char::MAX.len_utf8() - line.len();
            line.extend_from_slice(&part[..part.len().min(room)]);
            if part.ends_with(b"\n") {
                note(&mut line);
            }
        }
    }
    note(&mut line);
}

#[cfg(unix)]
fn shell(command: &str) -> Command {
    // The same one that `ssh` would use.
    let shell = std::env::var_os("SHELL").filter(|shell| !shell.is_empty());
    let mut shell = Command::new(shell.unwrap_or_else(|| "/bin/sh".into()));
    shell.arg("-c").arg(format!("exec {command}"));
    shell
}

#[cfg(windows)]
fn shell(command: &str) -> Command {
    let mut shell = Command::new("cmd.exe");
    shell.args(["/D", "/S", "/C"]).raw_arg(format!("\"{command}\""));
    shell.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    shell
}

pub(crate) struct Process {
    child: Child,
    input: ChildStdin,
    output: ChildStdout,
    /// The last thing it had to say about what went wrong.
    complaint: Arc<Mutex<String>>,
    /// Goes on for as long as it may have something to say.
    listening: Option<JoinHandle<()>>,
    /// It has hung up, but the reason is yet to be heard.
    ending: Option<BoxFuture<'static, ()>>,
}

impl Drop for Process {
    fn drop(&mut self) {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if let Some(id) = self.child.id()
            && let Some(id) = i32::try_from(id).ok().and_then(rustix::process::Pid::from_raw)
        {
            let _ = rustix::process::kill_process_group(id, rustix::process::Signal::TERM);
        }
        let _ = self.child.start_kill();
    }
}

impl AsyncRead for Process {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let read = std::task::ready!(Pin::new(&mut self.output).poll_read(cx, buf));
        if read.is_ok() && buf.filled().len() == before && buf.remaining() > 0 {
            let this = &mut *self;
            if let Some(listening) = this.listening.take() {
                // Something else that it has started may keep this open.
                this.ending = Some(Box::pin(async move {
                    let _ = tokio::time::timeout(LAST_WORDS, listening).await;
                }));
            }
            if let Some(ending) = &mut this.ending {
                std::task::ready!(ending.as_mut().poll(cx));
                this.ending = None;
            }
            let complaint = self.complaint.lock().unwrap().clone();
            if !complaint.is_empty() {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    complaint,
                )));
            }
        }
        Poll::Ready(read)
    }
}

impl AsyncWrite for Process {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.input).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.input).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.input).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_from_links_never_reach_the_shell() {
        let names = |given, user| Names { given, host: "10.0.0.1", port: 2222, user };
        let filled = names("web", "me").fill_in("nc -x 100%% %h %p %n %r").unwrap();
        assert_eq!(filled, "nc -x 100% 10.0.0.1 2222 web me");
        for given in ["$(x)", "a;b", "-oX", "a b", "a`b`", "a\nb", "a'b", "a|b", "a&b", r"a\b"] {
            assert!(names(given, "me").fill_in("nc %n").is_err(), "{given}");
            assert!(names("web", given).fill_in("nc %r").is_err(), "{given}");
            assert!(names(given, "me").fill_in("nc %h").is_ok(), "it is not in there");
        }
        assert!(names("web", "me").fill_in("nc %C").is_err());
        assert_eq!(names("%PATH%", "me").fill_in("nc %n").is_err(), cfg!(windows));
        assert_eq!(names("web", "me").fill_in("%%HOME%%").unwrap(), "%HOME%", "their own words");
    }

    #[test]
    fn programs_do_not_get_the_password() {
        let command = ProxyCommand::new("web", "nc web 22".into()).program();
        let mut changes = command.as_std().get_envs();
        assert!(changes.any(|(name, value)| name == PASSWORD_VARIABLE && value.is_none()));
    }

    #[tokio::test]
    async fn listens_to_everything_but_keeps_little() {
        let heard = async |said: &[u8]| {
            let last = Arc::default();
            listen(said, Arc::clone(&last)).await;
            Arc::into_inner(last).unwrap().into_inner().unwrap()
        };
        assert_eq!(heard(b"one\r\n  two  \r\n \n").await, "two");
        assert_eq!(heard(b"one\ntwo").await, "two", "the end counts as one of a line");
        assert_eq!(heard(b"\xff\xfe\nafter").await, "after");
        assert_eq!(heard(b"no \xff route\n").await, "no \u{fffd} route");
        assert_eq!(heard(&[&[b' '; 9000], &b"late"[..]].concat()).await, "late");
        let long = "\u{1f600}".repeat(5000);
        assert_eq!(heard(long.as_bytes()).await, "\u{1f600}".repeat(300));
        assert_eq!(heard(format!("{long}\nnext\n").as_bytes()).await, "next");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_talkative_program_goes_on() {
        // More than a MiB, some of it no text, and only then what it is there for.
        let command = "sh -c 'printf \"\\377\\n\" >&2; head -c 3000000 /dev/zero >&2 || exit 1; \
                       echo >&2 || exit 1; echo works'";
        let mut process = ProxyCommand::new("web", command.into()).start().unwrap();
        let mut output = [0; 6];
        let read = process.read_exact(&mut output);
        tokio::time::timeout(Duration::from_secs(20), read).await.unwrap().unwrap();
        assert_eq!(&output, b"works\n");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn says_why_it_hung_up() {
        let end = async |command: &str| {
            let mut process = ProxyCommand::new("web", command.into()).start().unwrap();
            process.read_to_end(&mut Vec::new()).await
        };
        // The reason comes later than the end, however the two are read.
        let late = end("sh -c 'exec >&-; sleep 0.1; echo no route >&2'").await;
        assert_eq!(late.unwrap_err().to_string(), "no route");
        assert!(end("true").await.is_ok());
        let since = std::time::Instant::now();
        let held = end("sh -c 'echo lost >&2; sleep 20 >&- & exit 1'").await;
        assert_eq!(held.unwrap_err().to_string(), "lost");
        assert!(since.elapsed() < Duration::from_secs(10), "others may keep it open");
    }
}
