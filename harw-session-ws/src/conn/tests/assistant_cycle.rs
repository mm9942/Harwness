//! Exercise the real scoped driver, including the private socket write guard.

use std::num::{NonZeroU32, NonZeroU64};

use harw_protocol::channel::{
    ASSISTANT_CYCLE_START_FEATURE as CYCLE, ASSISTANT_HISTORY_FEATURE, ASSISTANT_SUBMIT_FEATURE,
    ClientChannel, MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES as LIMIT,
};
use harw_protocol::methods::{
    METHOD_ASSISTANT_CYCLE_PREVIEW as PREVIEW, METHOD_ASSISTANT_CYCLE_START as START,
    METHOD_ASSISTANT_HISTORY, METHOD_ASSISTANT_SUBMIT,
};
use harw_protocol::uia::{
    AssistantCycleOffer, AssistantCyclePreview, AssistantCycleStartReply, AssistantCycleStartState,
    AssistantInstanceId, AssistantInstanceKey, AssistantInstanceRef, AssistantJobStatusRequest,
    AssistantOwnerWorkReference, AssistantPresentationSnapshot, AssistantScope, CoordinatorRef,
};
use harw_types::{ContentDigest, ItemId, NodeId, TenantId, WorkId};
use serde_json::{Value, json};

use super::*;
use crate::dispatch::AssistantPresentationPort;
use crate::response_guard::{PrivateResponse, PrivateResponseGuard};

const CAPS: ClientCaps = ClientCaps {
    observe: true,
    steer: true,
    ..ClientCaps::NONE
};

