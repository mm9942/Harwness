//! No setup projection is negotiated on a generic presentation handshake.
use super::*;
use crate::{AssistantSetupConnection, ChannelLiveness, assistant_setup};
use harw_protocol::{
    channel::{
        ASSISTANT_SETUP_FEATURE, ASSISTANT_SETUP_PROPOSAL_FEATURE as PROPOSAL,
        ASSISTANT_SETUP_PROPOSAL_MINOR as PROPOSAL_MINOR,
    },
    methods::{METHOD_ASSISTANT_SETUP, METHOD_SESSION_HELLO},
    uia::{
        AssistantSetupHandoff, AssistantSetupHealth, AssistantSetupReply, AssistantSetupRequest,
    },
};
use serde_json::json;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn request() -> TestResult<AssistantSetupRequest> {
    let mut row = snapshot()?;
    row.instance.key.scope.issuer = row.instance.coordinator.node.clone();
    row.instance.key.scope.issuer_key_fingerprint = row.instance.coordinator.key_fingerprint;
    Ok(AssistantSetupRequest {
        instance: row.instance,
        definition: row.definition,
        config_revision: row.config_revision,
        include_proposal: false,
        include_steps: false,
        recheck: None,
    })
}

fn reply(request: &AssistantSetupRequest) -> TestResult<AssistantSetupReply> {
    let observed = "2026-01-01T00:00:00Z".parse()?;
    Ok(AssistantSetupReply {
        instance: request.instance.clone(),
        definition: request.definition.clone(),
        config_revision: request.config_revision,
        grant_revision: NonZeroU64::MIN,
        checked_at: observed,
        expires_at: "2030-01-01T00:00:00Z".parse()?,
        handoff: Some(AssistantSetupHandoff {
            handed_off_at: observed,
            proposal: None,
            steps: None,
            health: Some(AssistantSetupHealth {
                observed_at: observed,
                local_configuration_valid: true,
                auth_file_private: false,
                local_storage_ready: true,
                configured_model_available: false,
                configured_uia_installed: true,
                extended: None,
            }),
        }),
    })
}

fn ack() -> HelloAck {
    HelloAck {
        wire_minor: SESSION_WIRE_MINOR,
        features: vec![ASSISTANT_SETUP_FEATURE.into()],
        host_epoch: 2,
        granted: ClientCaps::OBSERVE,
    }
}

#[test]
fn setup_negotiates_only_a_single_observe_visit() {
    let options = assistant_setup::connect_options();
    assert!(negotiated(&ack(), &options));
    assert_eq!(options.limits.max_in_flight, 1);
    assert!(!negotiated(&ack(), &connect_options()));
    let mut extended = ack();
    extended.features.push(PROPOSAL.into());
    assert!(!negotiated(&extended, &options));
    extended.wire_minor = PROPOSAL_MINOR;
    assert!(negotiated(&extended, &options));
    let mut original = assistant_setup::connect_options();
    original.features.truncate(1);
    assert!(!negotiated(&extended, &original));
    extended.features.reverse();
    assert!(!negotiated(&extended, &options));
    let mut wrong = ack();
    wrong.granted.steer = true;
    assert!(!negotiated(&wrong, &options));
    wrong = ack();
    wrong
        .features
        .push(ASSISTANT_PRESENTATION_FEATURE.to_owned());
    assert!(!negotiated(&wrong, &options));
}

#[test]
fn setup_proposal_is_opt_in_bounded_and_never_accepts_an_effect() -> TestResult {
    let mut target = request()?;
    assert!(json!(target).get("include_proposal").is_none());
    let mut response = reply(&target)?;
    let expiry = "2026-01-01T00:02:00Z".parse()?;
    response.expires_at = expiry;
    response.handoff.as_mut().ok_or("handoff")?.proposal =
        Some(harw_protocol::uia::AssistantSetupProposal::SelectUia {
            reference: harw_types::ContentDigest::of(b"comparison only"),
            expires_at: expiry,
            replaces_selection: false,
            personal_context_on_next_start: true,
        });
    assert!(response.validate_for(&target).is_err());
    target.include_proposal = true;
    response.validate_for(&target)?;
    let mut too_late = response.clone();
    too_late.expires_at = "2026-01-01T00:02:01Z".parse()?;
    assert!(too_late.validate_for(&target).is_err());
    let mut far = json!(response);
    far["handoff"]["proposal"]["expires_at"] = json!("2027-01-01T00:02:00Z");
    assert!(
        serde_json::from_value::<AssistantSetupReply>(far)?
            .validate_for(&target)
            .is_err()
    );
    for field in [
        "confirm",
        "approve_effect",
        "secret",
        "url",
        "definition",
        "command",
    ] {
        let mut extra = json!(response);
        extra["handoff"]["proposal"][field] = json!("forbidden");
        assert!(serde_json::from_value::<AssistantSetupReply>(extra).is_err());
    }
    let mut apply = json!(response);
    apply["handoff"]["proposal"]["step"] = json!("apply");
    assert!(serde_json::from_value::<AssistantSetupReply>(apply).is_err());
    Ok(())
}

