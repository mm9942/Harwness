//! AC-28's independent approval runs through the very same SessionHost.
//! Keep the personal conversation on the two SDK Onion clients. Only the
//! ordinary session uses in-memory byte streams with the enrolled node keys.

use super::*;
use harw_node_transport::ClientOptions;
use harw_protocol::{
    ContentPart, HostedState, SessionEvent, SessionFrame, TurnEvent, TurnItem,
    session_wire::{AttachParams, ClientCaps, CreateParams, Cursor},
};
use harw_session_store::{ApprovalRecord, ApprovalStore};
use harw_types::ItemId;
use tokio::task::JoinSet;

const SEND: ClientCaps = ClientCaps {
    steer: true,
    ..ClientCaps::OBSERVE
};

pub(super) struct Pair<'a> {
    pub(super) serve: &'a RemoteServeConfig,
    pub(super) ingress: &'a RemoteIngress,
    pub(super) gateway: &'a TestNode,
    pub(super) sender: &'a TestNode,
    pub(super) reader: &'a TestNode,
}

// Unlike NodeCredentials, connect_node_over expects us to wrap the raw
// signer. Both paths use the same enrolled fixture identity, exactly once.
impl NodeSigner for PhoneKey {
    fn sign<'a>(&'a self, transcript: &'a [u8]) -> SignFuture<'a> {
        self.0.signer.sign(transcript)
    }
}

struct Link {
    port: RemotePort,
    _server: JoinSet<()>,
}

struct Projection {
    cursor: Cursor,
    users: Vec<ItemId>,
}

pub(super) struct Parked<'a> {
    pair: &'a Pair<'a>,
    store: ApprovalStore,
    record: ApprovalRecord,
    previous: Cursor,
    author: Projection,
}

impl Pair<'_> {
    async fn connect(&self, device: &TestNode, caps: ClientCaps) -> TestResult<Link> {
        let local = LocalNode::new(
            device.identity.clone(),
            Arc::new(TranscriptWrappedSigner::new(PhoneKey(device.local.clone()))),
        );
        let verifier = TranscriptWrappedVerifier::new(pinned(&self.gateway.identity)?);
        let mut options = ConnectOptions::new("AC-28 hosted approval");
        options.requested_caps = Some(caps);
        let intake = self.ingress.intake();
        let (client, host) = tokio::io::duplex(128 * 1024);
        let mut server = JoinSet::new();
        server.spawn(async move {
            let _ = intake.serve(host, TOR_STEP).await;
        });
        let connection = harw_session_remote::conn::connect_node_over(
            client,
            &self.gateway.id,
            &local,
            &verifier,
            options,
            &ClientOptions::default(),
        )
        .await?;
        assert_eq!(connection.hello_ack().granted, caps);
        assert_eq!(connection.hello_ack().host_epoch, self.ingress.host.epoch());
        Ok(Link {
            port: RemotePort::new(connection),
            _server: server,
        })
    }

    pub(super) async fn park(&self, personal: &SessionId) -> TestResult<Parked<'_>> {
        let store = ApprovalStore::new(&transcript_root(self.serve, None)?);
        let a = self.connect(self.sender, SEND).await?;
        let session = a.port.create(CreateParams::default()).await?.session_id;
        assert_ne!(&session, personal);
        let b = self.connect(self.reader, ClientCaps::OBSERVE).await?;
        let previous = b.replay(&session, None, None).await?;
        assert!(previous.users.is_empty());
        drop(b);
        let record = approval_route::park_in_session(&a.port, &store, session).await?;
        assert_eq!(record.actor, self.serve.actor());
        drop(a);
        let a = self.connect(self.sender, SEND).await?;
        let author = a
            .replay(&record.session, None, Some((&record, &store)))
            .await?;
        assert_eq!(author.users.len(), 1);
        assert!(author.cursor.is_durably_ahead_of(&previous.cursor));
        let parked = Parked {
            pair: self,
            store,
            record,
            previous: previous.cursor,
            author,
        };
        parked.still_pending()?;
        Ok(parked)
    }
}

