//! One confirmed SSH exec channel, shared by all leases of a separate session.
//! No PTY, shell interpolation of paths or passwords, or automatic re-elevation.

use std::time::Duration;

use russh::ChannelMsg;
use starport_text::{text, text_later};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::DropGuard;

use super::{
    Arc, CONNECT, CancellationToken, Connection, Connector, ConnectorCore, Error, ErrorKind,
    Purpose, Remote, Result, Secret, SftpChannel, SftpRemote, async_trait, deadline,
};
use crate::Session;

pub struct SudoRequest {
    pub user: String,
    pub host: String,
    pub port: u16,
    connection: Arc<Connection>,
    stop: CancellationToken,
}

fn ended() -> Error {
    Error::new(
        ErrorKind::Server,
        text!("The sudo session ended. Exit sudo mode and enter it again."),
    )
}

// A raw russh channel needs an explicit close on cancellation, even before
// the SFTP stream is attached (e.g. a server that requires a terminal).
pub(super) struct Opening(pub(super) Option<russh::Channel<russh::client::Msg>>);

impl Drop for Opening {
    fn drop(&mut self) {
        if let Some(channel) = self.0.take() {
            drop(channel.into_stream());
        }
    }
}

impl SudoRequest {
    pub(super) async fn new(core: &ConnectorCore) -> Result<Self> {
        let state = core.state.lock().await;
        let Some(connection) = state.browsing.as_ref().filter(|c| !c.is_closed()) else {
            return Err(Error::lost(text!("Connect to the server before entering sudo mode.")));
        };
        let settings = state.settings.as_ref().expect("connected");
        Ok(Self {
            user: settings.user.clone(),
            host: settings.hostname.clone(),
            port: settings.port,
            connection: connection.clone(),
            stop: core.sudo_sessions.child_token(),
        })
    }

    /// Whether sudo would let us in without a password. Asks sudo itself, about the very command that
    /// [`confirm`](Self::confirm) runs, as sudo may be passwordless for some commands only.
    ///
    /// The SFTP server gets no input, so all that it does is to end. Any doubt counts as no.
    pub async fn is_passwordless(&self, run_as: &str) -> bool {
        let Ok(command) = probe(run_as) else { return false };
        let answer = tokio::time::timeout(PROBE, self.output(command));
        matches!(
            self.stop.run_until_cancelled(answer).await,
            Some(Ok(Ok(output))) if output == PASSWORDLESS.as_bytes()
        )
    }

    async fn output(&self, command: String) -> std::result::Result<Vec<u8>, russh::Error> {
        let mut opening = Opening(Some(self.connection.handle.channel_open_session().await?));
        let channel = opening.0.as_mut().expect("just opened");
        channel.exec(true, command).await?;
        // A forced command may be waiting for something to do.
        channel.eof().await?;
        let mut output = Vec::new();
        while let Some(message) = channel.wait().await {
            match message {
                ChannelMsg::Data { data } => output.extend_from_slice(&data),
                ChannelMsg::Failure | ChannelMsg::Close => break,
                _ => {}
            }
            if output.len() > PASSWORDLESS.len() {
                break;
            }
        }
        Ok(output)
    }

    /// Consume only after explicit approval, even when the password is empty or prefilled.
    pub async fn confirm(self, run_as: &str, password: &Secret) -> Result<Session> {
        let command = command(run_as, password.is_empty())?;
        if password.contains(['\n', '\r', '\0']) {
            return Err(Error::new(ErrorKind::InvalidInput, text!("Invalid sudo password.")));
        }
        let guard = self.stop.clone().drop_guard();
        let channel = self
            .stop
            .run_until_cancelled(deadline(
                CONNECT,
                text_later!("starting sudo"),
                self.start(command, password),
            ))
            .await
            .ok_or_else(ended)??;
        Ok(Session::new(Elevated { channel, stop: self.stop, _guard: guard }, 2))
    }

