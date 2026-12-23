//! The typed SDK's JSON-RPC messages over a real local WebSocket. The
//! production Reader must reject a socket without AcceptedOnionIngress.
//! A separate offline port exercises the actual per-visit proof slot with
//! a temporary grant journal. It cannot issue an AssistantDeliveryGuard.

use std::{
    os::unix::fs::{DirBuilderExt as _, PermissionsExt as _},
    sync::atomic::{AtomicUsize, Ordering},
};

use futures_util::{SinkExt, StreamExt};
use harw_protocol::{
    ClientCaps, PortFuture, ProtocolVersion, RequestEnvelope, ResponseEnvelope,
    channel::{ASSISTANT_ACTIVITY_FEATURE, ASSISTANT_CYCLE_START_FEATURE, ClientChannel},
    methods::{METHOD_ASSISTANT_CYCLE_PREVIEW, METHOD_ASSISTANT_CYCLE_START, METHOD_SESSION_HELLO},
    session_wire::{HelloAck, HelloParams, SESSION_WIRE_MINOR},
    uia::{
        AssistantCapability::{
            DelegateTasks, Discover, ObserveActivity, ReadConversation, SendMessage,
        },
        AssistantCycleResult, AssistantCycleStartReply, AssistantCycleStartState,
        AssistantPresentationSnapshot, AssistantSubmitOutcome, AssistantSubmitRequest,
        DefinitionRef,
    },
};
use harw_session_host::{
    AssistantDeliveryGuard, AssistantDeviceGrant, AssistantGrantAuthority,
    AssistantJobStatusProvider, AssistantSubmitHorizon, AssistantTrust, HostConfig, HostConnection,
    HostError, SessionHost,
    approvals::MemoryApprovals,
    canonical_persistent_uia_user_message_id,
    driver::{CancelSignal, DriverFuture, EventSink, Setting, TurnDriver, TurnInput, TurnOutcome},
    membership::{UserMembershipResolver, VerifiedUserMembership},
    replay::MemoryTranscripts,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaModelRoute, PersonalUiaRecord},
    uia_grants::{AssistantMembershipGate, PersonalUiaGrantStore},
};
use harw_session_store::{
    TranscriptStore,
    trigger::{TriggerJobStatus, TriggerKey},
};
use harw_session_ws::{
    Ports, Role, WebSocketStream, WsLimits,
    codec::{Inbound, decode, encode_request},
    conn::serve_scoped_connection_until,
    dispatch::{AssistantPresentationPort, CarrierDecisionGate},
};
use harw_types::{ModelId, ProviderId, SessionId};
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::*;
use crate::{PersonalUiaSubmitPort, assistant::Reader, assistant_submission::Mount};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
type Socket = WebSocketStream<tokio::io::DuplexStream>;
const CAPS: ClientCaps = ClientCaps {
    observe: true,
    steer: true,
    ..ClientCaps::NONE
};

struct NoTurns;

impl TurnDriver for NoTurns {
    fn create_session(&self, _: &SessionId, _: Option<&str>) -> DriverFuture<'_, ()> {
        no_turn()
    }
    fn run_turn(
        &self,
        _: TurnInput,
        _: CancelSignal,
        _: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome> {
        no_turn()
    }
    fn resume_after_approval(
        &self,
        _: &SessionId,
        _: CancelSignal,
        _: Arc<dyn EventSink>,
    ) -> DriverFuture<'_, TurnOutcome> {
        no_turn()
    }
    fn apply_setting(&self, _: &SessionId, _: Setting) -> DriverFuture<'_, ()> {
        no_turn()
    }
    fn model_name(&self, _: &SessionId) -> Option<String> {
        None
    }
}

fn no_turn<T: 'static>() -> DriverFuture<'static, T> {
    Box::pin(async { Err(HostError::Revoked) })
}

struct Member(VerifiedUserMembership);

impl UserMembershipResolver for Member {
    fn resolve_current(
        &self,
        identity: &ClientIdentity,
    ) -> Result<Option<VerifiedUserMembership>, HostError> {
        let member = &self.0;
        Ok((identity.tenant.as_ref() == Some(&member.tenant)
            && identity.device.as_ref() == Some(&member.device)
            && identity.authenticated_node.as_ref() == Some(&member.node)
            && identity.authenticated_key_fingerprint == Some(member.key_fingerprint))
        .then(|| member.clone()))
    }
}