fn fixture() -> TestResult<AssistantCyclePreview> {
    let source = AssistantOwnerWorkReference {
        version: AssistantOwnerWorkReference::VERSION,
        instance: AssistantInstanceRef {
            key: AssistantInstanceKey {
                scope: AssistantScope {
                    issuer: NodeId::try_from_str("hub")?,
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
        client_request_id: ItemId::try_from_str("request-42")?,
        user_message: ItemId::try_from_str("user-42")?,
        assistant_message: ItemId::try_from_str("assistant-42")?,
        text_digest: ContentDigest::of(b"original"),
    };
    let preview = AssistantCyclePreview {
        offer: AssistantCycleOffer {
            activity: AssistantJobStatusRequest {
                instance: source.instance.clone(),
                config_revision: source.config_revision,
                trigger_id: WorkId::try_from_str("weekly-review")?,
                work_id: WorkId::try_from_str("trigger-01")?,
            },
            source,
            approval_digest: ContentDigest::of(b"reviewed"),
            due_at: jiff::Timestamp::UNIX_EPOCH,
            expires_at: jiff::Timestamp::MAX,
            token_budget: NonZeroU64::MIN,
            read_targets: NonZeroU32::MIN,
            checks: NonZeroU32::MIN,
        },
        proof: ContentDigest::of(b"one visit"),
    };
    preview.validate()?;
    Ok(preview)
}

#[derive(Default)]
struct Reader {
    enabled: AtomicBool,
    previews: AtomicUsize,
    starts: AtomicUsize,
    writes: Arc<AtomicUsize>,
    revoked: Arc<AtomicBool>,
    mismatch: AtomicBool,
}

impl Reader {
    fn private<T>(&self, value: T) -> PrivateResponse<T> {
        let revoked = self.revoked.clone();
        let writes = self.writes.clone();
        PrivateResponse {
            value,
            guard: PrivateResponseGuard::new(move |write| {
                if revoked.load(Ordering::Acquire) {
                    return Err(PortError::Revoked);
                }
                writes.fetch_add(1, Ordering::Relaxed);
                write()
            }),
        }
    }
}

impl AssistantPresentationPort for Reader {
    fn presentation(
        &self,
        _: AssistantInstanceId,
    ) -> PortFuture<'_, AssistantPresentationSnapshot> {
        Box::pin(async { Err(PortError::NotFound) })
    }

    fn cycle_start_available(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    fn cycle_preview(
        &self,
        _: AssistantOwnerWorkReference,
    ) -> PortFuture<'_, PrivateResponse<AssistantCyclePreview>> {
        self.previews.fetch_add(1, Ordering::Relaxed);
        Box::pin(async { Ok(self.private(fixture().map_err(|_| PortError::NotFound)?)) })
    }

    fn cycle_start(
        &self,
        preview: AssistantCyclePreview,
    ) -> PortFuture<'_, PrivateResponse<AssistantCycleStartReply>> {
        self.starts.fetch_add(1, Ordering::Relaxed);
        Box::pin(async move {
            if preview != fixture().map_err(|_| PortError::NotFound)? {
                return Err(PortError::Denied("private proof detail".into()));
            }
            let mut offer = preview.offer;
            if self.mismatch.load(Ordering::Acquire) {
                offer.approval_digest = ContentDigest::of(b"different approval");
            }
            Ok(self.private(AssistantCycleStartReply {
                offer,
                state: AssistantCycleStartState::AlreadyAdmitted,
            }))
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

async fn connect(granted: ClientCaps, bound: bool) -> Rig {
    let (client, server) = tokio::io::duplex(16 * 1024);
    let client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
    let server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
    let session = Arc::new(FakePort {
        sources: Mutex::new(Vec::new()),
        history: Vec::new(),
        release: Arc::new(Notify::new()),
        hello_caps: granted,
        hellos: AtomicUsize::new(0),
        creates: AtomicUsize::new(0),
        file_pulls: AtomicUsize::new(0),
    });
    let reader = Arc::new(Reader::default());
    reader.enabled.store(true, Ordering::Release);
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
        "client_label": "cycle", "wire_minor": 1,
        "features": [CYCLE], "requested_caps": CAPS,
    })
}

async fn call(client: &mut Client, method: &str, params: Value) -> TestResult<ResponseEnvelope> {
    client.send(request("cycle", method, params)?).await?;
    let reply = response(client).await?;
    assert_eq!(reply.id, "cycle");
    assert!(serde_json::to_vec(&reply)?.len() <= LIMIT);
    Ok(reply)
}

async fn open() -> TestResult<Rig> {
    let mut rig = connect(CAPS, true).await;
    let reply = call(&mut rig.client, METHOD_SESSION_HELLO, hello()).await?;
    let ack: HelloAck = serde_json::from_value(reply.result.ok_or("missing hello")?)?;
    assert_eq!(ack.granted, CAPS);
    assert_eq!(ack.features, vec![CYCLE]);
    Ok(rig)
}

fn refused(reply: ResponseEnvelope, code: i32) {
    assert!(reply.result.is_none());
    assert_eq!(reply.error.map(|err| err.code), Some(code));
}

#[tokio::test]
async fn cycle_requires_exclusive_feature_bound_carrier_and_exact_caps() -> TestResult {
    let mut regular = harness(WsLimits::default(), 0, 1).await;
    refused(
        call(&mut regular.client, METHOD_SESSION_HELLO, hello()).await?,
        error_codes::DENIED,
    );
    say_hello(&mut regular.client).await?;
    for method in [PREVIEW, START] {
        refused(
            call(&mut regular.client, method, json!({})).await?,
            error_codes::METHOD_NOT_FOUND,
        );
    }

    let broad = CAPS.with(ClientCaps::GATEWAY_READ);
    for (caps, bound) in [(CAPS, false), (ClientCaps::OBSERVE, true), (broad, true)] {
        let mut rig = connect(caps, bound).await;
        refused(
            call(&mut rig.client, METHOD_SESSION_HELLO, hello()).await?,
            error_codes::DENIED,
        );
    }
    let mut rig = connect(CAPS, true).await;
    for caps in [json!(null), json!(ClientCaps::OBSERVE), json!(broad)] {
        let mut offer = hello();
        offer["requested_caps"] = caps;
        refused(
            call(&mut rig.client, METHOD_SESSION_HELLO, offer).await?,
            error_codes::DENIED,
        );
    }
    for extra in [
        CYCLE,
        ASSISTANT_HISTORY_FEATURE,
        ASSISTANT_SUBMIT_FEATURE,
        "other",
    ] {
        let mut offer = hello();
        offer["features"] = json!([CYCLE, extra]);
        refused(
            call(&mut rig.client, METHOD_SESSION_HELLO, offer).await?,
            error_codes::DENIED,
        );
    }
    rig.reader.enabled.store(false, Ordering::Release);
    refused(
        call(&mut rig.client, METHOD_SESSION_HELLO, hello()).await?,
        error_codes::DENIED,
    );
    assert_eq!(rig.reader.previews.load(Ordering::Relaxed), 0);
    Ok(())
}

#[tokio::test]
async fn cycle_guards_both_private_writes_and_allows_only_one_confirmation() -> TestResult {
    let mut rig = open().await?;
    for method in [METHOD_ASSISTANT_SUBMIT, METHOD_ASSISTANT_HISTORY] {
        refused(
            call(&mut rig.client, method, json!({})).await?,
            error_codes::DENIED,
        );
    }
    let preview = fixture()?;
    let reply = call(&mut rig.client, PREVIEW, json!(preview.offer.source)).await?;
    assert_eq!(reply.result, Some(json!(preview)));
    let first = rig.reader.writes.load(Ordering::Relaxed);
    assert!(first > 0);
    let reply = call(&mut rig.client, START, json!(preview)).await?;
    let answer: AssistantCycleStartReply =
        serde_json::from_value(reply.result.ok_or("missing reply")?)?;
    answer.validate_for(&preview)?;
    assert!(answer.state == AssistantCycleStartState::AlreadyAdmitted);
    assert!(rig.reader.writes.load(Ordering::Relaxed) > first);
    refused(
        call(&mut rig.client, START, json!(preview)).await?,
        error_codes::DENIED,
    );
    assert_eq!(rig.reader.starts.load(Ordering::Relaxed), 1);
    Ok(())
}

#[tokio::test]
async fn cycle_invalid_or_mismatched_data_never_echoes_a_private_result() -> TestResult {
    let preview = fixture()?;
    let mut rig = open().await?;
    refused(
        call(&mut rig.client, START, json!(preview)).await?,
        error_codes::DENIED,
    );
    assert_eq!(rig.reader.starts.load(Ordering::Relaxed), 0);

    let mut rig = open().await?;
    let mut invalid = json!(preview.offer.source);
    invalid["version"] = json!(2);
    refused(
        call(&mut rig.client, PREVIEW, invalid).await?,
        error_codes::INVALID_PARAMS,
    );
    assert_eq!(rig.reader.previews.load(Ordering::Relaxed), 0);

    let mut rig = open().await?;
    let mut other = preview.offer.source.clone();
    other.text_digest = ContentDigest::of(b"another source");
    refused(
        call(&mut rig.client, PREVIEW, json!(other)).await?,
        error_codes::NOT_FOUND,
    );
    assert_eq!(rig.reader.writes.load(Ordering::Relaxed), 0);

    for mode in 0..5 {
        let mut rig = open().await?;
        let source = json!(preview.offer.source);
        assert!(
            call(&mut rig.client, PREVIEW, source)
                .await?
                .result
                .is_some()
        );
        let mut params = json!(preview);
        let (code, calls) = match mode {
            0 => {
                params["offer"]["workspace"] = json!("private path");
                (error_codes::INVALID_PARAMS, 0)
            }
            1 => {
                params["offer"]["read_targets"] = json!(65);
                (error_codes::INVALID_PARAMS, 0)
            }
            2 => {
                params["proof"] = json!(ContentDigest::of(b"incorrect"));
                (error_codes::DENIED, 1)
            }
            3 => {
                rig.reader.mismatch.store(true, Ordering::Release);
                (error_codes::NOT_FOUND, 1)
            }
            _ => {
                rig.reader.enabled.store(false, Ordering::Release);
                (error_codes::DENIED, 0)
            }
        };
        let reply = call(&mut rig.client, START, params).await?;
        assert!(!serde_json::to_string(&reply)?.contains("private"));
        refused(reply, code);
        rig.reader.enabled.store(true, Ordering::Release);
        refused(
            call(&mut rig.client, START, json!(preview)).await?,
            error_codes::DENIED,
        );
        assert_eq!(rig.reader.starts.load(Ordering::Relaxed), calls);
    }
    Ok(())
}

#[tokio::test]
async fn cycle_rechecks_the_private_guard_at_the_socket_for_each_step() -> TestResult {
    let preview = fixture()?;
    for method in [PREVIEW, START] {
        let mut rig = open().await?;
        let mut params = json!(preview.offer.source);
        if method == START {
            assert!(
                call(&mut rig.client, PREVIEW, params)
                    .await?
                    .result
                    .is_some()
            );
            params = json!(preview);
        }
        let before = rig.reader.writes.load(Ordering::Relaxed);
        rig.reader.revoked.store(true, Ordering::Release);
        rig.client.send(request("revoked", method, params)?).await?;
        let end = tokio::time::timeout(Duration::from_secs(2), rig.server).await??;
        assert_eq!(end, ConnectionEnd::Closed(CloseReason::Revoked));
        assert_eq!(rig.reader.writes.load(Ordering::Relaxed), before);
    }
    Ok(())
}

#[tokio::test]
async fn cycle_counts_full_request_and_reply_envelopes() -> TestResult {
    let preview = fixture()?;
    for method in [PREVIEW, START] {
        let mut rig = open().await?;
        let mut params = json!(preview.offer.source);
        if method == START {
            assert!(
                call(&mut rig.client, PREVIEW, params)
                    .await?
                    .result
                    .is_some()
            );
            params = json!(preview);
        }
        let mut text = request("size", method, params)?.into_text()?.to_string();
        text.push_str(&" ".repeat(LIMIT + 1 - text.len()));
        rig.client.send(Message::text(text)).await?;
        assert!(matches!(
            receive(&mut rig.client).await?,
            Received::Closed(Some(code)) if code == CloseReason::MessageTooBig.code()
        ));
        assert_eq!(rig.reader.starts.load(Ordering::Relaxed), 0);
    }
    let mut rig = open().await?;
    let params = json!(preview.offer.source);
    let overhead = request("", PREVIEW, params.clone())?.len();
    let id = "x".repeat(LIMIT - overhead);
    rig.client.send(request(&id, PREVIEW, params)?).await?;
    let reply = response(&mut rig.client).await?;
    assert_eq!(reply.id, id);
    assert!(serde_json::to_vec(&reply)?.len() <= LIMIT);
    refused(reply, error_codes::INTERNAL);
    assert_eq!(rig.reader.writes.load(Ordering::Relaxed), 0);
    Ok(())
}
