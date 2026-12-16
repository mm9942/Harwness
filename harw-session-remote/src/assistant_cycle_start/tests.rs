//! Exercise the real frame codec and RPC correlation without any network.
use std::{num::NonZeroU32, time::Duration};

use futures_util::{SinkExt, StreamExt};
use harw_protocol::{
    channel::ASSISTANT_ACTIVITY_FEATURE,
    methods::METHOD_SESSION_HELLO,
    session_wire::{HelloAck, HelloParams, SESSION_WIRE_MINOR},
    uia::{
        AssistantCycleOffer, AssistantCycleStartState, AssistantInstanceId, AssistantInstanceKey,
        AssistantJobStatusRequest, AssistantScope, CoordinatorRef,
    },
};
use harw_session_ws::{
    Role, WebSocketStream,
    codec::{Inbound, decode, encode_response, ok_response},
};
use harw_types::{ContentDigest, ItemId, NodeId, TenantId, WorkId};
use serde_json::Value;

use super::*;
use crate::assistant_submit_receipt::AssistantReceiptSource;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
type Socket = WebSocketStream<tokio::io::DuplexStream>;

fn ack() -> HelloAck {
    HelloAck {
        wire_minor: SESSION_WIRE_MINOR,
        features: vec![ASSISTANT_CYCLE_START_FEATURE.into()],
        host_epoch: 1,
        granted: ClientCaps {
            observe: true,
            steer: true,
            ..ClientCaps::NONE
        },
    }
}

#[test]
fn cycle_start_negotiates_only_exact_observe_steer_and_one_feature() {
    let mut options = connect_options();
    assert_eq!(options.limits.max_message_bytes, 8192);
    assert_eq!(options.limits.max_frame_bytes, 8192);
    assert_eq!(options.limits.max_in_flight, 1);
    let valid = ack();
    assert!(assistant_presentation::negotiated(&valid, &options));
    for caps in [
        ClientCaps::OBSERVE,
        ClientCaps {
            observe: false,
            ..valid.granted
        },
        ClientCaps {
            approve: true,
            ..valid.granted
        },
    ] {
        let mut wrong = ack();
        wrong.granted = caps;
        assert!(!assistant_presentation::negotiated(&wrong, &options));
    }
    for features in [
        Vec::new(),
        vec![ASSISTANT_ACTIVITY_FEATURE.into()],
        vec![
            ASSISTANT_CYCLE_START_FEATURE.into(),
            ASSISTANT_ACTIVITY_FEATURE.into(),
        ],
    ] {
        let mut wrong = ack();
        wrong.features = features;
        assert!(!assistant_presentation::negotiated(&wrong, &options));
    }
    let mut wrong = ack();
    wrong.host_epoch = 0;
    assert!(!assistant_presentation::negotiated(&wrong, &options));
    options.requested_caps = Some(ClientCaps::OBSERVE);
    assert!(!assistant_presentation::negotiated(&valid, &options));
    let conversation = crate::assistant_conversation::connect_options();
    assert!(!assistant_presentation::negotiated(&valid, &conversation));
    let mut mixed = connect_options();
    mixed.features.push(ASSISTANT_ACTIVITY_FEATURE.into());
    let mut mixed_ack = ack();
    mixed_ack.features = mixed.features.clone();
    assert!(!assistant_presentation::negotiated(&mixed_ack, &mixed));
}

async fn read(server: &mut Socket, method: &str) -> TestResult<(String, Value)> {
    let frame = tokio::time::timeout(Duration::from_secs(2), server.next())
        .await?
        .ok_or("missing frame")??;
    let Inbound::Request(request) = decode(frame, &connect_options().limits)? else {
        return Err("expected RPC request".into());
    };
    assert_eq!(request.method, method);
    Ok((request.id, request.params))
}

async fn respond(server: &mut Socket, id: String, reply: &impl serde::Serialize) -> TestResult {
    let response = ok_response(id, serde_json::to_value(reply)?);
    server.send(encode_response(&response)?).await?;
    Ok(())
}

async fn assert_no_request(server: &mut Socket) {
    if let Ok(Some(Ok(frame))) = tokio::time::timeout(Duration::from_secs(1), server.next()).await {
        assert!(frame.is_close(), "unexpected second RPC");
    }
}

struct Visit {
    connection: AssistantCycleStartConnection,
    server: Socket,
    receipt: AssistantSubmitReceiptHandle,
    preview: AssistantCyclePreview,
    cancel: ConnectCancellation,
}

