use harwness_sdk::serde_json::json;
use harwness_sdk::{ConnectionProfile, ProfileError};

const ONION: &str = "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443";

#[test]
fn public_profile_round_trips_supported_v1_fields_and_rejects_bad_pins() -> TestResult {
    let descriptor = json!({
        "version": 1,
        "label": "Worker",
        "endpoint": "127.0.0.1:1987",
        "server_node_id": "worker",
        "server_public_key_hex": "a1".repeat(1952),
        "onion": ONION,
        "admin_url": "https://admin.example/device/",
        "owner_status_hub": {
            "node_id": "status",
            "public_key_hex": "b2".repeat(1952),
            "onion": "p53lf57qovyuvwsc6xnrppyply3vtqm7l6pcobkmyqsiofyeznfu5uqd.onion:9443",
        }
    });
    let profile = ConnectionProfile::from_json(&descriptor.to_string())?;
    assert_eq!(profile.label(), "Worker");
    assert_eq!(profile.node_id(), "worker");
    assert_eq!(profile.public_key(), &[0xa1; 1952]);
    assert_eq!(profile.direct_addr(), Some("127.0.0.1:1987".parse()?));
    assert_eq!(profile.onion_address().as_deref(), Some(ONION));
    assert_eq!(profile.admin_url(), Some("https://admin.example/device"));
    let hub = profile.owner_status_hub().ok_or("missing status hub")?;
    assert_eq!(hub.node_id(), "status");
    assert_eq!(hub.public_key(), &[0xb2; 1952]);
    assert_eq!(
        hub.onion_address(),
        "p53lf57qovyuvwsc6xnrppyply3vtqm7l6pcobkmyqsiofyeznfu5uqd.onion:9443"
    );
    let round_trip = ConnectionProfile::from_json(&profile.to_json()?)?;
    assert_eq!(profile, round_trip);
    for pin in ["ab".repeat(1951), "xy".repeat(1952)] {
        let mut malformed = descriptor.clone();
        malformed["server_public_key_hex"] = json!(pin);
        assert!(matches!(
            ConnectionProfile::from_json(&malformed.to_string()),
            Err(ProfileError::Invalid { .. })
        ));
    }
    assert_eq!(
        ConnectionProfile::from_json(&" ".repeat(16 * 1024 + 1)),
        Err(ProfileError::TooLarge)
    );
    Ok(())
}

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

mod consumer {
    use harwness_sdk::{
        BoxFuture, ConnectionProfile, NodeContext, NodeCredentials, NodeSigner, RemoteHarwness,
        SigningError,
    };

    pub(super) struct Custodian<F>(pub(super) F);

    impl<F> NodeSigner for Custodian<F>
    where
        F: Fn(&str, &[u8]) -> Result<Vec<u8>, SigningError> + Send + Sync + 'static,
    {
        fn sign<'a>(
            &'a self,
            key_id: &'a str,
            message: &'a [u8],
        ) -> BoxFuture<'a, Result<Vec<u8>, SigningError>> {
            Box::pin(async move { (self.0)(key_id, message) })
        }
    }

    pub(super) fn context(
        node: &str,
        key: Vec<u8>,
        signer: impl NodeSigner,
        pins: &[ConnectionProfile],
    ) -> harwness_sdk::Result<NodeContext> {
        NodeContext::new(NodeCredentials::new(node, key, signer)?, pins)
    }

    pub(super) async fn direct(
        context: &NodeContext,
        profile: &ConnectionProfile,
    ) -> harwness_sdk::Result<RemoteHarwness> {
        RemoteHarwness::builder()
            .direct(context, profile)
            .connect()
            .await
    }

    #[cfg(feature = "onion")]
    pub(super) async fn onion(
        context: &NodeContext,
        profile: &ConnectionProfile,
    ) -> harwness_sdk::Result<RemoteHarwness> {
        RemoteHarwness::builder()
            .onion(context, profile)
            .connect()
            .await
    }
}

#[path = "node_session/fixture.rs"]
mod fixture;

use harwness_sdk::{
    NodeCredentials, RemoteCallErrorKind, RemoteConnectErrorKind, RemoteConnectStage,
    RemoteHarwness, SdkError,
};

fn assert_connect_failure(
    result: harwness_sdk::Result<RemoteHarwness>,
    stage: RemoteConnectStage,
    kind: RemoteConnectErrorKind,
    retryable: bool,
) {
    match result {
        Err(SdkError::RemoteConnect(error)) => {
            assert_eq!(error.stage(), stage);
            assert_eq!(error.kind(), kind);
            assert_eq!(error.is_retryable(), retryable);
        }
        other => panic!("expected a typed connection failure, got {other:?}"),
    }
}

