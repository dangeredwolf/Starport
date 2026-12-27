use std::{collections::HashMap, path::Path};

use async_trait::async_trait;
use starport_core::Secret;
use starport_text::text;

use crate::{Kind, SecretPurpose, SecretStore};

/// The passwords of the desktop: GNOME Keyring, KWallet or whatever else is there. Within Flatpak it
/// is a file of our own, encrypted with a key from there.
#[derive(Default)]
pub struct Keyring(tokio::sync::OnceCell<oo7::Keyring>);

impl Keyring {
    async fn open(&self) -> oo7::Result<&oo7::Keyring> {
        let keyring = self.0.get_or_try_init(oo7::Keyring::new).await?;
        // May ask the user for the password of the keyring.
        keyring.unlock().await?;
        Ok(keyring)
    }

    /// Opening it creates it, and that asks the user for a password. Nobody should have to choose one
    /// only for us to find that there is nothing in it.
    async fn exists(&self) -> oo7::Result<bool> {
        if self.0.initialized() || Path::new("/.flatpak-info").exists() {
            return Ok(true);
        }
        let service = oo7::dbus::Service::new().await?;
        Ok(service.with_alias(oo7::dbus::Service::DEFAULT_COLLECTION).await?.is_some())
    }

    async fn find(&self, purpose: &SecretPurpose) -> oo7::Result<Option<Secret>> {
        if !self.exists().await? {
            return Ok(None);
        }
        let items = self.open().await?.search_items(&attributes(purpose)).await?;
        let Some(item) = items.first() else { return Ok(None) };
        let secret = item.secret().await?;
        Ok(String::from_utf8(secret.as_bytes().to_vec()).ok().map(Secret::new))
    }
}

fn attributes(purpose: &SecretPurpose) -> HashMap<&'static str, String> {
    match purpose {
        SecretPurpose::Password { user, host, port, scheme } => {
            let protocol = match scheme {
                Kind::Sftp => "sftp",
                // The old "ftp" entries could belong to either transport.
                Kind::FtpTls | Kind::FtpImplicitTls => "ftps",
                Kind::FtpUnencrypted => "ftp+insecure",
                // Older "s3" and "smb" entries could belong to either, and are safe to use with encryption.
                Kind::S3 => "s3",
                Kind::S3Unencrypted => "s3+insecure",
                Kind::Smb => "smb",
                // The password does not travel, but whoever records the login can try to guess it.
                Kind::SmbUnencrypted => "smb+insecure",
                // It has no passwords.
                Kind::Nfs => "nfs",
                Kind::Webdav => "davs",
                Kind::WebdavUnencrypted => "dav+insecure",
            };
            let mut attributes = HashMap::from([
                ("application", "starport".into()),
                ("user", user.clone()),
                ("server", host.clone()),
                ("port", port.to_string()),
                ("protocol", protocol.into()),
            ]);
            // Older SSH entries under port 22 could belong to an alias on another port.
            if *scheme == Kind::Sftp && *port == 22 {
                attributes.insert("port-source", "resolved".into());
            }
            attributes
        }
        SecretPurpose::Sudo { user, host, port } => HashMap::from([
            ("application", "starport".into()),
            ("protocol", "sudo".into()),
            ("user", user.clone()),
            ("server", host.clone()),
            ("port", port.to_string()),
        ]),
        SecretPurpose::KeyFile { path } => {
            HashMap::from([("application", "starport".into()), ("ssh-key", path.clone())])
        }
        // There are none here, as this goes by the keys that SSH has.
        SecretPurpose::HeldKey { id } => {
            HashMap::from([("application", "starport".into()), ("held-key", id.clone())])
        }
        SecretPurpose::Vault { id } => {
            HashMap::from([("application", "starport".into()), ("vault", id.clone())])
        }
    }
}

#[async_trait]
impl SecretStore for Keyring {
    async fn load(&self, purpose: &SecretPurpose) -> Option<Secret> {
        self.find(purpose).await.unwrap_or_else(|error| {
            tracing::warn!(%error, "cannot read from the keyring");
            None
        })
    }

    async fn save(&self, purpose: &SecretPurpose, secret: &Secret) {
        let label = match purpose {
            SecretPurpose::Password { user, host, .. } => text!("Starport: {user} on {host}"),
            SecretPurpose::KeyFile { path } => {
                let name = Path::new(path).file_name().unwrap_or_default();
                format!("Starport: {}", name.to_string_lossy())
            }
            SecretPurpose::Sudo { user, host, .. } => text!("Starport sudo: {user} on {host}"),
            SecretPurpose::HeldKey { .. } => text!("Starport SSH key"),
            SecretPurpose::Vault { .. } => text!("Starport: Cryptomator vault"),
        };
        let save = async {
            let keyring = self.open().await?;
            keyring.create_item(&label, &attributes(purpose), secret.as_str(), true).await
        };
        if let Err(error) = save.await {
            tracing::warn!(%error, "cannot save to the keyring");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ambiguous_ssh_entries_are_not_reused() {
        let key = attributes(&SecretPurpose::Password {
            user: "alice".into(),
            host: "example.org".into(),
            port: 22,
            scheme: Kind::Sftp,
        });
        assert_eq!(key["port-source"], "resolved");
    }

    #[test]
    fn plain_ftp_never_looks_up_a_tls_or_legacy_password() {
        let key = |kind: Kind| {
            attributes(&SecretPurpose::Password {
                user: "alice".into(),
                host: "example.org".into(),
                port: 21,
                scheme: kind,
            })
        };
        let plain = key(Kind::FtpUnencrypted);
        assert_ne!(plain["protocol"], "ftp");
        assert_ne!(plain, key(Kind::FtpTls));
        assert_ne!(plain, key(Kind::FtpImplicitTls));
        assert_ne!(key(Kind::Webdav), key(Kind::WebdavUnencrypted));
    }

    #[test]
    fn unencrypted_s3_and_smb_never_look_up_an_encrypted_or_legacy_password() {
        let protocol = |scheme: Kind| {
            attributes(&SecretPurpose::Password {
                user: "alice".into(),
                host: "example.org".into(),
                port: 9000,
                scheme,
            })["protocol"]
                .clone()
        };
        // These are found where they have always been.
        assert_eq!(protocol(Kind::S3), "s3");
        assert_eq!(protocol(Kind::Smb), "smb");
        assert_eq!(protocol(Kind::S3Unencrypted), "s3+insecure");
        assert_eq!(protocol(Kind::SmbUnencrypted), "smb+insecure");
    }
}
