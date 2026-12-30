//! Questions for the user.

use std::sync::Arc;

use async_trait::async_trait;
use starport_client::{Presence, SecretPurpose, caught};
use starport_core::{Secret, TrustDecision, TrustQuestion};

use crate::Scheme;

#[uniffi::remote(Enum)]
pub enum SecretPurpose {
    /// The scheme is part of it, because a password that was given for an encrypted connection must
    /// never go over one that is not.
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
    /// For a Cryptomator vault, by its ID. That stays the same wherever the vault is.
    Vault {
        id: String,
    },
}

/// What came out when the system was to make sure that it is the owner of the device who is using it.
#[uniffi::remote(Enum)]
pub enum Presence {
    Confirmed,
    /// It is somebody else, or they do not want to, or nobody is there to ask.
    Declined,
    /// The system has no way to tell, such as when the device does not have a passcode.
    Unavailable,
}

#[derive(uniffi::Record)]
pub struct SecretAnswer {
    pub secret: String,
    /// Keep it for the next time, once the server has accepted it.
    pub remember: bool,
}

/// Implemented by the app, which has the dialogs and access to wherever the system keeps secrets.
/// Answers may take as long as they need. If they are no longer needed, the task giving them is
/// cancelled.
#[uniffi::export(with_foreign)]
#[async_trait]
pub trait Prompter: Send + Sync {
    /// Has the system make sure that it is the owner of the device who wants to connect. Only called for servers
    /// that need it, see `ServerAddress.needs_presence`, and not again once it was confirmed.
    async fn confirm_presence(&self) -> Presence;
    async fn saved_secret(&self, purpose: SecretPurpose) -> Option<String>;
    /// Only called for what the server has accepted.
    async fn save_secret(&self, purpose: SecretPurpose, secret: String);
    /// Only called if there is nothing saved, or if that was refused. `None` cancels the connection
    /// attempt. `jump_host` is who wants to know, if that is not the server itself but one on the way there.
    async fn secret(
        &self,
        request: SecretRequest,
        jump_host: Option<String>,
    ) -> Option<SecretAnswer>;
    /// Certificates that were accepted for good are up to the app.
    async fn trust(&self, question: TrustQuestion, jump_host: Option<String>) -> TrustDecision;
    /// Whether the user has accepted this for good, without asking them.
    async fn is_trusted(&self, question: TrustQuestion) -> bool;
    /// The server let us in for the first time.
    async fn connected(&self);
}

#[uniffi::remote(Enum)]
pub enum TrustDecision {
    Reject,
    Once,
    Always,
}

#[derive(uniffi::Enum)]
pub enum SecretRequest {
    /// `attempts` says what was tried first and why it did not work, one sentence each.
    Password { user: String, host: String, port: u16, attempts: Vec<String>, retry: bool },
    /// The server has already confirmed that this key would let the user in. For held keys, `id`
    /// is its stable identity and `path` is its display name.
    KeyPassphrase { path: String, id: Option<String>, retry: bool },
    /// A question worded by the server, such as a one-time code.
    Challenge { host: String, instructions: String, prompt: String, echo: bool },
    /// To open the Cryptomator vault in `folder`. The server never gets to see this.
    Vault { folder: String, id: String, retry: bool },
}

impl From<starport_core::SecretRequest> for SecretRequest {
    fn from(request: starport_core::SecretRequest) -> Self {
        match request {
            starport_core::SecretRequest::Password { user, host, port, attempts, retry } => {
                let attempts = attempts.iter().map(ToString::to_string).collect();
                Self::Password { user, host, port, attempts, retry }
            }
            starport_core::SecretRequest::KeyPassphrase { path, id, retry } => {
                Self::KeyPassphrase { path: super::lossy_text(&path), id, retry }
            }
            starport_core::SecretRequest::Challenge { host, instructions, prompt, echo } => {
                Self::Challenge { host, instructions, prompt, echo }
            }
            starport_core::SecretRequest::Vault { folder, id, retry } => {
                Self::Vault { folder, id, retry }
            }
        }
    }
}

