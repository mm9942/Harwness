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
    pair_with_version(TerminalVersion::V1).await
}

async fn pair_with_version(
    version: TerminalVersion,
) -> TestResult<(TerminalConnection<DuplexStream>, Peer)> {
    let (a, b) = tokio::io::duplex(8192);
    let client = WebSocketStream::from_raw_socket(a, Role::Client, None).await;
    let mut peer = WebSocketStream::from_raw_socket(b, Role::Server, None).await;
    let (client, peer) = tokio::join!(
        TerminalConnection::negotiate(client, NodeId::try_from_str("terminal-node")?, version),
        async {
            assert_eq!(
                request(&mut peer).await?,
                Client::Hello {
                    feature: version.feature().into()
                }
            );
            text(
                &mut peer,
                Server::Ready {
                    feature: version.feature().into(),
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

#[cfg(feature = "onion")]
#[tokio::test]
async fn saved_open_lookup_sends_only_list_and_requires_exact_receipt() -> TestResult {
    let (mut client, mut peer) = pair().await?;
    let profile = TerminalProfileInfo {
        id: "ops".into(),
        account: "harw-shell".into(),
    };
    let mut wrong_profile = snapshot();
    wrong_profile.profile = "other".into();
    let expected = snapshot();
    let (observed, reply) = tokio::join!(client.lookup_saved_open(REQUEST, &profile), async {
        assert_eq!(request(&mut peer).await?, Client::List);
        text(
            &mut peer,
            Server::Listed {
                sessions: vec![expected.clone()],
            },
        )
        .await
    },);
    reply?;
    assert_eq!(observed?, Some(expected));

    let (observed, reply) = tokio::join!(client.lookup_saved_open(REQUEST, &profile), async {
        assert_eq!(request(&mut peer).await?, Client::List);
        text(
            &mut peer,
            Server::Listed {
                sessions: vec![wrong_profile],
            },
        )
        .await
    },);
    reply?;
    assert!(observed?.is_none());
    Ok(())
}

#[cfg(feature = "onion")]
#[tokio::test]
async fn saved_open_lookup_denies_changed_account_before_sending_list() -> TestResult {
    let (mut client, mut peer) = pair().await?;
    let profile = TerminalProfileInfo {
        id: "ops".into(),
        account: "other-account".into(),
    };
    assert!(matches!(
        client.lookup_saved_open(REQUEST, &profile).await,
        Err(TerminalError::Refused(Refusal::Denied))
    ));
    let sent = tokio::select! {
        biased;
        sent = peer.next() => sent.is_some(),
        () = std::future::ready(()) => false,
    };
    assert!(!sent);
    Ok(())
}

#[tokio::test]
async fn revoked_socket_keeps_the_terminal_denial_reason() -> TestResult {
    let (mut client, mut peer) = pair().await?;
    let handle = snapshot().handle;
    client.begin_status(&handle).await?;
    assert_eq!(request(&mut peer).await?, Client::Status { handle });
    peer.send(Message::Close(Some(
        harw_session_ws::codec::CloseReason::Revoked.to_close_frame(),
    )))
    .await?;
    assert!(matches!(
        client.next_event().await,
        Err(TerminalError::OutcomeUnknown(Disconnect::Denied))
    ));
    assert!(matches!(
        client.begin_list().await,
        Err(TerminalError::Disconnected(Disconnect::Denied))
    ));
    assert!(matches!(
        client.next_event().await,
        Err(TerminalError::Disconnected(Disconnect::Denied))
    ));

    Ok(())
}

async fn attached_pair(
    version: TerminalVersion,
) -> TestResult<(TerminalConnection<DuplexStream>, Peer)> {
    let (mut client, mut peer) = pair_with_version(version).await?;
    let mut attached = snapshot();
    client.begin_attach(&attached.handle, 4).await?;
    assert!(matches!(request(&mut peer).await?, Client::Attach { .. }));
    attached.handle.epoch += 1;
    attached.state = TerminalState::Attached;
    text(&mut peer, Server::Attached { session: attached }).await?;
    assert!(matches!(
        client.next_event().await?,
        TerminalEvent::Attached(_)
    ));
    Ok((client, peer))
}

#[tokio::test]
async fn since_v2_a_resize_goes_between_keystrokes_without_waiting_for_receipts() -> TestResult {
    for version in [TerminalVersion::V2, TerminalVersion::V3] {
        resize_between_keystrokes(version).await?;
    }
    Ok(())
}

async fn resize_between_keystrokes(version: TerminalVersion) -> TestResult {
    let (mut client, mut peer) = attached_pair(version).await?;
    let requested = TerminalSize { rows: 26, cols: 86 };
    client.send_immediate_input(b"ab").await?;
    assert!(client.can_send_immediate_resize());
    client.send_immediate_resize(requested).await?;
    assert!(!client.can_send_immediate_resize());
    client.send_immediate_input(b"c").await?;

    let Some(Message::Binary(first)) = peer.next().await.transpose()? else {
        return Err(std::io::Error::other("expected first input").into());
    };
    assert_eq!(
        TerminalBlock::decode(&first)?,
        TerminalBlock {
            offset: 10,
            bytes: b"ab".to_vec()
        }
    );
    assert_eq!(
        request(&mut peer).await?,
        Client::Resize { size: requested }
    );
    let Some(Message::Binary(last)) = peer.next().await.transpose()? else {
        return Err(std::io::Error::other("expected input behind resize").into());
    };
    assert_eq!(
        TerminalBlock::decode(&last)?,
        TerminalBlock {
            offset: 12,
            bytes: b"c".to_vec()
        }
    );

    text(&mut peer, Server::InputConsumed { offset: 12 }).await?;
    text(
        &mut peer,
        Server::ResizeRefused {
            requested,
            unchanged: SIZE,
        },
    )
    .await?;
    text(&mut peer, Server::InputConsumed { offset: 13 }).await?;
    assert!(matches!(
        client.next_event().await?,
        TerminalEvent::InputConsumed {
            offset: 12,
            bytes: 2
        }
    ));
    assert!(
        matches!(client.next_event().await?, TerminalEvent::ResizeRefused(size) if size == requested)
    );
    assert!(matches!(
        client.next_event().await?,
        TerminalEvent::InputConsumed {
            offset: 13,
            bytes: 1
        }
    ));
    assert!(!client.has_pending());
    Ok(())
}

#[tokio::test]
async fn resize_can_finish_after_a_partial_input_when_nothing_used_its_predicted_offset()
-> TestResult {
    let (mut client, mut peer) = attached_pair(TerminalVersion::V2).await?;
    let requested = TerminalSize { rows: 26, cols: 86 };
    client.send_immediate_input(b"ab").await?;
    client.send_immediate_resize(requested).await?;
    assert!(matches!(
        peer.next().await.transpose()?,
        Some(Message::Binary(_))
    ));
    assert_eq!(
        request(&mut peer).await?,
        Client::Resize { size: requested }
    );
    text(&mut peer, Server::InputConsumed { offset: 11 }).await?;
    assert!(matches!(
        client.next_event().await?,
        TerminalEvent::InputConsumed {
            offset: 11,
            bytes: 1
        }
    ));
    client.send_immediate_input(b"c").await?;
    let Some(Message::Binary(input)) = peer.next().await.transpose()? else {
        return Err(std::io::Error::other("expected input after the partial receipt").into());
    };
    assert_eq!(
        TerminalBlock::decode(&input)?,
        TerminalBlock {
            offset: 11,
            bytes: b"c".to_vec()
        }
    );
    text(&mut peer, Server::Resized { size: requested }).await?;
    text(&mut peer, Server::InputConsumed { offset: 12 }).await?;
    assert!(
        matches!(client.next_event().await?, TerminalEvent::Resized(size) if size == requested)
    );
    assert!(matches!(
        client.next_event().await?,
        TerminalEvent::InputConsumed {
            offset: 12,
            bytes: 1
        }
    ));
    Ok(())
}

#[tokio::test]
async fn resize_keeps_the_input_discontinuity_guard_for_later_keystrokes() -> TestResult {
    let (mut client, mut peer) = attached_pair(TerminalVersion::V2).await?;
    let requested = TerminalSize { rows: 26, cols: 86 };
    client.send_immediate_input(b"ab").await?;
    client.send_immediate_resize(requested).await?;
    client.send_immediate_input(b"c").await?;
    text(&mut peer, Server::InputConsumed { offset: 11 }).await?;
    assert!(matches!(
        client.next_event().await,
        Err(TerminalError::OutcomeUnknown(Disconnect::Unavailable))
    ));
    assert_eq!(
        client.partial_input_receipt(),
        Some(PartialInputReceipt {
            offset: 11,
            consumed_bytes: 1,
            requested_bytes: 2,
        })
    );
    assert!(!client.can_send_immediate_input(1));
    Ok(())
}

#[tokio::test]
async fn since_v2_typing_pipelines_behind_resize_and_survives_its_refusal() -> TestResult {
    for version in [TerminalVersion::V2, TerminalVersion::V3] {
        typing_behind_a_refused_resize(version).await?;
    }
    Ok(())
}

async fn typing_behind_a_refused_resize(version: TerminalVersion) -> TestResult {
    let (mut client, mut peer) = attached_pair(version).await?;
    let requested = TerminalSize { rows: 26, cols: 86 };
    client.begin_resize(requested).await?;
    assert_eq!(
        request(&mut peer).await?,
        Client::Resize { size: requested }
    );
    client.send_immediate_input(b"k").await?;
    let Some(Message::Binary(input)) = peer.next().await.transpose()? else {
        return Err(std::io::Error::other("expected new input").into());
    };
    assert_eq!(
        TerminalBlock::decode(&input)?,
        TerminalBlock {
            offset: 10,
            bytes: b"k".to_vec()
        }
    );
    text(
        &mut peer,
        Server::ResizeRefused {
            requested,
            unchanged: SIZE,
        },
    )
    .await?;
    text(&mut peer, Server::InputConsumed { offset: 11 }).await?;
    assert!(
        matches!(client.next_event().await?, TerminalEvent::ResizeRefused(size) if size == requested)
    );
    assert_eq!(client.attachment()?.size, SIZE);
    assert!(matches!(
        client.next_event().await?,
        TerminalEvent::InputConsumed {
            offset: 11,
            bytes: 1
        }
    ));

    let next = TerminalSize {
        rows: 32,
        cols: 120,
    };
    client.begin_resize(next).await?;
    assert_eq!(request(&mut peer).await?, Client::Resize { size: next });
    text(&mut peer, Server::Resized { size: next }).await?;
    assert!(matches!(client.next_event().await?, TerminalEvent::Resized(size) if size == next));
    assert_eq!(client.attachment()?.size, next);
    Ok(())
}

#[tokio::test]
async fn v1_keeps_the_resize_receipt_barrier_for_typing() -> TestResult {
    let (mut client, mut peer) = attached_pair(TerminalVersion::V1).await?;
    let requested = TerminalSize { rows: 26, cols: 86 };
    client.send_immediate_input(b"a").await?;
    assert!(matches!(
        peer.next().await.transpose()?,
        Some(Message::Binary(_))
    ));
    assert_eq!(
        client.send_immediate_input(b"b").await,
        Err(TerminalError::Pending)
    );
    assert_eq!(
        client.send_immediate_resize(requested).await,
        Err(TerminalError::Pending)
    );
    text(&mut peer, Server::InputConsumed { offset: 11 }).await?;
    assert!(matches!(
        client.next_event().await?,
        TerminalEvent::InputConsumed {
            offset: 11,
            bytes: 1
        }
    ));
    client.begin_resize(requested).await?;
    assert_eq!(
        request(&mut peer).await?,
        Client::Resize { size: requested }
    );
    assert_eq!(
        client.send_immediate_input(b"k").await,
        Err(TerminalError::Pending)
    );
    text(&mut peer, Server::Resized { size: requested }).await?;
    assert!(
        matches!(client.next_event().await?, TerminalEvent::Resized(size) if size == requested)
    );
    assert!(client.can_send_immediate_input(1));
    Ok(())
}

#[tokio::test]
async fn uncorrelated_resize_errors_end_the_attachment() -> TestResult {
    let requested = TerminalSize { rows: 26, cols: 86 };
    let typed = Server::ResizeRefused {
        requested,
        unchanged: SIZE,
    };
    for (version, reply, reason) in [
        (TerminalVersion::V1, typed, Disconnect::Protocol),
        (
            TerminalVersion::V2,
            Server::ResizeRefused {
                requested: SIZE,
                unchanged: SIZE,
            },
            Disconnect::Protocol,
        ),
        (
            TerminalVersion::V2,
            Server::ResizeRefused {
                requested,
                unchanged: requested,
            },
            Disconnect::Protocol,
        ),
        (
            TerminalVersion::V1,
            Server::Error {
                code: Refusal::Unavailable,
            },
            Disconnect::Unavailable,
        ),
        (
            TerminalVersion::V2,
            Server::Error {
                code: Refusal::Unavailable,
            },
            Disconnect::Unavailable,
        ),
        (
            TerminalVersion::V2,
            Server::Error {
                code: Refusal::Denied,
            },
            Disconnect::Denied,
        ),
    ] {
        let (mut client, mut peer) = attached_pair(version).await?;
        client.begin_resize(requested).await?;
        assert_eq!(
            request(&mut peer).await?,
            Client::Resize { size: requested }
        );
        if version == TerminalVersion::V2 {
            client.send_immediate_input(b"k").await?;
            assert!(matches!(
                peer.next().await.transpose()?,
                Some(Message::Binary(_))
            ));
        }
        text(&mut peer, reply).await?;
        assert!(
            matches!(client.next_event().await, Err(TerminalError::OutcomeUnknown(actual)) if actual == reason)
        );
        assert!(matches!(
            client.send_input(b"z").await,
            Err(TerminalError::Disconnected(_))
        ));
    }
    Ok(())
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
        Err(TerminalError::Disconnected(Disconnect::Denied))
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

const FOLDER: &str = "/srv/project";

fn open_in(intent: &OpenIntent) -> Client {
    Client::OpenIn {
        request_id: intent.request_id().into(),
        profile: "ops".into(),
        size: SIZE,
        directory: FOLDER.into(),
    }
}

#[tokio::test]
async fn v3_sends_a_chosen_folder_and_otherwise_the_ordinary_open() -> TestResult {
    let mut opened = snapshot_at(1, TerminalState::Attached);
    opened.input_offset = 0;
    for folder in [true, false] {
        let (mut client, mut peer) = pair_with_version(TerminalVersion::V3).await?;
        assert!(client.supports_directory());
        let mut intent = OpenIntent::new("ops", SIZE)?;
        let expected = if folder {
            let request_id = intent.request_id().to_owned();
            intent = intent.with_directory(FOLDER)?;
            assert_eq!(intent.request_id(), request_id);
            open_in(&intent)
        } else {
            Client::Open {
                request_id: intent.request_id().into(),
                profile: "ops".into(),
                size: SIZE,
            }
        };
        client.begin_open(&mut intent).await?;
        assert_eq!(request(&mut peer).await?, expected);
        opened.open_request_id = intent.request_id().into();
        text(
            &mut peer,
            Server::Opened {
                session: opened.clone(),
            },
        )
        .await?;
        assert!(
            matches!(client.next_event().await?, TerminalEvent::Opened(session) if session == opened)
        );
    }
    Ok(())
}

#[tokio::test]
async fn an_older_host_never_receives_a_folder_and_the_intent_stays_usable() -> TestResult {
    for version in [TerminalVersion::V1, TerminalVersion::V2] {
        let (mut client, mut peer) = pair_with_version(version).await?;
        assert!(!client.supports_directory());
        let mut intent = OpenIntent::new("ops", SIZE)?.with_directory(FOLDER)?;
        assert_eq!(
            client.begin_open(&mut intent).await,
            Err(TerminalError::Refused(Refusal::UpdateRequired))
        );
        client.begin_list().await?;
        assert_eq!(request(&mut peer).await?, Client::List);

        let (mut newer, mut peer) = pair_with_version(TerminalVersion::V3).await?;
        newer.begin_open(&mut intent).await?;
        assert_eq!(request(&mut peer).await?, open_in(&intent));
    }
    Ok(())
}

#[test]
fn a_chosen_folder_is_absolute_bounded_and_without_relative_parts() -> TestResult {
    let too_long = format!("/{}", "a".repeat(1024));
    for invalid in ["", "srv/project", "/a/../b", "/a\nb", too_long.as_str()] {
        assert!(matches!(
            OpenIntent::new("ops", SIZE)?.with_directory(invalid),
            Err(TerminalError::Invalid)
        ));
    }
    Ok(())
}

#[tokio::test]
async fn a_refused_folder_keeps_the_connection_usable() -> TestResult {
    let (mut client, mut peer) = pair_with_version(TerminalVersion::V3).await?;
    for code in [Refusal::DirectoryUnavailable, Refusal::UpdateRequired] {
        let mut intent = OpenIntent::new("ops", SIZE)?.with_directory(FOLDER)?;
        client.begin_open(&mut intent).await?;
        assert_eq!(request(&mut peer).await?, open_in(&intent));
        text(&mut peer, Server::Error { code }).await?;
        assert!(
            matches!(client.next_event().await?, TerminalEvent::Refused(refused) if refused == code)
        );
        assert!(!client.has_pending());
    }
    client.begin_list().await?;
    assert_eq!(request(&mut peer).await?, Client::List);
    Ok(())
}

#[tokio::test]
async fn a_lost_folder_open_stays_unknown_and_is_never_submitted_again() -> TestResult {
    let (mut client, mut peer) = pair_with_version(TerminalVersion::V3).await?;
    let mut intent = OpenIntent::new("ops", SIZE)?.with_directory(FOLDER)?;
    client.begin_open(&mut intent).await?;
    assert_eq!(request(&mut peer).await?, open_in(&intent));
    drop(peer);
    assert!(matches!(
        client.next_event().await,
        Err(TerminalError::OutcomeUnknown(Disconnect::Transport))
    ));

    let (mut reconnected, mut peer) = pair_with_version(TerminalVersion::V3).await?;
    assert_eq!(
        reconnected.begin_open(&mut intent).await,
        Err(TerminalError::Invalid)
    );
    reconnected.begin_list().await?;
    assert_eq!(request(&mut peer).await?, Client::List);
    assert!(matches!(
        intent.with_directory(FOLDER),
        Err(TerminalError::Invalid)
    ));
    Ok(())
}

#[tokio::test]
async fn hello_denial_does_not_create_a_terminal_connection() -> TestResult {
    let (a, b) = tokio::io::duplex(8192);
    let socket = WebSocketStream::from_raw_socket(a, Role::Client, None).await;
    let mut peer = WebSocketStream::from_raw_socket(b, Role::Server, None).await;
    let (client, verdict) = tokio::join!(
        TerminalConnection::negotiate(
            socket,
            NodeId::try_from_str("terminal-node")?,
            TerminalVersion::V1
        ),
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
    let (mut client, mut peer) = pair_with_version(TerminalVersion::V2).await?;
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
        let expected =
            matches!(&reply, Server::InputConsumed { .. }).then_some(PartialInputReceipt {
                offset: 11,
                consumed_bytes: 1,
                requested_bytes: 2,
            });
        text(&mut peer, reply).await?;
        assert!(matches!(
            client.next_event().await,
            Err(TerminalError::OutcomeUnknown(Disconnect::Unavailable))
        ));
        assert!(!client.can_send_immediate_input(1));
        assert_eq!(client.partial_input_receipt(), expected);
    }
    Ok(())
}

const DUE: RenewalLimits = RenewalLimits {
    renew_bytes: 1,
    jitter_permille: 0,
    ..RenewalLimits::DEFAULT
};

fn snapshot_at(epoch: u64, state: TerminalState) -> TerminalSnapshot {
    let mut session = snapshot();
    session.handle.epoch = epoch;
    session.state = state;
    session
}

/// An attached connection past its soft limit and the owner of its renewal.
/// The first dial returns `next`, every later one fails.
async fn due_pair(
    next: TerminalConnection<DuplexStream>,
) -> TestResult<(
    TerminalConnection<DuplexStream>,
    Peer,
    TerminalRenewal<DuplexStream>,
)> {
    due_pair_with_version(TerminalVersion::V2, next).await
}

async fn due_pair_with_version(
    version: TerminalVersion,
    next: TerminalConnection<DuplexStream>,
) -> TestResult<(
    TerminalConnection<DuplexStream>,
    Peer,
    TerminalRenewal<DuplexStream>,
)> {
    let (mut client, peer) = attached_pair(version).await?;
    client.budget = Arc::new(Renewal::new(DUE));
    let mut next = Some(next);
    let renewal = client.renew_with(move || std::future::ready(next.take().ok_or(())))?;
    client.budget.record(1);
    Ok((client, peer, renewal))
}

/// Runs the check of the successor while the old generation is attached.
async fn prepared(renewal: &mut TerminalRenewal<DuplexStream>, peer: &mut Peer) -> TestResult {
    let ((), served) = tokio::join!(renewal.prepare(), async {
        assert_eq!(
            request(peer).await?,
            Client::Status {
                handle: snapshot_at(2, TerminalState::Attached).handle
            }
        );
        text(
            peer,
            Server::Status {
                session: snapshot_at(2, TerminalState::Attached),
            },
        )
        .await
    });
    served?;
    assert!(renewal.is_prepared());
    Ok(())
}

/// The host side of one complete handover to generation 3.
async fn serve_handover(old: &mut Peer, next: &mut Peer, offset: u64, input: u64) -> TestResult {
    assert_eq!(request(old).await?, Client::Detach);
    let mut session = snapshot_at(2, TerminalState::Detached);
    session.input_offset = input;
    let handle = session.handle.clone();
    text(old, Server::Detached { session }).await?;
    assert_eq!(
        request(next).await?,
        Client::Attach {
            handle,
            output_offset: offset
        }
    );
    let mut session = snapshot_at(3, TerminalState::Attached);
    session.input_offset = input;
    text(next, Server::Attached { session }).await
}

async fn input_block(peer: &mut Peer) -> TestResult<TerminalBlock> {
    match peer.next().await.transpose()? {
        Some(Message::Binary(block)) => Ok(TerminalBlock::decode(&block)?),
        _ => Err(std::io::Error::other("expected terminal input").into()),
    }
}

/// The client dropped this socket without sending anything else on it.
async fn ended_silently(peer: &mut Peer) -> bool {
    !matches!(peer.next().await, Some(Ok(_)))
}

#[tokio::test]
async fn handover_moves_the_writer_without_repeating_input_or_output() -> TestResult {
    let (next, mut new_peer) = pair_with_version(TerminalVersion::V2).await?;
    let (mut client, mut old_peer, mut renewal) = due_pair(next).await?;
    assert_eq!(client.hand_over(&mut renewal).await, Ok(None));
    prepared(&mut renewal, &mut new_peer).await?;

    let block = TerminalBlock {
        offset: 4,
        bytes: b"abc".to_vec(),
    };
    old_peer
        .send(Message::Binary(block.encode()?.into()))
        .await?;
    let (moved, served) = tokio::join!(
        client.hand_over(&mut renewal),
        serve_handover(&mut old_peer, &mut new_peer, 7, 10)
    );
    served?;
    assert_eq!(moved?, Some(snapshot_at(3, TerminalState::Attached)));
    assert!(ended_silently(&mut old_peer).await);
    assert!(client.limited);
    assert!(Arc::ptr_eq(&client.budget, &renewal.budget));
    assert!(!client.budget.is_due());
    assert_eq!(renewal.writer.handle.epoch, 3);

    assert!(matches!(client.next_event().await?, TerminalEvent::Output(held) if held == block));
    let later = TerminalBlock {
        offset: 7,
        bytes: b"d".to_vec(),
    };
    new_peer
        .send(Message::Binary(later.encode()?.into()))
        .await?;
    assert!(matches!(client.next_event().await?, TerminalEvent::Output(new) if new == later));
    client.send_input(b"k").await?;
    assert_eq!(
        input_block(&mut new_peer).await?,
        TerminalBlock {
            offset: 10,
            bytes: b"k".to_vec()
        }
    );
    Ok(())
}

#[tokio::test]
async fn a_successor_with_the_same_or_a_newer_version_takes_over() -> TestResult {
    for (old, new) in [
        (TerminalVersion::V3, TerminalVersion::V3),
        (TerminalVersion::V2, TerminalVersion::V3),
    ] {
        let (next, mut new_peer) = pair_with_version(new).await?;
        let (mut client, mut old_peer, mut renewal) = due_pair_with_version(old, next).await?;
        prepared(&mut renewal, &mut new_peer).await?;
        let (moved, served) = tokio::join!(
            client.hand_over(&mut renewal),
            serve_handover(&mut old_peer, &mut new_peer, 4, 10)
        );
        served?;
        assert_eq!(moved?, Some(snapshot_at(3, TerminalState::Attached)));
        assert!(client.supports_directory());
        // The next renewal cannot fall back to the version before this one.
        assert_eq!(renewal.writer.version, new);
    }
    Ok(())
}

#[tokio::test]
async fn an_older_successor_is_dropped_without_a_request() -> TestResult {
    let (next, mut new_peer) = pair_with_version(TerminalVersion::V2).await?;
    let (mut client, mut old_peer, mut renewal) =
        due_pair_with_version(TerminalVersion::V3, next).await?;
    let dropped = tokio::select! {
        () = renewal.prepare() => false,
        dropped = ended_silently(&mut new_peer) => dropped,
    };
    assert!(dropped);
    assert!(!renewal.is_prepared());
    assert_eq!(client.hand_over(&mut renewal).await, Ok(None));
    client.send_input(b"a").await?;
    // The input is the first frame, so no detach was sent.
    assert_eq!(input_block(&mut old_peer).await?.offset, 10);
    Ok(())
}

#[tokio::test]
async fn a_detached_socket_can_close_the_same_generation() -> TestResult {
    let (mut client, mut peer) = attached_pair(TerminalVersion::V3).await?;
    let handle = snapshot_at(2, TerminalState::Attached).handle;
    client.begin_detach().await?;
    assert_eq!(request(&mut peer).await?, Client::Detach);
    let detached = snapshot_at(2, TerminalState::Detached);
    text(
        &mut peer,
        Server::Detached {
            session: detached.clone(),
        },
    )
    .await?;
    assert!(
        matches!(client.next_event().await?, TerminalEvent::Detached(session) if session == detached)
    );
    client.begin_close(&handle).await?;
    assert_eq!(request(&mut peer).await?, Client::Close { handle });
    let closing = snapshot_at(2, TerminalState::Closing);
    text(
        &mut peer,
        Server::Status {
            session: closing.clone(),
        },
    )
    .await?;
    assert!(
        matches!(client.next_event().await?, TerminalEvent::Status(session) if session == closing)
    );
    Ok(())
}

#[tokio::test]
async fn handover_waits_for_the_receipt_of_pending_input() -> TestResult {
    let (next, mut new_peer) = pair_with_version(TerminalVersion::V2).await?;
    let (mut client, mut old_peer, mut renewal) = due_pair(next).await?;
    prepared(&mut renewal, &mut new_peer).await?;
    client.send_input(b"a").await?;
    assert_eq!(client.hand_over(&mut renewal).await, Ok(None));
    assert!(renewal.is_prepared());
    assert!(client.has_pending());

    assert_eq!(input_block(&mut old_peer).await?.offset, 10);
    text(&mut old_peer, Server::InputConsumed { offset: 11 }).await?;
    assert!(matches!(
        client.next_event().await?,
        TerminalEvent::InputConsumed {
            offset: 11,
            bytes: 1
        }
    ));
    // The detach is the first frame after the input block.
    let (moved, served) = tokio::join!(
        client.hand_over(&mut renewal),
        serve_handover(&mut old_peer, &mut new_peer, 4, 11)
    );
    served?;
    assert_eq!(moved?.map(|session| session.handle.epoch), Some(3));
    client.send_input(b"b").await?;
    assert_eq!(input_block(&mut new_peer).await?.offset, 11);
    Ok(())
}

#[tokio::test]
async fn unsuitable_successor_leaves_the_old_connection_in_service() -> TestResult {
    for other_account in [true, false] {
        let (mut next, mut new_peer) = pair_with_version(TerminalVersion::V2).await?;
        if other_account {
            next.profiles[0].account = "other-account".into();
        }
        let (mut client, mut old_peer, mut renewal) = due_pair(next).await?;
        let refused = tokio::select! {
            () = renewal.prepare() => false,
            refused = async {
                if other_account {
                    return ended_silently(&mut new_peer).await;
                }
                matches!(request(&mut new_peer).await, Ok(Client::Status { .. }))
                    && text(&mut new_peer, Server::Error { code: Refusal::NotFound })
                        .await
                        .is_ok()
                    && ended_silently(&mut new_peer).await
            } => refused,
        };
        assert!(refused);
        assert!(!renewal.is_prepared());
        assert!(!client.budget.is_due());
        assert_eq!(client.hand_over(&mut renewal).await, Ok(None));
        client.send_input(b"a").await?;
        // The input is the first frame, so no detach was sent.
        assert_eq!(input_block(&mut old_peer).await?.offset, 10);
    }
    Ok(())
}

#[tokio::test]
async fn successor_that_ended_after_its_check_is_dropped_before_the_detach() -> TestResult {
    let (next, mut new_peer) = pair_with_version(TerminalVersion::V2).await?;
    let (mut client, mut old_peer, mut renewal) = due_pair(next).await?;
    prepared(&mut renewal, &mut new_peer).await?;
    drop(new_peer);
    assert_eq!(client.hand_over(&mut renewal).await, Ok(None));
    assert!(!renewal.is_prepared());
    client.send_input(b"a").await?;
    assert_eq!(input_block(&mut old_peer).await?.offset, 10);
    Ok(())
}

#[tokio::test]
async fn refused_attach_after_the_detach_is_tried_once() -> TestResult {
    let (next, mut new_peer) = pair_with_version(TerminalVersion::V2).await?;
    let (mut client, mut old_peer, mut renewal) = due_pair(next).await?;
    prepared(&mut renewal, &mut new_peer).await?;
    let (moved, served) = tokio::join!(client.hand_over(&mut renewal), async {
        assert_eq!(request(&mut old_peer).await?, Client::Detach);
        text(
            &mut old_peer,
            Server::Detached {
                session: snapshot_at(2, TerminalState::Detached),
            },
        )
        .await?;
        assert!(matches!(
            request(&mut new_peer).await?,
            Client::Attach { .. }
        ));
        text(
            &mut new_peer,
            Server::Error {
                code: Refusal::Busy,
            },
        )
        .await
    });
    served?;
    assert_eq!(moved, Err(TerminalError::Refused(Refusal::Busy)));
    assert!(ended_silently(&mut new_peer).await);
    assert!(ended_silently(&mut old_peer).await);
    assert_eq!(
        client.send_input(b"a").await,
        Err(TerminalError::Disconnected(Disconnect::Unavailable))
    );
    assert!(matches!(
        client.next_event().await,
        Err(TerminalError::Disconnected(Disconnect::Unavailable))
    ));
    Ok(())
}

#[tokio::test]
async fn hard_limit_needs_an_owner_and_keeps_pending_input_unknown() -> TestResult {
    let limits = RenewalLimits {
        max_bytes: 64,
        ..DUE
    };
    let output = TerminalBlock {
        offset: 4,
        bytes: vec![b'x'; 64],
    };
    for (owner, pending) in [(true, true), (true, false), (false, true)] {
        let (mut client, mut peer) = attached_pair(TerminalVersion::V2).await?;
        client.budget = Arc::new(Renewal::new(limits));
        if owner {
            let _renewal = client.renew_with(|| {
                std::future::ready(Err::<TerminalConnection<DuplexStream>, _>(()))
            })?;
        }
        if pending {
            client.send_input(b"a").await?;
            assert_eq!(input_block(&mut peer).await?.offset, 10);
        }
        peer.send(Message::Binary(output.encode()?.into())).await?;
        assert!(matches!(
            client.next_event().await?,
            TerminalEvent::Output(_)
        ));
        match (owner, pending) {
            (true, true) => assert!(matches!(
                client.next_event().await,
                Err(TerminalError::OutcomeUnknown(Disconnect::Renewal))
            )),
            (true, false) => {
                assert_eq!(
                    client.send_input(b"a").await,
                    Err(TerminalError::Disconnected(Disconnect::Renewal))
                );
                assert!(ended_silently(&mut peer).await);
            }
            (false, _) => {
                text(&mut peer, Server::InputConsumed { offset: 11 }).await?;
                assert!(matches!(
                    client.next_event().await?,
                    TerminalEvent::InputConsumed { offset: 11, .. }
                ));
                client.send_input(b"b").await?;
                assert_eq!(input_block(&mut peer).await?.offset, 11);
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn terminal_that_ends_during_the_detach_is_reported_and_not_attached() -> TestResult {
    let mut exited = snapshot_at(2, TerminalState::Exited);
    exited.exit_code = Some(0);
    let mut drained = exited.clone();
    drained.output_end = 4;
    for reply in [
        Server::Status { session: drained },
        Server::Detached { session: exited },
    ] {
        let lost_output = matches!(reply, Server::Detached { .. });
        let (next, mut new_peer) = pair_with_version(TerminalVersion::V2).await?;
        let (mut client, mut old_peer, mut renewal) = due_pair(next).await?;
        prepared(&mut renewal, &mut new_peer).await?;
        let (moved, served) = tokio::join!(client.hand_over(&mut renewal), async {
            assert_eq!(request(&mut old_peer).await?, Client::Detach);
            text(&mut old_peer, reply).await
        });
        served?;
        assert_eq!(moved?, None);
        if lost_output {
            assert!(matches!(
                client.next_event().await?,
                TerminalEvent::OutputGap { from: 4, to: 20 }
            ));
        }
        assert!(matches!(
            client.next_event().await?,
            TerminalEvent::State(session) if session.exit_code == Some(0)
        ));
        assert!(ended_silently(&mut new_peer).await);
    }
    Ok(())
}
