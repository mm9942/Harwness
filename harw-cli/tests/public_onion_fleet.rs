//! Public Fleet SDK against four independently pinned real Onion services.
//! Run the ignored test only where the embedded Tor clients can publish and dial.

#![cfg(all(target_os = "linux", feature = "onion-fleet"))]
// The full multi-host SDK scenario exceeds the default type-query depth.
#![recursion_limit = "256"]

use std::num::{NonZeroU32, NonZeroU64};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use aws_lc_rs::signature::{KeyPair, ML_DSA_65_SIGNING, ML_DSA_87_SIGNING, PqdsaKeyPair};
use harw_cloud_gateway::fleet::{
    FleetDialer, FleetRuntime, FleetTrust, HubBinding, HubJournal, HubStore, Member,
    MembershipChange, PeerBinding, Role, RoleGrant, SurrenderSignFuture, SurrenderSigner,
    SurrenderTranscript, SurrenderVerifier, WorkerJournal, WorkerStore, serve_fleet_onion,
    wire::{MEMBERSHIP_PATH, MembershipRequest},
};
use harw_node_transport::{
    LocalNode, ML_DSA_65_SIGNATURE_LEN, NodeIdentity, NodeSigner, NodeVerifier,
    OwnerProcessChannelBinding, PinnedPeers, SignFuture, SignerError, TranscriptWrappedSigner,
    TranscriptWrappedVerifier, node_key_fingerprint,
};
use harw_onion::{OnionClient, OnionClientConfig, OnionServer, OnionServerConfig};
use harwness_sdk::fleet::{
    FleetClient, FleetCoordinator, FleetError, FleetHandover, FleetHandoverOutcome,
    FleetHandoverReceipt, FleetOperationId, FleetSnapshot, FleetTranscriptHead, FleetTurnOutcome,
};
use harwness_sdk::prelude::BoxFuture;
use harwness_sdk::{ConnectionProfile, NodeContext, NodeCredentials, RemoteHarwness, SigningError};
use tokio::sync::{Mutex, oneshot};
use tokio::task::{JoinHandle, LocalSet};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[path = "public_onion_fleet/client.rs"]
mod client;
#[cfg(feature = "onion-fleet-compile")]
#[path = "public_onion_fleet/compile_worker.rs"]
mod compile_worker;
#[cfg(feature = "onion-fleet-process")]
#[path = "public_onion_fleet/fixed_process.rs"]
mod fixed_process;
#[path = "public_onion_fleet/root_files.rs"]
mod root_files;
#[path = "public_onion_fleet/workload.rs"]
mod workload;

const FLEET: &str = "public-onion-fleet";
const WORKER_EPOCH: NonZeroU64 = NonZeroU64::MIN;
const PUBLICATION_BUDGET: Duration = Duration::from_secs(360);
const SCENARIO_BUDGET: Duration = Duration::from_secs(1200);
const SHUTDOWN_BUDGET: Duration = Duration::from_secs(20);

struct TestNode {
    local: LocalNode,
    key: Arc<PqdsaKeyPair>,
}

impl TestNode {
    fn new(name: &str) -> TestResult<Self> {
        let key = Arc::new(
            PqdsaKeyPair::generate(&ML_DSA_65_SIGNING)
                .map_err(|_| "fixture node key generation failed")?,
        );
        let identity = NodeIdentity {
            node_id: harw_types::NodeId::try_from_str(name)?,
            public_key: key.public_key().as_ref().to_vec(),
            key_ref: format!("fixture/{name}"),
        };
        let signer = Arc::new(TranscriptWrappedSigner::new(TransportSigner(key.clone())));
        Ok(Self {
            local: LocalNode::new(identity, signer),
            key,
        })
    }

    fn fingerprint(&self) -> TestResult<[u8; 32]> {
        node_key_fingerprint(&self.local.identity.public_key).ok_or("invalid test node key".into())
    }

    fn credentials(&self) -> TestResult<NodeCredentials> {
        Ok(NodeCredentials::new(
            self.local.node_id().as_str(),
            self.local.identity.public_key.clone(),
            SdkSigner(self.key.clone()),
        )?)
    }
}

struct TransportSigner(Arc<PqdsaKeyPair>);
struct SdkSigner(Arc<PqdsaKeyPair>);

fn sign(key: &PqdsaKeyPair, message: &[u8]) -> Result<Vec<u8>, SignerError> {
    let mut signature = vec![0; ML_DSA_65_SIGNATURE_LEN];
    let len = key
        .sign(message, &mut signature)
        .map_err(|_| SignerError::new("fixture signature unavailable"))?;
    signature.truncate(len);
    Ok(signature)
}

impl NodeSigner for TransportSigner {
    fn sign<'a>(&'a self, message: &'a [u8]) -> SignFuture<'a> {
        Box::pin(async move { sign(&self.0, message) })
    }
}