impl AssistantMembershipGate for Member {
    fn with_current_member(
        &self,
        member: &VerifiedUserMembership,
        action: &mut dyn FnMut() -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        if member != &self.0 {
            return Err(HostError::Revoked);
        }
        action()
    }
}

// Mount the separate activity route without inventing a worker result.
struct EmptyJobs;

impl AssistantJobStatusProvider for EmptyJobs {
    fn read_job_status(
        &self,
        _: &AssistantInstanceRef,
        _: &TriggerKey,
        _: &WorkId,
        _: &VerifiedUserMembership,
        _: NonZeroU64,
    ) -> Result<Option<(TriggerJobStatus, Option<AssistantCycleResult>)>, HostError> {
        Ok(None)
    }
}

struct Fixture {
    _host_dir: tempfile::TempDir,
    _grants_dir: tempfile::TempDir,
    host: Arc<SessionHost>,
    grants: Arc<PersonalUiaGrantStore>,
    grant: AssistantDeviceGrant,
    approved: AssistantCycleOffer,
    committed: AtomicUsize,
    before_ack: Notify,
    release: Notify,
}

fn identity(member: &VerifiedUserMembership) -> ClientIdentity {
    let owner = PermissionTier::Owner;
    ClientIdentity {
        principal: Principal::trusted_ingress(
            PrincipalKind::Human,
            "device:phone",
            IngressSurface::Gateway,
            owner,
        ),
        tenant: Some(member.tenant.clone()),
        caps: caps_for_tier(owner),
        device: Some(member.device.clone()),
        authenticated_node: Some(member.node.clone()),
        authenticated_key_fingerprint: Some(member.key_fingerprint),
        actor: ApprovalActor::Operator {
            id: "device:phone".into(),
        },
        label: "phone".into(),
        zone: TrustZone::Remote,
        strength: AuthStrength::MutualTls,
        connection: ConnectionId::next(),
        agent: None,
    }
}

impl Fixture {
    fn new() -> TestResult<Arc<Self>> {
        let host_dir = tempfile::tempdir()?;
        let grants_dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let host = Arc::new(SessionHost::open(
            HostConfig::new(host_dir.path().to_owned()),
            Arc::new(NoTurns),
            Arc::new(MemoryTranscripts::new()),
            Arc::new(MemoryApprovals::new()),
        )?);
        let mut approved = offer();
        let instance = &mut approved.source.instance;
        instance.key.scope.issuer = instance.coordinator.node.clone();
        instance.key.scope.issuer_key_fingerprint = instance.coordinator.key_fingerprint;
        instance.coordinator.epoch = NonZeroU64::new(host.epoch()).ok_or("host epoch")?;
        approved.activity.instance = instance.clone();
        let member = VerifiedUserMembership {
            tenant: instance.key.scope.tenant.clone(),
            user_id: instance.key.scope.user_id.clone(),
            device: DeviceId::try_from_str("phone")?,
            node: NodeId::try_from_str("phone-node")?,
            key_fingerprint: [17; 32],
            issued_revision: 1,
        };
        approved.source.user_message = canonical_persistent_uia_user_message_id(
            &instance.key,
            &identity(&member),
            &approved.source.client_request_id,
        )?;
        let roster = Arc::new(Member(member.clone()));
        let grants = Arc::new(PersonalUiaGrantStore::open(
            grants_dir.path(),
            instance.clone(),
            roster.clone(),
        )?);
        grants.grant(
            &member,
            None,
            approved.expires_at,
            &[
                Discover,
                ReadConversation,
                SendMessage,
                ObserveActivity,
                DelegateTasks,
            ],
        )?;
        let grant = grants
            .current_grant(instance, &member)?
            .ok_or("missing grant")?;
        host.install_user_memberships(roster)?;
        host.install_persistent_uia_admission(
            AssistantTrust {
                issuer: instance.key.scope.issuer.clone(),
                issuer_key_fingerprint: instance.key.scope.issuer_key_fingerprint,
                coordinator: instance.coordinator.node.clone(),
                coordinator_key_fingerprint: instance.coordinator.key_fingerprint,
            },
            grants.clone(),
        )?;
        let catalog_path = host_dir.path().join("catalog");
        let transcript_path = host_dir.path().join("transcript");
        for path in [&catalog_path, &transcript_path] {
            std::fs::DirBuilder::new().mode(0o700).create(path)?;
        }
        let catalog = Arc::new(PersonalUiaCatalog::open(&catalog_path)?);
        catalog.compare_and_set(
            None,
            &PersonalUiaRecord {
                created_at: None,
                lifecycle: Default::default(),
                instance: instance.key.clone(),
                coordinator_node: instance.coordinator.node.clone(),
                coordinator_key: instance.coordinator.key_fingerprint,
                canonical_session: SessionId::new(),
                definition: DefinitionRef {
                    id: "fixture".into(),
                    revision: NonZeroU64::MIN,
                    digest: ContentDigest::of(b"fixture"),
                },
                config_revision: approved.source.config_revision,
                model_route: Some(PersonalUiaModelRoute {
                    provider: ProviderId::try_from_str("fixture-provider")?,
                    model: ModelId::try_from_str("fixture-model")?,
                }),
                profile_policy: None,
            },
        )?;
        let transcript = Arc::new(TranscriptStore::new(&transcript_path));
        host.install_persistent_uia_writers(catalog, vec![(instance.clone(), transcript)])?;
        assert!(!host.persistent_uia_job_status_available());
        host.install_persistent_uia_job_status(Arc::new(EmptyJobs))?;
        assert!(host.persistent_uia_job_status_available());
        approved.validate()?;
        Ok(Arc::new(Self {
            _host_dir: host_dir,
            _grants_dir: grants_dir,
            host,
            grants,
            grant,
            approved,
            committed: AtomicUsize::new(0),
            before_ack: Notify::new(),
            release: Notify::new(),
        }))
    }

