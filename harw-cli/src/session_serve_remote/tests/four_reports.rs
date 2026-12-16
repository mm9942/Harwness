//! Exercise the configured reporter over real, independently pinned loopback
//! links. Only the device creates sessions. The Hub never assigns on report.

use super::*;
use std::fmt::Write as _;
use std::num::NonZeroU64;
use std::sync::{Mutex, atomic::AtomicUsize};

use aws_lc_rs::digest::{SHA256, digest};
use harw_cloud_gateway::{
    owner_direct_link::{ConfiguredOwnerDirectLink, DirectOwnerStatusPlan, OwnerDirectLinks},
    owner_directory::{InitialOwner, OwnerDirectory},
    owner_ingress::{GrantFuture, HubIngressError, HubSessionGrants, HubTransportIngress},
    owner_liveness::HubOwnerRoutes,
    owner_placement_listener::{
        OwnerPlacementProofExchange, OwnerPlacementProofLink, serve_owner_placement_listener,
    },
    owner_process_proof::{DestinationProcessKeyPin, OwnerProcessTrustSet},
    owner_proof_exchange::PinnedOwnerPlacementProofExchange,
    owner_session_grants::ExplicitDirectObserveGrants,
    route_admission::AttachKind,
};
use harw_node_transport::{AuthenticatedPeer, SignerError};
use harw_protocol::{
    PortError,
    session_wire::{
        AttachParams, CreateParams, OwnerObservationStatus, SubmitParams, SubmitResult,
    },
};
use harw_session_remote::{FencedOwnerStatusLink, OwnerStatusDevice, OwnerStatusHubLink};

mod withdrawal;

const INSTANCE: &str = "fixture-owner";

// Only the scheduled reports start new connections between arming this
// signer and the pause. Hold the second handshake while every other call
// still uses the original transcript-wrapped signer.
struct PauseReport {
    signer: Arc<dyn NodeSigner>,
    remaining: AtomicUsize,
    paused: tokio::sync::Notify,
    resume: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
}

impl NodeSigner for PauseReport {
    fn sign<'a>(&'a self, transcript: &'a [u8]) -> SignFuture<'a> {
        let remaining = self
            .remaining
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1));
        if remaining != Ok(1) {
            return self.signer.sign(transcript);
        }
        let resume = self.resume.lock().ok().and_then(|mut slot| slot.take());
        Box::pin(async move {
            let resume = resume.ok_or_else(|| SignerError::new("missing report gate"))?;
            self.paused.notify_one();
            resume
                .await
                .map_err(|_| SignerError::new("report gate closed"))?;
            self.signer.sign(transcript).await
        })
    }
}

struct CountedProof {
    pinned: PinnedOwnerPlacementProofExchange,
    withdrawal: Arc<withdrawal::Withdrawal>,
    opens: AtomicUsize,
}

type ProofResult = Result<Box<dyn OwnerPlacementProofLink>, HubIngressError>;

impl OwnerPlacementProofExchange for CountedProof {
    fn open<'a>(
        &'a self,
        plan: &'a DirectOwnerStatusPlan,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ProofResult> + Send + 'a>> {
        self.opens.fetch_add(1, Ordering::Release);
        Box::pin(async move {
            let link = self.pinned.open(plan).await?;
            Ok(self.withdrawal.intercept(plan, link))
        })
    }
}

// A missing directory row also returns Denied. Verify that the real grant
// resolver itself rejected the unrelated session on the accepted channel.
struct ObservedGrants {
    policy: ExplicitDirectObserveGrants,
    withdrawal: Arc<withdrawal::Withdrawal>,
    blocked: SessionId,
    granted: Arc<AtomicBool>,
    unrelated: SessionId,
    denied: Arc<AtomicBool>,
}

