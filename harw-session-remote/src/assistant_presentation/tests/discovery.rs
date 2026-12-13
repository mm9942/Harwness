use harw_protocol::uia::{DiscoveryCursor, DiscoveryLimit};

use super::*;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn local_row() -> TestResult<AssistantPresentationSnapshot> {
    let mut row = snapshot()?;
    row.instance.key.scope.issuer = row.instance.coordinator.node.clone();
    row.instance.key.scope.issuer_key_fingerprint = row.instance.coordinator.key_fingerprint;
    Ok(row)
}

#[test]
fn discovery_negotiates_only_on_a_bounded_observe_presentation_visit() {
    let options = connect_options();
    assert_eq!(options.limits.max_message_bytes, 8 * 1024);
    assert_eq!(options.limits.max_frame_bytes, 8 * 1024);
    assert_eq!(options.limits.max_in_flight, 1);
    let mut ack = HelloAck {
        wire_minor: SESSION_WIRE_MINOR,
        features: options.features.clone(),
        host_epoch: 2,
        granted: ClientCaps::OBSERVE,
    };
    assert!(negotiated(&ack, &options));
    ack.host_epoch = 0;
    assert!(!negotiated(&ack, &options));
    ack.host_epoch = 2;
    ack.granted.steer = true;
    assert!(!negotiated(&ack, &options));
    ack.granted = ClientCaps::OBSERVE;
    ack.features.push(ASSISTANT_HISTORY_FEATURE.into());
    assert!(!negotiated(&ack, &options));
    ack.features.pop();
    ack.features.reverse();
    assert!(!negotiated(&ack, &options));
    ack.features.pop();
    assert!(!negotiated(&ack, &options));
}

#[tokio::test]
async fn filtered_files_ack_is_neither_legacy_presentation_nor_discovery() -> TestResult {
    let options = connect_options();
    for mut features in [
        vec![ASSISTANT_PRESENTATION_FEATURE.to_owned()],
        options.features.clone(),
    ] {
        features.push(harw_protocol::session_wire::features::CLOUD_FILES_V1.into());
        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let mut server = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
        let client = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
        let respond = async {
            let frame = server.next().await.ok_or("missing hello")??;
            let Inbound::Request(hello) = decode(frame, &options.limits)? else {
                return Err("expected hello".into());
            };
            let ack = HelloAck {
                wire_minor: SESSION_WIRE_MINOR,
                features,
                host_epoch: 2,
                granted: ClientCaps::OBSERVE,
            };
            let reply = ok_response(hello.id, serde_json::to_value(ack)?);
            server.send(encode_response(&reply)?).await?;
            Ok::<_, Box<dyn std::error::Error>>(())
        };
        let node = NodeId::try_from_str("node")?;
        let (sent, connection) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                respond,
                crate::conn::start(client, &options, Some(node), false)
            )
        })
        .await?;
        sent?;
        let connection = connection?;
        // Generic Session compatibility hides the unoffered Files claim.
        assert!(negotiated(connection.hello_ack(), &options));
        assert!(!negotiated_connection(&connection, &options));
    }
    Ok(())
}

#[test]
fn discovery_checks_every_row_before_binding_the_viewer() -> TestResult {
    let first = local_row()?;
    let node = &first.instance.coordinator.node;
    let owner = OnceLock::new();
    let request = DiscoveryRequest::default();
    let mut second = first.clone();
    second.instance.key.instance_id = AssistantInstanceId::parse("assistant-2")?;
    let check = |row| {
        let page = DiscoveryPage {
            entries: vec![first.clone(), row],
            next: None,
        };
        validate_discovery(&request, &page, node, [2; 32], 2, &owner)
    };
    // Same ID under either the same or a different owner. Distinct scopes
    // are distinct keys to the generic page validator.
    assert!(check(first.clone()).is_err());
    let mut foreign = first.clone();
    foreign.instance.key.scope.user_id = "other".into();
    assert!(check(foreign).is_err());
    let mut foreign = second.clone();
    foreign.instance.key.scope.tenant = TenantId::try_from_str("other")?;
    assert!(check(foreign).is_err());
    let mut wrong = second.clone();
    wrong.instance.coordinator.epoch = NonZeroU64::MIN;
    assert!(check(wrong).is_err());
    let mut wrong = second.clone();
    wrong.instance.coordinator.node = NodeId::try_from_str("other")?;
    assert!(check(wrong).is_err());
    let mut wrong = second.clone();
    wrong.instance.coordinator.key_fingerprint = [3; 32];
    assert!(check(wrong).is_err());
    let mut extra = second.clone();
    extra
        .capabilities
        .push(AssistantCapability::ReadConversation);
    assert!(check(extra).is_err());
    let mut extra = second.clone();
    extra.unread_count = Some(1);
    assert!(check(extra).is_err());
    let mut extra = second.clone();
    extra.description = Some("private detail".into());
    assert!(check(extra).is_err());
    let mut extra = second.clone();
    extra.avatar = Some(harw_protocol::MediaRef::new(
        ContentDigest::of(b"avatar"),
        harw_protocol::ImageFormat::Png,
        1024,
        32,
        32,
    )?);
    assert!(check(extra).is_err());

    let mut issuer = first.clone();
    issuer.instance.key.scope.issuer = NodeId::try_from_str("other")?;
    let mut pin = first.clone();
    pin.instance.key.scope.issuer_key_fingerprint = [3; 32];
    for wrong in [issuer, pin] {
        let page = DiscoveryPage {
            entries: vec![wrong],
            next: None,
        };
        assert!(validate_discovery(&request, &page, node, [2; 32], 2, &owner).is_err());
    }
    assert!(owner.get().is_none());
    check(second)?;
    assert!(owner.get() == Some(&first.instance.key.scope));
    Ok(())
}

