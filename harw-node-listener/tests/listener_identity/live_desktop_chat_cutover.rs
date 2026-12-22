//! Opt-in desktop Session carrier acceptance through two real Arti publishers.

#[cfg(feature = "live-onion-terminal-rollover")]
use super::live_desktop_terminal_cutover as terminal;
use super::*;
use aws_lc_rs::signature::ML_DSA_87_SIGNING;
use harw_node_listener::rollover::{
    CommitReceiptAction, CommittedRoutes, RolloverAdmissionOwner, RolloverProbeOwner,
};
use harw_node_transport::node_key_fingerprint;
use harw_onion::rotation::LocatorGeneration;
use harw_onion::{
    AcceptLimits, OnionAggregateLimits, OnionClient, OnionClientConfig, OnionPlane, OnionServer,
    OnionServerConfig, OnionServiceId, OnionServiceManager, OnionServiceSpec,
};
use harw_protocol::channel::{CLIENT_ONION_SERVICE, ClientChannel};
use harw_protocol::onion_rollover::{
    CommittedAck, DecisionKind, HandoverProgress, HandoverState, ML_DSA_87_SIGNATURE_BYTES,
    RolloverPlane, RouteDecision, RouteOffer, RouteScope, RouteVersion, SignedDecision,
    SignedOffer, VERSION, digest,
};
use harw_protocol::session_wire::{AttachParams, CreateParams, DEFAULT_TAIL_ITEMS, SessionSummary};
use harw_protocol::{
    ContentPart, Cursor, FrameSource, SessionFrame, SessionPort, StreamProfile, TurnEvent,
    TurnItem, UserMessageItem,
};
use harw_session_host::ClientIdentity;
use harw_session_host::membership::{UserMembershipResolver, VerifiedUserMembership};
use harw_session_remote::rollover::{
    CheckpointOwner, LocatorAuthority, MountedRollover, PinCheckpoint, PinMount,
    RolloverEnrollment, RolloverError,
};
use harw_session_remote::{
    ConnectCancellation, ConnectOptions, ConnectionProfile, OnionConnector, RemotePort,
};
use harw_session_store::{RecordKind, TranscriptRecord};
use harw_session_ws::codec::{CloseReason, peer_close_error};
use harw_types::{ItemId, ThreadRef};
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

#[path = "live_desktop_chat_approval.rs"]
mod approval;
#[path = "live_desktop_chat_channels.rs"]
mod channels;
#[cfg(feature = "live-onion-operator-rollover")]
#[path = "live_desktop_operator_cutover.rs"]
mod command;

const NETWORK: Duration = Duration::from_secs(500);
const RPC: Duration = Duration::from_secs(20);

struct MemberMapper {
    registry: RegistryIdentityMapper,
    member: VerifiedUserMembership,
}

impl IdentityMapper for MemberMapper {
    fn files_current(&self, identity: &ClientIdentity) -> bool {
        self.client_domain_identity_current(identity) && self.registry.enrolled_for_files(identity)
    }

    fn dod_owner_current(&self, identity: &ClientIdentity) -> bool {
        identity.principal.tier() == PermissionTier::Owner
            && self.client_domain_identity_current(identity)
    }

    #[cfg(feature = "live-onion-operator-rollover")]
    fn operator_command_identity_current(&self, identity: &ClientIdentity) -> bool {
        self.client_domain_identity_current(identity)
    }

    fn client_domain_identity_current(&self, identity: &ClientIdentity) -> bool {
        identity.authenticated_node.as_ref() == Some(&self.member.node)
            && identity.authenticated_key_fingerprint == Some(self.member.key_fingerprint)
            && self.registry.enrolled_human_identity(identity)
    }

    fn with_human_policy(
        &self,
        write: &mut dyn FnMut() -> Result<(), harw_protocol::PortError>,
    ) -> Result<(), harw_protocol::PortError> {
        let _policy = self.registry.try_lock_human_policy()?;
        write()
    }

