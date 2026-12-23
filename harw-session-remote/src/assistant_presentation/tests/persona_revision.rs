//! Exercise the real WebSocket client with a local peer and a pinned selection.

use harw_protocol::{
    methods::{METHOD_ASSISTANT_PERSONA_REVISION, METHOD_SESSION_HELLO},
    uia::{AssistantPersonaRevisionReply, AssistantPersonaRevisionRequest},
};
use serde_json::Value;

use super::*;
use crate::{
    AssistantPersonaRevisionConnection, ChannelLiveness,
    assistant_persona_revision::connect_options as revision_options,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
type Socket = WebSocketStream<tokio::io::DuplexStream>;

fn ack() -> HelloAck {
    HelloAck {
        wire_minor: SESSION_WIRE_MINOR,
        features: vec![ASSISTANT_PERSONA_REVISION_FEATURE.into()],
        host_epoch: 2,
        granted: ClientCaps::OBSERVE,
    }
}

#[test]
fn revision_requires_only_the_exact_observe_feature_and_caps() {
    let offered = revision_options();
    assert_eq!(
        offered.limits.max_message_bytes,
        MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES
    );
    assert_eq!(
        offered.limits.max_frame_bytes,
        MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES
    );
    assert_eq!(offered.limits.max_in_flight, 1);
    assert!(negotiated(&ack(), &offered));
    assert!(!negotiated(&ack(), &connect_options()));
    let mut widened = revision_options();
    widened.requested_caps = None;
    assert!(!negotiated(&ack(), &widened));
    let mut invalid = ack();
    invalid.granted.steer = true;
    assert!(!negotiated(&invalid, &offered));
    invalid.granted = ClientCaps::NONE;
    assert!(!negotiated(&invalid, &offered));
    invalid = ack();
    invalid.host_epoch = 0;
    assert!(!negotiated(&invalid, &offered));
    for features in [
        Vec::new(),
        vec![ASSISTANT_PRESENTATION_FEATURE.to_owned()],
        vec![ASSISTANT_WORK_DRIVER_ACTIVITY_FEATURE.to_owned()],
        vec![
            ASSISTANT_PERSONA_REVISION_FEATURE.to_owned(),
            ASSISTANT_DISCOVERY_FEATURE.to_owned(),
        ],
    ] {
        let wrong = HelloAck { features, ..ack() };
        assert!(!negotiated(&wrong, &offered));
    }
    let mut mixed = revision_options();
    mixed.features.push(ASSISTANT_DISCOVERY_FEATURE.into());
    let wrong = HelloAck {
        features: mixed.features.clone(),
        ..ack()
    };
    assert!(!negotiated(&wrong, &mixed));
}

fn selection() -> TestResult<AssistantPersonaRevisionRequest> {
    let mut row = snapshot()?;
    row.instance.key.scope.issuer = row.instance.coordinator.node.clone();
    row.instance.key.scope.issuer_key_fingerprint = row.instance.coordinator.key_fingerprint;
    Ok(AssistantPersonaRevisionRequest {
        instance: row.instance,
        config_revision: row.config_revision,
        definition: row.definition,
    })
}

fn reply(
    request: &AssistantPersonaRevisionRequest,
    revision: u64,
) -> AssistantPersonaRevisionReply {
    AssistantPersonaRevisionReply {
        instance: request.instance.clone(),
        config_revision: request.config_revision,
        definition: request.definition.clone(),
        display_name: "Alice".into(),
        persona_revision: revision,
    }
}

async fn read(server: &mut Socket, method: &str) -> TestResult<(String, Value)> {
    let frame = tokio::time::timeout(Duration::from_secs(2), server.next())
        .await?
        .ok_or("missing frame")??;
    let Inbound::Request(request) = decode(frame, &revision_options().limits)? else {
        return Err("expected request".into());
    };
    assert_eq!(request.method, method);
    Ok((request.id, request.params))
}

async fn respond(server: &mut Socket, id: String, result: Value) -> TestResult {
    server
        .send(encode_response(&ok_response(id, result))?)
        .await?;
    Ok(())
}

async fn open() -> TestResult<(
    AssistantPersonaRevisionConnection,
    Socket,
    ConnectCancellation,
)> {
    let (a, b) = tokio::io::duplex(16 * 1024);
    let mut server = WebSocketStream::from_raw_socket(a, Role::Server, None).await;
    let client = WebSocketStream::from_raw_socket(b, Role::Client, None).await;
    let host = selection()?.instance.coordinator;
    let offered = revision_options();
    let hello = async {
        let (id, params) = read(&mut server, METHOD_SESSION_HELLO).await?;
        let params: HelloParams = serde_json::from_value(params)?;
        assert_eq!(params.features, ack().features);
        assert_eq!(params.requested_caps, Some(ClientCaps::OBSERVE));
        respond(&mut server, id, serde_json::to_value(ack())?).await
    };
    let route = ConnectCancellation::new();
    let (sent, remote) = tokio::join!(
        hello,
        crate::conn::start_with_liveness(
            client,
            &offered,
            Some(host.node.clone()),
            false,
            Some(ChannelLiveness::new(route.clone(), None)),
        )
    );
    sent?;
    let remote = remote?;
    assert!(negotiated_connection(&remote, &offered));
    let lane = AssistantPresentationConnection::new(
        remote,
        host.node,
        host.key_fingerprint,
        AssistantReceiptSource::fixture(),
    );
    Ok((AssistantPersonaRevisionConnection::new(lane), server, route))
}

async fn expect_retired(server: &mut Socket) -> TestResult {
    if let Some(Ok(frame)) = tokio::time::timeout(Duration::from_secs(2), server.next()).await? {
        assert!(frame.is_close(), "unexpected further RPC");
    }
    Ok(())
}

async fn exchange(answer: Value) -> TestResult<Result<AssistantPersonaRevisionReply, PortError>> {
    let (channel, mut server, _) = open().await?;
    let request = selection()?;
    assert_eq!(
        channel.coordinator_epoch(),
        request.instance.coordinator.epoch.get()
    );
    let cancel = ConnectCancellation::new();
    let (read_result, sent) =
        tokio::join!(channel.persona_revision(request.clone(), &cancel), async {
            let (id, params) = read(&mut server, METHOD_ASSISTANT_PERSONA_REVISION).await?;
            assert!(params == serde_json::to_value(&request)?);
            // The first reply has not arrived yet.
            let second = channel.persona_revision(request.clone(), &cancel).await;
            assert!(matches!(second, Err(PortError::Denied(_))));
            respond(&mut server, id, answer).await
        });
    sent?;
    assert!(channel.persona_revision(request, &cancel).await.is_err());
    expect_retired(&mut server).await?;
    Ok(read_result)
}

#[tokio::test]
async fn revision_reads_the_exact_selection_once_including_installed_base() -> TestResult {
    for revision in [0, 7] {
        let expected = reply(&selection()?, revision);
        let received = exchange(serde_json::to_value(&expected)?).await??;
        assert!(received == expected);
    }
    Ok(())
}

#[tokio::test]
async fn revision_rejects_substituted_bindings_and_extra_fields() -> TestResult {
    let valid = reply(&selection()?, 5);
    let mut foreign = valid.clone();
    foreign.instance.key.scope.user_id = "other-owner".into();
    let mut sibling = valid.clone();
    sibling.instance.key.instance_id = AssistantInstanceId::parse("assistant-2")?;
    let mut changed = valid.clone();
    changed.config_revision = NonZeroU64::new(4).ok_or("configuration")?;
    let mut replaced = valid.clone();
    replaced.definition.digest = ContentDigest::of(b"other definition");
    for invalid in [foreign, sibling, changed, replaced] {
        let result = exchange(serde_json::to_value(invalid)?).await?;
        assert!(matches!(result, Err(PortError::Protocol(_))));
    }
    let mut extra = serde_json::to_value(valid)?;
    extra["description"] = Value::String("unexpected data".into());
    assert!(matches!(
        exchange(extra).await?,
        Err(PortError::Protocol(_))
    ));
    Ok(())
}

#[tokio::test]
async fn revision_refuses_stale_epoch_and_changed_pin_before_sending() -> TestResult {
    let mut stale = selection()?;
    stale.instance.coordinator.epoch = NonZeroU64::MIN;
    let mut wrong_pin = selection()?;
    wrong_pin.instance.coordinator.key_fingerprint = [3; 32];
    wrong_pin.instance.key.scope.issuer_key_fingerprint = [3; 32];
    for wrong in [stale, wrong_pin] {
        let (channel, mut server, _) = open().await?;
        let cancel = ConnectCancellation::new();
        assert!(matches!(
            channel.persona_revision(wrong, &cancel).await,
            Err(PortError::Denied(_))
        ));
        assert!(
            channel
                .persona_revision(selection()?, &cancel)
                .await
                .is_err()
        );
        expect_retired(&mut server).await?;
    }
    Ok(())
}

#[tokio::test]
async fn cancellation_or_retired_route_cannot_reuse_a_pending_revision_visit() -> TestResult {
    for retire_route in [false, true] {
        let (channel, mut server, route) = open().await?;
        let cancel = ConnectCancellation::new();
        let pending = channel.persona_revision(selection()?, &cancel);
        tokio::pin!(pending);
        tokio::select! {
            result = read(&mut server, METHOD_ASSISTANT_PERSONA_REVISION) => {
                result?;
            }
            _ = &mut pending => return Err("read ended before request".into()),
        }
        if retire_route {
            route.cancel();
        } else {
            cancel.cancel();
        }
        assert!(
            tokio::time::timeout(Duration::from_secs(2), pending)
                .await?
                .is_err()
        );
        let next = ConnectCancellation::new();
        assert!(matches!(
            channel.persona_revision(selection()?, &next).await,
            Err(PortError::Denied(_))
        ));
        expect_retired(&mut server).await?;
    }
    Ok(())
}
