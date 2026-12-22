//! Ignored live acceptance. Deterministic authority and process keys are
//! confined to the private fixture. Start from a completed signed Client row;
//! the client's recovery proof and confirmation use the real Owner publisher.

use super::*;
mod publisher_cutover;
use std::{
    collections::BTreeMap,
    num::NonZeroU64,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use aws_lc_rs::signature::ML_DSA_87_SIGNING;
use harw_cloud_gateway::{
    owner_direct_link::{ConfiguredOwnerDirectLink, DirectOwnerStatusPlan, OwnerDirectLinks},
    owner_directory::{InitialOwner, OwnerDirectory},
    owner_ingress::{
        GrantFuture, HubIngressError, HubSessionGrants, HubTransportIngress, ManagedStatusEvidence,
        ManagedStatusSource,
    },
    owner_liveness::HubOwnerRoutes,
    owner_placement::{OwnerPlacementLookupClient, OwnerPlacementLookupError},
    owner_placement_listener::{
        OwnerPlacementProofExchange, OwnerPlacementProofLink, serve_owner_placement_onion,
    },
    owner_process_proof::{DestinationProcessKeyPin, OwnerProcessTrustSet},
    owner_proof_exchange::PinnedOwnerPlacementProofExchange,
    route_admission::{AttachKind, CallerGrant, OwnerFence},
};
use harw_node_listener::rollover::{
    CommitReceiptAction, CommittedRoutes, RolloverAdmissionOwner, RolloverProbeOwner,
};
use harw_node_transport::{
    AuthenticatedPeer, NodeTransportServer, ServerOptions, node_key_fingerprint,
};
use harw_onion::{
    OnionAggregateLimits, OnionPlane, OnionPublisherStatus, OnionServer, OnionServerConfig,
    OnionServiceId, OnionServiceManager, OnionServiceSpec, OnionSupervisor,
    rotation::LocatorGeneration,
};
use harw_protocol::{
    channel::{CLIENT_ONION_SERVICE, ClientChannel},
    onion_rollover::{
        CommittedAck, DecisionKind, HandoverProgress, HandoverState, ML_DSA_87_SIGNATURE_BYTES,
        RolloverPlane, RouteDecision, RouteOffer, RouteScope, RouteVersion, SignedDecision,
        SignedOffer, VERSION, digest,
        hub_observer::{HUB_OBSERVER_VERSION, HubObserverCheckpoint, HubObserverScope},
    },
    session_wire::{AttachParams, CreateParams, OwnerObservationStatus},
};
use harw_session_remote::{
    ConnectCancellation, ConnectionProfile, OnionConnector, OwnerStatusDevice,
    rollover::{
        CheckpointOwner, LocatorAuthority, ManagedStatusStage, PinCheckpoint, PinMount,
        RecoveryBundle, RolloverEnrollment, RolloverError,
    },
};

const RPC: Duration = Duration::from_secs(30);
const BUILD: Duration = Duration::from_secs(120);
// Match ConfiguredOwnerReporter::run across setup and the actual phone visit.
const REPORT_PERIOD: Duration = Duration::from_secs(10);

#[derive(Default)]
struct FixtureClientFloor(Mutex<Option<PinCheckpoint>>);

impl CheckpointOwner for FixtureClientFloor {
    fn current(&self, _: &RouteScope) -> Result<Option<PinCheckpoint>, RolloverError> {
        self.0
            .lock()
            .map(|floor| *floor)
            .map_err(|_| RolloverError::Checkpoint)
    }

    fn compare_and_set(
        &self,
        _: &RouteScope,
        expected: Option<PinCheckpoint>,
        next: PinCheckpoint,
    ) -> Result<(), RolloverError> {
        let mut floor = self.0.lock().map_err(|_| RolloverError::Checkpoint)?;
        if *floor != expected {
            return Err(RolloverError::Checkpoint);
        }
        *floor = Some(next);
        Ok(())
    }
}

// A local refusal or expired liveness can stop a request before the floor.
// Distinguish the actual observer refusal from other Hub failures.
struct ObservedFloor {
    source: Arc<dyn ManagedStatusSource>,
    current_reads: AtomicUsize,
    forbidden_reads: AtomicUsize,
}

impl ManagedStatusSource for ObservedFloor {
    fn current(&self) -> Result<ManagedStatusEvidence, HubIngressError> {
        let result = self.source.current();
        let reads = match &result {
            Ok(_) => &self.current_reads,
            Err(HubIngressError::Forbidden) => &self.forbidden_reads,
            Err(_) => return result,
        };
        reads.fetch_add(1, Ordering::Release);
        result
    }
}

// One phone visit with no concurrent reports. The first grant check precedes
// the Hub's freshness gate, and HubExchange also covers transport failures.
// Require this request to reach the actual signed floor and be refused there.
async fn check_withdrawn_floor(
    visit: impl std::future::Future<Output = Result<OwnerObservationStatus, RolloverError>>,
    checks: &AtomicUsize,
    floor: &ObservedFloor,
) -> TestResult {
    let before = checks.load(Ordering::Acquire);
    let current = floor.current_reads.load(Ordering::Acquire);
    let forbidden = floor.forbidden_reads.load(Ordering::Acquire);
    let started = tokio::time::Instant::now();
    let result = visit.await;
    let elapsed = started.elapsed();
    let checked = checks.load(Ordering::Acquire) - before;
    let reads = floor.current_reads.load(Ordering::Acquire) - current;
    let rejected = floor.forbidden_reads.load(Ordering::Acquire) - forbidden;
    match result {
        Err(RolloverError::ManagedStatus(ManagedStatusStage::HubExchange))
            if checked > 0 && reads == 0 && rejected == 1 =>
        {
            Ok(())
        }
        Ok(_) => Err("old Hub accepted a replaced observer artifact".into()),
        Err(error) => Err(format!(
            "withdrawn-floor check inconclusive ({error}, elapsed {elapsed:?}, \
             {checked} exact grant checks, {reads} current floors, {rejected} forbidden)"
        )
        .into()),
    }
}

struct ExactGrant {
    grant: CallerGrant,
    fingerprint: [u8; 32],
    checks: Arc<AtomicUsize>,
}

impl HubSessionGrants for ExactGrant {
    fn resolve<'a>(
        &'a self,
        _: &'a AuthenticatedPeer,
        _: &'a str,
        _: AttachKind,
    ) -> GrantFuture<'a> {
        Box::pin(async { None })
    }

    fn resolve_direct_observe<'a>(
        &'a self,
        peer: &'a AuthenticatedPeer,
        key: [u8; 32],
        session: &'a str,
    ) -> GrantFuture<'a> {
        Box::pin(async move {
            (peer.node_id.as_str() == self.grant.authenticated_node
                && key == self.fingerprint
                && session == self.grant.session_id)
                .then(|| {
                    self.checks.fetch_add(1, Ordering::Release);
                    self.grant.clone()
                })
        })
    }
}

