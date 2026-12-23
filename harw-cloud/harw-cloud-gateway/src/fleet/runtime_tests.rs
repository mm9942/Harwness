use std::fs;
use std::future::Future;
use std::io;
use std::os::fd::BorrowedFd;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use harw_node_transport::full_body;
use harw_onion::rotation::LocatorGeneration;
use harw_onion::{
    OnionLocator, OnionServerConfig, ProtectedOnionNetworkOwner, ProtectedOnionRole,
    RelaySocketProtector,
};
use harw_protocol::onion_rollover::{RouteVersion, VERSION, fleet_hub_scope};

use super::*;
use crate::owner_placement::tests::node;

const PAIRED: &str = "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion";
const MOVED: &str = "aibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibejsqd.onion";

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "harw-fleet-runtime-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir(&root).unwrap();
        Self(root)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Offline;

impl RelaySocketProtector for Offline {
    fn protect(&self, _: BorrowedFd<'_>) -> io::Result<()> {
        Err(io::ErrorKind::PermissionDenied.into())
    }
}

/// Pins one Hub and keeps every default of an address change.
struct Pinned {
    hub: PeerBinding,
    identity: NodeIdentity,
    checks: AtomicUsize,
}

impl FleetTrust for Pinned {
    /// The dialer asks for this before any other step of a call.
    fn role_is_current(&self) -> bool {
        self.checks.fetch_add(1, Ordering::SeqCst);
        true
    }

    fn current_owner(&self, _: &OwnerProcessChannelBinding) -> Option<Member> {
        None
    }

    fn owner_is_current(&self, _: &Member) -> bool {
        false
    }

    fn member_is_current(&self, _: &Member) -> bool {
        false
    }

    fn service(&self, node: &str, fingerprint: [u8; 32], role: Role) -> Option<PeerBinding> {
        (role == Role::HubCandidate
            && node == self.hub.node
            && fingerprint == self.hub.fingerprint)
            .then(|| self.hub.clone())
    }

    fn service_identity(&self, binding: &PeerBinding, role: Role) -> Option<NodeIdentity> {
        (role == Role::HubCandidate && binding == &self.hub).then(|| self.identity.clone())
    }

    fn worker_epoch(&self, _: &PeerBinding) -> Option<NonZeroU64> {
        None
    }

    fn surrender_verifier(&self, _: &PeerBinding) -> Option<SurrenderVerifier> {
        None
    }
}

/// The same pins with retained address state for the Hub.
struct Rotating {
    pinned: Pinned,
    endpoint: Option<PeerBinding>,
    reply: HubAddressReply,
}

impl FleetTrust for Rotating {
    fn role_is_current(&self) -> bool {
        self.pinned.role_is_current()
    }

    fn current_owner(&self, channel: &OwnerProcessChannelBinding) -> Option<Member> {
        self.pinned.current_owner(channel)
    }

    fn owner_is_current(&self, member: &Member) -> bool {
        self.pinned.owner_is_current(member)
    }

    fn member_is_current(&self, member: &Member) -> bool {
        self.pinned.member_is_current(member)
    }

    fn service(&self, node: &str, fingerprint: [u8; 32], role: Role) -> Option<PeerBinding> {
        self.pinned.service(node, fingerprint, role)
    }

    fn service_identity(&self, binding: &PeerBinding, role: Role) -> Option<NodeIdentity> {
        self.pinned.service_identity(binding, role)
    }

    fn worker_epoch(&self, binding: &PeerBinding) -> Option<NonZeroU64> {
        self.pinned.worker_epoch(binding)
    }

    fn surrender_verifier(&self, binding: &PeerBinding) -> Option<SurrenderVerifier> {
        self.pinned.surrender_verifier(binding)
    }

    fn dial_endpoint(&self, _: &PeerBinding) -> Option<PeerBinding> {
        self.endpoint.clone()
    }

    fn address_change<'a>(
        &'a self,
        _: &'a PeerBinding,
        _: HubAddressRequest,
        _: &'a FleetDialer,
    ) -> Pin<Box<dyn Future<Output = Result<HubAddressReply>> + Send + 'a>> {
        let reply = self.reply;
        Box::pin(async move { Ok(reply) })
    }
}

