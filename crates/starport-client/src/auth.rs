use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
};

use async_trait::async_trait;
use starport_core::{
    Error, ErrorKind, Interaction, JumpHost, Result, Secret, SecretRequest, TrustDecision,
    TrustQuestion,
};
use starport_text::text;
use tokio_util::sync::CancellationToken;

use crate::{Scheme, caught, detach, lock};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SecretPurpose {
    /// The scheme is part of it, because a password that was given for an encrypted connection must never
    /// go over one that is not.
    Password {
        user: String,
        host: String,
        port: u16,
        scheme: Scheme,
    },
    /// Separate from SSH authentication, even when the passwords happen to match.
    Sudo {
        user: String,
        host: String,
        port: u16,
    },
    KeyFile {
        path: String,
    },
    /// For a private key that the app has itself, by its stable identity.
    HeldKey {
        id: String,
    },
    /// For a Cryptomator vault, by its ID. That stays the same wherever the vault is, so this also works if
    /// it is on several servers.
    Vault {
        id: String,
    },
}

pub struct Answer {
    pub secret: Secret,
    /// Keep it for the next time, if it turns out to be right.
    pub remember: bool,
}

/// What came out when the system was to make sure that it is the owner of the device who is using it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Presence {
    Confirmed,
    /// It is somebody else, or they do not want to, or nobody is there to ask.
    Declined,
    /// The system has no way to tell, such as when the device does not have a passcode.
    Unavailable,
}

/// The app that has the dialogs, and access to wherever this system keeps secrets.
///
/// Whatever is no longer needed is dropped, and should then disappear from the screen.
#[async_trait]
pub trait Prompter: Send + Sync + 'static {
    /// Has the system make sure that it is the owner of the device who wants to connect, with a fingerprint or
    /// whatever else it has for that. Only called for servers that [need it](crate::Address::needs_presence).
    async fn confirm_presence(&self) -> Presence {
        Presence::Unavailable
    }
    async fn saved_secret(&self, purpose: &SecretPurpose) -> Option<Secret>;
    async fn save_secret(&self, purpose: &SecretPurpose, secret: &Secret);
    /// `None` cancels the connection attempt.
    ///
    /// `jump_host` is who wants to know, if that is not the server itself but one on the way there. It is what the
    /// user calls it.
    async fn secret(&self, request: SecretRequest, jump_host: Option<String>) -> Option<Answer>;
    /// Certificates that were accepted for good are up to the app.
    async fn trust(&self, question: TrustQuestion, jump_host: Option<String>) -> TrustDecision;
    /// Whether the user has accepted this for good, without asking them.
    async fn is_trusted(&self, question: &TrustQuestion) -> bool;
    /// The server let us in for the first time.
    async fn connected(&self);
}

/// A server on the way to another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hop {
    /// What the user calls it.
    pub title: String,
    pub host: JumpHost,
}

tokio::task_local! {
    /// Set while nobody is there to answer. Says afterwards whether somebody should have been.
    static UNATTENDED: Arc<AtomicBool>;
}

/// Does something without asking the user anything, for when they do not expect it. If something has to be
/// asked, it fails, and this also returns `true`.
pub(crate) async fn unattended<T>(work: impl Future<Output = T>) -> (T, bool) {
    let was_needed = Arc::new(AtomicBool::new(false));
    let result = UNATTENDED.scope(was_needed.clone(), work).await;
    (result, was_needed.load(SeqCst))
}

fn is_unattended() -> bool {
    UNATTENDED.try_with(|_| ()).is_ok()
}

/// Nothing goes on without the user.
fn needs_user() {
    let _ = UNATTENDED.try_with(|was_needed| was_needed.store(true, SeqCst));
}