    fn authorized(
        &self,
        gate: &CarrierDecisionGate,
        effect: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        gate(&mut || {
            self.grants
                .with_current_delivery(
                    &self.grant.instance,
                    &self.grant.member,
                    self.grant.revision,
                    self.grant.expires_at,
                    DelegateTasks,
                    &mut || effect().map_err(|_| HostError::Revoked),
                )
                .map_err(PortError::from)
        })
    }
}

// Exercise the real HostConnection admission on the unbound transport.
// The grant document alone must never suffice to admit it.
impl PersonalUiaSubmitPort for Fixture {
    fn submit(
        &self,
        _: Arc<HostConnection>,
        _: AssistantSubmitHorizon,
        _: AssistantSubmitRequest,
    ) -> PortFuture<'_, AssistantSubmitOutcome> {
        Box::pin(async { Err(PortError::Revoked) })
    }

    fn cycle_start_available(&self) -> bool {
        true
    }

    fn cycle_preview(
        &self,
        connection: Arc<HostConnection>,
        source: AssistantOwnerWorkReference,
    ) -> PortFuture<'_, (AssistantCycleOffer, AssistantDeliveryGuard)> {
        Box::pin(async move {
            self.approved
                .validate_for(&source)
                .map_err(|_| PortError::NotFound)?;
            let (_, guard) = connection.admit_personal_cycle(&source).await?;
            Ok((self.approved.clone(), guard))
        })
    }
}

struct OfflinePort {
    reader: Reader,
    fixture: Arc<Fixture>,
    pause_before_ack: bool,
}

impl OfflinePort {
    fn gate(&self) -> Result<CarrierDecisionGate, PortError> {
        self.reader
            .delivery
            .as_ref()
            .and_then(|slot| slot.get())
            .cloned()
            .ok_or(PortError::Revoked)
    }
}