impl harwness_sdk::NodeSigner for SdkSigner {
    fn sign<'a>(
        &'a self,
        _: &'a str,
        message: &'a [u8],
    ) -> BoxFuture<'a, Result<Vec<u8>, SigningError>> {
        Box::pin(async move { sign(&self.0, message).map_err(|_| SigningError) })
    }
}

struct SurrenderKey {
    key: PqdsaKeyPair,
    discard_reply: Arc<AtomicBool>,
}

impl SurrenderKey {
    fn new(discard_reply: Arc<AtomicBool>) -> TestResult<Arc<Self>> {
        Ok(Arc::new(Self {
            key: PqdsaKeyPair::generate(&ML_DSA_87_SIGNING)
                .map_err(|_| "fixture surrender key generation failed")?,
            discard_reply,
        }))
    }

    fn verifier(&self) -> TestResult<SurrenderVerifier> {
        Ok(SurrenderVerifier::new(
            self.key_version(),
            self.key.public_key().as_ref().to_vec(),
        )?)
    }
}

impl SurrenderSigner for SurrenderKey {
    fn key_version(&self) -> NonZeroU32 {
        NonZeroU32::MIN
    }

    fn sign<'a>(&'a self, transcript: &'a SurrenderTranscript) -> SurrenderSignFuture<'a> {
        Box::pin(async move {
            let signed = transcript.sign_in_process(&self.key)?;
            // The predecessor calls this after durable surrender. Only the
            // original SDK caller's reply trust is withdrawn by this fault.
            self.discard_reply.store(true, Ordering::Release);
            Ok(signed)
        })
    }
}

struct Site {
    node: TestNode,
    binding: PeerBinding,
    config: OnionServerConfig,
    role: Role,
    journal: PathBuf,
}

impl Site {
    fn new(parent: &Path, name: &str, role: Role) -> TestResult<Self> {
        let node = TestNode::new(name)?;
        let config = OnionServerConfig::new(
            parent.join(format!("{name}-onion-state")),
            parent.join(format!("{name}-onion-cache")),
        );
        let locator = OnionServer::provision_identity(&config)?;
        let binding = PeerBinding {
            node: name.into(),
            fingerprint: node.fingerprint()?,
            onion: locator.to_string(),
        };
        Ok(Self {
            node,
            binding,
            config,
            role,
            journal: parent.join(format!("{name}-fleet-journal")),
        })
    }

    fn profile(&self) -> TestResult<ConnectionProfile> {
        self.profile_at(&self.binding.onion)
    }

    fn profile_at(&self, onion: &str) -> TestResult<ConnectionProfile> {
        let key = self
            .node
            .local
            .identity
            .public_key
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        Ok(ConnectionProfile::from_json(
            &serde_json::json!({
                "version": 1,
                "label": &self.binding.node,
                "server_node_id": &self.binding.node,
                "server_public_key_hex": key,
                "onion": onion,
            })
            .to_string(),
        )?)
    }

    fn pinned(&self, surrender: Option<SurrenderVerifier>) -> AllowedSite {
        AllowedSite {
            binding: self.binding.clone(),
            identity: self.node.local.identity.clone(),
            role: self.role,
            surrender,
        }
    }
}

struct AllowedSite {
    binding: PeerBinding,
    identity: NodeIdentity,
    role: Role,
    surrender: Option<SurrenderVerifier>,
}

struct ProvisionedTrust {
    owner: Member,
    enabled: AtomicBool,
    sites: [AllowedSite; 4],
}

impl FleetTrust for ProvisionedTrust {
    fn current_owner(&self, witness: &OwnerProcessChannelBinding) -> Option<Member> {
        (!witness.is_dialer()
            && witness.is_live()
            && witness.peer().node_id.as_str() == self.owner.node
            && witness.verified_peer_key_fingerprint() == Some(self.owner.fingerprint)
            && self.owner_is_current(&self.owner))
        .then(|| self.owner.clone())
    }

    fn owner_is_current(&self, member: &Member) -> bool {
        member == &self.owner && self.enabled.load(Ordering::Acquire)
    }

    fn member_is_current(&self, member: &Member) -> bool {
        self.owner_is_current(member)
    }

    fn command_owner(&self, origin: &harw_protocol::fleet_process::C1Origin) -> Option<Member> {
        (self.owner_is_current(&self.owner)
            && origin.tenant.as_str() == self.owner.tenant
            && origin.device.as_str() == self.owner.device
            && origin.node.as_str() == self.owner.node
            && origin.fingerprint == self.owner.fingerprint)
            .then(|| self.owner.clone())
    }

