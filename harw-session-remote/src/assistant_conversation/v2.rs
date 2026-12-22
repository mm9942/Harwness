//! Second conversation version: one selected thread, purposes, a restriction,
//! the queue choice and files. It is its own visit with its own hello, so the
//! first version stays unchanged. A server without it refuses this hello.

use std::num::{NonZeroU16, NonZeroU64};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use harw_protocol::PortError;
use harw_protocol::channel::{
    ASSISTANT_HISTORY_PART_FEATURE, ASSISTANT_HISTORY_V2_FEATURE, ASSISTANT_SUBMIT_CANCEL_FEATURE,
    ASSISTANT_SUBMIT_V2_FEATURE,
};
use harw_protocol::methods::{
    METHOD_ASSISTANT_HISTORY_PART, METHOD_ASSISTANT_HISTORY_V2, METHOD_ASSISTANT_SUBMIT_V2,
};
use harw_protocol::uia::{
    AssistantAttachmentRef, AssistantHistoryMessage, AssistantHistoryPart as WireHistoryPart,
    AssistantHistoryPartRequest, AssistantHistoryRole, AssistantHistoryToken,
    AssistantHistoryV2Message, AssistantHistoryV2Page as WireHistoryPage,
    AssistantHistoryV2Request, AssistantInstanceRef, AssistantQueueChoice,
    AssistantSubmitCancelRequest, AssistantSubmitProof, AssistantSubmitV2Outcome,
    AssistantSubmitV2Reply, AssistantSubmitV2Request, AssistantTurnPurpose,
    AssistantTurnRestriction,
};
use harw_types::{ContentDigest, ItemId, SessionId, ThreadId};
use tokio::time::Instant;

use super::{
    AssistantSubmissionError, AssistantSubmitStop, PROOF_TTL, STOP_REPLY_WAIT, SUBMIT_CAPS,
    SUBMIT_TIMEOUT, SettleStop, SubmissionAttempt, stop_submission,
};
use crate::{
    AssistantPresentationConnection, AssistantSubmitReceiptHandle, ConnectCancellation,
    ConnectOptions,
};

/// A queued message keeps its call open while earlier replies are written.
/// The end of this wait says nothing about the message.
const QUEUED_SUBMIT_TIMEOUT: Duration = Duration::from_secs(20 * 60);

/// One verified carrier that negotiated both methods of the second version.
pub struct AssistantConversationV2Connection {
    channel: AssistantPresentationConnection,
    visit: Arc<()>,
    proof: Option<LatestHistoryV2>,
}

/// Position before the oldest message of a page. It is valid only on its
/// visit, for the same instance, configuration revision and thread.
pub struct AssistantHistoryV2Cursor {
    scope: Scope,
    token: AssistantHistoryToken,
}

/// A continuation issued for one visible message on this exact visit.
/// The offset is measured in UTF-8 bytes and cannot be supplied by the caller.
#[derive(Clone)]
pub struct AssistantHistoryV2PartCursor {
    scope: Scope,
    request: AssistantHistoryPartRequest,
}

/// The next text fragment only. Append it to the message that issued the cursor.
pub struct AssistantHistoryV2Part {
    pub message: AssistantHistoryMessage,
    pub next: Option<AssistantHistoryV2PartCursor>,
}

/// One chronological page of the selected thread. Read any further fragments
/// before fetching another page on this visit.
pub struct AssistantConversationV2Page {
    pub messages: Vec<AssistantHistoryV2Message>,
    /// One slot per message. Only negotiated, truncated messages have a cursor.
    pub continuations: Vec<Option<AssistantHistoryV2PartCursor>>,
    pub next: Option<AssistantHistoryV2Cursor>,
    pub can_submit: bool,
}

/// Choices for one message. The default is the canonical conversation at its
/// current head, without a purpose, a further restriction or files.
#[derive(Clone, Default)]
pub struct AssistantTurnOptions {
    pub purposes: Vec<AssistantTurnPurpose>,
    pub restriction: Option<AssistantTurnRestriction>,
    pub queue: AssistantQueueChoice,
    pub thread: Option<ThreadId>,
    pub attachments: Vec<AssistantAttachmentRef>,
}

/// One message bound to the exact currently reviewed newest-page proof.
pub struct AssistantSubmitV2Intent {
    instance: AssistantInstanceRef,
    request: AssistantSubmitV2Request,
    proof: Arc<()>,
    receipt: AssistantSubmitReceiptHandle,
}