#[tokio::test]
async fn setup_rejects_projection_substitution_and_denies_another_read() -> TestResult {
    let target = request()?;
    let expected = reply(&target)?;
    let valid = serde_json::to_value(&expected)?;
    let mut wrong = valid.clone();
    wrong["instance"]["key"]["scope"]["user_id"] = json!("foreign");
    let mut future = valid.clone();
    future["handoff"]["health"]["observed_at"] = json!("2030-01-01T00:00:00Z");
    let mut extra = valid.clone();
    extra["handoff"]["health"]["receipt"] = json!("must not cross");
    for (answer, capable, opted_in) in [
        (wrong, false, false),
        (future, false, false),
        (extra, false, false),
        (valid.clone(), false, true),
        (valid.clone(), true, false),
        (valid.clone(), true, true),
    ] {
        let options = assistant_setup::connect_options();
        let mut granted = ack();
        if capable {
            granted.wire_minor = PROPOSAL_MINOR;
            granted.features.push(PROPOSAL.into());
        }
        let mut requested = target.clone();
        requested.include_proposal = opted_in;
        let host = &target.instance.coordinator;
        let (a, b) = tokio::io::duplex(16 * 1024);
        let mut server = WebSocketStream::from_raw_socket(a, Role::Server, None).await;
        let client = WebSocketStream::from_raw_socket(b, Role::Client, None).await;
        let cancel = ConnectCancellation::new();
        let handshake = async {
            let frame = server.next().await.ok_or("no hello")??;
            let Inbound::Request(req) = decode(frame, &options.limits)? else {
                return Err("expected hello".into());
            };
            assert_eq!(req.method, METHOD_SESSION_HELLO);
            let hello: HelloParams = serde_json::from_value(req.params)?;
            assert_eq!(hello.features, ack().features);
            assert_eq!(
                hello.wire_minor,
                harw_protocol::channel::ASSISTANT_SETUP_STEPS_MINOR
            );
            assert_eq!(hello.requested_caps, Some(ClientCaps::OBSERVE));
            server
                .send(encode_response(&ok_response(req.id, json!(granted)))?)
                .await?;
            TestResult::Ok(())
        };
        let (sent, remote) = tokio::join!(
            handshake,
            crate::conn::start_with_liveness(
                client,
                &options,
                Some(host.node.clone()),
                false,
                Some(ChannelLiveness::new(cancel.clone(), None)),
            )
        );
        sent?;
        let lane = AssistantPresentationConnection::new(
            remote?,
            host.node.clone(),
            host.key_fingerprint,
            AssistantReceiptSource::fixture(),
        );
        let connection = AssistantSetupConnection::new(lane);
        let (result, sent) = tokio::join!(connection.setup(requested.clone(), &cancel), async {
            let frame = server.next().await.ok_or("no query")??;
            let Inbound::Request(req) = decode(frame, &options.limits)? else {
                return Err("expected query".into());
            };
            assert_eq!(req.method, METHOD_ASSISTANT_SETUP);
            let mut effective = target.clone();
            effective.include_proposal = capable && opted_in;
            assert_eq!(req.params, json!(effective));
            assert!(matches!(
                connection.setup(target.clone(), &cancel).await,
                Err(PortError::Denied(_))
            ));
            server
                .send(encode_response(&ok_response(req.id, answer.clone()))?)
                .await?;
            TestResult::Ok(())
        });
        sent?;
        if answer == valid {
            assert!(result? == expected);
        } else {
            assert!(matches!(result, Err(PortError::Protocol(_))));
        }
        assert!(connection.setup(target.clone(), &cancel).await.is_err());
    }
    Ok(())
}