/// Answers the questions of the core about one server: from what is saved where possible, and otherwise
/// by asking the user. Saves only what the server has accepted.
pub struct Authenticator {
    me: Weak<Self>,
    scheme: Scheme,
    /// If this is not for the server itself, but for one on the way there.
    jump_host: Option<String>,
    /// The servers to go through first. Private networks often use the same names, so that a password is for a
    /// server of that name does not say which.
    behind: Vec<Hop>,
    pub(crate) prompter: Arc<dyn Prompter>,
    /// To be saved once the server has accepted it, by purpose so that one question does not drop
    /// another.
    pending: Mutex<HashMap<SecretPurpose, Secret>>,
    /// Accepted, but not saved yet. The oldest comes first.
    saving: Mutex<VecDeque<(SecretPurpose, Secret)>>,
    closed: CancellationToken,
    is_established: AtomicBool,
    gate: Gate,
}

/// Keeps a server from being contacted before the user has confirmed that it is them. Once is enough, until they
/// disconnect.
struct Gate {
    is_open: AtomicBool,
    /// How often it has stayed closed after asking.
    refusals: AtomicUsize,
    /// Held while asking. Has the reason why it has stayed closed the last time.
    asking: tokio::sync::Mutex<Option<Error>>,
}

impl Gate {
    fn new(is_open: bool) -> Self {
        let is_open = AtomicBool::new(is_open);
        Self { is_open, refusals: AtomicUsize::new(0), asking: Default::default() }
    }
}

impl Authenticator {
    pub fn new(scheme: Scheme, prompter: Arc<dyn Prompter>) -> Arc<Self> {
        Self::behind(scheme, vec![], prompter)
    }

    /// For a server that is reached through these.
    pub fn behind(scheme: Scheme, hops: Vec<Hop>, prompter: Arc<dyn Prompter>) -> Arc<Self> {
        Self::make(scheme, None, hops, prompter, CancellationToken::new(), Gate::new(true))
    }

    /// The same, but if it `needs_presence`, only once the user has confirmed that it is them.
    pub(crate) fn guarding(
        scheme: Scheme,
        hops: Vec<Hop>,
        prompter: Arc<dyn Prompter>,
        needs_presence: bool,
    ) -> Arc<Self> {
        let gate = Gate::new(!needs_presence);
        Self::make(scheme, None, hops, prompter, CancellationToken::new(), gate)
    }