impl AssistantSubmitV2Intent {
    #[must_use]
    pub fn receipt_handle(&self) -> AssistantSubmitReceiptHandle {
        self.receipt.clone()
    }

    /// The identity of this message for stop, withdraw and queue on the live
    /// carrier. It is no receipt and grants nothing. Keep it out of logs.
    #[must_use]
    pub fn request_id(&self) -> &str {
        &self.request.request_id
    }
}

impl Drop for AssistantSubmitV2Intent {
    fn drop(&mut self) {
        self.receipt.purge_if_unsent();
    }
}

/// What every cursor of one visit is bound to.
#[derive(Clone)]
struct Scope {
    visit: Arc<()>,
    instance: AssistantInstanceRef,
    config_revision: NonZeroU64,
    thread: Option<ThreadId>,
}

impl Scope {
    fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.visit, &other.visit)
            && self.instance == other.instance
            && self.config_revision == other.config_revision
            && self.thread == other.thread
    }
}

struct LatestHistoryV2 {
    instance: AssistantInstanceRef,
    config_revision: NonZeroU64,
    thread: Option<ThreadId>,
    expires: Instant,
    token: AssistantSubmitProof,
    generation: Arc<()>,
}

impl LatestHistoryV2 {
    fn matches(
        &self,
        instance: &AssistantInstanceRef,
        config_revision: NonZeroU64,
        thread: Option<&ThreadId>,
    ) -> bool {
        &self.instance == instance
            && self.config_revision == config_revision
            && self.thread.as_ref() == thread
    }

    fn live(&self) -> bool {
        Instant::now() < self.expires
    }
}

impl AssistantConversationV2Connection {
    pub(crate) fn connect_options() -> ConnectOptions {
        // A full page needs the message limit of the history carrier.
        let mut options = crate::assistant_history::connect_options();
        options.client_label = "Harwness Assistant conversation v2".into();
        options.requested_caps = Some(SUBMIT_CAPS);
        // The order of the server's acknowledgement, which is compared exactly.
        options.features = vec![
            ASSISTANT_HISTORY_PART_FEATURE.into(),
            ASSISTANT_HISTORY_V2_FEATURE.into(),
            ASSISTANT_SUBMIT_V2_FEATURE.into(),
            ASSISTANT_SUBMIT_CANCEL_FEATURE.into(),
        ];
        // Only the stop runs beside a submission.
        options.limits.max_in_flight = 2;
        options
    }

    pub(crate) fn new(channel: AssistantPresentationConnection) -> Self {
        Self {
            channel,
            visit: Arc::new(()),
            proof: None,
        }
    }

    /// Authority epoch reported by the pinned coordinator during negotiation.
    #[must_use]
    pub fn coordinator_epoch(&self) -> u64 {
        self.channel.coordinator_epoch()
    }

    /// Whether this live carrier has an unconsumed newest-page proof. The
    /// proof admits a message only in the thread of that page.
    #[must_use]
    pub fn can_submit(&self) -> bool {
        self.proof.as_ref().is_some_and(LatestHistoryV2::live)
            && self.channel.require_live().is_ok()
    }

    /// Whether this live carrier can stop a running submission.
    #[must_use]
    pub fn can_stop_submit(&self) -> bool {
        self.channel.has_feature(ASSISTANT_SUBMIT_CANCEL_FEATURE)
            && self.channel.require_live().is_ok()
    }