impl Visit {
    async fn open(source: AssistantReceiptSource) -> TestResult<Self> {
        let host = NodeId::try_from_str("fixture-host")?;
        let instance = AssistantInstanceRef {
            key: AssistantInstanceKey {
                scope: AssistantScope {
                    issuer: host.clone(),
                    issuer_key_fingerprint: [2; 32],
                    tenant: TenantId::try_from_str("fixture-tenant")?,
                    user_id: "fixture-owner".into(),
                },
                instance_id: AssistantInstanceId::parse("fixture-assistant")?,
            },
            coordinator: CoordinatorRef {
                node: host.clone(),
                key_fingerprint: [2; 32],
                epoch: NonZeroU64::MIN,
            },
        };
        let receipt = AssistantSubmitReceiptHandle::new(
            source,
            instance.clone(),
            NonZeroU64::MIN,
            "fixture-request".into(),
            ContentDigest::of(b"private message"),
        );
        assert!(receipt.begin_attempt());
        receipt.confirm_completion(
            &ItemId::try_from_str("user-message")?,
            &ItemId::try_from_str("assistant-message")?,
        )?;
        let preview = AssistantCyclePreview {
            offer: AssistantCycleOffer {
                source: receipt.export_owner_work_reference()?,
                activity: AssistantJobStatusRequest {
                    instance,
                    config_revision: NonZeroU64::MIN,
                    trigger_id: WorkId::try_from_str("trigger")?,
                    work_id: WorkId::try_from_str("work")?,
                },
                approval_digest: ContentDigest::of(b"reviewed"),
                due_at: "2030-01-01T00:00:00Z".parse()?,
                expires_at: "2030-01-01T01:00:00Z".parse()?,
                token_budget: NonZeroU64::MIN,
                read_targets: NonZeroU32::MIN,
                checks: NonZeroU32::MIN,
            },
            proof: ContentDigest::of(b"challenge"),
        };
        preview.validate()?;
        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let mut server = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
        let client = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
        let options = connect_options();
        let handshake = async {
            let (id, params) = read(&mut server, METHOD_SESSION_HELLO).await?;
            let params: HelloParams = serde_json::from_value(params)?;
            assert_eq!(params.features, ack().features);
            assert_eq!(params.requested_caps, Some(ack().granted));
            respond(&mut server, id, &ack()).await
        };
        let (sent, remote) = tokio::join!(
            handshake,
            crate::conn::start(client, &options, Some(host.clone()), false),
        );
        sent?;
        let remote = remote?;
        assert!(assistant_presentation::negotiated_connection(
            &remote, &options
        ));
        let lane = AssistantPresentationConnection::new(
            remote,
            host,
            [2; 32],
            AssistantReceiptSource::fixture(),
        );
        Ok(Self {
            connection: AssistantCycleStartConnection::new(lane),
            server,
            receipt,
            preview,
            cancel: ConnectCancellation::new(),
        })
    }

    async fn request(
        &mut self,
        answer: &AssistantCyclePreview,
    ) -> TestResult<Result<AssistantCyclePreview, PortError>> {
        let source = &self.preview.offer.source;
        let server = &mut self.server;
        let (reply, sent) = tokio::join!(
            self.connection.preview(
                &source.instance,
                source.config_revision,
                &self.receipt,
                &self.cancel,
            ),
            async {
                let (id, params) = read(server, METHOD_ASSISTANT_CYCLE_PREVIEW).await?;
                assert!(params == serde_json::to_value(source)?);
                respond(server, id, answer).await
            },
        );
        sent?;
        Ok(reply)
    }

    async fn ready() -> TestResult<Self> {
        let mut visit = Self::open(AssistantReceiptSource::fixture()).await?;
        let answer = visit.preview.clone();
        assert!(visit.request(&answer).await?? == answer);
        Ok(visit)
    }
}

