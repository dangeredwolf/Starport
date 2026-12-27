use std::{future::Future, io, time::Duration};

use starport_text::{localize, text};

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// What went wrong, in terms a UI can act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    NotFound,
    PermissionDenied,
    AlreadyExists,
    NotEmpty,
    /// The server or protocol cannot do this.
    Unsupported,
    /// The server refused every credential we could offer.
    AuthenticationFailed,
    /// The server's identity couldn't be verified, or the user declined it.
    Untrusted,
    /// The user dismissed a question.
    Cancelled,
    /// Never connected.
    Unreachable,
    /// Was connected, then the connection went away.
    ConnectionLost,
    /// Connected, but the server stopped answering.
    TimedOut,
    /// The remote file is not the version the caller expected to replace.
    RemoteChanged,
    /// The local file changed while it was being uploaded.
    LocalChanged,
    LocalIo,
    /// There is no room left where something was to be saved.
    NoSpace,
    /// More than the caller was willing to download.
    TooLarge,
    InvalidInput,
    /// The server refused for a reason that fits nothing above.
    Server,
}

impl ErrorKind {
    /// The connection is at fault, so a fresh connection may succeed.
    pub fn is_transient(self) -> bool {
        matches!(self, Self::ConnectionLost | Self::TimedOut | Self::Unreachable)
    }
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct Error {
    pub kind: ErrorKind,
    pub message: String,
}

impl Error {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self { kind, message: message.into() }
    }

    /// The connection is at fault, not the request, so a fresh connection may succeed.
    pub fn is_transient(&self) -> bool {
        self.kind.is_transient()
    }

    pub(crate) fn lost(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::ConnectionLost, message)
    }

    /// Our own error if that is what `error` carries. Otherwise the connection is at fault.
    pub(crate) fn from_io(path: impl std::fmt::Display, error: io::Error) -> Self {
        error.downcast().unwrap_or_else(|error| Self::lost(format!("{path}: {error}")))
    }

    pub(crate) fn not_found(path: impl std::fmt::Display) -> Self {
        Self::new(ErrorKind::NotFound, text!("{path}: no such file or folder"))
    }

    pub(crate) fn already_exists(path: impl std::fmt::Display) -> Self {
        Self::new(ErrorKind::AlreadyExists, text!("{path} already exists"))
    }

    pub(crate) fn not_empty(path: impl std::fmt::Display) -> Self {
        Self::new(ErrorKind::NotEmpty, text!("{path}: the folder is not empty"))
    }

    pub(crate) fn local(context: impl std::fmt::Display, error: io::Error) -> Self {
        let kind = match error.kind() {
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => ErrorKind::NoSpace,
            _ => ErrorKind::LocalIo,
        };
        Self::new(kind, format!("{context}: {error}"))
    }

    pub(crate) fn context(mut self, context: impl std::fmt::Display) -> Self {
        self.message = format!("{context}: {}", self.message);
        self
    }
}

/// Runs one network step under a deadline.
pub(crate) async fn deadline<T>(
    limit: Duration,
    step: &str,
    future: impl Future<Output = Result<T>>,
) -> Result<T> {
    match tokio::time::timeout(limit, future).await {
        Ok(result) => result,
        Err(_) => Err(Error::new(
            ErrorKind::TimedOut,
            text!(
                "the server didn't respond within {seconds}s while {step}",
                seconds = limit.as_secs(),
                step = localize(step)
            ),
        )),
    }
}
