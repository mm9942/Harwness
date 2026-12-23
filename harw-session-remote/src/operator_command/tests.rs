use super::*;
use harw_session_ws::Role;
use tokio::io::DuplexStream;

fn profile() -> ProfileInfo {
    ProfileInfo {
        id: "diagnostics".into(),
        account: "command".into(),
        cwd: "scratch".into(),
        argv: vec!["/usr/bin/uname".into()],
    }
}

async fn setup() -> (
    NodeId,
    Connection<DuplexStream>,
    WebSocketStream<DuplexStream>,
) {
    let node = NodeId::try_from_str("command-node").expect("fixture node");
    let (client, server) = tokio::io::duplex(8192);
    let client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
    let mut server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
    let (connection, ()) = tokio::join!(Connection::negotiate(client, node.clone()), async {
        assert!(matches!(read_request(&mut server).await, Client::Hello));
        send_control(
            &mut server,
            Server::Ready {
                profiles: vec![profile()],
            },
        )
        .await;
    });
    (node, connection.expect("ready command socket"), server)
}

async fn read_request(socket: &mut WebSocketStream<DuplexStream>) -> Client {
    let Message::Text(text) = socket.next().await.expect("request").expect("valid frame") else {
        panic!("expected command control")
    };
    decode(text.as_bytes()).expect("valid control")
}

async fn send_control(socket: &mut WebSocketStream<DuplexStream>, control: Server) {
    let json = serde_json::to_string(&control).expect("valid reply");
    socket
        .send(Message::Text(json.into()))
        .await
        .expect("send command control");
}

fn intent(node: NodeId) -> Intent {
    let profile = profile();
    Intent::new(node, profile.id, profile.cwd, profile.argv).expect("valid intent")
}

fn accepted(intent: &Intent) -> CommandStatus {
    CommandStatus {
        receipt: intent.receipt.clone(),
        profile: intent.spec.profile.clone(),
        cwd: intent.spec.cwd.clone(),
        state: CommandState::Pending,
        exit_code: None,
        signal: None,
        stdout_bytes: 0,
        stderr_bytes: 0,
        stdout_truncated: false,
        stderr_truncated: false,
    }
}

#[tokio::test]
async fn fleet_commit_lost_reply_keeps_the_original_c1_receipt_and_cannot_repeat() {
    use harw_protocol::fleet_process::ProcessPlacement;
    use harw_protocol::fleet_turn::FleetWorkerPeer;
    use std::num::NonZeroU64;

    let (node, mut connection, mut peer) = setup().await;
    let profile = profile();
    let id = "0000000000000000000000000000c101".to_owned();
    let spec = CommandSpec {
        node: node.clone(),
        profile: profile.id.clone(),
        cwd: profile.cwd.clone(),
        argv: profile.argv.clone(),
    };
    let receipt = Receipt {
        request_id: id.clone(),
        digest: spec.digest().unwrap(),
    };
    let offer = ProcessOffer {
        nonce: [33; 32],
        placement: ProcessPlacement {
            fleet: "fleet".into(),
            tenant: "tenant".into(),
            worker_epoch: NonZeroU64::MIN,
            owner_epoch: NonZeroU64::MIN,
            owner_instance: "worker".into(),
            owner_onion: "client.onion:443".into(),
            worker: FleetWorkerPeer {
                node: node.as_str().into(),
                fingerprint: [23; 32],
                onion: "control.onion:443".into(),
            },
            profile: profile.id.clone(),
            account: profile.account.clone(),
            profile_fingerprint: profile.fingerprint().unwrap(),
            receipt: receipt.clone(),
        },
    };
    let (prepared, ()) = tokio::join!(
        connection.prepare_fleet_process(&profile.id, id.clone()),
        async {
            assert!(
                matches!(read_request(&mut peer).await, Client::FleetPrepareV1 { profile: requested, request_id }
            if requested == profile.id && request_id == id)
            );
            send_control(
                &mut peer,
                Server::FleetOfferV1 {
                    offer: offer.clone(),
                },
            )
            .await;
        }
    );
    assert_eq!(prepared, Ok(offer.clone()));
    let (result, ()) = tokio::join!(connection.commit_fleet_process(&offer), async {
        assert!(
            matches!(read_request(&mut peer).await, Client::FleetCommitV1 { nonce } if nonce == offer.nonce)
        );
        drop(peer);
    });
    assert_eq!(result, Err(CommandError::OutcomeUnknown));
    assert_eq!(
        connection.commit_fleet_process(&offer).await,
        Err(CommandError::Invalid)
    );
    let (_, mut attached, mut peer) = setup().await;
    let final_status = CommandStatus {
        receipt: receipt.clone(),
        profile: profile.id,
        cwd: profile.cwd,
        state: CommandState::Exited,
        exit_code: Some(0),
        signal: None,
        stdout_bytes: 0,
        stderr_bytes: 0,
        stdout_truncated: false,
        stderr_truncated: false,
    };
    let (read, ()) = tokio::join!(attached.status(&receipt), async {
        assert!(
            matches!(read_request(&mut peer).await, Client::Status { receipt: original } if original == receipt)
        );
        send_control(
            &mut peer,
            Server::Status {
                status: final_status.clone(),
            },
        )
        .await;
    });
    assert_eq!(read, Ok(final_status));
}