// The listener must prepare and consume the same one-use transport. Observe
// only its real open calls. A cancelled open has no completed outcome.
struct ObservedExchange {
    pinned: PinnedOwnerPlacementProofExchange,
    attempts: AtomicUsize,
    opened: AtomicUsize,
    errors: AtomicUsize,
}

type ProofOpen<'a> = std::pin::Pin<
    Box<
        dyn std::future::Future<Output = Result<Box<dyn OwnerPlacementProofLink>, HubIngressError>>
            + Send
            + 'a,
    >,
>;

impl OwnerPlacementProofExchange for ObservedExchange {
    fn prepare_reporter(&self, link: Arc<ConfiguredOwnerDirectLink>, live: Arc<AtomicBool>) {
        self.pinned.prepare_reporter(link, live);
    }

    fn open<'a>(&'a self, plan: &'a DirectOwnerStatusPlan) -> ProofOpen<'a> {
        Box::pin(async move {
            self.attempts.fetch_add(1, Ordering::Release);
            let result = self.pinned.open(plan).await;
            let counter = if result.is_ok() {
                &self.opened
            } else {
                &self.errors
            };
            counter.fetch_add(1, Ordering::Release);
            result
        })
    }
}

// A 204 starts the independent Hub-to-Owner dial. Wait for its authenticated
// transport before spending the single phone visit. A failed preparation can
// only be replaced by a scheduled report within the original setup budget.
async fn visit_after_preparation<T>(
    until: tokio::time::Instant,
    mut report: impl AsyncFnMut() -> Result<(), OwnerPlacementLookupError>,
    mut wait: impl AsyncFnMut(std::time::Instant) -> Result<(), HubIngressError>,
    visit: impl AsyncFnOnce(tokio::time::Instant) -> TestResult<T>,
) -> TestResult<T> {
    let setup_start = tokio::time::Instant::now();
    let mut attempts = 0_usize;
    let mut accepted = 0_usize;
    let mut last_report = None;
    let mut last_preparation = None;
    let setup = tokio::time::timeout_at(until, async {
        while tokio::time::Instant::now() < until {
            attempts += 1;
            let started = tokio::time::Instant::now();
            if let Err(error) = report().await {
                last_report = Some(error);
                if accepted == 0 {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                } else {
                    tokio::time::sleep_until(started + REPORT_PERIOD).await;
                }
                continue;
            }
            accepted += 1;
            let next_report = tokio::time::Instant::now() + REPORT_PERIOD;
            match wait(until.into_std()).await {
                Ok(()) if tokio::time::Instant::now() < until => return Ok(next_report),
                Ok(()) => break,
                Err(error @ (HubIngressError::Unavailable | HubIngressError::Expired)) => {
                    last_preparation = Some(error);
                    tokio::time::sleep_until(next_report).await;
                }
                Err(error) => return Err(error),
            }
        }
        Err(HubIngressError::Expired)
    })
    .await
    .unwrap_or(Err(HubIngressError::Expired));
    let elapsed = setup_start.elapsed();
    let next_report = setup.map_err(|error| {
        format!(
            "proof preparation failed after {elapsed:?} ({error}, \
             {attempts} reports, {accepted} accepted, \
             last report error {last_report:?}, last preparation error {last_preparation:?})"
        )
    })?;
    visit(next_report).await.map_err(|error| {
        format!("{error}, proof ready after {elapsed:?}, {accepted} setup reports accepted").into()
    })
}

// Keep the real Owner report current while the phone opens two isolated
// Onion connections. The Hub's observation expires after 30 seconds, and
// the prepared proof and lookup transports have even shorter lifetimes.
// Stop scheduling reports once the exact device reaches Hub admission.
async fn read_while_reporting(
    visit: impl std::future::Future<Output = Result<OwnerObservationStatus, RolloverError>>,
    reporter: &OwnerPlacementLookupClient,
    placement: &OwnerFence,
    checks: &AtomicUsize,
    next_report: tokio::time::Instant,
) -> TestResult<OwnerObservationStatus> {
    let initial = checks.load(Ordering::Acquire);
    let (finished, mut stop) = tokio::sync::oneshot::channel();
    let reports = async {
        let mut tick = tokio::time::interval_at(next_report, REPORT_PERIOD);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut renewed = 0_usize;
        let mut last_error = None;
        loop {
            tokio::select! {
                biased;
                _ = &mut stop => break,
                _ = tick.tick() => {}
            }
            if checks.load(Ordering::Acquire) != initial {
                break;
            }
            match reporter
                .publish_owner_report_once(placement, || std::future::ready(true))
                .await
            {
                Ok(()) => renewed += 1,
                Err(error) => last_error = Some(error),
            }
        }
        (renewed, last_error)
    };
    // Only one status visit. Join any in-flight report before withdrawing
    // the floor or trying the other tenant, including on a failed read.
    let (result, (renewed, last_error)) = tokio::join!(
        async {
            let result = visit.await;
            let _ = finished.send(());
            result
        },
        reports,
    );
    let checked = checks.load(Ordering::Acquire) - initial;
    let status = result.map_err(|error| {
        format!(
            "{error}, {checked} exact grant checks, {renewed} renewed reports, \
             last report error {last_error:?}"
        )
    })?;
    assert!(checked > 0, "the Hub did not check the exact status grant");
    Ok(status)
}

fn signature(authority: &PqdsaKeyPair, transcript: &[u8]) -> TestResult<Vec<u8>> {
    let mut signature = vec![0; ML_DSA_87_SIGNATURE_BYTES];
    let len = authority.sign(transcript, &mut signature)?;
    signature.truncate(len);
    Ok(signature)
}

fn committed_fixture_row(
    scope: &RouteScope,
    prior: RouteVersion,
    candidate: RouteVersion,
    authority: &PqdsaKeyPair,
) -> TestResult<(SignedOffer, SignedDecision)> {
    let now = u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())?;
    let root = prior.anchor(scope, digest(authority.public_key().as_ref()))?;
    let offer = RouteOffer {
        version: VERSION,
        scope: scope.clone(),
        prior,
        prior_record: root,
        prior_lineage: root,
        prior_high_water: 1,
        candidate,
        rotation_id: [3; 16],
        probe_nonce: [4; 32],
        not_before_ms: now,
        expires_at_ms: now + 30 * 60 * 1000,
    };
    let decision = RouteDecision {
        version: VERSION,
        offer_digest: offer.commitment()?,
        rotation_id: offer.rotation_id,
        candidate_generation: offer.candidate.generation,
        decided_at_ms: now,
        decision_epoch: 1,
        kind: DecisionKind::Commit {
            drain_until_ms: now + 120_000,
        },
    };
    Ok((
        SignedOffer {
            signature: signature(authority, &offer.transcript()?)?,
            offer,
        },
        SignedDecision {
            signature: signature(authority, &decision.transcript()?)?,
            decision,
        },
    ))
}