impl HubSessionGrants for ObservedGrants {
    fn resolve<'a>(
        &'a self,
        caller: &'a AuthenticatedPeer,
        session: &'a str,
        kind: AttachKind,
    ) -> GrantFuture<'a> {
        self.policy.resolve(caller, session, kind)
    }

    fn resolve_direct_observe<'a>(
        &'a self,
        caller: &'a AuthenticatedPeer,
        key: [u8; 32],
        session: &'a str,
    ) -> GrantFuture<'a> {
        Box::pin(async move {
            let grant = self
                .policy
                .resolve_direct_observe(caller, key, session)
                .await;
            if grant.is_none() {
                self.withdrawal.record_denial(session);
            }
            if session == self.blocked.as_str() && grant.is_some() {
                self.granted.store(true, Ordering::Release);
            }
            if session == self.unrelated.as_str() && grant.is_none() {
                self.denied.store(true, Ordering::Release);
            }
            grant
        })
    }
}

async fn start_owner(
    config: &RemoteServeConfig,
    owner: &TestNode,
    phone: &TestNode,
    hub: &TestNode,
) -> TestResult<(RemoteIngress, RemotePort)> {
    let mut peers = pinned(&phone.identity)?;
    peers.pin_identity(&hub.identity)?;
    let ingress = start_remote_with_driver(
        config,
        Arc::new(NoopDriver),
        owner.local.clone(),
        Arc::new(TranscriptWrappedVerifier::new(peers)),
        TcpListener::bind("127.0.0.1:0").await?,
    )
    .await?;
    let chat = connect_node(
        NodeEndpoint {
            addr: ingress.addr().ok_or("missing Owner listener")?,
            expected_node: owner.id.clone(),
        },
        &phone.local,
        &TranscriptWrappedVerifier::new(pinned(&owner.identity)?),
        ConnectOptions::new("independent chat"),
    )
    .await?;
    Ok((ingress, RemotePort::new(chat)))
}

async fn status_links(
    device: &OwnerStatusDevice,
    owner: &TestNode,
    owner_addr: SocketAddr,
    hub: &TestNode,
    hub_addr: SocketAddr,
) -> TestResult<(FencedOwnerStatusLink, OwnerStatusHubLink)> {
    let owner_link = device
        .connect_owner(
            NodeEndpoint {
                addr: owner_addr,
                expected_node: owner.id.clone(),
            },
            &TranscriptWrappedVerifier::new(pinned(&owner.identity)?),
            ConnectOptions::new("fenced status"),
        )
        .await?;
    let hub_link = device
        .connect_hub(
            NodeEndpoint {
                addr: hub_addr,
                expected_node: hub.id.clone(),
            },
            &TranscriptWrappedVerifier::new(pinned(&hub.identity)?),
            &Default::default(),
        )
        .await?;
    Ok((owner_link, hub_link))
}

