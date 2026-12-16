//! Optional, read-only continuation on the dedicated Assistant carrier.

use std::{
    num::NonZeroU64,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    task::Poll,
};

use harw_protocol::uia::{
    AssistantHistoryRole, AssistantInstanceKey, AssistantInstanceRef, AssistantScope,
    CoordinatorRef, MAX_ASSISTANT_HISTORY_TEXT_BYTES,
};
use harw_types::{NodeId, TenantId};

use super::*;

const OFFER: &[&str] = &[ASSISTANT_HISTORY_FEATURE, ASSISTANT_HISTORY_PART_FEATURE];

fn selector() -> Value {
    json!({
        "instance_id": "uia-1", "config_revision": 1, "item_id": "message-1",
        "role": "assistant", "offset": 16384,
    })
}

struct Reader {
    history: AtomicBool,
    parts: AtomicBool,
    calls: AtomicUsize,
    live: Arc<AtomicBool>,
    reply: Mutex<AssistantHistoryPart>,
}

impl Reader {
    fn new() -> TestResult<Arc<Self>> {
        let reply = AssistantHistoryPart {
            instance: AssistantInstanceRef {
                key: AssistantInstanceKey {
                    scope: AssistantScope {
                        issuer: ctx(NodeId::try_from_str("node"), "issuer")?,
                        issuer_key_fingerprint: [1; 32],
                        tenant: ctx(TenantId::try_from_str("tenant"), "tenant")?,
                        user_id: "member".into(),
                    },
                    instance_id: ctx(AssistantInstanceId::parse("uia-1"), "instance")?,
                },
                coordinator: CoordinatorRef {
                    node: ctx(NodeId::try_from_str("node"), "coordinator")?,
                    key_fingerprint: [1; 32],
                    epoch: NonZeroU64::MIN,
                },
            },
            config_revision: NonZeroU64::MIN,
            item_id: ctx(ItemId::try_from_str("message-1"), "item")?,
            role: AssistantHistoryRole::Assistant,
            offset: 16384,
            text: "Rest".into(),
            has_more: false,
        };
        ctx(reply.validate(), "fixture part")?;
        Ok(Arc::new(Self {
            history: AtomicBool::new(true),
            parts: AtomicBool::new(true),
            calls: AtomicUsize::new(0),
            live: Arc::new(AtomicBool::new(true)),
            reply: Mutex::new(reply),
        }))
    }
}

impl AssistantPresentationPort for Reader {
    fn presentation(
        &self,
        _: AssistantInstanceId,
    ) -> PortFuture<'_, AssistantPresentationSnapshot> {
        Box::pin(async { Err(PortError::NotFound) })
    }

    fn history_available(&self) -> bool {
        self.history.load(Ordering::Acquire)
    }

    fn history_part_available(&self) -> bool {
        self.parts.load(Ordering::Acquire)
    }

    fn submit_available(&self) -> bool {
        true
    }

    fn history_part(
        &self,
        _: AssistantHistoryPartRequest,
    ) -> PortFuture<'_, PrivateResponse<AssistantHistoryPart>> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        Box::pin(async {
            let value = self.reply.lock().map_err(|_| PortError::Revoked)?.clone();
            let live = Arc::clone(&self.live);
            Ok(PrivateResponse {
                value,
                guard: PrivateResponseGuard::new(move |write| {
                    if !live.load(Ordering::Acquire) {
                        return Err(PortError::Revoked);
                    }
                    write()
                }),
            })
        })
    }
}

async fn hello(ports: &Ports, features: &[&str], caps: ClientCaps) -> TestResult<ResponseEnvelope> {
    let params = json!({
        "client_label": "fixture", "wire_minor": 1, "features": features, "requested_caps": caps,
    });
    plain(
        dispatch_ports(
            ports,
            ClientCaps::NONE,
            request(METHOD_SESSION_HELLO, params),
        )
        .await,
    )
}