#[tokio::test]
async fn connections_keep_equal_session_ids_in_their_issuing_scope() -> TestResult {
    use fixture::{CreateFault::*, Fixture, context};

    let a = Fixture::start("node-a", 2, Refused).await?;
    let b = Fixture::start("node-b", 3, Refused).await?;
    let profiles = [a.direct_profile(Some(ONION))?, b.direct_profile(None)?];
    let context = context(1, 1, &profiles)?;
    let (a_client, b_client) = tokio::try_join!(
        consumer::direct(&context, &profiles[0]),
        consumer::direct(&context, &profiles[1]),
    )?;
    assert_eq!(a_client.source().node_id(), Some("node-a"));
    assert_eq!(b_client.source().node_id(), Some("node-b"));
    assert_ne!(
        a_client.source().key_fingerprint(),
        b_client.source().key_fingerprint()
    );

    let mut list_a = a_client.sessions().await?;
    let a_ref = list_a[0].session_ref();
    list_a[0].id = harwness_sdk::SessionId::new("changed-by-the-reader")?;
    assert_eq!(list_a[0].session_ref(), a_ref);
    let b_ref = b_client.sessions().await?[0].session_ref();
    assert_eq!(a_ref.id(), b_ref.id());
    assert_ne!(a_ref, b_ref);
    assert_eq!(a_ref.source(), a_client.source());
    assert_eq!(b_ref.source(), b_client.source());
    assert_eq!(
        b_client.attach_ref(&a_ref).await.unwrap_err(),
        SdkError::ForeignSessionSource,
    );
    assert_eq!(
        b.attachments(),
        0,
        "a foreign reference sends no attach request"
    );
    let a_session = a_client.clone().attach_ref(&a_ref).await?;
    assert_eq!(a_session.session_ref(), a_ref);
    assert_eq!(a.attachments(), 1);
    // The legacy, explicit ID operation always selects the caller's host.
    assert_eq!(b_client.attach(a_ref.id()).await?.session_ref(), b_ref);
    assert_eq!(b.attachments(), 1);
    Ok(())
}

#[tokio::test]
async fn pin_and_custody_errors_are_terminal() -> TestResult {
    use RemoteConnectErrorKind as Kind;
    use RemoteConnectStage as Stage;
    use fixture::{CreateFault::*, Fixture, context};

    let fixture = Fixture::start("node-a", 2, Refused).await?;
    let right = fixture.direct_profile(None)?;
    let wrong = fixture.wrong_pin()?;
    assert_connect_failure(
        consumer::direct(&context(1, 1, &[])?, &right).await,
        Stage::Trust,
        Kind::UnknownPeer,
        false,
    );
    let alongside = fixture.direct_profile(Some(ONION))?;
    let trusted = context(1, 1, &[right.clone(), alongside])?;
    assert_connect_failure(
        consumer::direct(&trusted, &wrong).await,
        Stage::Trust,
        Kind::PinMismatch,
        false,
    );
    assert_connect_failure(
        consumer::direct(&context(1, 1, std::slice::from_ref(&wrong))?, &wrong).await,
        Stage::NodeHandshake,
        Kind::PinMismatch,
        false,
    );
    assert!(matches!(
        context(1, 1, &[right.clone(), wrong]),
        Err(error) if matches!(error.downcast_ref::<SdkError>(), Some(SdkError::RemoteConnect(error))
            if error.stage() == Stage::Trust && error.kind() == Kind::PinMismatch)
    ));
    assert_connect_failure(
        consumer::direct(&context(1, 9, std::slice::from_ref(&right))?, &right).await,
        Stage::NodeHandshake,
        Kind::Configuration,
        false,
    );
    assert!(matches!(
        NodeCredentials::new(
            ".not-a-key-id",
            fixture::client_key(1)?,
            fixture::custodian(1)?
        ),
        Err(SdkError::InvalidInput {
            field: "node_id",
            ..
        })
    ));
    assert!(matches!(
        NodeCredentials::new("sdk-device", vec![0; 1952], fixture::custodian(1)?),
        Err(SdkError::InvalidInput {
            field: "public_key",
            ..
        })
    ));
    Ok(())
}

