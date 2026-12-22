//! The Hub-side adapter for Owner Status before the first signed Client
//! Commit. It runs beside the managed lane and shares its sources map, so the
//! static lane stays closed for these Owners. No binding, selector or proof of
//! one lane is accepted in the other.

use harw_protocol::onion_rollover::{
    Digest, RouteScope, RouteVersion,
    hub_observer::{
        HubGenesisProof, HubObserverScope,
        genesis_status::{
            GENESIS_OWNER_STATUS_PAIR_PATH, GenesisStatusPairReply, GenesisStatusPairRequest,
            GenesisStatusStamp, MAX_GENESIS_STATUS_PAIR_BYTES,
        },
        managed_status::ManagedStatusOwner,
    },
};
use harw_protocol::owner_placement::OwnerObservationReservationId;

use crate::owner_direct_link::{ConfiguredOwnerDirectLink, OwnerProofEndpoint};
use crate::owner_placement::{
    GENESIS_LOOKUP_LIMIT, GENESIS_OWNER_PLACEMENT_PATH, GenesisOwnerPlacementLookup,
};
use crate::owner_process_proof::{
    DestinationProcessKeyPin, OwnerProcessTrustSet,
    genesis_status::{CurrentGenesisStatus, GenesisStatusChallenge, VerifiedGenesisStatusStamp},
    managed_status::ManagedStatusProofContext,
};
use crate::owner_proof_exchange::GENESIS_OWNER_PRESIGN_PATH;

use std::sync::atomic::{AtomicBool, Ordering};
use std::{sync::Arc, time::Instant};

use http::{Request, Response};
use http_body_util::BodyExt;

use super::{
    ActiveOwnerLifecycle, DirectOwnerStatusPlan, HubIngressError, HubSessionGrants,
    HubTransportIngress, OwnerFence, OwnerPlacementLookupPair, PlacementBinding, PlacementLane,
    ensure_before, owner_placement, owner_placement_listener, owner_report,
    placement_json_response, process_proof_refusal,
};
use crate::owner_placement_listener::{OwnerPlacementProofExchange, OwnerPlacementProofLink};

/// Inputs from the signed genesis proof and the independently replayed Client
/// history. `genesis_route` and `genesis_record` must come from that history,
/// not from the proof, so the verification compares two sources. The source
/// supplies this only while the history carries no signed Commit.
pub struct GenesisStatusEvidence {
    pub scope: HubObserverScope,
    pub client_scope: RouteScope,
    pub client_authority: Digest,
    pub proof: HubGenesisProof,
    pub genesis_route: RouteVersion,
    pub genesis_record: Digest,
    pub proof_id: Digest,
    pub observer_key: Arc<[u8]>,
    pub observer_signature: Vec<u8>,
}

impl GenesisStatusEvidence {
    pub(super) fn matches_report(
        &self,
        reported: &OwnerFence,
        trust: &OwnerProcessTrustSet,
        link: Option<&ConfiguredOwnerDirectLink>,
    ) -> bool {
        let Some((locator, owner, _)) = link.and_then(ConfiguredOwnerDirectLink::onion_target)
        else {
            return false;
        };
        let Ok(pin) = trust.select(reported) else {
            return false;
        };
        self.scope.owner_node == reported.node_id
            && self.client_scope.tenant == reported.tenant
            && owner.node_id.as_str() == reported.node_id
            && pin.matches_enrolled_node_key(&owner.public_key)
            && self.genesis_route.locator == locator.to_string()
            && self.verify(pin).is_ok()
    }

    fn current(&self) -> CurrentGenesisStatus<'_> {
        CurrentGenesisStatus {
            client_scope: &self.client_scope,
            client_authority: self.client_authority,
            genesis_route: &self.genesis_route,
            genesis_record: self.genesis_record,
            expected_observer_proof: self.proof_id,
        }
    }

    fn verify<'a>(
        &'a self,
        pin: &'a DestinationProcessKeyPin,
    ) -> Result<VerifiedGenesisStatusStamp<'a>, HubIngressError> {
        VerifiedGenesisStatusStamp::verify(
            pin,
            &self.scope,
            &self.proof,
            &self.observer_key,
            &self.observer_signature,
            &self.current(),
        )
        .map_err(process_proof_refusal)
    }
}

