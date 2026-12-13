//! The Hub-side adapter for the independently authenticated managed status lane.

use harw_protocol::onion_rollover::{
    Digest, RouteScope,
    hub_observer::{
        HubObserverCheckpoint, HubObserverScope,
        managed_status::{
            MANAGED_OWNER_STATUS_PAIR_PATH, MAX_MANAGED_STATUS_PAIR_BYTES, ManagedStatusOwner,
            ManagedStatusPairReply, ManagedStatusPairRequest,
        },
    },
};
use harw_protocol::owner_placement::OwnerObservationReservationId;

use crate::owner_direct_link::OwnerProofEndpoint;
use crate::owner_placement::{
    MANAGED_LOOKUP_LIMIT, MANAGED_OWNER_PLACEMENT_PATH, ManagedOwnerPlacementLookup,
};
use crate::owner_process_proof::{
    DestinationProcessKeyPin,
    managed_status::{
        CurrentManagedStatus, ManagedStatusChallenge, ManagedStatusProofContext,
        VerifiedManagedStatusStamp,
    },
};
use crate::owner_proof_exchange::MANAGED_OWNER_PRESIGN_PATH;

use std::sync::atomic::{AtomicBool, Ordering};
use std::{collections::BTreeMap, sync::Arc, time::Instant};

use http::{Request, Response};
use http_body_util::BodyExt;

use super::{
    ActiveOwnerLifecycle, DirectOwnerStatusPlan, HubIngressError, HubSessionGrants,
    HubTransportIngress, OwnerFence, OwnerPlacementLookupPair, PlacementBinding, ensure_before,
    owner_placement, owner_placement_listener, owner_report, placement_json_response,
    process_proof_refusal,
};
use crate::owner_placement_listener::{OwnerPlacementProofExchange, OwnerPlacementProofLink};

/// Supplied only by startup composition associated with this listener and an
/// independently enrolled Owner. A failed or withdrawn source must refuse.
pub trait ManagedStatusSource: Send + Sync {
    fn current(&self) -> Result<ManagedStatusEvidence, HubIngressError>;
}

/// Inputs from the retained signed observer floor and independently replayed
/// Client history. The caller-facing request never supplies these values.
pub struct ManagedStatusEvidence {
    pub scope: HubObserverScope,
    pub client_scope: RouteScope,
    pub client_authority: Digest,
    pub checkpoint: HubObserverCheckpoint,
    pub checkpoint_id: Digest,
    pub observer_key: Arc<[u8]>,
    pub observer_signature: Vec<u8>,
}

impl ManagedStatusEvidence {
    fn current(&self) -> CurrentManagedStatus<'_> {
        CurrentManagedStatus {
            client_scope: &self.client_scope,
            client_authority: self.client_authority,
            client_route: &self.checkpoint.owner_route,
            client_commit: self.checkpoint.client_record,
            expected_observer_checkpoint: self.checkpoint_id,
        }
    }

    fn verify<'a>(
        &'a self,
        pin: &'a DestinationProcessKeyPin,
    ) -> Result<VerifiedManagedStatusStamp<'a>, HubIngressError> {
        VerifiedManagedStatusStamp::verify(
            pin,
            &self.scope,
            &self.checkpoint,
            &self.observer_key,
            &self.observer_signature,
            &self.current(),
        )
        .map_err(process_proof_refusal)
    }
}