    fn make(
        scheme: Scheme,
        jump_host: Option<String>,
        behind: Vec<Hop>,
        prompter: Arc<dyn Prompter>,
        closed: CancellationToken,
        gate: Gate,
    ) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            me: me.clone(),
            scheme,
            jump_host,
            behind,
            prompter,
            pending: Mutex::default(),
            saving: Mutex::default(),
            closed,
            is_established: AtomicBool::new(false),
            gate,
        })
    }

    /// What secrets for this host are saved under.
    pub(crate) fn place(&self, host: &str) -> String {
        if self.behind.is_empty() {
            return host.to_owned();
        }
        // Never fall back to the old last-hop key. It may belong to a different route.
        let route: Vec<_> = self
            .behind
            .iter()
            .map(|hop| {
                let jump = &hop.host;
                (&jump.host, jump.port, &jump.user)
            })
            .collect();
        format!("{host} via {}", serde_json::to_string(&route).unwrap())
    }

    /// Sudo uses the existing login. Do not announce a new login or commit pending SSH secrets.
    pub(crate) fn elevated(prompter: Arc<dyn Prompter>) -> Arc<Self> {
        let auth = Self::new(Scheme::Sftp, prompter);
        auth.is_established.store(true, SeqCst);
        auth
    }

    /// Whether the server has answered yet. The core reconnects by itself, so this is not about any
    /// particular connection.
    pub fn is_established(&self) -> bool {
        self.is_established.load(SeqCst)
    }

    /// The outcome of anything that was asked of the server, which says whether it has let us in.
    pub fn note<T>(&self, result: &Result<T>) {
        match result {
            Ok(_) => {
                // Elsewhere, this may be thanks to a connection from before the question, while the
                // answer to it is yet to be tried.
                if self.scheme.is_s3() || self.scheme.is_webdav() {
                    self.keep_pending();
                }
                if !self.is_established.swap(true, SeqCst) {
                    let prompter = self.prompter.clone();
                    detach(async move { prompter.connected().await });
                }
            }
            Err(error) if error.kind == ErrorKind::AuthenticationFailed => {
                lock(&self.pending)
                    .retain(|purpose, _| matches!(purpose, SecretPurpose::Vault { .. }));
            }
            Err(_) => {}
        }
    }

    /// Saves what the server has accepted.
    fn keep_pending(&self) {
        // The server knows nothing about vaults.
        self.keep(|purpose| !matches!(purpose, SecretPurpose::Vault { .. }));
    }

    fn keep(&self, is_accepted: impl Fn(&SecretPurpose) -> bool) {
        let accepted: Vec<_> =
            lock(&self.pending).extract_if(|purpose, _| is_accepted(purpose)).collect();
        if accepted.is_empty() {
            return;
        }
        let is_idle = {
            let mut saving = lock(&self.saving);
            let is_idle = saving.is_empty();
            saving.extend(accepted);
            is_idle
        };
        if is_idle && let Some(this) = self.me.upgrade() {
            detach(this.save());
        }
    }

    /// One after another, so that the latest for the same purpose is the one that stays.
    async fn save(self: Arc<Self>) {
        loop {
            let Some((purpose, secret)) = lock(&self.saving).front().cloned() else { return };
            // If that goes wrong, the user is asked again next time. The others still get their turn.
            let _ = caught(self.prompter.save_secret(&purpose, &secret)).await;
            let mut saving = lock(&self.saving);
            saving.pop_front();
            if saving.is_empty() {
                return;
            }
        }
    }

    /// Takes back anything that is still being asked, now and from now on.
    pub fn close(&self) {
        self.closed.cancel();
    }

    pub fn is_closed(&self) -> bool {
        self.closed.is_cancelled()
    }

    /// What it is for, and whether the last answer was refused.
    fn purpose(&self, request: &SecretRequest) -> Option<(SecretPurpose, bool)> {
        match request {
            SecretRequest::Password { user, host, port, retry, .. } => {
                let (user, host) = (user.clone(), self.place(host));
                Some((
                    SecretPurpose::Password { user, host, port: *port, scheme: self.scheme },
                    *retry,
                ))
            }
            SecretRequest::KeyPassphrase { id: Some(id), retry, .. } => {
                Some((SecretPurpose::HeldKey { id: id.clone() }, *retry))
            }
            SecretRequest::KeyPassphrase { path, retry, .. } => {
                let path = path.to_string_lossy().into_owned();
                Some((SecretPurpose::KeyFile { path }, *retry))
            }
            SecretRequest::Vault { id, retry, .. } => {
                Some((SecretPurpose::Vault { id: id.clone() }, *retry))
            }
            SecretRequest::Challenge { .. } => None,
        }
    }

    async fn saved(&self, purpose: &SecretPurpose) -> Option<Secret> {
        let accepted = lock(&self.saving).iter().rev().find(|(p, _)| p == purpose).cloned();
        match accepted {
            Some((_, secret)) => Some(secret),
            None => self.prompter.saved_secret(purpose).await,
        }
    }

    async fn unless_closed<T>(&self, answer: impl Future<Output = Option<T>>) -> Option<T> {
        self.closed.run_until_cancelled(answer).await.flatten()
    }
}