impl<L: ActiveOwnerLifecycle + 'static, A: HubSessionGrants> HubTransportIngress<L, A> {
    async fn genesis_evidence(
        &self,
        node: &str,
        deadline: Instant,
    ) -> Result<GenesisStatusEvidence, HubIngressError> {
        let source = self
            .managed_status
            .get(node)
            .cloned()
            .ok_or(HubIngressError::Forbidden)?;
        let permit = self.try_permit()?;
        let evidence = tokio::time::timeout_at(
            tokio::time::Instant::from_std(deadline),
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                source.current_genesis()
            }),
        )
        .await
        .map_err(|_| HubIngressError::Expired)?
        .map_err(|_| HubIngressError::Unavailable)??;
        if evidence.scope.owner_node != node {
            return Err(HubIngressError::Forbidden);
        }
        Ok(evidence)
    }

    pub(super) async fn confirm_genesis_binding(
        &self,
        fence: &OwnerFence,
        expected: GenesisStatusStamp,
        deadline: Instant,
    ) -> Result<(), HubIngressError> {
        let evidence = self.genesis_evidence(&fence.node_id, deadline).await?;
        let pin = self
            .process_trust
            .select(fence)
            .map_err(process_proof_refusal)?;
        let _permit = self.try_permit()?;
        if evidence.verify(pin)?.stamp() == expected {
            return Ok(());
        }
        Err(HubIngressError::Forbidden)
    }

    pub(crate) async fn genesis_owner_presign_response<B>(
        &self,
        request: Request<B>,
    ) -> Response<harw_node_transport::NodeBody>
    where
        B: BodyExt + Unpin + Send,
        B::Data: AsRef<[u8]> + Send,
    {
        self.placement_presign_response(request, GENESIS_OWNER_PRESIGN_PATH, PlacementLane::Genesis)
            .await
    }

    pub(crate) async fn genesis_owner_placement_response<B>(
        &self,
        request: Request<B>,
    ) -> Response<harw_node_transport::NodeBody>
    where
        B: BodyExt + Unpin + Send,
        B::Data: AsRef<[u8]> + Send,
    {
        let result = self
            .dispatch_owner_placement(
                request,
                GENESIS_OWNER_PLACEMENT_PATH,
                PlacementLane::Genesis,
            )
            .await;
        if let Ok((lookup, PlacementBinding::Genesis(genesis_stamp))) = result
            && let Ok(body) = serde_json::to_vec(&GenesisOwnerPlacementLookup {
                lookup,
                genesis_stamp,
            })
            && body.len() <= GENESIS_LOOKUP_LIMIT
        {
            return placement_json_response(body);
        }
        owner_placement_listener::refusal()
    }

    pub(crate) async fn genesis_owner_placement_pair_response<B>(
        &self,
        request: Request<B>,
        exchange: &dyn OwnerPlacementProofExchange,
    ) -> Response<harw_node_transport::NodeBody>
    where
        B: BodyExt + Unpin + Send,
        B::Data: AsRef<[u8]> + Send,
    {
        match self.dispatch_genesis_pair(request, exchange).await {
            Ok(bytes) => placement_json_response(bytes),
            Err(_) => owner_placement_listener::refusal(),
        }
    }

    async fn dispatch_genesis_pair<B>(
        &self,
        mut request: Request<B>,
        exchange: &dyn OwnerPlacementProofExchange,
    ) -> Result<Vec<u8>, HubIngressError>
    where
        B: BodyExt + Unpin + Send,
        B::Data: AsRef<[u8]> + Send,
    {
        let source = self.bind_session_attach(&request)?;
        let len = owner_report::request_len(
            &request,
            GENESIS_OWNER_STATUS_PAIR_PATH,
            MAX_GENESIS_STATUS_PAIR_BYTES,
        )?;
        let permit = self.try_permit()?;
        let bytes = tokio::time::timeout(
            owner_placement::BODY_DEADLINE,
            owner_report::read_json(request.body_mut(), len, MAX_GENESIS_STATUS_PAIR_BYTES),
        )
        .await
        .map_err(|_| HubIngressError::Expired)??;
        let (session, reservation, requested) =
            serde_json::from_slice::<GenesisStatusPairRequest>(&bytes)
                .ok()
                .and_then(GenesisStatusPairRequest::into_parts)
                .ok_or(HubIngressError::InvalidReport)?;
        drop(permit);
        let plan = self
            .choose_direct_owner_status(
                self.prepare_reserved_direct(source, session.as_str())
                    .await?,
            )
            .await?;
        let evidence = self
            .genesis_evidence(plan.owner_node(), plan.expires_at())
            .await?;
        let (fence, _) = plan
            .authority
            .decision
            .observation_context()
            .ok_or(HubIngressError::Forbidden)?;
        let pin = self
            .process_trust
            .select(fence)
            .map_err(process_proof_refusal)?;
        let verified = {
            let _permit = self.try_permit()?;
            evidence.verify(pin)?
        };
        if verified.stamp().client() != requested
            || plan.authority.caller.node_id.as_str() != evidence.client_scope.recipient_node
            || plan.authority.caller_key != evidence.client_scope.recipient_fingerprint
            || fence.tenant != evidence.client_scope.tenant
            || !matches!(plan.endpoint(), OwnerProofEndpoint::Onion(locator)
                if locator.to_string() == evidence.genesis_route.locator)
        {
            return Err(HubIngressError::Forbidden);
        }
        let (instance, placement_generation, owner_epoch) = plan.expected_process();
        let owner = ManagedStatusOwner {
            node: plan.node_identity().node_id.clone(),
            instance: instance.to_owned(),
            placement_generation,
            owner_epoch,
        };
        let original = plan.authority.caller_channel.clone();
        let original_key = plan.authority.caller_key;
        let deadline = plan.expires_at();
        let (plan, link, stamp) = self
            .prove_genesis_pair(plan, verified, &reservation, exchange)
            .await?;
        let proof_channel = link.channel().clone();
        let (fence, _) = plan
            .authority
            .decision
            .observation_context()
            .ok_or(HubIngressError::Forbidden)?;
        self.confirm_genesis_binding(fence, stamp, deadline).await?;
        ensure_before(deadline)?;
        if original.verified_peer_key_fingerprint() != Some(original_key)
            || !proof_channel.is_live()
        {
            return Err(HubIngressError::Unauthenticated);
        }
        let pair = self.mint_placement_lookup_pair(
            plan,
            proof_channel.clone(),
            Some(*reservation.as_bytes()),
            PlacementBinding::Genesis(stamp),
            Some(link),
        )?;
        // Keep selectors until normal expiry only if the reply can actually
        // be released to this same live, authenticated reservation request.
        let (before, after) = pair.into_ids();
        let selector_keys = [*before.as_bytes(), *after.as_bytes()];
        let encoded = OwnerPlacementLookupPair::new(before, after)
            .and_then(|pair| GenesisStatusPairReply::new(session, &reservation, pair, owner, stamp))
            .and_then(|reply| serde_json::to_vec(&reply).ok());
        if let Some(bytes) = encoded
            && bytes.len() <= MAX_GENESIS_STATUS_PAIR_BYTES
            && Instant::now() < deadline
            && original.verified_peer_key_fingerprint() == Some(original_key)
            && proof_channel.is_live()
        {
            return Ok(bytes);
        }
        let removed = self
            .placement_lookups
            .try_lock()
            .ok()
            .map(|mut entries| selector_keys.map(|key| entries.remove(&key)));
        drop(removed);
        Err(HubIngressError::Forbidden)
    }

    async fn prove_genesis_pair(
        &self,
        plan: DirectOwnerStatusPlan,
        verified: VerifiedGenesisStatusStamp<'_>,
        reservation: &OwnerObservationReservationId,
        exchange: &dyn OwnerPlacementProofExchange,
    ) -> Result<
        (
            DirectOwnerStatusPlan,
            Box<dyn OwnerPlacementProofLink>,
            GenesisStatusStamp,
        ),
        HubIngressError,
    > {
        let _capacity = Arc::clone(&self.pending_proofs)
            .try_acquire_owned()
            .map_err(|_| HubIngressError::Busy)?;
        let deadline = tokio::time::Instant::from_std(plan.expires_at());
        let mut link = tokio::time::timeout_at(deadline, exchange.open(&plan))
            .await
            .map_err(|_| HubIngressError::Expired)??;
        let channel = link.channel().clone();
        let evidence = self
            .genesis_evidence(plan.owner_node(), plan.expires_at())
            .await?;
        let (fence, grant) = plan
            .authority
            .decision
            .observation_context()
            .ok_or(HubIngressError::Forbidden)?;
        let context = ManagedStatusProofContext {
            fence,
            grant,
            active_epoch: plan.authority.decision.active_epoch(),
            original_device_key: plan.authority.caller_key,
        };
        let stamp = verified.stamp();
        let challenge = GenesisStatusChallenge::issue(
            verified,
            &evidence.current(),
            &channel,
            &context,
            reservation,
            plan.expires_at(),
        )
        .map_err(process_proof_refusal)?;
        let checked = Arc::new(AtomicBool::new(false));
        let selector = self.register_presign(
            &plan,
            &channel,
            *reservation.as_bytes(),
            challenge.transcript(),
            PlacementBinding::Genesis(stamp),
            Arc::clone(&checked),
        )?;
        let signature = tokio::time::timeout_at(
            deadline,
            link.sign_genesis_observe(challenge.transcript(), *reservation.as_bytes(), selector),
        )
        .await
        .map_err(|_| HubIngressError::Expired)??;
        if !checked.load(Ordering::Acquire) {
            return Err(HubIngressError::Forbidden);
        }
        let current = self
            .genesis_evidence(plan.owner_node(), plan.expires_at())
            .await?;
        {
            let _permit = self.try_permit()?;
            challenge
                .verify(&current.current(), link.channel(), &signature)
                .map_err(process_proof_refusal)?;
        }
        let plan = self.revalidate_direct_authority(plan).await?;
        Ok((plan, link, stamp))
    }
}
