//! For tests in which nobody is there to be asked. Those of the drive use this as well.

use async_trait::async_trait;
use starport_client::{Answer, Prompter, SecretPurpose};
use starport_core::{Secret, SecretRequest, TrustDecision, TrustQuestion};

pub struct Nobody;

#[async_trait]
impl Prompter for Nobody {
    async fn saved_secret(&self, _: &SecretPurpose) -> Option<Secret> {
        None
    }
    async fn save_secret(&self, _: &SecretPurpose, _: &Secret) {}
    async fn secret(&self, _: SecretRequest, _: Option<String>) -> Option<Answer> {
        None
    }
    async fn is_trusted(&self, _: &TrustQuestion) -> bool {
        false
    }
    async fn trust(&self, _: TrustQuestion, _: Option<String>) -> TrustDecision {
        TrustDecision::Reject
    }
    async fn connected(&self) {}
}