impl AssistantPresentationPort for OfflinePort {
    fn presentation(
        &self,
        _: AssistantInstanceId,
    ) -> PortFuture<'_, AssistantPresentationSnapshot> {
        Box::pin(async { Err(PortError::NotFound) })
    }

    fn cycle_start_available(&self) -> bool {
        self.reader.cycle_start_available()
    }

    fn cycle_preview(
        &self,
        source: AssistantOwnerWorkReference,
    ) -> PortFuture<'_, PrivateResponse<AssistantCyclePreview>> {
        Box::pin(async move {
            let visit = self.reader.cycle_proof.begin()?;
            let fixture = self.fixture.clone();
            let gate = self.gate()?;
            fixture.authorized(&gate, &mut || Ok(()))?;
            let issued = Issued::new(&source, fixture.approved.clone())?;
            Ok(PrivateResponse {
                value: issued.preview.clone(),
                guard: PrivateResponseGuard::new(move |transmit| {
                    fixture.authorized(&gate, &mut || visit.deliver(&issued, transmit))
                }),
            })
        })
    }

    fn cycle_start(
        &self,
        preview: AssistantCyclePreview,
    ) -> PortFuture<'_, PrivateResponse<AssistantCycleStartReply>> {
        Box::pin(async move {
            let offer = self.reader.cycle_proof.consume(&preview)?;
            let fixture = self.fixture.clone();
            let gate = self.gate()?;
            let mut state = AssistantCycleStartState::AlreadyAdmitted;
            fixture.authorized(&gate, &mut || {
                if offer != fixture.approved {
                    return Err(PortError::NotFound);
                }
                if fixture.committed.fetch_add(1, Ordering::AcqRel) == 0 {
                    state = AssistantCycleStartState::Admitted;
                }
                Ok(())
            })?;
            if self.pause_before_ack {
                fixture.before_ack.notify_one();
                fixture.release.notified().await;
            }
            Ok(PrivateResponse {
                value: AssistantCycleStartReply { offer, state },
                guard: PrivateResponseGuard::new(move |transmit| {
                    fixture.authorized(&gate, transmit)
                }),
            })
        })
    }
}

enum Endpoint {
    UnboundReader,
    Offline,
    LoseAck,
}

struct Client {
    socket: Socket,
    server: tokio::task::JoinHandle<harw_session_ws::ConnectionEnd>,
}

impl Client {
    async fn open(fixture: &Arc<Fixture>, endpoint: Endpoint) -> TestResult<Self> {
        let session = Arc::new(fixture.host.connect(identity(&fixture.grant.member))?);
        let gate = Arc::new(OnceLock::new());
        let reader = Reader::new(
            session.clone(),
            fixture.host.clone(),
            Some(Mount {
                port: fixture.clone(),
            }),
            Some(gate.clone()),
        );
        let port: Arc<dyn AssistantPresentationPort> = match endpoint {
            Endpoint::UnboundReader => Arc::new(reader),
            Endpoint::Offline | Endpoint::LoseAck => Arc::new(OfflinePort {
                reader,
                fixture: fixture.clone(),
                pause_before_ack: matches!(endpoint, Endpoint::LoseAck),
            }),
        };
        let ports = Ports::assistant_with_carrier_gate(session, port, move |bound| {
            let _ = gate.set(bound);
        });
        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let service = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
        let server = tokio::spawn(serve_scoped_connection_until(
            service,
            ports,
            WsLimits::default(),
            std::future::pending(),
            |method| ClientChannel::Assistant.session_method_allowed(method),
        ));
        let socket = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
        Ok(Self { socket, server })
    }

    async fn send(&mut self, id: &str, method: &str, params: Value) -> TestResult {
        let frame = encode_request(&RequestEnvelope {
            jsonrpc: "2.0".into(),
            id: id.into(),
            method: method.into(),
            params,
            protocol: ProtocolVersion::default(),
        })?;
        self.socket.send(frame).await?;
        Ok(())
    }

    async fn rpc(&mut self, id: &str, method: &str, params: Value) -> TestResult<ResponseEnvelope> {
        self.send(id, method, params).await?;
        let frame = tokio::time::timeout(Duration::from_secs(5), self.socket.next())
            .await?
            .ok_or("missing response")??;
        let Inbound::Response(reply) = decode(frame, &WsLimits::default())? else {
            return Err("expected correlated RPC response".into());
        };
        assert_eq!(reply.id, id);
        Ok(reply)
    }

    async fn hello(&mut self, caps: ClientCaps, features: &[&str]) -> TestResult<ResponseEnvelope> {
        let hello = HelloParams {
            wire_minor: SESSION_WIRE_MINOR,
            client_label: "Harwness Assistant cycle start".into(),
            requested_caps: Some(caps),
            features: features.iter().map(|name| (*name).to_owned()).collect(),
        };
        self.rpc("1", METHOD_SESSION_HELLO, json!(hello)).await
    }

