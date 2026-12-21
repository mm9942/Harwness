use harw_protocol::onion_rollover::{
    ML_DSA_87_SIGNATURE_BYTES, RouteDecision, RouteOffer, SignedDecision, SignedOffer, VERSION,
};
use serde::{Deserialize, Serialize};

use super::{HISTORY_LIMIT, Result, RolloverError};

/// Maximum encoded size of an offline rollover recovery bundle.
pub const MAX_RECOVERY_BUNDLE_BYTES: usize = 2 * 1024 * 1024;

/// Untrusted import containing signed transitions in lineage order. The
/// mounted target verifies every transition with its own enrolled authority.
pub struct RecoveryBundle(Vec<(SignedOffer, SignedDecision)>);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireBundle<T> {
    version: u16,
    transitions: Vec<T>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireTransition {
    offer: SignedOffer,
    decision: SignedDecision,
}

// Keep the original JSON for older recipients throughout their 32-entry
// lifetime. Larger exports use lowercase hexadecimal signatures, keeping the
// *same* 2 MiB untrusted-input limit and the exact original signed records.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CompactTransition {
    offer: RouteOffer,
    decision: RouteDecision,
    offer_signature_hex: String,
    decision_signature_hex: String,
}

fn signature(text: &str) -> Result<Vec<u8>> {
    if text.len() != 2 * ML_DSA_87_SIGNATURE_BYTES || text.bytes().any(|b| b.is_ascii_uppercase()) {
        return Err(RolloverError::Invalid);
    }
    hex::decode(text).map_err(|_| RolloverError::Invalid)
}

impl RecoveryBundle {
    /// Encode only signed offers and decisions. No transport addresses
    /// outside the signed chain, credentials, progress or trust material.
    pub fn to_json(rows: &[(SignedOffer, SignedDecision)]) -> Result<Vec<u8>> {
        if rows.is_empty() || rows.len() > HISTORY_LIMIT {
            return Err(RolloverError::Capacity);
        }
        let bytes = if rows.len() <= 32 {
            let transitions = rows
                .iter()
                .cloned()
                .map(|(offer, decision)| WireTransition { offer, decision })
                .collect();
            serde_json::to_vec(&WireBundle {
                version: VERSION,
                transitions,
            })
        } else {
            let transitions = rows
                .iter()
                .map(|(offer, decision)| CompactTransition {
                    offer: offer.offer.clone(),
                    decision: decision.decision.clone(),
                    offer_signature_hex: hex::encode(&offer.signature),
                    decision_signature_hex: hex::encode(&decision.signature),
                })
                .collect();
            serde_json::to_vec(&WireBundle {
                version: VERSION,
                transitions,
            })
        }
        .map_err(|_| RolloverError::Invalid)?;
        if bytes.len() > MAX_RECOVERY_BUNDLE_BYTES {
            return Err(RolloverError::Capacity);
        }
        Ok(bytes)
    }

    /// Decode versioned recovery input. Signature and lineage verification
    /// occur when the bundle is submitted to the exact mounted target.
    pub fn from_json(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_RECOVERY_BUNDLE_BYTES {
            return Err(RolloverError::Capacity);
        }
        let (version, rows): (_, Vec<_>) =
            if let Ok(bundle) = serde_json::from_slice::<WireBundle<WireTransition>>(bytes) {
                (
                    bundle.version,
                    bundle
                        .transitions
                        .into_iter()
                        .map(|row| (row.offer, row.decision))
                        .collect(),
                )
            } else {
                let bundle: WireBundle<CompactTransition> =
                    serde_json::from_slice(bytes).map_err(|_| RolloverError::Invalid)?;
                if bundle.transitions.len() > HISTORY_LIMIT {
                    return Err(RolloverError::Capacity);
                }
                let rows = bundle
                    .transitions
                    .into_iter()
                    .map(|row| {
                        Ok((
                            SignedOffer {
                                offer: row.offer,
                                signature: signature(&row.offer_signature_hex)?,
                            },
                            SignedDecision {
                                decision: row.decision,
                                signature: signature(&row.decision_signature_hex)?,
                            },
                        ))
                    })
                    .collect::<Result<_>>()?;
                (bundle.version, rows)
            };
        if version != VERSION || rows.is_empty() {
            return Err(RolloverError::Invalid);
        }
        if rows.len() > HISTORY_LIMIT {
            return Err(RolloverError::Capacity);
        }
        Ok(Self(rows))
    }

    /// Signed records in supplied lineage order.
    pub fn transitions(&self) -> &[(SignedOffer, SignedDecision)] {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rollover::{
        RoutePinStore,
        tests::{TestResult, fixture, signed_abort, signed_offer},
    };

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
        let rows = vec![(offer.clone(), decision.clone()); HISTORY_LIMIT];
        let compact = RecoveryBundle::to_json(&rows)?;
        assert!(compact.len() <= MAX_RECOVERY_BUNDLE_BYTES);
        assert!(RecoveryBundle::from_json(&compact)?.transitions() == rows);
        assert!(bundle.transitions() == &[(offer, decision)]);
        wire["authority_public_key_hex"] = "new".into();
        let untrusted = serde_json::to_vec(&wire)?;
        assert!(matches!(
            RecoveryBundle::from_json(&untrusted),
            Err(RolloverError::Invalid)
        ));
        let oversized = vec![b' '; MAX_RECOVERY_BUNDLE_BYTES + 1];
        assert!(matches!(
            RecoveryBundle::from_json(&oversized),
            Err(RolloverError::Capacity)
        ));
        Ok(())
    }
}