/// A Worker runtime whose protected role was never launched, so every dial
/// ends before the network.
struct Fixture<T> {
    runtime: FleetRuntime,
    trust: Arc<T>,
    hub: PeerBinding,
    identity: NodeIdentity,
    _role: ProtectedOnionRole,
    _network: ProtectedOnionNetworkOwner,
    _scratch: Scratch,
}

fn binding(identity: &NodeIdentity, port: u16) -> PeerBinding {
    PeerBinding {
        node: identity.node_id.as_str().into(),
        fingerprint: node_key_fingerprint(&identity.public_key).unwrap(),
        onion: format!("{PAIRED}:{port}"),
    }
}

fn mount<T: FleetTrust>(select: impl FnOnce(Pinned) -> T) -> Fixture<T> {
    let worker = node("worker", 1).unwrap();
    let identity = node("hub", 2).unwrap().identity;
    let local = binding(&worker.identity, 443);
    let hub = binding(&identity, 8443);
    let trust = Arc::new(select(Pinned {
        hub: hub.clone(),
        identity: identity.clone(),
        checks: AtomicUsize::new(0),
    }));
    let mut config = OnionServerConfig::new("/unused/state", "/unused/cache");
    config.expected_locator = Some(canonical_locator(&local).unwrap());
    let (network_owner, network) =
        ProtectedOnionNetworkOwner::new(NonZeroU64::MIN, Arc::new(Offline));
    let role = ProtectedOnionRole::new(config, network).unwrap();
    let scratch = Scratch::new();
    let store = WorkerStore::provision(
        &scratch.0.join("worker"),
        WorkerJournal::enrolled(
            "fleet".into(),
            "tenant".into(),
            local,
            HubBinding {
                endpoint: hub.clone(),
                generation: 1,
                revision: 1,
            },
            NonZeroU64::MIN,
        )
        .unwrap(),
    )
    .unwrap();
    let dialer = FleetDialer::for_protected_role(worker, role.outbound());
    let runtime = FleetRuntime::worker(store, dialer, trust.clone()).unwrap();
    Fixture {
        runtime,
        trust,
        hub,
        identity,
        _role: role,
        _network: network_owner,
        _scratch: scratch,
    }
}

fn hub_reply(active_generation: u64) -> HubAddressReply {
    HubAddressReply {
        lineage: [7; 32],
        active_generation,
        high_water: 2,
        staged_checkpoint: None,
    }
}

/// `route` turns the paired Hub binding into the retained endpoint.
fn rotating(route: impl FnOnce(PeerBinding) -> Option<PeerBinding>) -> Fixture<Rotating> {
    mount(|pinned| Rotating {
        endpoint: route(pinned.hub.clone()),
        pinned,
        reply: hub_reply(2),
    })
}

#[test]
fn a_gated_publication_answers_only_the_rollover_probe() {
    assert_ne!(ADDRESS_PROBE_PATH, PROBE_PATH);
    assert!(answers(ADDRESS_PROBE_PATH, false));
    assert!(answers(ADDRESS_PROBE_PATH, true));
    for path in [
        STATUS_PATH,
        ADVANCE_PATH,
        PROBE_PATH,
        ASSIGNMENT_PATH,
        HUB_ADDRESS_PATH,
        PROCESS_RESERVE_PATH,
        COMPILE_START_PATH,
        HOSTED_TURN_RESERVE_PATH,
    ] {
        assert!(!answers(path, false), "{path}");
        assert!(answers(path, true), "{path}");
    }
}

