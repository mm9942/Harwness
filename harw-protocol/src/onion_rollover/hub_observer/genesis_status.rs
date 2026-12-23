//! Versioned comparison values for an Owner Status read before the first
//! Client Commit. This lane is separate from the managed successor lane: its
//! types mean generation one and no value converts between both lanes. Wire
//! values never select a transport, authorize a read or close the lane.

use harw_types::SessionId;
use serde::{Deserialize, Serialize};

use crate::owner_placement::{
    OwnerObservationReservationId, OwnerPlacementLookupId, OwnerPlacementLookupPair,
};

use super::{
    Digest, HubGenesisProof, HubObserverScope, RouteScope, RouteVersion, ShapeError,
    managed_status::{ManagedStatusOwner, valid_id},
    onion_host,
};

pub const GENESIS_OWNER_STATUS_FEATURE: &str = "direct-owner-status.genesis.v1";
pub const GENESIS_OWNER_STATUS_WS_PATH: &str = "/harw/owner-status/genesis/v1";
pub const GENESIS_OWNER_STATUS_SUBPROTOCOL: &str = "harw.owner-status.genesis.v1";
pub const GENESIS_OWNER_PROOF_PATH: &str = "/v1/owner/genesis-placement-proof";
pub const GENESIS_OWNER_STATUS_PAIR_PATH: &str = "/v1/hub/genesis-owner-placement-pair";
pub const MAX_GENESIS_STATUS_PAIR_BYTES: usize = 4096;

/// The enrolled generation-one route of one Client scope. There is no
/// generation on the wire. The anchor already commits to it.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenesisStatusClient {
    scope: Digest,
    genesis_record: Digest,
}

impl GenesisStatusClient {
    /// Compose from an independently checked local Client publication and its
    /// enrolled root anchor, never from a signed Commit. This constructor
    /// only checks shape.
    pub fn from_publication(
        scope: &RouteScope,
        route: &RouteVersion,
        genesis_record: Digest,
    ) -> Result<Self, ShapeError> {
        if scope.plane != super::RolloverPlane::Client
            || scope.service != super::CLIENT_ONION_SERVICE
        {
            return Err(ShapeError::Field);
        }
        if route.generation != 1 {
            return Err(ShapeError::Generation);
        }
        onion_host(&route.locator)?;
        let result = Self {
            scope: scope.commitment()?,
            genesis_record,
        };
        result.check()?;
        Ok(result)
    }

