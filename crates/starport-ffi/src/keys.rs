//! Where SSH keys come from, and what can be done with them.

use std::sync::Arc;

use starport_core::{
    Secret,
    sftp::{
        HeldKey, KeyInfo as SshKeyInfo, KeyKind as SshKeyKind, KeyRing, OwnFiles,
        PublicInfo as SshPublicKey, describe_key, generate_key,
    },
};

use crate::Result;

#[derive(Debug, Clone, uniffi::Enum)]
pub enum SshSetup {
    /// Whatever `ssh` goes by. A file can be given to use instead of `~/.ssh/config`.
    System { config_file: Option<String> },
    /// Where there is no `ssh`. Known hosts are in a file like that of OpenSSH.
    Own { known_hosts: String, keys: Arc<SshKeys> },
}

impl From<SshSetup> for starport_client::SshSetup {
    fn from(setup: SshSetup) -> Self {
        match setup {
            SshSetup::System { config_file } => {
                Self { config_file: config_file.map(Into::into), own: None }
            }
            SshSetup::Own { known_hosts, keys } => {
                let own = OwnFiles { known_hosts: known_hosts.into(), keys: keys.0.clone() };
                Self { config_file: None, own: Some(own) }
            }
        }
    }
}

/// The private keys that the app has. Sessions follow what happens to them.
#[derive(Debug, Default, uniffi::Object)]
pub struct SshKeys(KeyRing);

#[derive(uniffi::Record)]
pub struct SshKey {
    /// Stable identity, kept across renames.
    pub id: String,
    /// What questions call it.
    pub name: String,
    /// The private key, as it would be in a file.
    pub text: String,
}

#[uniffi::export]
impl SshKeys {
    #[uniffi::constructor]
    pub fn new() -> Self {
        Self::default()
    }

    /// From now on, there are these. They are offered in this order.
    pub fn replace(&self, keys: Vec<SshKey>) {
        let hold =
            |key: SshKey| HeldKey { id: key.id, name: key.name, text: Secret::new(key.text) };
        self.0.replace(keys.into_iter().map(hold).collect());
    }
}

#[uniffi::remote(Record)]
pub struct SshKeyInfo {
    /// It takes a passphrase to use it.
    pub is_locked: bool,
    /// Missing if the key hides even its public half.
    pub public: Option<SshPublicKey>,
}

#[uniffi::remote(Record)]
pub struct SshPublicKey {
    pub algorithm: String,
    pub fingerprint: String,
    /// The line for `authorized_keys` on servers.
    pub line: String,
}

#[uniffi::remote(Enum)]
pub enum SshKeyKind {
    /// Accepted by practically every server.
    Ed25519,
    /// Ed25519 together with ML-DSA, for servers with OpenSSH 10.6 or later.
    MlDsa,
}

/// Makes a private key. The comment is all that tells it from others on servers.
#[uniffi::export]
pub fn generate_ssh_key(comment: String, kind: SshKeyKind) -> Result<String> {
    Ok(generate_key(&comment, kind)?.to_string())
}

/// Fails, and says why, if `text` is not a private key.
#[uniffi::export]
pub fn describe_ssh_key(text: String) -> Result<SshKeyInfo> {
    Ok(describe_key(&Secret::new(text))?)
}
