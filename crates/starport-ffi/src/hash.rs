//! Hashes of files.

use std::sync::Arc;

use starport_client::{HashProgress, Hashes};
use starport_core::HashAlgorithm;

use crate::{Cancellation, RemotePath, Result, Session, run};

#[uniffi::remote(Enum)]
pub enum HashAlgorithm {
    Md5,
    Sha1,
    Sha256,
    Sha512,
    Blake3,
}

/// All that there are, in the order to show them in.
#[uniffi::export]
pub fn hash_algorithms() -> Vec<HashAlgorithm> {
    HashAlgorithm::ALL.into()
}

/// What people call it, which is the same in every language.
#[uniffi::export]
pub fn hash_name(algorithm: HashAlgorithm) -> String {
    algorithm.name().into()
}

#[uniffi::remote(Record)]
pub struct HashProgress {
    /// From 0 to 1000. Missing while there is no telling, as servers do not say how far they are.
    pub permille: Option<u32>,
    /// The server cannot calculate the hash of the current file.
    pub is_downloading: bool,
}

#[uniffi::remote(Record)]
pub struct Hashes {
    /// Just the hash of a single file. For several, there is a line for each that also has the name.
    pub text: String,
    /// Nothing had to be downloaded.
    pub by_server: bool,
}

/// Calculates the hashes of some files. Does nothing until it is asked to.
#[derive(uniffi::Object)]
pub struct Hashing(Arc<starport_client::Hashing>);

#[uniffi::export]
impl Hashing {
    /// Fails with the first file that there is no hash of.
    pub async fn calculate(&self, cancellation: &Cancellation) -> Result<Hashes> {
        let hashing = self.0.clone();
        run(cancellation, async move { hashing.calculate().await }).await
    }

    /// Cheap enough to call many times per second.
    pub fn progress(&self) -> HashProgress {
        self.0.progress()
    }
}

#[uniffi::export]
impl Session {
    /// On the server if it can do that, and otherwise by downloading the files without keeping them.
    pub fn hashing(&self, paths: Vec<RemotePath>, algorithm: HashAlgorithm) -> Arc<Hashing> {
        let paths = paths.into_iter().map(Into::into).collect();
        Arc::new(Hashing(Arc::new(self.client().hashing(paths, algorithm))))
    }
}