#[tokio::test(start_paused = true)]
async fn cycle_preview_does_not_dispatch_until_the_exact_offer_is_confirmed() -> TestResult {
    let Visit {
        connection,
        mut server,
        receipt,
        preview,
        cancel,
    } = Visit::ready().await?;
    let source = &preview.offer.source;
    let repeated = connection.preview(&source.instance, source.config_revision, &receipt, &cancel);
    assert!(repeated.await.is_err());
    assert_no_request(&mut server).await;
    let expected = AssistantCycleStartReply {
        offer: preview.offer.clone(),
        state: AssistantCycleStartState::Admitted,
    };
    let (result, sent) = tokio::join!(connection.confirm(&preview, &cancel), async {
        let (id, params) = read(&mut server, METHOD_ASSISTANT_CYCLE_START).await?;
        assert!(params == serde_json::to_value(&preview)?);
        respond(&mut server, id, &expected).await
    });
    sent?;
    assert!(result? == expected);
    assert_no_request(&mut server).await;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn cycle_start_refuses_substitution_revocation_or_cancellation() -> TestResult {
    for case in 0..4 {
        let Visit {
            connection,
            mut server,
            receipt,
            mut preview,
            cancel,
        } = Visit::ready().await?;
        match case {
            0 => preview.proof = ContentDigest::of(b"another visit"),
            1 => preview.offer.activity.work_id = WorkId::try_from_str("other-work")?,
            2 => receipt.purge(),
            _ => cancel.cancel(),
        }
        assert!(connection.confirm(&preview, &cancel).await.is_err());
        assert_no_request(&mut server).await;
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn cycle_start_does_not_send_foreign_or_recovered_receipts() -> TestResult {
    let other = harw_node_transport::NodeIdentity {
        node_id: NodeId::try_from_str("other-device")?,
        key_ref: "test".into(),
        public_key: vec![1; 32],
    };
    let route = "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443".parse()?;
    let foreign = AssistantReceiptSource::pinned(&other, &route);
    for source in [foreign, AssistantReceiptSource::fixture()] {
        let Visit {
            connection,
            mut server,
            mut receipt,
            preview,
            cancel,
        } = Visit::open(source.clone()).await?;
        let selected = preview.offer.source;
        if source == AssistantReceiptSource::fixture() {
            let scope = crate::AssistantReceiptRecoveryScope::new(source);
            let revision = selected.config_revision;
            let checkpoint = receipt.encode_recovery_checkpoint(
                &selected.instance,
                revision,
                scope.binding_digest(),
            )?;
            receipt = scope.restore(&selected.instance, revision, &checkpoint)?;
            receipt.confirm_completion(&selected.user_message, &selected.assistant_message)?;
        }
        let result = connection
            .preview(
                &selected.instance,
                selected.config_revision,
                &receipt,
                &cancel,
            )
            .await;
        assert!(result.is_err());
        assert_no_request(&mut server).await;
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn cycle_preview_does_not_follow_a_changed_selection_or_restart() -> TestResult {
    for case in 0..3 {
        let Visit {
            connection,
            mut server,
            receipt,
            preview,
            cancel,
        } = Visit::open(AssistantReceiptSource::fixture()).await?;
        let mut selected = preview.offer.source;
        let changed = NonZeroU64::MIN.checked_add(1).ok_or("revision")?;
        match case {
            0 => selected.instance.key.scope.user_id = "another-user".into(),
            1 => selected.config_revision = changed,
            _ => selected.instance.coordinator.epoch = changed,
        }
        let result = connection
            .preview(
                &selected.instance,
                selected.config_revision,
                &receipt,
                &cancel,
            )
            .await;
        assert!(result.is_err());
        assert_no_request(&mut server).await;
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn cycle_offer_and_ack_must_match_the_entire_original_source_and_approval() -> TestResult {
    let mut first = Visit::open(AssistantReceiptSource::fixture()).await?;
    let mut foreign = first.preview.clone();
    foreign.offer.source.text_digest = ContentDigest::of(b"same work but different message");
    assert!(matches!(
        first.request(&foreign).await?,
        Err(PortError::Protocol(_))
    ));
    assert!(
        first
            .connection
            .confirm(&foreign, &first.cancel)
            .await
            .is_err()
    );
    assert_no_request(&mut first.server).await;

    let Visit {
        connection,
        mut server,
        preview,
        cancel,
        ..
    } = Visit::ready().await?;
    let mut reply = AssistantCycleStartReply {
        offer: preview.offer.clone(),
        state: AssistantCycleStartState::AlreadyAdmitted,
    };
    reply.offer.approval_digest = ContentDigest::of(b"different approval");
    let (result, sent) = tokio::join!(connection.confirm(&preview, &cancel), async {
        let (id, _) = read(&mut server, METHOD_ASSISTANT_CYCLE_START).await?;
        respond(&mut server, id, &reply).await
    });
    sent?;
    assert!(matches!(result, Err(PortError::Protocol(_))));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn lost_cycle_ack_leaves_only_the_original_activity_for_recovery() -> TestResult {
    let Visit {
        connection,
        mut server,
        preview,
        cancel,
        ..
    } = Visit::ready().await?;
    let activity = preview.offer.activity.clone();
    let (result, received) = tokio::join!(connection.confirm(&preview, &cancel), async move {
        let (_, params) = read(&mut server, METHOD_ASSISTANT_CYCLE_START).await?;
        let submitted: AssistantCyclePreview = serde_json::from_value(params)?;
        assert!(submitted.offer.activity == activity);
        drop(server);
        Ok::<_, Box<dyn std::error::Error>>(())
    });
    received?;
    assert!(matches!(result, Err(PortError::Transport(_))));
    assert_eq!(preview.offer.activity.work_id.as_str(), "work");
    Ok(())
}