#[tokio::test]
async fn history_part_requires_both_offers_history_and_current_read_access() -> TestResult {
    let reader = Reader::new()?;
    let session = Arc::new(FakePort::new(false)?);
    let ordinary = Ports::session_only(session.clone());
    let part = || request(METHOD_ASSISTANT_HISTORY_PART, selector());
    let reply = plain(dispatch_ports(&ordinary, ClientCaps::OBSERVE, part()).await)?;
    assert_eq!(error_code(&reply), Some(error_codes::METHOD_NOT_FOUND));
    assert!(session.calls().is_empty());

    for (available, offered) in [(true, &OFFER[..1]), (false, OFFER)] {
        reader.parts.store(available, Ordering::Release);
        let ports = Ports::assistant_only(session.clone(), reader.clone());
        let reply = hello(&ports, offered, ClientCaps::OBSERVE).await?;
        let ack: HelloAck = ctx(serde_json::from_value(reply.result.ok_or("hello")?), "ack")?;
        assert_eq!(ack.features, vec![ASSISTANT_HISTORY_FEATURE]);
        reader.parts.store(true, Ordering::Release);
        let reply = plain(dispatch_ports(&ports, ack.granted, part()).await)?;
        assert_eq!(error_code(&reply), Some(error_codes::DENIED));
    }

    for (history, offered, caps) in [
        (true, &OFFER[1..], ClientCaps::OBSERVE),
        (false, OFFER, ClientCaps::OBSERVE),
        (true, OFFER, ClientCaps::NONE),
    ] {
        reader.history.store(history, Ordering::Release);
        let ports = Ports::assistant_only(session.clone(), reader.clone());
        let reply = hello(&ports, offered, caps).await?;
        assert_eq!(error_code(&reply), Some(error_codes::DENIED));
    }

    reader.history.store(true, Ordering::Release);
    let ports = Ports::assistant_only(session, reader.clone());
    let reply = hello(&ports, OFFER, ClientCaps::OBSERVE).await?;
    let ack: HelloAck = ctx(serde_json::from_value(reply.result.ok_or("hello")?), "ack")?;
    assert_eq!(ack.features, OFFER);
    assert_eq!(ack.granted, ClientCaps::OBSERVE);
    for unavailable in [&reader.parts, &reader.history] {
        unavailable.store(false, Ordering::Release);
        let reply = plain(dispatch_ports(&ports, ack.granted, part()).await)?;
        assert_eq!(error_code(&reply), Some(error_codes::DENIED));
        unavailable.store(true, Ordering::Release);
    }
    let reply = plain(dispatch_ports(&ports, ClientCaps::NONE, part()).await)?;
    assert_eq!(error_code(&reply), Some(error_codes::DENIED));
    assert_eq!(reader.calls.load(Ordering::Relaxed), 0);
    assert!(matches!(
        dispatch_ports(&ports, ack.granted, part()).await,
        Dispatched::GuardedResponse { response, .. } if response.error.is_none()
    ));
    assert_eq!(reader.calls.load(Ordering::Relaxed), 1);
    Ok(())
}

#[tokio::test]
async fn history_part_matches_every_selector_and_preserves_delivery_guard() -> TestResult {
    let reader = Reader::new()?;
    let ports =
        Ports::assistant_with_carrier_gate(Arc::new(FakePort::new(false)?), reader.clone(), |_| {});
    let offered = [
        ASSISTANT_HISTORY_FEATURE,
        ASSISTANT_SUBMIT_FEATURE,
        ASSISTANT_HISTORY_PART_FEATURE,
    ];
    let reply = hello(&ports, &offered, ASSISTANT_SUBMIT_CAPS).await?;
    let ack: HelloAck = ctx(serde_json::from_value(reply.result.ok_or("hello")?), "ack")?;
    assert_eq!(ack.features, offered);
    assert_eq!(ack.granted, ASSISTANT_SUBMIT_CAPS);
    let read = |params| {
        dispatch_ports(
            &ports,
            ack.granted,
            request(METHOD_ASSISTANT_HISTORY_PART, params),
        )
    };
    for (field, invalid) in [
        ("config_revision", json!(0)),
        ("offset", json!(-1)),
        ("submit_proof", json!("unexpected")),
    ] {
        let mut params = selector();
        params[field] = invalid;
        let reply = plain(read(params).await)?;
        assert_eq!(error_code(&reply), Some(error_codes::INVALID_PARAMS));
    }
    assert_eq!(reader.calls.load(Ordering::Relaxed), 0);

    let Dispatched::GuardedResponse { response, guard } = read(selector()).await else {
        return Err("unguarded or missing continuation".into());
    };
    let value = response.result.ok_or("missing history part")?;
    assert_eq!(value["text"], "Rest");
    assert_eq!(value["has_more"], false);
    assert!(value.get("submit_proof").is_none());
    assert!(matches!(
        guard.poll(|| Poll::<()>::Pending),
        Ok(Poll::Pending)
    ));
    reader.live.store(false, Ordering::Release);
    let mut wrote = false;
    assert!(matches!(
        guard.poll(|| {
            wrote = true;
            Poll::Ready(())
        }),
        Err(PortError::Revoked)
    ));
    assert!(!wrote);
    reader.live.store(true, Ordering::Release);

    for (field, other) in [
        ("instance_id", json!("uia-2")),
        ("config_revision", json!(2)),
        ("item_id", json!("message-2")),
        ("role", json!("user")),
        ("offset", json!(32768)),
    ] {
        let mut params = selector();
        params[field] = other;
        let reply = plain(read(params).await)?;
        assert_eq!(error_code(&reply), Some(error_codes::NOT_FOUND), "{field}");
        assert!(reply.result.is_none());
    }
    reader.reply.lock().map_err(|_| "reply")?.text =
        "x".repeat(MAX_ASSISTANT_HISTORY_TEXT_BYTES + 1);
    let reply = plain(read(selector()).await)?;
    assert_eq!(error_code(&reply), Some(error_codes::NOT_FOUND));
    assert!(reply.result.is_none());
    Ok(())
}