    /// Read one page of the selected thread, where `None` is the canonical
    /// conversation. Only the newest page can grant a fresh one-use proof; the
    /// request supersedes any previous proof even when its reply is lost.
    ///
    /// # Errors
    /// Refuses foreign cursors, a changed coordinator and invalid pages.
    pub async fn history(
        &mut self,
        expected: &AssistantInstanceRef,
        config_revision: NonZeroU64,
        thread: Option<&ThreadId>,
        before: Option<&AssistantHistoryV2Cursor>,
        limit: NonZeroU16,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantConversationV2Page, PortError> {
        let started = Instant::now();
        if before.is_none()
            || self
                .proof
                .as_ref()
                .is_some_and(|proof| !proof.matches(expected, config_revision, thread))
        {
            self.proof = None;
        }
        let scope = self.scope(expected, config_revision, thread);
        let result = self.read_page(&scope, before, limit, cancellation).await;
        let (mut page, proof) = match result {
            Ok(read) => read,
            Err(error) => {
                self.proof = None;
                return Err(error);
            }
        };
        if let Some(token) = proof {
            self.proof = Some(LatestHistoryV2 {
                instance: expected.clone(),
                config_revision,
                thread: thread.cloned(),
                expires: started + PROOF_TTL,
                token,
                generation: Arc::new(()),
            });
        }
        page.can_submit = self.can_submit();
        Ok(page)
    }

    fn scope(
        &self,
        expected: &AssistantInstanceRef,
        config_revision: NonZeroU64,
        thread: Option<&ThreadId>,
    ) -> Scope {
        Scope {
            visit: Arc::clone(&self.visit),
            instance: expected.clone(),
            config_revision,
            thread: thread.cloned(),
        }
    }

    async fn read_page(
        &self,
        scope: &Scope,
        before: Option<&AssistantHistoryV2Cursor>,
        limit: NonZeroU16,
        cancellation: &ConnectCancellation,
    ) -> Result<(AssistantConversationV2Page, Option<AssistantSubmitProof>), PortError> {
        if before.is_some_and(|cursor| !cursor.scope.same(scope)) {
            return Err(PortError::Denied(
                "Assistant history cursor changed scope".into(),
            ));
        }
        let mut query = AssistantHistoryV2Request {
            instance_id: scope.instance.key.instance_id.clone(),
            config_revision: scope.config_revision,
            thread_id: scope.thread.clone(),
            before: before.map(|cursor| cursor.token),
            limit,
            include_tools: true,
        };
        query
            .validate()
            .map_err(|_| PortError::Protocol("invalid Assistant history request".into()))?;
        let answer: Result<WireHistoryPage, PortError> = self
            .channel
            .call_assistant(
                &scope.instance,
                METHOD_ASSISTANT_HISTORY_V2,
                &query,
                cancellation,
            )
            .await;
        let page = match answer {
            // An older host refuses the opt-in. This read without it changes
            // nothing there.
            Err(PortError::Protocol(_)) => {
                query.include_tools = false;
                self.channel
                    .call_assistant(
                        &scope.instance,
                        METHOD_ASSISTANT_HISTORY_V2,
                        &query,
                        cancellation,
                    )
                    .await?
            }
            answer => answer?,
        };
        // `validate_for` also refuses a proof on an older page.
        if page.validate_for(&query).is_err()
            || page.instance != scope.instance
            || (page.next.is_some() && page.next == query.before)
        {
            return Err(PortError::Protocol("invalid Assistant history page".into()));
        }
        let continuations = page
            .messages
            .iter()
            .map(|message| {
                if message.truncated {
                    self.continuation(scope, &message.id, message.role, &message.text, 0)
                } else {
                    Ok(None)
                }
            })
            .collect::<Result<Vec<_>, _>>()?;
        self.require_current(cancellation)?;
        let next = page.next.map(|token| AssistantHistoryV2Cursor {
            scope: scope.clone(),
            token,
        });
        Ok((
            AssistantConversationV2Page {
                messages: page.messages,
                continuations,
                next,
                can_submit: false,
            },
            page.submit_proof,
        ))
    }

    /// Read only the next text fragment of a message on the last page of the
    /// same thread. This never obtains or renews a submit proof.
    ///
    /// # Errors
    /// Refuses a cursor of another visit, selection or thread.
    pub async fn history_part(
        &self,
        expected: &AssistantInstanceRef,
        config_revision: NonZeroU64,
        thread: Option<&ThreadId>,
        cursor: &AssistantHistoryV2PartCursor,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantHistoryV2Part, PortError> {
        let scope = self.scope(expected, config_revision, thread);
        if !self.channel.has_feature(ASSISTANT_HISTORY_PART_FEATURE) || !cursor.scope.same(&scope) {
            return Err(PortError::Denied(
                "Assistant history part changed scope".into(),
            ));
        }
        let query = &cursor.request;
        let reply: WireHistoryPart = self
            .channel
            .call_assistant(expected, METHOD_ASSISTANT_HISTORY_PART, query, cancellation)
            .await?;
        if &reply.instance != expected || reply.validate().is_err() || !reply.matches(query) {
            return Err(PortError::Protocol("invalid Assistant history part".into()));
        }
        let next = if reply.has_more {
            self.continuation(
                &scope,
                &reply.item_id,
                reply.role,
                &reply.text,
                query.offset,
            )?
        } else {
            None
        };
        self.require_current(cancellation)?;
        Ok(AssistantHistoryV2Part {
            message: AssistantHistoryMessage {
                id: reply.item_id,
                role: reply.role,
                text: reply.text,
                truncated: reply.has_more,
            },
            next,
        })
    }

    /// The position after `text`, which starts at `offset` of a cut message.
    fn continuation(
        &self,
        scope: &Scope,
        item: &ItemId,
        role: AssistantHistoryRole,
        text: &str,
        offset: u32,
    ) -> Result<Option<AssistantHistoryV2PartCursor>, PortError> {
        if !self.channel.has_feature(ASSISTANT_HISTORY_PART_FEATURE) {
            return Ok(None);
        }
        let invalid = || PortError::Protocol("invalid Assistant history offset".into());
        let bytes = u32::try_from(text.len()).map_err(|_| invalid())?;
        let request = AssistantHistoryPartRequest {
            instance_id: scope.instance.key.instance_id.clone(),
            config_revision: scope.config_revision,
            item_id: item.clone(),
            role,
            offset: offset.checked_add(bytes).ok_or_else(invalid)?,
        };
        request.validate().map_err(|_| invalid())?;
        Ok(Some(AssistantHistoryV2PartCursor {
            scope: scope.clone(),
            request,
        }))
    }

    fn require_current(&self, cancellation: &ConnectCancellation) -> Result<(), PortError> {
        self.channel.require_live()?;
        if cancellation.is_cancelled() {
            return Err(PortError::Transport("Assistant history cancelled".into()));
        }
        Ok(())
    }

    /// Prepare one reviewed message for the thread of the newest page.
    /// Preparing does not consume the proof or send anything.
    ///
    /// # Errors
    /// Requires a live newest-page proof of exactly this selection and thread.
    pub fn prepare_submit(
        &self,
        expected: &AssistantInstanceRef,
        config_revision: NonZeroU64,
        text: &str,
        options: AssistantTurnOptions,
    ) -> Result<AssistantSubmitV2Intent, AssistantSubmissionError> {
        if self.channel.require_target(expected).is_err() {
            return Err(AssistantSubmissionError::Unavailable);
        }
        let Some(proof) = self.proof.as_ref().filter(|proof| {
            proof.matches(expected, config_revision, options.thread.as_ref()) && proof.live()
        }) else {
            return Err(AssistantSubmissionError::HistoryRequired);
        };
        let request = AssistantSubmitV2Request {
            instance_id: expected.key.instance_id.clone(),
            config_revision,
            proof: proof.token,
            request_id: SessionId::new().as_str().to_owned(),
            text: text.to_owned(),
            purposes: options.purposes,
            restriction: options.restriction,
            queue: options.queue,
            thread_id: options.thread,
            attachments: options.attachments,
        };
        request
            .validate()
            .map_err(|_| AssistantSubmissionError::InvalidMessage)?;
        let receipt = AssistantSubmitReceiptHandle::new(
            self.channel.receipt_source().clone(),
            expected.clone(),
            config_revision,
            request.request_id.clone(),
            ContentDigest::of(request.text.as_bytes()),
        );
        Ok(AssistantSubmitV2Intent {
            instance: expected.clone(),
            request,
            proof: Arc::clone(&proof.generation),
            receipt,
        })
    }

    /// Encode the request identity for protected, platform-local storage
    /// before dispatch. This grants no send authority and contains no message
    /// text.
    ///
    /// # Errors
    /// Refuses an intent of another proof, selection or visit.
    pub fn encode_submit_checkpoint(
        &self,
        expected: &AssistantInstanceRef,
        config_revision: NonZeroU64,
        intent: &AssistantSubmitV2Intent,
    ) -> Result<Vec<u8>, PortError> {
        if !self.can_submit()
            || !self.proof.as_ref().is_some_and(|proof| {
                proof.matches(expected, config_revision, intent.request.thread_id.as_ref())
                    && Arc::ptr_eq(&proof.generation, &intent.proof)
            })
        {
            return Err(PortError::Denied("Assistant conversation changed".into()));
        }
        let source = self.channel.receipt_recovery_scope()?;
        intent.receipt.encode_recovery_checkpoint(
            expected,
            config_revision,
            source.binding_digest(),
        )
    }

    /// Attempt the exact prepared message once. A stop before the write sends
    /// nothing and keeps the proof. A later one is sent once and never ends or
    /// repeats the submission itself. A lost, late or uncorrelated reply is
    /// `RefreshRequired` and is never sent again.
    ///
    /// # Errors
    /// Refuses before the write if the proof, the selection or the visit is
    /// no longer current.
    pub async fn submit_prepared(
        &mut self,
        intent: AssistantSubmitV2Intent,
        stop: &AssistantSubmitStop,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantSubmitV2Outcome, AssistantSubmissionError> {
        let _settle = SettleStop(stop);
        let channel = &self.channel;
        if cancellation.is_cancelled() || channel.require_target(&intent.instance).is_err() {
            return Err(AssistantSubmissionError::Unavailable);
        }
        if !self.proof.as_ref().is_some_and(|proof| {
            proof.matches(
                &intent.instance,
                intent.request.config_revision,
                intent.request.thread_id.as_ref(),
            ) && proof.live()
                && Arc::ptr_eq(&proof.generation, &intent.proof)
        }) {
            return Err(AssistantSubmissionError::HistoryRequired);
        }
        if stop.is_requested() {
            stop.settle(true);
            return Err(AssistantSubmissionError::Unavailable);
        }
        if !intent.receipt.begin_attempt() {
            return Err(AssistantSubmissionError::Unavailable);
        }
        self.proof = None;

        let mut attempt = SubmissionAttempt {
            channel,
            valid_reply: false,
        };
        let submit = channel.call_assistant_with_timeout(
            &intent.instance,
            METHOD_ASSISTANT_SUBMIT_V2,
            &intent.request,
            submit_timeout(intent.request.queue),
            cancellation,
        );
        let stop_sent = AtomicBool::new(false);
        let stop_request = AssistantSubmitCancelRequest {
            instance_id: intent.request.instance_id.clone(),
            config_revision: intent.request.config_revision,
            request_id: intent.request.request_id.clone(),
        };
        let stopping = stop_submission(
            channel,
            &intent.instance,
            stop_request,
            stop,
            &stop_sent,
            cancellation,
        );
        tokio::pin!(submit, stopping);
        let mut stop_answered = false;
        // The submission is polled first, so its frame is queued before a stop.
        let result: Result<AssistantSubmitV2Reply, PortError> = loop {
            tokio::select! {
                biased;
                () = intent.receipt.retired() => {
                    return Ok(AssistantSubmitV2Outcome::RefreshRequired);
                }
                reply = &mut submit => break reply,
                stopped = &mut stopping, if !stop_answered => {
                    stop_answered = true;
                    stop.settle(stopped);
                }
            }
        };
        let reply = match result {
            Ok(reply) => reply,
            Err(error) => {
                if matches!(
                    error,
                    PortError::Denied(_) | PortError::Revoked | PortError::NotFound
                ) {
                    intent.receipt.purge();
                }
                return Ok(AssistantSubmitV2Outcome::RefreshRequired);
            }
        };
        if !intent.receipt.is_recoverable() || reply.validate_for(&intent.request).is_err() {
            return Ok(AssistantSubmitV2Outcome::RefreshRequired);
        }
        match &reply.outcome {
            // Receipt lookups and work references know only the canonical
            // conversation.
            AssistantSubmitV2Outcome::Completed {
                user_message,
                assistant_message,
                ..
            } if reply.thread_id.is_none() => {
                if intent
                    .receipt
                    .confirm_completion(user_message, assistant_message)
                    .is_err()
                {
                    return Ok(AssistantSubmitV2Outcome::RefreshRequired);
                }
            }
            AssistantSubmitV2Outcome::RefreshRequired => {}
            // Every other outcome is certain and leaves nothing to recover.
            _ => intent.receipt.purge(),
        }
        attempt.valid_reply = true;
        match &reply.outcome {
            AssistantSubmitV2Outcome::Stopped { .. } | AssistantSubmitV2Outcome::Withdrawn => {
                stop.settle(true);
            }
            AssistantSubmitV2Outcome::RefreshRequired
                if !stop_answered && stop_sent.load(Ordering::Acquire) =>
            {
                let stopped = tokio::time::timeout(STOP_REPLY_WAIT, &mut stopping).await;
                stop.settle(stopped.unwrap_or(false));
            }
            _ => {}
        }
        Ok(reply.outcome)
    }
}

fn submit_timeout(queue: AssistantQueueChoice) -> Duration {
    match queue {
        AssistantQueueChoice::CurrentHead => SUBMIT_TIMEOUT,
        AssistantQueueChoice::Queue => QUEUED_SUBMIT_TIMEOUT,
    }
}

#[cfg(test)]
mod tests {
    use futures_util::{SinkExt, StreamExt};
    use harw_protocol::RequestEnvelope;
    use harw_protocol::methods::{METHOD_ASSISTANT_SUBMIT_CANCEL, METHOD_SESSION_HELLO};
    use harw_protocol::session_wire::{HelloAck, HelloParams, SESSION_WIRE_MINOR};
    use harw_protocol::uia::{
        AssistantEffectiveTurn, AssistantInstanceId, AssistantInstanceKey, AssistantScope,
        AssistantSubmitCancelReply, CoordinatorRef, MAX_ASSISTANT_HISTORY_TEXT_BYTES,
    };
    use harw_session_ws::codec::{Inbound, decode, encode_response, ok_response};
    use harw_session_ws::{Role, WebSocketStream, WsLimits};
    use harw_types::{NodeId, TenantId};

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
    type Peer = WebSocketStream<tokio::io::DuplexStream>;

    const REVISION: NonZeroU64 = NonZeroU64::MIN;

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

    /// A negotiated visit and its peer. No history was read yet.
    async fn connect() -> TestResult<(AssistantConversationV2Connection, Peer)> {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let mut server = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
        let ws = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
        let node = selection()?.coordinator.node;
        let options = AssistantConversationV2Connection::connect_options();
        let greet = async {
            let hello = receive(&mut server, METHOD_SESSION_HELLO).await?;
            let params: HelloParams = serde_json::from_value(hello.params)?;
            assert_eq!(params.features, options.features);
            assert_eq!(params.requested_caps, Some(SUBMIT_CAPS));
            let ack = HelloAck {
                wire_minor: SESSION_WIRE_MINOR,
                features: params.features,
                host_epoch: 1,
                granted: SUBMIT_CAPS,
            };
            answer(&mut server, hello.id, ack).await
        };
        let (remote, greeted) = tokio::join!(
            crate::conn::start(ws, &options, Some(node.clone()), false),
            greet
        );
        greeted?;
        let remote = remote?;
        assert!(crate::assistant_presentation::negotiated_connection(
            &remote, &options
        ));
        let channel = AssistantPresentationConnection::new(
            remote,
            node,
            [2; 32],
            crate::assistant_submit_receipt::AssistantReceiptSource::fixture(),
        );
        Ok((AssistantConversationV2Connection::new(channel), server))
    }

    async fn answer_page(server: &mut Peer, truncated: bool) -> TestResult {
        let request = receive(server, METHOD_ASSISTANT_HISTORY_V2).await?;
        let query: AssistantHistoryV2Request = serde_json::from_value(request.params)?;
        let page = WireHistoryPage {
            instance: selection()?,
            config_revision: query.config_revision,
            thread_id: query.thread_id,
            messages: vec![AssistantHistoryV2Message {
                id: ItemId::from_str("reply"),
                role: AssistantHistoryRole::Assistant,
                text: if truncated {
                    "a".repeat(MAX_ASSISTANT_HISTORY_TEXT_BYTES)
                } else {
                    "short".into()
                },
                truncated,
                recorded_at: None,
                turn: None,
                tools: None,
                attachment_count: 0,
                attachments: Vec::new(),
            }],
            next: None,
            submit_proof: Some(AssistantSubmitProof::from_opaque_digest(ContentDigest::of(
                b"proof",
            ))),
        };
        answer(server, request.id, page).await
    }

    async fn review(
        conversation: &mut AssistantConversationV2Connection,
        server: &mut Peer,
        thread: Option<&ThreadId>,
        truncated: bool,
    ) -> TestResult<AssistantConversationV2Page> {
        let expected = selection()?;
        let cancellation = ConnectCancellation::new();
        let (page, answered) = tokio::join!(
            conversation.history(
                &expected,
                REVISION,
                thread,
                None,
                NonZeroU16::MIN,
                &cancellation
            ),
            answer_page(server, truncated)
        );
        answered?;
        let page = page?;
        assert!(page.can_submit);
        Ok(page)
    }

    async fn answer_submit(
        server: &mut Peer,
        request: RequestEnvelope,
        request_id: Option<&str>,
        outcome: AssistantSubmitV2Outcome,
    ) -> TestResult {
        let submit: AssistantSubmitV2Request = serde_json::from_value(request.params)?;
        let reply = AssistantSubmitV2Reply {
            request_id: request_id.map_or(submit.request_id, str::to_owned),
            thread_id: submit.thread_id,
            outcome,
        };
        answer(server, request.id, reply).await
    }

    fn completed() -> AssistantSubmitV2Outcome {
        AssistantSubmitV2Outcome::Completed {
            user_message: ItemId::from_str("message-user"),
            assistant_message: ItemId::from_str("message-assistant"),
            turn: AssistantEffectiveTurn {
                purposes: vec![AssistantTurnPurpose::Converse],
                restriction: None,
            },
        }
    }

    fn in_thread(thread: &ThreadId) -> AssistantTurnOptions {
        AssistantTurnOptions {
            thread: Some(thread.clone()),
            ..AssistantTurnOptions::default()
        }
    }

    #[tokio::test]
    async fn proof_of_one_thread_does_not_admit_another() -> TestResult {
        let (mut conversation, mut server) = connect().await?;
        let expected = selection()?;
        let cancellation = ConnectCancellation::new();
        let thread = ThreadId::try_from_str("thread-2")?;
        assert!(!conversation.can_submit());
        review(&mut conversation, &mut server, Some(&thread), false).await?;
        for options in [
            AssistantTurnOptions::default(),
            in_thread(&ThreadId::try_from_str("thread-3")?),
        ] {
            assert!(matches!(
                conversation.prepare_submit(&expected, REVISION, "Hello", options),
                Err(AssistantSubmissionError::HistoryRequired)
            ));
        }
        assert!(matches!(
            conversation.prepare_submit(&expected, REVISION, " ", in_thread(&thread)),
            Err(AssistantSubmissionError::InvalidMessage)
        ));

        let intent =
            conversation.prepare_submit(&expected, REVISION, "Hello", in_thread(&thread))?;
        let receipt = intent.receipt_handle();
        let stop = AssistantSubmitStop::new();
        let (outcome, answered) = tokio::join!(
            conversation.submit_prepared(intent, &stop, &cancellation),
            async {
                let request = receive(&mut server, METHOD_ASSISTANT_SUBMIT_V2).await?;
                answer_submit(&mut server, request, None, completed()).await
            }
        );
        answered?;
        assert!(matches!(
            outcome?,
            AssistantSubmitV2Outcome::Completed { .. }
        ));
        // No receipt lookup exists for this thread, and the proof is used.
        assert!(!receipt.is_recoverable());
        assert!(!conversation.can_submit());
        assert!(!stop.outcome().await);
        Ok(())
    }

    #[tokio::test]
    async fn uncorrelated_reply_requires_a_refresh_and_retires_the_visit() -> TestResult {
        let (mut conversation, mut server) = connect().await?;
        let expected = selection()?;
        let cancellation = ConnectCancellation::new();
        review(&mut conversation, &mut server, None, false).await?;
        let intent = conversation.prepare_submit(
            &expected,
            REVISION,
            "Hello",
            AssistantTurnOptions::default(),
        )?;
        let receipt = intent.receipt_handle();
        let stop = AssistantSubmitStop::new();
        let (outcome, answered) = tokio::join!(
            conversation.submit_prepared(intent, &stop, &cancellation),
            async {
                let request = receive(&mut server, METHOD_ASSISTANT_SUBMIT_V2).await?;
                answer_submit(&mut server, request, Some("another-request"), completed()).await
            }
        );
        answered?;
        assert!(matches!(
            outcome?,
            AssistantSubmitV2Outcome::RefreshRequired
        ));
        // The message can still have been stored, so its lookup stays possible.
        assert!(receipt.is_recoverable());
        assert!(!receipt.has_owner_work_reference());
        assert!(!conversation.can_submit() && !conversation.can_stop_submit());
        Ok(())
    }

    #[tokio::test]
    async fn stop_before_the_write_sends_nothing_and_a_later_one_is_confirmed() -> TestResult {
        let (mut conversation, mut server) = connect().await?;
        let expected = selection()?;
        let cancellation = ConnectCancellation::new();
        review(&mut conversation, &mut server, None, false).await?;
        let options = AssistantTurnOptions {
            queue: AssistantQueueChoice::Queue,
            ..AssistantTurnOptions::default()
        };
        let intent = conversation.prepare_submit(&expected, REVISION, "Hello", options.clone())?;
        let stop = AssistantSubmitStop::new();
        stop.request();
        assert!(matches!(
            conversation
                .submit_prepared(intent, &stop, &cancellation)
                .await,
            Err(AssistantSubmissionError::Unavailable)
        ));
        assert!(stop.outcome().await);
        assert!(conversation.can_submit());

        // The next frame on the wire is the next submission.
        let intent = conversation.prepare_submit(&expected, REVISION, "Hello", options)?;
        let request_id = intent.request_id().to_owned();
        let stop = AssistantSubmitStop::new();
        let (outcome, answered) = tokio::join!(
            conversation.submit_prepared(intent, &stop, &cancellation),
            async {
                let submit = receive(&mut server, METHOD_ASSISTANT_SUBMIT_V2).await?;
                stop.request();
                let cancel = receive(&mut server, METHOD_ASSISTANT_SUBMIT_CANCEL).await?;
                let exact: AssistantSubmitCancelRequest = serde_json::from_value(cancel.params)?;
                assert_eq!(exact.request_id, request_id);
                let reply = AssistantSubmitCancelReply {
                    request_id: exact.request_id,
                    stopped: true,
                };
                answer(&mut server, cancel.id, reply).await?;
                answer_submit(
                    &mut server,
                    submit,
                    None,
                    AssistantSubmitV2Outcome::Withdrawn,
                )
                .await
            }
        );
        answered?;
        assert!(matches!(outcome?, AssistantSubmitV2Outcome::Withdrawn));
        assert!(stop.outcome().await);
        // The carrier stays usable for the next message.
        review(&mut conversation, &mut server, None, false).await?;
        Ok(())
    }

    #[tokio::test]
    async fn part_cursors_do_not_cross_visits_or_threads() -> TestResult {
        let expected = selection()?;
        let cancellation = ConnectCancellation::new();
        let (mut first, mut server) = connect().await?;
        let page = review(&mut first, &mut server, None, true).await?;
        let [Some(cursor)] = page.continuations.as_slice() else {
            return Err("missing continuation".into());
        };
        let (second, _second_server) = connect().await?;
        assert!(matches!(
            second
                .history_part(&expected, REVISION, None, cursor, &cancellation)
                .await,
            Err(PortError::Denied(_))
        ));
        let thread = ThreadId::try_from_str("thread-2")?;
        assert!(matches!(
            first
                .history_part(&expected, REVISION, Some(&thread), cursor, &cancellation)
                .await,
            Err(PortError::Denied(_))
        ));

        let (part, answered) = tokio::join!(
            first.history_part(&expected, REVISION, None, cursor, &cancellation),
            async {
                let request = receive(&mut server, METHOD_ASSISTANT_HISTORY_PART).await?;
                let query: AssistantHistoryPartRequest = serde_json::from_value(request.params)?;
                let part = WireHistoryPart {
                    instance: selection()?,
                    config_revision: query.config_revision,
                    item_id: query.item_id,
                    role: query.role,
                    offset: query.offset,
                    text: "tail".into(),
                    has_more: false,
                };
                answer(&mut server, request.id, part).await
            }
        );
        answered?;
        let part = part?;
        assert_eq!(part.message.text, "tail");
        assert!(!part.message.truncated && part.next.is_none());
        // Reading a fragment neither uses nor renews the proof.
        assert!(first.can_submit());
        Ok(())
    }

    #[test]
    fn only_a_queued_message_waits_longer() {
        assert_eq!(
            submit_timeout(AssistantQueueChoice::CurrentHead),
            SUBMIT_TIMEOUT
        );
        assert!(submit_timeout(AssistantQueueChoice::Queue) > SUBMIT_TIMEOUT);
    }
}
