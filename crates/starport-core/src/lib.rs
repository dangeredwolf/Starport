//! Starport's protocol, session and transfer engine. It knows nothing about any UI.
//!
//! Three rules hold everywhere in this crate:
//!
//! 1. **Nothing waits forever.** Every network step has a deadline. A connection that misses one
//!    is thrown away rather than reused. Only questions put to the user are unbounded.
//! 2. **Browsing never waits for a transfer.** They use separate connections (see [`Purpose`]).
//! 3. **Failures say what happened.** A dropped connection is never reported as a wrong
//!    password, and a password prompt always explains why keys were not enough.

mod error;
#[cfg(test)]
mod fake;
mod hash;
mod http;
mod interaction;
mod password;
mod path;
mod remote;
mod route;
mod session;
mod stream;
#[cfg(test)]
#[macro_use]
#[path = "../tests/common/stub.rs"]
mod stub;
mod tcp;
mod tls;
mod transfer;
mod tree;
mod tunnel;
mod types;
mod xml;

pub mod ftp;
pub mod nfs;
pub mod s3;
pub mod sftp;
pub mod smb;
pub mod vault;
pub mod webdav;

pub use error::{Error, ErrorKind, Result};
pub use hash::HashAlgorithm;
pub use interaction::{
    AttemptOutcome, AuthAttempt, Interaction, JumpHost, Secret, SecretRequest, TrustDecision,
    TrustQuestion,
};
pub use path::RemotePath;
pub use remote::{
    BulkRemote, Capabilities, Connector, DirPin, DirectDownload, Onto, PendingDir, Purpose, Remote,
    RemoteReader, RemoteWriter, Staged, is_temporary_name,
};
pub use route::Route;
pub use session::Session;
pub use stream::Stream;
pub use transfer::{Expect, FileHash, Progress, download, hash_file, upload};
pub use tree::{
    CopyLedger, Exchange, Existing, FileProgress, Journal, Ledger, Note, NoteKind, Origin, Part,
    Problem, Sent, Site, Tally, Totals, Trail, Visit, check_apart, copy_entry, download_entry,
    download_file, download_tree, folded_name, local_name, local_names, move_entry, move_entry_to,
    remote_name, remove_entry, remove_tree, upload_copy, upload_file, upload_tree, walk,
};
pub use tunnel::{Forward, ForwardKind, Tunnel, TunnelState, TunnelStatus, join_port};
pub use types::{Entry, EntryKind, Fingerprint, Metadata, Space};
