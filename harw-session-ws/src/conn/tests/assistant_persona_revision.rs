//! Scoped Assistant sockets. Only the typed reader supplies fixture data.

use std::num::NonZeroU64;

use harw_protocol::channel::{
    ASSISTANT_PERSONA_REVISION_FEATURE as FEATURE, ASSISTANT_PRESENTATION_FEATURE, ClientChannel,
    MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES as LIMIT,
};
use harw_protocol::methods::{
    METHOD_ASSISTANT_DISCOVERY, METHOD_ASSISTANT_HISTORY,
    METHOD_ASSISTANT_PERSONA_REVISION as READ, METHOD_ASSISTANT_PRESENTATION,
    METHOD_ASSISTANT_SUBMIT, METHOD_ASSISTANT_WORK_DRIVER_STATUS,
};
use harw_protocol::uia::{
    AssistantInstanceId, AssistantInstanceKey, AssistantInstanceRef, AssistantPersonaRevisionReply,
    AssistantPersonaRevisionRequest, AssistantPresentationSnapshot, AssistantScope, CoordinatorRef,
    DefinitionRef,
};
use harw_types::{ContentDigest, NodeId, TenantId};
use serde_json::{Value, json};

use super::*;
use crate::dispatch::AssistantPresentationPort;
use crate::response_guard::{PrivateResponse, PrivateResponseGuard};

mod review;
mod setup;
mod workbench;

fn selector() -> TestResult<AssistantPersonaRevisionRequest> {
    Ok(AssistantPersonaRevisionRequest {
        instance: AssistantInstanceRef {
            key: AssistantInstanceKey {
                scope: AssistantScope {
                    issuer: NodeId::try_from_str("issuer")?,
                    issuer_key_fingerprint: [1; 32],
                    tenant: TenantId::try_from_str("tenant")?,
                    user_id: "member".into(),
                },
                instance_id: AssistantInstanceId::parse("uia-1")?,
            },
            coordinator: CoordinatorRef {
                node: NodeId::try_from_str("node")?,
                key_fingerprint: [2; 32],
                epoch: NonZeroU64::MIN,
            },
        },
        config_revision: NonZeroU64::MIN,
        definition: DefinitionRef {
            id: "fixture".into(),
            revision: NonZeroU64::MIN,
            digest: ContentDigest::of(b"fixture"),
        },
    })
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Base,
    Wait,
    Mismatch,
    Refuse,
    Withdraw,
    RevokeAtWrite,
}

struct Reader {
    mode: Mode,
    available: AtomicBool,
    reads: AtomicUsize,
    writes: Arc<AtomicUsize>,
    entered: Notify,
    release: Notify,
}

impl AssistantPresentationPort for Reader {
    fn presentation(
        &self,
        _: AssistantInstanceId,
    ) -> PortFuture<'_, AssistantPresentationSnapshot> {
        Box::pin(async { Err(PortError::NotFound) })
    }

    fn persona_revision_available(&self) -> bool {
        self.available.load(Ordering::Acquire)
    }

    fn setup_available(&self) -> bool {
        self.available.load(Ordering::Acquire)
    }

    fn learning_available(&self) -> bool {
        self.available.load(Ordering::Acquire)
    }

    fn learning(
        &self,
        request: harw_protocol::uia::AssistantLearningRequest,
    ) -> PortFuture<'_, PrivateResponse<harw_protocol::uia::AssistantLearningReply>> {
        review::read(self, request)
    }

    fn workbench_available(&self) -> bool {
        self.available.load(Ordering::Acquire)
    }

    fn workbench(
        &self,
        request: harw_protocol::uia::AssistantWorkbenchRequest,
    ) -> PortFuture<'_, PrivateResponse<harw_protocol::uia::AssistantWorkbenchReply>> {
        workbench::execute(self, request)
    }

    fn setup(
        &self,
        request: harw_protocol::uia::AssistantSetupRequest,
    ) -> PortFuture<'_, PrivateResponse<harw_protocol::uia::AssistantSetupReply>> {
        setup::read(self, request)
    }

    fn persona_revision(
        &self,
        request: AssistantPersonaRevisionRequest,
    ) -> PortFuture<'_, PrivateResponse<AssistantPersonaRevisionReply>> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        Box::pin(async move {
            let mode = self.mode;
            let mut value = AssistantPersonaRevisionReply {
                instance: request.instance,
                config_revision: request.config_revision,
                definition: request.definition,
                display_name: "M".repeat(80),
                persona_revision: 0,
            };
            match mode {
                Mode::Wait => {
                    self.entered.notify_one();
                    self.release.notified().await;
                    value.persona_revision = 7;
                }
                Mode::Mismatch => {
                    value.definition.digest = ContentDigest::of(b"another definition")
                }
                Mode::Withdraw => self.available.store(false, Ordering::Release),
                Mode::Refuse => return Err(PortError::Denied("private detail".into())),
                Mode::Base | Mode::RevokeAtWrite => {}
            }
            let writes = self.writes.clone();
            Ok(PrivateResponse {
                value,
                guard: PrivateResponseGuard::new(move |write| {
                    if mode == Mode::RevokeAtWrite {
                        return Err(PortError::Revoked);
                    }
                    writes.fetch_add(1, Ordering::Relaxed);
                    write()
                }),
            })
        })
    }
}

