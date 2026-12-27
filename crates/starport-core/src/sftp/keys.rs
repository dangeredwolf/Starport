//! Private keys that an app holds itself, instead of leaving them in `~/.ssh`.

use std::{
    fmt,
    hash::{Hash, Hasher},
    sync::{Arc, RwLock},
};

use russh::keys::{
    HashAlg, PrivateKey, PublicKey, decode_secret_key,
    ssh_key::{
        LineEnding,
        private::{Ed25519Keypair, KeypairData, MlDsa44Ed25519Keypair},
    },
};
use starport_text::text;

use crate::{Error, ErrorKind, Result, Secret};

#[derive(Clone, PartialEq, Eq)]
pub struct HeldKey {
    /// Stable identity, kept across renames so saved passphrases stay attached to this key.
    pub id: String,
    /// What the user calls it. Takes the place of a path in questions and explanations.
    pub name: String,
    /// What would otherwise be in the file.
    pub text: Secret,
}

/// The stable identity tells them apart.
impl Hash for HeldKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.id.hash(state);
    }
}

impl fmt::Debug for HeldKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HeldKey")
            .field("id", &self.id)
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// The keys to offer to servers, which may change at any time. The next login goes by what is in
/// here then, so that a key that was just added helps right away.
#[derive(Debug, Clone, Default)]
pub struct KeyRing(Arc<RwLock<Vec<HeldKey>>>);

/// Whether it is the same one, whatever is in there. Outside of phones there is nothing in any of them.
impl PartialEq for KeyRing {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.keys().is_empty() && other.keys().is_empty()
    }
}

impl KeyRing {
    pub fn replace(&self, keys: Vec<HeldKey>) {
        *self.0.write().unwrap() = keys;
    }

    pub(super) fn keys(&self) -> Vec<HeldKey> {
        self.0.read().unwrap().clone()
    }
}

/// What there is to say about a private key without unlocking it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyInfo {
    pub is_locked: bool,
    /// Unknown for locked keys in old formats, which hide even that.
    pub public: Option<PublicInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicInfo {
    /// For example `ssh-ed25519`.
    pub algorithm: String,
    pub fingerprint: String,
    /// The line for `authorized_keys` on servers.
    pub line: String,
}

impl PublicInfo {
    fn new(key: &PublicKey) -> Result<Self> {
        let line = key.to_openssh().map_err(|e| {
            Error::new(ErrorKind::InvalidInput, text!("unusable key: {error}", error = e))
        })?;
        Ok(Self {
            algorithm: key.algorithm().to_string(),
            fingerprint: key.fingerprint(HashAlg::Sha256).to_string(),
            line,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyKind {
    /// Accepted by practically every server.
    Ed25519,
    /// `ssh-mldsa44-ed25519`, which holds as long as either of the two does, even against quantum
    /// computers. Servers need OpenSSH 10.6 or later.
    MlDsa,
}

/// The comment ends up in
/// `authorized_keys`, where it is all that tells one key from another.
pub fn generate_key(comment: &str, kind: KeyKind) -> Result<Secret> {
    let failed =
        |e| Error::new(ErrorKind::InvalidInput, text!("cannot make a key: {error}", error = e));
    // Would otherwise start a line of its own in `authorized_keys`.
    let comment = comment.replace(char::is_control, " ");
    let pair = match kind {
        KeyKind::Ed25519 => Ed25519Keypair::from_seed(&rand::random::<[u8; 32]>()).into(),
        KeyKind::MlDsa => KeypairData::MlDsa44Ed25519(
            MlDsa44Ed25519Keypair::from_seed(&rand::random::<[u8; 64]>()).map_err(failed)?,
        ),
    };
    let key = PrivateKey::new(pair, comment.trim()).map_err(failed)?;
    key.to_openssh(LineEnding::LF).map_err(failed)
}

/// Fails if `text` is not a private key.
pub fn describe_key(text: &str) -> Result<KeyInfo> {
    let invalid = |reason: String| Error::new(ErrorKind::InvalidInput, reason);
    if let Ok(key) = PrivateKey::from_openssh(text.trim()) {
        let public = Some(PublicInfo::new(key.public_key())?);
        return Ok(KeyInfo { is_locked: key.is_encrypted(), public });
    }
    if PublicKey::from_openssh(text.trim()).is_ok() {
        return Err(invalid(text!(
            "This is the public half of a key. Starport needs the private one, which is in the file \
             without “.pub” at the end."
        )));
    }
    match decode_secret_key(text, None) {
        Ok(key) => {
            Ok(KeyInfo { is_locked: false, public: Some(PublicInfo::new(key.public_key())?) })
        }
        Err(russh::keys::Error::KeyIsEncrypted) => Ok(KeyInfo { is_locked: true, public: None }),
        Err(_) => Err(invalid(text!("This is not a private SSH key."))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_keys_are_usable() {
        let kinds = [(KeyKind::Ed25519, "ssh-ed25519"), (KeyKind::MlDsa, "ssh-mldsa44-ed25519")];
        for (kind, algorithm) in kinds {
            let key = generate_key("Ann’s iPhone\nssh-rsa evil", kind).unwrap();
            let info = describe_key(&key).unwrap();
            assert!(!info.is_locked);
            let public = info.public.unwrap();
            assert_eq!(public.algorithm, algorithm);
            assert!(public.fingerprint.starts_with("SHA256:"), "{}", public.fingerprint);
            assert!(public.line.ends_with(" Ann’s iPhone ssh-rsa evil"), "{}", public.line);
            assert_eq!(public.line.lines().count(), 1);
            assert_ne!(*key, *generate_key("", kind).unwrap());
        }
    }

    /// Made by `ssh-keygen` of OpenSSH 10.6.
    #[test]
    fn post_quantum_keys_of_openssh_are_understood() {
        let plain = include_str!("../../tests/keys/mldsa44_ed25519");
        let line = include_str!("../../tests/keys/mldsa44_ed25519.pub").trim();
        let info = describe_key(plain).unwrap();
        assert!(!info.is_locked);
        let public = info.public.unwrap();
        assert_eq!(public.algorithm, "ssh-mldsa44-ed25519");
        assert_eq!(public.fingerprint, "SHA256:AVTXJ/YSiUCmpiC8B2gTGJmILlu+9bGmzYnL+dn1/T0");
        assert_eq!(public.line, line);

        let locked = include_str!("../../tests/keys/mldsa44_ed25519_locked");
        let info = describe_key(locked).unwrap();
        assert!(info.is_locked);
        assert_eq!(info.public.unwrap().algorithm, "ssh-mldsa44-ed25519");
        assert!(decode_secret_key(locked, Some("wrong")).is_err());
        decode_secret_key(locked, Some("sesame")).unwrap();
    }

    #[test]
    fn what_is_not_a_private_key_is_refused() {
        let public =
            describe_key(&generate_key("me", KeyKind::Ed25519).unwrap()).unwrap().public.unwrap();
        let error = describe_key(&public.line).unwrap_err();
        assert!(error.message.contains("public half"), "{error}");
        for text in ["", "hello", "-----BEGIN OPENSSH PRIVATE KEY-----"] {
            assert!(describe_key(text).is_err(), "{text}");
        }
    }

    #[test]
    fn keys_do_not_end_up_in_logs() {
        let ring = KeyRing::default();
        let text = Secret::new("sesame".into());
        ring.replace(vec![HeldKey { id: "key-1".into(), name: "phone".into(), text }]);
        let logged = format!("{ring:?}");
        assert!(logged.contains("phone") && !logged.contains("sesame"), "{logged}");
    }
}