    async fn negotiated(fixture: &Arc<Fixture>, endpoint: Endpoint) -> TestResult<Self> {
        let mut client = Self::open(fixture, endpoint).await?;
        let hello = client.hello(CAPS, &[ASSISTANT_CYCLE_START_FEATURE]).await?;
        let ack: HelloAck = serde_json::from_value(hello.result.ok_or("no hello ack")?)?;
        assert_eq!(ack.host_epoch, fixture.host.epoch());
        assert_eq!(ack.granted, CAPS);
        assert_eq!(ack.features.as_slice(), [ASSISTANT_CYCLE_START_FEATURE]);
        Ok(client)
    }

    async fn preview(
        &mut self,
        approved: &AssistantCycleOffer,
    ) -> TestResult<AssistantCyclePreview> {
        let response = self
            .rpc("2", METHOD_ASSISTANT_CYCLE_PREVIEW, json!(approved.source))
            .await?;
        let preview: AssistantCyclePreview =
            serde_json::from_value(response.result.ok_or("preview refused")?)?;
        assert!(preview.offer == *approved);
        Ok(preview)
    }

    async fn disconnect(self) -> TestResult {
        drop(self.socket);
        tokio::time::timeout(Duration::from_secs(5), self.server).await??;
        Ok(())
    }
}

#[tokio::test]
async fn cycle_websocket_requires_exact_hello_and_a_real_client_ingress() -> TestResult {
    let fixture = Fixture::new()?;
    for (caps, features) in [
        (ClientCaps::OBSERVE, vec![ASSISTANT_CYCLE_START_FEATURE]),
        (
            ClientCaps {
                approve: true,
                ..CAPS
            },
            vec![ASSISTANT_CYCLE_START_FEATURE],
        ),
        (
            CAPS,
            vec![ASSISTANT_CYCLE_START_FEATURE, ASSISTANT_ACTIVITY_FEATURE],
        ),
    ] {
        let mut client = Client::open(&fixture, Endpoint::UnboundReader).await?;
        assert!(client.hello(caps, &features).await?.error.is_some());
        client.disconnect().await?;
    }
    let mut client = Client::negotiated(&fixture, Endpoint::UnboundReader).await?;
    let result = client
        .rpc(
            "2",
            METHOD_ASSISTANT_CYCLE_PREVIEW,
            json!(fixture.approved.source),
        )
        .await?;
    assert!(result.error.is_some() && result.result.is_none());
    assert_eq!(fixture.committed.load(Ordering::Acquire), 0);
    client.disconnect().await
}

#[tokio::test]
async fn cycle_websocket_spends_one_exact_proof_on_its_issuing_carrier() -> TestResult {
    let fixture = Fixture::new()?;
    let mut first = Client::negotiated(&fixture, Endpoint::Offline).await?;
    let preview = first.preview(&fixture.approved).await?;
    let mut second = Client::negotiated(&fixture, Endpoint::Offline).await?;
    let other = second.preview(&fixture.approved).await?;
    assert!(preview.proof != other.proof);
    let cross = second
        .rpc("3", METHOD_ASSISTANT_CYCLE_START, json!(preview))
        .await?;
    assert!(cross.error.is_some());
    let spent = second
        .rpc("4", METHOD_ASSISTANT_CYCLE_START, json!(other))
        .await?;
    assert!(spent.error.is_some());
    assert_eq!(fixture.committed.load(Ordering::Acquire), 0);
    let result = first
        .rpc("3", METHOD_ASSISTANT_CYCLE_START, json!(preview))
        .await?;
    let reply: AssistantCycleStartReply = serde_json::from_value(result.result.ok_or("start")?)?;
    reply.validate_for(&preview)?;
    assert!(reply.state == AssistantCycleStartState::Admitted);
    let repeated = first
        .rpc("4", METHOD_ASSISTANT_CYCLE_START, json!(preview))
        .await?;
    assert!(repeated.error.is_some());
    assert_eq!(fixture.committed.load(Ordering::Acquire), 1);
    first.disconnect().await?;
    second.disconnect().await
}