type Client = WebSocketStream<tokio::io::DuplexStream>;

struct Rig {
    client: Client,
    reader: Arc<Reader>,
    server: tokio::task::JoinHandle<ConnectionEnd>,
    _retire: watch::Sender<bool>,
}

async fn connect(mode: Mode, caps: ClientCaps, bound: bool) -> Rig {
    let (client, server) = tokio::io::duplex(16 * 1024);
    let client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
    let server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
    let session = Arc::new(FakePort {
        sources: Mutex::new(Vec::new()),
        history: Vec::new(),
        release: Arc::new(Notify::new()),
        hello_caps: caps,
        hellos: AtomicUsize::new(0),
        creates: AtomicUsize::new(0),
        file_pulls: AtomicUsize::new(0),
    });
    let reader = Arc::new(Reader {
        mode,
        available: AtomicBool::new(true),
        reads: AtomicUsize::new(0),
        writes: Arc::new(AtomicUsize::new(0)),
        entered: Notify::new(),
        release: Notify::new(),
    });
    let ports = if bound {
        Ports::assistant_with_carrier_gate(session, reader.clone(), |_| {})
    } else {
        Ports::assistant_only(session, reader.clone())
    };
    let (retire, live) = watch::channel(false);
    let server = tokio::spawn(crate::conn::serve_admitted_scoped_connection_until(
        server,
        ports,
        WsLimits::default(),
        Arc::new(TestAdmission(live)),
        |method| ClientChannel::Assistant.session_method_allowed(method),
    ));
    Rig {
        client,
        reader,
        server,
        _retire: retire,
    }
}

fn hello() -> Value {
    json!({
        "client_label": "fixture", "wire_minor": 1,
        "features": [FEATURE], "requested_caps": ClientCaps::OBSERVE,
    })
}

async fn call(client: &mut Client, method: &str, params: Value) -> TestResult<ResponseEnvelope> {
    client.send(request("query", method, params)?).await?;
    let reply = response(client).await?;
    assert_eq!(reply.id, "query");
    assert!(serde_json::to_vec(&reply)?.len() <= LIMIT);
    Ok(reply)
}

async fn open(mode: Mode) -> TestResult<Rig> {
    let mut rig = connect(mode, ClientCaps::OBSERVE, true).await;
    let reply = call(&mut rig.client, METHOD_SESSION_HELLO, hello()).await?;
    let ack: HelloAck = serde_json::from_value(reply.result.ok_or("missing hello")?)?;
    assert_eq!(ack.granted, ClientCaps::OBSERVE);
    assert_eq!(ack.features, vec![FEATURE]);
    Ok(rig)
}

fn refused(reply: ResponseEnvelope, code: i32) {
    assert!(reply.result.is_none());
    assert_eq!(reply.error.map(|err| err.code), Some(code));
}