impl<L: ActiveOwnerLifecycle + 'static, A: HubSessionGrants> HubTransportIngress<L, A> {
    /// Register trusted sources for the exact Owner nodes selected at startup.
    /// Those nodes require the managed lane even when their source is stale.
    pub fn with_managed_status_sources(
        mut self,
        sources: BTreeMap<String, Arc<dyn ManagedStatusSource>>,
    ) -> Self {
        self.managed_status = sources;
        self.issuer = Arc::new(());
        self
    }

    async fn managed_evidence(
        &self,
        node: &str,
        deadline: Instant,
    ) -> Result<ManagedStatusEvidence, HubIngressError> {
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
                source.current()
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

    pub(super) async fn confirm_managed_binding(
        &self,
        fence: &OwnerFence,
        binding: PlacementBinding,
        deadline: Instant,
    ) -> Result<(), HubIngressError> {
        match binding {
            PlacementBinding::Static if !self.managed_status.contains_key(&fence.node_id) => Ok(()),
            PlacementBinding::Managed(expected) => {
                let evidence = self.managed_evidence(&fence.node_id, deadline).await?;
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
            PlacementBinding::Static => Err(HubIngressError::Forbidden),
        }
    }

    pub(crate) async fn managed_owner_presign_response<B>(
        &self,
        request: Request<B>,
    ) -> Response<harw_node_transport::NodeBody>
    where
        B: BodyExt + Unpin + Send,
        B::Data: AsRef<[u8]> + Send,
    {
        self.placement_presign_response(request, MANAGED_OWNER_PRESIGN_PATH, true)
            .await
    }

    pub(crate) async fn managed_owner_placement_response<B>(
        &self,
        request: Request<B>,
    ) -> Response<harw_node_transport::NodeBody>
    where
        B: BodyExt + Unpin + Send,
        B::Data: AsRef<[u8]> + Send,
    {
        let result = self
            .dispatch_owner_placement(request, MANAGED_OWNER_PLACEMENT_PATH, true)
            .await;
        if let Ok((lookup, PlacementBinding::Managed(stamp))) = result
            && let Ok(body) = serde_json::to_vec(&ManagedOwnerPlacementLookup { lookup, stamp })
            && body.len() <= MANAGED_LOOKUP_LIMIT
        {
            return placement_json_response(body);
        }
        owner_placement_listener::refusal()
    }

    pub(crate) async fn managed_owner_placement_pair_response<B>(
        &self,
        request: Request<B>,
        exchange: &dyn OwnerPlacementProofExchange,
    ) -> Response<harw_node_transport::NodeBody>
    where
        B: BodyExt + Unpin + Send,
        B::Data: AsRef<[u8]> + Send,
    {
        match self.dispatch_managed_pair(request, exchange).await {
            Ok(bytes) => placement_json_response(bytes),
            Err(_) => owner_placement_listener::refusal(),
        }
    }

    async fn dispatch_managed_pair<B>(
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
            MANAGED_OWNER_STATUS_PAIR_PATH,
            MAX_MANAGED_STATUS_PAIR_BYTES,
        )?;
        let permit = self.try_permit()?;
        let bytes = tokio::time::timeout(
            owner_placement::BODY_DEADLINE,
            owner_report::read_json(request.body_mut(), len, MAX_MANAGED_STATUS_PAIR_BYTES),
        )
        .await
        .map_err(|_| HubIngressError::Expired)??;
        let (session, reservation, requested) =
            serde_json::from_slice::<ManagedStatusPairRequest>(&bytes)
                .ok()
                .and_then(ManagedStatusPairRequest::into_parts)
                .ok_or(HubIngressError::InvalidReport)?;
        drop(permit);
        let plan = self
            .choose_direct_owner_status(
                self.prepare_reserved_direct(source, session.as_str())
                    .await?,
            )
            .await?;
        let evidence = self
            .managed_evidence(plan.owner_node(), plan.expires_at())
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
                if locator.to_string() == evidence.checkpoint.owner_route.locator)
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
        let (plan, link, binding) = self
            .prove_managed_pair(plan, verified, &reservation, exchange)
            .await?;
        let proof_channel = link.channel().clone();
        let (fence, _) = plan
            .authority
            .decision
            .observation_context()
            .ok_or(HubIngressError::Forbidden)?;
        self.confirm_managed_binding(fence, binding, deadline)
            .await?;
        ensure_before(deadline)?;
        if original.verified_peer_key_fingerprint() != Some(original_key)
            || !proof_channel.is_live()
        {
            return Err(HubIngressError::Unauthenticated);
        }
        let PlacementBinding::Managed(stamp) = binding else {
            return Err(HubIngressError::Forbidden);
        };
        let pair = self.mint_placement_lookup_pair(
            plan,
            proof_channel.clone(),
            Some(*reservation.as_bytes()),
            binding,
            Some(link),
        )?;
        // Keep selectors until normal expiry only if the reply can actually
        // be released to this same live, authenticated reservation request.
        let (before, after) = pair.into_ids();
        let selector_keys = [*before.as_bytes(), *after.as_bytes()];
        let encoded = OwnerPlacementLookupPair::new(before, after)
            .and_then(|pair| ManagedStatusPairReply::new(session, &reservation, pair, owner, stamp))
            .and_then(|reply| serde_json::to_vec(&reply).ok());
        if let Some(bytes) = encoded
            && bytes.len() <= MAX_MANAGED_STATUS_PAIR_BYTES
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

    async fn prove_managed_pair(
        &self,
        plan: DirectOwnerStatusPlan,
        verified: VerifiedManagedStatusStamp<'_>,
        reservation: &OwnerObservationReservationId,
        exchange: &dyn OwnerPlacementProofExchange,
    ) -> Result<
        (
            DirectOwnerStatusPlan,
            Box<dyn OwnerPlacementProofLink>,
            PlacementBinding,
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
            .managed_evidence(plan.owner_node(), plan.expires_at())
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
        let binding = PlacementBinding::Managed(verified.stamp());
        let challenge = ManagedStatusChallenge::issue(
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
            binding,
            Arc::clone(&checked),
        )?;
        let signature = tokio::time::timeout_at(
            deadline,
            link.sign_managed_observe(challenge.transcript(), *reservation.as_bytes(), selector),
        )
        .await
        .map_err(|_| HubIngressError::Expired)??;
        if !checked.load(Ordering::Acquire) {
            return Err(HubIngressError::Forbidden);
        }
        let current = self
            .managed_evidence(plan.owner_node(), plan.expires_at())
            .await?;
        {
            let _permit = self.try_permit()?;
            challenge
                .verify(&current.current(), link.channel(), &signature)
                .map_err(process_proof_refusal)?;
        }
        let plan = self.revalidate_direct_authority(plan).await?;
        Ok((plan, link, binding))
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, num::NonZeroU64, os::unix::fs::DirBuilderExt, path::PathBuf, time::Duration};

    use crate::owner_directory::OwnerDirectory;
    use crate::owner_ingress::{GrantFuture, placement_nonce};
    use crate::owner_liveness::HubOwnerRoutes;
    use crate::route_admission::AttachKind;
    use harw_node_transport::AuthenticatedPeer;

    use super::*;

    struct PrivateTestDir(PathBuf);

    impl Drop for PrivateTestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct NoGrants;

    impl HubSessionGrants for NoGrants {
        fn resolve<'a>(
            &'a self,
            _: &'a AuthenticatedPeer,
            _: &'a str,
            _: AttachKind,
        ) -> GrantFuture<'a> {
            Box::pin(async { None })
        }
    }

    struct WithdrawnSource;

    impl ManagedStatusSource for WithdrawnSource {
        fn current(&self) -> Result<ManagedStatusEvidence, HubIngressError> {
            Err(HubIngressError::Forbidden)
        }
    }

    #[tokio::test]
    async fn withdrawn_managed_enrollment_cannot_use_static_status()
    -> Result<(), Box<dyn std::error::Error>> {
        let nonce = placement_nonce()?;
        let unique = nonce
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<Vec<_>>()
            .join("");
        let path = std::env::temp_dir().join(format!("harw-test-managed-status-{unique}"));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        let dir = PrivateTestDir(path);
        let directory = OwnerDirectory::provision(&dir.0.join("owners"))?;
        let lifecycle = |_: &str| None;
        let source: Arc<dyn ManagedStatusSource> = Arc::new(WithdrawnSource);
        let ingress = HubTransportIngress::new(HubOwnerRoutes::new(directory, lifecycle), NoGrants)
            .with_managed_status_sources(BTreeMap::from([("managed".to_owned(), source)]));
        let mut fence = OwnerFence {
            tenant: "tenant".into(),
            session_id: "session".into(),
            node_id: "managed".into(),
            host_instance: "owner".into(),
            generation: NonZeroU64::MIN,
            owner_epoch: 1,
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        assert!(matches!(
            ingress.managed_evidence(&fence.node_id, deadline).await,
            Err(HubIngressError::Forbidden)
        ));
        assert_eq!(
            ingress
                .confirm_managed_binding(&fence, PlacementBinding::Static, deadline)
                .await,
            Err(HubIngressError::Forbidden)
        );
        fence.node_id = "static".into();
        assert_eq!(
            ingress
                .confirm_managed_binding(&fence, PlacementBinding::Static, deadline)
                .await,
            Ok(())
        );
        Ok(())
    }
}