#[tokio::test]
async fn cycle_websocket_does_not_transfer_a_committed_proof_after_lost_ack() -> TestResult {
    let fixture = Fixture::new()?;
    let mut client = Client::negotiated(&fixture, Endpoint::LoseAck).await?;
    let preview = client.preview(&fixture.approved).await?;
    client
        .send("3", METHOD_ASSISTANT_CYCLE_START, json!(preview))
        .await?;
    tokio::time::timeout(Duration::from_secs(5), fixture.before_ack.notified()).await?;
    drop(client.socket);
    fixture.release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), client.server).await??;
    assert_eq!(fixture.committed.load(Ordering::Acquire), 1);

    let mut fresh = Client::negotiated(&fixture, Endpoint::Offline).await?;
    let _fresh_preview = fresh.preview(&fixture.approved).await?;
    let replay = fresh
        .rpc("3", METHOD_ASSISTANT_CYCLE_START, json!(preview))
        .await?;
    assert!(replay.error.is_some());
    assert_eq!(fixture.committed.load(Ordering::Acquire), 1);
    fresh.disconnect().await
}

#[tokio::test]
async fn cycle_websocket_rechecks_the_device_grant_after_preview() -> TestResult {
    let fixture = Fixture::new()?;
    let mut client = Client::negotiated(&fixture, Endpoint::Offline).await?;
    let preview = client.preview(&fixture.approved).await?;
    fixture
        .grants
        .revoke(&fixture.grant.member.device, fixture.grant.revision)?;
    let result = client
        .rpc("3", METHOD_ASSISTANT_CYCLE_START, json!(preview))
        .await?;
    assert!(result.error.is_some() && result.result.is_none());
    assert_eq!(fixture.committed.load(Ordering::Acquire), 0);
    client.disconnect().await
}

#[tokio::test]
async fn persona_revision_requires_onion_ingress_even_with_an_exact_grant_and_socket() -> TestResult
{
    use harw_protocol::{
        channel::ASSISTANT_PERSONA_REVISION_FEATURE,
        methods::METHOD_ASSISTANT_PERSONA_REVISION,
        uia::{
            AssistantCapability::ReadPersonaRevision, AssistantPersonaRevisionReply,
            AssistantPersonaRevisionRequest,
        },
    };
    use harw_session_host::AssistantPresentationProvider;

    struct Provider(AtomicUsize);

    impl AssistantPresentationProvider for Provider {
        fn read_presentation(
            &self,
            _: &AssistantInstanceRef,
            _: &VerifiedUserMembership,
            _: bool,
        ) -> Result<Option<AssistantPresentationSnapshot>, HostError> {
            panic!("must not fall back to presentation")
        }

        fn persona_revision_available(&self) -> bool {
            true
        }

        fn read_persona_revision(
            &self,
            request: &AssistantPersonaRevisionRequest,
            _: &PersonalUiaRecord,
            _: &VerifiedUserMembership,
        ) -> Result<Option<AssistantPersonaRevisionReply>, HostError> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(Some(AssistantPersonaRevisionReply {
                instance: request.instance.clone(),
                config_revision: request.config_revision,
                definition: request.definition.clone(),
                display_name: "Fixture".into(),
                persona_revision: 1,
            }))
        }
    }

    let fixture = Fixture::new()?;
    let grant = &fixture.grant;
    fixture.grants.grant(
        &grant.member,
        Some(grant.revision),
        grant.expires_at,
        &[Discover, ReadPersonaRevision],
    )?;
    let provider = Arc::new(Provider(AtomicUsize::new(0)));
    fixture
        .host
        .install_persistent_uia_presentation(provider.clone())?;
    assert!(fixture.host.persistent_uia_persona_revision_available());
    let mut client = Client::open(&fixture, Endpoint::UnboundReader).await?;
    let hello = client
        .hello(ClientCaps::OBSERVE, &[ASSISTANT_PERSONA_REVISION_FEATURE])
        .await?;
    let ack: HelloAck = serde_json::from_value(hello.result.ok_or("no hello ack")?)?;
    assert_eq!(
        ack.features.as_slice(),
        [ASSISTANT_PERSONA_REVISION_FEATURE]
    );
    assert_eq!(ack.granted, ClientCaps::OBSERVE);
    let request = AssistantPersonaRevisionRequest {
        instance: grant.instance.clone(),
        config_revision: fixture.approved.source.config_revision,
        definition: DefinitionRef {
            id: "fixture".into(),
            revision: NonZeroU64::MIN,
            digest: ContentDigest::of(b"fixture"),
        },
    };
    request.validate()?;
    let result = client
        .rpc("2", METHOD_ASSISTANT_PERSONA_REVISION, json!(request))
        .await?;
    assert!(result.error.is_some() && result.result.is_none());
    assert_eq!(provider.0.load(Ordering::Relaxed), 0);
    client.disconnect().await
}