#[tokio::test]
async fn lost_ack_consumes_intent_and_reconciliation_only_requests_status() {
    let (node, mut connection, mut peer) = setup().await;
    let mut intent = intent(node);
    let receipt = intent.receipt().clone();
    let (result, ()) = tokio::join!(connection.submit(&mut intent), async {
        assert!(
            matches!(read_request(&mut peer).await, Client::Submit { receipt: wire, .. } if wire == receipt)
        );
        drop(peer);
    });
    assert_eq!(result, Err(CommandError::OutcomeUnknown));
    let (_, mut fresh, mut peer) = setup().await;
    assert_eq!(fresh.submit(&mut intent).await, Err(CommandError::Invalid));
    let mut status = accepted(&intent);
    status.state = CommandState::OutcomeUnknown;
    let (result, ()) = tokio::join!(fresh.status(&receipt), async {
        assert!(
            matches!(read_request(&mut peer).await, Client::Status { receipt: wire } if wire == receipt)
        );
        send_control(
            &mut peer,
            Server::Status {
                status: status.clone(),
            },
        )
        .await;
    });
    assert_eq!(result, Ok(status));
}

#[tokio::test]
async fn retired_route_discards_a_buffered_command_reply_and_never_issues_a_second_submit() {
    use tokio_util::sync::CancellationToken;
    let (node, mut connection, mut peer) = setup().await;
    let retired = CancellationToken::new();
    connection.route = Some(crate::ChannelLiveness::new(retired.clone(), None));
    let mut prepared = intent(node);
    let status = accepted(&prepared);
    let submission = connection
        .begin_submit(&mut prepared)
        .await
        .expect("first write");
    assert!(
        matches!(read_request(&mut peer).await, Client::Submit { receipt, .. } if receipt == status.receipt)
    );
    send_control(
        &mut peer,
        Server::Submitted {
            status: status.clone(),
            streaming: true,
        },
    )
    .await;
    retired.cancel();
    assert_eq!(submission.finish().await, Err(CommandError::OutcomeUnknown));
    assert!(connection.profiles().is_empty());
    assert!(!connection.is_streaming());
    let (_, mut fresh, mut peer) = setup().await;
    assert_eq!(
        fresh.submit(&mut prepared).await,
        Err(CommandError::Invalid)
    );
    let (read, ()) = tokio::join!(fresh.status(prepared.receipt()), async {
        assert!(
            matches!(read_request(&mut peer).await, Client::Status { receipt } if receipt == status.receipt)
        );
        send_control(
            &mut peer,
            Server::Status {
                status: status.clone(),
            },
        )
        .await;
    });
    assert_eq!(read, Ok(status));
}

