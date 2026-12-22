//! Live view of one selected conversation on its own visit.
//!
//! The text is provisional. Only a `Committed` frame and the committed history
//! have authority, and they replace it. After `Denied` or `Revoked` drop all
//! provisional text. A server without the live view refuses this hello, and the
//! ordinary conversation visit keeps working.

use std::num::NonZeroU64;
use std::time::Duration;

use harw_protocol::PortError;
use harw_protocol::channel::ASSISTANT_TURN_LIVE_FEATURE;
use harw_protocol::methods::METHOD_ASSISTANT_TURN_LIVE;
use harw_protocol::session_wire::{ClientCaps, HelloAck};
use harw_protocol::uia::{
    AssistantInstanceKey, AssistantInstanceRef, AssistantLiveAction,
    AssistantLiveCursor as WireCursor, AssistantLiveEvent, AssistantLiveReply,
    AssistantLiveRequest, AssistantLiveResult, AssistantQueuedMessage, AssistantStopOutcome,
    AssistantWithdrawOutcome, MAX_ASSISTANT_LIVE_MESSAGE_BYTES, MAX_ASSISTANT_LIVE_WAIT_MS,
};
use harw_types::ThreadId;
use tokio::sync::Mutex;

use crate::assistant_conversation::SUBMIT_CAPS;
use crate::assistant_presentation::read_connect_options;
use crate::{
    AssistantPresentationConnection, ConnectCancellation, ConnectFailure, ConnectFailureKind,
    ConnectOptions, ConnectStage,
};

/// Above the longest wait of the server for a new frame.
const POLL_TIMEOUT: Duration = Duration::from_millis(MAX_ASSISTANT_LIVE_WAIT_MS as u64 + 15_000);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(15);

/// The last frame a reader has adopted in one conversation.
///
/// It is deliberately not bound to a visit, an epoch or a configuration
/// revision, so a reader continues with it after a reconnect. A restarted host
/// answers it with [`AssistantLiveProgress::UseHistory`]. Keep it only as long
/// as the provisional text it belongs to.
#[derive(Clone)]
pub struct AssistantLiveCursor {
    key: AssistantInstanceKey,
    thread: Option<ThreadId>,
    position: WireCursor,
}

impl AssistantLiveCursor {
    fn belongs_to(&self, key: &AssistantInstanceKey, thread: Option<&ThreadId>) -> bool {
        &self.key == key && self.thread.as_ref() == thread
    }
}

/// The answer to one [`AssistantLiveConnection::next`].
pub enum AssistantLiveProgress {
    /// Frames after the given position. No events means nothing new, at the
    /// same position.
    Frames {
        events: Vec<AssistantLiveEvent>,
        cursor: AssistantLiveCursor,
    },
    /// The position is no longer available. Drop the provisional text, load the
    /// committed history, then follow again without a cursor.
    UseHistory,
}

/// The caller's own waiting messages in one conversation.
pub struct AssistantLiveQueue {
    /// Whether a reply is running in this conversation.
    pub running: bool,
    pub waiting: Vec<AssistantQueuedMessage>,
}

/// One verified carrier that negotiated only the live view.
pub struct AssistantLiveConnection {
    channel: AssistantPresentationConnection,
    poll: Mutex<()>,
    control: Mutex<()>,
}

impl AssistantLiveConnection {
    pub(crate) fn connect_options() -> ConnectOptions {
        let mut options = read_connect_options(
            "Harwness Assistant live reply",
            ASSISTANT_TURN_LIVE_FEATURE,
            MAX_ASSISTANT_LIVE_MESSAGE_BYTES,
        );
        options.requested_caps = Some(SUBMIT_CAPS);
        // One waiting poll and one control beside it.
        options.limits.max_in_flight = 2;
        options
    }

    pub(crate) fn new(channel: AssistantPresentationConnection) -> Self {
        Self {
            channel,
            poll: Mutex::new(()),
            control: Mutex::new(()),
        }
    }

    /// Authority epoch reported by the pinned coordinator during negotiation.
    #[must_use]
    pub fn coordinator_epoch(&self) -> u64 {
        self.channel.coordinator_epoch()
    }

    /// Whether this live visit may stop, withdraw and read the queue. The
    /// server can grant a device the watching part only.
    #[must_use]
    pub fn can_control(&self) -> bool {
        self.channel.granted_caps() == SUBMIT_CAPS && self.channel.require_live().is_ok()
    }