#[tokio::test]
async fn persona_revision_requires_isolated_observe_and_a_bound_assistant_carrier() -> TestResult {
    let mut regular = harness(WsLimits::default(), 0, 1).await;
    refused(
        call(&mut regular.client, METHOD_SESSION_HELLO, hello()).await?,
        error_codes::DENIED,
    );
    say_hello(&mut regular.client).await?;
    refused(
        call(&mut regular.client, READ, json!(selector()?)).await?,
        error_codes::METHOD_NOT_FOUND,
    );

    for (caps, bound) in [(ClientCaps::OBSERVE, false), (ClientCaps::OPERATE, true)] {
        let mut rig = connect(Mode::Base, caps, bound).await;
        refused(
            call(&mut rig.client, METHOD_SESSION_HELLO, hello()).await?,
            error_codes::DENIED,
        );
    }
    let mut rig = connect(Mode::Base, ClientCaps::OBSERVE, true).await;
    refused(
        call(&mut rig.client, READ, json!({})).await?,
        error_codes::HELLO_REQUIRED,
    );
    for caps in [
        json!(null),
        json!(ClientCaps::NONE),
        json!(ClientCaps::OPERATE),
    ] {
        let mut offer = hello();
        offer["requested_caps"] = caps;
        refused(
            call(&mut rig.client, METHOD_SESSION_HELLO, offer).await?,
            error_codes::DENIED,
        );
    }
    for extra in [FEATURE, ASSISTANT_PRESENTATION_FEATURE, "unknown"] {
        let mut offer = hello();
        offer["features"] = json!([FEATURE, extra]);
        refused(
            call(&mut rig.client, METHOD_SESSION_HELLO, offer).await?,
            error_codes::DENIED,
        );
    }
    rig.reader.available.store(false, Ordering::Release);
    refused(
        call(&mut rig.client, METHOD_SESSION_HELLO, hello()).await?,
        error_codes::DENIED,
    );
    let mut presentation = hello();
    presentation["features"] = json!([ASSISTANT_PRESENTATION_FEATURE]);
    assert!(
        call(&mut rig.client, METHOD_SESSION_HELLO, presentation)
            .await?
            .result
            .is_some()
    );
    rig.reader.available.store(true, Ordering::Release);
    refused(
        call(&mut rig.client, READ, json!(selector()?)).await?,
        error_codes::DENIED,
    );
    assert_eq!(rig.reader.reads.load(Ordering::Relaxed), 0);
    Ok(())
}

#[tokio::test]
async fn persona_revision_reads_only_one_exact_pair_and_never_opens_other_methods() -> TestResult {
    let mut rig = open(Mode::Base).await?;
    let request = selector()?;
    for method in [
        METHOD_ASSISTANT_DISCOVERY,
        METHOD_ASSISTANT_PRESENTATION,
        METHOD_ASSISTANT_HISTORY,
        METHOD_ASSISTANT_SUBMIT,
        METHOD_ASSISTANT_WORK_DRIVER_STATUS,
    ] {
        refused(
            call(&mut rig.client, method, json!({})).await?,
            error_codes::DENIED,
        );
    }
    refused(
        call(&mut rig.client, METHOD_SESSION_LIST, json!({})).await?,
        error_codes::METHOD_NOT_FOUND,
    );
    let reply = call(&mut rig.client, READ, json!(request)).await?;
    let value: AssistantPersonaRevisionReply =
        serde_json::from_value(reply.result.ok_or("no revision")?)?;
    value.validate_for(&request)?;
    assert_eq!(value.persona_revision, 0);
    assert_eq!(value.display_name, "M".repeat(80));
    assert!(rig.reader.writes.load(Ordering::Relaxed) > 0);
    refused(
        call(&mut rig.client, READ, json!(request)).await?,
        error_codes::DENIED,
    );
    assert_eq!(rig.reader.reads.load(Ordering::Relaxed), 1);
    Ok(())
}