#[tokio::test]
async fn independent_output_offsets_must_agree_with_the_final_receipt() {
    let (node, mut connection, mut peer) = setup().await;
    let mut intent = intent(node);
    let status = accepted(&intent);
    let (result, ()) = tokio::join!(connection.submit(&mut intent), async {
        assert!(matches!(
            read_request(&mut peer).await,
            Client::Submit { .. }
        ));
        send_control(
            &mut peer,
            Server::Submitted {
                status: status.clone(),
                streaming: true,
            },
        )
        .await;
    });
    assert_eq!(result, Ok(status.clone()));
    for (channel, bytes) in [(Channel::Stdout, b"out"), (Channel::Stderr, b"err")] {
        let frame = OutputBlock {
            channel,
            offset: 0,
            bytes: bytes.to_vec(),
        }
        .encode()
        .expect("valid output");
        peer.send(Message::Binary(frame.into()))
            .await
            .expect("send raw block");
        assert!(
            matches!(connection.next_event().await, Ok(Event::Output(block)) if block.channel == channel && block.bytes == bytes)
        );
    }
    let finished = CommandStatus {
        state: CommandState::Exited,
        exit_code: Some(0),
        stdout_bytes: 3,
        stderr_bytes: 4,
        ..status
    };
    send_control(&mut peer, Server::Finished { status: finished }).await;
    assert!(matches!(
        connection.next_event().await,
        Err(CommandError::OutcomeUnknown)
    ));
}

#[tokio::test]
async fn authenticated_stream_denial_withdraws_output_without_claiming_an_execution_result() {
    for (response, expected) in [
        (Some(Refusal::Denied), CommandError::StreamDenied),
        (Some(Refusal::Unavailable), CommandError::OutcomeUnknown),
        (None, CommandError::OutcomeUnknown),
    ] {
        let (node, mut connection, mut peer) = setup().await;
        let mut intent = intent(node);
        let status = accepted(&intent);
        let (result, ()) = tokio::join!(connection.submit(&mut intent), async {
            assert!(matches!(
                read_request(&mut peer).await,
                Client::Submit { .. }
            ));
            send_control(
                &mut peer,
                Server::Submitted {
                    status: status.clone(),
                    streaming: true,
                },
            )
            .await;
        });
        assert_eq!(result, Ok(status));

        let block = OutputBlock {
            channel: Channel::Stdout,
            offset: 0,
            bytes: b"out".to_vec(),
        };
        let frame = block.encode().expect("valid output");
        peer.send(Message::Binary(frame.into()))
            .await
            .expect("send output");
        assert!(matches!(
            connection.next_event().await,
            Ok(Event::Output(_))
        ));
        if let Some(code) = response {
            send_control(&mut peer, Server::Error { code }).await;
        }
        drop(peer);
        assert!(matches!(connection.next_event().await, Err(actual) if actual == expected));
        assert!(!connection.is_streaming());
        assert_eq!(
            connection.submit(&mut intent).await,
            Err(CommandError::Invalid)
        );
    }
}

#[tokio::test]
async fn cancellation_error_does_not_claim_that_a_started_cancel_was_refused() {
    let (node, mut connection, mut peer) = setup().await;
    let receipt = intent(node).receipt().clone();
    let committed = std::sync::atomic::AtomicBool::new(false);
    let (result, ()) = tokio::join!(connection.cancel(&receipt), async {
        assert!(
            matches!(read_request(&mut peer).await, Client::Cancel { receipt: wire } if wire == receipt)
        );
        // The real broker sets its live stop flag before persisting the
        // cancelling receipt. Failure of that write can return Unavailable
        // while the command worker is already stopping the process.
        committed.store(true, std::sync::atomic::Ordering::Release);
        send_control(
            &mut peer,
            Server::Error {
                code: Refusal::Unavailable,
            },
        )
        .await;
    });
    assert!(committed.load(std::sync::atomic::Ordering::Acquire));
    assert_eq!(result, Err(CommandError::OutcomeUnknown));
}