impl Link {
    // Presence is the host's end-of-replay boundary. Only durable transcript
    // items count as new rows. Live ring frames can describe the same turn.
    async fn replay(
        &self,
        session: &SessionId,
        from: Option<Cursor>,
        expected: Option<(&ApprovalRecord, &ApprovalStore)>,
    ) -> TestResult<Projection> {
        let (ack, mut frames) = self
            .port
            .attach(AttachParams {
                session_id: session.clone(),
                from,
                profile: Default::default(),
                tail_items: 32,
            })
            .await?;
        let hello = self.port.connection().hello_ack();
        assert_eq!(ack.host_epoch, hello.host_epoch);
        assert_eq!(ack.granted, hello.granted);
        assert_eq!(&ack.session.session_id, session);
        if let Some(cursor) = from {
            assert_eq!(ack.replay_from.generation, cursor.generation);
            assert_eq!(ack.replay_from.durable, cursor.durable);
        }
        if expected.is_some() {
            assert_eq!(ack.session.state, HostedState::WaitingForApproval);
        }
        let mut users = Vec::new();
        let mut pending = false;
        loop {
            let envelope = frames.next().await?.ok_or("approval replay ended early")?;
            assert_eq!(&envelope.session_id, session);
            match envelope.frame {
                SessionFrame::Turn(TurnEvent::ItemAdded {
                    item: TurnItem::UserMessage(user),
                    ..
                }) if envelope.cursor.live == 0 => {
                    assert!(user.content.iter().any(|part| matches!(
                        part, ContentPart::Text { text } if text == approval_route::PROMPT
                    )));
                    users.push(user.id);
                }
                SessionFrame::ApprovalRequested(wire) => {
                    let (record, store) = expected.ok_or("unexpected prior approval")?;
                    assert!(!pending);
                    assert_eq!(wire.id.as_str(), record.request.as_str());
                    assert_eq!(
                        Some(serde_json::to_value(wire)?),
                        store.payload(session, &record.request)?
                    );
                    pending = true;
                }
                SessionFrame::Presence { .. } => {
                    assert_eq!(pending, expected.is_some());
                    assert_eq!(envelope.cursor, ack.head);
                    return Ok(Projection {
                        cursor: envelope.cursor,
                        users,
                    });
                }
                SessionFrame::Session(
                    SessionEvent::SessionError { .. } | SessionEvent::SessionFailed { .. },
                )
                | SessionFrame::Resync { .. }
                | SessionFrame::Lagged { .. }
                | SessionFrame::HistoryReplaced { .. }
                | SessionFrame::ApprovalResolved { .. }
                | SessionFrame::Revoked => {
                    return Err("interrupted or inconsistent approval replay".into());
                }
                _ => {}
            }
        }
    }
}

impl Parked<'_> {
    pub(super) fn still_pending(&self) -> TestResult {
        let session = &self.record.session;
        let request = &self.record.request;
        assert!(self.store.is_hosted_turn(session, request)?);
        assert_eq!(self.store.pending(session, request)?, self.record);
        assert!(self.store.resolution(session, request)?.is_none());
        assert!(!self.pair.serve.cwd.join("route-check.txt").try_exists()?);
        Ok(())
    }

    pub(super) async fn reattach_twice(&self) -> TestResult {
        let mut cursor = self.previous;
        for first in [true, false] {
            let b = self
                .pair
                .connect(self.pair.reader, ClientCaps::OBSERVE)
                .await?;
            let replay = b
                .replay(
                    &self.record.session,
                    Some(cursor),
                    Some((&self.record, &self.store)),
                )
                .await?;
            assert_eq!(replay.cursor, self.author.cursor);
            if first {
                assert_eq!(replay.users, self.author.users);
            } else {
                assert!(replay.users.is_empty());
            }
            assert!(matches!(
                b.port.respond(approval_route::reject(&self.record)).await,
                Err(PortError::Denied(_))
            ));
            self.still_pending()?;
            cursor = replay.cursor;
        }
        Ok(())
    }
}