#[tokio::test]
async fn discovery_sends_only_page_parameters_and_rejects_a_changed_owner() -> TestResult {
    let first = local_row()?;
    let expected = first.clone();
    let mut foreign = first.clone();
    foreign.instance.key.scope.user_id = "other".into();
    let (client_io, server_io) = tokio::io::duplex(16 * 1024);
    let (finish, held) = tokio::sync::oneshot::channel();
    let mut server = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
    let task = tokio::spawn(async move {
        let limits = connect_options().limits;
        let hello = server
            .next()
            .await
            .ok_or("missing hello")?
            .map_err(|_| "read hello")?;
        let Inbound::Request(hello) = decode(hello, &limits).map_err(|_| "decode hello")? else {
            return Err("expected hello");
        };
        let params: HelloParams = serde_json::from_value(hello.params).map_err(|_| "hello")?;
        assert_eq!(
            params.features.as_slice(),
            [ASSISTANT_PRESENTATION_FEATURE, ASSISTANT_DISCOVERY_FEATURE]
        );
        assert_eq!(params.requested_caps, Some(ClientCaps::OBSERVE));
        let ack = HelloAck {
            wire_minor: SESSION_WIRE_MINOR,
            features: params.features,
            host_epoch: 2,
            granted: ClientCaps::OBSERVE,
        };
        let reply = ok_response(hello.id, serde_json::to_value(ack).map_err(|_| "ack")?);
        server
            .send(encode_response(&reply).map_err(|_| "encode hello ack")?)
            .await
            .map_err(|_| "send hello ack")?;

        for (params, response) in [
            (
                serde_json::json!({"limit": 1}),
                serde_json::json!({"entries": [first], "next": "page2"}),
            ),
            (
                serde_json::json!({"limit": 1, "cursor": "page2"}),
                serde_json::json!({"entries": [first], "next": "page2"}),
            ),
            (
                serde_json::json!({"limit": 1, "cursor": "page2"}),
                serde_json::json!({"entries": [foreign]}),
            ),
        ] {
            let frame = server
                .next()
                .await
                .ok_or("missing page")?
                .map_err(|_| "read page")?;
            let Inbound::Request(call) = decode(frame, &limits).map_err(|_| "decode page")? else {
                return Err("expected page");
            };
            assert_eq!(call.method, METHOD_ASSISTANT_DISCOVERY);
            assert_eq!(call.params, params);
            let reply = ok_response(call.id, response);
            server
                .send(encode_response(&reply).map_err(|_| "encode page")?)
                .await
                .map_err(|_| "send page")?;
        }
        held.await.map_err(|_| "client fixture ended")?;
        Ok::<_, &'static str>(())
    });
    let ws = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
    let node = expected.instance.coordinator.node.clone();
    let connection = crate::conn::start(ws, &connect_options(), Some(node.clone()), false).await?;
    assert!(negotiated_connection(&connection, &connect_options()));
    let channel = AssistantPresentationConnection::new(
        connection,
        node,
        [2; 32],
        AssistantReceiptSource::fixture(),
    );
    let mut request = DiscoveryRequest {
        cursor: None,
        limit: DiscoveryLimit::try_from(1)?,
    };
    let stopped = ConnectCancellation::new();
    stopped.cancel();
    assert!(matches!(
        channel.discover(&request, &stopped).await,
        Err(PortError::Transport(_))
    ));
    let cancel = ConnectCancellation::new();
    let page = channel.discover(&request, &cancel).await?;
    assert!(page.entries == [expected]);
    assert!(page.next == Some(DiscoveryCursor::try_from("page2".to_owned())?));
    request.cursor = page.next;
    assert!(matches!(
        channel.discover(&request, &cancel).await,
        Err(PortError::Protocol(_))
    ));
    assert!(matches!(
        channel.discover(&request, &cancel).await,
        Err(PortError::Denied(_))
    ));
    channel.retire();
    assert!(matches!(
        channel.discover(&request, &cancel).await,
        Err(PortError::Transport(_))
    ));
    finish.send(()).map_err(|_| "server fixture ended")?;
    task.await??;
    Ok(())
}