#[tokio::test]
async fn read_only_status_error_remains_a_retryable_query_failure() {
    let (node, mut connection, mut peer) = setup().await;
    let receipt = intent(node).receipt().clone();
    let (result, ()) = tokio::join!(connection.status(&receipt), async {
        assert!(
            matches!(read_request(&mut peer).await, Client::Status { receipt: wire } if wire == receipt)
        );
        send_control(
            &mut peer,
            Server::Error {
                code: Refusal::Unavailable,
            },
        )
        .await;
    });
    assert_eq!(result, Err(CommandError::Refused(Refusal::Unavailable)));
}

fn shell() -> ExpressionProfile {
    ExpressionProfile {
        id: "shell".into(),
        account: "harw_shell".into(),
        cwds: vec!["scratch".into()],
        interpreter: vec!["/usr/bin/bash".into(), "-c".into()],
    }
}

async fn negotiated(
    expressions: Vec<ExpressionProfile>,
) -> (
    Result<Connection<DuplexStream>, CommandError>,
    WebSocketStream<DuplexStream>,
) {
    let node = NodeId::try_from_str("command-node").expect("fixture node");
    let (client, server) = tokio::io::duplex(8192);
    let client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
    let mut server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
    let (connection, ()) = tokio::join!(Connection::negotiate(client, node), async {
        let Message::Text(hello) = server.next().await.expect("hello").expect("frame") else {
            panic!("expected command control")
        };
        assert!(
            decode::<Hello>(hello.as_bytes())
                .expect("hello")
                .shell_expressions
        );
        send_control(
            &mut server,
            Server::ExpressionReadyV1 {
                profiles: vec![profile()],
                expressions,
            },
        )
        .await;
    });
    (connection, server)
}

#[tokio::test]
async fn an_expression_is_sent_once_and_only_for_the_announced_profile() {
    let (connection, mut peer) = negotiated(vec![shell()]).await;
    let mut connection = connection.expect("ready command socket");
    assert_eq!(connection.profiles(), [profile()]);
    assert_eq!(connection.expression_profiles(), [shell()]);
    let node = connection.node().clone();
    let changed = ExpressionProfile {
        account: "other".into(),
        ..shell()
    };
    let mut stale = ExpressionIntent::new(node.clone(), &changed, "scratch".into(), "id".into())
        .expect("valid intent");
    assert_eq!(
        connection.submit_expression(&mut stale).await,
        Err(CommandError::Invalid)
    );
    let text = "uname -a |\n\twc -c ";
    let mut intent =
        ExpressionIntent::new(node, &shell(), "scratch".into(), text.into()).expect("valid intent");
    let receipt = intent.receipt().clone();
    let (result, ()) = tokio::join!(connection.submit_expression(&mut intent), async {
        let Client::SubmitExpressionV1 {
            spec,
            receipt: sent,
        } = read_request(&mut peer).await
        else {
            panic!("expected a shell expression")
        };
        assert_eq!(spec.expression, text);
        assert_eq!(sent, receipt);
        assert_eq!(spec.digest(), Ok(receipt.digest));
        send_control(
            &mut peer,
            Server::Error {
                code: Refusal::Denied,
            },
        )
        .await;
    });
    assert_eq!(result, Err(CommandError::Refused(Refusal::Denied)));
    assert_eq!(
        connection.submit_expression(&mut intent).await,
        Err(CommandError::Invalid)
    );
}

#[tokio::test]
async fn an_expression_profile_cannot_reuse_a_fixed_id() {
    let reused = ExpressionProfile {
        id: profile().id,
        ..shell()
    };
    let (connection, _peer) = negotiated(vec![reused]).await;
    assert!(matches!(connection, Err(CommandError::Protocol)));
}