#[tokio::test]
async fn default_trust_keeps_the_paired_address_and_refuses_every_change() {
    let fixture = mount(|pinned| pinned);
    let local = fixture.runtime.local();
    let paired = canonical_locator(local).unwrap();
    let moved: OnionLocator = format!("{MOVED}:443").parse().unwrap();
    let later = LocatorGeneration::FIRST.next().unwrap();
    assert!(
        fixture
            .trust
            .serves_address(local, LocatorGeneration::FIRST, &paired)
    );
    assert!(!fixture.trust.serves_address(local, later, &moved));
    assert_eq!(
        fixture.trust.dial_endpoint(&fixture.hub),
        Some(fixture.hub.clone())
    );

    let challenge = CandidateChallenge {
        version: VERSION,
        scope: fleet_hub_scope("fleet", "hub", [2; 32], "authority", 1).unwrap(),
        candidate: RouteVersion {
            generation: 2,
            locator: moved.to_string(),
        },
        offer_digest: [3; 32],
        rotation_id: [4; 16],
        probe_nonce: [5; 32],
        staged_checkpoint: [6; 32],
        challenge: [7; 32],
    };
    assert!(matches!(
        fixture
            .trust
            .address_probe(&fixture.hub, challenge, later, &moved),
        Err(FleetError::Denied)
    ));
    assert_eq!(
        fixture
            .runtime
            .change_address(&fixture.hub, HubAddressRequest::State)
            .await,
        Err(FleetError::Denied)
    );
}

#[tokio::test]
async fn unusable_address_state_is_unavailable_without_a_dial() {
    let fixture = rotating(|_| None);
    assert_eq!(
        fixture
            .runtime
            .dial_target(&fixture.hub, Role::HubCandidate)
            .await,
        Err(FleetError::Unavailable)
    );
    assert_eq!(
        fixture
            .runtime
            .call::<_, ()>(&fixture.hub, Role::HubCandidate, FENCE_PATH, &())
            .await,
        Err(FleetError::Unavailable)
    );
    assert_eq!(fixture.trust.pinned.checks.load(Ordering::SeqCst), 0);

    // The same call with a usable address does reach the dialer.
    let usable = mount(|pinned| pinned);
    assert_eq!(
        usable
            .runtime
            .call::<_, ()>(&usable.hub, Role::HubCandidate, FENCE_PATH, &())
            .await,
        Err(FleetError::Unavailable)
    );
    assert!(usable.trust.checks.load(Ordering::SeqCst) > 0);
}

#[tokio::test]
async fn only_the_locator_of_a_dialled_peer_can_change() {
    let moved = |hub: PeerBinding| PeerBinding {
        onion: format!("{MOVED}:8443"),
        ..hub
    };
    let fixture = rotating(|hub| Some(moved(hub)));
    assert_eq!(
        fixture
            .runtime
            .dial_target(&fixture.hub, Role::HubCandidate)
            .await,
        Ok((fixture.identity.clone(), moved(fixture.hub.clone())))
    );
    // The new address is no identity, and neither is another role.
    for (target, role) in [
        (moved(fixture.hub.clone()), Role::HubCandidate),
        (fixture.hub.clone(), Role::Worker),
    ] {
        assert_eq!(
            fixture.runtime.dial_target(&target, role).await,
            Err(FleetError::Denied)
        );
    }

    let other_node = rotating(|hub| {
        Some(PeerBinding {
            node: "other".into(),
            ..hub
        })
    });
    let other_key = rotating(|hub| {
        Some(PeerBinding {
            fingerprint: [9; 32],
            ..hub
        })
    });
    for fixture in [other_node, other_key] {
        assert_eq!(
            fixture
                .runtime
                .dial_target(&fixture.hub, Role::HubCandidate)
                .await,
            Err(FleetError::Denied)
        );
    }
}

#[tokio::test]
async fn an_unusable_answer_to_an_address_step_is_uncertain_and_not_a_denial() {
    // Generation 0 is impossible, and 3 is above the high-water mark.
    for (reply, expected) in [
        (hub_reply(2), Ok(hub_reply(2))),
        (hub_reply(0), Err(FleetError::Unavailable)),
        (hub_reply(3), Err(FleetError::Unavailable)),
    ] {
        let fixture = mount(|pinned| Rotating {
            endpoint: None,
            pinned,
            reply,
        });
        assert_eq!(
            fixture
                .runtime
                .change_address(&fixture.hub, HubAddressRequest::State)
                .await,
            expected
        );
    }
}

#[tokio::test]
async fn an_oversized_address_step_is_refused_before_it_is_parsed() {
    let body = full_body(vec![b' '; MAX_ROLLOVER_STATE + 1]);
    assert!(matches!(
        decode::<HubAddressRequest, _>(body, MAX_ROLLOVER_STATE).await,
        Err(FleetError::Capacity)
    ));
}