#[cfg(feature = "onion")]
#[tokio::test]
async fn explicit_route_selection_never_falls_back_to_direct() -> TestResult {
    use RemoteConnectErrorKind as Kind;
    use RemoteConnectStage as Stage;
    use fixture::{CreateFault::*, Fixture, context};

    let fixture = Fixture::start("node-a", 2, Refused).await?;
    let direct = fixture.direct_profile(None)?;
    let dual = fixture.direct_profile(Some(ONION))?;
    let onion_only = fixture.onion_profile(ONION)?;
    let context = context(1, 1, std::slice::from_ref(&direct))?;
    assert_connect_failure(
        RemoteHarwness::builder()
            .direct(&context, &direct)
            .onion(&context, &direct)
            .connect()
            .await,
        Stage::Configuration,
        Kind::MissingRoute,
        false,
    );
    assert_connect_failure(
        consumer::onion(&context, &dual).await,
        Stage::Configuration,
        Kind::MissingOnionStorage,
        false,
    );
    let mismatched_onion =
        fixture::profile("node-a", &fixture::client_key(12)?, None, Some(ONION))?;
    assert_connect_failure(
        consumer::onion(&context, &mismatched_onion).await,
        Stage::Trust,
        Kind::PinMismatch,
        false,
    );
    assert_connect_failure(
        consumer::direct(&context, &onion_only).await,
        Stage::Configuration,
        Kind::MissingRoute,
        false,
    );
    assert_eq!(
        consumer::direct(&context, &dual).await?.source().node_id(),
        Some("node-a")
    );
    let closed = tokio::net::TcpSocket::new_v4()?;
    closed.bind("127.0.0.1:0".parse()?)?;
    let unavailable = fixture::profile(
        "node-a",
        dual.public_key(),
        Some(closed.local_addr()?),
        Some(ONION),
    )?;
    assert_connect_failure(
        consumer::direct(&context, &unavailable).await,
        Stage::Dial,
        Kind::Unavailable,
        true,
    );
    Ok(())
}

#[tokio::test]
async fn lost_operation_reply_and_correlated_revocation_have_different_errors() -> TestResult {
    use fixture::{CreateFault::*, Fixture, context};

    let refused = Fixture::start("refused", 4, Refused).await?;
    let lost = Fixture::start("lost", 5, LostReply).await?;
    let profiles = [refused.direct_profile(None)?, lost.direct_profile(None)?];
    let context = context(1, 1, &profiles)?;
    let (refused_client, lost_client) = tokio::try_join!(
        consumer::direct(&context, &profiles[0]),
        consumer::direct(&context, &profiles[1]),
    )?;
    assert_eq!(
        refused_client.create_session(None).await.unwrap_err(),
        SdkError::RemoteCall(RemoteCallErrorKind::AuthorityRevoked),
    );
    assert_eq!(refused.creates(), 0);
    assert_eq!(
        lost_client.create_session(None).await.unwrap_err(),
        SdkError::RemoteCall(RemoteCallErrorKind::Transport),
    );
    assert_eq!(lost.creates(), 1);
    assert_eq!(
        lost_client.sessions().await.unwrap_err(),
        SdkError::RemoteCall(RemoteCallErrorKind::AuthorityRevoked),
    );
    Ok(())
}

#[tokio::test]
async fn acknowledged_create_retains_its_reference_when_attach_fails() -> TestResult {
    use fixture::{CreateFault::*, Fixture, context};

    for (fault, expected) in [
        (
            AttachRefusedAfterCreate,
            RemoteCallErrorKind::AuthorityRevoked,
        ),
        (AttachReplyLostAfterCreate, RemoteCallErrorKind::Transport),
    ] {
        let fixture = Fixture::start("node-a", 2, fault).await?;
        let profile = fixture.direct_profile(None)?;
        let context = context(1, 1, std::slice::from_ref(&profile))?;
        let client = consumer::direct(&context, &profile).await?;
        let listed = client.sessions().await?[0].session_ref();
        let error = client.create_session(None).await.unwrap_err();
        let SdkError::RemoteAttachAfterCreate { session, kind, .. } = error else {
            return Err(
                format!("expected acknowledged create and failed attach, got {error:?}").into(),
            );
        };
        assert_eq!(kind, expected);
        assert_eq!(session, listed);
        assert_eq!(fixture.creates(), 1);
        assert_eq!(fixture.attachments(), 1);
    }
    Ok(())
}

