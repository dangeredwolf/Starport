//! SMB, also known as Windows file sharing, in versions 2 and 3.
//!
//! Shares are the folders at the top. They are made in the server's settings, so all that can be
//! done with one is to open it.

mod client;
mod server;
mod stream;

use std::{
    sync::{Arc, Mutex as SyncMutex},
    time::Duration,
};

use async_trait::async_trait;
use futures_util::future::join_all;
use smb2::{
    ClientConfig, ErrorKind as Reason,
    types::{SessionId, status::NtStatus},
};
use tokio::sync::{Mutex, watch};

use crate::{
    BulkRemote, Connector, Error, ErrorKind, Interaction, Purpose, Remote, Result, Secret,
    error::deadline, password, route::Route,
};
use client::Client;
use server::{Bulk, Server, SmbRemote};
use starport_text::text;

/// For each address of the server.
const CONNECT: Duration = Duration::from_secs(15);
/// From the first try to connect until the end of the login.
const LOGIN: Duration = Duration::from_secs(40);
/// How long the server may take to answer. Disks that were asleep need a while.
const ANSWER: Duration = Duration::from_secs(30);
const PASSWORD_TRIES: usize = 3;
/// How many lost sessions to remember.
const ABANDONED: usize = 8;

#[derive(Debug, Clone)]
pub struct SmbTarget {
    pub host: String,
    pub port: Option<u16>,
    /// `DOMAIN\user` where that matters. Without a user, only what is open to guests can be seen.
    pub user: Option<String>,
    /// Without encryption, files are readable by anyone on the network. The password is not, as it
    /// is only used to answer a challenge. Never chosen automatically: a server without encryption
    /// is an error.
    pub encrypted: bool,
}

impl SmbTarget {
    fn port(&self) -> u16 {
        self.port.unwrap_or(445)
    }

    fn address(&self) -> String {
        match self.host.contains(':') {
            true => format!("[{}]:{}", self.host, self.port()),
            false => format!("{}:{}", self.host, self.port()),
        }
    }
}

pub struct SmbConnector {
    shared: Arc<Shared>,
}

struct Shared {
    target: SmbTarget,
    route: Route,
    interaction: Arc<dyn Interaction>,
    password: Mutex<Password>,
    /// Sessions whose connection is gone. The server may not have noticed, and then it keeps the
    /// files they had open locked, until somebody tells it.
    abandoned: SyncMutex<Vec<SessionId>>,
    /// How often something suggested that existing connections are dead.
    suspicions: watch::Sender<u64>,
}

#[derive(Default)]
struct Password {
    value: Option<Secret>,
    /// It has let us in before.
    proven: bool,
    /// Bumped each time a new value is recorded, so a stale refusal never clears a newer one.
    generation: u64,
}

enum Login<T = Client> {
    Done(T),
    /// Wrong user or password.
    Refused,
}

impl SmbConnector {
    pub fn new(target: SmbTarget, interaction: Arc<dyn Interaction>) -> Self {
        Self::through(Route::default(), target, interaction)
    }

    pub fn through(route: Route, target: SmbTarget, interaction: Arc<dyn Interaction>) -> Self {
        Self {
            shared: Arc::new(Shared {
                target,
                route,
                interaction,
                password: Mutex::default(),
                abandoned: SyncMutex::default(),
                suspicions: watch::Sender::new(0),
            }),
        }
    }
}

#[async_trait]
impl Connector for SmbConnector {
    async fn open(&self, _: Purpose) -> Result<Box<dyn Remote>> {
        Ok(Box::new(SmbRemote(self.shared.connect().await?)))
    }

    async fn open_bulk(&self) -> Result<Option<Arc<dyn BulkRemote>>> {
        Ok(Some(Arc::new(Bulk::open(self.shared.clone()).await?)))
    }

    fn suspect(&self) {
        self.shared.route.suspect();
        self.shared.suspicions.send_modify(|count| *count += 1);
    }

    async fn disconnect(&self) {
        self.shared.route.release().await;
    }
}

impl Shared {
    async fn connect(self: &Arc<Self>) -> Result<Server> {
        let previous = self.abandoned.lock().unwrap().pop();
        let result = self.login(previous).await;
        if result.is_err()
            && let Some(previous) = previous
        {
            self.abandon(previous);
        }
        let client = result?;
        // The server may use the same number again.
        self.abandoned.lock().unwrap().retain(|id| *id != client.session_id());
        Ok(Server::new(self.clone(), client))
    }