fn fingerprint(node: &TestNode) -> TestResult<[u8; 32]> {
    node_key_fingerprint(&node.identity.public_key)
        .ok_or_else(|| "fixture transport fingerprint".into())
}

// The fixture runs in a short-lived runtime. Dropping the supervisor only
// requests shutdown, so join the publisher on error paths as well as success.
#[derive(Default)]
struct OwnerTasks {
    ingress: Option<RemoteIngress>,
    publisher: Option<OnionSupervisor>,
    candidate: Option<harw_onion::OnionCandidatePublisher>,
    receipts: Option<tokio::task::JoinHandle<()>>,
}

impl OwnerTasks {
    async fn finish(self, outcome: TestResult) -> TestResult {
        if let Some(writer) = self.receipts {
            writer.abort();
            let _ = writer.await;
        }
        let successor = match self.candidate {
            Some(mut candidate) => candidate.stop_and_confirm().await,
            None => Ok(()),
        };
        let stopped = match self.publisher {
            Some(mut publisher) => publisher.stop_and_confirm().await,
            None => Ok(()),
        };
        if let Some(ingress) = self.ingress {
            ingress.shutdown().await;
        }
        stopped.map_err(|_| "managed Owner publisher shutdown unconfirmed")?;
        successor.map_err(|_| "successor publisher shutdown unconfirmed")?;
        outcome
    }
}

pub(super) async fn exercise(root: &Path) -> TestResult {
    let mut tasks = OwnerTasks::default();
    let outcome = Box::pin(run_fixture(root, &mut tasks, false)).await;
    tasks.finish(outcome).await
}

pub(super) async fn exercise_process(root: &Path) -> TestResult {
    let mut tasks = OwnerTasks::default();
    let outcome = Box::pin(run_fixture(root, &mut tasks, true)).await;
    tasks.finish(outcome).await
}

// Only RecoveryPending leaves a verified plan awaiting the live proof.
// The fixture owns this mount exclusively until Chat opens. Resume that
// same plan without importing the bundle again or extending its budget.
async fn finish_fixture_recovery<T, F>(
    mut result: Result<T, RolloverError>,
    until: tokio::time::Instant,
    cancel: &ConnectCancellation,
    backoff: Duration,
    mut resume: impl FnMut(tokio::time::Instant) -> F,
) -> Result<T, RolloverError>
where
    F: std::future::Future<Output = Result<T, RolloverError>>,
{
    for _ in 0..2 {
        if !matches!(result, Err(RolloverError::RecoveryPending)) {
            break;
        }
        let retry = tokio::time::Instant::now() + backoff;
        if retry >= until {
            break;
        }
        tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            () = tokio::time::sleep_until(retry) => {}
        }
        if cancel.is_cancelled() || tokio::time::Instant::now() >= until {
            break;
        }
        result = resume(until).await;
    }
    result
}