    async fn start(&self, command: String, password: &Secret) -> Result<SftpChannel> {
        let ssh = |e| Error::lost(text!("Couldn't start sudo: {error}", error = e));
        let mut opening =
            Opening(Some(self.connection.handle.channel_open_session().await.map_err(ssh)?));
        let channel = opening.0.as_mut().expect("just opened");
        channel.exec(true, command).await.map_err(ssh)?;
        // Only send a password in response to our exact prompt, never to a forced
        // subsystem or to an SFTP server that started without asking for one.
        let (stream, mut bridge) = tokio::io::duplex(256 * 1024);
        let mut init = Vec::with_capacity(1024);
        let mut ready = false;
        let mut asked = false;
        let mut stderr = Vec::new();
        let negotiate = async {
            // Hold the library's first request until sudo has consumed its input.
            bridge.read_buf(&mut init).await.map_err(|_| ended())?;
            while let Some(message) = channel.wait().await {
                match message {
                    ChannelMsg::ExtendedData { data, ext: 1 } => {
                        stderr.extend_from_slice(&data);
                        if !ready && stderr.windows(READY.len()).any(|s| s == READY.as_bytes()) {
                            ready = true;
                            if password.is_empty() {
                                channel.data(&init[..]).await.map_err(ssh)?;
                            }
                        }
                        if ready && stderr.windows(PROMPT.len()).any(|s| s == PROMPT.as_bytes()) {
                            if asked || password.is_empty() {
                                return Err(Error::new(
                                    ErrorKind::AuthenticationFailed,
                                    text!("The sudo password was refused."),
                                ));
                            }
                            asked = true;
                            stderr.clear();
                            channel.data(password.as_bytes()).await.map_err(ssh)?;
                            channel.data(&b"\n"[..]).await.map_err(ssh)?;
                            channel.data(&init[..]).await.map_err(ssh)?;
                        }
                        if stderr.len() > 8192 {
                            break;
                        }
                    }
                    ChannelMsg::Data { data } if ready && (asked || password.is_empty()) => {
                        bridge.write_all(&data).await.map_err(|_| ended())?;
                        return Ok(());
                    }
                    ChannelMsg::Data { .. }
                    | ChannelMsg::Failure
                    | ChannelMsg::Eof
                    | ChannelMsg::Close
                    | ChannelMsg::ExitStatus { .. } => break,
                    _ => {}
                }
            }
            Err(Error::new(
                ErrorKind::PermissionDenied,
                text!(
                    "Couldn't start sudo. Check the password, your sudo permissions, and whether the server allows SSH commands and has an external sftp-server."
                ),
            ))
        };
        let open = SftpChannel::init_stream(stream, self.connection.clone(), None);
        tokio::pin!(open);
        let result = tokio::select! {
            result = negotiate => result,
            _ = &mut open => Err(ended()),
        };
        result?;
        let mut stream = opening.0.take().expect("negotiated").into_stream();
        let stop = self.stop.clone();
        tokio::spawn(async move {
            stop.run_until_cancelled(tokio::io::copy_bidirectional(&mut stream, &mut bridge)).await;
            stop.cancel();
        });
        open.await.map_err(|_| {
            Error::new(ErrorKind::Unsupported, text!("The server couldn't start SFTP under sudo."))
        })
    }
}

const READY: &str = "[starport-sudo-exec]";
const PROMPT: &str = "[starport-sudo-password]";
const PASSWORDLESS: &str = "[starport-sudo-passwordless]";
/// Somebody is waiting for the dialog, which works without knowing this.
const PROBE: Duration = Duration::from_secs(5);

/// Finds the external SFTP server, and has `then` do something with it as `$s`.
fn with_server(then: &str) -> String {
    let script = format!(
        "for s in /usr/lib/openssh/sftp-server /usr/libexec/openssh/sftp-server /usr/lib/ssh/sftp-server /usr/libexec/sftp-server /usr/lib/misc/sftp-server; do \
         if test -x \"$s\"; then {then}; fi; done; exit 127"
    );
    // The login shell may be one with another syntax, but they all agree on this.
    format!("exec /bin/sh -c '{}'", script.replace('\'', r"'\''"))
}

fn check_account(run_as: &str) -> Result<()> {
    if run_as.is_empty()
        || run_as.starts_with('-')
        || run_as.len() > 128
        || !run_as.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
    {
        return Err(Error::new(ErrorKind::InvalidInput, text!("Enter a valid Unix account name.")));
    }
    Ok(())
}

fn probe(run_as: &str) -> Result<String> {
    check_account(run_as)?;
    // -k again, as a password entered a minute ago elsewhere does not make sudo passwordless.
    Ok(with_server(&format!(
        "/usr/bin/sudo -k -n -u '{run_as}' -- \"$s\" </dev/null >/dev/null 2>&1 && printf '{PASSWORDLESS}'; exit"
    )))
}

fn command(run_as: &str, passwordless: bool) -> Result<String> {
    check_account(run_as)?;
    // -k ignores cached credentials and leaves the user's sudo timestamp untouched.
    let mode = if passwordless { "-n" } else { "-S" };
    Ok(with_server(&format!(
        "printf '{READY}' >&2; exec /usr/bin/sudo -k {mode} -p '{PROMPT}' -u '{run_as}' -- \"$s\""
    )))
}

struct Elevated {
    channel: SftpChannel,
    stop: CancellationToken,
    _guard: DropGuard,
}

#[async_trait]
impl Connector for Elevated {
    fn supports_symlinks(&self) -> bool {
        true
    }

    async fn open(&self, purpose: Purpose) -> Result<Box<dyn Remote>> {
        if purpose == Purpose::Drive || self.stop.is_cancelled() || self.channel.is_closed() {
            return Err(ended());
        }
        Ok(Box::new(SftpRemote::from_channel(
            self.channel.clone_shared(),
            None,
            super::EditRoute::Shared,
        )))
    }

    async fn disconnect(&self) {
        self.stop.cancel();
        let _ = self.channel.raw.close_session();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_account_names_reach_the_shell() {
        for bad in ["", "-i", "a b", "a\nb", "$(true)", "root';id;'", "root/"] {
            assert!(command(bad, false).is_err());
            assert!(probe(bad).is_err());
        }
        assert!(command("www-data", false).unwrap().contains("-k -S"));
        assert!(command("root", true).unwrap().contains("-k -n"));
    }
}