    async fn login(&self, previous: Option<SessionId>) -> Result<Client> {
        let Some(user) = &self.target.user else {
            return self.login_as_guest(previous).await;
        };
        self.login_with_password(user, |secret| async move {
            self.try_login(user, &secret, previous).await
        })
        .await
    }

    async fn login_with_password<T, F>(
        &self,
        user: &str,
        mut attempt: impl FnMut(Secret) -> F,
    ) -> Result<T>
    where
        F: std::future::Future<Output = Result<Login<T>>>,
    {
        let host = &self.target.host;
        let mut refused = None;
        if let Some((value, generation)) = self.proven_password().await {
            match attempt(value).await? {
                Login::Done(client) => return Ok(client),
                Login::Refused => refused = Some(generation),
            }
        }
        // Held throughout so that two connections never ask for the password at once.
        let mut password = self.password.lock().await;
        let mut retry = false;
        if let Some(failed) = refused {
            if password.generation == failed {
                password.value = None;
                password.proven = false;
            }
            if password.value.is_none() {
                retry = true;
            }
        }
        for _ in 0..PASSWORD_TRIES {
            // Ask before connecting. Servers hang up on clients that dawdle at the login.
            let value = match &password.value {
                Some(value) => value.clone(),
                None => {
                    let port = self.target.port();
                    let entered =
                        password::ask(&*self.interaction, user, host, port, retry).await?;
                    // Kept before trying it, so that a failure to connect does not mean asking again.
                    password.generation += 1;
                    password.value = Some(entered.clone());
                    password.proven = false;
                    entered
                }
            };
            match attempt(value).await? {
                Login::Done(client) => {
                    password.proven = true;
                    // Not above, where another connection may be trying a newer one by now.
                    self.interaction.accepted();
                    return Ok(client);
                }
                Login::Refused => {
                    password.value = None;
                    password.proven = false;
                }
            }
            retry = true;
        }
        Err(Error::new(
            ErrorKind::AuthenticationFailed,
            text!("{host} didn't accept the password for {user}"),
        ))
    }

    async fn proven_password(&self) -> Option<(Secret, u64)> {
        let password = self.password.lock().await;
        password.value.clone().filter(|_| password.proven).map(|value| (value, password.generation))
    }

    async fn login_as_guest(&self, previous: Option<SessionId>) -> Result<Client> {
        let host = &self.target.host;
        if self.target.encrypted {
            return Err(Error::new(
                ErrorKind::Unsupported,
                text!(
                    "guests cannot use encryption with {host}. Enter a user name, or choose \
                     unencrypted SMB; your files will be readable by others on the network"
                ),
            ));
        }
        // Some servers know guests by this name, others only take those who give none.
        for user in ["Guest", ""] {
            if let Login::Done(client) = self.try_login(user, "", previous).await? {
                return Ok(client);
            }
        }
        Err(Error::new(
            ErrorKind::AuthenticationFailed,
            text!("{host} does not let guests in. Enter a user name"),
        ))
    }

    async fn try_login(
        &self,
        user: &str,
        password: &str,
        previous: Option<SessionId>,
    ) -> Result<Login> {
        let host = &self.target.host;
        let (domain, name) = split_user(user);
        let is_direct = self.route.is_direct();
        let dialer = self.route.prepare(&*self.interaction).await?;
        let config = ClientConfig {
            addr: self.target.address(),
            timeout: CONNECT,
            username: name.into(),
            password: password.into(),
            domain: domain.into(),
            // `Session` does that, and knows what can be repeated.
            auto_reconnect: false,
            compression: false,
            response_timeout: Some(ANSWER),
            previous_session_id: previous,
            require_encryption: self.target.encrypted,
            // Shares that are on other servers would be looked for there, directly.
            dfs_enabled: is_direct,
            ..Default::default()
        };
        let connected = deadline(LOGIN, &text!("connecting to {host}"), async {
            if is_direct {
                return Ok(Client::connect(config).await);
            }
            let stream = deadline(CONNECT, &text!("connecting to {host}"), async {
                dialer.connect(host, self.target.port()).await
            })
            .await?;
            Ok(Client::through(stream, host, config).await)
        })
        .await?;
        let error = match connected {
            Ok(client) => return Ok(Login::Done(client)),
            Err(error) => error,
        };
        if matches!(error, smb2::Error::GuestSessionRefused { .. }) {
            return Ok(Login::Refused);
        }
        let reason = match error.status() {
            Some(NtStatus::LOGON_FAILURE) => return Ok(Login::Refused),
            // How servers say that they want to know who it is.
            Some(NtStatus::ACCESS_DENIED | NtStatus::ACCOUNT_DISABLED)
                if self.target.user.is_none() =>
            {
                return Ok(Login::Refused);
            }
            // Asking for another password would not help, and make it worse for a locked account.
            Some(NtStatus::ACCOUNT_LOCKED_OUT) => {
                text!(
                    "the account is locked, usually after too many wrong passwords. Try again later"
                )
            }
            Some(NtStatus::ACCOUNT_DISABLED) => text!("the account is disabled"),
            Some(NtStatus::ACCOUNT_EXPIRED) => text!("the account has expired"),
            Some(NtStatus::PASSWORD_EXPIRED | NtStatus::PASSWORD_MUST_CHANGE) => {
                text!("the account needs a new password, which has to be set on the server")
            }
            Some(NtStatus::INVALID_LOGON_HOURS) => {
                text!("the account may not be used at this time")
            }
            Some(NtStatus::INVALID_WORKSTATION) => {
                text!("the account may not be used from this computer")
            }
            Some(NtStatus::ACCOUNT_RESTRICTION) => {
                text!("the account may not be used over the network. It may not have a password")
            }
            _ => return Err(cannot_connect(host, &error)),
        };
        Err(Error::new(
            ErrorKind::AuthenticationFailed,
            text!("{host} didn't let {user} in: {reason}"),
        ))
    }