async fn run_fixture(root: &Path, tasks: &mut OwnerTasks, external: bool) -> TestResult {
    let onion = FixtureOnion::with_external_hub(root, external)?;
    let owner = wrapped_node("managed-fixture-owner", 1)?;
    let phone = wrapped_node("managed-fixture-phone", 2)?;
    let hub = wrapped_node("managed-fixture-hub", 3)?;
    let process = node("managed-fixture-process", 31)?;
    let tenant = TenantId::try_from_str("fixture-tenant")?;
    let genesis_config =
        OnionServerConfig::new(root.join("genesis/state"), root.join("genesis/cache"));
    let genesis = OnionServer::provision_identity(&genesis_config)?;
    assert_ne!(genesis.host(), onion.owner_locator.host());
    assert_ne!(onion.hub_locator.host(), onion.owner_locator.host());
    let client_authority = PqdsaKeyPair::from_seed(&ML_DSA_87_SIGNING, &[11; 32])?;
    let observer_authority = PqdsaKeyPair::from_seed(&ML_DSA_87_SIGNING, &[12; 32])?;
    let client_key = client_authority.public_key().as_ref();
    let observer_key = observer_authority.public_key().as_ref();
    let phone_key = fingerprint(&phone)?;
    let scope = RouteScope {
        deployment: "managed-status-fixture".into(),
        service: CLIENT_ONION_SERVICE.into(),
        plane: RolloverPlane::Client,
        node: owner.id.to_string(),
        transport_fingerprint: fingerprint(&owner)?,
        tenant: tenant.to_string(),
        recipient_node: phone.id.to_string(),
        recipient_fingerprint: phone_key,
        enrollment_revision: 1,
        policy_revision: 1,
        authority_id: "fixture-client".into(),
        authority_version: 1,
    };
    let successor = LocatorGeneration::new(2)?;
    let prior = RouteVersion {
        generation: 1,
        locator: genesis.to_string(),
    };
    let next = RouteVersion {
        generation: successor.get(),
        locator: onion.owner_locator.to_string(),
    };
    let (offer, decision) =
        committed_fixture_row(&scope, prior.clone(), next.clone(), &client_authority)?;
    let observer = HubObserverScope {
        deployment: scope.deployment.clone(),
        client_scope: scope.commitment()?,
        client_authority_key: digest(client_key),
        owner_node: owner.id.to_string(),
        owner_transport_key: fingerprint(&owner)?,
        owner_process_key: fingerprint(&process)?,
        hub_node: hub.id.to_string(),
        hub_transport_key: fingerprint(&hub)?,
        hub_onion: onion.hub_locator.to_string(),
        observer_authority_id: "fixture-observer".into(),
        observer_authority_version: 1,
        observer_authority_key: digest(observer_key),
    };
    let checkpoint = HubObserverCheckpoint {
        version: HUB_OBSERVER_VERSION,
        scope: observer.commitment()?,
        prior: None,
        owner_route: next.clone(),
        client_record: decision.decision.commitment()?,
    };
    let signed = serde_json::to_vec(&serde_json::json!({
        "signature": signature(&observer_authority, &checkpoint.transcript(&observer)?)?,
        "checkpoint": &checkpoint,
    }))?;
    let history = serde_json::to_vec(&serde_json::json!({
        "version": VERSION, "transitions": [{ "offer": &offer, "decision": &decision }],
    }))?;

    let mut config = RemoteServeConfig::new(&root.join("fixture-host"), root, root);
    config.direct_owner_placement = true;
    config.direct_owner_status_instance = Some(DirectOwnerStatusInstance("fixture-owner".into()));
    config.owner_onion_ingress = true;
    config.owner_observer_client_authority = Some(digest(client_key));
    let remote = config.remote_dir();
    private_dir(&remote)?;
    enroll(&config, &phone, &tenant)?;
    fixture_key(&remote.join("user-device-membership-v1.lock"), b"")?;
    fixture_key(
        &remote.join("user-device-membership-v1.json"),
        &serde_json::to_vec(&serde_json::json!({
            "version": 1, "revision": 1, "bindings": [{
                "user": "u_10000000000000000000000000000000",
                "device": {"device": "dev-test-1", "node": phone.id, "tenant": tenant, "fingerprint": phone_key},
                "issued_revision": 1, "revoked_revision": null
            }]
        }))?,
    )?;
    let hex = |bytes: &[u8]| data_encoding::HEXLOWER.encode(bytes);
    let peers = format!(
        "{}|{}\n{}|{}\n",
        phone.id,
        hex(&phone.identity.public_key),
        hub.id,
        hex(&hub.identity.public_key)
    );
    fixture_key(
        &remote.join(crate::session_listener::PEERS_FILE),
        peers.as_bytes(),
    )?;
    config.peer_pins_digest = Some(digest(peers.as_bytes()));
    let policy = format!(
        "onion_locator = \"{}\"\nnode_id = \"{}\"\npublic_key_hex = \"{}\"\n\
         owner_epoch = 1\nprocess_public_key_hex = \"{}\"\nmanaged_status = true\n\
         [[report_assignments]]\ntenant = \"{}\"\nsession = \"fixture-session\"\ngeneration = 1\n",
        onion.hub_locator,
        hub.id,
        hex(&hub.identity.public_key),
        hex(&process.identity.public_key),
        tenant,
    );
    fixture_key(&remote.join("owner-placement-hub.toml"), policy.as_bytes())?;
    fixture_key(
        &remote.join("owner-placement-observer.toml"),
        toml::to_string(&serde_json::json!({
            "observer_authority_public_key_hex": hex(observer_key), "scope": &observer,
        }))?
        .as_bytes(),
    )?;
    fixture_key(
        &remote.join("owner-placement-observer-checkpoint.json"),
        &signed,
    )?;
    let observer_artifact = root.join("observer-checkpoint.json");
    let history_artifact = root.join("signed-client-history.json");
    fixture_key(&observer_artifact, &signed)?;
    fixture_key(&history_artifact, &history)?;
    private_dir(&root.join("observer-runtime"))?;
    private_dir(&root.join("observer-retention"))?;

    let mut owner_pins = pinned(&phone.identity)?;
    owner_pins.pin_identity(&hub.identity)?;
    let ingress = start_remote_composed(
        &config,
        None,
        Arc::new(NoopDriver),
        None,
        owner.local.clone(),
        Arc::new(TranscriptWrappedVerifier::new(owner_pins)),
        None,
    )
    .await?;
    let ingress = tasks.ingress.insert(ingress);
    let anchor = prior.anchor(&scope, digest(client_key))?;
    let (_probe, probe_route) =
        RolloverProbeOwner::authorize(&scope, client_key, anchor, offer.clone())?;
    let completed = HandoverState {
        offer,
        decision: Some(decision),
        progress: HandoverProgress {
            required: 1,
            staged: 1,
            committed: 0,
        },
    };
    let (routes, gate, mut receipts) = RolloverAdmissionOwner::from_durable_routes(
        scope.clone(),
        genesis.clone(),
        CommittedRoutes {
            active: next,
            admit_mutations: true,
            candidate: None,
            draining: None,
            handover: None,
            completed: Arc::from([completed.clone()]),
        },
    )?;
    // Use the ordinary publisher limits. The phone's recovery, control,
    // Chat and status channels and the Hub's two proof paths use independent
    // Tor isolation scopes. Closed streams can still leave idle circuits
    // charged when the Hub restarts and proves the successor again.
    let mut owner_config = onion.owner_config.clone();
    if external {
        // Two concurrent publications must fit the one process-wide budget.
        owner_config.limits.max_circuits = 32;
        owner_config.limits.max_streams = 32;
    }
    private_dir(&owner_config.state_dir)?;
    private_dir(&owner_config.cache_dir)?;
    let spec = OnionServiceSpec {
        id: OnionServiceId::new(CLIENT_ONION_SERVICE)?,
        plane: OnionPlane::Client,
        locator_generation: successor,
        config: owner_config,
    };
    let inventory = OnionServiceManager::new(
        if external {
            OnionAggregateLimits {
                circuits: 64,
                streams: 64,
            }
        } else {
            OnionAggregateLimits {
                circuits: spec.config.limits.max_circuits,
                streams: spec.config.limits.max_streams,
            }
        },
        [spec.clone()],
    )?;
    let intake = ingress.intake();
    let successor_gate = gate.clone();
    let progress = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&progress);
    let published = inventory.start(
        &spec.id,
        move |state| observed.store(usize::from(state.percent), Ordering::Release),
        move |stream| {
            let (intake, gate, probe_route) = (intake.clone(), gate.clone(), probe_route.clone());
            async move {
                let _ = intake
                    .serve_managed_rollover(stream, gate, Some(probe_route), RPC)
                    .await;
            }
        },
    )?;
    let published = tasks.publisher.insert(published);
    let publication = published.wait_published(BUILD).await.ok_or_else(|| {
        // Never render the publication, locator, or free-form Tor messages.
        let phase = match &*published.status().borrow() {
            OnionPublisherStatus::Starting => "starting",
            OnionPublisherStatus::Publishing(_) => "publishing descriptor",
            OnionPublisherStatus::Published(_) => "late or retired publication",
            OnionPublisherStatus::Recovering => "recovering",
            OnionPublisherStatus::Failed(stage) => {
                return format!("managed Owner not published (failed at {stage:?})");
            }
            OnionPublisherStatus::Stopped => "stopped",
        };
        let percent = progress.load(Ordering::Acquire);
        format!("managed Owner not published ({phase}, bootstrap {percent}%)")
    })?;
    let receipt_writer = tokio::spawn(async move {
        let mut confirmed: Option<CommittedAck> = None;
        while let Some(request) = receipts.recv().await {
            let (action, outcome) = request.into_parts();
            let reply = match action {
                CommitReceiptAction::Confirm(evidence) => match evidence.verify().await {
                    Some(ack) => {
                        confirmed = Some(ack.clone());
                        Ok(Some(ack.clone()))
                    }
                    None => Err(()),
                },
                CommitReceiptAction::Read(id) => Ok(confirmed
                    .clone()
                    .filter(|ack| ack.commitment().ok() == Some(id))),
            };
            let _ = outcome.send(reply);
        }
    });

    tasks.receipts = Some(receipt_writer);
    let profile = ConnectionProfile::from_json(&serde_json::json!({
        "version": 1, "label": "Managed fixture", "server_node_id": owner.id,
        "server_public_key_hex": hex(&owner.identity.public_key), "onion": genesis.to_string(),
        "owner_status_hub": {
            "node_id": hub.id, "public_key_hex": hex(&hub.identity.public_key), "onion": onion.hub_locator.to_string(),
        },
    }).to_string())?;
    let authority = LocatorAuthority::from_trusted_key(
        scope.authority_id.clone(),
        scope.authority_version,
        client_key.to_vec(),
    )?;
    let enrollment = RolloverEnrollment::from_trusted_profile(
        scope.clone(),
        &profile,
        &phone.identity,
        authority,
        LocatorGeneration::FIRST,
    )?;
    let connector = OnionConnector::with_client(
        phone.local.clone(),
        Arc::new(TranscriptWrappedVerifier::new(pinned(&owner.identity)?)),
        Arc::clone(&onion.phone),
    );
    let client = Arc::new(connector.mount_rollover(
        &root.join("phone-journal"),
        enrollment,
        Arc::new(FixtureClientFloor::default()),
        PinMount::ProvisionIfAbsent,
    )?);
    let recovery = RecoveryBundle::from_json(&history)?;
    drop(wait_for_fixture_onion(&onion.phone, &onion.owner_locator).await?);
    let cancel = ConnectCancellation::new();
    let until = deadline();
    let first = client
        .recover_from_chain(recovery.transitions(), until, &cancel)
        .await;
    let mut attempts = 1;
    let observed = finish_fixture_recovery(first, until, &cancel, Duration::from_secs(2), |end| {
        attempts += 1;
        client.synchronize_before(end, &cancel)
    })
    .await
    .map_err(|error| format!("managed Client recovery failed ({error}, attempts {attempts})"))?;
    assert_eq!(observed.active_generation, successor);
    assert!(observed.commit_confirmed);
    let chat = client
        .acquire_channel(
            ClientChannel::Session,
            b"fixture-open-chat",
            ConnectOptions::new("managed fixture Chat"),
            deadline(),
            &cancel,
        )
        .await
        .map_err(|error| format!("managed Chat channel failed ({error})"))?;
    let phone_port = RemotePort::from_rollover_session(Arc::clone(&chat), Arc::clone(&client));
    let session = phone_port.create(CreateParams::default()).await?.session_id;
    let (attach, attachment) = phone_port
        .attach(AttachParams {
            session_id: session.clone(),
            from: None,
            profile: Default::default(),
            tail_items: 1,
        })
        .await?;

    let observers = |provision| {
        serde_json::json!({
            "scope": &observer,
            "client_scope": &scope,
            "client_genesis_onion": genesis.to_string(),
            "client_authority_public_key_hex": hex(client_key),
            "client_recipient_public_key_hex": hex(&phone.identity.public_key),
            "observer_public_key_hex": hex(observer_key),
            "client_history_file": &history_artifact,
            "signed_checkpoint_file": &observer_artifact,
            "runtime_directory": root.join("observer-runtime"),
            "retention_directory": root.join("observer-retention"),
            "provision_once": provision,
        })
    };
    let directory_path = root.join("fixture-owners");
    let directory = OwnerDirectory::provision(&directory_path)?;
    // Both fences must be valid in the Hub directory. Only the original
    // tenant belongs to the independently signed Client enrollment.
    let assign = |tenant| {
        directory.assign_initial(InitialOwner {
            tenant,
            session_id: session.as_str(),
            node_id: owner.id.as_str(),
            host_instance: "fixture-owner",
            owner_epoch: 1,
        })
    };
    let placement = assign(tenant.as_str())?;
    let other_tenant = assign("fixture-other-tenant")?;
    let reporter = ingress
        .pending_owner_reporter
        .as_ref()
        .ok_or("managed Owner reporter was not composed")?;
    if external {
        let run = publisher_cutover::Run {
            root,
            onion: &onion,
            observer: &observer,
            scope: &scope,
            prior: &completed,
            owner: &owner.identity,
            phone: &phone.identity,
            process: &process.identity,
            prior_checkpoint: &checkpoint,
            signed: &signed,
            history: &history,
            remote: &remote,
            observer_key: &observer_authority,
            client_key: &client_authority,
            anchor,
            routes,
            gate: successor_gate,
            inventory: &inventory,
            publication,
            publisher: &mut tasks.publisher,
            candidate: &mut tasks.candidate,
            intake: ingress.intake(),
            client,
            profile: &profile,
            cancel: &cancel,
            session: &session,
            reporter: reporter.fixture_client(),
            placement: &placement,
            first: &attach,
            original: &phone_port,
            genesis: genesis.to_string(),
        };
        let result = Box::pin(run.exercise()).await;
        drop(attachment);
        return result;
    }
    let local_proof = onion.local_proof()?;
    let pin = || {
        DestinationProcessKeyPin::new(
            owner.id.as_str(),
            "fixture-owner",
            NonZeroU64::MIN,
            &process.identity.public_key,
            &owner.identity.public_key,
        )
    };
    let checks = Arc::new(AtomicUsize::new(0));
    let start_hub = |link, source: Arc<dyn ManagedStatusSource>| {
        let node = owner.id.to_string();
        let routes =
            HubOwnerRoutes::new(OwnerDirectory::open(&directory_path)?, move |peer: &str| {
                (peer == node).then_some(NonZeroU64::MIN)
            });
        let grants = ExactGrant {
            checks: Arc::clone(&checks),
            fingerprint: phone_key,
            grant: CallerGrant {
                tenant: tenant.to_string(),
                device_id: "dev-test-1".into(),
                authenticated_node: phone.id.to_string(),
                policy_revision: 1,
                session_id: session.to_string(),
                may_observe: true,
                may_control: false,
            },
        };
        let ingress = Arc::new(
            HubTransportIngress::new(routes, grants)
                .with_owner_process_trust(OwnerProcessTrustSet::new(vec![pin()?])?)
                .with_owner_direct_links(OwnerDirectLinks::new(vec![link])?)
                .with_managed_status_sources(BTreeMap::from([(owner.id.to_string(), source)])),
        );
        let mut peers = pinned(&phone.identity)?;
        peers.pin_identity(&owner.identity)?;
        let transport = NodeTransportServer::new(
            hub.local.clone(),
            Arc::new(TranscriptWrappedVerifier::new(peers)),
            ServerOptions::default(),
        )?;
        let (stop, shutdown) = tokio::sync::oneshot::channel();
        let hub_config = onion.hub_config.clone();
        let hub_locator = onion.hub_locator.clone();
        let proof = Arc::new(ObservedExchange {
            pinned: PinnedOwnerPlacementProofExchange::new_onion(
                hub.local.clone(),
                Arc::clone(local_proof),
            ),
            attempts: AtomicUsize::new(0),
            opened: AtomicUsize::new(0),
            errors: AtomicUsize::new(0),
        });
        let exchange = Arc::clone(&proof);
        let task = tokio::spawn(async move {
            serve_owner_placement_onion(
                transport,
                hub_config,
                &hub_locator,
                ingress,
                exchange,
                async {
                    let _ = shutdown.await;
                },
            )
            .await
        });
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>((stop, task, proof))
    };
    // Each call must use a fresh deadline and read the current floor. Pin
    // the network future separately from the already large fixture.
    let read_status = |until| {
        Box::pin(client.read_managed_owner_status(&profile, session.clone(), until, &cancel))
    };
    for provision in [true, false] {
        let process_pin = pin()?;
        let (link, source) = crate::owner_hub::managed_status_fixture::FixtureSelection {
            root,
            config: observers(provision),
            hub_locator: &onion.hub_locator,
            hub: &hub.local,
            tor: local_proof,
            node: owner.identity.clone(),
            process_pin: &process_pin,
        }
        .select()
        .await
        .map_err(|error| {
            let phase = if provision { "first start" } else { "restart" };
            format!("managed observer selection on {phase}: {error}")
        })?;
        let floor = Arc::new(ObservedFloor {
            source,
            current_reads: AtomicUsize::new(0),
            forbidden_reads: AtomicUsize::new(0),
        });
        let (stop, task, proof) = start_hub(link, floor.clone())?;
        drop(wait_for_fixture_onion(&onion.phone, &onion.hub_locator).await?);
        let mut authenticated = 0_usize;
        let status = Box::pin(visit_after_preparation(
            deadline(),
            async || {
                reporter
                    .fixture_client()
                    .publish_owner_report_once(&placement, || {
                        authenticated += 1;
                        std::future::ready(true)
                    })
                    .await
            },
            async |until| proof.pinned.wait_prepared(&placement.node_id, until).await,
            async |next_report| {
                Box::pin(read_while_reporting(
                    read_status(deadline()),
                    reporter.fixture_client(),
                    &placement,
                    &checks,
                    next_report,
                ))
                .await
            },
        ))
        .await;
        let attempts = proof.attempts.load(Ordering::Acquire);
        let opened = proof.opened.load(Ordering::Acquire);
        let errors = proof.errors.load(Ordering::Acquire);
        let status = status.map_err(|error| {
            let phase = if provision { "first start" } else { "restart" };
            let current = floor.current_reads.load(Ordering::Acquire);
            let rejected = floor.forbidden_reads.load(Ordering::Acquire);
            format!(
                "managed Owner status on {phase} failed ({error}, \
                 {authenticated} authenticated setup reports, {current} current floors, \
                 {rejected} rejected, {attempts} proof opens, {opened} successful, {errors} errors)"
            )
        })?;
        assert_eq!((attempts, opened, errors), (1, 1, 0));
        assert_eq!(status, OwnerObservationStatus::Idle);
        assert!(
            phone_port
                .list()
                .await?
                .iter()
                .any(|entry| entry.session_id == session)
        );
        if provision {
            let old = OwnerStatusDevice::from_enrolled_node(&phone.local)?;
            let io = wait_for_fixture_onion(&onion.phone, &onion.owner_locator).await?;
            // Only a completed legacy Hello without the fenced feature is
            // evidence here. An unrelated Tor or authentication failure is not.
            let legacy = old
                .connect_owner_over(
                    io,
                    &owner.id,
                    &TranscriptWrappedVerifier::new(pinned(&owner.identity)?),
                    ConnectOptions::new("legacy downgrade attempt"),
                    &Default::default(),
                )
                .await;
            assert!(
                matches!(legacy, Err(harw_protocol::PortError::Denied(_))),
                "legacy status must reach the authenticated Owner and fail negotiation"
            );

            // The Chat monitor can hold the pin workflow during a control
            // poll. Check the local mount before refreshing the report and
            // keep the same absolute budget for the entire negative visit.
            let until = deadline();
            let mounted = tokio::time::timeout_at(until, client.status())
                .await
                .map_err(|_| "pre-withdrawal Client pin workflow timed out")??;
            assert_eq!(mounted.active_generation, successor);
            assert!(mounted.commit_confirmed);

            // The separate legacy dial can outlast the last real report.
            // Refresh once while the signed inputs are still intact, then
            // perform the phone visit before sending any further report.
            let reporter = reporter.fixture_client();
            let current = floor.current_reads.load(Ordering::Acquire);
            tokio::time::timeout_at(
                until,
                reporter.publish_owner_report_once(&placement, || std::future::ready(true)),
            )
            .await
            .map_err(|_| "pre-withdrawal Owner report timed out")?
            .map_err(|error| format!("pre-withdrawal Owner report failed ({error})"))?;
            assert_eq!(
                floor.current_reads.load(Ordering::Acquire) - current,
                1,
                "the old Hub must accept the live floor before withdrawal"
            );
            harw_fsutil::write_atomic(
                &observer_artifact,
                &signed,
                harw_fsutil::AtomicWriteOptions::private(),
            )?;
            check_withdrawn_floor(read_status(until), &checks, &floor).await?;
            assert_eq!(
                proof.attempts.load(Ordering::Acquire),
                attempts,
                "a withdrawn floor must refuse the visit before opening a proof"
            );

            // This later denied report needs its own independent floor read.
            let forbidden = floor.forbidden_reads.load(Ordering::Acquire);
            assert!(
                matches!(
                    reporter
                        .publish_owner_report_once(&placement, || std::future::ready(true))
                        .await,
                    Err(OwnerPlacementLookupError::Denied)
                ),
                "a replaced observer artifact must fence reports before Hub restart"
            );
            assert_eq!(
                floor.forbidden_reads.load(Ordering::Acquire) - forbidden,
                1,
                "the Hub must observe the withdrawn floor during the report"
            );
            assert!(
                phone_port
                    .list()
                    .await?
                    .iter()
                    .any(|entry| entry.session_id == session)
            );
            assert!(
                !chat.route_retired(),
                "Hub-only failure retired established Chat"
            );
        } else {
            // The restarted Hub just accepted the original placement and
            // confirmed status. Change only the report's tenant.
            let reads = floor.current_reads.load(Ordering::Acquire);
            assert!(
                matches!(
                    reporter
                        .fixture_client()
                        .publish_owner_report_once(&other_tenant, || async { true })
                        .await,
                    Err(OwnerPlacementLookupError::Denied)
                ),
                "the signed Client floor must not authorize another tenant's report"
            );
            assert!(
                floor.current_reads.load(Ordering::Acquire) > reads,
                "the Hub must read the current floor for the other tenant's valid directory row"
            );
        }
        let _ = stop.send(());
        task.await??;
        if provision {
            // The Hub publisher has confirmed shutdown. The same attached
            // Session connection must answer before any Hub restart begins.
            let sessions = tokio::time::timeout(RPC, phone_port.list()).await??;
            assert!(sessions.iter().any(|entry| entry.session_id == session));
            assert!(!chat.route_retired(), "Hub shutdown retired Chat");
        }
    }
    drop(attachment);
    drop(phone_port);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn managed_fixture_waits_for_a_prepared_transport_before_its_only_visit() -> TestResult {
    use tokio::time::{Instant, sleep};

    for missing in [HubIngressError::Unavailable, HubIngressError::Expired] {
        let until = deadline();
        let mut reports = Vec::new();
        let mut waits = 0;
        let mut visits = 0;
        let (visited, next) = visit_after_preparation(
            until,
            async || {
                reports.push(Instant::now());
                Ok(())
            },
            async |budget| {
                assert_eq!(budget, until.into_std());
                waits += 1;
                if waits == 1 {
                    sleep(Duration::from_secs(8)).await;
                    return Err(missing);
                }
                sleep(Duration::from_secs(3)).await;
                Ok(())
            },
            async |next| {
                visits += 1;
                Ok((Instant::now(), next))
            },
        )
        .await?;
        assert_eq!((reports.len(), waits, visits), (2, 2, 1));
        // A slow failed preparation uses part of the ten-second period.
        let renewal = reports[0] + REPORT_PERIOD;
        assert!(reports[1] >= renewal && reports[1] < renewal + Duration::from_secs(1));
        assert!(visited >= reports[1] + Duration::from_secs(3) && visited < next);
        assert_eq!(next, reports[1] + REPORT_PERIOD);
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn managed_fixture_never_replays_a_visit_or_outlives_the_setup_budget() {
    use tokio::time::Instant;

    for (preparation, expected_visits) in [
        (Err(HubIngressError::Forbidden), 0),
        (Err(HubIngressError::Unavailable), 0),
        (Ok(()), 1),
    ] {
        let start = Instant::now();
        let until = start + Duration::from_secs(5);
        let mut reports = 0;
        let mut visits = 0;
        let result: TestResult = visit_after_preparation(
            until,
            async || {
                reports += 1;
                Ok(())
            },
            async |_| preparation,
            async |_| {
                visits += 1;
                Err("phone exchange failed".into())
            },
        )
        .await;
        assert!(result.is_err());
        assert_eq!((reports, visits), (1, expected_visits));
        if preparation == Err(HubIngressError::Unavailable) {
            assert!(Instant::now() >= until && Instant::now() < start + REPORT_PERIOD);
        } else {
            assert_eq!(Instant::now(), start);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn managed_fixture_requires_an_ack_and_readiness_before_the_deadline() {
    use tokio::time::Instant;

    let start = Instant::now();
    let until = start + Duration::from_secs(5);
    let mut reports = 0;
    let mut waits = Vec::new();
    let mut visits = 0;
    let result: TestResult = visit_after_preparation(
        until,
        async || {
            reports += 1;
            if reports == 1 {
                return Err(OwnerPlacementLookupError::Unavailable);
            }
            Ok(())
        },
        async |budget| {
            assert_eq!(budget, until.into_std());
            waits.push(Instant::now());
            tokio::time::sleep_until(until).await;
            Ok(())
        },
        async |_| {
            visits += 1;
            Ok(())
        },
    )
    .await;
    assert!(result.is_err());
    assert_eq!((reports, waits.len(), visits), (2, 1, 0));
    assert!(waits[0] >= start + Duration::from_secs(2) && waits[0] < until);
}

#[tokio::test]
async fn withdrawn_status_requires_a_distinct_authenticated_floor_refusal() -> TestResult {
    use harw_session_remote::{ConnectFailure, ConnectFailureKind, ConnectStage};

    struct Refusal(HubIngressError);
    impl ManagedStatusSource for Refusal {
        fn current(&self) -> Result<ManagedStatusEvidence, HubIngressError> {
            Err(self.0)
        }
    }

    // Prior visits, including a denied report, must not satisfy this visit.
    let checks = AtomicUsize::new(1);
    let mut floor = ObservedFloor {
        source: Arc::new(Refusal(HubIngressError::Forbidden)),
        current_reads: AtomicUsize::new(1),
        forbidden_reads: AtomicUsize::new(1),
    };
    let exchange = || {
        Err(RolloverError::ManagedStatus(
            ManagedStatusStage::HubExchange,
        ))
    };
    for (checked, read, accepted) in [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (true, true, true),
    ] {
        let visit = async {
            if checked {
                checks.fetch_add(1, Ordering::Release);
            }
            if read {
                let _ = floor.current();
            }
            exchange()
        };
        assert_eq!(
            check_withdrawn_floor(visit, &checks, &floor).await.is_ok(),
            accepted
        );
    }
    for result in [
        Ok(OwnerObservationStatus::Idle),
        Err(RolloverError::ManagedStatus(
            ManagedStatusStage::OwnerReservation,
        )),
        Err(ConnectFailure::new(ConnectStage::Configuration, ConnectFailureKind::Timeout).into()),
    ] {
        let visit = async {
            checks.fetch_add(1, Ordering::Release);
            let _ = floor.current();
            result
        };
        assert!(check_withdrawn_floor(visit, &checks, &floor).await.is_err());
    }
    floor.source = Arc::new(Refusal(HubIngressError::Unavailable));
    let unavailable = async {
        checks.fetch_add(1, Ordering::Release);
        let _ = floor.current();
        exchange()
    };
    assert!(
        check_withdrawn_floor(unavailable, &checks, &floor)
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn managed_fixture_resumes_only_pending_proofs_with_the_original_deadline() -> TestResult {
    let cancel = ConnectCancellation::new();
    let until = deadline();
    let mut attempts = 0;
    let pending = || Err(RolloverError::RecoveryPending);
    finish_fixture_recovery(pending(), until, &cancel, Duration::ZERO, |budget| {
        assert_eq!(budget, until);
        attempts += 1;
        std::future::ready(if attempts == 1 { pending() } else { Ok(()) })
    })
    .await?;
    assert_eq!(attempts, 2);

    for stop in [
        Ok(()),
        Err(RolloverError::Probe),
        Err(RolloverError::Signature),
        Err(RolloverError::Conflict),
        Err(RolloverError::Checkpoint),
        Err(RolloverError::OutcomeUncertain),
    ] {
        let expected = stop.as_ref().err().map(std::mem::discriminant);
        let result = finish_fixture_recovery(stop, until, &cancel, Duration::ZERO, |_| {
            attempts += 1;
            std::future::ready(Ok(()))
        })
        .await;
        assert_eq!(result.as_ref().err().map(std::mem::discriminant), expected);
    }
    assert_eq!(attempts, 2);
    let rejected = finish_fixture_recovery(pending(), until, &cancel, Duration::ZERO, |_| {
        attempts += 1;
        std::future::ready(Err(RolloverError::Probe))
    })
    .await;
    assert!(matches!(rejected, Err(RolloverError::Probe)));
    assert_eq!(attempts, 3);
    Ok(())
}

#[tokio::test]
async fn managed_fixture_bounds_pending_proofs_and_respects_cancellation() {
    let cancel = ConnectCancellation::new();
    for (until, cancelled, expected) in [
        (deadline(), false, 2),
        (tokio::time::Instant::now(), false, 0),
        (deadline(), true, 0),
    ] {
        let mut resumes = 0;
        if cancelled {
            cancel.cancel();
        }
        let pending = || Err::<(), _>(RolloverError::RecoveryPending);
        let result = finish_fixture_recovery(pending(), until, &cancel, Duration::ZERO, |_| {
            resumes += 1;
            std::future::ready(pending())
        })
        .await;
        assert!(matches!(result, Err(RolloverError::RecoveryPending)));
        assert_eq!(resumes, expected);
    }
}

/// A managed reservation revalidates the full registry identity. It must
/// still grant only OBSERVE, including when a device asks for every cap.
#[tokio::test]
async fn managed_owner_status_keeps_operator_enrollment_and_grants_only_observe() -> TestResult {
    use harw_protocol::{
        ClientCaps, PortError, PortFuture,
        onion_rollover::hub_observer::managed_status::{
            MANAGED_OWNER_STATUS_FEATURE, ManagedStatusStamp,
        },
        owner_placement::OwnerPlacementLookupId,
        session_wire::{
            GatewayListenerInfo, HelloParams, ListenerKind, SESSION_WIRE_MINOR, features,
        },
    };
    use harw_session_host::{
        ConnectionId, CurrentOwnerPlacement, DirectOwnerPlacementAuthority, HostConnection,
        ManagedOwnerStatusPublication, approvals::MemoryApprovals, replay::MemoryTranscripts,
    };

    // This local preflight ends at reservation. It cannot issue a placement.
    struct ReservationOnly;
    impl DirectOwnerPlacementAuthority for ReservationOnly {
        fn supports_managed_status(&self) -> bool {
            true
        }

        fn lookup(&self, _: OwnerPlacementLookupId) -> PortFuture<'_, CurrentOwnerPlacement> {
            Box::pin(async { Err(PortError::Denied("no placement in this fixture".into())) })
        }
    }
    impl ManagedOwnerStatusPublication for ReservationOnly {
        fn is_current(&self) -> bool {
            true
        }
    }

    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let mut config = RemoteServeConfig::new(root, root, root);
    let phone = wrapped_node("fixture-phone", 2)?;
    let hub = wrapped_node("fixture-hub", 3)?;
    let tenant = TenantId::try_from_str("fixture-tenant")?;
    enroll_hub_phone(&mut config, &phone, &hub, &tenant)?;
    let remote = config.remote_dir();
    let mapper = PolicyIdentityMapper {
        mapper: RegistryIdentityMapper::new(&remote),
        pins: Arc::new(PeerPolicyGate::open(&config)?),
        proof_only_hub: Some(hub.id),
    };
    let peer = AuthenticatedPeer {
        node_id: phone.id,
        protocol_version: 1,
    };
    let host = SessionHost::open(
        HostConfig::new(root.join("host")),
        Arc::new(NoopDriver),
        Arc::new(MemoryTranscripts::new()),
        Arc::new(MemoryApprovals::new()),
    )?;
    let members = crate::admin::membership::Registry::open(remote.clone())?;
    host.install_user_memberships(Arc::new(members))?;
    let pin = Arc::new(host.pin_owner_process("fixture-owner", "fixture-instance")?);
    host.install_direct_owner_placement_authority(Arc::new(ReservationOnly))?;
    let listener = host.register_listener_scoped(GatewayListenerInfo {
        name: "fixture-node".into(),
        kind: ListenerKind::Node,
        address: "accepted-stream".into(),
        enabled: true,
    })?;
    let hello = |features| HelloParams {
        client_label: "fixture device".into(),
        wire_minor: SESSION_WIRE_MINOR,
        features,
        requested_caps: Some(ClientCaps::ALL),
    };
    let creator = host.connect(mapper.map(&peer, ConnectionId::next()).await?)?;
    assert!(creator.hello(hello(Vec::new())).await?.granted.steer);
    let session = creator.create(CreateParams::default()).await?.session_id;
    let stamp: ManagedStatusStamp = serde_json::from_value(serde_json::json!({
        "client": {"scope": vec![1_u8; 32], "locator_generation": 2, "commit": vec![2_u8; 32]},
        "observer_scope": vec![3_u8; 32], "observer_checkpoint": vec![4_u8; 32]
    }))?;
    for rewrite_enrollment in [true, false] {
        let mut identity = mapper.map(&peer, ConnectionId::next()).await?;
        if rewrite_enrollment {
            // Reproduce the old listener's input to the live membership gate.
            identity.caps = ClientCaps::OBSERVE;
        }
        let mut port = host.connect(identity)?;
        let (_task, task_closed) = watch::channel(false);
        let (_listener, listener_closed) = watch::channel(false);
        port.bind_managed_owner_status(
            Arc::clone(&pin),
            task_closed,
            listener_closed,
            listener.admission(),
            stamp,
            Arc::new(ReservationOnly),
        )?;
        let port = Arc::new(port);
        HostConnection::bind_direct_owner_connection(&port);
        let ack = port
            .hello(hello(vec![
                MANAGED_OWNER_STATUS_FEATURE.into(),
                features::DIRECT_OWNER_STATUS_FENCED_V1.into(),
            ]))
            .await?;
        assert_eq!(ack.granted, ClientCaps::OBSERVE);
        assert_eq!(ack.features, vec![MANAGED_OWNER_STATUS_FEATURE.to_owned()]);
        let result = port.reserve_owner_observation(session.clone()).await;
        if rewrite_enrollment {
            assert!(matches!(result, Err(PortError::Denied(_))));
            continue;
        }
        result?;
        DeviceRegistry::new(&remote).set_tier(
            &DeviceId::try_from_str("dev-test-1")?,
            PermissionTier::Observer,
        )?;
        assert!(matches!(
            port.reserve_owner_observation(session.clone()).await,
            Err(PortError::Denied(_))
        ));
    }
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn managed_fixture_joins_owner_before_returning_a_setup_error() -> TestResult {
    let root = tempfile::tempdir()?;
    let mut config = OnionServerConfig::new(root.path().join("state"), root.path().join("cache"));
    let id = OnionServiceId::new("managed-owner-cleanup")?;
    config.nickname = id.as_str().to_owned();
    config.limits.max_streams = 1;
    config.limits.max_circuits = 1;
    private_dir(&config.state_dir)?;
    private_dir(&config.cache_dir)?;
    config.expected_locator = Some(OnionServer::provision_identity(&config)?);
    let inventory = OnionServiceManager::new(
        OnionAggregateLimits {
            circuits: 64,
            streams: 64,
        },
        [OnionServiceSpec {
            id: id.clone(),
            plane: OnionPlane::Client,
            locator_generation: LocatorGeneration::new(1)?,
            config,
        }],
    )?;
    // No yield before stop on this single-thread executor. The supervisor
    // sees the stop request before it can bootstrap a Tor client.
    let publisher = inventory.start(&id, |_| {}, |_| async {})?;
    let state = publisher.status();
    let tasks = OwnerTasks {
        publisher: Some(publisher),
        ..OwnerTasks::default()
    };
    let result = tasks.finish(Err("fixture setup failed".into())).await;
    assert_eq!(
        result.err().ok_or("setup error lost")?.to_string(),
        "fixture setup failed"
    );
    assert!(matches!(&*state.borrow(), OnionPublisherStatus::Stopped));
    Ok(())
}

fn deadline() -> tokio::time::Instant {
    tokio::time::Instant::now() + BUILD
}