    fn check(&self) -> Result<(), ShapeError> {
        if self.scope == [0; 32] || self.genesis_record == [0; 32] {
            return Err(ShapeError::Field);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenesisStatusStamp {
    genesis: GenesisStatusClient,
    observer_scope: Digest,
    observer_proof: Digest,
}

impl GenesisStatusStamp {
    /// Form comparison values only. The receiving role must independently
    /// verify the signature, the missing Commit and the live publication.
    pub fn from_proof(
        scope: &HubObserverScope,
        proof: &HubGenesisProof,
    ) -> Result<Self, ShapeError> {
        let stamp = Self {
            genesis: GenesisStatusClient {
                scope: scope.client_scope,
                genesis_record: proof.genesis_record,
            },
            observer_scope: scope.commitment()?,
            observer_proof: proof.commitment(scope)?,
        };
        if onion_host(&proof.genesis_route.locator)? == onion_host(&scope.hub_onion)? {
            return Err(ShapeError::Field);
        }
        stamp.canonical_bytes()?;
        Ok(stamp)
    }

    pub const fn client(&self) -> GenesisStatusClient {
        self.genesis
    }

    pub const fn observer_proof(&self) -> Digest {
        self.observer_proof
    }

    /// Stable fixed-width encoding within the genesis process signature
    /// domain. Wire JSON serialization order has no signature significance.
    pub fn canonical_bytes(&self) -> Result<[u8; 128], ShapeError> {
        self.genesis.check()?;
        if self.observer_scope == [0; 32] || self.observer_proof == [0; 32] {
            return Err(ShapeError::Field);
        }
        let mut bytes = [0; 128];
        bytes[..32].copy_from_slice(&self.genesis.scope);
        bytes[32..64].copy_from_slice(&self.genesis.genesis_record);
        bytes[64..96].copy_from_slice(&self.observer_scope);
        bytes[96..].copy_from_slice(&self.observer_proof);
        Ok(bytes)
    }
}

/// Own fixed path and field names. Neither the legacy nor the managed pair
/// parses these structs.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenesisStatusPairRequest {
    version: u8,
    session: SessionId,
    reservation: Digest,
    genesis: GenesisStatusClient,
}

impl GenesisStatusPairRequest {
    pub fn new(
        session: SessionId,
        reservation: &OwnerObservationReservationId,
        genesis: GenesisStatusClient,
    ) -> Option<Self> {
        genesis.check().ok()?;
        valid_id(session.as_str()).then_some(Self {
            version: 1,
            session,
            reservation: *reservation.as_bytes(),
            genesis,
        })
    }

    pub fn into_parts(
        self,
    ) -> Option<(
        SessionId,
        OwnerObservationReservationId,
        GenesisStatusClient,
    )> {
        self.genesis.check().ok()?;
        if self.version != 1 || !valid_id(self.session.as_str()) {
            return None;
        }
        Some((
            self.session,
            OwnerObservationReservationId::from_bytes(self.reservation)?,
            self.genesis,
        ))
    }
}

/// Strict typed reply on the pinned independent Hub connection. Owner
/// incarnation fields are comparisons without any lane meaning.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenesisStatusPairReply {
    version: u8,
    session: SessionId,
    reservation: Digest,
    before: Digest,
    after: Digest,
    owner: ManagedStatusOwner,
    genesis_stamp: GenesisStatusStamp,
}

impl GenesisStatusPairReply {
    pub fn new(
        session: SessionId,
        reservation: &OwnerObservationReservationId,
        pair: OwnerPlacementLookupPair,
        owner: ManagedStatusOwner,
        stamp: GenesisStatusStamp,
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
            genesis_stamp: stamp,
        })
    }

    /// Compare original request correlation and the independently selected
    /// genesis tuple before returning usable typed lookup selectors.
    pub fn match_request(
        self,
        session: &SessionId,
        reservation: &OwnerObservationReservationId,
        genesis: GenesisStatusClient,
    ) -> Option<(
        OwnerPlacementLookupPair,
        ManagedStatusOwner,
        GenesisStatusStamp,
    )> {
        self.genesis_stamp.canonical_bytes().ok()?;
        if self.version != 1
            || &self.session != session
            || &self.reservation != reservation.as_bytes()
            || self.genesis_stamp.client() != genesis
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
        Some((pair, self.owner, self.genesis_stamp))
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use super::super::managed_status::{
        ManagedStatusClient, ManagedStatusPairReply, ManagedStatusPairRequest, ManagedStatusStamp,
    };
    use super::super::{
        HUB_GENESIS_PROOF_VERSION, HUB_OBSERVER_VERSION, HubObserverCheckpoint, RolloverPlane,
    };
    use super::*;
    use crate::channel::CLIENT_ONION_SERVICE;

    fn locator(label: &str) -> String {
        format!("{}.onion:443", label.repeat(56))
    }

    fn client_scope() -> RouteScope {
        RouteScope {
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
        }
    }

    fn route(generation: u64) -> RouteVersion {
        RouteVersion {
            generation,
            locator: locator("b"),
        }
    }

    fn observer_scope() -> Result<HubObserverScope, ShapeError> {
        Ok(HubObserverScope {
            deployment: "deployment".into(),
            client_scope: client_scope().commitment()?,
            client_authority_key: [2; 32],
            owner_node: "owner".into(),
            owner_transport_key: [1; 32],
            owner_process_key: [3; 32],
            hub_node: "status-hub".into(),
            hub_transport_key: [4; 32],
            hub_onion: locator("a"),
            observer_authority_id: "observer".into(),
            observer_authority_version: 1,
            observer_authority_key: [5; 32],
        })
    }

    fn proof(scope: &HubObserverScope) -> Result<HubGenesisProof, ShapeError> {
        Ok(HubGenesisProof {
            version: HUB_GENESIS_PROOF_VERSION,
            scope: scope.commitment()?,
            genesis_route: route(1),
            genesis_record: [7; 32],
            owner_transport_key: scope.owner_transport_key,
            client_authority_key: scope.client_authority_key,
        })
    }

    fn owner() -> Result<ManagedStatusOwner, Box<dyn Error>> {
        Ok(ManagedStatusOwner {
            node: harw_types::NodeId::try_from_str("owner")?,
            instance: "instance".into(),
            placement_generation: std::num::NonZeroU64::MIN,
            owner_epoch: std::num::NonZeroU64::MIN,
        })
    }

    fn pair() -> Option<OwnerPlacementLookupPair> {
        OwnerPlacementLookupPair::new(
            OwnerPlacementLookupId::from_bytes([8; 32])?,
            OwnerPlacementLookupId::from_bytes([9; 32])?,
        )
    }

    #[test]
    fn genesis_client_names_only_an_enrolled_first_client_route() -> Result<(), ShapeError> {
        let scope = client_scope();
        let accepted = GenesisStatusClient::from_publication(&scope, &route(1), [7; 32])?;
        assert!(accepted.check().is_ok());
        for generation in [0, 2] {
            assert_eq!(
                GenesisStatusClient::from_publication(&scope, &route(generation), [7; 32]).err(),
                Some(ShapeError::Generation)
            );
        }
        assert!(GenesisStatusClient::from_publication(&scope, &route(1), [0; 32]).is_err());
        let mut foreign = scope.clone();
        foreign.plane = RolloverPlane::Internal;
        assert!(GenesisStatusClient::from_publication(&foreign, &route(1), [7; 32]).is_err());
        let mut invalid = route(1);
        invalid.locator = "owner.example:443".into();
        assert!(GenesisStatusClient::from_publication(&scope, &invalid, [7; 32]).is_err());
        Ok(())
    }

    #[test]
    fn genesis_stamp_binds_the_proof_and_refuses_the_hub_address() -> Result<(), ShapeError> {
        let scope = observer_scope()?;
        let signed = proof(&scope)?;
        let stamp = GenesisStatusStamp::from_proof(&scope, &signed)?;
        assert!(
            stamp.client()
                == GenesisStatusClient::from_publication(&client_scope(), &route(1), [7; 32])?
        );
        let expected = [
            scope.client_scope,
            [7; 32],
            scope.commitment()?,
            signed.commitment(&scope)?,
        ]
        .concat();
        assert_eq!(stamp.canonical_bytes()?.as_slice(), expected);
        assert_eq!(stamp.observer_proof(), signed.commitment(&scope)?);

        // Another port on the Hub host is still the Hub host.
        for hub in [scope.hub_onion.clone(), locator("a").replace("443", "8443")] {
            let mut crossed = proof(&scope)?;
            crossed.genesis_route.locator = hub;
            assert!(GenesisStatusStamp::from_proof(&scope, &crossed).is_err());
        }
        let mut later = proof(&scope)?;
        later.genesis_route.generation = 2;
        assert!(GenesisStatusStamp::from_proof(&scope, &later).is_err());
        Ok(())
    }

    #[test]
    fn genesis_pair_is_closed_and_checks_original_visit() -> Result<(), Box<dyn Error>> {
        let scope = observer_scope()?;
        let stamp = GenesisStatusStamp::from_proof(&scope, &proof(&scope)?)?;
        let client = stamp.client();
        let session = SessionId::new();
        let reservation =
            OwnerObservationReservationId::from_bytes([5; 32]).ok_or("reservation")?;
        let request = || -> Result<serde_json::Value, Box<dyn Error>> {
            Ok(serde_json::to_value(
                GenesisStatusPairRequest::new(session.clone(), &reservation, client)
                    .ok_or("request")?,
            )?)
        };
        let decoded: GenesisStatusPairRequest = serde_json::from_value(request()?)?;
        let (seen, original, tuple) = decoded.into_parts().ok_or("request parts")?;
        assert!(seen == session && original.as_bytes() == &[5; 32] && tuple == client);
        let mut unknown = request()?;
        unknown["locator"] = "unused.onion:443".into();
        assert!(serde_json::from_value::<GenesisStatusPairRequest>(unknown).is_err());
        let mut wrong_version = request()?;
        wrong_version["version"] = 0.into();
        let decoded: GenesisStatusPairRequest = serde_json::from_value(wrong_version)?;
        assert!(decoded.into_parts().is_none());

        let reply = || -> Result<GenesisStatusPairReply, Box<dyn Error>> {
            Ok(GenesisStatusPairReply::new(
                session.clone(),
                &reservation,
                pair().ok_or("pair")?,
                owner()?,
                stamp,
            )
            .ok_or("reply")?)
        };
        assert!(
            reply()?
                .match_request(&session, &reservation, client)
                .is_some()
        );
        let other = GenesisStatusClient {
            genesis_record: [8; 32],
            ..client
        };
        assert!(
            reply()?
                .match_request(&session, &reservation, other)
                .is_none()
        );
        let other_reservation =
            OwnerObservationReservationId::from_bytes([8; 32]).ok_or("reservation")?;
        assert!(
            reply()?
                .match_request(&session, &other_reservation, client)
                .is_none()
        );
        assert!(
            reply()?
                .match_request(&SessionId::new(), &reservation, client)
                .is_none()
        );
        let mut wrong_version = serde_json::to_value(reply()?)?;
        wrong_version["version"] = 2.into();
        let decoded: GenesisStatusPairReply = serde_json::from_value(wrong_version)?;
        assert!(
            decoded
                .match_request(&session, &reservation, client)
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn genesis_and_managed_wire_values_never_parse_as_each_other() -> Result<(), Box<dyn Error>> {
        let scope = observer_scope()?;
        let stamp = GenesisStatusStamp::from_proof(&scope, &proof(&scope)?)?;
        let checkpoint = HubObserverCheckpoint {
            version: HUB_OBSERVER_VERSION,
            scope: scope.commitment()?,
            prior: None,
            owner_route: route(2),
            client_record: [7; 32],
        };
        let managed = ManagedStatusStamp::from_checkpoint(&scope, &checkpoint)?;
        let session = SessionId::new();
        let reservation =
            OwnerObservationReservationId::from_bytes([5; 32]).ok_or("reservation")?;

        let genesis_client = serde_json::to_value(stamp.client())?;
        let managed_client = serde_json::to_value(managed.client())?;
        assert!(serde_json::from_value::<ManagedStatusClient>(genesis_client).is_err());
        assert!(serde_json::from_value::<GenesisStatusClient>(managed_client).is_err());

        let genesis_stamp = serde_json::to_value(stamp)?;
        let managed_stamp = serde_json::to_value(managed)?;
        assert!(serde_json::from_value::<ManagedStatusStamp>(genesis_stamp).is_err());
        assert!(serde_json::from_value::<GenesisStatusStamp>(managed_stamp).is_err());

        let genesis_request = serde_json::to_value(
            GenesisStatusPairRequest::new(session.clone(), &reservation, stamp.client())
                .ok_or("genesis request")?,
        )?;
        let managed_request = serde_json::to_value(
            ManagedStatusPairRequest::new(session.clone(), &reservation, managed.client())
                .ok_or("managed request")?,
        )?;
        assert!(serde_json::from_value::<ManagedStatusPairRequest>(genesis_request).is_err());
        assert!(serde_json::from_value::<GenesisStatusPairRequest>(managed_request).is_err());

        let genesis_reply = serde_json::to_value(
            GenesisStatusPairReply::new(
                session.clone(),
                &reservation,
                pair().ok_or("pair")?,
                owner()?,
                stamp,
            )
            .ok_or("genesis reply")?,
        )?;
        let managed_reply = serde_json::to_value(
            ManagedStatusPairReply::new(
                session,
                &reservation,
                pair().ok_or("pair")?,
                owner()?,
                managed,
            )
            .ok_or("managed reply")?,
        )?;
        assert!(serde_json::from_value::<ManagedStatusPairReply>(genesis_reply).is_err());
        assert!(serde_json::from_value::<GenesisStatusPairReply>(managed_reply).is_err());
        Ok(())
    }
}