#[tokio::test]
async fn persona_revision_spends_the_visit_before_decoding_or_waiting_for_a_read() -> TestResult {
    let params = json!(selector()?);
    for key in ["config_revision", "device"] {
        let mut rig = open(Mode::Base).await?;
        let mut invalid = params.clone();
        invalid[key] = json!(0);
        refused(
            call(&mut rig.client, READ, invalid).await?,
            error_codes::INVALID_PARAMS,
        );
        refused(
            call(&mut rig.client, READ, params.clone()).await?,
            error_codes::DENIED,
        );
        assert_eq!(rig.reader.reads.load(Ordering::Relaxed), 0);
    }
    let mut rig = open(Mode::Wait).await?;
    rig.client
        .send(request("first", READ, params.clone())?)
        .await?;
    tokio::time::timeout(Duration::from_secs(2), rig.reader.entered.notified()).await?;
    refused(
        call(&mut rig.client, READ, params).await?,
        error_codes::DENIED,
    );
    rig.reader.release.notify_one();
    let reply = response(&mut rig.client).await?;
    assert_eq!(reply.id, "first");
    let value: AssistantPersonaRevisionReply =
        serde_json::from_value(reply.result.ok_or("no revision")?)?;
    value.validate_for(&selector()?)?;
    assert_eq!(value.persona_revision, 7);
    assert_eq!(rig.reader.reads.load(Ordering::Relaxed), 1);
    Ok(())
}

#[tokio::test]
async fn persona_revision_hides_mismatches_and_rechecks_delivery_at_the_socket() -> TestResult {
    let params = json!(selector()?);
    for (mode, code) in [
        (Mode::Mismatch, error_codes::NOT_FOUND),
        (Mode::Withdraw, error_codes::DENIED),
        (Mode::Refuse, error_codes::DENIED),
    ] {
        let mut rig = open(mode).await?;
        let reply = call(&mut rig.client, READ, params.clone()).await?;
        assert!(!serde_json::to_string(&reply)?.contains("private detail"));
        refused(reply, code);
        rig.reader.available.store(true, Ordering::Release);
        refused(
            call(&mut rig.client, READ, params.clone()).await?,
            error_codes::DENIED,
        );
        assert_eq!(rig.reader.reads.load(Ordering::Relaxed), 1);
        assert_eq!(rig.reader.writes.load(Ordering::Relaxed), 0);
    }
    let mut rig = open(Mode::RevokeAtWrite).await?;
    rig.client.send(request("revoked", READ, params)?).await?;
    let end = tokio::time::timeout(Duration::from_secs(2), rig.server).await??;
    assert_eq!(end, ConnectionEnd::Closed(CloseReason::Revoked));
    assert_eq!(rig.reader.reads.load(Ordering::Relaxed), 1);
    assert_eq!(rig.reader.writes.load(Ordering::Relaxed), 0);
    Ok(())
}

#[tokio::test]
async fn persona_revision_limits_both_complete_wire_envelopes() -> TestResult {
    let params = json!(selector()?);
    for (method, body) in [(METHOD_SESSION_HELLO, hello()), (READ, params.clone())] {
        let mut rig = if method == READ {
            open(Mode::Base).await?
        } else {
            connect(Mode::Base, ClientCaps::OBSERVE, true).await
        };
        let mut text = request("size", method, body)?.into_text()?.to_string();
        text.push_str(&" ".repeat(LIMIT + 1 - text.len()));
        rig.client.send(Message::text(text)).await?;
        assert!(matches!(
            receive(&mut rig.client).await?,
            Received::Closed(Some(code)) if code == CloseReason::MessageTooBig.code()
        ));
        assert_eq!(rig.reader.reads.load(Ordering::Relaxed), 0);
    }

    let mut rig = open(Mode::Base).await?;
    let id = "x".repeat(LIMIT - request("", READ, params.clone())?.len());
    rig.client.send(request(&id, READ, params)?).await?;
    let reply = response(&mut rig.client).await?;
    assert_eq!(reply.id, id);
    assert!(serde_json::to_vec(&reply)?.len() <= LIMIT);
    refused(reply, error_codes::INTERNAL);
    assert_eq!(rig.reader.writes.load(Ordering::Relaxed), 0);
    Ok(())
}