#[async_trait]
impl Interaction for Authenticator {
    async fn admit(&self) -> Result<()> {
        let gate = &self.gate;
        if gate.is_open.load(SeqCst) {
            return Ok(());
        }
        let declined = || {
            let message = text!("this server only connects after you confirm that it is you");
            Error::new(ErrorKind::Cancelled, message)
        };
        if is_unattended() {
            needs_user();
            return Err(declined());
        }
        let refusals = gate.refusals.load(SeqCst);
        let asking = async {
            let mut last = gate.asking.lock().await;
            if gate.is_open.load(SeqCst) {
                return Some(Ok(()));
            }
            // Several things may have wanted to connect at the same time. The answer is for all of them.
            if gate.refusals.load(SeqCst) != refusals
                && let Some(error) = &*last
            {
                return Some(Err(error.clone()));
            }
            let error = match self.prompter.confirm_presence().await {
                Presence::Confirmed => {
                    gate.is_open.store(true, SeqCst);
                    return Some(Ok(()));
                }
                Presence::Declined => declined(),
                Presence::Unavailable => Error::new(
                    ErrorKind::AuthenticationFailed,
                    text!(
                        "This server only connects after you confirm that it is you, but this device cannot \
                         check that right now. Make sure that a screen lock is set up, and try again."
                    ),
                ),
            };
            *last = Some(error.clone());
            gate.refusals.fetch_add(1, SeqCst);
            Some(Err(error))
        };
        self.unless_closed(asking).await.unwrap_or_else(|| Err(declined()))
    }

    async fn secret(&self, request: SecretRequest) -> Option<Secret> {
        let purpose = self.purpose(&request);
        // Whatever was entered before is out of the question, or this would not be asked.
        if let Some((purpose, _)) = &purpose {
            lock(&self.pending).remove(purpose);
        }
        // One that was just refused is not worth another try.
        if let Some((purpose, false)) = &purpose
            && let Some(saved) = self.unless_closed(self.saved(purpose)).await
        {
            return Some(saved);
        }
        if is_unattended() {
            needs_user();
            return None;
        }
        let answer =
            self.unless_closed(self.prompter.secret(request, self.jump_host.clone())).await?;
        if let Some((purpose, _)) = purpose
            && answer.remember
        {
            lock(&self.pending).insert(purpose, answer.secret.clone());
        }
        Some(answer.secret)
    }

    fn accepted(&self) {
        self.keep_pending();
    }

    fn unlocked(&self, vault: &str) {
        self.keep(|purpose| matches!(purpose, SecretPurpose::Vault { id } if id == vault));
    }

    async fn trust(&self, question: TrustQuestion) -> TrustDecision {
        if is_unattended() {
            if self.prompter.is_trusted(&question).await {
                return TrustDecision::Always;
            }
            needs_user();
            return TrustDecision::Reject;
        }
        let answer = async { Some(self.prompter.trust(question, self.jump_host.clone()).await) };
        self.unless_closed(answer).await.unwrap_or(TrustDecision::Reject)
    }