    fn abandon(&self, session: SessionId) {
        let mut abandoned = self.abandoned.lock().unwrap();
        if abandoned.len() == ABANDONED {
            abandoned.remove(0);
        }
        abandoned.push(session);
    }

    /// Makes the server let go of files that our own lost connections had open. Returns whether
    /// there may have been any.
    async fn end_abandoned(&self) -> bool {
        // Guests cannot do this, as anyone could be a guest.
        let (Some(user), Some((password, _))) = (&self.target.user, self.proven_password().await)
        else {
            return false;
        };
        let abandoned = std::mem::take(&mut *self.abandoned.lock().unwrap());
        // Only a login can end a session, and only one each.
        let endings =
            abandoned.into_iter().map(|session| self.try_login(user, &password, Some(session)));
        join_all(endings).await.iter().any(|ended| matches!(ended, Ok(Login::Done(_))))
    }
}

/// Windows writes `DOMAIN\user`, and addresses `DOMAIN;user`.
fn split_user(user: &str) -> (&str, &str) {
    user.split_once(['\\', ';']).unwrap_or(("", user))
}

fn cannot_connect(host: &str, error: &smb2::Error) -> Error {
    let (kind, message) = match error {
        smb2::Error::EncryptionRequired | smb2::Error::EncryptionUnavailable { .. } => (
            ErrorKind::Unsupported,
            text!(
                "{host} does not support encryption. To connect anyway, choose unencrypted SMB; \
                 your files will be readable by others on the network"
            ),
        ),
        smb2::Error::HostLookupFailed { source, .. } => {
            (ErrorKind::Unreachable, text!("cannot find {host}: {source}"))
        }
        smb2::Error::ConnectFailed { attempts, .. } => {
            let reason = match attempts.first().and_then(|attempt| attempt.error_kind) {
                Some(reason) => reason.to_string(),
                None => text!("it didn't respond"),
            };
            (ErrorKind::Unreachable, text!("cannot connect to {host}: {reason}"))
        }
        _ if error.status() == Some(NtStatus::REQUEST_NOT_ACCEPTED) => {
            (ErrorKind::Server, text!("{host} does not accept any more connections"))
        }
        _ => return translate(host, error),
    };
    Error::new(kind, message)
}