    fn service(&self, node: &str, fingerprint: [u8; 32], role: Role) -> Option<PeerBinding> {
        self.sites
            .iter()
            .find(|site| {
                site.binding.node == node
                    && site.binding.fingerprint == fingerprint
                    && site.role == role
            })
            .map(|site| site.binding.clone())
    }

    fn service_identity(&self, binding: &PeerBinding, role: Role) -> Option<NodeIdentity> {
        self.sites
            .iter()
            .find(|site| &site.binding == binding && site.role == role)
            .map(|site| site.identity.clone())
    }

    fn worker_epoch(&self, binding: &PeerBinding) -> Option<NonZeroU64> {
        self.service_identity(binding, Role::Worker)
            .map(|_| WORKER_EPOCH)
    }

    fn surrender_verifier(&self, binding: &PeerBinding) -> Option<SurrenderVerifier> {
        self.sites
            .iter()
            .find(|site| &site.binding == binding && site.role == Role::HubCandidate)?
            .surrender
            .clone()
    }
}

struct RunningSite {
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<TestResult>>,
}

impl RunningSite {
    fn fleet(site: &Site, runtime: Arc<FleetRuntime>, verifier: Arc<dyn NodeVerifier>) -> Self {
        let (stop, retire) = oneshot::channel();
        let config = site.config.clone();
        let task = tokio::spawn(async move {
            serve_fleet_onion(runtime, config, verifier, async {
                let _ = retire.await;
            })
            .await
            .map_err(Into::into)
        });
        Self {
            stop: Some(stop),
            task: Some(task),
        }
    }

    fn request_stop(&mut self) {
        if let Some(retire) = self.stop.take() {
            let _ = retire.send(());
        }
    }

    async fn stop(&mut self) -> TestResult {
        self.request_stop();
        let result: TestResult = if let Some(task) = self.task.as_mut() {
            match tokio::time::timeout(SHUTDOWN_BUDGET, &mut *task).await {
                Ok(result) => result.map_err(Into::into).and_then(|result| result),
                Err(error) => {
                    task.abort();
                    let _ = task.await;
                    Err(error.into())
                }
            }
        } else {
            Ok(())
        };
        self.task = None;
        result
    }
}

#[derive(Default)]
struct RunningSites(Mutex<Vec<(String, RunningSite)>>);

impl RunningSites {
    async fn add(&self, name: &str, start: impl FnOnce() -> RunningSite) {
        self.0.lock().await.push((name.into(), start()));
    }

    async fn stop(&self, name: &str) -> TestResult {
        let mut sites = self.0.lock().await;
        let index = sites
            .iter()
            .position(|(label, _)| label == name)
            .ok_or("no running site with this name")?;
        let result = sites[index].1.stop().await;
        sites.remove(index);
        result
    }

    async fn stop_all(&self) -> TestResult {
        let mut sites = std::mem::take(&mut *self.0.lock().await);
        for (_, site) in &mut sites {
            site.request_stop();
        }
        let mut failure = None;
        for (name, mut site) in sites {
            if let Err(error) = site.stop().await
                && failure.is_none()
            {
                failure = Some(format!("stopping {name} failed: {error}"));
            }
        }
        failure.map_or(Ok(()), |error| Err(error.into()))
    }
}

