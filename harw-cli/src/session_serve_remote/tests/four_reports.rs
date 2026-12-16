//! Exercise the configured reporter over real, independently pinned loopback
//! links. Only the device creates sessions. The Hub never assigns on report.

use super::*;
use std::fmt::Write as _;
use std::num::NonZeroU64;

use aws_lc_rs::digest::{SHA256, digest};
use harw_cloud_gateway::{
    owner_direct_link::{ConfiguredOwnerDirectLink, OwnerDirectLinks},
    owner_directory::{InitialOwner, OwnerDirectory},
    owner_ingress::{GrantFuture, HubSessionGrants, HubTransportIngress},
    owner_liveness::HubOwnerRoutes,
    owner_placement_listener::serve_owner_placement_listener,
    owner_process_proof::{DestinationProcessKeyPin, OwnerProcessTrustSet},
    owner_proof_exchange::PinnedOwnerPlacementProofExchange,
    owner_session_grants::ExplicitDirectObserveGrants,
    route_admission::AttachKind,
};
use harw_node_transport::AuthenticatedPeer;
use harw_protocol::{
    PortError,
    session_wire::{
        AttachParams, CreateParams, OwnerObservationStatus, SubmitParams, SubmitResult,
    },
};
use harw_session_remote::{FencedOwnerStatusLink, OwnerStatusDevice, OwnerStatusHubLink};

const INSTANCE: &str = "fixture-owner";

// A missing directory row also returns Denied. Verify that the real grant
// resolver itself rejected the unrelated session on the accepted channel.
struct ObservedGrants {
    policy: ExplicitDirectObserveGrants,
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
    let owner = wrapped_node("gateway", 1)?;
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
    std::fs::write(&pin_file, pin.as_bytes())?;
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
    let denied = Arc::new(AtomicBool::new(false));
    let grants = ObservedGrants {
        policy,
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
    let proof = Arc::new(PinnedOwnerPlacementProofExchange::new(hub.local.clone()));
    let (stop, shutdown) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        serve_owner_placement_listener(&server, listener, ingress, Some(proof), async {
            let _ = shutdown.await;
        })
        .await
    });

    let device = OwnerStatusDevice::from_enrolled_node(&phone.local)?;
    {
        // The policy and directory are already valid. No report has run.
        let (mut direct, mut status) =
            status_links(&device, &owner, owner_addr, &hub, hub_addr).await?;
        let session = sessions.first().ok_or("missing first session")?;
        let reserved = direct.reserve(session.clone()).await?;
        assert!(matches!(
            reserved.read(&mut status).await,
            Err(PortError::Denied(_))
        ));
    }
    current.start_owner_reporter();
    // Give all four staggered slots one reporting period before making
    // one definitive read per assignment, with no manual publication.
    tokio::time::sleep(Duration::from_secs(10)).await;
    {
        let (mut direct, mut status) =
            status_links(&device, &owner, owner_addr, &hub, hub_addr).await?;
        for session in &sessions {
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
    Ok(())
}