    /// Whether the authenticated server has no live view for this device. The
    /// ordinary conversation visit is the way to go on. A revocation, a wrong
    /// pin, a timeout and a network failure are not covered.
    #[must_use]
    pub fn is_unavailable(failure: &ConnectFailure) -> bool {
        failure.stage() == ConnectStage::SessionHello
            && matches!(
                failure.kind(),
                ConnectFailureKind::AuthorityDenied | ConnectFailureKind::UnsupportedRoute
            )
    }

    /// Wait for frames after `after`, or read the start of the stream without
    /// one. `None` as the thread selects the canonical conversation.
    ///
    /// Keep this call running and use [`Self::stop`] from another task.
    /// Dropping it retires the visit, because the server still holds the poll.
    /// Open a new visit then and continue with the last cursor.
    ///
    /// # Errors
    /// Sends nothing for a cursor of another conversation or while another poll
    /// is waiting. After `Denied` or `Revoked` drop the provisional text.
    pub async fn next(
        &self,
        expected: &AssistantInstanceRef,
        config_revision: NonZeroU64,
        thread: Option<&ThreadId>,
        after: Option<&AssistantLiveCursor>,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantLiveProgress, PortError> {
        if after.is_some_and(|after| !after.belongs_to(&expected.key, thread)) {
            return Err(PortError::Denied(
                "Assistant live cursor changed conversation".into(),
            ));
        }
        let Ok(_poll) = self.poll.try_lock() else {
            return Err(PortError::Busy(
                "Assistant live poll already running".into(),
            ));
        };
        let action = AssistantLiveAction::Next {
            after: after.map(|after| after.position),
            wait_ms: if after.is_some() {
                MAX_ASSISTANT_LIVE_WAIT_MS
            } else {
                0
            },
        };
        let request = request(expected, config_revision, thread, action);
        self.ready(expected, &request, cancellation)?;
        match self
            .call(expected, &request, POLL_TIMEOUT, cancellation)
            .await?
        {
            AssistantLiveResult::Frames { cursor, events } => Ok(AssistantLiveProgress::Frames {
                events,
                cursor: AssistantLiveCursor {
                    key: expected.key.clone(),
                    thread: thread.cloned(),
                    position: cursor,
                },
            }),
            AssistantLiveResult::UseHistory => Ok(AssistantLiveProgress::UseHistory),
            _ => Err(invalid_reply()),
        }
    }

    /// Read whether a reply is running and which own messages still wait.
    ///
    /// # Errors
    /// Every failure is an error. An unknown queue is never an empty one.
    pub async fn queue(
        &self,
        expected: &AssistantInstanceRef,
        config_revision: NonZeroU64,
        thread: Option<&ThreadId>,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantLiveQueue, PortError> {
        let request = request(expected, config_revision, thread, AssistantLiveAction::Queue);
        match self.control(expected, &request, cancellation).await?? {
            AssistantLiveResult::Queue { running, waiting } => {
                Ok(AssistantLiveQueue { running, waiting })
            }
            _ => Err(invalid_reply()),
        }
    }

    /// Stop the running reply to the caller's own message. This ends only that
    /// foreground reply, never a detached job. It is sent once: a lost or
    /// invalid answer is `Unknown`, and the committed history decides.
    ///
    /// # Errors
    /// Fails before the send without the send right or for a visit that is no
    /// longer current. A refusal by the server is an error as well.
    pub async fn stop(
        &self,
        expected: &AssistantInstanceRef,
        config_revision: NonZeroU64,
        thread: Option<&ThreadId>,
        request_id: &str,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantStopOutcome, PortError> {
        let action = AssistantLiveAction::Stop {
            request_id: request_id.to_owned(),
        };
        let request = request(expected, config_revision, thread, action);
        match self.control(expected, &request, cancellation).await? {
            Ok(AssistantLiveResult::Stop { outcome, .. }) => Ok(outcome),
            Ok(_) | Err(PortError::Transport(_) | PortError::Protocol(_)) => {
                Ok(AssistantStopOutcome::Unknown)
            }
            Err(error) => Err(error),
        }
    }

    /// Remove the caller's own message while it still waits. It is sent once:
    /// a lost or invalid answer is `Unknown`, and the committed history decides.
    ///
    /// # Errors
    /// Fails like [`Self::stop`].
    pub async fn withdraw(
        &self,
        expected: &AssistantInstanceRef,
        config_revision: NonZeroU64,
        thread: Option<&ThreadId>,
        request_id: &str,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantWithdrawOutcome, PortError> {
        let action = AssistantLiveAction::Withdraw {
            request_id: request_id.to_owned(),
        };
        let request = request(expected, config_revision, thread, action);
        match self.control(expected, &request, cancellation).await? {
            Ok(AssistantLiveResult::Withdraw { outcome, .. }) => Ok(outcome),
            Ok(_) | Err(PortError::Transport(_) | PortError::Protocol(_)) => {
                Ok(AssistantWithdrawOutcome::Unknown)
            }
            Err(error) => Err(error),
        }
    }

    /// Run one control beside the poll. The outer error means that nothing was
    /// sent, the inner one that the request may have reached the server.
    async fn control(
        &self,
        expected: &AssistantInstanceRef,
        request: &AssistantLiveRequest,
        cancellation: &ConnectCancellation,
    ) -> Result<Result<AssistantLiveResult, PortError>, PortError> {
        let _control = self.control.lock().await;
        // Checked after the wait, because the visit can end meanwhile.
        self.ready(expected, request, cancellation)?;
        if !self.can_control() {
            return Err(PortError::Denied(
                "Assistant live visit may only watch".into(),
            ));
        }
        Ok(self
            .call(expected, request, CONTROL_TIMEOUT, cancellation)
            .await)
    }

    fn ready(
        &self,
        expected: &AssistantInstanceRef,
        request: &AssistantLiveRequest,
        cancellation: &ConnectCancellation,
    ) -> Result<(), PortError> {
        request
            .validate()
            .map_err(|_| PortError::Protocol("invalid Assistant live request".into()))?;
        if cancellation.is_cancelled() {
            return Err(PortError::Transport("Assistant request cancelled".into()));
        }
        self.channel.require_target(expected)
    }

    /// Send a checked request once.
    async fn call(
        &self,
        expected: &AssistantInstanceRef,
        request: &AssistantLiveRequest,
        timeout: Duration,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantLiveResult, PortError> {
        let mut exchange = LiveExchange {
            channel: &self.channel,
            answered: false,
        };
        let reply: Result<AssistantLiveReply, PortError> = self
            .channel
            .call_assistant_with_timeout(
                expected,
                METHOD_ASSISTANT_TURN_LIVE,
                request,
                timeout,
                cancellation,
            )
            .await;
        let result = reply.and_then(|reply| {
            if reply.validate_for(request).is_err() || &reply.instance != expected {
                return Err(invalid_reply());
            }
            Ok(reply.result)
        });
        exchange.answered = matches!(
            &result,
            Ok(_) | Err(PortError::Denied(_) | PortError::NotFound | PortError::Busy(_))
        );
        result
    }
}

/// An unanswered request keeps its slot here and its poll on the server. Only a
/// new visit can continue then.
struct LiveExchange<'a> {
    channel: &'a AssistantPresentationConnection,
    answered: bool,
}

impl Drop for LiveExchange<'_> {
    fn drop(&mut self) {
        if !self.answered {
            self.channel.retire();
        }
    }
}

fn request(
    expected: &AssistantInstanceRef,
    config_revision: NonZeroU64,
    thread: Option<&ThreadId>,
    action: AssistantLiveAction,
) -> AssistantLiveRequest {
    AssistantLiveRequest {
        instance_id: expected.key.instance_id.clone(),
        config_revision,
        thread_id: thread.cloned(),
        action,
    }
}

fn invalid_reply() -> PortError {
    PortError::Protocol("invalid Assistant live reply".into())
}

/// The live view alone. The server may grant less than requested, but only the
/// watching part.
pub(crate) fn negotiated(ack: &HelloAck, offered: &ConnectOptions) -> bool {
    ack.host_epoch != 0
        && offered.features.as_slice() == [ASSISTANT_TURN_LIVE_FEATURE]
        && ack.features.as_slice() == [ASSISTANT_TURN_LIVE_FEATURE]
        && offered.requested_caps == Some(SUBMIT_CAPS)
        && (ack.granted == SUBMIT_CAPS || ack.granted == ClientCaps::OBSERVE)
}

#[cfg(test)]
mod tests {
    use futures_util::{SinkExt, StreamExt};
    use harw_protocol::RequestEnvelope;
    use harw_protocol::channel::ASSISTANT_HISTORY_FEATURE;
    use harw_protocol::methods::METHOD_SESSION_HELLO;
    use harw_protocol::session_wire::{HelloParams, SESSION_WIRE_MINOR};
    use harw_protocol::uia::{
        AssistantInstanceId, AssistantLiveFrame, AssistantLiveStreamId, AssistantScope,
        CoordinatorRef,
    };
    use harw_session_ws::codec::{Inbound, decode, encode_response, ok_response};
    use harw_session_ws::{Role, WebSocketStream, WsLimits};
    use harw_types::{ContentDigest, ItemId, NodeId, TenantId};

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
    type Peer = WebSocketStream<tokio::io::DuplexStream>;

    const REVISION: NonZeroU64 = NonZeroU64::MIN;
    const REQUEST: &str = "request-1";

    fn selection() -> TestResult<AssistantInstanceRef> {
        Ok(AssistantInstanceRef {
            key: AssistantInstanceKey {
                instance_id: AssistantInstanceId::parse("assistant-1")?,
                scope: AssistantScope {
                    issuer: NodeId::try_from_str("issuer")?,
                    issuer_key_fingerprint: [1; 32],
                    tenant: TenantId::try_from_str("tenant")?,
                    user_id: "owner".into(),
                },
            },
            coordinator: CoordinatorRef {
                node: NodeId::try_from_str("coordinator")?,
                key_fingerprint: [2; 32],
                epoch: NonZeroU64::MIN,
            },
        })
    }

    async fn receive(server: &mut Peer, method: &str) -> TestResult<RequestEnvelope> {
        let raw = server.next().await.ok_or("missing request")??;
        let Inbound::Request(request) = decode(raw, &WsLimits::default())? else {
            return Err("expected request".into());
        };
        assert_eq!(request.method, method);
        Ok(request)
    }

    async fn answer(server: &mut Peer, id: String, value: impl serde::Serialize) -> TestResult {
        let reply = ok_response(id, serde_json::to_value(value)?);
        server.send(encode_response(&reply)?).await?;
        Ok(())
    }

    /// A negotiated visit with this grant, and its peer.
    async fn connect(granted: ClientCaps) -> TestResult<(AssistantLiveConnection, Peer)> {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let mut server = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
        let ws = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
        let node = selection()?.coordinator.node;
        let options = AssistantLiveConnection::connect_options();
        let greet = async {
            let hello = receive(&mut server, METHOD_SESSION_HELLO).await?;
            let params: HelloParams = serde_json::from_value(hello.params)?;
            assert_eq!(params.features, [ASSISTANT_TURN_LIVE_FEATURE]);
            assert_eq!(params.requested_caps, Some(SUBMIT_CAPS));
            let ack = HelloAck {
                wire_minor: SESSION_WIRE_MINOR,
                features: params.features,
                host_epoch: 1,
                granted,
            };
            answer(&mut server, hello.id, ack).await
        };
        let (remote, greeted) = tokio::join!(
            crate::conn::start(ws, &options, Some(node.clone()), false),
            greet
        );
        greeted?;
        let remote = remote?;
        assert!(
            remote
                .exact_hello_ack()
                .is_some_and(|ack| negotiated(ack, &options))
        );
        let channel = AssistantPresentationConnection::new(
            remote,
            node,
            [2; 32],
            crate::assistant_submit_receipt::AssistantReceiptSource::fixture(),
        );
        Ok((AssistantLiveConnection::new(channel), server))
    }

    async fn live_request(server: &mut Peer) -> TestResult<(String, AssistantLiveRequest)> {
        let request = receive(server, METHOD_ASSISTANT_TURN_LIVE).await?;
        Ok((request.id, serde_json::from_value(request.params)?))
    }

    async fn reply(
        server: &mut Peer,
        id: String,
        request: &AssistantLiveRequest,
        result: AssistantLiveResult,
    ) -> TestResult {
        let reply = AssistantLiveReply {
            instance: selection()?,
            config_revision: request.config_revision,
            thread_id: request.thread_id.clone(),
            result,
        };
        answer(server, id, reply).await
    }

    fn position() -> WireCursor {
        WireCursor {
            stream: AssistantLiveStreamId::from_opaque_digest(ContentDigest::of(b"stream")),
            sequence: NonZeroU64::MIN,
        }
    }

    fn snapshot() -> AssistantLiveResult {
        AssistantLiveResult::Frames {
            cursor: position(),
            events: vec![AssistantLiveEvent {
                sequence: NonZeroU64::MIN,
                frame: AssistantLiveFrame::Snapshot {
                    head: Some(ItemId::from_str("reply")),
                },
            }],
        }
    }

    /// Read the start of the stream and return its position.
    async fn start(
        live: &AssistantLiveConnection,
        server: &mut Peer,
        thread: Option<&ThreadId>,
    ) -> TestResult<AssistantLiveCursor> {
        let expected = selection()?;
        let cancellation = ConnectCancellation::new();
        let (progress, served) = tokio::join!(
            live.next(&expected, REVISION, thread, None, &cancellation),
            async {
                let (id, request) = live_request(server).await?;
                assert!(request.thread_id.as_ref() == thread);
                assert!(
                    request.action
                        == AssistantLiveAction::Next {
                            after: None,
                            wait_ms: 0,
                        }
                );
                reply(server, id, &request, snapshot()).await
            }
        );
        served?;
        let AssistantLiveProgress::Frames { events, cursor } = progress? else {
            return Err("expected frames".into());
        };
        assert_eq!(events.len(), 1);
        Ok(cursor)
    }

    #[test]
    fn only_the_live_view_alone_is_negotiated() {
        let options = AssistantLiveConnection::connect_options();
        let ack = |features: &[&str], host_epoch, granted| HelloAck {
            wire_minor: SESSION_WIRE_MINOR,
            features: features.iter().map(|name| (*name).to_owned()).collect(),
            host_epoch,
            granted,
        };
        let live = [ASSISTANT_TURN_LIVE_FEATURE];
        for granted in [SUBMIT_CAPS, ClientCaps::OBSERVE] {
            assert!(negotiated(&ack(&live, 1, granted), &options));
            assert!(!negotiated(&ack(&live, 0, granted), &options));
            assert!(!negotiated(&ack(&[], 1, granted), &options));
            let extra = [ASSISTANT_TURN_LIVE_FEATURE, ASSISTANT_HISTORY_FEATURE];
            assert!(!negotiated(&ack(&extra, 1, granted), &options));
        }
        for granted in [ClientCaps::NONE, ClientCaps::OPERATE, ClientCaps::ALL] {
            assert!(!negotiated(&ack(&live, 1, granted), &options));
        }
    }

    #[test]
    fn only_a_refused_hello_means_that_there_is_no_live_view() {
        let unavailable = |stage, kind| {
            AssistantLiveConnection::is_unavailable(&ConnectFailure::new(stage, kind))
        };
        for kind in [
            ConnectFailureKind::AuthorityDenied,
            ConnectFailureKind::UnsupportedRoute,
        ] {
            assert!(unavailable(ConnectStage::SessionHello, kind));
            assert!(!unavailable(ConnectStage::Configuration, kind));
        }
        for kind in [
            ConnectFailureKind::AuthorityRevoked,
            ConnectFailureKind::PinMismatch,
            ConnectFailureKind::Unavailable,
            ConnectFailureKind::Timeout,
            ConnectFailureKind::Cancelled,
        ] {
            assert!(!unavailable(ConnectStage::SessionHello, kind));
        }
    }

    #[tokio::test]
    async fn a_reconnected_reader_continues_or_is_sent_to_the_history() -> TestResult {
        let expected = selection()?;
        let cancellation = ConnectCancellation::new();
        let thread = ThreadId::try_from_str("thread-2")?;
        let (first, mut server) = connect(SUBMIT_CAPS).await?;
        let cursor = start(&first, &mut server, Some(&thread)).await?;
        drop(first);

        let (second, mut server) = connect(SUBMIT_CAPS).await?;
        let (progress, served) = tokio::join!(
            second.next(
                &expected,
                REVISION,
                Some(&thread),
                Some(&cursor),
                &cancellation
            ),
            async {
                let (id, request) = live_request(&mut server).await?;
                assert!(
                    request.action
                        == AssistantLiveAction::Next {
                            after: Some(position()),
                            wait_ms: MAX_ASSISTANT_LIVE_WAIT_MS,
                        }
                );
                let gone = AssistantLiveResult::UseHistory;
                reply(&mut server, id, &request, gone).await
            }
        );
        served?;
        assert!(matches!(progress?, AssistantLiveProgress::UseHistory));
        // The same visit starts again without a cursor.
        start(&second, &mut server, Some(&thread)).await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_cursor_of_another_conversation_is_never_sent() -> TestResult {
        let expected = selection()?;
        let cancellation = ConnectCancellation::new();
        let thread = ThreadId::try_from_str("thread-2")?;
        let (live, mut server) = connect(SUBMIT_CAPS).await?;
        let cursor = start(&live, &mut server, Some(&thread)).await?;
        assert!(matches!(
            live.next(&expected, REVISION, None, Some(&cursor), &cancellation)
                .await,
            Err(PortError::Denied(_))
        ));
        let mut other = expected.clone();
        other.key.instance_id = AssistantInstanceId::parse("assistant-2")?;
        assert!(matches!(
            live.next(
                &other,
                REVISION,
                Some(&thread),
                Some(&cursor),
                &cancellation
            )
            .await,
            Err(PortError::Denied(_))
        ));
        // The next frame on the wire is this valid request.
        start(&live, &mut server, None).await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_stop_passes_the_waiting_poll() -> TestResult {
        let expected = selection()?;
        let cancellation = ConnectCancellation::new();
        let (live, mut server) = connect(SUBMIT_CAPS).await?;
        assert!(live.can_control());
        let (stopped, release) = tokio::sync::oneshot::channel::<()>();
        let control = async {
            let outcome = live
                .stop(&expected, REVISION, None, REQUEST, &cancellation)
                .await;
            let second = live
                .next(&expected, REVISION, None, None, &cancellation)
                .await;
            stopped.send(()).map_err(|()| "server fixture ended")?;
            Ok::<_, Box<dyn std::error::Error>>((outcome?, second))
        };
        let serve = async {
            let (poll_id, poll) = live_request(&mut server).await?;
            assert!(matches!(poll.action, AssistantLiveAction::Next { .. }));
            let (stop_id, stop) = live_request(&mut server).await?;
            assert!(
                stop.action
                    == AssistantLiveAction::Stop {
                        request_id: REQUEST.into(),
                    }
            );
            let result = AssistantLiveResult::Stop {
                request_id: REQUEST.into(),
                outcome: AssistantStopOutcome::StoppedBeforeCommit,
            };
            reply(&mut server, stop_id, &stop, result).await?;
            // The poll is still pending until the stop has returned.
            release.await?;
            reply(&mut server, poll_id, &poll, snapshot()).await
        };
        let (progress, controlled, served) = tokio::join!(
            live.next(&expected, REVISION, None, None, &cancellation),
            control,
            serve
        );
        served?;
        let (outcome, second) = controlled?;
        assert!(outcome == AssistantStopOutcome::StoppedBeforeCommit);
        assert!(matches!(second, Err(PortError::Busy(_))));
        assert!(matches!(progress?, AssistantLiveProgress::Frames { .. }));
        Ok(())
    }

    #[tokio::test]
    async fn a_watching_visit_sends_no_control() -> TestResult {
        let expected = selection()?;
        let cancellation = ConnectCancellation::new();
        let (live, mut server) = connect(ClientCaps::OBSERVE).await?;
        assert!(!live.can_control());
        assert!(matches!(
            live.stop(&expected, REVISION, None, REQUEST, &cancellation)
                .await,
            Err(PortError::Denied(_))
        ));
        assert!(matches!(
            live.withdraw(&expected, REVISION, None, REQUEST, &cancellation)
                .await,
            Err(PortError::Denied(_))
        ));
        assert!(matches!(
            live.queue(&expected, REVISION, None, &cancellation).await,
            Err(PortError::Denied(_))
        ));
        // The next frame on the wire is the poll.
        start(&live, &mut server, None).await?;
        Ok(())
    }

    #[tokio::test]
    async fn an_uncertain_exchange_retires_the_visit() -> TestResult {
        let expected = selection()?;
        let cancellation = ConnectCancellation::new();
        let (live, mut server) = connect(SUBMIT_CAPS).await?;
        let (outcome, served) = tokio::join!(
            live.stop(&expected, REVISION, None, REQUEST, &cancellation),
            async {
                let (id, request) = live_request(&mut server).await?;
                let result = AssistantLiveResult::Stop {
                    request_id: "another-request".into(),
                    outcome: AssistantStopOutcome::StoppedBeforeCommit,
                };
                reply(&mut server, id, &request, result).await
            }
        );
        served?;
        assert!(outcome? == AssistantStopOutcome::Unknown);
        assert!(!live.can_control());

        let (live, mut server) = connect(SUBMIT_CAPS).await?;
        tokio::select! {
            _ = live.next(&expected, REVISION, None, None, &cancellation) => {
                return Err("the poll must stay pending".into());
            }
            request = live_request(&mut server) => { request?; }
        }
        assert!(!live.can_control());
        assert!(matches!(
            live.next(&expected, REVISION, None, None, &cancellation)
                .await,
            Err(PortError::Transport(_))
        ));
        // Nothing of the queue is known then, which is not an empty queue.
        assert!(matches!(
            live.queue(&expected, REVISION, None, &cancellation).await,
            Err(PortError::Transport(_))
        ));
        Ok(())
    }
}
