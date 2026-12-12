use harw_protocol::onion_rollover::{SignedDecision, SignedOffer, VERSION};
use serde::Deserialize;

use super::{HISTORY_LIMIT, Result, RolloverError};

/// Maximum encoded size of an offline rollover recovery bundle.
pub const MAX_RECOVERY_BUNDLE_BYTES: usize = 2 * 1024 * 1024;

/// Untrusted import containing signed transitions in lineage order. The
/// mounted target verifies every transition with its own enrolled authority.
pub struct RecoveryBundle(Vec<(SignedOffer, SignedDecision)>);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireBundle {
    version: u16,
    transitions: Vec<WireTransition>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireTransition {
    offer: SignedOffer,
    decision: SignedDecision,
}

impl RecoveryBundle {
    /// Decode versioned recovery input. Signature and lineage verification
    /// occur when the bundle is submitted to the exact mounted target.
    pub fn from_json(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_RECOVERY_BUNDLE_BYTES {
            return Err(RolloverError::Capacity);
        }
        let bundle: WireBundle = serde_json::from_slice(bytes).map_err(|_| RolloverError::Invalid)?;
        if bundle.version != VERSION || bundle.transitions.is_empty() {
            return Err(RolloverError::Invalid);
        }
        if bundle.transitions.len() > HISTORY_LIMIT {
            return Err(RolloverError::Capacity);
        }
        Ok(Self(
            bundle.transitions.into_iter().map(|row| (row.offer, row.decision)).collect(),
        ))
    }

    /// Signed records in supplied lineage order.
    pub fn transitions(&self) -> &[(SignedOffer, SignedDecision)] {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rollover::{RoutePinStore, tests::{TestResult, fixture, signed_abort, signed_offer}};

    #[test]
    fn bundle_cannot_supply_trust_or_exceed_the_byte_limit() -> TestResult {
        let (enrollment, signer) = fixture()?;
        let parent = tempfile::tempdir()?;
        let store = RoutePinStore::provision(&parent.path().join("pins"), enrollment.clone())?;
        let candidate = "aibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibejsqd.onion:443";
        let offer = signed_offer(&enrollment, &store.current()?, 2, candidate, &signer)?;
        let decision = signed_abort(&offer, &signer)?;
        let mut wire = serde_json::json!({"version": VERSION, "transitions": [
            {"offer": &offer, "decision": &decision}
        ]});
        let bundle = RecoveryBundle::from_json(&serde_json::to_vec(&wire)?)?;
        assert!(bundle.transitions() == &[(offer, decision)]);
        wire["authority_public_key_hex"] = "new".into();
        let untrusted = serde_json::to_vec(&wire)?;
        assert!(matches!(RecoveryBundle::from_json(&untrusted), Err(RolloverError::Invalid)));
        let oversized = vec![b' '; MAX_RECOVERY_BUNDLE_BYTES + 1];
        assert!(matches!(RecoveryBundle::from_json(&oversized), Err(RolloverError::Capacity)));
        Ok(())
    }
}
