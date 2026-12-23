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

use crate::owner_direct_link::{ConfiguredOwnerDirectLink, OwnerProofEndpoint};
use crate::owner_placement::{
    MANAGED_LOOKUP_LIMIT, MANAGED_OWNER_PLACEMENT_PATH, ManagedOwnerPlacementLookup,
};
use crate::owner_process_proof::{
    DestinationProcessKeyPin, OwnerProcessTrustSet,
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
    HubTransportIngress, OwnerFence, OwnerPlacementLookupPair, PlacementBinding, PlacementLane,
    ensure_before, owner_placement, owner_placement_listener, owner_report,
    placement_json_response, process_proof_refusal,
};
use crate::owner_placement_listener::{OwnerPlacementProofExchange, OwnerPlacementProofLink};

/// Supplied only by startup composition associated with this listener and an
/// independently enrolled Owner. A failed or withdrawn source must refuse.
pub trait ManagedStatusSource: Send + Sync {
    fn current(&self) -> Result<ManagedStatusEvidence, HubIngressError>;

    /// Separate evidence before the first signed Commit. A managed source has
    /// none.
    fn current_genesis(&self) -> Result<super::GenesisStatusEvidence, HubIngressError> {
        Err(HubIngressError::Forbidden)
    }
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
            && self.checkpoint.owner_route.locator == locator.to_string()
            && self.verify(pin).is_ok()
    }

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
    /// Those nodes require a signed lane even when their source is stale.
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
            PlacementBinding::Genesis(expected) => {
                self.confirm_genesis_binding(fence, expected, deadline)
                    .await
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
        self.placement_presign_response(request, MANAGED_OWNER_PRESIGN_PATH, PlacementLane::Managed)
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
            .dispatch_owner_placement(
                request,
                MANAGED_OWNER_PLACEMENT_PATH,
                PlacementLane::Managed,
            )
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
    use std::{
        fs, num::NonZeroU64, os::unix::fs::DirBuilderExt, path::PathBuf, sync::atomic::AtomicUsize,
        time::Duration,
    };

    use crate::owner_directory::{InitialOwner, OwnerDirectory};
    use crate::owner_ingress::{GenesisStatusEvidence, GrantFuture, placement_nonce};
    use crate::owner_liveness::{HubOwnerRoutes, OwnerReportError};
    use crate::owner_process_proof::{
        genesis_status::{SignedGenesisFixture, signed_genesis_for_keys},
        managed_status::signed_status_fixture,
    };
    use crate::route_admission::{AttachKind, CallerGrant, RouteRefusal};
    use harw_node_transport::{AuthenticatedPeer, ML_DSA_65_PUBLIC_KEY_LEN};
    use harw_protocol::onion_rollover::hub_observer::{
        genesis_status::GenesisStatusStamp, managed_status::ManagedStatusStamp,
    };

    use super::*;

    mod withdrawal;

    /// Evidence before the first signed Commit. Its managed lane is absent.
    struct GenesisFloor {
        evidence: GenesisStatusEvidence,
        withdrawn: AtomicBool,
        reads: AtomicUsize,
        refusals: AtomicUsize,
    }

    impl GenesisFloor {
        fn new(
            signed: SignedGenesisFixture,
        ) -> Result<(Self, DestinationProcessKeyPin), Box<dyn std::error::Error>> {
            let evidence = GenesisStatusEvidence {
                client_authority: signed.scope.client_authority_key,
                proof_id: signed
                    .proof
                    .commitment(&signed.scope)
                    .map_err(|_| "genesis proof id")?,
                genesis_route: signed.proof.genesis_route.clone(),
                genesis_record: signed.proof.genesis_record,
                scope: signed.scope,
                client_scope: signed.client_scope,
                proof: signed.proof,
                observer_key: signed.observer_public.into(),
                observer_signature: signed.observer_signature,
            };
            let floor = Self {
                evidence,
                withdrawn: AtomicBool::new(false),
                reads: AtomicUsize::new(0),
                refusals: AtomicUsize::new(0),
            };
            Ok((floor, signed.pin))
        }

        fn stamp(&self) -> Result<GenesisStatusStamp, Box<dyn std::error::Error>> {
            Ok(
                GenesisStatusStamp::from_proof(&self.evidence.scope, &self.evidence.proof)
                    .map_err(|_| "genesis stamp")?,
            )
        }
    }

    impl ManagedStatusSource for GenesisFloor {
        fn current(&self) -> Result<ManagedStatusEvidence, HubIngressError> {
            Err(HubIngressError::Forbidden)
        }

        fn current_genesis(&self) -> Result<GenesisStatusEvidence, HubIngressError> {
            if self.withdrawn.load(Ordering::Acquire) {
                self.refusals.fetch_add(1, Ordering::AcqRel);
                return Err(HubIngressError::Forbidden);
            }
            self.reads.fetch_add(1, Ordering::AcqRel);
            let floor = &self.evidence;
            Ok(GenesisStatusEvidence {
                scope: floor.scope.clone(),
                client_scope: floor.client_scope.clone(),
                client_authority: floor.client_authority,
                proof: floor.proof.clone(),
                genesis_route: floor.genesis_route.clone(),
                genesis_record: floor.genesis_record,
                proof_id: floor.proof_id,
                observer_key: floor.observer_key.clone(),
                observer_signature: floor.observer_signature.clone(),
            })
        }
    }

    struct PrivateTestDir(PathBuf);

    impl PrivateTestDir {
        fn create() -> Result<Self, Box<dyn std::error::Error>> {
            let unique = placement_nonce()?
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<Vec<_>>()
                .join("");
            let path = std::env::temp_dir().join(format!("harw-test-managed-status-{unique}"));
            fs::DirBuilder::new().mode(0o700).create(&path)?;
            Ok(Self(path))
        }
    }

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

    #[derive(Default)]
    struct WithdrawnSource(AtomicBool);

    impl ManagedStatusSource for WithdrawnSource {
        fn current(&self) -> Result<ManagedStatusEvidence, HubIngressError> {
            self.0.store(true, Ordering::Release);
            Err(HubIngressError::Forbidden)
        }
    }

    #[test]
    fn managed_report_requires_the_signed_client_tenant() -> Result<(), Box<dyn std::error::Error>>
    {
        let fixture = signed_status_fixture()?;
        let trust = OwnerProcessTrustSet::new(vec![fixture.pin])?;
        let link = ConfiguredOwnerDirectLink::new_onion(
            fixture.checkpoint.owner_route.locator.parse()?,
            harw_node_transport::NodeIdentity {
                node_id: serde_json::from_value(serde_json::json!(&fixture.scope.owner_node))?,
                public_key: fixture.node_key.to_vec(),
                key_ref: String::new(),
            },
        )?;
        let evidence = ManagedStatusEvidence {
            client_authority: fixture.scope.client_authority_key,
            checkpoint_id: fixture
                .checkpoint
                .commitment(&fixture.scope)
                .map_err(|_| "invalid test checkpoint")?,
            scope: fixture.scope,
            client_scope: fixture.client_scope,
            checkpoint: fixture.checkpoint,
            observer_key: fixture.observer_public.into(),
            observer_signature: fixture.observer_signature,
        };
        let mut report = OwnerFence {
            tenant: evidence.client_scope.tenant.clone(),
            session_id: "session".into(),
            node_id: evidence.scope.owner_node.clone(),
            host_instance: "instance".into(),
            generation: NonZeroU64::MIN,
            owner_epoch: 1,
        };
        assert!(evidence.matches_report(&report, &trust, Some(&link)));
        report.tenant = "other-tenant".into();
        assert!(!evidence.matches_report(&report, &trust, Some(&link)));
        Ok(())
    }

    #[test]
    fn owner_report_transition_requires_final_transport_check_and_new_observation()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::owner_liveness::OwnerReportUpdate;
        use std::sync::atomic::AtomicU64;

        let dir = PrivateTestDir::create()?;
        let directory = OwnerDirectory::provision(&dir.0.join("owners"))?;
        let fence = directory.assign_initial(InitialOwner {
            tenant: "tenant",
            session_id: "session",
            node_id: "owner",
            host_instance: "host",
            owner_epoch: 1,
        })?;
        let peer = AuthenticatedPeer {
            node_id: serde_json::from_value(serde_json::json!(fence.node_id))?,
            protocol_version: 1,
        };
        let epoch = AtomicU64::new(1);
        let routes = HubOwnerRoutes::new(directory, |_: &str| {
            NonZeroU64::new(epoch.load(Ordering::Acquire))
        });
        let record = |verified: bool| {
            let now = Instant::now();
            let activation =
                routes.bind_owner_report_activation(&peer, now, now + Duration::from_secs(5))?;
            routes.record_from_owner_transport(activation, &fence, || true, || verified)
        };
        assert_eq!(record(false), Err(OwnerReportError::WrongPeer));
        assert_eq!(record(true), Ok(OwnerReportUpdate::BecameCurrent));
        assert_eq!(record(true), Ok(OwnerReportUpdate::AlreadyCurrent));
        epoch.store(2, Ordering::Release);
        assert_eq!(record(false), Err(OwnerReportError::WrongPeer));
        assert_eq!(record(true), Ok(OwnerReportUpdate::BecameCurrent));
        assert_eq!(record(true), Ok(OwnerReportUpdate::AlreadyCurrent));
        Ok(())
    }

    #[tokio::test]
    async fn withdrawn_observer_blocks_owner_reports_without_disrupting_static_reports()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = PrivateTestDir::create()?;
        let directory = OwnerDirectory::provision(&dir.0.join("owners"))?;
        let assign = |node, tenant| {
            directory.assign_initial(InitialOwner {
                tenant,
                session_id: node,
                node_id: node,
                host_instance: "owner",
                owner_epoch: 1,
            })
        };
        let managed = assign("managed", "tenant")?;
        let plain = assign("static", "other-tenant")?;
        let routes = HubOwnerRoutes::new(directory, |_: &str| Some(NonZeroU64::MIN));
        let withdrawn = Arc::new(WithdrawnSource::default());
        let source: Arc<dyn ManagedStatusSource> = withdrawn.clone();
        let ingress = HubTransportIngress::new(routes, NoGrants)
            .with_managed_status_sources(BTreeMap::from([(managed.node_id.clone(), source)]));

        for fence in [&managed, &plain] {
            let bytes = owner_report::encode(fence)?;
            // Exercise the post-authentication dispatcher with a bound test peer.
            let request = Request::post(owner_report::OWNER_REPORT_PATH)
                .header(http::header::CONTENT_TYPE, "application/json")
                .header(http::header::CONTENT_LENGTH, bytes.len().to_string())
                .extension(AuthenticatedPeer {
                    node_id: serde_json::from_value(serde_json::json!(fence.node_id))?,
                    protocol_version: 1,
                })
                .body(harw_node_transport::full_body(bytes))?;
            let result = ingress.dispatch_owner_report(request).await;
            let grant = CallerGrant {
                tenant: fence.tenant.clone(),
                session_id: fence.session_id.clone(),
                authenticated_node: "phone".into(),
                device_id: "device".into(),
                policy_revision: 1,
                may_observe: true,
                may_control: false,
            };
            let admission =
                ingress
                    .routes
                    .admit(&fence.session_id, AttachKind::Observe, Some(&grant));
            if fence == &managed {
                assert!(withdrawn.0.swap(false, Ordering::AcqRel));
                assert_eq!(
                    result,
                    Err(HubIngressError::OwnerReport(
                        OwnerReportError::FenceMismatch
                    ))
                );
                assert!(matches!(admission, Err(RouteRefusal::OwnerUnavailable)));
            } else {
                assert!(!withdrawn.0.load(Ordering::Acquire));
                result?;
                admission?;
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn withdrawn_managed_enrollment_cannot_use_static_status()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = PrivateTestDir::create()?;
        let directory = OwnerDirectory::provision(&dir.0.join("owners"))?;
        let lifecycle = |_: &str| None;
        let source: Arc<dyn ManagedStatusSource> = Arc::new(WithdrawnSource::default());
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

    #[tokio::test]
    async fn no_lane_confirms_the_binding_of_another() -> Result<(), Box<dyn std::error::Error>> {
        let later = signed_status_fixture()?;
        let managed = PlacementBinding::Managed(
            ManagedStatusStamp::from_checkpoint(&later.scope, &later.checkpoint)
                .map_err(|_| "managed stamp")?,
        );
        let signed = signed_genesis_for_keys([4; ML_DSA_65_PUBLIC_KEY_LEN], [5; 32], [6; 32])?;
        let (floor, pin) = GenesisFloor::new(signed)?;
        let genesis = PlacementBinding::Genesis(floor.stamp()?);
        assert!(PlacementBinding::Static.lane() == PlacementLane::Static);
        assert!(managed.lane() == PlacementLane::Managed);
        assert!(genesis.lane() == PlacementLane::Genesis);
        assert!(PlacementLane::Static != PlacementLane::Managed);
        assert!(PlacementLane::Static != PlacementLane::Genesis);
        assert!(PlacementLane::Managed != PlacementLane::Genesis);

        let fence = OwnerFence {
            tenant: "tenant".into(),
            session_id: "session".into(),
            node_id: "owner".into(),
            host_instance: "instance".into(),
            generation: NonZeroU64::MIN,
            owner_epoch: 1,
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        let dir = PrivateTestDir::create()?;
        let hub = |name: &str,
                   pin: DestinationProcessKeyPin,
                   source: Arc<dyn ManagedStatusSource>|
         -> Result<_, Box<dyn std::error::Error>> {
            let directory = OwnerDirectory::provision(&dir.0.join(name))?;
            let lifecycle = |_: &str| None;
            Ok(
                HubTransportIngress::new(HubOwnerRoutes::new(directory, lifecycle), NoGrants)
                    .with_owner_process_trust(OwnerProcessTrustSet::new(vec![pin])?)
                    .with_managed_status_sources(BTreeMap::from([("owner".to_owned(), source)])),
            )
        };

        let floor = Arc::new(floor);
        let before_commit = hub("genesis", pin, floor.clone())?;
        assert_eq!(
            before_commit
                .confirm_managed_binding(&fence, genesis, deadline)
                .await,
            Ok(())
        );
        for foreign in [PlacementBinding::Static, managed] {
            assert_eq!(
                before_commit
                    .confirm_managed_binding(&fence, foreign, deadline)
                    .await,
                Err(HubIngressError::Forbidden)
            );
        }
        floor.withdrawn.store(true, Ordering::Release);
        assert_eq!(
            before_commit
                .confirm_managed_binding(&fence, genesis, deadline)
                .await,
            Err(HubIngressError::Forbidden)
        );

        let without_genesis = hub("managed", later.pin, Arc::new(WithdrawnSource::default()))?;
        assert_eq!(
            without_genesis
                .confirm_managed_binding(&fence, genesis, deadline)
                .await,
            Err(HubIngressError::Forbidden)
        );
        Ok(())
    }

    #[test]
    fn genesis_report_requires_the_exact_first_route_and_tenant()
    -> Result<(), Box<dyn std::error::Error>> {
        let signed = signed_genesis_for_keys([4; ML_DSA_65_PUBLIC_KEY_LEN], [5; 32], [6; 32])?;
        let owner = harw_node_transport::NodeIdentity {
            node_id: serde_json::from_value(serde_json::json!("owner"))?,
            public_key: vec![4; ML_DSA_65_PUBLIC_KEY_LEN],
            key_ref: String::new(),
        };
        let link = |locator: &str| -> Result<_, Box<dyn std::error::Error>> {
            Ok(ConfiguredOwnerDirectLink::new_onion(
                locator.parse()?,
                owner.clone(),
            )?)
        };
        let first = link(&signed.proof.genesis_route.locator)?;
        let later = link(&signed_status_fixture()?.checkpoint.owner_route.locator)?;
        let (floor, pin) = GenesisFloor::new(signed)?;
        let trust = OwnerProcessTrustSet::new(vec![pin])?;
        let mut report = OwnerFence {
            tenant: "tenant".into(),
            session_id: "session".into(),
            node_id: "owner".into(),
            host_instance: "instance".into(),
            generation: NonZeroU64::MIN,
            owner_epoch: 1,
        };
        let evidence = &floor.evidence;
        assert!(evidence.matches_report(&report, &trust, Some(&first)));
        assert!(!evidence.matches_report(&report, &trust, Some(&later)));
        assert!(!evidence.matches_report(&report, &trust, None));
        report.tenant = "other-tenant".into();
        assert!(!evidence.matches_report(&report, &trust, Some(&first)));
        Ok(())
    }
}
