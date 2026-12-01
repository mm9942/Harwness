//! Portable evidence for an irrevocable local surrender. The existing
//! ArtifactSigning namespace owns this key separately from node transport.

use std::future::Future;
use std::num::NonZeroU32;
use std::pin::Pin;

use aws_lc_rs::signature::{ML_DSA_87, UnparsedPublicKey};
use harw_dod_encrypt::{HarwKeyPurpose, KeyUsagePolicy, SignPurpose, SignTranscript};

use super::machine::SURRENDER_SIGNATURE_BYTES;
use super::{FleetError, Result, SurrenderArtifact, SurrenderDecision};

pub const SURRENDER_KEY_NAMESPACE: &str = HarwKeyPurpose::ArtifactSigning.namespace();
const PUBLIC_KEY_BYTES: usize = 2592;

/// The exact independent public key and immutable version provisioned for a
/// hub role. Verification needs only this public data and the checkpoint.
#[derive(Clone)]
pub struct SurrenderVerifier {
    version: NonZeroU32,
    public_key: Vec<u8>,
}

impl SurrenderVerifier {
    pub fn new(version: NonZeroU32, public_key: Vec<u8>) -> Result<Self> {
        if public_key.len() != PUBLIC_KEY_BYTES || public_key.iter().all(|byte| *byte == 0) {
            return Err(FleetError::Invalid);
        }
        Ok(Self {
            version,
            public_key,
        })
    }

    pub fn version(&self) -> NonZeroU32 {
        self.version
    }

    pub fn public_key(&self) -> &[u8] {
        &self.public_key
    }

    pub(super) fn verify(&self, artifact: &SurrenderArtifact) -> Result<()> {
        if artifact.proof.key_version != self.version
            || artifact.proof.signature.len() != SURRENDER_SIGNATURE_BYTES
        {
            return Err(FleetError::Denied);
        }
        let manifest = SurrenderTranscript::new(&artifact.decision, self.version)?;
        UnparsedPublicKey::new(&ML_DSA_87, &self.public_key)
            .verify(manifest.as_bytes(), &artifact.proof.signature)
            .map_err(|_| FleetError::Denied)
    }
}

/// Only fleet runtime can construct this purpose-bound transcript. The
/// adapter sends it to the existing, version-pinned ArtifactSigning key.
pub struct SurrenderTranscript(SignTranscript);

impl SurrenderTranscript {
    pub(super) fn new(decision: &SurrenderDecision, version: NonZeroU32) -> Result<Self> {
        let stage = &decision.stage;
        let transition = &stage.transition;
        let old = &decision.previous;
        let next = &decision.candidate;
        let manifest = SignTranscript::builder(SignPurpose::ArtifactManifest)
            .field("kind", b"harw-fleet-cooperative-surrender-v1")
            .field("key-version", &version.get().to_be_bytes())
            .field("fleet", transition.fleet.as_bytes())
            .field("tenant", decision.tenant.as_bytes())
            .field("operation", transition.operation.as_bytes())
            .field("request-digest", &transition.digest)
            .field("checkpoint-digest", &stage.checkpoint_digest)
            .field("worker-obligations", &stage.worker_obligations_digest)
            .u64_field("previous-generation", old.generation)
            .u64_field("successor-generation", transition.successor)
            .u64_field("membership-revision", old.revision)
            .field("previous-node", old.endpoint.node.as_bytes())
            .field("previous-pin", &old.endpoint.fingerprint)
            .field("previous-onion", old.endpoint.onion.as_bytes())
            .field("successor-node", next.node.as_bytes())
            .field("successor-pin", &next.fingerprint)
            .field("successor-onion", next.onion.as_bytes())
            .build_for_kms()
            .map_err(|_| FleetError::Invalid)?;
        KeyUsagePolicy::authorize_sign(HarwKeyPurpose::ArtifactSigning, &manifest)
            .map_err(|_| FleetError::Denied)?;
        Ok(Self(manifest))
    }

    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_bytes()
    }
}

pub type SurrenderSignFuture<'a> = Pin<Box<dyn Future<Output = Result<Vec<u8>>> + Send + 'a>>;

pub trait SurrenderSigner: Send + Sync + 'static {
    fn key_version(&self) -> NonZeroU32;
    fn sign<'a>(&'a self, transcript: &'a SurrenderTranscript) -> SurrenderSignFuture<'a>;
}

#[cfg(test)]
#[path = "surrender_tests.rs"]
mod tests;