    /// A new one each time, so that what another server accepts has no effect on what is saved for this.
    fn for_jump(&self, names: &[JumpHost]) -> Option<Arc<dyn Interaction>> {
        let position = self.behind.iter().position(|hop| names.contains(&hop.host));
        // If it is not one of ours, the SSH configuration has it from somewhere.
        let title = match position {
            Some(position) => self.behind[position].title.clone(),
            None => names.first()?.host.clone(),
        };
        let behind = self.behind[..position.unwrap_or(0)].to_vec();
        let (prompter, closed) = (self.prompter.clone(), self.closed.clone());
        // Nobody gets as far as this before the gate of the server itself is open.
        let gate = Gate::new(true);
        Some(Self::make(Scheme::Sftp, Some(title), behind, prompter, closed, gate))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use starport_core::Error;

    use super::*;

    #[derive(Default)]
    struct Stub {
        answers: Mutex<VecDeque<(&'static str, bool)>>,
        saved: Mutex<HashMap<SecretPurpose, String>>,
        log: Mutex<Vec<String>>,
        /// Leaves questions open.
        is_away: bool,
        is_slow: bool,
        /// Cannot save this one.
        is_broken_for: Option<&'static str>,
        /// What to say about who is there, one after another.
        presence: Mutex<VecDeque<Presence>>,
    }

    #[async_trait]
    impl Prompter for Stub {
        async fn confirm_presence(&self) -> Presence {
            lock(&self.log).push("confirm".into());
            if self.is_away {
                std::future::pending::<()>().await;
            }
            // Long enough for others to come in the meantime.
            tokio::time::sleep(Duration::from_millis(10)).await;
            lock(&self.presence).pop_front().expect("not asked that often")
        }

        async fn saved_secret(&self, purpose: &SecretPurpose) -> Option<Secret> {
            lock(&self.saved).get(purpose).cloned().map(Secret::new)
        }

        async fn save_secret(&self, purpose: &SecretPurpose, secret: &Secret) {
            if self.is_slow {
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
            assert_ne!(self.is_broken_for, Some(secret.as_str()));
            lock(&self.log).push(format!("saved {}", secret.as_str()));
            lock(&self.saved).insert(purpose.clone(), secret.to_string());
        }

        async fn secret(&self, _: SecretRequest, jump_host: Option<String>) -> Option<Answer> {
            if let Some(host) = jump_host {
                lock(&self.log).push(format!("by {host}"));
            }
            if self.is_away {
                std::future::pending::<()>().await;
            }
            lock(&self.log).push("asked".into());
            let (secret, remember) = lock(&self.answers).pop_front()?;
            Some(Answer { secret: Secret::new(secret.into()), remember })
        }

        async fn trust(&self, _: TrustQuestion, _: Option<String>) -> TrustDecision {
            std::future::pending().await
        }

        async fn is_trusted(&self, _: &TrustQuestion) -> bool {
            false
        }

        async fn connected(&self) {
            lock(&self.log).push("connected".into());
        }
    }

    impl Stub {
        fn answering(answers: &[(&'static str, bool)]) -> Self {
            Self { answers: Mutex::new(answers.iter().copied().collect()), ..Self::default() }
        }

        fn log(&self) -> Vec<String> {
            std::mem::take(&mut lock(&self.log))
        }

        async fn until(&self, is_true: impl Fn(&Self) -> bool) {
            for _ in 0..400 {
                if is_true(self) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            panic!("that never happened");
        }
    }

    fn password(port: u16, retry: bool) -> SecretRequest {
        let (user, host) = ("alice".into(), "example.org".into());
        SecretRequest::Password { user, host, port, attempts: vec![], retry }
    }

    fn passphrase(id: Option<&str>, retry: bool) -> SecretRequest {
        SecretRequest::KeyPassphrase { path: "/keys/work".into(), id: id.map(Into::into), retry }
    }

    fn challenge() -> SecretRequest {
        SecretRequest::Challenge {
            host: "example.org".into(),
            instructions: String::new(),
            prompt: "Code: ".into(),
            echo: true,
        }
    }

    async fn ask(auth: &Authenticator, request: SecretRequest) -> Option<String> {
        auth.secret(request).await.map(|secret| secret.to_string())
    }

    fn key(scheme: Scheme, port: u16) -> SecretPurpose {
        SecretPurpose::Password { user: "alice".into(), host: "example.org".into(), port, scheme }
    }

    #[tokio::test]
    async fn plain_ftp_never_gets_a_password_that_was_given_for_tls() {
        let stub = Arc::new(Stub::default());
        for scheme in [Scheme::FtpTls, Scheme::FtpImplicitTls] {
            lock(&stub.saved).insert(key(scheme, 21), "secret".into());
        }
        let plain = Authenticator::new(Scheme::FtpUnencrypted, stub.clone());
        assert_eq!(ask(&plain, password(21, false)).await, None);
        assert_eq!(stub.log(), ["asked"]);
        let encrypted = Authenticator::new(Scheme::FtpTls, stub.clone());
        assert_eq!(ask(&encrypted, password(21, false)).await.as_deref(), Some("secret"));
        assert!(stub.log().is_empty());
    }

    #[tokio::test]
    async fn other_questions_do_not_discard_what_is_not_saved_yet() {
        let answers = [("key", true), ("password", true), ("123456", true)];
        let stub = Arc::new(Stub::answering(&answers));
        let auth = Authenticator::new(Scheme::Sftp, stub.clone());
        ask(&auth, passphrase(None, false)).await.unwrap();
        ask(&auth, password(2222, false)).await.unwrap();
        ask(&auth, challenge()).await.unwrap();
        assert!(lock(&stub.saved).is_empty(), "nobody has accepted it yet");
        auth.accepted();
        stub.until(|stub| lock(&stub.saved).len() == 2).await;
        let saved = lock(&stub.saved);
        assert_eq!(saved[&SecretPurpose::KeyFile { path: "/keys/work".into() }], "key");
        assert_eq!(saved[&key(Scheme::Sftp, 2222)], "password");
    }

    #[tokio::test]
    async fn letting_us_in_says_nothing_about_vaults() {
        let stub = Arc::new(Stub::answering(&[("wrong", true), ("right", true), ("server", true)]));
        let auth = Authenticator::new(Scheme::S3, stub.clone());
        let vault = |retry| {
            let (folder, id) = ("/files/vault".into(), "1".into());
            SecretRequest::Vault { folder, id, retry }
        };
        ask(&auth, vault(false)).await.unwrap();
        auth.note(&Ok(()));
        auth.accepted();
        assert!(lock(&auth.saving).is_empty());
        ask(&auth, vault(true)).await.unwrap();
        ask(&auth, password(443, false)).await.unwrap();
        auth.unlocked("2");
        assert!(lock(&auth.saving).is_empty());
        auth.unlocked("1");
        stub.until(|stub| !lock(&stub.saved).is_empty()).await;
        assert_eq!(
            *lock(&stub.saved),
            [(SecretPurpose::Vault { id: "1".into() }, "right".into())].into()
        );
        assert_eq!(ask(&auth, vault(false)).await.as_deref(), Some("right"));
    }

    #[tokio::test]
    async fn refused_secrets_are_neither_tried_again_nor_saved() {
        let stub = Arc::new(Stub::answering(&[("wrong", true), ("right", false), ("new", true)]));
        lock(&stub.saved).insert(key(Scheme::Sftp, 22), "old".into());
        let auth = Authenticator::new(Scheme::Sftp, stub.clone());
        assert_eq!(ask(&auth, password(22, false)).await.as_deref(), Some("old"));
        assert_eq!(ask(&auth, password(22, true)).await.as_deref(), Some("wrong"));
        assert_eq!(ask(&auth, password(22, true)).await.as_deref(), Some("right"));
        auth.accepted();
        assert!(lock(&auth.saving).is_empty());
        assert_eq!(ask(&auth, password(22, true)).await.as_deref(), Some("new"));
        auth.note::<()>(&Err(Error::new(ErrorKind::ConnectionLost, "")));
        assert_eq!(lock(&auth.pending).len(), 1, "that says nothing about the password");
        auth.note::<()>(&Err(Error::new(ErrorKind::AuthenticationFailed, "")));
        auth.accepted();
        assert!(lock(&auth.saving).is_empty() && lock(&auth.pending).is_empty());
        assert_eq!(lock(&stub.saved)[&key(Scheme::Sftp, 22)], "old");
    }

    #[tokio::test]
    async fn what_other_connections_do_says_nothing_about_a_new_password() {
        for scheme in [Scheme::Sftp, Scheme::Smb, Scheme::FtpTls] {
            let stub = Arc::new(Stub::answering(&[("wrong", true), ("right", true)]));
            lock(&stub.saved).insert(key(scheme, 22), "old".into());
            let auth = Authenticator::new(scheme, stub.clone());
            ask(&auth, password(22, false)).await.unwrap();
            auth.accepted();
            // The password was changed. That takes a new connection to find out.
            assert_eq!(ask(&auth, password(22, true)).await.as_deref(), Some("wrong"));
            auth.note(&Ok(()));
            assert!(lock(&auth.saving).is_empty(), "that was the other connection");
            assert_eq!(ask(&auth, password(22, true)).await.as_deref(), Some("right"));
            auth.accepted();
            stub.until(|stub| lock(&stub.saved)[&key(scheme, 22)] == "right").await;
            assert!(!stub.log().contains(&"saved wrong".into()));
        }
    }

    #[tokio::test]
    async fn without_logins_the_first_success_is_what_counts() {
        for scheme in [Scheme::S3, Scheme::WebdavUnencrypted] {
            let stub = Arc::new(Stub::answering(&[("secret", true)]));
            let auth = Authenticator::new(scheme, stub.clone());
            ask(&auth, password(443, false)).await.unwrap();
            auth.note(&Ok(()));
            stub.until(|stub| lock(&stub.saved).contains_key(&key(scheme, 443))).await;
        }
    }

    #[tokio::test]
    async fn later_logins_are_remembered_as_well() {
        let mut stub = Stub::answering(&[("first", true), ("second", true)]);
        stub.is_slow = true;
        let stub = Arc::new(stub);
        let auth = Authenticator::new(Scheme::Sftp, stub.clone());
        ask(&auth, passphrase(Some("1"), false)).await.unwrap();
        assert!(!auth.is_established());
        auth.accepted();
        auth.note(&Ok(()));
        assert!(auth.is_established());
        // Another connection may be made before it is saved.
        assert_eq!(ask(&auth, passphrase(Some("1"), false)).await.as_deref(), Some("first"));
        ask(&auth, passphrase(Some("1"), true)).await.unwrap();
        auth.accepted();
        auth.note(&Ok(()));
        stub.until(|_| lock(&auth.saving).is_empty()).await;
        let log = stub.log();
        assert_eq!(log.iter().filter(|line| *line == "connected").count(), 1);
        assert!(log.ends_with(&["saved second".into()]), "{log:?}");
        assert_eq!(lock(&stub.saved)[&SecretPurpose::HeldKey { id: "1".into() }], "second");
    }

    #[tokio::test]
    async fn failing_to_save_one_does_not_keep_the_next_from_being_saved() {
        let mut stub = Stub::answering(&[("first", true), ("second", true)]);
        stub.is_broken_for = Some("first");
        let stub = Arc::new(stub);
        let auth = Authenticator::new(Scheme::Sftp, stub.clone());
        ask(&auth, password(22, false)).await.unwrap();
        auth.accepted();
        stub.until(|_| lock(&auth.saving).is_empty()).await;
        ask(&auth, password(22, false)).await.unwrap();
        auth.accepted();
        stub.until(|stub| !lock(&stub.saved).is_empty()).await;
        assert_eq!(lock(&stub.saved)[&key(Scheme::Sftp, 22)], "second");
    }

    #[tokio::test]
    async fn those_on_the_way_have_their_own_secrets() {
        let answers = [("one", true), ("two", true), ("three", true)];
        let stub = Arc::new(Stub::answering(&answers));
        let host = |host: &str, port| JumpHost { host: host.into(), user: None, port };
        let hop = |name: &str| Hop { title: name.to_uppercase(), host: host(name, None) };
        let hops = vec![hop("gate"), hop("bastion")];
        let auth = Authenticator::behind(Scheme::Smb, hops, stub.clone());
        // Even if all of them happen to have the same name.
        for (index, name) in ["gate", "bastion"].into_iter().enumerate() {
            // Somebody else may have come first, and calls it something else.
            let names = [host("10.0.0.5", None), host(name, None)];
            let jump = auth.for_jump(&names).unwrap();
            jump.secret(password(22, false)).await.unwrap();
            assert_eq!(stub.log(), [format!("by {}", name.to_uppercase()), "asked".into()]);
            auth.accepted();
            assert_eq!(lock(&stub.saved).len(), index);
            jump.accepted();
            // Including what is written down after that.
            stub.until(|stub| lock(&stub.log).pop().is_some()).await;
        }
        ask(&auth, password(445, false)).await.unwrap();
        auth.accepted();
        stub.until(|stub| lock(&stub.saved).len() == 3).await;
        let secret = |host: &str, port, scheme| {
            let (user, host) = ("alice".into(), host.into());
            lock(&stub.saved)[&SecretPurpose::Password { user, host, port, scheme }].clone()
        };
        assert_eq!(secret("example.org", 22, Scheme::Sftp), "one");
        assert_eq!(secret(r#"example.org via [["gate",null,null]]"#, 22, Scheme::Sftp), "two");
        assert_eq!(
            secret(
                r#"example.org via [["gate",null,null],["bastion",null,null]]"#,
                445,
                Scheme::Smb
            ),
            "three"
        );

        // The same host is not enough to be the same server.
        stub.log();
        lock(&stub.answers).push_back(("four", false));
        let other = auth.for_jump(&[host("bastion", Some(2200))]).unwrap();
        other.secret(challenge()).await.unwrap();
        assert_eq!(stub.log(), ["by bastion", "asked"]);

        auth.close();
        let gate = auth.for_jump(&[host("gate", None)]).unwrap();
        assert!(gate.secret(challenge()).await.is_none());
    }

    fn guarded(stub: &Arc<Stub>) -> Arc<Authenticator> {
        Authenticator::guarding(Scheme::Sftp, vec![], stub.clone(), true)
    }

    #[tokio::test]
    async fn presence_is_confirmed_once_for_everybody() {
        let answers = [Presence::Declined, Presence::Unavailable, Presence::Confirmed];
        let stub = Arc::new(Stub { presence: Mutex::new(answers.into()), ..Stub::default() });
        let auth = guarded(&stub);
        let kind = |result: Result<()>| result.map_err(|error| error.kind);
        for expected in
            [Err(ErrorKind::Cancelled), Err(ErrorKind::AuthenticationFailed), Ok(()), Ok(())]
        {
            let (one, other) = tokio::join!(auth.admit(), auth.admit());
            assert_eq!((kind(one), kind(other)), (expected, expected));
        }
        assert_eq!(stub.log(), ["confirm"; 3]);

        let open = Authenticator::new(Scheme::Sftp, stub.clone());
        open.admit().await.unwrap();
        assert!(stub.log().is_empty());
    }

    #[tokio::test]
    async fn nobody_is_asked_to_confirm_what_they_do_not_expect() {
        let stub = Arc::new(Stub {
            presence: Mutex::new([Presence::Confirmed].into()),
            ..Stub::default()
        });
        let auth = guarded(&stub);
        let (result, was_needed) = unattended(auth.admit()).await;
        assert_eq!(result.unwrap_err().kind, ErrorKind::Cancelled);
        assert!(was_needed && stub.log().is_empty());
        auth.admit().await.unwrap();
        let (result, was_needed) = unattended(auth.admit()).await;
        assert!(result.is_ok() && !was_needed);
    }

    #[tokio::test]
    async fn closing_takes_back_the_wish_for_a_confirmation() {
        let auth = guarded(&Arc::new(Stub { is_away: true, ..Stub::default() }));
        let closing = async {
            tokio::task::yield_now().await;
            auth.close();
        };
        let (result, ()) = tokio::join!(auth.admit(), closing);
        assert_eq!(result.unwrap_err().kind, ErrorKind::Cancelled);
        assert!(auth.admit().await.is_err());
    }

    #[tokio::test]
    async fn closing_takes_questions_back() {
        let stub = Arc::new(Stub { is_away: true, ..Stub::default() });
        let auth = Authenticator::new(Scheme::Sftp, stub);
        let question = TrustQuestion::Certificate {
            host: String::new(),
            fingerprint: String::new(),
            problem: String::new(),
        };
        let asking = async { tokio::join!(ask(&auth, password(22, false)), auth.trust(question)) };
        let closing = async {
            tokio::task::yield_now().await;
            auth.close();
        };
        let ((secret, trust), ()) = tokio::join!(asking, closing);
        assert_eq!((secret, trust), (None, TrustDecision::Reject));
    }
}