impl Drop for RunningSite {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

async fn wait_for_publication(tor: &OnionClient, label: &str, onion: &str) -> TestResult {
    let locator = onion.parse()?;
    tokio::time::timeout(PUBLICATION_BUDGET, async {
        loop {
            if tor.dial(&locator, Duration::from_secs(15)).await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    })
    .await
    .map_err(|_| format!("Onion publication did not become reachable for {label}").into())
}

fn hub_runtime(
    site: &Site,
    trust: Arc<ProvisionedTrust>,
    tor: Arc<OnionClient>,
    predecessor: Option<HubBinding>,
    signer: Arc<SurrenderKey>,
) -> TestResult<Arc<FleetRuntime>> {
    let store = HubStore::open(&site.journal, FLEET, &site.binding)?;
    Ok(Arc::new(FleetRuntime::hub(
        store,
        FleetDialer::new(site.node.local.clone(), tor),
        trust,
        predecessor,
        signer,
    )?))
}

fn worker_runtime(
    site: &Site,
    trust: Arc<ProvisionedTrust>,
    tor: Arc<OnionClient>,
) -> TestResult<Arc<FleetRuntime>> {
    let store = WorkerStore::open(&site.journal, FLEET, &site.binding)?;
    Ok(Arc::new(FleetRuntime::worker(
        store,
        FleetDialer::new(site.node.local.clone(), tor),
        trust,
    )?))
}

async fn grant(
    dialer: &FleetDialer,
    hub: &Site,
    target: &Site,
    owner: &Member,
    revision: u64,
) -> TestResult<u64> {
    let request = MembershipRequest {
        id: format!("enroll-{}", target.binding.node),
        expected_revision: revision,
        change: MembershipChange::Grant(RoleGrant {
            role: target.role,
            host: owner.clone(),
            endpoint: target.binding.clone(),
            worker_epoch: (target.role == Role::Worker).then_some(WORKER_EPOCH),
        }),
    };
    Ok(dialer
        .call(
            &hub.binding,
            &hub.node.local.identity,
            MEMBERSHIP_PATH,
            &request,
        )
        .await?)
}

fn prepare(
    predecessor: &FleetClient,
    snapshot: &FleetSnapshot,
    from: &Site,
    to: &Site,
    owner: &Member,
    operation: &str,
) -> TestResult<FleetHandover> {
    let local_id = format!("local-{operation}");
    prepare_role(snapshot, from, to, owner, &local_id)?;
    let candidate = predecessor.load_local_candidate(
        snapshot,
        &to.profile()?,
        &to.journal,
        &FleetOperationId::new(&local_id)?,
    )?;
    Ok(predecessor.prepare_handover(candidate, FleetOperationId::new(operation)?)?)
}

fn prepare_role(
    snapshot: &FleetSnapshot,
    from: &Site,
    to: &Site,
    owner: &Member,
    local_id: &str,
) -> TestResult {
    let FleetCoordinator::Active(generation) = snapshot.coordinator() else {
        return Err("predecessor must be active".into());
    };
    let previous = HubBinding {
        endpoint: from.binding.clone(),
        generation,
        revision: snapshot.membership_revision(),
    };
    let mut nonce = [0; 32];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| "fixture preparation nonce unavailable")?;
    HubStore::open(&to.journal, FLEET, &to.binding)?
        .update(|journal| journal.prepare_local(&previous, owner, local_id, nonce))?;
    Ok(())
}

async fn fence_and_surrender(before: &FleetClient, operation: &mut FleetHandover) -> TestResult {
    use FleetHandoverOutcome::{Pending, Surrendered, Unknown};

    assert_eq!(before.handover_outcome(operation.receipt()).await?, Unknown);
    assert_eq!(before.begin_handover(operation).await?, Pending);
    assert_eq!(
        before.snapshot().await?.coordinator(),
        FleetCoordinator::Fencing
    );
    assert_eq!(before.advance_handover(operation).await?, Pending);
    assert_eq!(before.advance_handover(operation).await?, Pending);
    assert_eq!(before.advance_handover(operation).await?, Surrendered);
    assert_eq!(
        before.snapshot().await?.coordinator(),
        FleetCoordinator::Withdrawn
    );
    Ok(())
}

async fn adopt_both(
    successor: &FleetClient,
    operation: &FleetHandover,
    generation: u64,
) -> TestResult {
    let committed = FleetHandoverOutcome::Committed { generation };
    for expected in [0, 1, 2] {
        let snapshot = successor.snapshot().await?;
        assert_eq!(snapshot.coordinator(), FleetCoordinator::Active(generation));
        assert_eq!(snapshot.workers().count(), 2);
        assert_eq!(
            snapshot
                .workers()
                .filter(|worker| worker.adopted_generation == Some(generation))
                .count(),
            expected,
        );
        if expected != 2 {
            assert_eq!(successor.adopt_handover(operation).await?, committed);
        }
    }
    Ok(())
}

#[ignore = "requires live Tor publication and rendezvous for independent test roles and session services"]
#[tokio::test(flavor = "multi_thread")]
async fn public_onion_fleet_recovers_commits_and_moves_back_with_two_workers() -> TestResult {
    let root = tempfile::tempdir()?;
    run_fixture(root.path(), |root, sites| {
        run_scenario(root, sites, ScenarioOptions::default())
    })
    .await
}

fn run_fixture<F>(
    root: &Path,
    start: impl FnOnce(PathBuf, Arc<RunningSites>) -> F,
) -> Pin<Box<dyn Future<Output = TestResult>>>
where
    F: Future<Output = TestResult> + 'static,
{
    let _ = tracing_subscriber::fmt()
        .with_env_filter("harw_session_host::host=warn")
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .try_init();
    let running = Arc::new(RunningSites::default());
    let scenario = Box::pin(start(root.to_path_buf(), running.clone()));
    Box::pin(drive_fixture(running, scenario))
}

async fn drive_fixture(
    running: Arc<RunningSites>,
    scenario: Pin<Box<dyn Future<Output = TestResult>>>,
) -> TestResult {
    let result: TestResult = LocalSet::new()
        .run_until(async {
            let mut scenario = tokio::task::spawn_local(scenario);
            match tokio::time::timeout(SCENARIO_BUDGET, &mut scenario).await {
                Ok(Ok(result)) => result,
                Ok(Err(error)) => Err(error.into()),
                Err(error) => {
                    scenario.abort();
                    let _ = scenario.await;
                    Err(error.into())
                }
            }
        })
        .await;
    let shutdown = running.stop_all().await;
    result.and(shutdown)
}

#[derive(Default)]
struct ScenarioOptions {
    #[cfg(feature = "onion-fleet-process")]
    fixed_process: Option<fixed_process::KernelFixture>,
}

async fn run_scenario(
    root: PathBuf,
    running: Arc<RunningSites>,
    options: ScenarioOptions,
) -> TestResult {
    run_scenario_with_compile(
        root,
        running,
        options,
        #[cfg(feature = "onion-fleet-compile")]
        None,
    )
    .await
}

async fn run_scenario_with_compile(
    root: PathBuf,
    running: Arc<RunningSites>,
    options: ScenarioOptions,
    #[cfg(feature = "onion-fleet-compile")] compile: Option<compile_worker::KernelFixture>,
) -> TestResult {
    #[cfg(not(feature = "onion-fleet-process"))]
    let _ = options;
    let owner = client::PackagedClient::provision(&root, &running).await?;
    let outsider = TestNode::new("other-tenant-device")?;
    let member = Member {
        tenant: "fleet-tenant".into(),
        user: "fixture-owner".into(),
        device: "owner-device".into(),
        node: owner.local.node_id().as_str().into(),
        fingerprint: owner.fingerprint()?,
        issued_revision: 1,
    };
    let a = Site::new(&root, "hub-a", Role::HubCandidate)?;
    let b = Site::new(&root, "hub-b", Role::HubCandidate)?;
    let one = Site::new(&root, "worker-one", Role::Worker)?;
    let two = Site::new(&root, "worker-two", Role::Worker)?;
    #[cfg(feature = "onion-fleet-process")]
    let commands = match &options.fixed_process {
        Some(fixture) => Some(fixture.admit(&member, &one).await?),
        None => None,
    };

    let lose_confirmation = Arc::new(AtomicBool::new(false));
    let a_key = SurrenderKey::new(lose_confirmation.clone())?;
    let b_key = SurrenderKey::new(Arc::new(AtomicBool::new(false)))?;
    let trust = Arc::new(ProvisionedTrust {
        owner: member.clone(),
        enabled: AtomicBool::new(true),
        sites: [
            a.pinned(Some(a_key.verifier()?)),
            b.pinned(Some(b_key.verifier()?)),
            one.pinned(None),
            two.pinned(None),
        ],
    });
    let mut pins = PinnedPeers::new();
    for identity in [
        &owner.local.identity,
        &outsider.local.identity,
        &a.node.local.identity,
        &b.node.local.identity,
        &one.node.local.identity,
        &two.node.local.identity,
    ] {
        pins.pin_identity(identity)?;
    }
    let verifier = Arc::new(TranscriptWrappedVerifier::new(pins));
    let tor = Arc::new(OnionClient::launch(&OnionClientConfig::new(
        root.join("dialer-state"),
        root.join("dialer-cache"),
    ))?);
    let a_start = HubBinding {
        endpoint: a.binding.clone(),
        generation: 1,
        revision: 1,
    };
    HubStore::provision(
        &a.journal,
        HubJournal::genesis(FLEET.into(), a.binding.clone(), member.clone())?,
    )?;
    HubStore::provision(
        &b.journal,
        HubJournal::candidate(FLEET.into(), b.binding.clone())?,
    )?;
    for worker in [&one, &two] {
        WorkerStore::provision(
            &worker.journal,
            WorkerJournal::enrolled(
                FLEET.into(),
                member.tenant.clone(),
                worker.binding.clone(),
                a_start.clone(),
                WORKER_EPOCH,
            )?,
        )?;
    }
    let a_runtime = hub_runtime(&a, trust.clone(), tor.clone(), None, a_key.clone())?;
    let b_runtime = hub_runtime(&b, trust.clone(), tor.clone(), Some(a_start), b_key.clone())?;
    let one_runtime = worker_runtime(&one, trust.clone(), tor.clone())?;
    let two_runtime = worker_runtime(&two, trust.clone(), tor.clone())?;
    #[cfg(feature = "onion-fleet-compile")]
    let compile_runtime = match &compile {
        Some(fixture) => {
            fixture.provision(&member, &one).await?;
            Some(Arc::clone(&one_runtime))
        }
        None => None,
    };
    let enrollment = workload::SessionEnrollment {
        trust: trust.clone(),
        outsider: outsider.local.node_id(),
        verifier: verifier.clone(),
    };
    let first_workload = workload::Workload::publish(
        &root,
        &one,
        &one_runtime,
        enrollment.clone(),
        &running,
        #[cfg(feature = "onion-fleet-process")]
        commands,
    )
    .await?;
    let second_workload = workload::Workload::publish(
        &root,
        &two,
        &two_runtime,
        enrollment,
        &running,
        #[cfg(feature = "onion-fleet-process")]
        None,
    )
    .await?;
    for (site, runtime) in [
        (&a, a_runtime),
        (&b, b_runtime),
        (&one, one_runtime),
        (&two, two_runtime),
    ] {
        running
            .add(&site.binding.node, || {
                RunningSite::fleet(site, runtime, verifier.clone())
            })
            .await;
    }
    let one_session = first_workload
        .session
        .onion_address()
        .ok_or("Worker One session route missing")?;
    let two_session = second_workload
        .session
        .onion_address()
        .ok_or("Worker Two session route missing")?;
    tokio::try_join!(
        wait_for_publication(&tor, &a.binding.node, &a.binding.onion),
        wait_for_publication(&tor, &b.binding.node, &b.binding.onion),
        wait_for_publication(&tor, &one.binding.node, &one.binding.onion),
        wait_for_publication(&tor, &two.binding.node, &two.binding.onion),
        wait_for_publication(&tor, "worker-one sessions", &one_session),
        wait_for_publication(&tor, "worker-two sessions", &two_session),
    )?;
    let dialer = FleetDialer::new(owner.local.clone(), tor.clone());
    let mut revision = 1;
    for site in [&b, &one, &two] {
        revision = grant(&dialer, &a, site, &member, revision).await?;
    }
    assert_eq!(revision, 4);

    let a_profile = a.profile()?;
    let b_profile = b.profile()?;
    let profiles = [
        a_profile.clone(),
        b_profile.clone(),
        first_workload.session.clone(),
        second_workload.session.clone(),
    ];
    owner.enroll(&profiles)?;
    let new_context = || -> TestResult<NodeContext> {
        Ok(NodeContext::new(owner.credentials()?, &profiles)?
            .with_existing_onion_client(tor.clone()))
    };
    let ctx = new_context()?;
    let before = ctx.fleet(&a_profile, Some(FLEET))?;
    let after = ctx.fleet(&b_profile, Some(FLEET))?;
    let snapshot = before.snapshot().await?;
    assert_eq!(snapshot.coordinator(), FleetCoordinator::Active(1));
    assert_eq!(
        snapshot
            .workers()
            .map(|worker| worker.adopted_generation)
            .collect::<Vec<_>>(),
        [Some(1), Some(1)]
    );
    let first_sessions = RemoteHarwness::builder()
        .onion(&ctx, &first_workload.session)
        .connect()
        .await?;
    let first_session = first_sessions
        .create_session(Some("worker-one durable session"))
        .await?;
    let mut second_session = RemoteHarwness::builder()
        .onion(&ctx, &second_workload.session)
        .turn_timeout(Duration::from_secs(30))
        .connect()
        .await?
        .create_session(Some("worker-two durable session"))
        .await?;
    let first_ref = first_session.session_ref();
    let second_ref = second_session.session_ref();
    assert_eq!(first_ref.source().node_id(), Some("worker-one"));
    assert_eq!(second_ref.source().node_id(), Some("worker-two"));
    let other_context = NodeContext::new(outsider.credentials()?, &profiles)?
        .with_existing_onion_client(tor.clone());
    assert!(matches!(
        other_context
            .fleet(&a_profile, Some(FLEET))?
            .snapshot()
            .await,
        Err(FleetError::Denied)
    ));
    let other_tenant = RemoteHarwness::builder()
        .onion(&other_context, &first_workload.session)
        .connect()
        .await?;
    assert!(other_tenant.sessions().await?.is_empty());
    assert!(other_tenant.attach_ref(&first_ref).await.is_err());
    let baseline_answer = "worker-two processed before hub transfer";
    let baseline_work = second_session
        .send("before hub transfer")
        .await
        .map_err(|error| {
            let head = second_workload.head(second_ref.id());
            let answer = second_workload.has_answer(second_ref.id(), baseline_answer);
            std::io::Error::other(format!(
                "Worker Two baseline turn before hub transfer failed: {error}; local transcript head={head:?}, expected answer recorded={answer:?}"
            ))
        })?;
    assert_eq!(baseline_work.text.as_deref(), Some(baseline_answer));

    let worker_one = before.select_worker(&snapshot, &first_workload.worker)?;
    #[cfg(feature = "onion-fleet-compile")]
    let original_compile = match (&compile, compile_runtime) {
        (Some(fixture), Some(runtime)) => {
            let approval = fixture.approve(&member, &runtime).await?;
            Some(
                fixture
                    .submit(&root, &before, &worker_one, &a, &one, &approval)
                    .await?,
            )
        }
        _ => None,
    };
    #[cfg(feature = "onion-fleet-process")]
    let original_process = if options.fixed_process.is_some() {
        Some(fixed_process::run(&before, &worker_one).await?)
    } else {
        None
    };
    let placement = before
        .resolve_hosted_turn(&worker_one, first_session.id())
        .await?;
    let mut turn = before.prepare_hosted_turn(
        &placement,
        FleetOperationId::new("durable-work-during-handover")?,
        workload::HOLD_PROMPT.into(),
        FleetTranscriptHead {
            generation: 0,
            durable: first_workload.head(first_session.id())?,
        },
    )?;
    let turn_receipt = turn.receipt().clone();
    let accepted = FleetTurnOutcome::Accepted { position: 0 };
    assert_eq!(before.submit_hosted_turn(&mut turn).await?, accepted);
    first_workload.parked().await?;
    let mut operation = prepare(&before, &snapshot, &a, &b, &member, "move-to-b")?;
    let saved = root.join("original-handover-receipt.json");
    std::fs::write(&saved, operation.receipt().token()?)?;
    fence_and_surrender(&before, &mut operation).await?;
    assert_eq!(
        before
            .clone()
            .with_current_trust(move |_| !lose_confirmation.load(Ordering::Acquire))
            .advance_handover(&operation)
            .await,
        Err(FleetError::OutcomeUnknown)
    );
    let committed = FleetHandoverOutcome::Committed { generation: 2 };
    drop(before);
    drop(ctx);
    let receipt = FleetHandoverReceipt::parse(&std::fs::read_to_string(&saved)?)?;
    let reopened = new_context()?.fleet(&a_profile, Some(FLEET))?;
    assert_eq!(reopened.handover_outcome(&receipt).await?, committed);
    let answer = format!("worker-one processed {}", workload::HOLD_PROMPT);
    assert!(!first_workload.has_answer(first_session.id(), &answer)?);
    adopt_both(&after, &operation, 2).await?;
    #[cfg(feature = "onion-fleet-compile")]
    if let Some(fixture) = &compile {
        fixture.release()?;
    }
    first_workload
        .release(&first_sessions, first_session.id())
        .await?;
    assert!(first_workload.has_answer(first_session.id(), &answer)?);
    let recovered_context = new_context()?;
    let original_receipts = recovered_context.fleet_receipts();
    assert_eq!(
        original_receipts
            .hosted_turn(&first_workload.session, &turn_receipt)
            .await?,
        accepted,
    );
    assert!(
        original_receipts
            .hosted_turn(&second_workload.session, &turn_receipt)
            .await
            .is_err()
    );
    #[cfg(feature = "onion-fleet-compile")]
    if let (Some(fixture), Some(receipt)) = (&compile, original_compile) {
        let artifact = fixture
            .artifact(&recovered_context, &first_workload.worker, &receipt)
            .await?;
        assert!(matches!(
            original_receipts
                .compile(&second_workload.worker, &receipt)
                .await,
            Err(FleetError::ForeignSource)
        ));
        running.stop(&a.binding.node).await?;
        running.stop(&one.binding.node).await?;
        let restarted = worker_runtime(&one, trust.clone(), tor.clone())?;
        fixture.mount(&restarted).await?;
        running
            .add(&one.binding.node, || {
                RunningSite::fleet(&one, restarted, verifier.clone())
            })
            .await;
        wait_for_publication(&tor, &one.binding.node, &one.binding.onion).await?;
        fixture.reopen(&root, &one, &receipt, artifact).await?;
        trust.enabled.store(false, Ordering::Release);
        assert!(
            original_receipts
                .compile(&first_workload.worker, &receipt)
                .await
                .is_err()
        );
        return Ok(());
    }
    assert!(
        after
            .resolve_hosted_turn(&worker_one, first_session.id())
            .await
            .is_err()
    );
    #[cfg(feature = "onion-fleet-process")]
    if let Some((receipt, final_status)) = original_process {
        let recovered = original_receipts
            .process(&first_workload.session, &receipt)
            .await?;
        assert_eq!(recovered.state, final_status.state);
        assert_eq!(recovered.exit_code, Some(0));
        assert_eq!(recovered.stdout_bytes, final_status.stdout_bytes);
        assert_eq!(recovered.receipt.token(), receipt.token());
        assert_eq!(
            original_receipts
                .process(&second_workload.session, &receipt)
                .await
                .expect_err("C1 receipt must remain bound to the original Worker"),
            FleetError::ForeignSource,
        );
        return Ok(());
    }
    let reopened_worker = RemoteHarwness::builder()
        .onion(&recovered_context, &first_workload.session)
        .connect()
        .await?;
    assert_eq!(
        reopened_worker.attach_ref(&first_ref).await?.session_ref(),
        first_ref
    );
    let more_work = second_session.send("after hub transfer").await?;
    assert_eq!(
        more_work.text.as_deref(),
        Some("worker-two processed after hub transfer")
    );
    assert_eq!(more_work.remote_session(), Some(&second_ref));

    // Reopen the original role from disk with its new canonical predecessor.
    // The restarted publication and role transport retain the same exact pin.
    running.stop(&a.binding.node).await?;
    let current = after.snapshot().await?;
    let a_runtime = hub_runtime(
        &a,
        trust.clone(),
        tor.clone(),
        Some(HubBinding {
            endpoint: b.binding.clone(),
            generation: 2,
            revision: current.membership_revision(),
        }),
        a_key,
    )?;
    running
        .add(&a.binding.node, || {
            RunningSite::fleet(&a, a_runtime, verifier.clone())
        })
        .await;
    wait_for_publication(&tor, &a.binding.node, &a.binding.onion).await?;
    assert_eq!(reopened.handover_outcome(&receipt).await?, committed);
    let mut returning = prepare(&after, &current, &b, &a, &member, "move-back-to-a")?;
    fence_and_surrender(&after, &mut returning).await?;
    assert_eq!(
        after.advance_handover(&returning).await?,
        FleetHandoverOutcome::Committed { generation: 3 }
    );
    adopt_both(&reopened, &returning, 3).await?;
    assert_eq!(reopened.handover_outcome(&receipt).await?, committed);
    assert_eq!(
        after.handover_outcome(returning.receipt()).await?,
        FleetHandoverOutcome::Committed { generation: 3 }
    );

    owner
        .cli_turn(
            &a_profile,
            &first_workload.session,
            &one.binding.onion,
            first_session.id(),
            first_workload.head(first_session.id())?,
        )
        .await?;
    let live_a = reopened.snapshot().await?;
    running.stop(&b.binding.node).await?;
    let b_runtime = hub_runtime(
        &b,
        trust.clone(),
        tor.clone(),
        Some(HubBinding {
            endpoint: a.binding.clone(),
            generation: 3,
            revision: live_a.membership_revision(),
        }),
        b_key,
    )?;
    running
        .add(&b.binding.node, || {
            RunningSite::fleet(&b, b_runtime, verifier)
        })
        .await;
    wait_for_publication(&tor, &b.binding.node, &b.binding.onion).await?;
    let preparation = "packaged-tui-preparation";
    prepare_role(&live_a, &a, &b, &member, preparation)?;
    owner.fleet_config(&a, &b, preparation, [&one, &two])?;
    exercise_packaged_tui(&owner, first_session.id()).await?;
    let final_snapshot = after.snapshot().await?;
    assert_eq!(final_snapshot.coordinator(), FleetCoordinator::Active(4));
    assert_eq!(
        final_snapshot
            .workers()
            .map(|worker| worker.adopted_generation)
            .collect::<Vec<_>>(),
        [Some(4), Some(4)],
    );

    let changed = TestNode::new(owner.local.node_id().as_str())?;
    assert_ne!(changed.fingerprint()?, member.fingerprint);
    let changed_context =
        NodeContext::new(changed.credentials()?, &profiles)?.with_existing_onion_client(tor);
    assert_eq!(
        changed_context
            .fleet(&a_profile, Some(FLEET))?
            .handover_outcome(&receipt)
            .await,
        Err(FleetError::Unavailable)
    );
    trust.enabled.store(false, Ordering::Release);
    assert!(matches!(reopened.snapshot().await, Err(FleetError::Denied)));
    assert_eq!(
        reopened.handover_outcome(&receipt).await,
        Err(FleetError::Denied)
    );
    assert!(
        original_receipts
            .hosted_turn(&first_workload.session, &turn_receipt)
            .await
            .is_err()
    );
    Ok(())
}

async fn exercise_packaged_tui(
    client: &client::PackagedClient,
    session: &harwness_sdk::SessionId,
) -> TestResult {
    let mut tui = client.tui(session, "worker-one")?;
    tui.see("worker-one processed public packaged CLI workload")
        .await?;
    tui.send(b"/fleet\r").await?;
    tui.see("Coordinator hub-a (hub-a)").await?;
    tui.see("active generation 3").await?;
    tui.send(b"h").await?;
    tui.see("Use this device as hub").await?;
    tui.see("Enter Confirm exact operation").await?;
    tui.send(b"\r").await?;
    tui.see("Successor committed generation 4").await?;
    tui.see("all reviewed Workers adopted generation 4").await?;
    tui.detach().await?;

    let mut reopened = client.tui(session, "worker-one")?;
    reopened
        .see("worker-one processed public packaged CLI workload")
        .await?;
    reopened.send(b"/fleet\r").await?;
    reopened.see("Coordinator hub-b (hub-b)").await?;
    reopened.see("active generation 4").await?;
    reopened.send(b"\t").await?;
    reopened.see("Saved receipt 1 of 1").await?;
    reopened.send(b"\r").await?;
    reopened.see("Successor committed generation 4").await?;
    reopened.detach().await?;
    Ok(())
}
