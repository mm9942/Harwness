//! Canonical commitments for a separately enrolled Status Hub observer.
//! These records do not authorize a dial, update a pin, or participate in
//! Client rollout. The caller must verify both signer chains and obtain
//! fresh proof from the exact committed Owner before a durable change.

use serde::{Deserialize, Serialize};

use super::{Digest, RolloverPlane, RouteScope, RouteVersion, ShapeError, append_text, digest};
use crate::channel::CLIENT_ONION_SERVICE;

pub mod genesis_status;
pub mod managed_status;

pub const HUB_OBSERVER_VERSION: u16 = 1;
pub const HUB_GENESIS_PROOF_VERSION: u16 = 1;

/// Fresh Owner-process proof on the exact committed managed Client publication.
pub const HUB_SUCCESSOR_PROOF_PATH: &str = "/v1/hub/owner-observer-successor";

/// Trusted bootstrap inputs. Fingerprints are BLAKE3 of the exact raw
/// public keys. Copies from a peer, report or Client receipt are not trust.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HubObserverScope {
    pub deployment: String,
    pub client_scope: Digest,
    pub client_authority_key: Digest,
    pub owner_node: String,
    pub owner_transport_key: Digest,
    pub owner_process_key: Digest,
    pub hub_node: String,
    pub hub_transport_key: Digest,
    pub hub_onion: String,
    pub observer_authority_id: String,
    pub observer_authority_version: u32,
    pub observer_authority_key: Digest,
}

impl HubObserverScope {
    pub fn commitment(&self) -> Result<Digest, ShapeError> {
        let keys = [
            self.client_authority_key,
            self.owner_transport_key,
            self.owner_process_key,
            self.hub_transport_key,
            self.observer_authority_key,
        ];
        if self.client_scope == [0; 32]
            || self.owner_node == self.hub_node
            || self.observer_authority_version == 0
            || keys
                .iter()
                .enumerate()
                .any(|(index, key)| *key == [0; 32] || keys[..index].contains(key))
        {
            return Err(ShapeError::Field);
        }
        onion_host(&self.hub_onion)?;
        let mut bytes = b"harw:onion-rollover:hub-observer-scope:v1\0".to_vec();
        for field in [
            &self.deployment,
            &self.owner_node,
            &self.hub_node,
            &self.observer_authority_id,
        ] {
            append_text(&mut bytes, field, 128)?;
        }
        append_text(&mut bytes, &self.hub_onion, 68)?;
        bytes.extend(self.client_scope);
        bytes.extend(self.observer_authority_version.to_be_bytes());
        for key in keys {
            bytes.extend(key);
        }
        Ok(digest(&bytes))
    }

    /// Compare against the exact independently verified Client scope and
    /// signer. This is a match check, not signature or enrollment verification.
    pub fn matches_client(
        &self,
        client: &RouteScope,
        authority_key: Digest,
    ) -> Result<(), ShapeError> {
        self.commitment()?;
        if client.plane != RolloverPlane::Client
            || client.service != CLIENT_ONION_SERVICE
            || client.deployment != self.deployment
            || client.node != self.owner_node
            || client.transport_fingerprint != self.owner_transport_key
            || client.recipient_node == self.hub_node
            || client.recipient_fingerprint == self.hub_transport_key
            || client.commitment()? != self.client_scope
            || authority_key != self.client_authority_key
        {
            return Err(ShapeError::Field);
        }
        Ok(())
    }
}

/// Durable observer floor. `prior` is absent only for operator enrollment,
/// which can start from an independently verified current Client record.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HubObserverCheckpoint {
    pub version: u16,
    pub scope: Digest,
    pub prior: Option<Digest>,
    pub owner_route: RouteVersion,
    /// The exact active Client anchor or signed commit’s decision digest.
    pub client_record: Digest,
}

impl HubObserverCheckpoint {
    /// Use the independently enrolled observer locator authority to sign
    /// this transcript. It cannot be substituted for a Client receipt.
    pub fn transcript(&self, scope: &HubObserverScope) -> Result<Vec<u8>, ShapeError> {
        if self.version != HUB_OBSERVER_VERSION {
            return Err(ShapeError::Version);
        }
        if self.scope != scope.commitment()?
            || self.client_record == [0; 32]
            || self.prior == Some([0; 32])
            || onion_host(&self.owner_route.locator)? == onion_host(&scope.hub_onion)?
        {
            return Err(ShapeError::Field);
        }
        let mut bytes = b"harw:onion-rollover:hub-observer-checkpoint:v1\0".to_vec();
        bytes.extend(self.version.to_be_bytes());
        bytes.extend(self.scope);
        bytes.extend(self.prior.unwrap_or([0; 32]));
        self.owner_route.append(&mut bytes)?;
        bytes.extend(self.client_record);
        Ok(bytes)
    }

