//! Public Fleet SDK against four independently pinned real Onion services.
//! Run the ignored test only where the embedded Tor clients can publish and dial.

#![cfg(all(target_os = "linux", feature = "onion-fleet"))]

use std::num::{NonZeroU32, NonZeroU64};
use std::path::{Path, PathBuf};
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
use harw_onion::{OnionClient, OnionClientConfig, OnionError, OnionServer, OnionServerConfig};
use harwness_sdk::fleet::{
    FleetClient, FleetCoordinator, FleetError, FleetHandover, FleetHandoverOutcome,
    FleetHandoverReceipt, FleetOperationId, FleetSnapshot,
};
use harwness_sdk::prelude::BoxFuture;
use harwness_sdk::{ConnectionProfile, NodeContext, NodeCredentials, SigningError};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const FLEET: &str = "public-onion-fleet";
const WORKER_EPOCH: NonZeroU64 = NonZeroU64::MIN;
const PUBLICATION_BUDGET: Duration = Duration::from_secs(360);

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
                "onion": &self.binding.onion,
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
    task: Option<JoinHandle<Result<(), OnionError>>>,
}

impl RunningSite {
    fn fleet(site: &Site, runtime: FleetRuntime, verifier: Arc<dyn NodeVerifier>) -> Self {
        let (stop, retire) = oneshot::channel();
        let runtime = Arc::new(runtime);
        let config = site.config.clone();
        let task = tokio::spawn(async move {
            serve_fleet_onion(runtime, config, verifier, async {
                let _ = retire.await;
            })
            .await
        });
        Self {
            stop: Some(stop),
            task: Some(task),
        }
    }

    async fn stop(mut self) -> TestResult {
        if let Some(retire) = self.stop.take() {
            let _ = retire.send(());
        }
        if let Some(task) = self.task.take() {
            task.await??;
        }
        Ok(())
    }
}

