//! One-time installation key possession proof, independent of the carrier key.
//! No device, job, source disclosure or enrollment authority is created here.
//! The existing authenticated installation owner and human review remain mandatory.
use aws_lc_rs::{
    rand::{SecureRandom, SystemRandom},
    signature::{ML_DSA_65, UnparsedPublicKey},
};
use harw_node_transport::{ML_DSA_65_SIGNATURE_LEN, node_key_fingerprint};
use harw_protocol::app_adapter::companion::{Association, EnrollmentChallenge};
use harw_translation_memory::{Error, Result};
use std::time::{Duration, Instant};

type Digest = [u8; 32];

/// Non-cloneable, short-lived possession challenge. The supplied association
/// must be observed by the protected installation owner, not deserialized
/// from the candidate's claims. `context` binds the actual owner/session review.
pub struct PendingInstallationProof {
    association: Association,
    challenge: EnrollmentChallenge,
    transcript: Vec<u8>,
    binding: Digest,
    public: Vec<u8>,
    deadline: Instant,
}
impl PendingInstallationProof {
    pub fn issue(
        association: Association,
        public: Vec<u8>,
        context: Digest,
        current: impl FnOnce() -> Option<Association>,
    ) -> Result<Self> {
        let association_pin = association.commitment().ok_or(Error::Denied)?;
        if context == [0; 32]
            || current().and_then(|a| a.commitment()) != Some(association_pin)
            || node_key_fingerprint(&public) != Some(association.installation_key)
        {
            return Err(Error::Denied);
        }
        let mut nonce = [0; 32];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| Error::Custody)?;
        if nonce == [0; 32] {
            return Err(Error::Custody);
        }
        let challenge = EnrollmentChallenge {
            association: association_pin,
            context,
            nonce,
        };
        let transcript = challenge.transcript().ok_or(Error::Denied)?;
        let binding = challenge.review_binding().ok_or(Error::Denied)?;
        Ok(Self {
            association,
            challenge,
            transcript,
            binding,
            public,
            deadline: Instant::now() + Duration::from_secs(90),
        })
    }
    pub fn association(&self) -> &Association {
        &self.association
    }
    pub fn challenge(&self) -> EnrollmentChallenge {
        self.challenge
    }
    /// A fixed-size, domain-separated challenge, not a general signing API.
    pub fn transcript(&self) -> Vec<u8> {
        self.transcript.clone()
    }
    pub fn review_binding(&self) -> Digest {
        self.binding
    }
    /// Consumes the single challenge on success, malformed signature, expiry
    /// or revocation. Currentness must come from the trusted owner channel.
    /// Possession is evidence only; human approval and live membership are
    /// separate mandatory gates of the enrollment producer.
    pub fn verify(
        self,
        signature: &[u8],
        current: impl Fn() -> Option<Association>,
    ) -> Result<VerifiedInstallation> {
        let live = || {
            Instant::now() < self.deadline
                && current().and_then(|a| a.commitment()) == Some(self.challenge.association)
        };
        if !live() || signature.len() != ML_DSA_65_SIGNATURE_LEN {
            return Err(Error::Denied);
        }
        UnparsedPublicKey::new(&ML_DSA_65, &self.public)
            .verify(&self.transcript(), signature)
            .map_err(|_| Error::Denied)?;
        if !live() {
            return Err(Error::Denied);
        }
        Ok(VerifiedInstallation {
            association: self.association,
            public: self.public,
        })
    }
}

/// Exact possession evidence; not an enrolled record, grant or authority.
pub struct VerifiedInstallation {
    association: Association,
    public: Vec<u8>,
}
impl VerifiedInstallation {
    pub fn association(&self) -> &Association {
        &self.association
    }
    pub fn public_key(&self) -> &[u8] {
        &self.public
    }
    pub fn into_parts(self) -> (Association, Vec<u8>) {
        (self.association, self.public)
    }
}

#[cfg(test)]
mod tests;
