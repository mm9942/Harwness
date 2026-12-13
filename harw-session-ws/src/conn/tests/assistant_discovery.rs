//! Discovery exercises the same scoped WebSocket driver and method table as the listener.
use std::num::NonZeroU64;

use harw_protocol::channel::{
    ASSISTANT_DISCOVERY_FEATURE, ASSISTANT_HISTORY_FEATURE, ASSISTANT_PRESENTATION_FEATURE,
    ClientChannel, MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES,
};
use harw_protocol::methods::{METHOD_ASSISTANT_DISCOVERY, METHOD_ASSISTANT_PRESENTATION};
use harw_protocol::uia::{
    AssistantAvailability, AssistantCapability, AssistantInstanceId, AssistantInstanceKey,
    AssistantInstanceRef, AssistantPresentationSnapshot, AssistantScope, CoordinatorRef,
    DefinitionRef, DiscoveryCursor, DiscoveryPage, DiscoveryRequest,
};
use harw_protocol::{ImageFormat, MediaRef};
use harw_types::{ContentDigest, NodeId, TenantId};
use serde_json::{Value, json};

use super::*;
use crate::dispatch::AssistantPresentationPort;

const PICKER: &[&str] = &[ASSISTANT_PRESENTATION_FEATURE, ASSISTANT_DISCOVERY_FEATURE];
type Client = WebSocketStream<tokio::io::DuplexStream>;

struct Reader {
    enabled: AtomicBool,
    calls: AtomicUsize,
    page: Mutex<DiscoveryPage>,
}

impl Reader {
    fn new(enabled: bool) -> TestResult<Arc<Self>> {
        let row = AssistantPresentationSnapshot {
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
            display_name: "Mira".into(),
            description: Some("private detail".into()),
            avatar: Some(MediaRef::new(
                ContentDigest::of(b"avatar"),
                ImageFormat::Png,
                32,
                1,
                1,
            )?),
            definition: DefinitionRef {
                id: "persona".into(),
                revision: NonZeroU64::MIN,
                digest: ContentDigest::of(b"definition"),
            },
            config_revision: NonZeroU64::MIN,
            availability: AssistantAvailability::Available,
            last_verified_unix: NonZeroU64::MIN,
            capabilities: vec![
                AssistantCapability::Discover,
                AssistantCapability::ReadConversation,
                AssistantCapability::SendMessage,
            ],
            unread_count: Some(5),
        };
        Ok(Arc::new(Self {
            enabled: AtomicBool::new(enabled),
            calls: AtomicUsize::new(0),
            page: Mutex::new(DiscoveryPage {
                entries: vec![row],
                next: Some(DiscoveryCursor::try_from("page-2".to_owned())?),
            }),
        }))
    }
}

impl AssistantPresentationPort for Reader {
    fn presentation(
        &self,
        _: AssistantInstanceId,
    ) -> PortFuture<'_, AssistantPresentationSnapshot> {
        Box::pin(async {
            self.page
                .lock()
                .await
                .entries
                .first()
                .cloned()
                .ok_or(PortError::NotFound)
        })
    }

    fn discovery_available(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    fn discover(&self, _: DiscoveryRequest) -> PortFuture<'_, DiscoveryPage> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        Box::pin(async { Ok(self.page.lock().await.clone()) })
    }
}

async fn connect(reader: Arc<Reader>) -> (Client, watch::Sender<bool>) {
    let (client_io, server_io) = tokio::io::duplex(16 * 1024);
    let client = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
    let server = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
    let session = Arc::new(FakePort {
        sources: Mutex::new(Vec::new()),
        history: Vec::new(),
        release: Arc::new(Notify::new()),
        hello_caps: ClientCaps::OBSERVE,
        hellos: AtomicUsize::new(0),
        creates: AtomicUsize::new(0),
        file_pulls: AtomicUsize::new(0),
    });
    let (retire, live) = watch::channel(false);
    let _server = tokio::spawn(crate::conn::serve_admitted_scoped_connection_until(
        server,
        Ports::assistant_only(session, reader),
        WsLimits::default(),
        Arc::new(TestAdmission(live)),
        |method| ClientChannel::Assistant.session_method_allowed(method),
    ));
    (client, retire)
}

