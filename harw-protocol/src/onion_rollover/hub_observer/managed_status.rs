//! Versioned comparison values for a reserved managed Owner Status read.
//! Wire values never select a transport, authorize a read or update a floor.

use harw_types::SessionId;
use serde::{Deserialize, Serialize};

use crate::owner_placement::{
    OwnerObservationReservationId, OwnerPlacementLookupId, OwnerPlacementLookupPair,
};

use super::{
    Digest, HubObserverCheckpoint, HubObserverScope, RouteScope, RouteVersion, ShapeError,
};

pub const MANAGED_OWNER_STATUS_FEATURE: &str = "direct-owner-status.managed.v1";
pub const MANAGED_OWNER_STATUS_WS_PATH: &str = "/harw/owner-status/managed/v1";
pub const MANAGED_OWNER_STATUS_SUBPROTOCOL: &str = "harw.owner-status.managed.v1";
pub const MANAGED_OWNER_PROOF_PATH: &str = "/v1/owner/managed-placement-proof";
pub const MANAGED_OWNER_STATUS_PAIR_PATH: &str = "/v1/hub/managed-owner-placement-pair";
pub const MAX_MANAGED_STATUS_PAIR_BYTES: usize = 4096;
const MAX_ID_BYTES: usize = 128;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedStatusClient {
    scope: Digest,
    locator_generation: u64,
    commit: Digest,
}

impl ManagedStatusClient {
    /// Compose from an independently checked local Client publication
    /// and completed signed Commit. This constructor only checks shape.
    pub fn from_publication(
        scope: &RouteScope,
        route: &RouteVersion,
        commit: Digest,
    ) -> Result<Self, ShapeError> {
        if scope.plane != super::RolloverPlane::Client
            || scope.service != super::CLIENT_ONION_SERVICE
        {
            return Err(ShapeError::Field);
        }
        let result = Self {
            scope: scope.commitment()?,
            locator_generation: route.generation,
            commit,
        };
        result.check()?;
        Ok(result)
    }