    pub fn commitment(&self, scope: &HubObserverScope) -> Result<Digest, ShapeError> {
        Ok(digest(&self.transcript(scope)?))
    }

    /// Compare against the trusted durable floor before persistence. A
    /// skipped Client generation still requires verified Client lineage.
    pub fn follows(&self, current: &Self, scope: &HubObserverScope) -> Result<(), ShapeError> {
        self.transcript(scope)?;
        if self.prior != Some(current.commitment(scope)?)
            || self.owner_route.generation <= current.owner_route.generation
        {
            return Err(ShapeError::Generation);
        }
        if self.client_record == current.client_record
            || onion_host(&self.owner_route.locator)? == onion_host(&current.owner_route.locator)?
        {
            return Err(ShapeError::Field);
        }
        Ok(())
    }
}

/// The exact enrolled genesis anchor, named by the independent observer
/// before the first Client Commit. It is a different record than the
/// checkpoint and never satisfies a managed successor check.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HubGenesisProof {
    pub version: u16,
    pub scope: Digest,
    pub genesis_route: RouteVersion,
    /// The enrolled root anchor of the Client route, not a decision digest.
    pub genesis_record: Digest,
    pub owner_transport_key: Digest,
    pub client_authority_key: Digest,
}

impl HubGenesisProof {
    /// Canonical bytes for the independently enrolled observer signature.
    /// The verifier still compares the anchor with its own Client history
    /// and keeps the genesis address distinct from the Hub address.
    pub fn transcript(&self, scope: &HubObserverScope) -> Result<Vec<u8>, ShapeError> {
        if self.version != HUB_GENESIS_PROOF_VERSION {
            return Err(ShapeError::Version);
        }
        if self.genesis_route.generation != 1 {
            return Err(ShapeError::Generation);
        }
        if self.scope != scope.commitment()?
            || self.genesis_record == [0; 32]
            || self.owner_transport_key != scope.owner_transport_key
            || self.client_authority_key != scope.client_authority_key
        {
            return Err(ShapeError::Field);
        }
        let mut bytes = b"harw:onion-rollover:hub-genesis-proof:v1\0".to_vec();
        bytes.extend(self.version.to_be_bytes());
        bytes.extend(self.scope);
        self.genesis_route.append(&mut bytes)?;
        bytes.extend(self.genesis_record);
        bytes.extend(self.owner_transport_key);
        bytes.extend(self.client_authority_key);
        Ok(bytes)
    }

    pub fn commitment(&self, scope: &HubObserverScope) -> Result<Digest, ShapeError> {
        Ok(digest(&self.transcript(scope)?))
    }
}