async fn call(client: &mut Client, method: &str, params: Value) -> TestResult<ResponseEnvelope> {
    client.send(request("picker", method, params)?).await?;
    let reply = response(client).await?;
    assert_eq!(reply.id, "picker");
    assert!(serde_json::to_vec(&reply)?.len() <= MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES);
    Ok(reply)
}

async fn hello(
    client: &mut Client,
    features: &[&str],
    caps: ClientCaps,
) -> TestResult<ResponseEnvelope> {
    call(
        client,
        METHOD_SESSION_HELLO,
        json!({
            "client_label": "picker", "wire_minor": 1,
            "features": features, "requested_caps": caps,
        }),
    )
    .await
}

#[tokio::test]
async fn discovery_requires_both_sides_to_opt_in_and_keeps_legacy_presentation() -> TestResult {
    for (enabled, offered) in [(true, &PICKER[..1]), (false, PICKER)] {
        let reader = Reader::new(enabled)?;
        let (mut client, _retire) = connect(reader.clone()).await;
        let reply = hello(&mut client, offered, ClientCaps::OBSERVE).await?;
        let ack: HelloAck = serde_json::from_value(reply.result.ok_or("missing hello")?)?;
        assert_eq!(ack.features, vec![ASSISTANT_PRESENTATION_FEATURE]);
        reader.enabled.store(true, Ordering::Release);
        let reply = call(&mut client, METHOD_ASSISTANT_DISCOVERY, json!({})).await?;
        assert_eq!(reply.error.map(|err| err.code), Some(error_codes::DENIED));
        assert_eq!(reader.calls.load(Ordering::Relaxed), 0);
        let reply = call(
            &mut client,
            METHOD_ASSISTANT_PRESENTATION,
            json!({"instance_id": "uia-1"}),
        )
        .await?;
        assert!(reply.result.is_some());
    }
    Ok(())
}

#[tokio::test]
async fn discovery_rejects_mixed_channels_and_only_projects_authorized_rows() -> TestResult {
    let reader = Reader::new(true)?;
    let (mut client, _retire) = connect(reader.clone()).await;
    let reply = call(&mut client, METHOD_ASSISTANT_DISCOVERY, json!({})).await?;
    assert_eq!(
        reply.error.map(|err| err.code),
        Some(error_codes::HELLO_REQUIRED)
    );
    let mixed = [
        ASSISTANT_PRESENTATION_FEATURE,
        ASSISTANT_DISCOVERY_FEATURE,
        ASSISTANT_HISTORY_FEATURE,
    ];
    for (features, caps) in [
        (&PICKER[1..], ClientCaps::OBSERVE),
        (&mixed[..], ClientCaps::OBSERVE),
        (PICKER, ClientCaps::OPERATE),
    ] {
        let reply = hello(&mut client, features, caps).await?;
        assert_eq!(reply.error.map(|err| err.code), Some(error_codes::DENIED));
    }
    let reply = hello(&mut client, PICKER, ClientCaps::OBSERVE).await?;
    let ack: HelloAck = serde_json::from_value(reply.result.ok_or("missing hello")?)?;
    assert_eq!(
        ack.features,
        vec![ASSISTANT_PRESENTATION_FEATURE, ASSISTANT_DISCOVERY_FEATURE]
    );
    assert_eq!(ack.granted, ClientCaps::OBSERVE);
    for params in [
        json!({"owner": "other"}),
        json!({"limit": 0}),
        json!({"cursor": "../"}),
    ] {
        let reply = call(&mut client, METHOD_ASSISTANT_DISCOVERY, params).await?;
        assert_eq!(
            reply.error.map(|err| err.code),
            Some(error_codes::INVALID_PARAMS)
        );
    }
    assert_eq!(reader.calls.load(Ordering::Relaxed), 0);
    let params = json!({"limit": 1, "cursor": "page-1"});
    let reply = call(&mut client, METHOD_ASSISTANT_DISCOVERY, params.clone()).await?;
    let value = reply.result.ok_or("missing discovery page")?;
    let page: DiscoveryPage = serde_json::from_value(value.clone())?;
    page.validate_for(&serde_json::from_value(params)?)?;
    assert_eq!(
        page.next.as_ref().map(DiscoveryCursor::as_str),
        Some("page-2")
    );
    assert_eq!(page.entries.len(), 1);
    let row = page.entries.first().ok_or("missing row")?;
    assert_eq!(row.instance.key.instance_id.as_str(), "uia-1");
    assert_eq!(row.capabilities, vec![AssistantCapability::Discover]);
    for key in ["unread_count", "description", "avatar"] {
        assert!(value["entries"][0].get(key).is_none());
    }
    reader.enabled.store(false, Ordering::Release);
    let reply = call(&mut client, METHOD_ASSISTANT_DISCOVERY, json!({})).await?;
    assert_eq!(reply.error.map(|err| err.code), Some(error_codes::DENIED));
    assert_eq!(reader.calls.load(Ordering::Relaxed), 1);
    Ok(())
}

