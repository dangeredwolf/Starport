use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use starport_client::{Answer, Presence, Prompter, SecretPurpose};
use starport_core::{Secret, SecretRequest, TrustDecision, TrustQuestion};
use starport_text::text;

use crate::{
    Change, Choice, Question, SavedServer, SecretQuestion, Style, WeakApp, lock, words::quoted,
};

/// Asks the user about one server, with the words and the keyring of the desktop.
pub struct Questions {
    pub server: Arc<Mutex<SavedServer>>,
    pub app: WeakApp,
}

/// Who a question is about, and what to add to it if that is only on the way to the server.
fn subject(server: &SavedServer, jump_host: Option<String>) -> (SavedServer, String) {
    let Some(host) = jump_host else { return (server.clone(), String::new()) };
    let note = text!("This is the jump host on the way to “{title}”.", title = server.title());
    // It is asked wherever the server itself is on the screen, which goes by the identity.
    (SavedServer { id: server.id, host, ..SavedServer::default() }, note)
}

fn joined(detail: String, note: &str) -> String {
    let parts = [detail.as_str(), note].into_iter().filter(|part| !part.is_empty());
    parts.collect::<Vec<_>>().join("\n\n")
}

#[async_trait]
impl Prompter for Questions {
    async fn confirm_presence(&self) -> Presence {
        match self.app.get() {
            Some(app) => app.0.host.confirm_presence().await,
            None => Presence::Declined,
        }
    }

    async fn saved_secret(&self, purpose: &SecretPurpose) -> Option<Secret> {
        self.app.get()?.0.secrets.load(purpose).await
    }

    async fn save_secret(&self, purpose: &SecretPurpose, secret: &Secret) {
        if let Some(app) = self.app.get() {
            app.0.secrets.save(purpose, secret).await;
        }
    }

    async fn secret(&self, request: SecretRequest, jump_host: Option<String>) -> Option<Answer> {
        let app = self.app.get()?;
        let server = lock(&self.server).clone();
        let (server, note) = subject(&server, jump_host);
        let question = put_into_words(request, &server);
        let detail = joined(question.detail, &note);
        app.0.host.secret(SecretQuestion { detail, ..question }).await
    }

    async fn is_trusted(&self, question: &TrustQuestion) -> bool {
        let (TrustQuestion::Certificate { host, fingerprint, .. }, Some(app)) =
            (question, self.app.get())
        else {
            return false;
        };
        lock(&app.0.certificates).contains(host, fingerprint)
    }

    async fn trust(&self, question: TrustQuestion, jump_host: Option<String>) -> TrustDecision {
        let Some(app) = self.app.get() else { return TrustDecision::Reject };
        let certificate = match &question {
            TrustQuestion::Certificate { host, fingerprint, .. } => {
                if lock(&app.0.certificates).contains(host, fingerprint) {
                    return TrustDecision::Always;
                }
                Some((host.clone(), fingerprint.clone()))
            }
            TrustQuestion::UnknownHost { .. } | TrustQuestion::Command { .. } => None,
        };
        let server = lock(&self.server).clone();
        let is_jump = jump_host.is_some();
        let (server, note) = subject(&server, jump_host);
        let question = trust_question(question, &server, is_jump);
        let detail = joined(question.detail, &note);
        let picked = app.0.host.choose(Question { detail, ..question }).await;
        match (picked, certificate) {
            (Some(picked), _) if picked.index != 0 => TrustDecision::Reject,
            (None, _) => TrustDecision::Reject,
            (Some(_), None) => TrustDecision::Always,
            (Some(picked), Some((host, fingerprint))) => {
                if picked.option {
                    lock(&app.0.certificates).trust(&host, &fingerprint);
                }
                TrustDecision::Once
            }
        }
    }

    async fn connected(&self) {
        self.app.changed(Change::Connections);
        if let Some(app) = self.app.get() {
            let server = lock(&self.server).id;
            // Not one that is only there for transfers.
            if let Some(connection) = app.connection(server) {
                let server = app.server_ref(&connection.server());
                app.0.transfers.queue().connected(&server, connection.client());
                #[cfg(target_os = "linux")]
                app.drive_connected(&connection);
            }
        }
    }
}