impl Drop for RunningSite {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

async fn wait_for_publication(tor: &OnionClient, site: &Site) -> TestResult {
    let locator = site.binding.onion.parse()?;
    tokio::time::timeout(PUBLICATION_BUDGET, async {
        loop {
            if tor.dial(&locator, Duration::from_secs(15)).await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    })
    .await
    .map_err(|_| {
        format!(
            "Onion publication did not become reachable for {}",
            site.binding.node
        )
        .into()
    })
}

fn hub_runtime(
    site: &Site,
    trust: Arc<ProvisionedTrust>,
    tor: Arc<OnionClient>,
    predecessor: Option<HubBinding>,
    signer: Arc<SurrenderKey>,
) -> TestResult<FleetRuntime> {
    let store = HubStore::open(&site.journal, FLEET, &site.binding)?;
    Ok(FleetRuntime::hub(
        store,
        FleetDialer::new(site.node.local.clone(), tor),
        trust,
        predecessor,
        signer,
    )?)
}

fn worker_runtime(
    site: &Site,
    trust: Arc<ProvisionedTrust>,
    tor: Arc<OnionClient>,
) -> TestResult<FleetRuntime> {
    let store = WorkerStore::open(&site.journal, FLEET, &site.binding)?;
    Ok(FleetRuntime::worker(
        store,
        FleetDialer::new(site.node.local.clone(), tor),
        trust,
    )?)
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
    let FleetCoordinator::Active(generation) = snapshot.coordinator() else {
        return Err("predecessor must be active".into());
    };
    let previous = HubBinding {
        endpoint: from.binding.clone(),
        generation,
        revision: snapshot.membership_revision(),
    };
    let local_id = format!("local-{operation}");
    let mut nonce = [0; 32];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| "fixture preparation nonce unavailable")?;
    HubStore::open(&to.journal, FLEET, &to.binding)?
        .update(|journal| journal.prepare_local(&previous, owner, &local_id, nonce))?;
    let candidate = predecessor.load_local_candidate(
        snapshot,
        &to.profile()?,
        &to.journal,
        &FleetOperationId::new(&local_id)?,
    )?;
    Ok(predecessor.prepare_handover(candidate, FleetOperationId::new(operation)?)?)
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

#[ignore = "requires live Tor publication and rendezvous for four private test identities"]
#[tokio::test(flavor = "multi_thread")]
async fn public_onion_fleet_recovers_commits_and_moves_back_with_two_workers() -> TestResult {
    let root = tempfile::tempdir()?;
    let owner = TestNode::new("fleet-owner")?;
    let member = Member {
        tenant: "fleet-tenant".into(),
        user: "fixture-owner".into(),
        device: "owner-device".into(),
        node: owner.local.node_id().as_str().into(),
        fingerprint: owner.fingerprint()?,
        issued_revision: 1,
    };
    let a = Site::new(root.path(), "hub-a", Role::HubCandidate)?;
    let b = Site::new(root.path(), "hub-b", Role::HubCandidate)?;
    let one = Site::new(root.path(), "worker-one", Role::Worker)?;
    let two = Site::new(root.path(), "worker-two", Role::Worker)?;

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
        &a.node.local.identity,
        &b.node.local.identity,
        &one.node.local.identity,
        &two.node.local.identity,
    ] {
        pins.pin_identity(identity)?;
    }
    let verifier = Arc::new(TranscriptWrappedVerifier::new(pins));
    let tor = Arc::new(OnionClient::launch(&OnionClientConfig::new(
        root.path().join("dialer-state"),
        root.path().join("dialer-cache"),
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
    let a_running = RunningSite::fleet(
        &a,
        hub_runtime(&a, trust.clone(), tor.clone(), None, a_key.clone())?,
        verifier.clone(),
    );
    let b_running = RunningSite::fleet(
        &b,
        hub_runtime(&b, trust.clone(), tor.clone(), Some(a_start), b_key)?,
        verifier.clone(),
    );
    let one_running = RunningSite::fleet(
        &one,
        worker_runtime(&one, trust.clone(), tor.clone())?,
        verifier.clone(),
    );
    let two_running = RunningSite::fleet(
        &two,
        worker_runtime(&two, trust.clone(), tor.clone())?,
        verifier.clone(),
    );
    tokio::try_join!(
        wait_for_publication(&tor, &a),
        wait_for_publication(&tor, &b),
        wait_for_publication(&tor, &one),
        wait_for_publication(&tor, &two),
    )?;
    let dialer = FleetDialer::new(owner.local.clone(), tor.clone());
    let mut revision = 1;
    for site in [&b, &one, &two] {
        revision = grant(&dialer, &a, site, &member, revision).await?;
    }
    assert_eq!(revision, 4);

    let a_profile = a.profile()?;
    let b_profile = b.profile()?;
    let profiles = [a_profile.clone(), b_profile.clone()];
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
    let mut operation = prepare(&before, &snapshot, &a, &b, &member, "move-to-b")?;
    let saved = root.path().join("original-handover-receipt.json");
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
    adopt_both(&after, &operation, 2).await?;

    // Reopen the original role from disk with its new canonical predecessor.
    // The restarted publication and role transport retain the same exact pin.
    a_running.stop().await?;
    let current = after.snapshot().await?;
    let a_return = RunningSite::fleet(
        &a,
        hub_runtime(
            &a,
            trust.clone(),
            tor.clone(),
            Some(HubBinding {
                endpoint: b.binding.clone(),
                generation: 2,
                revision: current.membership_revision(),
            }),
            a_key,
        )?,
        verifier,
    );
    wait_for_publication(&tor, &a).await?;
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

    trust.enabled.store(false, Ordering::Release);
    assert!(matches!(reopened.snapshot().await, Err(FleetError::Denied)));
    assert_eq!(
        reopened.handover_outcome(&receipt).await,
        Err(FleetError::Denied)
    );
    tokio::try_join!(
        a_return.stop(),
        b_running.stop(),
        one_running.stop(),
        two_running.stop()
    )?;
    Ok(())
}