pub(super) async fn exercise(root: &Path) -> TestResult {
    let mut owner = wrapped_node("gateway", 1)?;
    let phone = wrapped_node("phone", 2)?;
    let hub = wrapped_node("hub", 3)?;
    let process = node("proof-process", 31)?;
    let tenant = TenantId::try_from_str("fixture-tenant")?;
    let mut config = RemoteServeConfig::new(root, root, root);
    let phone_key = enroll_hub_phone(&mut config, &phone, &hub, &tenant)?;

    // Persist the actual creator, tenant and session IDs before selecting
    // assignments for the next incarnation of this same host.
    let (first, creator) = start_owner(&config, &owner, &phone, &hub).await?;
    assert_eq!(creator.connection().hello_ack().host_epoch, 1);
    let mut sessions = Vec::new();
    for _ in 0..4 {
        sessions.push(creator.create(CreateParams::default()).await?.session_id);
    }
    drop(creator);
    first.shutdown().await;

    let epoch = NonZeroU64::new(2).ok_or("missing restart epoch")?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let hub_addr = listener.local_addr()?;
    let directory = OwnerDirectory::provision(&root.join("owners"))?;
    let mut pin = format!(
        "loopback_address = \"{hub_addr}\"\nnode_id = \"{}\"\npublic_key_hex = \"{}\"\n\
         owner_epoch = {epoch}\nprocess_public_key_hex = \"{}\"\n",
        hub.id,
        hex_key(&hub.identity),
        hex_key(&process.identity),
    );
    let mut grants = Vec::new();
    let mut first_fence = None;
    for session in &sessions {
        let placement = directory.assign_initial(InitialOwner {
            tenant: tenant.as_str(),
            session_id: session.as_str(),
            node_id: owner.id.as_str(),
            host_instance: INSTANCE,
            owner_epoch: epoch.get(),
        })?;
        writeln!(
            pin,
            "[[report_assignments]]\ntenant = \"{tenant}\"\nsession = \"{session}\"\ngeneration = {}",
            placement.generation,
        )?;
        first_fence.get_or_insert(placement);
        grants.push(serde_json::json!({
            "tenant": tenant, "session": session, "device": "dev-test-1",
            "node": phone.id, "key_fingerprint": phone_key, "membership_revision": 1,
        }));
    }
    let remote = config.remote_dir();
    let pin_file = remote.join("owner-placement-hub.toml");
    let records = harw_session_host::record::RecordStore::new(&remote.join("host"));
    let ahead = pin.replace("owner_epoch = 2", "owner_epoch = 3");
    fixture_key(&pin_file, ahead.as_bytes())?;
    let policy_root = root.join("observe");
    private_dir(&policy_root)?;
    let policy = serde_json::to_vec(&serde_json::json!({
        "schema": "harw.hub.owner-observe-grants", "version": 1,
        "revision": 1, "grants": grants,
    }))?;
    fixture_key(&policy_root.join("owner-observe-grants-v1.json"), &policy)?;
    let policy = ExplicitDirectObserveGrants::open(
        &policy_root,
        NonZeroU64::MIN,
        digest(&SHA256, &policy).as_ref().try_into()?,
        Arc::new(crate::admin::membership::Registry::open(remote)?),
    )?;

    config.direct_owner_placement = true;
    config.direct_owner_status_instance = Some(DirectOwnerStatusInstance(INSTANCE.into()));
    // A bad deployment followed by an automatic retry must leave the
    // prepared incarnation available to the correctly pinned process.
    for _ in 0..2 {
        let refusal = start_owner(&config, &owner, &phone, &hub)
            .await
            .err()
            .ok_or("a future Owner pin started the Gateway")?;
        assert!(refusal.to_string().contains("exceeds the next host epoch"));
        assert_eq!(records.durable_epoch()?, NonZeroU64::MIN);
        for session in &sessions {
            let row = records.load(session)?.ok_or("missing hosted session")?;
            assert_eq!(row.host_epoch, 1);
        }
    }
    // The right target epoch and all four assignments still require the
    // matching process credential. A partial rollout must not consume it.
    let other = node("other-proof-process", 32)?;
    let mismatched = pin.replace(&hex_key(&process.identity), &hex_key(&other.identity));
    std::fs::write(&pin_file, mismatched)?;
    let refusal = start_owner(&config, &owner, &phone, &hub)
        .await
        .err()
        .ok_or("a mismatched process credential started the Gateway")?;
    assert!(
        refusal
            .to_string()
            .contains("credential does not match the process pin")
    );
    assert_eq!(records.durable_epoch()?, NonZeroU64::MIN);
    std::fs::write(&pin_file, pin.as_bytes())?;
    // The pinned Hub ID remains correct in both cases. Neither its key
    // nor the process key may also authenticate an ordinary phone node.
    let peers_path = config
        .remote_dir()
        .join(crate::session_listener::PEERS_FILE);
    let original = std::fs::read_to_string(&peers_path)?;
    for shared in [&hub.identity, &process.identity] {
        let pins = original.replace(&hex_key(&phone.identity), &hex_key(shared));
        std::fs::write(&peers_path, &pins)?;
        let mut changed = config.clone();
        changed.peer_pins_digest = Some(*blake3::hash(pins.as_bytes()).as_bytes());
        let (peers, skipped) = crate::session_listener::parse_peers(&pins);
        assert_eq!((peers.len(), skipped), (2, 0));
        let refusal = start_remote_with_driver(
            &changed,
            Arc::new(NoopDriver),
            owner.local.clone(),
            Arc::new(TranscriptWrappedVerifier::new(peers)),
            TcpListener::bind("127.0.0.1:0").await?,
        )
        .await
        .err()
        .ok_or("a shared proof key started the Gateway")?;
        assert!(refusal.contains("separate from other peer pins"));
        assert_eq!(records.durable_epoch()?, NonZeroU64::MIN);
    }
    std::fs::write(&peers_path, original)?;
    let (resume, held) = tokio::sync::oneshot::channel();
    let pause = Arc::new(PauseReport {
        signer: Arc::clone(&owner.local.signer),
        remaining: AtomicUsize::new(0),
        paused: tokio::sync::Notify::new(),
        resume: Mutex::new(Some(held)),
    });
    owner.local.signer = pause.clone();
    let (mut current, chat) = start_owner(&config, &owner, &phone, &hub).await?;
    assert_eq!(chat.connection().hello_ack().host_epoch, epoch.get());
    let owner_addr = current.addr().ok_or("missing restarted Owner listener")?;
    let unrelated = chat.create(CreateParams::default()).await?.session_id;
    let (ack, frames) = chat
        .attach(AttachParams {
            session_id: unrelated.clone(),
            from: None,
            profile: Default::default(),
            tail_items: 1,
        })
        .await?;

    let enrolled = owner.id.clone();
    let routes = HubOwnerRoutes::new(directory, move |node: &str| {
        (node == enrolled.as_str()).then_some(epoch)
    });
    let (fresh, remaining) = sessions.split_first().ok_or("missing first session")?;
    let blocked = remaining.first().ok_or("missing second session")?;
    let granted = Arc::new(AtomicBool::new(false));
    let denied = Arc::new(AtomicBool::new(false));
    let withdrawal = Arc::new(withdrawal::Withdrawal::new(blocked.clone()));
    let grants = ObservedGrants {
        policy,
        withdrawal: Arc::clone(&withdrawal),
        blocked: blocked.clone(),
        granted: Arc::clone(&granted),
        unrelated: unrelated.clone(),
        denied: Arc::clone(&denied),
    };
    let trust = OwnerProcessTrustSet::new(vec![DestinationProcessKeyPin::new(
        owner.id.as_str(),
        INSTANCE,
        epoch,
        &process.identity.public_key,
        &owner.identity.public_key,
    )?])?;
    let link = ConfiguredOwnerDirectLink::new(owner_addr, owner.identity.clone())?;
    let ingress = Arc::new(
        HubTransportIngress::new(routes, grants)
            .with_owner_process_trust(trust)
            .with_owner_direct_links(OwnerDirectLinks::new(vec![link])?),
    );
    let mut peers = pinned(&phone.identity)?;
    peers.pin_identity(&owner.identity)?;
    let server = NodeTransportServer::new(
        hub.local.clone(),
        Arc::new(TranscriptWrappedVerifier::new(peers)),
        ServerOptions::default(),
    )?;
    let proof = Arc::new(CountedProof {
        pinned: PinnedOwnerPlacementProofExchange::new(hub.local.clone()),
        withdrawal: Arc::clone(&withdrawal),
        opens: AtomicUsize::new(0),
    });
    let exchange = Arc::clone(&proof);
    let (stop, shutdown) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        serve_owner_placement_listener(&server, listener, ingress, Some(exchange), async {
            let _ = shutdown.await;
        })
        .await
    });

    let device = OwnerStatusDevice::from_enrolled_node(&phone.local)?;
    {
        // The policy and directory are already valid. No report has run.
        let (mut direct, mut status) =
            status_links(&device, &owner, owner_addr, &hub, hub_addr).await?;
        let reserved = direct.reserve(fresh.clone()).await?;
        assert!(matches!(
            reserved.read(&mut status).await,
            Err(PortError::Denied(_))
        ));
    }
    assert_eq!(proof.opens.load(Ordering::Acquire), 0);
    let first_round = tokio::time::Instant::now() + Duration::from_secs(10);
    pause.remaining.store(2, Ordering::Release);
    current.start_owner_reporter();
    let partial = async {
        pause.paused.notified().await;
        // First prove that the Hub has a fresh report from this exact node
        // while the second assignment is still waiting for its handshake.
        let (mut direct, mut status) =
            status_links(&device, &owner, owner_addr, &hub, hub_addr).await?;
        let reserved = direct.reserve(fresh.clone()).await?;
        assert_eq!(
            reserved.read(&mut status).await?,
            OwnerObservationStatus::Idle
        );
        let opens = proof.opens.load(Ordering::Acquire);
        assert_eq!(opens, 1);

        // The same authenticated pair has an exact grant for session two.
        // Session one's report cannot authorize opening a proof for it.
        assert!(!granted.load(Ordering::Acquire));
        let reserved = direct.reserve(blocked.clone()).await?;
        assert!(matches!(
            reserved.read(&mut status).await,
            Err(PortError::Denied(_))
        ));
        assert!(granted.load(Ordering::Acquire));
        assert_eq!(proof.opens.load(Ordering::Acquire), opens);
        resume
            .send(())
            .map_err(|_| "second report already abandoned")?;
        TestResult::Ok(())
    };
    tokio::time::timeout_at(first_round, Box::pin(partial)).await??;
    // Give the remaining reports the rest of the original ten seconds.
    tokio::time::sleep_until(first_round).await;
    {
        let (mut direct, mut status) =
            status_links(&device, &owner, owner_addr, &hub, hub_addr).await?;
        for session in remaining {
            let reserved = direct.reserve(session.clone()).await?;
            assert_eq!(
                reserved.read(&mut status).await?,
                OwnerObservationStatus::Idle
            );
        }
        let reserved = direct.reserve(unrelated.clone()).await?;
        assert!(matches!(
            reserved.read(&mut status).await,
            Err(PortError::Denied(_))
        ));
        assert!(
            denied.load(Ordering::Acquire),
            "the Hub must deny the exact session"
        );
        assert_eq!(proof.opens.load(Ordering::Acquire), sessions.len());
    }

    // The second session just returned Idle. Withdraw only the Observe
    // policy during its next proof, then try a fresh pair of status links.
    let (direct, status) = status_links(&device, &owner, owner_addr, &hub, hub_addr).await?;
    Box::pin(withdrawal.exercise(&policy_root, direct, status, &chat, &unrelated)).await?;
    assert_eq!(proof.opens.load(Ordering::Acquire), sessions.len() + 1);
    {
        let (mut direct, mut status) =
            status_links(&device, &owner, owner_addr, &hub, hub_addr).await?;
        let reserved = direct.reserve(blocked.clone()).await?;
        assert!(matches!(
            reserved.read(&mut status).await,
            Err(PortError::Denied(_))
        ));
        assert!(
            withdrawal.take_denial(),
            "fresh links must not restore Observe"
        );
        assert_eq!(proof.opens.load(Ordering::Acquire), sessions.len() + 1);
    }

    let _ = stop.send(());
    task.await??;
    // The original chat connection and attachment outlive the Hub.
    assert!(matches!(
        chat.submit(SubmitParams {
            session_id: unrelated,
            text: "hello".into(),
            expect_head: ack.head,
            client_msg_id: "after-owner-hub-shutdown".into(),
            force: false,
            images: Vec::new(),
            files: Vec::new(),
            rewind_before: None,
        })
        .await?,
        SubmitResult::Accepted { .. }
    ));
    drop(frames);
    drop(chat);
    current.shutdown().await;

    // An ordinary restart with the old process pin can still attach the
    // original chat. It must not publish the prior Hub assignments.
    let (restarted, chat) = start_owner(&config, &owner, &phone, &hub).await?;
    assert_eq!(chat.connection().hello_ack().host_epoch, 3);
    assert!(restarted.pending_owner_reporter.is_none());
    let (_, frames) = chat
        .attach(AttachParams {
            session_id: sessions.first().ok_or("missing hosted session")?.clone(),
            from: None,
            profile: Default::default(),
            tail_items: 1,
        })
        .await?;
    drop(frames);
    drop(chat);
    restarted.shutdown().await;

    // Fence just one of the original sessions for the next actual host.
    // No other scheduled report can observe the withdrawal for this one.
    let directory = OwnerDirectory::open(&root.join("owners"))?;
    let previous = first_fence.ok_or("missing original assignment")?;
    assert_eq!(previous.session_id, fresh.as_str());
    let next = directory.refresh_same_node(&previous, INSTANCE, 4)?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let next_pin = format!(
        "loopback_address = \"{}\"\nnode_id = \"{}\"\npublic_key_hex = \"{}\"\n\
         owner_epoch = {}\nprocess_public_key_hex = \"{}\"\n\
         [[report_assignments]]\ntenant = \"{}\"\nsession = \"{}\"\ngeneration = {}\n",
        listener.local_addr()?,
        hub.id,
        hex_key(&hub.identity),
        next.owner_epoch,
        hex_key(&process.identity),
        next.tenant,
        next.session_id,
        next.generation,
    );
    std::fs::write(&pin_file, next_pin)?;
    let (mut current, chat) = start_owner(&config, &owner, &phone, &hub).await?;
    assert_eq!(chat.connection().hello_ack().host_epoch, next.owner_epoch);
    let transport = NodeTransportServer::new(
        hub.local.clone(),
        Arc::new(TranscriptWrappedVerifier::new(pinned(&owner.identity)?)),
        ServerOptions::default(),
    )?;
    Box::pin(withdraw_hub_pin_before_report_post(
        &mut current,
        &pause,
        &pin_file,
        listener,
        transport,
        &owner.id,
    ))
    .await?;
    assert!(
        chat.list()
            .await?
            .iter()
            .any(|row| row.session_id == *fresh)
    );
    drop(chat);
    current.shutdown().await;
    Ok(())
}