    fn map(&self, peer: &AuthenticatedPeer, id: ConnectionId) -> harw_node_listener::MapFuture<'_> {
        let mapped = self.registry.map(peer, id);
        Box::pin(async move {
            let mut identity = mapped.await?;
            if identity.authenticated_node.as_ref() == Some(&self.member.node) {
                identity.authenticated_key_fingerprint = Some(self.member.key_fingerprint);
            }
            Ok(identity)
        })
    }

    #[cfg(feature = "live-onion-terminal-rollover")]
    fn terminal_identity_current(&self, identity: &ClientIdentity) -> bool {
        terminal::terminal_identity_current(&self.registry, identity, &self.member)
    }
}

impl UserMembershipResolver for MemberMapper {
    fn binding_is_current(
        &self,
        binding: &VerifiedUserMembership,
    ) -> Result<bool, harw_session_host::HostError> {
        Ok(binding == &self.member)
    }

    fn with_endpoint_members(
        &self,
        members: &[VerifiedUserMembership],
        write: &mut dyn FnMut() -> Result<(), harw_protocol::PortError>,
    ) -> Result<(), harw_protocol::PortError> {
        if members != std::slice::from_ref(&self.member) {
            return Err(harw_protocol::PortError::Revoked);
        }
        write()
    }

    fn resolve_current(
        &self,
        identity: &ClientIdentity,
    ) -> Result<Option<VerifiedUserMembership>, harw_session_host::HostError> {
        Ok(self
            .registry
            .enrolled_human_identity(identity)
            .then(|| self.member.clone()))
    }

    fn resolve_rollover(
        &self,
        identity: &ClientIdentity,
        policy_revision: u64,
    ) -> Result<Option<VerifiedUserMembership>, harw_session_host::HostError> {
        if policy_revision != 1 {
            return Ok(None);
        }
        self.resolve_current(identity)
    }
}

#[derive(Default)]
struct TestFloor(Mutex<Option<PinCheckpoint>>);

