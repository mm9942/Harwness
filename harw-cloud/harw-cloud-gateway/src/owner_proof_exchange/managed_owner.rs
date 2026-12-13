//! Owner signing adapter for the separately authenticated managed Status lane.

use harw_protocol::{
    onion_rollover::hub_observer::{HubObserverCheckpoint, HubObserverScope},
    owner_placement::OwnerObservationReservationId,
    session_port::PortFuture,
};
use std::sync::Arc;

use harw_session_host::{ManagedOwnerStatusPublication, OwnerObservationScope};

use super::{
    HubIngressError, MANAGED_OWNER_PROOF_PATH, MANAGED_PROOF_LIMIT, PinnedReservedObserveSigner,
    ProofRequest, ProofResponse, SIGN_HTTP_SLOTS, read_json, refusal, request_len,
    transcript_digest,
};
use crate::{
    owner_process_proof::{
        ProcessProofError,
        managed_status::{CurrentManagedStatus, ManagedStatusProofContext},
    },
    route_admission::{CallerGrant, OwnerFence},
};
use harw_node_transport::{NodeBody, owner_process_channel_binding_of};
use http::{Request, Response};
use http_body_util::BodyExt;

/// Trusted mount checks the actual proof request publication and exact local
/// observer artifact version. Synchronous fencing must use the live carrier
/// witness; async refresh rereads the protected policy and exact artifact.
pub trait ManagedOwnerProofFreshness: Send + Sync {
    fn is_current(&self) -> bool;
    fn refresh(&self) -> PortFuture<'_, ()>;
}

/// Policy loaded by the configured Owner, never from a proof request, presign
/// response or caller input. The supplied `current` is selected by the
/// listener for this exact accepted signed Commit.
pub struct LocalManagedOwnerStatusPolicy<'a> {
    pub scope: &'a HubObserverScope,
    pub checkpoint: &'a HubObserverCheckpoint,
    pub observer_key: &'a [u8],
    pub observer_signature: &'a [u8],
    pub current: CurrentManagedStatus<'a>,
    pub publication: &'a Arc<dyn ManagedOwnerStatusPublication>,
    pub freshness: &'a dyn ManagedOwnerProofFreshness,
}

impl LocalManagedOwnerStatusPolicy<'_> {
    pub(crate) fn is_current(&self) -> bool {
        self.publication.is_current() && self.freshness.is_current()
    }

    pub(crate) async fn refresh(&self) -> Result<(), ProcessProofError> {
        if !self.is_current() {
            return Err(ProcessProofError::Scope);
        }
        self.freshness
            .refresh()
            .await
            .map_err(|_| ProcessProofError::Scope)?;
        if !self.is_current() {
            return Err(ProcessProofError::Scope);
        }
        Ok(())
    }
}

impl PinnedReservedObserveSigner {
    /// Handle one bounded request on the exact accepted managed proof lane.
    /// The listener must fence the response during actual outgoing delivery.
    pub async fn handle_managed_observe<B>(
        &self,
        mut request: Request<B>,
        local: LocalManagedOwnerStatusPolicy<'_>,
    ) -> Response<NodeBody>
    where
        B: BodyExt + Unpin + Send,
        B::Data: AsRef<[u8]> + Send,
    {
        let work = async {
            let channel = owner_process_channel_binding_of(&request)
                .filter(|channel| self.hub.accepts_hub_channel(channel))
                .ok_or(HubIngressError::Unauthenticated)?;
            if self.host.is_draining() || !local.is_current() {
                return Err(HubIngressError::Forbidden);
            }
            let len = request_len(&request, MANAGED_OWNER_PROOF_PATH, MANAGED_PROOF_LIMIT)?;
            let _permit = SIGN_HTTP_SLOTS
                .try_acquire()
                .map_err(|_| HubIngressError::Busy)?;
            let body = read_json(request.body_mut(), len, MANAGED_PROOF_LIMIT).await?;
            let proof: ProofRequest =
                serde_json::from_slice(&body).map_err(|_| HubIngressError::InvalidReport)?;
            let reservation = OwnerObservationReservationId::from_bytes(proof.reservation)
                .ok_or(HubIngressError::Forbidden)?;
            if proof.version != 1 || proof.presign == [0; 32]
                || proof.transcript.len() > crate::owner_process_proof::managed_status::MAX_MANAGED_STATUS_TRANSCRIPT_BYTES
            {
                return Err(HubIngressError::Forbidden);
            }
            local
                .refresh()
                .await
                .map_err(|_| HubIngressError::Forbidden)?;
            let selected = self.hub.fetch_managed_presign_once(proof.presign).await?;
            let policy = selected.policy;
            if policy.version != 1
                || policy.reservation != proof.reservation
                || policy.transcript_digest != transcript_digest(&proof.transcript)
                || !local.is_current()
            {
                return Err(HubIngressError::Forbidden);
            }
            let expected = OwnerObservationScope {
                owner_node: &policy.node,
                owner_instance: &policy.instance,
                owner_epoch: policy.epoch,
                session: &policy.session,
                tenant: &policy.tenant,
                caller_node: &policy.caller_node,
                caller_device: &policy.caller_device,
                caller_key_fingerprint: policy.caller_key,
            };
            let claim = self
                .host
                .claim_managed_owner_observation_reservation(
                    reservation.clone(),
                    expected,
                    selected.stamp,
                    local.publication,
                )
                .map_err(|_| HubIngressError::Forbidden)?;
            let fence = OwnerFence {
                tenant: policy.tenant.clone(),
                session_id: policy.session.clone(),
                node_id: policy.node,
                host_instance: policy.instance,
                generation: policy.generation,
                owner_epoch: policy.epoch.get(),
            };
            let grant = CallerGrant {
                tenant: policy.tenant,
                session_id: policy.session,
                authenticated_node: policy.caller_node,
                device_id: policy.caller_device,
                policy_revision: policy.policy_revision,
                may_observe: true,
                may_control: false,
            };
            let signature = self
                .custody
                .sign_managed_observe(
                    &channel,
                    &claim,
                    &local,
                    &ManagedStatusProofContext {
                        fence: &fence,
                        grant: &grant,
                        active_epoch: policy.activation,
                        original_device_key: policy.caller_key,
                    },
                    &reservation,
                    selected.stamp,
                    &proof.transcript,
                )
                .await
                .map_err(|_| HubIngressError::Forbidden)?;
            let encoded = serde_json::to_vec(&ProofResponse {
                version: 1,
                signature: signature.to_vec(),
            })
            .map_err(|_| HubIngressError::Unavailable)?;
            local
                .refresh()
                .await
                .map_err(|_| HubIngressError::Forbidden)?;
            claim
                .revalidate_managed(selected.stamp)
                .await
                .map_err(|_| HubIngressError::Forbidden)?;
            if self.host.is_draining()
                || !local.is_current()
                || !self.hub.accepts_hub_channel(&channel)
            {
                return Err(HubIngressError::Forbidden);
            }
            claim
                .mark_managed_signed(selected.stamp, || {
                    local.is_current() && self.hub.accepts_hub_channel(&channel)
                })
                .map_err(|_| HubIngressError::Forbidden)?;
            if !local.is_current() || !self.hub.accepts_hub_channel(&channel) {
                return Err(HubIngressError::Forbidden);
            }
            Ok(encoded)
        };
        match tokio::time::timeout(std::time::Duration::from_secs(4), work).await {
            Ok(Ok(body)) => crate::owner_ingress::placement_json_response(body),
            _ => refusal(),
        }
    }
}
