//! What S3, FTP, SMB and WebDAV have in common when they ask for a password. What it is good for, and for how
//! long it is kept, is up to each of them.

use crate::{Error, ErrorKind, Interaction, Result, Secret, SecretRequest};

/// `retry` says that the last answer was refused. Fails if the user cancels.
pub async fn ask(
    interaction: &dyn Interaction,
    user: &str,
    host: &str,
    port: u16,
    retry: bool,
) -> Result<Secret> {
    let (user, host) = (user.to_owned(), host.to_owned());
    let request = SecretRequest::Password { user, host, port, attempts: vec![], retry };
    interaction.secret(request).await.ok_or_else(|| Error::new(ErrorKind::Cancelled, "cancelled"))
}