    fn check(&self) -> Result<(), ShapeError> {
        if self.locator_generation <= 1 {
            return Err(ShapeError::Generation);
        }
        if self.scope == [0; 32] || self.commit == [0; 32] {
            return Err(ShapeError::Field);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedStatusStamp {
    client: ManagedStatusClient,
    observer_scope: Digest,
    observer_checkpoint: Digest,
}

impl ManagedStatusStamp {
    /// Form comparison values only. Signature, retained floor and live
    /// publication must be independently verified by the receiving role.
    pub fn from_checkpoint(
        scope: &HubObserverScope,
        checkpoint: &HubObserverCheckpoint,
    ) -> Result<Self, ShapeError> {
        let stamp = Self {
            client: ManagedStatusClient {
                scope: scope.client_scope,
                locator_generation: checkpoint.owner_route.generation,
                commit: checkpoint.client_record,
            },
            observer_scope: scope.commitment()?,
            observer_checkpoint: checkpoint.commitment(scope)?,
        };
        stamp.canonical_bytes()?;
        Ok(stamp)
    }

    pub const fn client(&self) -> ManagedStatusClient {
        self.client
    }

    pub const fn observer_checkpoint(&self) -> Digest {
        self.observer_checkpoint
    }

    /// Stable fixed-width encoding within the managed process signature
    /// domain. Wire JSON serialization order has no signature significance.
    pub fn canonical_bytes(&self) -> Result<[u8; 136], ShapeError> {
        self.client.check()?;
        if self.observer_scope == [0; 32] || self.observer_checkpoint == [0; 32] {
            return Err(ShapeError::Field);
        }
        let mut bytes = [0; 136];
        bytes[..32].copy_from_slice(&self.client.scope);
        bytes[32..40].copy_from_slice(&self.client.locator_generation.to_be_bytes());
        bytes[40..72].copy_from_slice(&self.client.commit);
        bytes[72..104].copy_from_slice(&self.observer_scope);
        bytes[104..].copy_from_slice(&self.observer_checkpoint);
        Ok(bytes)
    }
}

/// New fixed path and version. The legacy pair never parses these structs.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedStatusPairRequest {
    version: u8,
    session: SessionId,
    reservation: Digest,
    client: ManagedStatusClient,
}

impl ManagedStatusPairRequest {
    pub fn new(
        session: SessionId,
        reservation: &OwnerObservationReservationId,
        client: ManagedStatusClient,
    ) -> Option<Self> {
        client.check().ok()?;
        valid_id(session.as_str()).then_some(Self {
            version: 1,
            session,
            reservation: *reservation.as_bytes(),
            client,
        })
    }

    pub fn into_parts(
        self,
    ) -> Option<(
        SessionId,
        OwnerObservationReservationId,
        ManagedStatusClient,
    )> {
        self.client.check().ok()?;
        if self.version != 1 || !valid_id(self.session.as_str()) {
            return None;
        }
        Some((
            self.session,
            OwnerObservationReservationId::from_bytes(self.reservation)?,
            self.client,
        ))
    }
}

/// Strict typed reply on the pinned independent Hub connection. Owner
/// incarnation fields are comparisons, as in the existing static pair.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedStatusPairReply {
    version: u8,
    session: SessionId,
    reservation: Digest,
    before: Digest,
    after: Digest,
    owner: ManagedStatusOwner,
    stamp: ManagedStatusStamp,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedStatusOwner {
    pub node: harw_types::NodeId,
    pub instance: String,
    pub placement_generation: std::num::NonZeroU64,
    pub owner_epoch: std::num::NonZeroU64,
}

impl ManagedStatusPairReply {
    pub fn new(
        session: SessionId,
        reservation: &OwnerObservationReservationId,
        pair: OwnerPlacementLookupPair,
        owner: ManagedStatusOwner,
        stamp: ManagedStatusStamp,
    ) -> Option<Self> {
        stamp.canonical_bytes().ok()?;
        if !valid_id(session.as_str())
            || !valid_id(owner.node.as_str())
            || !valid_id(&owner.instance)
        {
            return None;
        }
        let (before, after) = pair.into_ids();
        Some(Self {
            version: 1,
            session,
            reservation: *reservation.as_bytes(),
            before: *before.as_bytes(),
            after: *after.as_bytes(),
            owner,
            stamp,
        })
    }

    /// Compare original request correlation and the independently selected
    /// Client tuple before returning usable typed lookup selectors.
    pub fn match_request(
        self,
        session: &SessionId,
        reservation: &OwnerObservationReservationId,
        client: ManagedStatusClient,
    ) -> Option<(
        OwnerPlacementLookupPair,
        ManagedStatusOwner,
        ManagedStatusStamp,
    )> {
        self.stamp.canonical_bytes().ok()?;
        if self.version != 1
            || &self.session != session
            || &self.reservation != reservation.as_bytes()
            || self.stamp.client() != client
            || !valid_id(session.as_str())
            || !valid_id(self.owner.node.as_str())
            || !valid_id(&self.owner.instance)
        {
            return None;
        }
        let pair = OwnerPlacementLookupPair::new(
            OwnerPlacementLookupId::from_bytes(self.before)?,
            OwnerPlacementLookupId::from_bytes(self.after)?,
        )?;
        Some((pair, self.owner, self.stamp))
    }
}

pub(super) fn valid_id(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= MAX_ID_BYTES && !value.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_pair_is_closed_and_checks_original_visit() -> Result<(), Box<dyn std::error::Error>>
    {
        let client = ManagedStatusClient {
            scope: [1; 32],
            locator_generation: 2,
            commit: [2; 32],
        };
        let stamp = ManagedStatusStamp {
            client,
            observer_scope: [3; 32],
            observer_checkpoint: [4; 32],
        };
        let session = SessionId::new();
        let reservation =
            OwnerObservationReservationId::from_bytes([5; 32]).ok_or("reservation")?;
        let request = ManagedStatusPairRequest::new(session.clone(), &reservation, client)
            .ok_or("request")?;
        let mut unknown = serde_json::to_value(request)?;
        unknown["locator"] = "unused.onion:443".into();
        assert!(serde_json::from_value::<ManagedStatusPairRequest>(unknown).is_err());
        let request = ManagedStatusPairRequest::new(session.clone(), &reservation, client)
            .ok_or("request")?;
        let mut wrong_version = serde_json::to_value(request)?;
        wrong_version["version"] = 0.into();
        let decoded: ManagedStatusPairRequest = serde_json::from_value(wrong_version)?;
        assert!(decoded.into_parts().is_none());

        let reply = || -> Option<ManagedStatusPairReply> {
            ManagedStatusPairReply::new(
                session.clone(),
                &reservation,
                OwnerPlacementLookupPair::new(
                    OwnerPlacementLookupId::from_bytes([6; 32])?,
                    OwnerPlacementLookupId::from_bytes([7; 32])?,
                )?,
                ManagedStatusOwner {
                    node: harw_types::NodeId::try_from_str("owner").ok()?,
                    instance: "instance".into(),
                    placement_generation: std::num::NonZeroU64::MIN,
                    owner_epoch: std::num::NonZeroU64::MIN,
                },
                stamp,
            )
        };
        assert!(
            reply()
                .ok_or("reply")?
                .match_request(&session, &reservation, client)
                .is_some()
        );
        let old = ManagedStatusClient {
            locator_generation: 1,
            ..client
        };
        assert!(ManagedStatusPairRequest::new(session.clone(), &reservation, old).is_none());
        let other = ManagedStatusClient {
            commit: [8; 32],
            ..client
        };
        assert!(
            reply()
                .ok_or("reply")?
                .match_request(&session, &reservation, other)
                .is_none()
        );
        let other_reservation =
            OwnerObservationReservationId::from_bytes([8; 32]).ok_or("reservation")?;
        assert!(
            reply()
                .ok_or("reply")?
                .match_request(&session, &other_reservation, client)
                .is_none()
        );
        Ok(())
    }
}