#[uniffi::remote(Enum)]
pub enum TrustQuestion {
    /// First contact with this SSH server. `known_algorithms` lists the outdated types
    /// of key that we know it by, which cannot be checked anymore.
    UnknownHost {
        host: String,
        algorithm: String,
        fingerprint: String,
        known_algorithms: Vec<String>,
    },
    /// The system does not trust this server's TLS certificate. Remembering is up to the app.
    Certificate { host: String, fingerprint: String, problem: String },
    /// The SSH configuration wants this command to be run to connect to the server. It may do anything on
    /// this computer.
    Command { host: String, command_line: String },
}

/// Whatever an app throws arrives here as a panic. The core may be in the middle of something, so it gets
/// an answer it knows what to do with instead.
pub(crate) struct Questions(pub Arc<dyn Prompter>);

#[async_trait]
impl starport_client::Prompter for Questions {
    async fn confirm_presence(&self) -> Presence {
        caught(self.0.confirm_presence()).await.unwrap_or(Presence::Unavailable)
    }

    async fn saved_secret(&self, purpose: &SecretPurpose) -> Option<Secret> {
        caught(self.0.saved_secret(purpose.clone())).await.ok()?.map(Secret::new)
    }

    async fn save_secret(&self, purpose: &SecretPurpose, secret: &Secret) {
        let _ = caught(self.0.save_secret(purpose.clone(), secret.to_string())).await;
    }

    async fn secret(
        &self,
        request: starport_core::SecretRequest,
        jump_host: Option<String>,
    ) -> Option<starport_client::Answer> {
        let answer = caught(self.0.secret(request.into(), jump_host)).await.ok()?;
        let SecretAnswer { secret, remember } = answer?;
        Some(starport_client::Answer { secret: Secret::new(secret), remember })
    }

    async fn is_trusted(&self, question: &TrustQuestion) -> bool {
        caught(self.0.is_trusted(question.clone())).await.unwrap_or(false)
    }

    async fn trust(&self, question: TrustQuestion, jump_host: Option<String>) -> TrustDecision {
        caught(self.0.trust(question, jump_host)).await.unwrap_or(TrustDecision::Reject)
    }

    async fn connected(&self) {
        let _ = caught(self.0.connected()).await;
    }
}

#[cfg(test)]
mod tests {
    use starport_client::Prompter as _;

    use super::*;

    /// What a foreign exception looks like from here.
    struct Broken;

    #[async_trait]
    impl Prompter for Broken {
        async fn confirm_presence(&self) -> Presence {
            panic!("broken")
        }
        async fn saved_secret(&self, _: SecretPurpose) -> Option<String> {
            panic!("broken")
        }
        async fn save_secret(&self, _: SecretPurpose, _: String) {
            panic!("broken")
        }
        async fn secret(&self, _: SecretRequest, _: Option<String>) -> Option<SecretAnswer> {
            panic!("broken")
        }
        async fn is_trusted(&self, _: TrustQuestion) -> bool {
            panic!("broken")
        }
        async fn trust(&self, _: TrustQuestion, _: Option<String>) -> TrustDecision {
            panic!("broken")
        }
        async fn connected(&self) {
            panic!("broken")
        }
    }

    #[tokio::test]
    async fn without_an_answer_the_safe_one_counts() {
        let questions = Questions(Arc::new(Broken));
        assert_ne!(questions.confirm_presence().await, Presence::Confirmed);
        let purpose = SecretPurpose::HeldKey { id: "1".into() };
        assert!(questions.saved_secret(&purpose).await.is_none());
        questions.save_secret(&purpose, &Secret::new("secret".into())).await;
        let request = starport_core::SecretRequest::Challenge {
            host: String::new(),
            instructions: String::new(),
            prompt: String::new(),
            echo: false,
        };
        assert!(questions.secret(request, None).await.is_none());
        let question = TrustQuestion::Certificate {
            host: String::new(),
            fingerprint: String::new(),
            problem: String::new(),
        };
        assert!(!questions.is_trusted(&question).await);
        assert_eq!(questions.trust(question, None).await, TrustDecision::Reject);
        questions.connected().await;
    }
}
