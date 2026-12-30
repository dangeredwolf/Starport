use std::{fmt, path::PathBuf, sync::Arc};

use async_trait::async_trait;
use starport_text::text;
use zeroize::Zeroizing;

use crate::Result;

/// Wiped from memory when dropped.
pub type Secret = Zeroizing<String>;

/// Everything the core may ask of whoever is driving it. A Mac app answers with sheets and the
/// Keychain, the command-line client with the terminal.
///
/// No network deadline runs while a question is open.
#[async_trait]
pub trait Interaction: Send + Sync {
    /// Whether to contact the server at all. A [`Session`](crate::Session) wants to know every time before it
    /// uses the network or a connection that is already there, so this should not take long once it is settled.
    async fn admit(&self) -> Result<()> {
        Ok(())
    }

    /// `None` cancels the connection attempt.
    async fn secret(&self, request: SecretRequest) -> Option<Secret>;

    /// A login has succeeded, and with it whatever secrets were last given for it. Other connections
    /// may have been working all along, so that something else succeeds does not say as much.
    ///
    /// Not called for S3 and WebDAV, which have no logins. There, the first thing that succeeds is what
    /// proves a secret right, and nothing is asked after that.
    fn accepted(&self) {}

    /// The last secret that was given for the vault with this ID was its password.
    fn unlocked(&self, _vault: &str) {}

    async fn trust(&self, question: TrustQuestion) -> TrustDecision;

    /// Who answers questions of a server that is only on the way. It has nothing to do with the one behind it, so
    /// neither do its secrets. Without an answer, it is this one.
    ///
    /// Others may be sharing the connection to it. So `names` is everything that it was asked for as, the oldest
    /// first, and there is at least one.
    fn for_jump(&self, _names: &[JumpHost]) -> Option<Arc<dyn Interaction>> {
        None
    }
}

/// How somebody has asked for an SSH server that is on the way, before the SSH configuration had its say.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JumpHost {
    pub host: String,
    pub user: Option<String>,
    pub port: Option<u16>,
}

#[derive(Debug, Clone)]
pub enum SecretRequest {
    Password {
        user: String,
        host: String,
        /// The effective port, including overrides in SSH configuration.
        port: u16,
        /// Everything tried first and why it did not work. Show this: "why am I being asked for
        /// a password?" should never be a mystery.
        attempts: Vec<AuthAttempt>,
        /// The previous answer to this question was refused.
        retry: bool,
    },
    /// Only asked once the server has confirmed that this key would let the user in. For keys that
    /// the app holds itself, `path` is the display name and `id` is its stable identity.
    KeyPassphrase { path: PathBuf, id: Option<String>, retry: bool },
    /// A question worded by the server, such as a one-time code.
    Challenge { host: String, instructions: String, prompt: String, echo: bool },
    /// For a Cryptomator vault that is about to be opened, see [`vault`](crate::vault). This has nothing to
    /// do with logging in, and the server never gets to see it. `folder` is where the vault is, and `id`
    /// tells it from others wherever it is moved to.
    Vault { folder: String, id: String, retry: bool },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthAttempt {
    /// For example `~/.ssh/id_ed25519` or `work laptop (SSH agent)`.
    pub credential: String,
    pub outcome: AttemptOutcome,
}

impl fmt::Display for AuthAttempt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let outcome = match &self.outcome {
            AttemptOutcome::Refused => text!("refused by the server"),
            AttemptOutcome::Unusable(reason) => reason.clone(),
            AttemptOutcome::AcceptedMoreRequired => text!("accepted, but not sufficient"),
        };
        write!(f, "{}: {outcome}", self.credential)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttemptOutcome {
    /// The server does not accept this credential.
    Refused,
    /// We couldn't use it, for example because the file is unreadable.
    Unusable(String),
    /// Accepted, but the server wants another factor as well.
    AcceptedMoreRequired,
}

#[derive(Debug, Clone)]
pub enum TrustQuestion {
    /// First contact with this SSH server.
    UnknownHost {
        host: String,
        algorithm: String,
        fingerprint: String,
        /// We know this host only by keys of these outdated types, which cannot be checked anymore.
        known_algorithms: Vec<String>,
    },
    /// The system does not trust this server's TLS certificate.
    Certificate { host: String, fingerprint: String, problem: String },
    /// The SSH configuration says to run this program to get to the server. If it does so once, it may do so
    /// again until the session ends.
    Command { host: String, command_line: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustDecision {
    Reject,
    /// Until this [`Session`](crate::Session) ends.
    Once,
    /// SSH keys go in `known_hosts`. Certificates are the app's to store; here it means `Once`.
    Always,
}
