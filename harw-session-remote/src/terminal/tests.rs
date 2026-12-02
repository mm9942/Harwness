use super::*;
use harw_session_ws::Role;
use tokio::io::DuplexStream;

const ID: &str = "11111111111111111111111111111111";
const REQUEST: &str = "22222222222222222222222222222222";
const SIZE: TerminalSize = TerminalSize { rows: 24, cols: 80 };
const LIMITS: TerminalLimits = TerminalLimits {
    max_block_bytes: 4096,
    output_buffer_bytes: 65536,
    detached_grace_secs: 30,
    idle_secs: 60,
    lifetime_secs: 3600,
    sessions_per_device: 2,
    sessions_per_node: 8,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
type Peer = WebSocketStream<DuplexStream>;

async fn text(peer: &mut Peer, control: Server) -> TestResult {
    peer.send(Message::Text(serde_json::to_string(&control)?.into()))
        .await?;
    Ok(())
}

async fn request(peer: &mut Peer) -> TestResult<Client> {
    match peer.next().await.transpose()? {
        Some(Message::Text(frame)) => Ok(Client::decode(frame.as_bytes())?),
        _ => Err(std::io::Error::other("expected terminal control").into()),
    }
}

async fn pair() -> TestResult<(TerminalConnection<DuplexStream>, Peer)> {
    let (a, b) = tokio::io::duplex(8192);
    let client = WebSocketStream::from_raw_socket(a, Role::Client, None).await;
    let mut peer = WebSocketStream::from_raw_socket(b, Role::Server, None).await;
    let (client, peer) = tokio::join!(
        TerminalConnection::negotiate(client, NodeId::try_from_str("terminal-node")?),
        async {
            assert_eq!(
                request(&mut peer).await?,
                Client::Hello {
                    feature: TERMINAL_FEATURE.into()
                }
            );
            text(
                &mut peer,
                Server::Ready {
                    feature: TERMINAL_FEATURE.into(),
                    profiles: vec![TerminalProfileInfo {
                        id: "ops".into(),
                        account: "harw-shell".into(),
                    }],
                    limits: LIMITS,
                },
            )
            .await?;
            Ok::<_, Box<dyn std::error::Error>>(peer)
        },
    );
    Ok((client?, peer?))
}

fn snapshot() -> TerminalSnapshot {
    TerminalSnapshot {
        handle: TerminalHandle {
            id: ID.into(),
            epoch: 1,
        },
        profile: "ops".into(),
        open_request_id: REQUEST.into(),
        state: TerminalState::Detached,
        size: SIZE,
        input_offset: 10,
        output_start: 4,
        output_end: 20,
        exit_code: None,
        signal: None,
    }
}

#[tokio::test]
async fn duplicate_open_receipts_do_not_create_an_ambiguous_list() -> TestResult {
    let (mut client, mut peer) = pair().await?;
    client.begin_list().await?;
    assert_eq!(request(&mut peer).await?, Client::List);
    let first = snapshot();
    let mut second = first.clone();
    second.handle.id = "33333333333333333333333333333333".into();
    text(
        &mut peer,
        Server::Listed {
            sessions: vec![first, second],
        },
    )
    .await?;
    assert!(matches!(
        client.next_event().await,
        Err(TerminalError::OutcomeUnknown(Disconnect::Protocol))
    ));
    Ok(())
}

#[tokio::test]
async fn lost_open_reconciles_on_list_and_cannot_be_submitted_again() -> TestResult {
    let (mut client, mut peer) = pair().await?;
    let mut intent = OpenIntent::new("ops", SIZE)?;
    client.begin_open(&mut intent).await?;
    assert_eq!(
        request(&mut peer).await?,
        Client::Open {
            request_id: intent.request_id().into(),
            profile: "ops".into(),
            size: SIZE,
        }
    );
    drop(peer);
    assert!(matches!(
        client.next_event().await,
        Err(TerminalError::OutcomeUnknown(Disconnect::Transport))
    ));
    assert_eq!(intent.reconcile(&[]), None);

    let (mut reconnected, mut peer) = pair().await?;
    assert_eq!(
        reconnected.begin_open(&mut intent).await,
        Err(TerminalError::Invalid)
    );
    reconnected.begin_list().await?;
    assert_eq!(request(&mut peer).await?, Client::List);
    let mut observed = snapshot();
    observed.open_request_id = intent.request_id().into();
    // The operator may have resized it since the open receipt was stored.
    observed.size.cols = 40;
    text(
        &mut peer,
        Server::Listed {
            sessions: vec![observed.clone()],
        },
    )
    .await?;
    let TerminalEvent::Listed(sessions) = reconnected.next_event().await? else {
        return Err(std::io::Error::other("expected list").into());
    };
    assert_eq!(intent.reconcile(&sessions), Some(&observed));
    Ok(())
}

#[tokio::test]
async fn pending_denial_closes_socket_without_a_conclusive_open_result() -> TestResult {
    let (mut client, mut peer) = pair().await?;
    let mut intent = OpenIntent::new("ops", SIZE)?;
    client.begin_open(&mut intent).await?;
    text(
        &mut peer,
        Server::Error {
            code: Refusal::Denied,
        },
    )
    .await?;
    assert!(matches!(
        client.next_event().await,
        Err(TerminalError::OutcomeUnknown(Disconnect::Denied))
    ));
    assert_eq!(
        client.begin_list().await,
        Err(TerminalError::Disconnected(Disconnect::Transport))
    );
    Ok(())
}

#[tokio::test]
async fn attach_requires_fresh_epoch_and_a_gap_before_retained_output() -> TestResult {
    let (mut client, mut peer) = pair().await?;
    let mut attached = snapshot();
    let previous = attached.handle.clone();
    client.begin_attach(&previous, 1).await?;
    assert_eq!(
        request(&mut peer).await?,
        Client::Attach {
            handle: previous.clone(),
            output_offset: 1
        }
    );
    attached.state = TerminalState::Attached;
    attached.handle.epoch = 2;
    text(
        &mut peer,
        Server::Attached {
            session: attached.clone(),
        },
    )
    .await?;
    assert!(
        matches!(client.next_event().await?, TerminalEvent::Attached(session) if session.handle.epoch == 2)
    );
    text(&mut peer, Server::OutputGap { from: 1, to: 4 }).await?;
    assert!(matches!(
        client.next_event().await?,
        TerminalEvent::OutputGap { from: 1, to: 4 }
    ));
    let data = TerminalBlock {
        offset: 4,
        bytes: vec![1, 2, 3],
    };
    peer.send(Message::Binary(data.encode()?.into())).await?;
    assert!(matches!(client.next_event().await?, TerminalEvent::Output(block) if block == data));
    assert_eq!(client.output_offset(), Some(7));

    let (mut client, mut peer) = pair().await?;
    client.begin_attach(&previous, 4).await?;
    attached.handle.epoch = previous.epoch;
    text(&mut peer, Server::Attached { session: attached }).await?;
    assert!(matches!(
        client.next_event().await,
        Err(TerminalError::OutcomeUnknown(Disconnect::Protocol))
    ));
    Ok(())
}

#[tokio::test]
async fn one_input_block_waits_for_kernel_offset_and_transport_loss_drops_it() -> TestResult {
    let (mut client, mut peer) = pair().await?;
    let mut attached = snapshot();
    client.begin_attach(&attached.handle, 4).await?;
    attached.handle.epoch = 2;
    attached.state = TerminalState::Attached;
    text(&mut peer, Server::Attached { session: attached }).await?;
    assert!(matches!(
        client.next_event().await?,
        TerminalEvent::Attached(_)
    ));
    assert!(matches!(request(&mut peer).await?, Client::Attach { .. }));
    client.send_input(b"abcd").await?;
    assert_eq!(client.send_input(b"e").await, Err(TerminalError::Pending));
    let Some(Message::Binary(block)) = peer.next().await.transpose()? else {
        return Err(std::io::Error::other("expected input block").into());
    };
    assert_eq!(TerminalBlock::decode(&block)?.offset, 10);
    text(&mut peer, Server::InputConsumed { offset: 12 }).await?;
    assert!(matches!(
        client.next_event().await?,
        TerminalEvent::InputConsumed {
            offset: 12,
            bytes: 2
        }
    ));
    client.send_input(b"cd").await?;
    let Some(Message::Binary(block)) = peer.next().await.transpose()? else {
        return Err(std::io::Error::other("expected next input block").into());
    };
    assert_eq!(TerminalBlock::decode(&block)?.offset, 12);
    drop(peer);
    assert!(matches!(
        client.next_event().await,
        Err(TerminalError::OutcomeUnknown(Disconnect::Transport))
    ));
    assert!(client.output_offset().is_none());
    assert!(!client.has_pending());
    Ok(())
}

#[tokio::test]
async fn final_state_does_not_confirm_pending_input() -> TestResult {
    let (mut client, mut peer) = pair().await?;
    let mut session = snapshot();
    client.begin_attach(&session.handle, 20).await?;
    session.handle.epoch = 2;
    session.state = TerminalState::Attached;
    text(
        &mut peer,
        Server::Attached {
            session: session.clone(),
        },
    )
    .await?;
    assert!(matches!(
        client.next_event().await?,
        TerminalEvent::Attached(_)
    ));
    client.send_input(b"private").await?;
    session.state = TerminalState::Exited;
    session.exit_code = Some(7);
    text(&mut peer, Server::Status { session }).await?;
    assert!(
        matches!(client.next_event().await?, TerminalEvent::State(session) if session.exit_code == Some(7))
    );
    assert!(client.has_pending());
    drop(peer);
    assert!(matches!(
        client.next_event().await,
        Err(TerminalError::OutcomeUnknown(Disconnect::Transport))
    ));
    Ok(())
}

#[tokio::test]
async fn ungranted_profile_never_sends_an_open() -> TestResult {
    let (mut client, mut peer) = pair().await?;
    let mut intent = OpenIntent::new("ungranted", SIZE)?;
    assert_eq!(
        client.begin_open(&mut intent).await,
        Err(TerminalError::Refused(Refusal::Denied))
    );
    client.begin_list().await?;
    assert_eq!(request(&mut peer).await?, Client::List);
    Ok(())
}

#[tokio::test]
async fn hello_denial_does_not_create_a_terminal_connection() -> TestResult {
    let (a, b) = tokio::io::duplex(8192);
    let socket = WebSocketStream::from_raw_socket(a, Role::Client, None).await;
    let mut peer = WebSocketStream::from_raw_socket(b, Role::Server, None).await;
    let (client, verdict) = tokio::join!(
        TerminalConnection::negotiate(socket, NodeId::try_from_str("terminal-node")?),
        async {
            if !matches!(request(&mut peer).await?, Client::Hello { .. }) {
                return Err(std::io::Error::other("expected terminal hello").into());
            }
            text(
                &mut peer,
                Server::Error {
                    code: Refusal::Denied,
                },
            )
            .await
        },
    );
    verdict?;
    assert!(matches!(
        client,
        Err(TerminalError::Refused(Refusal::Denied))
    ));
    Ok(())
}

#[tokio::test]
async fn only_backpressure_confirms_zero_input_consumption() -> TestResult {
    let (mut client, mut peer) = pair().await?;
    let mut attached = snapshot();
    client.begin_attach(&attached.handle, 4).await?;
    attached.handle.epoch = 2;
    attached.state = TerminalState::Attached;
    text(&mut peer, Server::Attached { session: attached }).await?;
    assert!(matches!(
        client.next_event().await?,
        TerminalEvent::Attached(_)
    ));
    assert!(matches!(request(&mut peer).await?, Client::Attach { .. }));
    for code in [Refusal::Backpressure, Refusal::Stale] {
        client.send_input(b"a").await?;
        let Some(Message::Binary(data)) = peer.next().await.transpose()? else {
            return Err(std::io::Error::other("expected binary input").into());
        };
        assert_eq!(TerminalBlock::decode(&data)?.offset, 10);
        text(&mut peer, Server::Error { code }).await?;
        match code {
            Refusal::Backpressure => assert!(matches!(
                client.next_event().await?,
                TerminalEvent::Refused(Refusal::Backpressure)
            )),
            _ => assert!(matches!(
                client.next_event().await,
                Err(TerminalError::OutcomeUnknown(Disconnect::Unavailable))
            )),
        }
    }
    Ok(())
}

async fn keyboard_pair() -> TestResult<(TerminalConnection<DuplexStream>, Peer)> {
    let (mut client, mut peer) = pair().await?;
    let mut session = snapshot();
    client.begin_attach(&session.handle, 20).await?;
    session.handle.epoch += 1;
    session.state = TerminalState::Attached;
    text(&mut peer, Server::Attached { session }).await?;
    assert!(matches!(
        client.next_event().await?,
        TerminalEvent::Attached(_)
    ));
    assert!(matches!(request(&mut peer).await?, Client::Attach { .. }));
    Ok((client, peer))
}

#[tokio::test]
async fn keyboard_burst_reaches_the_peer_before_any_receipts() -> TestResult {
    let (mut client, mut peer) = keyboard_pair().await?;
    for index in 0..MAX_IN_FLIGHT_INPUT {
        let byte = b'a' + index as u8;
        client.send_immediate_input(&[byte]).await?;
        let Some(Message::Binary(block)) = peer.next().await.transpose()? else {
            return Err(std::io::Error::other("expected input block").into());
        };
        let block = TerminalBlock::decode(&block)?;
        assert_eq!(block.offset, 10 + index as u64);
        assert_eq!(block.bytes, [byte]);
    }
    assert_eq!(
        client.send_immediate_input(b"!").await,
        Err(TerminalError::Pending)
    );
    for index in 0..MAX_IN_FLIGHT_INPUT {
        let offset = 11 + index as u64;
        text(&mut peer, Server::InputConsumed { offset }).await?;
        assert!(matches!(
            client.next_event().await?,
            TerminalEvent::InputConsumed { offset: actual, bytes: 1 } if actual == offset
        ));
    }
    assert!(!client.has_pending());
    Ok(())
}

#[tokio::test]
async fn keyboard_burst_stops_after_an_incomplete_write() -> TestResult {
    for reply in [
        Server::InputConsumed { offset: 11 },
        Server::Error {
            code: Refusal::Backpressure,
        },
    ] {
        let (mut client, mut peer) = keyboard_pair().await?;
        client.send_immediate_input(b"ab").await?;
        client.send_immediate_input(b"cd").await?;
        text(&mut peer, reply).await?;
        assert!(matches!(
            client.next_event().await,
            Err(TerminalError::OutcomeUnknown(Disconnect::Unavailable))
        ));
        assert!(!client.can_send_immediate_input(1));
    }
    Ok(())
}