fn translate(what: impl std::fmt::Display, error: &smb2::Error) -> Error {
    let kind_and_reason = match error.status() {
        Some(NtStatus::DIRECTORY_NOT_EMPTY) => {
            (ErrorKind::NotEmpty, text!("the folder is not empty"))
        }
        Some(NtStatus::CANNOT_DELETE) => {
            (ErrorKind::PermissionDenied, text!("it is write-protected"))
        }
        Some(NtStatus::DELETE_PENDING) => {
            (ErrorKind::Server, text!("it is being deleted, but another program still has it open"))
        }
        Some(NtStatus::STOPPED_ON_SYMLINK) => {
            (ErrorKind::Unsupported, text!("the server leaves it to us to follow this link"))
        }
        Some(NtStatus::NOT_FOUND | NtStatus::BAD_NETWORK_PATH) => {
            (ErrorKind::NotFound, text!("not found"))
        }
        _ => match error.kind() {
            Reason::NotFound => (ErrorKind::NotFound, text!("not found")),
            Reason::AlreadyExists => (ErrorKind::AlreadyExists, text!("already exists")),
            Reason::AccessDenied => (ErrorKind::PermissionDenied, text!("permission denied")),
            Reason::AuthRequired | Reason::SigningRequired | Reason::GuestSessionRefused => (
                ErrorKind::PermissionDenied,
                text!("the server wants you to log in as somebody else"),
            ),
            Reason::SharingViolation => (ErrorKind::Server, text!("another program has it open")),
            Reason::IsADirectory => (ErrorKind::InvalidInput, text!("is a folder")),
            Reason::NotADirectory => (ErrorKind::InvalidInput, text!("is not a folder")),
            Reason::InvalidName => {
                (ErrorKind::InvalidInput, text!("the server does not allow this name"))
            }
            Reason::DiskFull => (ErrorKind::Server, text!("the server's disk is full 🫪")),
            Reason::FileChanged | Reason::ResumeRefused => {
                (ErrorKind::RemoteChanged, text!("was changed on the server in the meantime"))
            }
            Reason::TimedOut => (ErrorKind::TimedOut, text!("the server stopped responding")),
            Reason::SignatureInvalid | Reason::NegotiateValidationFailed => (
                ErrorKind::Untrusted,
                text!("an answer was damaged or tampered with on its way from the server"),
            ),
            Reason::DfsTargetNotAllowed => {
                let smb2::Error::DfsTargetNotAllowed { target, .. } = error else {
                    return Error::new(ErrorKind::Unsupported, format!("{what}: {error}"));
                };
                return Error::new(
                    ErrorKind::Unsupported,
                    text!("{what} is on another server. Connect to {target} to open it"),
                );
            }
            // All of these leave the connection in a state we cannot reason about.
            Reason::ConnectionLost
            | Reason::SessionExpired
            | Reason::Io
            | Reason::Cancelled
            | Reason::InvalidData => {
                return Error::lost(text!("{what}: the connection was lost ({error})"));
            }
            Reason::Unsupported => {
                (ErrorKind::Unsupported, text!("the server does not support this"))
            }
            _ => {
                let reason = match error.status() {
                    Some(status) => text!("the server refused ({status})"),
                    None => error.to_string(),
                };
                return Error::new(ErrorKind::Server, format!("{what}: {reason}"));
            }
        },
    };
    let (kind, reason) = kind_and_reason;
    Error::new(kind, format!("{what}: {reason}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SecretRequest;

    #[test]
    fn users_may_have_a_domain() {
        assert_eq!(split_user("alice"), ("", "alice"));
        assert_eq!(split_user(r"WORK\alice"), ("WORK", "alice"));
        assert_eq!(split_user("WORK;alice"), ("WORK", "alice"));
        assert_eq!(split_user("alice@work.example"), ("", "alice@work.example"));
    }

    #[test]
    fn addresses_have_a_port() {
        let address = |host: &str, port| {
            SmbTarget { host: host.into(), port, user: None, encrypted: true }.address()
        };
        assert_eq!(address("nas.local", None), "nas.local:445");
        assert_eq!(address("192.0.2.1", Some(4450)), "192.0.2.1:4450");
        assert_eq!(address("fe80::1", None), "[fe80::1]:445");
    }

    struct FixedInteraction {
        answers: SyncMutex<std::collections::VecDeque<String>>,
        retries: SyncMutex<Vec<bool>>,
        accepted: SyncMutex<usize>,
    }

    impl FixedInteraction {
        fn new(answers: &[&str]) -> Arc<Self> {
            Arc::new(Self {
                answers: SyncMutex::new(answers.iter().map(|s| (*s).to_owned()).collect()),
                retries: SyncMutex::new(Vec::new()),
                accepted: SyncMutex::default(),
            })
        }
    }

    #[async_trait]
    impl Interaction for FixedInteraction {
        async fn secret(&self, request: SecretRequest) -> Option<Secret> {
            let SecretRequest::Password { retry, .. } = request else {
                panic!("unexpected request: {request:?}");
            };
            self.retries.lock().unwrap().push(retry);
            self.answers.lock().unwrap().pop_front().map(Secret::new)
        }

        fn accepted(&self) {
            *self.accepted.lock().unwrap() += 1;
        }

        async fn trust(&self, _: crate::TrustQuestion) -> crate::TrustDecision {
            unreachable!()
        }
    }

    fn shared(interaction: Arc<dyn Interaction>) -> Arc<Shared> {
        Arc::new(Shared {
            target: SmbTarget {
                host: "nas.local".into(),
                port: None,
                user: Some("alice".into()),
                encrypted: true,
            },
            route: Route::default(),
            interaction,
            password: Mutex::default(),
            abandoned: SyncMutex::default(),
            suspicions: watch::Sender::new(0),
        })
    }

    #[tokio::test]
    async fn rejected_cached_password_is_not_submitted_twice() {
        let interaction = FixedInteraction::new(&["old", "new"]);
        let shared = shared(interaction.clone());

        let submitted = Arc::new(SyncMutex::new(Vec::new()));
        let submitted_clone = submitted.clone();
        shared
            .login_with_password("alice", |secret| {
                let submitted = submitted_clone.clone();
                async move {
                    submitted.lock().unwrap().push(secret.to_string());
                    Ok(if *secret == "old" { Login::Done(()) } else { Login::Refused })
                }
            })
            .await
            .unwrap();
        assert_eq!(*submitted.lock().unwrap(), ["old"]);
        assert_eq!(*interaction.retries.lock().unwrap(), [false]);

        // Password changes on the server: the cached password must be tried only once before
        // prompting with retry = true.
        submitted.lock().unwrap().clear();
        let submitted_clone = submitted.clone();
        shared
            .login_with_password("alice", |secret| {
                let submitted = submitted_clone.clone();
                async move {
                    submitted.lock().unwrap().push(secret.to_string());
                    Ok(if *secret == "new" { Login::Done(()) } else { Login::Refused })
                }
            })
            .await
            .unwrap();
        assert_eq!(*submitted.lock().unwrap(), ["old", "new"]);
        assert_eq!(*interaction.retries.lock().unwrap(), [false, true]);
    }

    #[tokio::test]
    async fn only_logins_with_what_was_entered_last_accept_it() {
        let interaction = FixedInteraction::new(&["old", "wrong", "new"]);
        let shared = shared(interaction.clone());
        let accepted = || *interaction.accepted.lock().unwrap();
        shared.login_with_password("alice", |_| async { Ok(Login::Done(())) }).await.unwrap();
        assert_eq!(accepted(), 1);

        // One connection still gets in with the old one, while another has to ask.
        let entered = tokio::sync::Notify::new();
        let slow = shared.login_with_password("alice", |secret| {
            assert_eq!(*secret, "old");
            async {
                entered.notified().await;
                Ok(Login::Done(()))
            }
        });
        let asking = shared.login_with_password("alice", |secret| {
            if *secret == "wrong" {
                entered.notify_one();
            }
            let accepted = &accepted;
            async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                assert_eq!(accepted(), 1, "nothing but {} was tried", *secret);
                Ok(if *secret == "new" { Login::Done(()) } else { Login::Refused })
            }
        });
        let (slow, asking) = tokio::join!(slow, asking);
        slow.unwrap();
        asking.unwrap();
        assert_eq!(accepted(), 2);
    }

    #[tokio::test]
    async fn stale_fast_path_refusal_preserves_newer_password() {
        let interaction = FixedInteraction::new(&["old", "new"]);
        let shared = shared(interaction.clone());

        // Seed proven password "old" (generation 1).
        shared.login_with_password("alice", |_| async { Ok(Login::Done(())) }).await.unwrap();

        // Simulate two connections starting with the old cached password concurrently:
        // Connection B gets refused, prompts for "new" (generation 2), and succeeds while
        // Connection A's attempt with "old" is still in flight.
        let gate = Arc::new(tokio::sync::Notify::new());
        let started = Arc::new(tokio::sync::Notify::new());
        let shared_a = shared.clone();
        let gate_a = gate.clone();
        let started_a = started.clone();
        let submitted_a = Arc::new(SyncMutex::new(Vec::new()));
        let submitted_a_clone = submitted_a.clone();
        let conn_a = tokio::spawn(async move {
            shared_a
                .login_with_password("alice", |secret| {
                    let submitted = submitted_a_clone.clone();
                    let started = started_a.clone();
                    let gate = gate_a.clone();
                    async move {
                        submitted.lock().unwrap().push(secret.to_string());
                        if *secret == "old" {
                            started.notify_one();
                            gate.notified().await;
                            Ok(Login::Refused)
                        } else {
                            Ok(Login::Done(()))
                        }
                    }
                })
                .await
                .unwrap();
        });

        started.notified().await;
        shared
            .login_with_password("alice", |secret| async move {
                Ok(if *secret == "new" { Login::Done(()) } else { Login::Refused })
            })
            .await
            .unwrap();
        gate.notify_one();
        conn_a.await.unwrap();

        // Connection A saw "new" under the lock and succeeded without prompting again.
        assert_eq!(*submitted_a.lock().unwrap(), ["old", "new"]);
        assert_eq!(*interaction.retries.lock().unwrap(), [false, true]);
    }
}