#[tokio::test]
async fn discovery_rejects_invalid_pages_and_limits_both_wire_directions() -> TestResult {
    let reader = Reader::new(true)?;
    let (mut client, _retire) = connect(reader.clone()).await;
    let reply = hello(&mut client, PICKER, ClientCaps::OBSERVE).await?;
    assert!(reply.result.is_some());
    let mut page = reader.page.lock().await.clone();
    let row = page.entries.first().ok_or("missing row")?.clone();
    let mut second = row.clone();
    second.instance.key.instance_id = AssistantInstanceId::parse("uia-2")?;
    let mut unauthorized = row.clone();
    unauthorized
        .capabilities
        .retain(|cap| *cap != AssistantCapability::Discover);
    for (entries, params) in [
        (vec![row.clone()], json!({"cursor": "page-2"})),
        (vec![row.clone(), second], json!({"limit": 1})),
        (vec![row.clone(), row.clone()], json!({})),
        (vec![unauthorized], json!({})),
    ] {
        page.entries = entries;
        *reader.page.lock().await = page.clone();
        let reply = call(&mut client, METHOD_ASSISTANT_DISCOVERY, params).await?;
        assert!(reply.error.is_some() && reply.result.is_none());
    }
    page.entries.clear();
    for index in 0..32 {
        let mut entry = row.clone();
        entry.instance.key.instance_id = AssistantInstanceId::parse(&format!("uia-{index}"))?;
        page.entries.push(entry);
    }
    page.validate_for(&DiscoveryRequest::default())?;
    *reader.page.lock().await = page;
    let reply = call(&mut client, METHOD_ASSISTANT_DISCOVERY, json!({})).await?;
    assert_eq!(reply.error.map(|err| err.code), Some(error_codes::INTERNAL));
    assert!(reply.result.is_none());

    // The listener's larger submission limit must never extend to discovery.
    *reader.page.lock().await = DiscoveryPage {
        entries: Vec::new(),
        next: None,
    };
    let wire = request("size", METHOD_ASSISTANT_DISCOVERY, json!({}))?;
    let mut padded = wire.into_text()?.to_string();
    padded.push_str(&" ".repeat(MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES - padded.len()));
    client.send(Message::text(padded.clone())).await?;
    assert_eq!(
        response(&mut client).await?.result,
        Some(json!({"entries": []}))
    );
    let before = reader.calls.load(Ordering::Relaxed);
    padded.push(' ');
    client.send(Message::text(padded)).await?;
    assert!(matches!(
        receive(&mut client).await?,
        Received::Closed(Some(code)) if code == CloseReason::MessageTooBig.code()
    ));
    assert_eq!(reader.calls.load(Ordering::Relaxed), before);
    Ok(())
}