#[tokio::test]
async fn authenticated_terminal_frames_stop_buffered_submits() -> TestResult {
    use RemoteCallErrorKind::{AuthorityRevoked, Transport};
    use fixture::{Fixture, TurnFault};

    for (fault, expected) in [
        (TurnFault::BufferedRevocation, AuthorityRevoked),
        (TurnFault::BufferedDraining, Transport),
    ] {
        let fixture = Fixture::start_for_turn(fault).await?;
        let profile = fixture.direct_profile(None)?;
        let context = fixture::context(1, 1, std::slice::from_ref(&profile))?;
        let client = consumer::direct(&context, &profile).await?;
        let listed = client.sessions().await?[0].session_ref();
        let mut session = client.attach_ref(&listed).await?;

        // This response arrives after the marker on the same connection. The
        // fixture keeps the WebSocket open while the consumer calls send.
        assert_eq!(client.sessions().await?.len(), 1);
        let first = session.send("first prompt").await.unwrap_err();
        assert_eq!(
            fixture.submits(),
            0,
            "a buffered terminal marker must stop submit"
        );
        assert_eq!(first, SdkError::RemoteCall(expected));

        assert_eq!(
            session.send("second prompt").await.unwrap_err(),
            SdkError::RemoteCall(expected),
        );
        assert_eq!(fixture.submits(), 0);
    }
    Ok(())
}

#[tokio::test]
async fn authenticated_stale_retry_checks_buffered_terminal_frames() -> TestResult {
    use RemoteCallErrorKind::{AuthorityRevoked, Transport};
    use fixture::{Fixture, TurnFault};

    for (fault, error, submits) in [
        (TurnFault::RevocationBeforeStale, AuthorityRevoked, 1),
        (TurnFault::DrainingBeforeStale, Transport, 1),
        (TurnFault::StaleThenRefused, AuthorityRevoked, 2),
    ] {
        let fixture = Fixture::start_for_turn(fault).await?;
        let profile = fixture.direct_profile(None)?;
        let context = fixture::context(1, 1, std::slice::from_ref(&profile))?;
        let client = consumer::direct(&context, &profile).await?;
        let listed = client.sessions().await?[0].session_ref();
        let mut session = client.attach_ref(&listed).await?;

        let result = session.send("prompt subject to a stale reply").await;
        assert_eq!(fixture.submits(), submits);
        assert_eq!(result.unwrap_err(), SdkError::RemoteCall(error));
    }
    Ok(())
}

#[tokio::test]
async fn authenticated_revocation_during_lost_submit_reply_keeps_transport_uncertainty()
-> TestResult {
    use fixture::{Fixture, TurnFault};

    let fixture = Fixture::start_for_turn(TurnFault::RevocationWithLostSubmitReply).await?;
    let profile = fixture.direct_profile(None)?;
    let context = fixture::context(1, 1, std::slice::from_ref(&profile))?;
    let client = consumer::direct(&context, &profile).await?;
    let listed = client.sessions().await?[0].session_ref();
    let mut session = client.attach_ref(&listed).await?;

    assert_eq!(
        session.send("prompt with a lost reply").await.unwrap_err(),
        SdkError::RemoteCall(RemoteCallErrorKind::Transport),
    );
    assert_eq!(fixture.submits(), 1);
    Ok(())
}

#[tokio::test]
async fn authenticated_draining_after_submit_keeps_typed_transport_error() -> TestResult {
    use fixture::{Fixture, TurnFault};

    let fixture = Fixture::start_for_turn(TurnFault::DrainingAfterSubmit).await?;
    let profile = fixture.direct_profile(None)?;
    let context = fixture::context(1, 1, std::slice::from_ref(&profile))?;
    let client = consumer::direct(&context, &profile).await?;
    let listed = client.sessions().await?[0].session_ref();
    let mut session = client.attach_ref(&listed).await?;

    assert_eq!(
        session.send("acknowledged prompt").await.unwrap_err(),
        SdkError::RemoteCall(RemoteCallErrorKind::Transport),
    );
    assert_eq!(fixture.submits(), 1);
    Ok(())
}

#[tokio::test]
async fn authenticated_clean_stream_end_stops_submit_with_typed_transport_error() -> TestResult {
    use fixture::{CreateFault, Fixture};

    let fixture = Fixture::start("turn-host", 7, CreateFault::Refused).await?;
    let profile = fixture.direct_profile(None)?;
    let context = fixture::context(1, 1, std::slice::from_ref(&profile))?;
    let client = consumer::direct(&context, &profile).await?;
    let listed = client.sessions().await?[0].session_ref();
    let mut displaced = client.attach_ref(&listed).await?;
    let _replacement = client.attach_ref(&listed).await?;

    assert_eq!(
        displaced
            .send("prompt for a closed attachment")
            .await
            .unwrap_err(),
        SdkError::RemoteCall(RemoteCallErrorKind::Transport),
    );
    assert_eq!(fixture.submits(), 0);
    Ok(())
}

#[cfg(feature = "onion")]
#[path = "node_session/live_onion.rs"]
mod live_onion;
