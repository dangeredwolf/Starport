use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use async_trait::async_trait;
use starport_client::SecretPurpose;
use starport_core::Secret;

use starport_client::store;

#[async_trait]
pub trait SecretStore: Send + Sync + 'static {
    async fn load(&self, purpose: &SecretPurpose) -> Option<Secret>;
    async fn save(&self, purpose: &SecretPurpose, secret: &Secret);
}

/// Certificates the user chose to trust although the system does not, by host.
pub struct TrustedCertificates {
    fingerprints: BTreeMap<String, BTreeSet<String>>,
    folder: PathBuf,
}

const NAME: &str = "Certificates";

impl TrustedCertificates {
    pub fn load(folder: &Path) -> Self {
        Self { fingerprints: store::load(folder, NAME), folder: folder.into() }
    }

    pub fn contains(&self, host: &str, fingerprint: &str) -> bool {
        self.fingerprints.get(host).is_some_and(|known| known.contains(fingerprint))
    }

    pub fn trust(&mut self, host: &str, fingerprint: &str) {
        self.fingerprints.entry(host.into()).or_default().insert(fingerprint.into());
        if let Err(error) = store::save(&self.folder, NAME, &self.fingerprints) {
            tracing::warn!(%error, "cannot save the trusted certificates");
        }
    }
}
