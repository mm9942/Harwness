//! Product-path recall test. Only synthetic facts and a loopback model are used.

mod backup;
#[path = "../personal_uia/cycle_admission.rs"]
mod cycle_admission;
mod device_setup;
mod follow;
mod history_parts;
mod learning_clients;
mod local;
mod memory_clients;
mod outreach;
mod owner_recall;
mod owner_role;

use std::{
    fs,
    num::{NonZeroU16, NonZeroU64},
    path::Path,
    sync::Mutex,
};

use harw_onion::{OnionClient, OnionClientConfig, OnionServer, OnionServerConfig};
use harw_protocol::{
    PortError,
    uia::{
        AssistantCapability, AssistantHistoryRole, AssistantInstanceId, AssistantInstanceKey,
        AssistantInstanceRef, AssistantPresentationSnapshot, AssistantScope,
        AssistantSubmitOutcome, AssistantSubmitStatus, CoordinatorRef, DefinitionRef,
        DiscoveryRequest,
    },
};
use harw_runtime::{EntryKind, personal_recall::processor_route_for_config};
use harw_session_host::{
    record::RecordStore,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaModelRoute, PersonalUiaRecord},
    uia_grants::{PersonalUiaGrantState, PersonalUiaGrantStore},
};
use harw_session_remote::{
    AssistantConversationConnection, AssistantPresentationConnection, ConnectCancellation,
    ConnectionProfile, OnionConnectBudgets, OnionConnector,
};
use harw_session_store::TranscriptStore;
use harw_types::{ContentDigest, IngressSurface, ModelId, Principal, PrincipalKind, ProviderId};
use http_body_util::{BodyExt as _, Full, Limited};
use hyper::{
    Request, Response,
    body::{Bytes, Incoming},
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use super::*;
use crate::{
    admin::membership::Registry,
    personal_uia_memory::{open_fact_store, publish_fixture},
    personal_uia_provision::{STORE, open_private},
    session_serve_remote::personal_uia::{CONFIG_FILE, Config},
};

mod correction;
mod persona;
mod persona_revision;
mod shared_profile;
mod spaces;
mod stale_coordinator;

const OWNER: &str = "u_10000000000000000000000000000000";
const OTHER_OWNER: &str = "u_20000000000000000000000000000000";
const DEFINITION: &str = "harwness.agent.fixture-uia@1";
const PROVIDER: &str = "fixture-recall-provider";
const MODEL: &str = "fixture-recall-model";
const FACT: &str = "recall-fixture";
const APPROVED_BODY: &str = "synthetic blue lighthouse";
const CHANGED_BODY: &str = "synthetic orange lighthouse";
const RECALL: &str = "/recall recall-fixture What was approved?";
const MODEL_REPLY: &str = "synthetic reply";
const TOR_BOOTSTRAP: Duration = Duration::from_secs(240);
const TOR_STEP: Duration = Duration::from_secs(60);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires live Tor for production Client Onion admission"]
async fn live_onion_personal_submit_only_discloses_the_exact_approved_recall() -> TestResult {
    // The complete ceremony includes several multi-device joins. Keep their
    // state off the test thread stack in debug builds.
    let fixture = run_fixture(FixtureScenario::Recall);
    tokio::time::timeout(Duration::from_secs(720), Box::pin(fixture)).await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn profile_continue_mounts_isolated_personal_history_on_the_same_gateway() -> TestResult {
    let fixture = run_fixture(FixtureScenario::SharedProfile);
    tokio::time::timeout(Duration::from_secs(30), Box::pin(fixture)).await?
}

#[derive(Clone, Copy)]
enum FixtureCarrier {
    Loopback,
    Onion,
}

#[derive(Clone, Copy)]
enum FixtureScenario {
    SharedProfile,
    Recall,
    PersonaRevision,
    MemoryClients,
    LearningClients,
}

async fn run_fixture(scenario: FixtureScenario) -> TestResult {
    let carrier = match scenario {
        FixtureScenario::SharedProfile => FixtureCarrier::Loopback,
        FixtureScenario::Recall
        | FixtureScenario::PersonaRevision
        | FixtureScenario::MemoryClients
        | FixtureScenario::LearningClients => FixtureCarrier::Onion,
    };
    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    let profile_name = harw_home::active_profile_name(&home);
    if profile_name != "default" {
        return Err("recall fixture needs the default profile and no HARW_PROFILE override".into());
    }
    let profile_dir = harw_home::profile_dir(&home, &profile_name)?;
    let mock = LoopbackModel::start().await?;
    write_model_profile(&home, &profile_dir, mock.address)?;

    let gateway = wrapped_node("recall-gateway", 40)?;
    // SDK credentials wrap the handshake before calling the phone signer.
    // The lower-level connectors need the fixture signer to wrap it instead.
    let make_phone = match scenario {
        FixtureScenario::PersonaRevision
        | FixtureScenario::MemoryClients
        | FixtureScenario::LearningClients => node,
        FixtureScenario::SharedProfile | FixtureScenario::Recall => wrapped_node,
    };
    let phone = make_phone("recall-phone", 41)?;
    let second_phone = make_phone("recall-second-phone", 42)?;
    let other_owner = wrapped_node("recall-other-owner", 43)?;
    let tenant = TenantId::try_from_str("recall-fixture-tenant")?;
    let mut serve = RemoteServeConfig::new(
        &profile_dir.join(crate::session_serve::STATE_DIR_NAME),
        &home,
        &profile_dir,
    );
    shared_profile::seed(&mut serve, &tenant).await?;
    let remote = serve.remote_dir();
    private_dir(&remote)?;
    let devices = [
        (&phone, DeviceId::try_from_str("recall-phone")?, OWNER, 1),
        (
            &second_phone,
            DeviceId::try_from_str("recall-second-phone")?,
            OWNER,
            2,
        ),
        (
            &other_owner,
            DeviceId::try_from_str("recall-other-owner")?,
            OTHER_OWNER,
            3,
        ),
    ];
    let (pins, pin_text) = enroll_devices_with_policy(
        &remote,
        &tenant,
        &devices,
        matches!(
            scenario,
            FixtureScenario::MemoryClients | FixtureScenario::LearningClients
        ),
    )?;
    serve.peer_pins_digest = Some(*blake3::hash(pin_text.as_bytes()).as_bytes());

    let state = remote.join(STORE);
    for path in [
        &state,
        &state.join("catalog"),
        &state.join("grants"),
        &state.join("transcripts"),
    ] {
        private_dir(path)?;
    }
    let (config, record) = publish_catalog(&home, &profile_dir, &state, &gateway, &tenant)?;
    fixture_key(
        &remote.join(CONFIG_FILE),
        &serde_json::to_vec(&Config {
            version: 1,
            owner: record.instance.scope.clone(),
            instance: record.instance.instance_id.clone(),
        })?,
    )?;

    let verifier = Arc::new(TranscriptWrappedVerifier::new(pins));
    let start = async || -> TestResult<RemoteIngress> {
        let listener = match carrier {
            FixtureCarrier::Loopback => Some(TcpListener::bind("127.0.0.1:0").await?),
            FixtureCarrier::Onion => None,
        };
        // Use the production profile index, CLI thread mapper and archive
        // journal binding on both starts. Personal turns use the HTTP fixture.
        Ok(start_remote_ingress(
            &serve,
            Arc::new(harw_core::RecordingModelProvider::new()),
            gateway.local.clone(),
            verifier.clone(),
            listener,
        )
        .await?)
    };
    let dispatch = owner_recall::Dispatch::default();
    let mut ingress = Some(match scenario {
        FixtureScenario::Recall => Box::pin(dispatch.mount(start())).await?,
        FixtureScenario::SharedProfile
        | FixtureScenario::PersonaRevision
        | FixtureScenario::MemoryClients
        | FixtureScenario::LearningClients => Box::pin(start()).await?,
    });
    let result = async {
        let epoch = RecordStore::new(&remote.join("host")).durable_epoch()?;
        let running = ingress.as_ref().ok_or("missing fixture ingress")?;
        assert!(running.host.persistent_uia_history_available());
        if matches!(carrier, FixtureCarrier::Loopback) {
            Box::pin(memory_clients::reject_session(running, &gateway, &phone)).await?;
            return Box::pin(shared_profile::check_loopback(
                running,
                &gateway,
                &other_owner,
                &record.canonical_session,
                epoch,
            ))
            .await;
        }
        let instance = AssistantInstanceRef {
            key: record.instance.clone(),
            coordinator: CoordinatorRef {
                node: gateway.id.clone(),
                key_fingerprint: record.coordinator_key,
                epoch,
            },
        };
        if matches!(
            scenario,
            FixtureScenario::PersonaRevision
                | FixtureScenario::MemoryClients
                | FixtureScenario::LearningClients
        ) {
            let fixture = persona_revision::Fixture {
                root: root.path(),
                remote: &remote,
                gateway: &gateway,
                phone: &phone,
                peer: &second_phone,
                instance,
                record: &record,
            };
            Box::pin(fixture.exercise(&mut ingress, start, scenario)).await?;
            let mut requests = mock.requests;
            if matches!(scenario, FixtureScenario::LearningClients) {
                let question = requests.try_recv()?;
                assert!(question["messages"].to_string().contains("/prefer "));
            }
            assert!(matches!(
                requests.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));
            return Ok(());
        }
        let registry = Arc::new(Registry::open(remote.clone())?);
        let grants = PersonalUiaGrantStore::from_directory(
            open_private(&state.join("grants"))?,
            instance.clone(),
            registry.clone(),
        )?;
        let member = registry.owner_provisioning_membership(&devices[0].1)?;
        let second_member = registry.owner_provisioning_membership(&devices[1].1)?;
        let expires_at = Timestamp::now().checked_add(SignedDuration::from_secs(3600))?;
        let capabilities = [
            AssistantCapability::Discover,
            AssistantCapability::ReadConversation,
            AssistantCapability::SendMessage,
        ];
        let revision = grants.grant(&member, None, expires_at, &capabilities)?;
        let second_grant = grants.grant(&second_member, None, expires_at, &capabilities)?;
        let send = PersonalUiaGrantState {
            node: member.node.clone(),
            key_fingerprint: member.key_fingerprint,
            membership_revision: member.issued_revision,
            revision,
            expires_at,
            capabilities: capabilities.to_vec(),
            revoked: false,
        };
        let route = record
            .model_route
            .as_ref()
            .ok_or("missing fixture model route")?;
        let processor = processor_route_for_config(
            &config,
            &route.provider,
            &route.model,
            record.config_revision,
        )?;
        let grant = publish_fixture(
            &state,
            &record,
            &member,
            &send,
            FACT,
            APPROVED_BODY,
            &processor,
        )?;
        Box::pin(exercise_ingress(
            root.path(),
            &mut ingress,
            &gateway,
            &phone,
            &second_phone,
            &other_owner,
            &instance,
            &record,
            &TranscriptStore::new(&state.join("transcripts")),
            mock.requests,
            mock.reply_gate,
            dispatch,
            || {
                let store = open_fact_store(&state, &grant)?;
                let mut changed = store.read(FACT)?.ok_or("fixture approved fact missing")?;
                changed.body = format!("{CHANGED_BODY}\n");
                store.write(&changed)?;
                grants.grant(
                    &second_member,
                    Some(second_grant),
                    expires_at,
                    &[
                        AssistantCapability::Discover,
                        AssistantCapability::ReadConversation,
                    ],
                )?;
                Ok(())
            },
            start,
        ))
        .await
    }
    .await;
    if let Some(ingress) = ingress {
        ingress.shutdown().await;
    }
    result
}

fn write_model_profile(home: &Path, profile: &Path, endpoint: SocketAddr) -> TestResult {
    write_fixture_uia(home)?;
    persona::write_projection(profile)?;
    fs::create_dir(profile.join("providers"))?;
    fs::create_dir(profile.join("models"))?;
    fs::write(profile.join("Cargo.toml"), "[workspace]\n")?;
    fs::write(
        profile.join("config.toml"),
        format!(
            "active_uia_definition = \"{DEFINITION}\"\ndefault_provider = \"{PROVIDER}\"\ndefault_model = \"{MODEL}\"\n",
        ),
    )?;
    fs::write(
        profile.join("providers").join(format!("{PROVIDER}.toml")),
        format!(
            "name = \"{PROVIDER}\"\napi = \"openai-chat\"\nbase_url = \"http://{endpoint}/v1\"\nauth_header = \"none\"\n",
        ),
    )?;
    fs::write(
        profile.join("models").join(format!("{MODEL}.toml")),
        format!("id = \"{MODEL}\"\nprovider = \"{PROVIDER}\"\ncontext_window = 32768\n",),
    )?;
    Ok(())
}

fn enroll_devices(
    remote: &Path,
    tenant: &TenantId,
    devices: &[(&TestNode, DeviceId, &str, u64)],
) -> TestResult<(PinnedPeers, String)> {
    enroll_devices_with_policy(remote, tenant, devices, false)
}

fn enroll_devices_with_policy(
    remote: &Path,
    tenant: &TenantId,
    devices: &[(&TestNode, DeviceId, &str, u64)],
    approve_optin: bool,
) -> TestResult<(PinnedPeers, String)> {
    let mut pins = PinnedPeers::new();
    let mut pin_text = String::new();
    let mut bindings = Vec::new();
    for (device_node, device, user, revision) in devices {
        DeviceRegistry::new(remote).enroll(&DeviceRecord {
            node_id: device_node.id.clone(),
            device: device.clone(),
            tenant: tenant.clone(),
            tier: PermissionTier::Owner,
            revoked: false,
            approve_optin,
            label: device.as_str().to_owned(),
        })?;
        pins.pin_identity(&device_node.identity)?;
        let key = device_node
            .identity
            .public_key
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        pin_text.push_str(&format!("{}|{key}\n", device_node.id));
        let fingerprint =
            harw_node_transport::node_key_fingerprint(&device_node.identity.public_key)
                .ok_or("fixture device pin unavailable")?;
        bindings.push(json!({
            "user": user, "device": {
                "device": device, "node": device_node.id, "tenant": tenant, "fingerprint": fingerprint,
            },
            "issued_revision": revision, "revoked_revision": null,
        }));
    }
    fixture_key(
        &remote.join(crate::session_listener::PEERS_FILE),
        pin_text.as_bytes(),
    )?;
    fixture_key(&remote.join("user-device-membership-v1.lock"), b"")?;
    fixture_key(
        &remote.join("user-device-membership-v1.json"),
        &serde_json::to_vec(&json!({
            "version": 1, "revision": bindings.len(), "bindings": bindings,
        }))?,
    )?;
    Ok((pins, pin_text))
}

fn publish_catalog(
    home: &Path,
    profile: &Path,
    state: &Path,
    gateway: &TestNode,
    tenant: &TenantId,
) -> TestResult<(harw_config::ResolvedConfig, PersonalUiaRecord)> {
    let mut spec = crate::runtime_entry::runtime_spec(
        EntryKind::OneShot,
        home,
        profile,
        Principal::trusted_ingress(
            PrincipalKind::Operation,
            "recall-fixture-coordinator",
            IngressSurface::Gateway,
            PermissionTier::Observer,
        ),
    );
    spec.embedded = None;
    let (config, definitions, _) = harw_runtime::load_config_with_agents(&spec)?;
    let digest = definitions
        .executable_agents
        .get(DEFINITION)
        .ok_or("fixture definition missing")?
        .snapshot_id()
        .to_string()
        .parse::<ContentDigest>()?;
    let fingerprint = harw_node_transport::node_key_fingerprint(&gateway.identity.public_key)
        .ok_or("fixture coordinator pin unavailable")?;
    let record = PersonalUiaRecord {
        created_at: None,
        lifecycle: Default::default(),
        profile_policy: None,
        instance: AssistantInstanceKey {
            scope: AssistantScope {
                issuer: gateway.id.clone(),
                issuer_key_fingerprint: fingerprint,
                tenant: tenant.clone(),
                user_id: OWNER.to_owned(),
            },
            instance_id: AssistantInstanceId::parse("recall-fixture-uia")?,
        },
        coordinator_node: gateway.id.clone(),
        coordinator_key: fingerprint,
        canonical_session: SessionId::new(),
        definition: DefinitionRef {
            id: DEFINITION.to_owned(),
            revision: NonZeroU64::MIN,
            digest,
        },
        config_revision: NonZeroU64::MIN,
        model_route: Some(PersonalUiaModelRoute {
            provider: ProviderId::try_from_str(PROVIDER)?,
            model: ModelId::try_from_str(MODEL)?,
        }),
    };
    PersonalUiaCatalog::open(&state.join("catalog"))?.compare_and_set(None, &record)?;
    Ok((config, record))
}

/// Discover without supplying an owner or instance ID. Use the fixture's
/// catalog only to check the returned scope and the independent exact lookup.
async fn discover_and_open(
    connection: &AssistantPresentationConnection,
    expected: &AssistantInstanceRef,
    record: &PersonalUiaRecord,
    cancel: &ConnectCancellation,
) -> TestResult<AssistantPresentationSnapshot> {
    let page = connection
        .discover(&DiscoveryRequest::default(), cancel)
        .await?;
    assert!(page.next.is_none());
    let [entry] = page.entries.as_slice() else {
        return Err("expected exactly one authorized Personal UIA".into());
    };
    assert!(&entry.instance == expected);
    assert_eq!(
        entry.instance.coordinator.epoch.get(),
        connection.coordinator_epoch()
    );
    assert!(entry.definition == record.definition);
    assert_eq!(entry.config_revision, record.config_revision);
    assert_eq!(
        entry.capabilities.as_slice(),
        [AssistantCapability::Discover]
    );
    assert!(entry.description.is_none() && entry.avatar.is_none() && entry.unread_count.is_none());

    let selected = connection.presentation(&entry.instance, cancel).await?;
    assert!(selected.instance == entry.instance);
    assert!(selected.definition == entry.definition);
    assert_eq!(selected.config_revision, entry.config_revision);
    assert_eq!(selected.display_name, entry.display_name);
    assert_eq!(selected.availability, entry.availability);
    Ok(selected)
}

#[allow(clippy::too_many_arguments)]
async fn exercise_ingress(
    root: &Path,
    ingress: &mut Option<RemoteIngress>,
    gateway: &TestNode,
    phone: &TestNode,
    second_phone: &TestNode,
    other_owner: &TestNode,
    instance: &AssistantInstanceRef,
    record: &PersonalUiaRecord,
    transcripts: &TranscriptStore,
    mut requests: mpsc::Receiver<Value>,
    reply_gate: ReplyGate,
    dispatch: owner_recall::Dispatch,
    change_fact_and_make_peer_read_only: impl FnOnce() -> TestResult,
    restart: impl AsyncFnOnce() -> TestResult<RemoteIngress>,
) -> TestResult {
    let initial_intake = ingress.as_ref().ok_or("missing fixture ingress")?.intake();
    let intake = Arc::new(Mutex::new(Some(initial_intake)));
    let published = Arc::clone(&intake);
    let onion = OnionServer::launch_verified(
        OnionServerConfig::new(root.join("server-state"), root.join("server-cache")),
        |_| {},
        move |stream| {
            let current = published.lock().ok().and_then(|intake| intake.clone());
            async move {
                if let Some(intake) = current {
                    let _ = intake.serve_onion(stream, TOR_STEP).await;
                }
            }
        },
    )
    .await?;
    // Keep diagnostics to fixture phases. A dropped Tor stream should
    // identify which assertion was still outstanding, without retrying a turn.
    let mut phase = "publication";
    let result: TestResult = async {
        if !onion.wait_reachable(TOR_BOOTSTRAP).await {
            return Err("fixture Client Onion never became reachable".into());
        }
        let owner_home = root.join("home");
        let _owner_socket = persona::owner_socket(&owner_home, gateway)?;
        let client = Arc::new(OnionClient::launch(&OnionClientConfig::new(
            root.join("client-state"),
            root.join("client-cache"),
        ))?);
        let profile_for_key = |key: &[u8]| {
            let public_key_hex = key
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            ConnectionProfile::from_json(
                &json!({
                    "version": 1, "label": "Personal recall fixture",
                    "server_node_id": gateway.id, "server_public_key_hex": public_key_hex,
                    "onion": onion.locator().to_string(),
                })
                .to_string(),
            )
        };
        let profile = profile_for_key(&gateway.identity.public_key)?;
        let connector = |device: &TestNode| -> TestResult<OnionConnector> {
            let verifier = Arc::new(TranscriptWrappedVerifier::new(pinned(&gateway.identity)?));
            Ok(
                OnionConnector::with_client(device.local.clone(), verifier, client.clone())
                    .with_budgets(OnionConnectBudgets {
                        bootstrap: TOR_BOOTSTRAP,
                        dial: TOR_STEP,
                        node_handshake: TOR_STEP,
                    }),
            )
        };
        let cancel = ConnectCancellation::new();
        // Keep the original Android selection and its receipt binding from
        // the same visit. Release the presentation slot before opening Chat.
        phase = "first presentation";
        let original_presentation = connector(phone)?
            .connect_assistant_presentation(&profile, &cancel)
            .await?;
        let original_selection = Box::pin(discover_and_open(
            &original_presentation,
            instance,
            record,
            &cancel,
        ))
        .await?;
        assert_eq!(original_selection.display_name, persona::PERSONA_NAME);
        let original_scope = original_presentation.receipt_recovery_scope()?;
        drop(original_presentation);
        let instance = &original_selection.instance;
        let revision = original_selection.config_revision;

        // A registered member of this tenant without a Discover grant sees
        // no row or continuation, even when given the other owner's exact ID.
        phase = "ungranted selection";
        let ungranted = connector(other_owner)?
            .connect_assistant_presentation(&profile, &cancel)
            .await?;
        let hidden = ungranted
            .discover(&DiscoveryRequest::default(), &cancel)
            .await?;
        assert!(hidden.entries.is_empty() && hidden.next.is_none());
        assert!(matches!(
            ungranted.presentation(instance, &cancel).await,
            Err(PortError::NotFound)
        ));
        drop(ungranted);

        phase = "ordinary turn";
        let mut authorized = connector(phone)?
            .connect_assistant_conversation(&profile, &cancel)
            .await?;
        assert_eq!(
            authorized.coordinator_epoch(),
            instance.coordinator.epoch.get()
        );
        assert!(matches!(
            submit(
                &mut authorized,
                instance,
                revision,
                "Hello without recall.",
                &cancel
            )
            .await?,
            AssistantSubmitOutcome::Completed { .. },
        ));
        let ordinary = next_request(&mut requests).await?;
        assert!(!ordinary.to_string().contains(APPROVED_BODY));
        let short = authorized
            .history_with_parts(instance, revision, None, NonZeroU16::MIN, &cancel)
            .await?;
        let [answer] = short.history.messages.as_slice() else {
            return Err("missing ordinary reply".into());
        };
        assert_eq!(answer.role, AssistantHistoryRole::Assistant);
        assert_eq!(answer.text, MODEL_REPLY);
        assert!(!answer.truncated);
        assert!(matches!(short.history.continuations.as_slice(), [None]));

        phase = "Owner memory grant and revocation";
        Box::pin(owner_recall::exercise(
            &owner_home,
            &phone.id,
            instance,
            revision,
            &mut authorized,
            &mut requests,
            &dispatch,
            &reply_gate,
            &cancel,
        ))
        .await?;

        // This device has an independent, live send grant for the same owner.
        // It has no grant to disclose the other device's selected fact.
        phase = "other device";
        let mut different_device = connector(second_phone)?
            .connect_assistant_conversation(&profile, &cancel)
            .await?;
        assert!(matches!(
            submit(&mut different_device, instance, revision, RECALL, &cancel).await?,
            AssistantSubmitOutcome::RefreshRequired,
        ));
        assert!(matches!(
            requests.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        phase = "foreign UIA";
        let mut different_owner = connector(other_owner)?
            .connect_assistant_conversation(&profile, &cancel)
            .await?;
        assert!(
            different_owner
                .history(instance, revision, None, NonZeroU16::MIN, &cancel)
                .await
                .is_err()
        );
        assert!(!different_owner.can_submit());
        assert!(matches!(
            requests.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        drop(different_owner);
        // A private turn is now durable. The other tenant member can still
        // read the shared TUI chat but cannot open this UIA via SessionPort.
        Box::pin(shared_profile::check_onion(
            connector(other_owner)?,
            &profile,
            &record.canonical_session,
            instance.coordinator.epoch,
            &cancel,
        ))
        .await?;
        phase = "persona admission";
        Box::pin(persona::exercise_admission(persona::AdmissionFixture {
            root,
            owner_device: &phone.id,
            instance,
            revision,
            authorized: &mut authorized,
            other_device: &mut different_device,
            requests: &mut requests,
            cancel: &cancel,
        }))
        .await?;
        phase = "peer write before grant replacement";
        let peer_write = Box::pin(stale_coordinator::prepare_peer(
            &mut different_device,
            instance,
            revision,
            &owner_home,
            &second_phone.id,
            &cancel,
        ))
        .await?;
        drop(different_device);

        phase = "authorized correction";
        let replay_correction = correction::commit(
            root,
            &owner_home,
            &phone.id,
            instance,
            revision,
            &mut authorized,
            &mut requests,
            &cancel,
        )
        .await?;

        phase = "second selection";
        let second_presentation = connector(second_phone)?
            .connect_assistant_presentation(&profile, &cancel)
            .await?;
        let visible = Box::pin(discover_and_open(
            &second_presentation,
            instance,
            record,
            &cancel,
        ))
        .await?;
        drop(second_presentation);
        assert_eq!(visible.display_name, persona::REVISION_ONE_NAME);
        assert!(visible.description.is_none());
        assert!(visible.definition == record.definition);
        assert_eq!(visible.config_revision, revision);
        assert!(
            persona::owner_cli(&owner_home, &other_owner.id, &["show"])
                .await
                .is_err()
        );

        recall_drops_response_after_processor_change(
            &owner_home,
            &mut authorized,
            instance,
            revision,
            &mut requests,
            &reply_gate,
            &cancel,
        )
        .await?;

        let page = authorized
            .history(instance, revision, None, NonZeroU16::MIN, &cancel)
            .await?;
        assert!(page.can_submit);
        phase = "authorized recall";
        let intent = authorized.prepare_submit(instance, revision, RECALL)?;
        let receipt = intent.receipt_handle();
        // Keep only what Android seals before dispatch. The fixture observes
        // the reply below to know the durable pair, but does not restore that ACK.
        let checkpoint = receipt.encode_recovery_checkpoint(
            instance,
            revision,
            original_scope.binding_digest(),
        )?;
        history_parts::arm(&reply_gate)?;
        let AssistantSubmitOutcome::Completed {
            user_message,
            assistant_message,
        } = authorized.submit_prepared(intent, &cancel).await?
        else {
            return Err("the original recall submit did not complete".into());
        };
        let recalled = next_request(&mut requests).await?;
        assert_eq!(recalled["model"], MODEL);
        assert!(recalled["messages"].to_string().contains(APPROVED_BODY));
        assert!(!recalled.to_string().contains(CHANGED_BODY));

        // The sender's durable receipt and both viewers' histories use fresh,
        // separately authenticated read-only connections. None can resubmit.
        let origin = connector(phone)?;
        let peer = connector(second_phone)?;
        let outsider = connector(other_owner)?;
        // A keeps the foreground conversation for the processor-change
        // checks below. Its second slot is shared sequentially by the
        // receipt lookup and read-only history, just as on a handset.
        phase = "origin receipt";
        let receipt_reader = origin
            .connect_assistant_submit_status(&profile, &cancel)
            .await?;
        let recovered = receipt_reader
            .lookup_receipt(instance, revision, &receipt, &cancel)
            .await?;
        assert!(matches!(
            recovered,
            AssistantSubmitStatus::Completed { user_message: user, assistant_message: assistant }
                if user == user_message && assistant == assistant_message,
        ));

        drop(receipt_reader);
        phase = "parallel history";
        let (peer_history, outsider_history) = tokio::try_join!(
            peer.connect_assistant_history(&profile, &cancel),
            outsider.connect_assistant_history(&profile, &cancel),
        )?;
        let origin_history = origin.connect_assistant_history(&profile, &cancel).await?;
        for reader in [&origin_history, &peer_history, &outsider_history] {
            assert_eq!(reader.coordinator_epoch(), instance.coordinator.epoch.get());
        }
        let limit = NonZeroU16::new(2).ok_or("invalid fixture history page size")?;
        let (origin_page, peer_page) = tokio::try_join!(
            origin_history.history_with_parts(instance, revision, None, limit, &cancel),
            peer_history.history_with_parts(instance, revision, None, limit, &cancel),
        )?;
        assert!(origin_page.messages == peer_page.messages);
        let [user, assistant] = origin_page.messages.as_slice() else {
            return Err("history does not contain the exact completed message pair".into());
        };
        assert_eq!(user.id, user_message);
        assert_eq!(user.role, AssistantHistoryRole::User);
        assert_eq!(user.text, RECALL);
        assert!(!user.truncated);
        assert_eq!(assistant.id, assistant_message);
        assert_eq!(assistant.role, AssistantHistoryRole::Assistant);
        phase = "message continuation";
        Box::pin(history_parts::read_reply(
            &origin_history,
            &origin_page,
            &mut authorized,
            instance,
            revision,
            &cancel,
        ))
        .await?;
        assert!(matches!(
            outsider_history
                .history(instance, revision, None, limit, &cancel)
                .await,
            Err(PortError::NotFound),
        ));
        assert!(matches!(
            requests.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        phase = "processor retirement";
        assert_stale_processor_declines(
            &root.join("home"),
            &mut authorized,
            instance,
            revision,
            RECALL,
            &cancel,
            &mut requests,
        )
        .await?;

        phase = "grant replacement";
        Box::pin(history_parts::replace_grant(
            &peer_history,
            &peer_page,
            instance,
            revision,
            &cancel,
            change_fact_and_make_peer_read_only,
        ))
        .await?;
        assert!(matches!(
            submit(&mut authorized, instance, revision, RECALL, &cancel).await?,
            AssistantSubmitOutcome::RefreshRequired,
        ));
        assert!(matches!(
            requests.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        let head = harw_session_store::head(transcripts, &record.canonical_session)?;
        phase = "pending receipt";
        let pending = Box::pin(stale_coordinator::prepare(
            &mut authorized,
            instance,
            record,
            transcripts,
            head,
            &cancel,
        ))
        .await?;
        drop((authorized, origin_history, peer_history, outsider_history));
        receipt.purge();
        *intake.lock().map_err(|_| "fixture routing lock poisoned")? = None;
        ingress
            .take()
            .ok_or("initial gateway missing")?
            .shutdown()
            .await;
        phase = "Owner restart";
        *ingress = Some(Box::pin(restart()).await?);
        let restarted = ingress.as_ref().ok_or("restarted gateway missing")?;
        let epoch = NonZeroU64::new(restarted.host.epoch()).ok_or("invalid restarted epoch")?;
        assert!(epoch > instance.coordinator.epoch);
        *intake.lock().map_err(|_| "fixture routing lock poisoned")? = Some(restarted.intake());
        Box::pin(shared_profile::check_onion(
            connector(other_owner)?,
            &profile,
            &record.canonical_session,
            epoch,
            &cancel,
        ))
        .await?;
        let mut expected = instance.clone();
        expected.coordinator.epoch = epoch;

        let (a_presentation, b_presentation) = tokio::try_join!(
            origin.connect_assistant_presentation(&profile, &cancel),
            peer.connect_assistant_presentation(&profile, &cancel),
        )?;
        // Each device discovers the new epoch independently. The epoch
        // read directly from the host only checks the discovered references.
        let (a_selected, b_selected) = tokio::try_join!(
            Box::pin(discover_and_open(
                &a_presentation,
                &expected,
                record,
                &cancel
            )),
            Box::pin(discover_and_open(
                &b_presentation,
                &expected,
                record,
                &cancel
            )),
        )?;
        assert!(a_selected.instance == expected && b_selected.instance == expected);
        assert!(matches!(
            a_presentation.presentation(instance, &cancel).await,
            Err(PortError::Denied(_))
        ));
        let current = a_selected.instance;
        assert!(a_selected.definition == original_selection.definition);
        assert_eq!(a_selected.config_revision, revision);
        assert_eq!(b_selected.config_revision, revision);
        assert_eq!(a_selected.display_name, persona::REVISION_ONE_NAME);
        assert_eq!(b_selected.display_name, persona::REVISION_ONE_NAME);
        assert!(a_selected.description.is_none() && b_selected.description.is_none());
        phase = "reselected receipt";
        let a_scope = a_presentation.receipt_recovery_scope()?;
        let b_scope = b_presentation.receipt_recovery_scope()?;
        assert!(a_scope.binding_digest() == original_scope.binding_digest());
        assert!(a_scope.binding_digest() != b_scope.binding_digest());
        // A dropped Onion visit can still occupy a listener slot until
        // the close arrives. Release B's presentation before its chat so
        // the server can retire it during the independent history read.
        drop((a_presentation, b_presentation));
        // Presentation projects only Discover on this lane. Confirm that B
        // can still read but can no longer submit on a separate visit.
        let mut b_conversation = peer
            .connect_assistant_conversation(&profile, &cancel)
            .await?;
        let b_page = b_conversation
            .history(
                &b_selected.instance,
                b_selected.config_revision,
                None,
                limit,
                &cancel,
            )
            .await?;
        assert!(!b_page.can_submit);
        assert!(b_page.history.messages == peer_page.messages);
        phase = "peer write after reselection";
        Box::pin(pending.check_peer(
            peer_write,
            &mut b_conversation,
            &b_selected.instance,
            &mut requests,
            &cancel,
        ))
        .await?;

        phase = "historical receipt";
        assert!(a_scope.restore(&current, revision, &checkpoint).is_err());
        assert!(
            b_scope
                .restore_after_reselection(&current, revision, &checkpoint)
                .is_err()
        );
        let a_historical = a_scope.restore_after_reselection(&current, revision, &checkpoint)?;
        // Give the synthetic B fixture the same client request ID and digest
        // in a checkpoint under its own test-local source. The host must still
        // derive B's canonical ID from the independently authenticated device.
        let mut b_fixture: Value = serde_json::from_slice(&checkpoint)?;
        b_fixture["source"] = serde_json::to_value(b_scope.binding_digest())?;
        let b_historical = b_scope.restore_after_reselection(
            &current,
            revision,
            &serde_json::to_vec(&b_fixture)?,
        )?;
        drop(b_conversation);
        let (a_status, b_status) = tokio::try_join!(
            origin.connect_assistant_submit_status(&profile, &cancel),
            peer.connect_assistant_submit_status(&profile, &cancel),
        )?;
        let (a_result, b_result) = tokio::try_join!(
            a_status.lookup_receipt(&current, revision, &a_historical, &cancel),
            b_status.lookup_receipt(&current, revision, &b_historical, &cancel),
        )?;
        assert!(matches!(
            a_result,
            AssistantSubmitStatus::Completed { user_message: user, assistant_message: assistant }
                if user == user_message && assistant == assistant_message,
        ));
        assert!(matches!(b_result, AssistantSubmitStatus::Unknown));
        let mut wrong_message: Value = serde_json::from_slice(&checkpoint)?;
        wrong_message["text_digest"] =
            serde_json::to_value(ContentDigest::of(b"wrong fixture bytes"))?;
        let wrong_message = a_scope.restore_after_reselection(
            &current,
            revision,
            &serde_json::to_vec(&wrong_message)?,
        )?;
        assert!(matches!(
            a_status
                .lookup_receipt(&current, revision, &wrong_message, &cancel)
                .await,
            Err(PortError::NotFound),
        ));
        drop((a_status, b_status));
        assert!(!wrong_message.is_recoverable());
        assert!(!a_historical.has_owner_work_reference());
        assert!(a_historical.export_owner_work_reference().is_err());
        assert_eq!(
            harw_session_store::head(transcripts, &record.canonical_session)?.len,
            head.len,
        );
        assert!(matches!(
            requests.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        let stored = persona::owner_cli(&owner_home, &phone.id, &["show"]).await?;
        assert_eq!(stored["persona_revision"], 1);
        let restore = ["restore", "--revision", "0", "--allow-discover-readership"];
        let proposed = persona::owner_cli(&owner_home, &phone.id, &restore).await?;
        let confirmation = proposed["confirmation"]
            .as_str()
            .ok_or("test restore token missing")?;
        let confirmed = [restore.as_slice(), &["--confirm", confirmation]].concat();
        phase = "persona restore";
        let restored = persona::owner_cli(&owner_home, &phone.id, &confirmed).await?;
        assert_eq!(restored["persona_revision"], 2);
        let restored_presentation = peer
            .connect_assistant_presentation(&profile, &cancel)
            .await?;
        let visible = Box::pin(discover_and_open(
            &restored_presentation,
            &current,
            record,
            &cancel,
        ))
        .await?;
        drop(restored_presentation);
        assert_eq!(visible.display_name, persona::PERSONA_NAME);
        assert!(visible.description.is_none());
        assert!(visible.definition == original_selection.definition);
        assert_eq!(visible.config_revision, revision);
        // Change just the reviewed server key at the same Client locator.
        let changed_pin = profile_for_key(&second_phone.identity.public_key)?;
        assert!(matches!(
            Box::pin(origin.connect_assistant_conversation(&changed_pin, &cancel)).await,
            Err(error) if error.stage() == harw_session_remote::ConnectStage::Trust
                && error.kind() == harw_session_remote::ConnectFailureKind::PinMismatch
        ));
        phase = "restored conversation";
        let mut a_conversation = origin
            .connect_assistant_conversation(&profile, &cancel)
            .await?;
        Box::pin(pending.check_after_reselection(
            &mut a_conversation,
            &current,
            &owner_home,
            &phone.id,
            &mut requests,
            &cancel,
        ))
        .await?;
        assert!(matches!(
            submit(
                &mut a_conversation,
                &current,
                revision,
                persona::PERSONA_REQUEST,
                &cancel
            )
            .await?,
            AssistantSubmitOutcome::RefreshRequired
        ));
        assert!(matches!(
            requests.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        Box::pin(persona::renew_after_restore(
            &owner_home,
            &phone.id,
            &current,
            revision,
            &mut a_conversation,
            &mut requests,
            &cancel,
        ))
        .await?;
        tokio::task::spawn_blocking(replay_correction).await??;
        phase = "restored correction";
        correction::assert_recalled_after_restart(
            &current,
            revision,
            &mut a_conversation,
            &mut requests,
            &cancel,
        )
        .await?;
        Ok(())
    }
    .await;
    onion.stop_and_join().await;
    result.map_err(|error| format!("personal Onion fixture during {phase}: {error}").into())
}

async fn recall_drops_response_after_processor_change(
    home: &Path,
    connection: &mut AssistantConversationConnection,
    instance: &AssistantInstanceRef,
    revision: NonZeroU64,
    requests: &mut mpsc::Receiver<Value>,
    reply_gate: &ReplyGate,
    cancel: &ConnectCancellation,
) -> TestResult {
    let profile = harw_home::profile_dir(home, &harw_home::active_profile_name(home))?;
    let config_file = profile.join("providers").join(format!("{PROVIDER}.toml"));
    let original = tokio::fs::read_to_string(&config_file).await?;
    let changed = original.replace("/v1\"", "/v1-retired\"");
    assert_ne!(original, changed);
    let (release, pause) = oneshot::channel();
    let previous = reply_gate
        .lock()
        .map_err(|_| "fixture reply gate poisoned")?
        .replace(ModelReply::Paused(pause));
    assert!(previous.is_none());
    let text = format!("/recall {FACT} Which fact is currently approved?");
    let mutate = async {
        let payload = next_request(requests).await?;
        assert!(payload["messages"].to_string().contains(APPROVED_BODY));
        tokio::fs::write(&config_file, changed).await?;
        release.send(()).map_err(|_| "model response gate closed")?;
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    };
    let (outcome, mutation) = tokio::join!(
        submit(connection, instance, revision, &text, cancel),
        mutate
    );
    tokio::fs::write(&config_file, original).await?;
    mutation?;
    assert!(matches!(outcome?, AssistantSubmitOutcome::RefreshRequired));
    let history = connection
        .history(instance, revision, None, NonZeroU16::MIN, cancel)
        .await?;
    let [last] = history.history.messages.as_slice() else {
        return Err("rejected recall did not leave its committed user item".into());
    };
    assert_eq!(last.role, AssistantHistoryRole::User);
    assert_eq!(last.text, text);
    Ok(())
}

async fn submit(
    connection: &mut AssistantConversationConnection,
    instance: &AssistantInstanceRef,
    revision: NonZeroU64,
    text: &str,
    cancel: &ConnectCancellation,
) -> TestResult<AssistantSubmitOutcome> {
    let page = connection
        .history(instance, revision, None, NonZeroU16::MIN, cancel)
        .await?;
    assert!(page.can_submit);
    Ok(connection.submit(instance, revision, text, cancel).await?)
}

async fn assert_stale_processor_declines(
    home: &Path,
    connection: &mut AssistantConversationConnection,
    instance: &AssistantInstanceRef,
    revision: NonZeroU64,
    request: &str,
    cancel: &ConnectCancellation,
    requests: &mut mpsc::Receiver<Value>,
) -> TestResult {
    let profile = harw_home::profile_dir(home, &harw_home::active_profile_name(home))?;
    let path = profile.join("providers").join(format!("{PROVIDER}.toml"));
    let original = tokio::fs::read(&path).await?;
    tokio::fs::write(
        &path,
        format!(
            "name = \"{PROVIDER}\"\napi = \"openai-chat\"\nbase_url = \"http://127.0.0.1:1/v1\"\nauth_header = \"none\"\n",
        ),
    ).await?;
    // The old gateway model is still mounted. Changing only the provider
    // file must suppress the authorized disclosure to that old backend.
    let outcome = submit(connection, instance, revision, request, cancel).await;
    tokio::fs::write(&path, original).await?;
    assert!(matches!(outcome?, AssistantSubmitOutcome::RefreshRequired));
    assert!(matches!(
        requests.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    Ok(())
}

async fn next_request(requests: &mut mpsc::Receiver<Value>) -> TestResult<Value> {
    tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await?
        .ok_or_else(|| "loopback model received no request".into())
}

enum ModelReply {
    Paused(oneshot::Receiver<()>),
    Opening(oneshot::Receiver<()>),
    Long,
    EchoApprovedFact,
}

type ReplyGate = Arc<Mutex<Option<ModelReply>>>;

struct LoopbackModel {
    address: SocketAddr,
    requests: mpsc::Receiver<Value>,
    reply_gate: ReplyGate,
    _task: AbortModelOnDrop,
}

struct AbortModelOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortModelOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl LoopbackModel {
    async fn start() -> TestResult<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let (send, requests) = mpsc::channel(8);
        let reply_gate = ReplyGate::default();
        let response_gate = Arc::clone(&reply_gate);
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let send = send.clone();
                let response_gate = Arc::clone(&response_gate);
                let service = service_fn(move |request| {
                    model_response(request, send.clone(), Arc::clone(&response_gate))
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            }
        });
        Ok(Self {
            address,
            requests,
            reply_gate,
            _task: AbortModelOnDrop(task),
        })
    }
}

async fn model_response(
    request: Request<Incoming>,
    sink: mpsc::Sender<Value>,
    reply_gate: ReplyGate,
) -> Result<Response<Full<Bytes>>, Box<dyn std::error::Error + Send + Sync>> {
    if request.method() != http::Method::POST || request.uri().path() != "/v1/chat/completions" {
        return Ok(Response::builder()
            .status(http::StatusCode::NOT_FOUND)
            .body(Full::new(Bytes::new()))?);
    }
    let body = Limited::new(request.into_body(), 512 * 1024)
        .collect()
        .await?
        .to_bytes();
    let value: Value = serde_json::from_slice(&body)?;
    let stream = value["stream"] == true;
    let model = value["model"]
        .as_str()
        .ok_or("missing completion model")?
        .to_owned();
    let next = reply_gate
        .lock()
        .map_err(|_| "fixture reply gate poisoned")?
        .take();
    if matches!(&next, Some(ModelReply::EchoApprovedFact))
        && !value["messages"].as_array().is_some_and(|messages| {
            messages.iter().any(|message| {
                let content = message["content"].to_string();
                message["role"] == "user"
                    && content.contains("personal.recall")
                    && content.contains("trust=Data")
                    && content.contains(APPROVED_BODY)
            })
        })
    {
        return Err("missing approved recall projection for echo".into());
    }
    sink.try_send(value)?;
    let reply = match next {
        Some(ModelReply::Opening(release)) => {
            release.await?;
            json!({"decision": "open", "message": outreach::OPENING}).to_string()
        }
        Some(ModelReply::Paused(pause)) => {
            pause.await?;
            MODEL_REPLY.to_owned()
        }
        Some(ModelReply::Long) => history_parts::reply(),
        Some(ModelReply::EchoApprovedFact) => APPROVED_BODY.to_owned(),
        None => MODEL_REPLY.to_owned(),
    };
    let (content_type, body) = if stream {
        (
            "text/event-stream",
            format!(
                "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                json!({
                    "id": "recall-fixture-reply", "object": "chat.completion.chunk", "created": 1, "model": model,
                    "choices": [{"index": 0, "delta": {"role": "assistant", "content": reply}, "finish_reason": null}],
                }),
                json!({
                    "id": "recall-fixture-reply", "object": "chat.completion.chunk", "created": 1, "model": model,
                    "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
                }),
            ),
        )
    } else {
        ("application/json", json!({
            "id": "recall-fixture-reply", "object": "chat.completion", "created": 1, "model": model,
            "choices": [{"index": 0, "message": {"role": "assistant", "content": reply}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 4, "completion_tokens": 2, "total_tokens": 6},
        }).to_string())
    };
    Ok(Response::builder()
        .header(http::header::CONTENT_TYPE, content_type)
        .header(http::header::CONNECTION, "close")
        .body(Full::new(Bytes::from(body)))?)
}