fn put_into_words(request: SecretRequest, server: &SavedServer) -> SecretQuestion {
    let title = server.title();
    let server = server.clone();
    match request {
        SecretRequest::Password { user, host, attempts, retry, .. } => {
            let is_s3 = server.kind.is_s3();
            let mut lines = Vec::new();
            if retry {
                lines.push(match is_s3 {
                    true => text!("Check the secret key for {user} on {host} and try again."),
                    false => text!("Check the password for {user} on {host} and try again."),
                });
            }
            if !attempts.is_empty() {
                let attempts: Vec<_> = attempts.iter().map(|a| format!("• {a}")).collect();
                lines.push(text!(
                    "Starport tried these first:\n{attempts}",
                    attempts = attempts.join("\n")
                ));
            }
            if server.kind.reveals_password() {
                lines.push(text!(
                    "This connection is not encrypted. Others on the network can read the password."
                ));
            }
            SecretQuestion {
                title: match (retry, is_s3) {
                    (true, true) => text!("That secret key was not accepted"),
                    (true, false) => text!("That password was not accepted"),
                    (false, true) => text!("Secret key for {user} on “{title}”"),
                    (false, false) => text!("Password for {user} on “{title}”"),
                },
                detail: lines.join("\n\n"),
                label: if is_s3 { text!("Secret key") } else { text!("Password") },
                action: text!("C_onnect"),
                is_visible: false,
                can_remember: true,
                server,
            }
        }
        SecretRequest::KeyPassphrase { path, retry, .. } => SecretQuestion {
            title: match retry {
                true => text!("That passphrase was not correct"),
                false => text!("Passphrase for your SSH key"),
            },
            detail: text!(
                "“{title}” accepts the key {path}, which is locked with a passphrase.",
                path = path.display()
            ),
            label: text!("Passphrase"),
            action: text!("C_onnect"),
            is_visible: false,
            can_remember: true,
            server,
        },
        SecretRequest::Vault { folder, retry, .. } => {
            let name = folder.rsplit('/').find(|name| !name.is_empty()).unwrap_or(&folder);
            SecretQuestion {
                title: match retry {
                    true => text!("That password was not correct"),
                    false => text!("Password for the vault “{name}”"),
                },
                detail: text!(
                    "The files in {folder} on “{title}” are encrypted with Cryptomator. They are decrypted on \
                     this computer, and the server does not get to see the password."
                ),
                label: text!("Password"),
                action: text!("_Unlock"),
                is_visible: false,
                can_remember: true,
                server,
            }
        }
        SecretRequest::Challenge { host, instructions, prompt, echo } => {
            let label = prompt.trim_matches([':', ' ', '\n']).to_owned();
            SecretQuestion {
                title: text!("“{title}” asks: {label}"),
                detail: match instructions.trim() {
                    "" => text!("To log in to {host}."),
                    instructions => instructions.into(),
                },
                label,
                action: text!("C_onnect"),
                is_visible: echo,
                can_remember: false,
                server,
            }
        }
    }
}

/// The first choice is to go on.
fn trust_question(question: TrustQuestion, server: &SavedServer, is_jump: bool) -> Question {
    let title = server.title();
    let server = server.clone();
    match question {
        TrustQuestion::UnknownHost { host, algorithm, fingerprint, known_algorithms } => {
            let name = if host == title { quoted(host) } else { text!("“{title}” ({host})") };
            let is_new = known_algorithms.is_empty();
            let (title, detail) = if is_new {
                (
                    match is_jump {
                        true => text!("Trust the jump host {name}?"),
                        false => text!("Trust the server {name}?"),
                    },
                    text!(
                        "You haven't connected to this server before. You can verify its fingerprint below."
                    ),
                )
            } else {
                (
                    text!("{name} has a new type of key"),
                    text!(
                        "Its key was previously of type {known_algorithms}. A new type is normal after a \
                         server upgrade, but could also mean that someone is impersonating the \
                         server.",
                        known_algorithms = known_algorithms.join(", ")
                    ),
                )
            };
            let style = if is_new { Style::Suggested } else { Style::Destructive };
            Question {
                server,
                title,
                detail,
                fingerprint: Some((algorithm, fingerprint)),
                choices: vec![
                    Choice::new(&text!("Trust and Connect"), style),
                    Choice::new(&text!("Cancel"), Style::Plain),
                ],
                option: None,
            }
        }
        TrustQuestion::Certificate { host, fingerprint, problem } => Question {
            title: text!("The certificate of “{host}” cannot be verified"),
            detail: match server.kind.is_s3() {
                true => text!(
                    "Someone could be impersonating the server to get your files. The problem \
                         is: {problem}"
                ),
                false => text!(
                    "Someone could be impersonating the server to get your password. The problem \
                         is: {problem}"
                ),
            },
            fingerprint: Some((text!("Fingerprint"), fingerprint)),
            choices: vec![
                Choice::new(&text!("Connect Anyway"), Style::Destructive),
                Choice::new(&text!("Cancel"), Style::Plain),
            ],
            option: Some(text!("Always trust this certificate")),
            server,
        },
        TrustQuestion::Command { command_line, .. } => Question {
            title: text!("Run this command to connect to “{title}”?"),
            detail: text!(
                "Your SSH configuration uses it to reach the server. Only go on if you know what it does."
            ),
            fingerprint: Some((text!("Command"), command_line)),
            choices: vec![
                // It may do anything, so this must take more than a press of the return key.
                Choice::new(&text!("Run and Connect"), Style::Destructive),
                Choice::new(&text!("Cancel"), Style::Plain),
            ],
            option: None,
            server,
        },
    }
}