// Bound canonical textual shape. Arti's v3 checksum and version are still
// verified by the Onion adapter before dial or enrollment.
fn onion_host(locator: &str) -> Result<&str, ShapeError> {
    let (host, port) = locator.rsplit_once(':').ok_or(ShapeError::Field)?;
    let label = host.strip_suffix(".onion").ok_or(ShapeError::Field)?;
    if label.len() != 56
        || !label
            .bytes()
            .all(|byte| matches!(byte, b'a'..=b'z' | b'2'..=b'7'))
        || port.starts_with('0')
        || !port.bytes().all(|byte| byte.is_ascii_digit())
        || !port.parse::<u16>().is_ok_and(|value| value != 0)
    {
        return Err(ShapeError::Field);
    }
    Ok(host)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Result<(HubObserverScope, RouteScope, HubObserverCheckpoint), ShapeError> {
        let client = RouteScope {
            deployment: "deployment".into(),
            service: CLIENT_ONION_SERVICE.into(),
            plane: RolloverPlane::Client,
            node: "owner".into(),
            transport_fingerprint: [1; 32],
            tenant: "tenant".into(),
            recipient_node: "phone".into(),
            recipient_fingerprint: [6; 32],
            enrollment_revision: 1,
            policy_revision: 1,
            authority_id: "client".into(),
            authority_version: 1,
        };
        let scope = HubObserverScope {
            deployment: client.deployment.clone(),
            client_scope: client.commitment()?,
            client_authority_key: [2; 32],
            owner_node: client.node.clone(),
            owner_transport_key: client.transport_fingerprint,
            owner_process_key: [3; 32],
            hub_node: "status-hub".into(),
            hub_transport_key: [4; 32],
            hub_onion: format!("{}.onion:443", "a".repeat(56)),
            observer_authority_id: "observer".into(),
            observer_authority_version: 1,
            observer_authority_key: [5; 32],
        };
        let initial = HubObserverCheckpoint {
            version: HUB_OBSERVER_VERSION,
            scope: scope.commitment()?,
            prior: None,
            owner_route: RouteVersion {
                generation: 1,
                locator: format!("{}.onion:443", "b".repeat(56)),
            },
            client_record: [7; 32],
        };
        Ok((scope, client, initial))
    }

    fn genesis_proof(scope: &HubObserverScope, initial: &HubObserverCheckpoint) -> HubGenesisProof {
        HubGenesisProof {
            version: HUB_GENESIS_PROOF_VERSION,
            scope: initial.scope,
            genesis_route: initial.owner_route.clone(),
            genesis_record: initial.client_record,
            owner_transport_key: scope.owner_transport_key,
            client_authority_key: scope.client_authority_key,
        }
    }

    #[test]
    fn genesis_transcript_keeps_its_signed_bytes() -> Result<(), ShapeError> {
        let (scope, _, initial) = fixture()?;
        let proof = genesis_proof(&scope, &initial);
        let mut expected = b"harw:onion-rollover:hub-genesis-proof:v1\0".to_vec();
        expected.extend([0, 1]);
        expected.extend(scope.commitment()?);
        expected.extend([0, 0, 0, 0, 0, 0, 0, 1]);
        // 56 label bytes, ".onion" and ":443".
        expected.extend([0, 66]);
        expected.extend(format!("{}.onion:443", "b".repeat(56)).as_bytes());
        expected.extend([7; 32]);
        expected.extend([1; 32]);
        expected.extend([2; 32]);
        assert_eq!(proof.transcript(&scope)?, expected);
        assert_eq!(proof.commitment(&scope)?, digest(&expected));
        Ok(())
    }

    #[test]
    fn genesis_transcript_refuses_every_foreign_field() -> Result<(), ShapeError> {
        let (scope, _, initial) = fixture()?;
        let changes: [(fn(&mut HubGenesisProof), ShapeError); 7] = [
            (|proof| proof.version = 2, ShapeError::Version),
            (
                |proof| proof.genesis_route.generation = 2,
                ShapeError::Generation,
            ),
            (
                |proof| proof.genesis_route.generation = 0,
                ShapeError::Generation,
            ),
            (|proof| proof.genesis_record = [0; 32], ShapeError::Field),
            (|proof| proof.scope = [9; 32], ShapeError::Field),
            (
                |proof| proof.owner_transport_key = [9; 32],
                ShapeError::Field,
            ),
            (
                |proof| proof.client_authority_key = [9; 32],
                ShapeError::Field,
            ),
        ];
        for (change, refusal) in changes {
            let mut proof = genesis_proof(&scope, &initial);
            change(&mut proof);
            assert_eq!(proof.transcript(&scope), Err(refusal));
        }
        Ok(())
    }

    #[test]
    fn genesis_proof_and_checkpoint_never_parse_as_each_other()
    -> Result<(), Box<dyn std::error::Error>> {
        let (scope, _, initial) = fixture()?;
        let genesis = serde_json::to_vec(&genesis_proof(&scope, &initial))?;
        let managed = serde_json::to_vec(&initial)?;
        assert!(serde_json::from_slice::<HubGenesisProof>(&genesis).is_ok());
        assert!(serde_json::from_slice::<HubObserverCheckpoint>(&genesis).is_err());
        assert!(serde_json::from_slice::<HubGenesisProof>(&managed).is_err());
        Ok(())
    }

    #[test]
    fn enrollment_keeps_the_hub_and_signers_independent() -> Result<(), ShapeError> {
        let (mut scope, mut client, _) = fixture()?;
        scope.matches_client(&client, scope.client_authority_key)?;
        assert!(scope.matches_client(&client, [9; 32]).is_err());
        client.recipient_fingerprint = scope.hub_transport_key;
        scope.client_scope = client.commitment()?;
        assert!(
            scope
                .matches_client(&client, scope.client_authority_key)
                .is_err()
        );
        scope.observer_authority_key = scope.client_authority_key;
        assert!(scope.commitment().is_err());
        Ok(())
    }

    #[test]
    fn checkpoint_rejects_stale_floor_port_changes_and_hub_locator() -> Result<(), ShapeError> {
        let (scope, _, initial) = fixture()?;
        let mut next = initial.clone();
        next.prior = Some(initial.commitment(&scope)?);
        next.owner_route.generation = 3;
        next.owner_route.locator = format!("{}.onion:443", "c".repeat(56));
        next.client_record = [8; 32];
        next.follows(&initial, &scope)?;
        assert!(next.follows(&next, &scope).is_err());
        let accepted = next.clone();
        next.prior = Some([9; 32]);
        assert!(next.follows(&initial, &scope).is_err());
        next = accepted;
        next.owner_route.locator = format!("{}.onion:8443", "b".repeat(56));
        assert!(next.follows(&initial, &scope).is_err());
        next.owner_route.locator = scope.hub_onion.clone();
        assert!(next.transcript(&scope).is_err());
        Ok(())
    }
}