impl CheckpointOwner for TestFloor {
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

fn now_ms() -> TestResult<u64> {
    Ok(u64::try_from(
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
    )?)
}

fn sign(authority: &PqdsaKeyPair, transcript: &[u8]) -> TestResult<Vec<u8>> {
    let mut signature = vec![0; ML_DSA_87_SIGNATURE_BYTES];
    let length = authority.sign(transcript, &mut signature)?;
    signature.truncate(length);
    Ok(signature)
}

fn spec(
    base: &Path,
    tag: &str,
    generation: LocatorGeneration,
    budget: usize,
) -> TestResult<OnionServiceSpec> {
    let mut config =
        OnionServerConfig::new(base.join(tag).join("state"), base.join(tag).join("cache"));
    config.nickname = tag.into();
    config.limits = AcceptLimits {
        max_circuits: budget,
        max_streams: budget,
        max_streams_per_circuit: 4,
        ..AcceptLimits::default()
    };
    for path in [&config.state_dir, &config.cache_dir] {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
    }
    config.expected_locator = Some(OnionServer::provision_identity(&config)?);
    Ok(OnionServiceSpec {
        id: OnionServiceId::new(CLIENT_ONION_SERVICE)?,
        plane: OnionPlane::Client,
        locator_generation: generation,
        config,
    })
}

fn append_message(
    transcripts: &MemoryTranscripts,
    session: &SessionSummary,
    sequence: u64,
    text: &str,
) -> TestResult {
    let item = TurnItem::UserMessage(UserMessageItem {
        id: ItemId::new(),
        content: vec![ContentPart::Text { text: text.into() }],
        files: Vec::new(),
        file_context: String::new(),
    });
    transcripts.append(TranscriptRecord::new(
        session.session_id.clone(),
        ThreadRef::from_str("root"),
        sequence,
        session.updated_at,
        RecordKind::Item,
        serde_json::to_value(item)?,
    ));
    Ok(())
}

async fn next_message(
    frames: &mut dyn FrameSource,
    session: &SessionId,
    expected: &str,
) -> TestResult<Cursor> {
    tokio::time::timeout(RPC, async {
        loop {
            let frame = frames.next().await?.ok_or("attachment closed before expected replay")?;
            assert_eq!(&frame.session_id, session);
            match frame.frame {
                SessionFrame::Turn(TurnEvent::ItemAdded { item: TurnItem::UserMessage(item), .. }) => {
                    assert!(matches!(item.content.as_slice(), [ContentPart::Text { text }] if text == expected));
                    return Ok(frame.cursor);
                }
                SessionFrame::Resync { .. } | SessionFrame::Lagged { .. } => {
                    return Err("reconnect replaced a valid cursor".into());
                }
                _ => {}
            }
        }
    }).await?
}

async fn chat_port(
    owner: &Arc<MountedRollover>,
    cancel: &ConnectCancellation,
) -> TestResult<RemotePort> {
    let connection = owner
        .acquire_channel(
            ClientChannel::Session,
            b"desktop-attach",
            ConnectOptions::new("desktop"),
            tokio::time::Instant::now() + NETWORK,
            cancel,
        )
        .await?;
    Ok(RemotePort::from_rollover_session(
        connection,
        Arc::clone(owner),
    ))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Tor reachability and two temporary real Arti publishers"]
async fn desktop_chat_replays_only_unseen_transcript_after_signed_cutover() -> TestResult {
    exercise_signed_cutover(
        #[cfg(feature = "live-onion-terminal-rollover")]
        None,
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Tor reachability and two temporary real Arti publishers"]
async fn desktop_chat_keeps_the_parked_approval_actor_across_signed_cutover() -> TestResult {
    run_cutover(
        true,
        false,
        #[cfg(feature = "live-onion-terminal-rollover")]
        None,
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "requires Tor, disposable non-root Linux account, and HARW_FILES_TEST_ADMIN"]
async fn desktop_chat_renews_files_and_recovers_one_independent_dod_answer() -> TestResult {
    run_cutover(
        true,
        true,
        #[cfg(feature = "live-onion-terminal-rollover")]
        None,
    )
    .await
}

#[cfg(feature = "live-onion-operator-rollover")]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "requires Tor and disposable non-root VM with Files admin, Terminal and fixed test command launchers"]
async fn desktop_chat_isolates_files_answer_command_and_terminal_input_through_cutover()
-> TestResult {
    run_cutover(true, true, Some(terminal::Launcher::from_env()?)).await
}

pub(super) async fn exercise_signed_cutover(
    #[cfg(feature = "live-onion-terminal-rollover")] launcher: Option<terminal::Launcher>,
) -> TestResult {
    run_cutover(
        false,
        false,
        #[cfg(feature = "live-onion-terminal-rollover")]
        launcher,
    )
    .await
}

async fn run_cutover(
    with_approval: bool,
    with_channels: bool,
    #[cfg(feature = "live-onion-terminal-rollover")] launcher: Option<terminal::Launcher>,
) -> TestResult {
    let base = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let tier = if with_channels {
        PermissionTier::Owner
    } else {
        PermissionTier::Operator
    };
    let mut device = record("node-a", "dev-1", tier);
    device.approve_optin = with_approval;
    DeviceRegistry::new(base.path()).enroll(&device)?;
    let gateway = test_node("gateway", 1)?;
    let desktop = test_node("node-a", 2)?;
    let member = VerifiedUserMembership {
        user_id: "fixture".into(),
        tenant: TenantId::try_from_str("acme")?,
        device: DeviceId::try_from_str("dev-1")?,
        node: desktop.id.clone(),
        key_fingerprint: node_key_fingerprint(&desktop.identity.public_key).ok_or("device key")?,
        issued_revision: 10,
    };
    let mapper = Arc::new(MemberMapper {
        registry: RegistryIdentityMapper::new(base.path()),
        member: member.clone(),
    });
    let transcripts = Arc::new(MemoryTranscripts::new());
    let approval =
        with_approval.then(|| Arc::new(approval::QuestionTurn::new(base.path(), &member)));
    let config = HostConfig::new(base.path().join("host"));
    let host = Arc::new(if let Some(driver) = &approval {
        SessionHost::open(
            config,
            driver.clone(),
            transcripts.clone(),
            Arc::new(harw_session_host::DurableApprovals::open(base.path())?),
        )?
    } else {
        SessionHost::open(
            config,
            Arc::new(IdleDriver),
            transcripts.clone(),
            Arc::new(MemoryApprovals::new()),
        )?
    });
    host.install_user_memberships(mapper.clone())?;
    let channels = with_channels
        .then(|| {
            channels::Installed::mount(
                &host,
                base.path(),
                &gateway.id,
                &member,
                node_key_fingerprint(&gateway.identity.public_key).ok_or("publisher pin")?,
            )
        })
        .transpose()?;
    let mut server_pins = PinnedPeers::new();
    server_pins.pin_identity(&desktop.identity)?;
    let listener = NodeListener::new(
        NodeTransportServer::new(
            gateway.local.clone(),
            Arc::new(server_pins),
            ServerOptions::default(),
        )?,
        host,
        mapper,
        WsLimits::default(),
    );
    #[cfg(feature = "live-onion-operator-rollover")]
    let (listener, command_probe) = if with_channels && launcher.is_some() {
        let (listener, probe) = command::Probe::mount(listener, &gateway.id, &member)?;
        (listener, Some(probe))
    } else {
        (listener, None)
    };
    #[cfg(feature = "live-onion-terminal-rollover")]
    let (listener, terminal_probe) = match launcher {
        Some(launcher) => {
            let (listener, probe) = launcher.mount(
                listener,
                &base.path().join("terminal-broker"),
                gateway.id.clone(),
                &member,
            )?;
            (listener, Some(probe))
        }
        None => (listener, None),
    };
    let _activated = listener.activate_accepted()?;
    let successor_generation = LocatorGeneration::new(2)?;
    // Two Chat streams, SessionQuery, the monitor, the signed probe and
    // independent application channels can all overlap in this variant.
    let per_publisher = if with_channels { 16 } else { 6 };
    let previous_spec = spec(
        base.path(),
        "chat-primary",
        LocatorGeneration::FIRST,
        per_publisher,
    )?;
    let successor_spec = spec(
        base.path(),
        "chat-successor",
        successor_generation,
        per_publisher,
    )?;
    let genesis = previous_spec
        .config
        .expected_locator
        .clone()
        .ok_or("primary locator")?;
    let prior = RouteVersion {
        generation: 1,
        locator: genesis.to_string(),
    };
    let scope = RouteScope {
        deployment: "desktop-fixture".into(),
        service: CLIENT_ONION_SERVICE.into(),
        plane: RolloverPlane::Client,
        node: gateway.id.to_string(),
        transport_fingerprint: node_key_fingerprint(&gateway.identity.public_key)
            .ok_or("server key")?,
        tenant: member.tenant.to_string(),
        recipient_node: member.node.to_string(),
        recipient_fingerprint: member.key_fingerprint,
        enrollment_revision: member.issued_revision,
        policy_revision: 1,
        authority_id: "fixture-locator".into(),
        authority_version: 1,
    };
    let (admission, gate, mut receipts) = RolloverAdmissionOwner::from_durable_routes(
        scope.clone(),
        genesis.clone(),
        CommittedRoutes {
            active: prior.clone(),
            admit_mutations: true,
            candidate: None,
            draining: None,
            handover: None,
            completed: Arc::from([]),
        },
    )?;
    let inventory = OnionServiceManager::new(
        OnionAggregateLimits {
            circuits: 2 * per_publisher,
            streams: 2 * per_publisher,
        },
        [previous_spec.clone()],
    )?;
    let primary = inventory.start(&previous_spec.id, |_| {}, {
        let intake = listener.intake();
        let gate = gate.clone();
        move |stream| {
            let (intake, gate) = (intake.clone(), gate.clone());
            async move {
                if let Err(error) = intake.serve_managed_rollover(stream, gate, None, RPC).await {
                    eprintln!("fixture primary stream: {error:?}");
                }
            }
        }
    })?;
    let primary_publication = primary
        .wait_published(NETWORK)
        .await
        .ok_or("primary publication")?;
    let authority = PqdsaKeyPair::generate(&ML_DSA_87_SIGNING)?;
    // Distinct at enrollment, but the signed successor will share the
    // Hub's Onion identity. A different virtual port cannot isolate it.
    let hub = test_node("status-hub", 3)?;
    let successor_locator = successor_spec
        .config
        .expected_locator
        .as_ref()
        .ok_or("successor locator")?;
    let hub_port = if successor_locator.port() == 8443 {
        443
    } else {
        8443
    };
    let public = |node: &TestNode| {
        node.identity
            .public_key
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    let profile = ConnectionProfile::from_json(
        &serde_json::json!({
            "version": 1,
            "label": "desktop",
            "server_node_id": gateway.id.as_str(),
            "server_public_key_hex": public(&gateway),
            "onion": prior.locator,
            "owner_status_hub": {
                "node_id": hub.id.as_str(),
                "public_key_hex": public(&hub),
                "onion": format!("{}:{hub_port}", successor_locator.host()),
            },
        })
        .to_string(),
    )?;
    let enrolled_authority = LocatorAuthority::from_trusted_key(
        scope.authority_id.clone(),
        scope.authority_version,
        authority.public_key().as_ref().to_vec(),
    )?;
    let enrollment = RolloverEnrollment::from_trusted_profile(
        scope.clone(),
        &profile,
        &desktop.identity,
        enrolled_authority,
        LocatorGeneration::FIRST,
    )?;
    let mut client_pins = PinnedPeers::new();
    client_pins.pin_identity(&gateway.identity)?;
    let client = Arc::new(OnionClient::launch(&OnionClientConfig::new(
        base.path().join("dial/state"),
        base.path().join("dial/cache"),
    ))?);
    let client_pins = Arc::new(client_pins);
    let connector =
        OnionConnector::with_client(desktop.local.clone(), client_pins.clone(), client.clone());
    let owner = Arc::new(connector.mount_rollover(
        &base.path().join("client-pin"),
        enrollment,
        Arc::new(TestFloor::default()),
        PinMount::ProvisionIfAbsent,
    )?);
    let cancel = ConnectCancellation::new();
    let old = chat_port(&owner, &cancel)
        .await
        .map_err(|e| format!("initial Chat channel: {e}"))?;
    assert_eq!(old.connection().authenticated_node(), Some(&gateway.id));
    // Retain an authenticated Session carrier without the SDK's managed
    // generation guard, so this fixture also observes the listener fence.
    let predecessor_wire = RemotePort::new(
        harw_session_remote::conn::connect_node_over(
            client.dial_with_retry(&genesis, NETWORK).await?,
            &gateway.id,
            &desktop.local,
            client_pins.as_ref(),
            ConnectOptions::new("listener predecessor fence"),
            &ClientOptions::default(),
        )
        .await?,
    );
    let session = predecessor_wire
        .create(CreateParams {
            title: Some("signed Chat fixture".into()),
            ..CreateParams::default()
        })
        .await?;
    append_message(&transcripts, &session, 0, "already displayed")?;
    let attachment = AttachParams {
        session_id: session.session_id.clone(),
        from: None,
        profile: StreamProfile::Full,
        tail_items: DEFAULT_TAIL_ITEMS,
    };
    let (first, mut old_frames) = old.attach(attachment.clone()).await?;
    let shown = next_message(&mut *old_frames, &session.session_id, "already displayed").await?;
    assert_eq!(shown.durable, first.head.durable);
    assert_eq!(shown.durable, 1);

    // Genesis has no signed Client Commit. The client picks the separate
    // genesis lane, which this Owner did not enable. The failed visit must leave
    // the original attachment intact, including its recorded replay position.
    let status = owner
        .read_managed_owner_status(
            &profile,
            session.session_id.clone(),
            tokio::time::Instant::now() + RPC,
            &cancel,
        )
        .await;
    assert!(
        matches!(
            status,
            Err(RolloverError::ManagedStatus(_) | RolloverError::Connect(_))
        ),
        "unexpected genesis status: {status:?}"
    );
    let listed = tokio::time::timeout(RPC, old.list()).await??;
    assert!(
        listed
            .iter()
            .any(|entry| entry.session_id == session.session_id)
    );
    assert!(!old.connection().route_retired());
    assert!(!old.connection().peer_revoked());
    let resume = old.attach_with_resume(attachment);
    let recorded = resume.from.ok_or("missing predecessor replay cursor")?;
    assert_eq!(recorded.generation, shown.generation);
    assert_eq!(recorded.durable, shown.durable);

    let timestamp = now_ms()?;
    let root = prior.anchor(&scope, digest(authority.public_key().as_ref()))?;
    let offer = RouteOffer {
        version: VERSION,
        scope: scope.clone(),
        prior: prior.clone(),
        prior_record: root,
        prior_lineage: root,
        prior_high_water: 1,
        candidate: RouteVersion {
            generation: successor_generation.get(),
            locator: successor_locator.to_string(),
        },
        rotation_id: [3; 16],
        probe_nonce: [4; 32],
        not_before_ms: timestamp,
        expires_at_ms: timestamp + 30 * 60 * 1000,
    };
    let signed_offer = SignedOffer {
        signature: sign(&authority, &offer.transcript()?)?,
        offer,
    };
    let offer_digest = signed_offer.offer.commitment()?;
    let candidate = signed_offer.offer.candidate.clone();
    let (probe, route) = RolloverProbeOwner::authorize(
        &scope,
        authority.public_key().as_ref(),
        root,
        signed_offer.clone(),
    )?;
    let mut handover = HandoverState {
        offer: signed_offer,
        decision: None,
        progress: HandoverProgress {
            required: 1,
            staged: 0,
            committed: 0,
        },
    };
    admission.replace_durable_routes(CommittedRoutes {
        active: prior.clone(),
        admit_mutations: true,
        candidate: Some(candidate.clone()),
        draining: None,
        handover: Some(handover.clone()),
        completed: Arc::from([]),
    });
    let successor = inventory.start_candidate(
        &primary_publication,
        LocatorGeneration::FIRST,
        successor_spec,
        |_| {},
        {
            let intake = listener.intake();
            move |stream| {
                let (intake, gate, route) = (intake.clone(), gate.clone(), route.clone());
                async move {
                    if let Err(error) = intake
                        .serve_managed_rollover(stream, gate, Some(route), RPC)
                        .await
                    {
                        eprintln!("fixture successor stream: {error:?}");
                    }
                }
            }
        },
    )?;
    let successor_publication = successor
        .wait_published(NETWORK)
        .await
        .ok_or("successor publication")?;
    let deadline = tokio::time::Instant::now() + NETWORK;
    loop {
        let staged = owner
            .synchronize_before(deadline, &cancel)
            .await
            .map_err(|e| format!("signed candidate staging: {e}"))?;
        assert_eq!(staged.active_generation, LocatorGeneration::FIRST);
        if let Some(observation) = probe.staged()
            && observation
                .receipt(offer_digest, &successor_publication)
                .await
                .is_some()
        {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("desktop failed to prove the signed candidate".into());
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    let receipt_path = base.path().join("committed-receipt.json");
    let writer = tokio::spawn(async move {
        while let Some(request) = receipts.recv().await {
            let (action, outcome) = request.into_parts();
            let result = match action {
                CommitReceiptAction::Confirm(evidence) => match evidence.verify().await {
                    Some(ack) => serde_json::to_vec(ack).map_err(|_| ()).and_then(|bytes| {
                        harw_fsutil::write_atomic(
                            &receipt_path,
                            &bytes,
                            harw_fsutil::AtomicWriteOptions::private(),
                        )
                        .map_err(|_| ())?;
                        Ok(Some(ack.clone()))
                    }),
                    None => Err(()),
                },
                CommitReceiptAction::Read(id) => Ok(std::fs::read(&receipt_path)
                    .ok()
                    .and_then(|bytes| CommittedAck::from_wire(&bytes).ok())
                    .filter(|ack| ack.commitment().ok() == Some(id))),
            };
            let _ = outcome.send(result);
        }
    });
    let channels = match channels {
        Some(installed) => Some(installed.prepare(&owner, &cancel).await?),
        None => None,
    };
    #[cfg(feature = "live-onion-operator-rollover")]
    let command = match command_probe {
        Some(probe) => Some(probe.submit_without_ack(&owner, &cancel).await?),
        None => None,
    };
    #[cfg(feature = "live-onion-terminal-rollover")]
    let terminal_open = match terminal_probe {
        Some(probe) => Some(probe.open(&owner, &cancel, with_channels).await?),
        None => None,
    };
    // Park only after publication and staging. The same turn must survive
    // the signed decision, retirement of its submitter and the next HELLO.
    let pending = if let Some(driver) = &approval {
        Some(driver.park(&old, &first, &mut *old_frames).await?)
    } else {
        None
    };
    let channels = match channels {
        Some(ready) => Some(ready.parked(&old, &session.session_id).await?),
        None => None,
    };
    // The raw interactive visit must still answer immediately before the
    // decision. Query the parked session separately on SessionQuery.
    let (active, frames) = tokio::time::timeout(
        RPC,
        predecessor_wire.attach(AttachParams {
            from: Some(shown),
            ..resume.clone()
        }),
    )
    .await??;
    assert_eq!(active.head.generation, shown.generation);
    tokio::time::timeout(RPC, predecessor_wire.detach(session.session_id.clone())).await??;
    drop(frames);
    let before = tokio::time::timeout(RPC, old.list()).await??;
    assert!(
        before
            .iter()
            .any(|entry| entry.session_id == session.session_id)
    );
    let resume = if pending.is_some() {
        assert!(before.iter().any(|entry| {
            entry.session_id == session.session_id
                && entry.state == harw_protocol::HostedState::WaitingForApproval
        }));
        let latest = old.attach_with_resume(AttachParams {
            from: None,
            ..resume
        });
        let cursor = latest.from.ok_or("lost predecessor cursor while parked")?;
        assert_eq!(cursor.generation, shown.generation);
        assert_eq!(cursor.durable, shown.durable);
        latest
    } else {
        resume
    };
    let decided_at_ms = now_ms()?;
    let drain_until_ms = decided_at_ms + 120_000;
    let decision = RouteDecision {
        version: VERSION,
        offer_digest,
        rotation_id: handover.offer.offer.rotation_id,
        candidate_generation: successor_generation.get(),
        decided_at_ms,
        decision_epoch: 1,
        kind: DecisionKind::Commit { drain_until_ms },
    };
    handover.decision = Some(SignedDecision {
        signature: sign(&authority, &decision.transcript()?)?,
        decision,
    });
    handover.progress.staged = 1;
    admission.replace_durable_routes(CommittedRoutes {
        active: candidate,
        admit_mutations: true,
        candidate: None,
        draining: Some((prior, drain_until_ms)),
        handover: Some(handover.clone()),
        completed: Arc::from([handover]),
    });
    let committed = owner
        .synchronize_before(tokio::time::Instant::now() + NETWORK, &cancel)
        .await
        .map_err(|e| format!("signed Client commit and confirmation: {e}"))?;
    assert_eq!(committed.active_generation, successor_generation);
    assert!(committed.commit_confirmed);
    assert!(
        primary_publication.is_live(),
        "the old publisher may still be draining"
    );
    assert!(
        old.connection().route_retired(),
        "the old route was not retired locally"
    );
    assert!(
        !old.connection().peer_revoked(),
        "locator retirement was misreported as device revocation"
    );
    let retired = harw_protocol::PortError::Transport("channel route retired".into());
    assert_eq!(
        tokio::time::timeout(RPC, old_frames.next()).await?.err(),
        Some(retired.clone()),
        "the retired attachment must fail before releasing any queued frame"
    );
    if let Some(pending) = &pending {
        assert_eq!(
            tokio::time::timeout(RPC, old.respond(pending.reply()))
                .await?
                .err(),
            Some(retired.clone()),
            "the retired submitter must not answer the pending question"
        );
    }
    assert_eq!(
        tokio::time::timeout(RPC, old.list()).await?.err(),
        Some(retired),
        "the retired Session carrier must reject requests locally"
    );
    // The managed attachment and its port are retired. Release their
    // background monitor before attaching again. Keep the independent raw
    // predecessor open to verify the server's own refusal below.
    drop(old_frames);
    drop(old);
    let stale_create = tokio::time::timeout(
        RPC,
        predecessor_wire.create(CreateParams {
            title: Some("unexpected predecessor mutation".into()),
            ..CreateParams::default()
        }),
    )
    .await?;
    // EOF, a Tor failure or revocation cannot establish the listener fence.
    assert_eq!(
        stale_create.err(),
        Some(peer_close_error(Some(
            CloseReason::Draining.to_close_frame()
        ))),
        "the predecessor listener must reject new work with its drain verdict"
    );
    assert!(primary_publication.is_live());

    append_message(&transcripts, &session, 1, "unseen during cutover")?;
    let new = chat_port(&owner, &cancel)
        .await
        .map_err(|e| format!("successor Chat channel: {e}"))?;
    assert_eq!(new.connection().authenticated_node(), Some(&gateway.id));
    let sessions = new.list().await?;
    let [retained] = sessions.as_slice() else {
        return Err("failed predecessor mutation changed host state".into());
    };
    assert_eq!(retained.session_id, session.session_id);
    let created = new
        .create(CreateParams {
            title: Some("authorized successor mutation".into()),
            ..CreateParams::default()
        })
        .await?;
    assert_ne!(created.session_id, session.session_id);
    let (resumed, mut frames) = new.attach(resume).await?;
    assert_eq!(resumed.session.session_id, first.session.session_id);
    assert_eq!(resumed.host_epoch, first.host_epoch);
    assert_eq!(resumed.replay_from, shown);

    // With a confirmed Commit it is the *current* Onion host collision
    // that must stop this lookup, before consuming the replay below.
    let status = owner
        .read_managed_owner_status(
            &profile,
            session.session_id.clone(),
            tokio::time::Instant::now() + RPC,
            &cancel,
        )
        .await;
    assert!(
        matches!(status, Err(RolloverError::Scope)),
        "unexpected successor status: {status:?}"
    );
    let next = next_message(&mut *frames, &session.session_id, "unseen during cutover").await?;
    assert_eq!(next.durable, 2);
    assert_eq!(next.generation, shown.generation);
    if let Some(pending) = pending {
        pending.finish(&new, &resumed, &mut *frames).await?;
    }
    // SessionQuery remains independent of the interactive attach.
    let listed = tokio::time::timeout(RPC, new.list()).await??;
    assert!(
        listed
            .iter()
            .any(|entry| entry.session_id == session.session_id)
    );
    assert!(!new.connection().route_retired());
    assert!(!new.connection().peer_revoked());
    let saved = new
        .connection()
        .resume_cursor(&session.session_id)
        .ok_or("missing successor replay cursor")?;
    assert_eq!(saved.generation, next.generation);
    assert_eq!(saved.durable, next.durable);
    let cached = tokio::time::timeout(RPC, chat_port(&owner, &cancel))
        .await
        .map_err(|_| "cached successor Chat lookup expired")?
        .map_err(|e| format!("cached successor Chat channel: {e}"))?;
    assert!(
        std::ptr::eq(new.connection(), cached.connection()),
        "the refused status visit displaced the successor Chat connection"
    );
    drop(cached);
    let current = tokio::time::timeout(RPC, owner.status()).await??;
    assert_eq!(current.active_generation, successor_generation);
    assert!(current.commit_confirmed);

    #[cfg(feature = "live-onion-terminal-rollover")]
    if let Some(open) = terminal_open {
        open.verify_successor(&owner, &cancel).await?;
    }
    tokio::try_join!(
        async {
            if let Some(pending) = channels {
                pending.recover(&owner, &cancel, &new).await?;
            }
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
        },
        async {
            #[cfg(feature = "live-onion-operator-rollover")]
            if let Some(pending) = command {
                pending.recover(&owner, &cancel).await?;
            }
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
        }
    )?;
    assert!(!new.connection().route_retired() && !new.connection().peer_revoked());
    drop(new);
    drop(predecessor_wire);
    drop(owner);
    successor.stop_and_join().await;
    primary.stop_and_join().await;
    writer.abort();
    Ok(())
}