async fn withdraw_hub_pin_before_report_post(
    ingress: &mut RemoteIngress,
    pause: &PauseReport,
    pin_file: &Path,
    listener: TcpListener,
    hub: NodeTransportServer,
    owner: &NodeId,
) -> TestResult {
    use tokio::io::AsyncReadExt as _;

    let withdrawn = ingress
        .pending_owner_reporter
        .as_ref()
        .ok_or("missing configured reporter")?
        .fixture_pin_withdrawal();
    let (resume, held) = tokio::sync::oneshot::channel();
    *pause.resume.lock().map_err(|_| "report gate poisoned")? = Some(held);
    pause.remaining.store(1, Ordering::Release);
    let withheld = pin_file.with_extension("withheld");
    let withdraw = async {
        // The real reporter passed local validation and the client verified
        // the pinned Hub's hello. Only the Owner's signature is held.
        pause.paused.notified().await;
        assert!(!withdrawn());
        std::fs::rename(pin_file, &withheld)?;
        resume.send(()).map_err(|_| "report handshake abandoned")?;
        TestResult::Ok(())
    };
    let receive = async {
        let (tcp, _) = listener.accept().await?;
        let (peer, mut tls) = hub.accept(tcp).await?;
        assert_eq!(&peer.node_id, owner);
        // Dropping the authenticated client can close TLS without close_notify.
        // Even a single HTTP byte is a failure. The separate latch assertion
        // below proves that a transport error cannot pass as a refusal.
        match tls.read(&mut [0u8; 1]).await {
            Ok(0) => {}
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => {}
            Err(error) => return Err(error.into()),
            Ok(_) => return Err("Owner sent HTTP data after Hub pin withdrawal".into()),
        }
        TestResult::Ok(())
    };
    // Bound the entire exchange before a second ten-second tick can run.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    ingress.start_owner_reporter();
    tokio::time::timeout_at(deadline, async { tokio::try_join!(withdraw, receive) }).await??;
    std::fs::rename(&withheld, pin_file)?;
    assert!(withdrawn(), "the pre-POST check did not revoke the Hub pin");
    assert!(!ingress.task.is_finished());
    Ok(())
}
