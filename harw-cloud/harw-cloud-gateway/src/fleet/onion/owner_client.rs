//! Fixed Owner routes on one supervised protected publisher carrier.

use harw_node_transport::{LocalNode, NodeIdentity, node_key_fingerprint};
use harw_onion::{OnionLocator, ProtectedOnionRoleClient};
use harw_protocol::onion_rollover::{HUB_ADDRESS_PATH, HubAddressReply, HubAddressRequest};

use crate::fleet::{
    FleetDialer, FleetError, HubBinding, MembershipChange, PeerBinding, Result, Role,
    TransferOutcome,
    transport::canonical_locator,
    wire::{
        ADVANCE_PATH, AdvanceRequest, BEGIN_PATH, BeginRequest, CANDIDATE_AUTHORITY_PATH,
        CandidateAuthorityRequest, CandidateAuthorityView, MEMBERSHIP_PATH, MembershipRequest,
        OUTCOME_PATH, OutcomeRequest,
    },
};

use super::ProtectedFleetHub;

/// The phone's existing custody and the explicitly selected independent
/// predecessor. Neither field is a claim of enrollment.
pub struct ProtectedFleetOwnerConfig {
    pub phone: LocalNode,
    pub predecessor: NodeIdentity,
}

pub struct ProtectedFleetOwnerClient {
    dialer: FleetDialer,
    /// Signed by the Hub role. The phone's own dialer is only an Owner.
    role: FleetDialer,
    old: HubBinding,
    old_identity: NodeIdentity,
    candidate: PeerBinding,
    /// The candidate at the address of this client's own publication.
    candidate_route: PeerBinding,
    candidate_identity: NodeIdentity,
    fleet: String,
}

impl ProtectedFleetOwnerClient {
    pub(super) fn bind(
        hub: &ProtectedFleetHub,
        owner: ProtectedFleetOwnerConfig,
        lease: ProtectedOnionRoleClient,
        address: Option<&OnionLocator>,
    ) -> Result<Self> {
        let old = hub.predecessor.as_ref().ok_or(FleetError::Denied)?;
        let candidate = hub.store.local();
        canonical_locator(&old.endpoint)?;
        canonical_locator(candidate)?;
        let candidate_route = PeerBinding {
            onion: address.ok_or(FleetError::Denied)?.to_string(),
            ..candidate.clone()
        };
        canonical_locator(&candidate_route)?;
        let phone = &owner.phone.identity;
        let caller_pin = node_key_fingerprint(&phone.public_key).ok_or(FleetError::Denied)?;
        if [candidate, &old.endpoint]
            .into_iter()
            .any(|peer| phone.node_id.as_str() == peer.node || caller_pin == peer.fingerprint)
            || owner.predecessor.node_id.as_str() != old.endpoint.node
            || node_key_fingerprint(&owner.predecessor.public_key) != Some(old.endpoint.fingerprint)
        {
            return Err(FleetError::Denied);
        }
        Ok(Self {
            role: FleetDialer::for_protected_role(hub.role.clone(), lease.clone()),
            dialer: FleetDialer::for_protected_owner(owner.phone, lease),
            old: old.clone(),
            old_identity: owner.predecessor,
            candidate: candidate.clone(),
            candidate_route,
            candidate_identity: hub.role.identity.clone(),
            fleet: hub.store.fleet().into(),
        })
    }

    pub async fn candidate_authority(
        &self,
        nonce: [u8; 32],
        enrollment_receipt: Option<MembershipRequest>,
        current: impl Fn() -> bool,
    ) -> Result<CandidateAuthorityView> {
        let request = CandidateAuthorityRequest {
            fleet: self.fleet.clone(),
            predecessor: self.old.endpoint.clone(),
            generation: self.old.generation,
            candidate: self.candidate.clone(),
            nonce,
            enrollment_receipt,
        };
        let view: CandidateAuthorityView = self
            .dialer
            .call_while(
                &self.old.endpoint,
                &self.old_identity,
                CANDIDATE_AUTHORITY_PATH,
                &request,
                current,
            )
            .await?;
        if view.request != request
            || view.original.endpoint != self.old.endpoint
            || view.original.generation != self.old.generation
            || view.original.revision != view.status.membership_revision
            || view.status.local_service != self.old.endpoint
            || view.status.fleet != self.fleet
            || !self.is_phone_owner(&view.owner)
        {
            return Err(FleetError::Denied);
        }
        Ok(view)
    }

    pub async fn begin(
        &self,
        request: &BeginRequest,
        current: impl Fn() -> bool,
    ) -> Result<TransferOutcome> {
        let row = &request.preparation;
        if row.previous.endpoint != self.old.endpoint
            || row.previous.generation != self.old.generation
            || row.endpoint != self.candidate
            || row.fleet != self.fleet
            || !self.is_phone_owner(&row.actor)
        {
            return Err(FleetError::Denied);
        }
        self.dialer
            .call_while(
                &self.old.endpoint,
                &self.old_identity,
                BEGIN_PATH,
                request,
                current,
            )
            .await
    }

    /// Ask the independently pinned predecessor to apply one exact candidate
    /// grant. The existing journal verifies the phone is its current manager.
    pub async fn enroll_candidate(
        &self,
        request: &MembershipRequest,
        current: impl Fn() -> bool,
    ) -> Result<u64> {
        let MembershipChange::Grant(grant) = &request.change else {
            return Err(FleetError::Denied);
        };
        if grant.role != Role::HubCandidate
            || grant.endpoint != self.candidate
            || grant.worker_epoch.is_some()
            || !self.is_phone_owner(&grant.host)
        {
            return Err(FleetError::Denied);
        }
        self.dialer
            .call_while(
                &self.old.endpoint,
                &self.old_identity,
                MEMBERSHIP_PATH,
                request,
                current,
            )
            .await
    }

    pub async fn advance_previous(
        &self,
        request: &AdvanceRequest,
        current: impl Fn() -> bool,
    ) -> Result<TransferOutcome> {
        self.dialer
            .call_while(
                &self.old.endpoint,
                &self.old_identity,
                ADVANCE_PATH,
                request,
                current,
            )
            .await
    }

    pub async fn adopt_local(
        &self,
        request: &AdvanceRequest,
        current: impl Fn() -> bool,
    ) -> Result<TransferOutcome> {
        self.dialer
            .call_while(
                &self.candidate_route,
                &self.candidate_identity,
                ADVANCE_PATH,
                request,
                current,
            )
            .await
    }

    pub async fn outcome(
        &self,
        original: &OutcomeRequest,
        current: impl Fn() -> bool,
    ) -> Result<TransferOutcome> {
        self.dialer
            .call_while(
                &self.old.endpoint,
                &self.old_identity,
                OUTCOME_PATH,
                original,
                current,
            )
            .await
    }

    /// Deliver one step of this Hub's signed address change to an enrolled
    /// peer. A transport failure leaves its outcome uncertain at that peer.
    pub async fn push_address(
        &self,
        peer: &PeerBinding,
        identity: &NodeIdentity,
        request: &HubAddressRequest,
        current: impl Fn() -> bool,
    ) -> Result<HubAddressReply> {
        let reply: HubAddressReply = self
            .role
            .call_while(peer, identity, HUB_ADDRESS_PATH, request, current)
            .await?;
        reply.validate().map_err(|_| FleetError::Denied)?;
        Ok(reply)
    }

    fn is_phone_owner(&self, member: &crate::fleet::Member) -> bool {
        member.valid()
            && member.node == self.dialer.local.node_id().as_str()
            && Some(member.fingerprint)
                == node_key_fingerprint(&self.dialer.local.identity.public_key)
    }
}
