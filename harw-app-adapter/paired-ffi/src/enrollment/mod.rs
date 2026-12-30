//! Native-only enrollment possession signing. The authenticated installation
//! owner supplies the exact local review, its current readback, and atomic
//! claim. No UniFFI export, seed import, arbitrary transcript or job authority.
use crate::registry::Association;
use aws_lc_rs::signature::{KeyPair, PqdsaKeyPair};
use harw_node_transport::{ML_DSA_65_SIGNATURE_LEN, node_key_fingerprint};
use harw_protocol::app_adapter::companion::EnrollmentChallenge;
use std::time::{Duration, Instant, SystemTime};

/// The protected installation owner reviews exactly the candidate and typed
/// Gateway challenge. This immutable description is not an approval token;
/// the owner must verify the live local review and independently consume it.
#[derive(Clone, PartialEq, Eq)]
pub struct EnrollmentDecision {
    pub member: Association,
    pub challenge: EnrollmentChallenge,
    pub review: [u8; 32],
    pub expires: SystemTime,
}

/// Only for the existing native installation owner, using an independently
/// resolved installation key. The `current` callback revalidates the actual
/// foreground OS identity, gateway visit, protected candidate and local
/// owner review. `claim` atomically consumes that exact review at its owner;
/// a consumed record may remain current for readback but must never claim
/// again, including after an unknown acknowledgement or failed signature.
/// Neither callback may re-enter the native signing operation. The key stays
/// native; the returned fixed-domain proof is not a grant or a raw signer.
pub fn sign_reviewed(
    expected: &EnrollmentDecision,
    key: &PqdsaKeyPair,
    current: impl Fn() -> Option<EnrollmentDecision>,
    claim: impl FnOnce(&EnrollmentDecision) -> bool,
) -> Option<Vec<u8>> {
    let lifetime = expected.expires.duration_since(SystemTime::now()).ok()?;
    if lifetime.is_zero()
        || lifetime > Duration::from_secs(30)
        || expected.member.companion_commitment()? != expected.challenge.association
        || expected.challenge.review_binding()? != expected.review
        || node_key_fingerprint(key.public_key().as_ref())?
            != expected.member.installation.installation_key
    {
        return None;
    }
    let transcript = expected.challenge.transcript()?;
    let deadline = Instant::now().checked_add(lifetime)?;
    let live = || {
        Instant::now() < deadline
            && SystemTime::now() < expected.expires
            && current().as_ref() == Some(expected)
    };
    if !live() || !claim(expected) || !live() {
        return None;
    }
    let mut signature = vec![0; ML_DSA_65_SIGNATURE_LEN];
    if key.sign(&transcript, &mut signature).ok()? != signature.len() || !live() {
        return None;
    }
    Some(signature)
}

#[cfg(test)]
mod tests;

/// Native sealed installation-key custody.
pub mod custody;
