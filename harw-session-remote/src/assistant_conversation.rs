//! Explicitly admitted, one-shot submission on the selected history carrier.

use std::num::{NonZeroU16, NonZeroU64};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use harw_protocol::PortError;
use harw_protocol::channel::{
    ASSISTANT_HISTORY_FEATURE, ASSISTANT_HISTORY_OBSERVATION_FEATURE,
    ASSISTANT_HISTORY_PART_FEATURE, ASSISTANT_SUBMIT_CANCEL_FEATURE, ASSISTANT_SUBMIT_FEATURE,
};
use harw_protocol::methods::{METHOD_ASSISTANT_SUBMIT, METHOD_ASSISTANT_SUBMIT_CANCEL};
use harw_protocol::session_wire::ClientCaps;
use harw_protocol::uia::{
    AssistantInstanceRef, AssistantSubmitCancelReply, AssistantSubmitCancelRequest,
    AssistantSubmitProof, AssistantSubmitReply, AssistantSubmitRequest,
};
use harw_types::{ContentDigest, SessionId};
use tokio::sync::watch;
use tokio::time::Instant;

use crate::{
    AssistantHistoryConnection, AssistantHistoryCursor, AssistantHistoryPage,
    AssistantHistoryPageWithParts, AssistantHistoryPart, AssistantHistoryPartCursor,
    AssistantSubmitReceiptHandle, ConnectCancellation, ConnectOptions,
};

pub use harw_protocol::uia::{AssistantSubmitOutcome, MAX_ASSISTANT_SUBMIT_TEXT_BYTES};

mod v2;
pub use v2::{
    AssistantConversationV2Connection, AssistantConversationV2Page, AssistantHistoryV2Cursor,
    AssistantHistoryV2Part, AssistantHistoryV2PartCursor, AssistantSubmitV2Intent,
    AssistantTurnOptions,
};

const PROOF_TTL: Duration = Duration::from_secs(5 * 60);
const SUBMIT_TIMEOUT: Duration = Duration::from_secs(4 * 60);
/// Above the server's own wait for the end of a stopped turn.
const STOP_TIMEOUT: Duration = Duration::from_secs(15);
/// The stop reply and the ended submit arrive in either order.
const STOP_REPLY_WAIT: Duration = Duration::from_secs(2);
pub(crate) const SUBMIT_CAPS: ClientCaps = ClientCaps {
    observe: true,
    steer: true,
    ..ClientCaps::NONE
};

/// One verified Assistant carrier that explicitly negotiated history and submit.
pub struct AssistantConversationConnection {
    history: AssistantHistoryConnection,
    proof: Option<LatestHistory>,
}

/// The selected conversation page and whether it currently admits one submit.
pub struct AssistantConversationPage {
    pub history: AssistantHistoryPage,
    pub can_submit: bool,
}

/// The selected conversation page with optional text continuations.
pub struct AssistantConversationPageWithParts {
    pub history: AssistantHistoryPageWithParts,
    pub can_submit: bool,
}

/// Exact record times by message index. Older peers omit the entire list.
pub struct AssistantConversationObservation {
    pub page: AssistantConversationPageWithParts,
    pub recorded_at: Option<Vec<harw_protocol::uia::AssistantHistoryRecordedAt>>,
}

/// One message bound to the exact currently reviewed newest-page proof.
/// The request identity can be retained separately for recovery.
pub struct AssistantSubmitIntent {
    instance: AssistantInstanceRef,
    request: AssistantSubmitRequest,
    proof: Arc<()>,
    receipt: AssistantSubmitReceiptHandle,
}

impl AssistantSubmitIntent {
    #[must_use]
    pub fn receipt_handle(&self) -> AssistantSubmitReceiptHandle {
        self.receipt.clone()
    }
}

impl Drop for AssistantSubmitIntent {
    fn drop(&mut self) {
        self.receipt.purge_if_unsent();
    }
}

/// The user's stop for one submission, shared between its sender and any other
/// task. Use a new one for every submission.
#[derive(Clone)]
pub struct AssistantSubmitStop(Arc<StopState>);

struct StopState {
    requested: watch::Sender<bool>,
    outcome: watch::Sender<Option<bool>>,
}

impl Default for AssistantSubmitStop {
    fn default() -> Self {
        Self(Arc::new(StopState {
            requested: watch::Sender::new(false),
            outcome: watch::Sender::new(None),
        }))
    }
}

impl AssistantSubmitStop {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Ask for the stop. Repeating it has no further effect.
    pub fn request(&self) {
        self.0.requested.send_replace(true);
    }

    /// Wait for the settled result. True means that no reply was committed;
    /// false claims nothing about the turn.
    pub async fn outcome(&self) -> bool {
        let mut outcome = self.0.outcome.subscribe();
        let settled = outcome.wait_for(Option::is_some).await;
        matches!(&settled, Ok(stopped) if **stopped == Some(true))
    }

    fn is_requested(&self) -> bool {
        *self.0.requested.borrow()
    }

    async fn requested(&self) {
        let mut requested = self.0.requested.subscribe();
        // The sender lives in `self`, so the channel cannot close here.
        let _ = requested.wait_for(|asked| *asked).await;
    }

    /// The first result wins.
    fn settle(&self, stopped: bool) {
        self.0.outcome.send_if_modified(|outcome| {
            let open = outcome.is_none();
            if open {
                *outcome = Some(stopped);
            }
            open
        });
    }
}

/// Settles an unanswered stop as false on every way out of a submission.
struct SettleStop<'a>(&'a AssistantSubmitStop);

impl Drop for SettleStop<'_> {
    fn drop(&mut self) {
        self.0.settle(false);
    }
}

/// A locally confirmed refusal before attempting to send an Assistant turn.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum AssistantSubmissionError {
    #[error("read the newest Assistant history before submitting")]
    HistoryRequired,
    #[error("invalid Assistant message")]
    InvalidMessage,
    #[error("Assistant conversation is unavailable")]
    Unavailable,
}

struct LatestHistory {
    instance: AssistantInstanceRef,
    config_revision: NonZeroU64,
    expires: Instant,
    token: AssistantSubmitProof,
    generation: Arc<()>,
}

impl LatestHistory {
    fn matches(&self, instance: &AssistantInstanceRef, config_revision: NonZeroU64) -> bool {
        &self.instance == instance && self.config_revision == config_revision
    }

    fn live(&self) -> bool {
        Instant::now() < self.expires
    }
}

impl AssistantConversationConnection {
    pub(crate) fn new(history: AssistantHistoryConnection) -> Self {
        Self {
            history,
            proof: None,
        }
    }

    /// Authority epoch reported by the pinned coordinator during negotiation.
    #[must_use]
    pub fn coordinator_epoch(&self) -> u64 {
        self.history.coordinator_epoch()
    }

    /// Encode the request identity for protected, platform-local storage
    /// before dispatch. The live carrier supplies its own device binding.
    /// This grants no send authority and contains no message text.
    pub fn encode_submit_checkpoint(
        &self,
        expected: &AssistantInstanceRef,
        revision: NonZeroU64,
        intent: &AssistantSubmitIntent,
    ) -> Result<Vec<u8>, PortError> {
        if !self.can_submit()
            || !self.proof.as_ref().is_some_and(|proof| {
                proof.matches(expected, revision) && Arc::ptr_eq(&proof.generation, &intent.proof)
            })
        {
            return Err(PortError::Denied("Assistant conversation changed".into()));
        }
        let source = self.history.channel().receipt_recovery_scope()?;
        intent
            .receipt
            .encode_recovery_checkpoint(expected, revision, source.binding_digest())
    }

    /// Whether this live carrier has an unconsumed newest-page proof.
    #[must_use]
    pub fn can_submit(&self) -> bool {
        self.proof.as_ref().is_some_and(LatestHistory::live)
            && self.history.channel().require_live().is_ok()
    }

    /// Whether this live carrier can stop a running submission.
    #[must_use]
    pub fn can_stop_submit(&self) -> bool {
        let channel = self.history.channel();
        channel.has_feature(ASSISTANT_SUBMIT_CANCEL_FEATURE) && channel.require_live().is_ok()
    }

    /// Read one page. Only the newest page can grant a fresh one-use proof;
    /// the request supersedes any previous proof even when its reply is lost.
    pub async fn history(
        &mut self,
        expected: &AssistantInstanceRef,
        config_revision: NonZeroU64,
        before: Option<&AssistantHistoryCursor>,
        limit: NonZeroU16,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantConversationPage, PortError> {
        let page = self
            .history_with_parts(expected, config_revision, before, limit, cancellation)
            .await?;
        Ok(AssistantConversationPage {
            history: page.history.without_parts(),
            can_submit: page.can_submit,
        })
    }

    /// Like [`Self::history`], with optional cursors for [`Self::history_part`].
    /// The same newest-page rule applies. Read fragments before changing pages.
    pub async fn history_with_parts(
        &mut self,
        expected: &AssistantInstanceRef,
        config_revision: NonZeroU64,
        before: Option<&AssistantHistoryCursor>,
        limit: NonZeroU16,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantConversationPageWithParts, PortError> {
        self.history_with_observations(expected, config_revision, before, limit, cancellation)
            .await
            .map(|observed| observed.page)
    }

    /// The same one-use proof and history page, with original capture times when supported.
    pub async fn history_with_observations(
        &mut self,
        expected: &AssistantInstanceRef,
        config_revision: NonZeroU64,
        before: Option<&AssistantHistoryCursor>,
        limit: NonZeroU16,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantConversationObservation, PortError> {
        let started = Instant::now();
        if before.is_none()
            || self
                .proof
                .as_ref()
                .is_some_and(|proof| !proof.matches(expected, config_revision))
        {
            self.proof = None;
        }
        let result = self
            .history
            .history_with_submit_proof(expected, config_revision, before, limit, cancellation)
            .await;
        let (history, proof) = match result {
            Ok(page) => page,
            Err(error) => {
                self.proof = None;
                return Err(error);
            }
        };
        if let Some(token) = proof {
            self.proof = Some(LatestHistory {
                instance: expected.clone(),
                config_revision,
                expires: started + PROOF_TTL,
                token,
                generation: Arc::new(()),
            });
        }
        Ok(AssistantConversationObservation {
            page: AssistantConversationPageWithParts {
                history: history.page,
                can_submit: self.can_submit(),
            },
            recorded_at: history.recorded_at,
        })
    }

    /// Read only the next text fragment. This never obtains or renews a submit proof.
    pub async fn history_part(
        &self,
        expected: &AssistantInstanceRef,
        config_revision: NonZeroU64,
        cursor: &AssistantHistoryPartCursor,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantHistoryPart, PortError> {
        self.history
            .history_part(expected, config_revision, cursor, cancellation)
            .await
    }

    /// Prepare one reviewed message and its recoverable request identity.
    /// Preparing does not consume the proof or send anything.
    pub fn prepare_submit(
        &self,
        expected: &AssistantInstanceRef,
        config_revision: NonZeroU64,
        text: &str,
    ) -> Result<AssistantSubmitIntent, AssistantSubmissionError> {
        let channel = self.history.channel();
        if channel.require_target(expected).is_err() {
            return Err(AssistantSubmissionError::Unavailable);
        }
        let Some(proof) = self
            .proof
            .as_ref()
            .filter(|proof| proof.matches(expected, config_revision) && proof.live())
        else {
            return Err(AssistantSubmissionError::HistoryRequired);
        };
        let request = AssistantSubmitRequest {
            instance_id: expected.key.instance_id.clone(),
            config_revision,
            proof: proof.token,
            request_id: SessionId::new().as_str().to_owned(),
            text: text.to_owned(),
        };
        request
            .validate()
            .map_err(|_| AssistantSubmissionError::InvalidMessage)?;
        let receipt = AssistantSubmitReceiptHandle::new(
            channel.receipt_source().clone(),
            expected.clone(),
            config_revision,
            request.request_id.clone(),
            ContentDigest::of(request.text.as_bytes()),
        );
        Ok(AssistantSubmitIntent {
            instance: expected.clone(),
            request,
            proof: Arc::clone(&proof.generation),
            receipt,
        })
    }

    /// Attempt the exact prepared message once. A failed or uncorrelated
    /// response yields RefreshRequired while the receipt identity is retained.
    pub async fn submit_prepared(
        &mut self,
        intent: AssistantSubmitIntent,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantSubmitOutcome, AssistantSubmissionError> {
        self.submit_prepared_with_stop(intent, &AssistantSubmitStop::new(), cancellation)
            .await
    }

    /// Like [`Self::submit_prepared`], with a stop that another task can
    /// request. A stop before the write sends nothing and keeps the proof. A
    /// later one is sent once and never ends or repeats the submission itself.
    pub async fn submit_prepared_with_stop(
        &mut self,
        intent: AssistantSubmitIntent,
        stop: &AssistantSubmitStop,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantSubmitOutcome, AssistantSubmissionError> {
        let _settle = SettleStop(stop);
        let channel = self.history.channel();
        if cancellation.is_cancelled() || channel.require_target(&intent.instance).is_err() {
            return Err(AssistantSubmissionError::Unavailable);
        }
        if !self.proof.as_ref().is_some_and(|proof| {
            proof.matches(&intent.instance, intent.request.config_revision)
                && proof.live()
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
            METHOD_ASSISTANT_SUBMIT,
            &intent.request,
            SUBMIT_TIMEOUT,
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
        let result: Result<AssistantSubmitReply, PortError> = loop {
            tokio::select! {
                biased;
                () = intent.receipt.retired() => {
                    return Ok(AssistantSubmitOutcome::RefreshRequired);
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
                return Ok(AssistantSubmitOutcome::RefreshRequired);
            }
        };
        if !intent.receipt.is_recoverable()
            || reply.request_id != intent.request.request_id
            || reply.validate().is_err()
        {
            return Ok(AssistantSubmitOutcome::RefreshRequired);
        }
        if let AssistantSubmitOutcome::Completed {
            user_message,
            assistant_message,
        } = &reply.outcome
            && intent
                .receipt
                .confirm_completion(user_message, assistant_message)
                .is_err()
        {
            return Ok(AssistantSubmitOutcome::RefreshRequired);
        }
        attempt.valid_reply = true;
        if matches!(reply.outcome, AssistantSubmitOutcome::RefreshRequired)
            && !stop_answered
            && stop_sent.load(Ordering::Acquire)
        {
            let stopped = tokio::time::timeout(STOP_REPLY_WAIT, &mut stopping).await;
            stop.settle(stopped.unwrap_or(false));
        }
        Ok(reply.outcome)
    }

    /// Convenience for callers that do not need to retain a recovery handle.
    pub async fn submit(
        &mut self,
        expected: &AssistantInstanceRef,
        config_revision: NonZeroU64,
        text: &str,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantSubmitOutcome, AssistantSubmissionError> {
        let intent = self.prepare_submit(expected, config_revision, text)?;
        self.submit_prepared(intent, cancellation).await
    }
}

/// Wait for the user's stop and send it at most once. True only for a valid
/// reply that confirms it. A failure leaves the submission alone.
async fn stop_submission(
    channel: &crate::AssistantPresentationConnection,
    instance: &AssistantInstanceRef,
    request: AssistantSubmitCancelRequest,
    stop: &AssistantSubmitStop,
    sent: &AtomicBool,
    cancellation: &ConnectCancellation,
) -> bool {
    stop.requested().await;
    if !channel.has_feature(ASSISTANT_SUBMIT_CANCEL_FEATURE) {
        return false;
    }
    sent.store(true, Ordering::Release);
    let reply: Result<AssistantSubmitCancelReply, PortError> = channel
        .call_assistant_with_timeout(
            instance,
            METHOD_ASSISTANT_SUBMIT_CANCEL,
            &request,
            STOP_TIMEOUT,
            cancellation,
        )
        .await;
    reply.is_ok_and(|reply| reply.validate_for(&request).is_ok() && reply.stopped)
}

struct SubmissionAttempt<'a> {
    channel: &'a crate::AssistantPresentationConnection,
    valid_reply: bool,
}

impl Drop for SubmissionAttempt<'_> {
    fn drop(&mut self) {
        if !self.valid_reply {
            self.channel.retire();
        }
    }
}

pub(crate) fn connect_options() -> ConnectOptions {
    let mut options = crate::assistant_history::connect_options();
    options.client_label = "Harwness Assistant conversation".into();
    options.requested_caps = Some(SUBMIT_CAPS);
    options.features = vec![
        ASSISTANT_HISTORY_FEATURE.into(),
        ASSISTANT_SUBMIT_FEATURE.into(),
        ASSISTANT_HISTORY_PART_FEATURE.into(),
        ASSISTANT_HISTORY_OBSERVATION_FEATURE.into(),
        ASSISTANT_SUBMIT_CANCEL_FEATURE.into(),
    ];
    // Only the stop runs beside a submission.
    options.limits.max_in_flight = 2;
    options
}

#[cfg(test)]
mod tests {
    use futures_util::{SinkExt, StreamExt};
    use harw_protocol::RequestEnvelope;
    use harw_protocol::methods::{METHOD_ASSISTANT_HISTORY, METHOD_SESSION_HELLO};
    use harw_protocol::session_wire::{HelloAck, HelloParams, SESSION_WIRE_MINOR};
    use harw_protocol::uia::{
        AssistantHistoryPage as WireHistoryPage, AssistantHistoryRequest, AssistantInstanceId,
        AssistantInstanceKey, AssistantScope, CoordinatorRef,
    };
    use harw_session_ws::codec::{Inbound, decode, encode_response, ok_response};
    use harw_session_ws::{Role, WebSocketStream, WsLimits};
    use harw_types::{ContentDigest, ItemId, NodeId, TenantId};

    use super::*;

    fn selection() -> Result<AssistantInstanceRef, Box<dyn std::error::Error>> {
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

    #[tokio::test]
    async fn submit_consumes_one_exact_proof_and_retires_on_uncorrelated_reply()
    -> Result<(), Box<dyn std::error::Error>> {
        exercise_conversation(true).await
    }

    #[tokio::test]
    async fn legacy_history_and_submit_ack_preserves_truncated_text_without_a_part_request()
    -> Result<(), Box<dyn std::error::Error>> {
        exercise_conversation(false).await
    }

    async fn exercise_conversation(
        acknowledge_parts: bool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let expected = selection()?;
        let selected = expected.clone();
        let revision = NonZeroU64::MIN;
        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let (finish, held) = tokio::sync::oneshot::channel();
        let mut server = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
        let peer = tokio::spawn(async move {
            let limits = WsLimits::default();
            let hello = server
                .next()
                .await
                .ok_or("missing hello")?
                .map_err(|_| "read hello")?;
            let Inbound::Request(hello) = decode(hello, &limits).map_err(|_| "decode hello")?
            else {
                return Err("expected hello");
            };
            let params: HelloParams =
                serde_json::from_value(hello.params).map_err(|_| "hello params")?;
            assert_eq!(hello.method, METHOD_SESSION_HELLO);
            assert_eq!(
                params.features.as_slice(),
                [
                    ASSISTANT_HISTORY_FEATURE,
                    ASSISTANT_SUBMIT_FEATURE,
                    ASSISTANT_HISTORY_PART_FEATURE,
                    ASSISTANT_HISTORY_OBSERVATION_FEATURE,
                    ASSISTANT_SUBMIT_CANCEL_FEATURE,
                ]
            );
            assert_eq!(params.requested_caps, Some(SUBMIT_CAPS));
            let mut ack = HelloAck {
                wire_minor: SESSION_WIRE_MINOR,
                features: vec![ASSISTANT_HISTORY_FEATURE.into()],
                host_epoch: 1,
                granted: ClientCaps::OBSERVE,
            };
            assert!(!crate::assistant_presentation::negotiated(
                &ack,
                &connect_options()
            ));
            ack.features.push(ASSISTANT_SUBMIT_FEATURE.into());
            ack.granted = SUBMIT_CAPS;
            // The original pair is sufficient, but history alone is not.
            assert!(crate::assistant_presentation::negotiated(
                &ack,
                &connect_options()
            ));
            if acknowledge_parts {
                ack.features.push(ASSISTANT_HISTORY_PART_FEATURE.into());
                assert!(crate::assistant_presentation::negotiated(
                    &ack,
                    &connect_options()
                ));
            }
            let reply = ok_response(hello.id, serde_json::to_value(ack).map_err(|_| "ack")?);
            server
                .send(encode_response(&reply).map_err(|_| "encode hello ack")?)
                .await
                .map_err(|_| "send hello ack")?;

            for attempt in 0..3 {
                let raw = server
                    .next()
                    .await
                    .ok_or("no history request")?
                    .map_err(|_| "read request")?;
                let Inbound::Request(request) =
                    decode(raw, &limits).map_err(|_| "decode request")?
                else {
                    return Err("expected history request");
                };
                assert_eq!(request.method, METHOD_ASSISTANT_HISTORY);
                let query: AssistantHistoryRequest =
                    serde_json::from_value(request.params).map_err(|_| "history params")?;
                assert!(query.before.is_none());
                assert_eq!(query.config_revision, revision);
                let proof = AssistantSubmitProof::from_opaque_digest(ContentDigest::of(&[attempt]));
                let page = WireHistoryPage {
                    instance: selected.clone(),
                    config_revision: revision,
                    messages: vec![crate::AssistantHistoryMessage {
                        id: ItemId::from_str("reply"),
                        role: crate::AssistantHistoryRole::Assistant,
                        text: "a".repeat(harw_protocol::uia::MAX_ASSISTANT_HISTORY_TEXT_BYTES),
                        truncated: true,
                    }],
                    next: None,
                    submit_proof: Some(proof),
                };
                let reply =
                    ok_response(request.id, serde_json::to_value(page).map_err(|_| "page")?);
                server
                    .send(encode_response(&reply).map_err(|_| "response")?)
                    .await
                    .map_err(|_| "send history page")?;

                // A legacy peer must see submit immediately after the truncated page.
                if acknowledge_parts && attempt == 0 {
                    let raw = server
                        .next()
                        .await
                        .ok_or("missing part")?
                        .map_err(|_| "read part")?;
                    let Inbound::Request(request) =
                        decode(raw, &limits).map_err(|_| "decode part")?
                    else {
                        return Err("expected history part request");
                    };
                    assert_eq!(
                        request.method,
                        harw_protocol::methods::METHOD_ASSISTANT_HISTORY_PART
                    );
                    let part: harw_protocol::uia::AssistantHistoryPartRequest =
                        serde_json::from_value(request.params).map_err(|_| "part params")?;
                    let result = harw_protocol::uia::AssistantHistoryPart {
                        instance: selected.clone(),
                        config_revision: revision,
                        item_id: part.item_id,
                        role: part.role,
                        offset: part.offset,
                        text: "tail".into(),
                        has_more: false,
                    };
                    let reply = ok_response(
                        request.id,
                        serde_json::to_value(result).map_err(|_| "part")?,
                    );
                    server
                        .send(encode_response(&reply).map_err(|_| "response")?)
                        .await
                        .map_err(|_| "send part")?;
                }

                let raw = server
                    .next()
                    .await
                    .ok_or("no submit request")?
                    .map_err(|_| "read request")?;
                let Inbound::Request(request) =
                    decode(raw, &limits).map_err(|_| "decode request")?
                else {
                    return Err("expected submit request");
                };
                assert_eq!(request.method, METHOD_ASSISTANT_SUBMIT);
                let submit: AssistantSubmitRequest =
                    serde_json::from_value(request.params).map_err(|_| "submit params")?;
                assert!(submit.proof == proof);
                assert_eq!(submit.config_revision, revision);
                assert_eq!(submit.instance_id.as_str(), "assistant-1");
                assert_eq!(submit.text, "Hello");
                let outcome = if attempt == 1 {
                    AssistantSubmitOutcome::RefreshRequired
                } else {
                    AssistantSubmitOutcome::Completed {
                        user_message: ItemId::from_str("message-user"),
                        assistant_message: ItemId::from_str("message-assistant"),
                    }
                };
                let reply = AssistantSubmitReply {
                    request_id: if attempt == 2 {
                        "another-request".to_owned()
                    } else {
                        submit.request_id
                    },
                    outcome,
                };
                let reply = ok_response(
                    request.id,
                    serde_json::to_value(reply).map_err(|_| "reply")?,
                );
                server
                    .send(encode_response(&reply).map_err(|_| "response")?)
                    .await
                    .map_err(|_| "send submit reply")?;
            }
            held.await.map_err(|_| "client fixture ended")?;
            Ok::<_, &'static str>(())
        });

        let ws = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
        let node = expected.coordinator.node.clone();
        let options = connect_options();
        let remote = crate::conn::start(ws, &options, Some(node.clone()), false).await?;
        assert!(crate::assistant_presentation::negotiated_connection(
            &remote, &options
        ));
        let channel = crate::AssistantPresentationConnection::new(
            remote,
            node,
            [2; 32],
            crate::assistant_submit_receipt::AssistantReceiptSource::fixture(),
        );
        assert!(channel.has_feature(ASSISTANT_HISTORY_FEATURE));
        assert!(channel.has_feature(ASSISTANT_SUBMIT_FEATURE));
        assert_eq!(
            channel.has_feature(ASSISTANT_HISTORY_PART_FEATURE),
            acknowledge_parts
        );
        let mut conversation =
            AssistantConversationConnection::new(AssistantHistoryConnection::new(channel));
        let cancellation = ConnectCancellation::new();
        assert!(matches!(
            conversation
                .submit(&expected, revision, "Hello", &cancellation)
                .await,
            Err(AssistantSubmissionError::HistoryRequired)
        ));
        let page: crate::AssistantConversationPageWithParts = conversation
            .history_with_parts(&expected, revision, None, NonZeroU16::MIN, &cancellation)
            .await?;
        assert!(page.can_submit);
        let [message] = page.history.messages.as_slice() else {
            return Err("expected one history message".into());
        };
        assert_eq!(message.id.as_str(), "reply");
        assert_eq!(message.role, crate::AssistantHistoryRole::Assistant);
        assert!(message.truncated && page.history.next.is_none());
        assert_eq!(
            message.text.len(),
            harw_protocol::uia::MAX_ASSISTANT_HISTORY_TEXT_BYTES
        );
        assert!(message.text.bytes().all(|byte| byte == b'a'));
        assert!(matches!(
            conversation
                .submit(&expected, revision, "", &cancellation)
                .await,
            Err(AssistantSubmissionError::InvalidMessage)
        ));
        assert!(conversation.can_submit());
        let intent = conversation.prepare_submit(&expected, revision, "Hello")?;
        let expires = conversation.proof.as_ref().ok_or("missing proof")?.expires;
        if acknowledge_parts {
            let [Some(cursor)] = page.history.continuations.as_slice() else {
                return Err("missing conversation continuation".into());
            };
            let part = conversation
                .history_part(&expected, revision, cursor, &cancellation)
                .await?;
            assert_eq!(part.message.text, "tail");
            assert!(!part.message.truncated && part.next.is_none());
        } else {
            assert!(matches!(page.history.continuations.as_slice(), [None]));
        }
        assert_eq!(
            conversation.proof.as_ref().ok_or("lost proof")?.expires,
            expires
        );
        // The prepared intent must still match the exact original generation.
        let receipt = intent.receipt_handle();
        let request_id = intent.request.request_id.clone();
        assert!(!receipt.has_owner_work_reference());
        assert!(receipt.export_owner_work_reference().is_err());
        assert!(matches!(
            conversation.submit_prepared(intent, &cancellation).await?,
            AssistantSubmitOutcome::Completed { .. }
        ));
        let reference = receipt.export_owner_work_reference()?;
        assert!(receipt.has_owner_work_reference());
        assert!(reference.instance == expected);
        assert_eq!(reference.config_revision, revision);
        assert_eq!(reference.client_request_id.as_str(), request_id);
        assert_eq!(reference.user_message.as_str(), "message-user");
        assert_eq!(reference.assistant_message.as_str(), "message-assistant");
        assert_eq!(reference.text_digest, ContentDigest::of(b"Hello"));
        receipt.purge();
        assert!(receipt.export_owner_work_reference().is_err());
        assert!(!conversation.can_submit());
        assert!(matches!(
            conversation
                .submit(&expected, revision, "Hello", &cancellation)
                .await,
            Err(AssistantSubmissionError::HistoryRequired)
        ));
        let AssistantConversationPage {
            history,
            can_submit,
        } = conversation
            .history(&expected, revision, None, NonZeroU16::MIN, &cancellation)
            .await?;
        assert!(can_submit);
        assert!(matches!(history.messages.as_slice(), [message] if message.truncated));
        let intent = conversation.prepare_submit(&expected, revision, "Hello")?;
        let receipt = intent.receipt_handle();
        assert!(matches!(
            conversation.submit_prepared(intent, &cancellation).await?,
            AssistantSubmitOutcome::RefreshRequired
        ));
        assert!(!receipt.has_owner_work_reference());
        assert!(!conversation.can_submit());
        assert!(matches!(
            conversation
                .submit(&expected, revision, "Hello", &cancellation)
                .await,
            Err(AssistantSubmissionError::HistoryRequired)
        ));
        let page = conversation
            .history(&expected, revision, None, NonZeroU16::MIN, &cancellation)
            .await?;
        assert!(page.can_submit);
        let intent = conversation.prepare_submit(&expected, revision, "Hello")?;
        let receipt = intent.receipt_handle();
        assert!(matches!(
            conversation.submit_prepared(intent, &cancellation).await?,
            AssistantSubmitOutcome::RefreshRequired
        ));
        assert!(receipt.export_owner_work_reference().is_err());
        assert!(!conversation.can_submit());
        assert!(
            conversation
                .history(&expected, revision, None, NonZeroU16::MIN, &cancellation)
                .await
                .is_err()
        );
        finish.send(()).map_err(|_| "server fixture ended")?;
        peer.await??;
        Ok(())
    }

    #[test]
    fn stop_extends_every_known_acknowledgement_only_at_its_end() -> TestResult {
        use crate::assistant_presentation::negotiated;

        let options = connect_options();
        assert_eq!(options.limits.max_in_flight, 2);
        let [base @ .., last] = options.features.as_slice() else {
            return Err("missing conversation offer".into());
        };
        assert_eq!(last, ASSISTANT_SUBMIT_CANCEL_FEATURE);
        let ack = |features: Vec<String>| HelloAck {
            wire_minor: SESSION_WIRE_MINOR,
            features,
            host_epoch: 1,
            granted: SUBMIT_CAPS,
        };
        for known in 2..=4 {
            let mut features = base[..known].to_vec();
            assert!(negotiated(&ack(features.clone()), &options));
            features.push(ASSISTANT_SUBMIT_CANCEL_FEATURE.into());
            assert!(negotiated(&ack(features.clone()), &options));
            features.push(ASSISTANT_SUBMIT_CANCEL_FEATURE.into());
            assert!(!negotiated(&ack(features), &options));
        }
        for wrong in [
            vec![ASSISTANT_HISTORY_FEATURE, ASSISTANT_SUBMIT_CANCEL_FEATURE],
            vec![
                ASSISTANT_HISTORY_FEATURE,
                ASSISTANT_SUBMIT_CANCEL_FEATURE,
                ASSISTANT_SUBMIT_FEATURE,
            ],
            vec![
                ASSISTANT_HISTORY_FEATURE,
                ASSISTANT_SUBMIT_FEATURE,
                ASSISTANT_SUBMIT_CANCEL_FEATURE,
                ASSISTANT_HISTORY_PART_FEATURE,
            ],
        ] {
            let wrong = wrong.into_iter().map(str::to_owned).collect();
            assert!(!negotiated(&ack(wrong), &options));
        }

        let mut without = options.clone();
        without.features.pop();
        assert!(negotiated(&ack(without.features.clone()), &without));
        assert!(!negotiated(&ack(options.features.clone()), &without));
        Ok(())
    }

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
    type Peer = WebSocketStream<tokio::io::DuplexStream>;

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

    async fn answer_history(server: &mut Peer) -> TestResult {
        let request = receive(server, METHOD_ASSISTANT_HISTORY).await?;
        let page = WireHistoryPage {
            instance: selection()?,
            config_revision: NonZeroU64::MIN,
            messages: Vec::new(),
            next: None,
            submit_proof: Some(AssistantSubmitProof::from_opaque_digest(ContentDigest::of(
                b"proof",
            ))),
        };
        answer(server, request.id, page).await
    }

    /// A negotiated conversation with a reviewed newest page, and its peer.
    async fn reviewed(
        acknowledge_stop: bool,
    ) -> TestResult<(AssistantConversationConnection, Peer)> {
        let expected = selection()?;
        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let mut server = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
        let ws = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
        let node = expected.coordinator.node.clone();
        let options = connect_options();
        let greet = async {
            let hello = receive(&mut server, METHOD_SESSION_HELLO).await?;
            let mut features = vec![
                ASSISTANT_HISTORY_FEATURE.to_owned(),
                ASSISTANT_SUBMIT_FEATURE.to_owned(),
            ];
            if acknowledge_stop {
                features.push(ASSISTANT_SUBMIT_CANCEL_FEATURE.to_owned());
            }
            let ack = HelloAck {
                wire_minor: SESSION_WIRE_MINOR,
                features,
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
        let channel = crate::AssistantPresentationConnection::new(
            remote,
            node,
            [2; 32],
            crate::assistant_submit_receipt::AssistantReceiptSource::fixture(),
        );
        let mut conversation =
            AssistantConversationConnection::new(AssistantHistoryConnection::new(channel));
        assert_eq!(conversation.can_stop_submit(), acknowledge_stop);
        review(&mut conversation, &mut server).await?;
        Ok((conversation, server))
    }

    async fn review(
        conversation: &mut AssistantConversationConnection,
        server: &mut Peer,
    ) -> TestResult {
        let expected = selection()?;
        let cancellation = ConnectCancellation::new();
        let (page, answered) = tokio::join!(
            conversation.history(
                &expected,
                NonZeroU64::MIN,
                None,
                NonZeroU16::MIN,
                &cancellation
            ),
            answer_history(server)
        );
        answered?;
        assert!(page?.can_submit);
        Ok(())
    }

    async fn answer_submit(
        server: &mut Peer,
        request: RequestEnvelope,
        completed: bool,
    ) -> TestResult {
        let submit: AssistantSubmitRequest = serde_json::from_value(request.params)?;
        let outcome = if completed {
            AssistantSubmitOutcome::Completed {
                user_message: ItemId::from_str("message-user"),
                assistant_message: ItemId::from_str("message-assistant"),
            }
        } else {
            AssistantSubmitOutcome::RefreshRequired
        };
        let reply = AssistantSubmitReply {
            request_id: submit.request_id,
            outcome,
        };
        answer(server, request.id, reply).await
    }

    #[tokio::test]
    async fn stop_before_the_write_sends_nothing_and_keeps_the_proof() -> TestResult {
        let (mut conversation, mut server) = reviewed(true).await?;
        let expected = selection()?;
        let cancellation = ConnectCancellation::new();
        let intent = conversation.prepare_submit(&expected, NonZeroU64::MIN, "Hello")?;
        let receipt = intent.receipt_handle();
        let stop = AssistantSubmitStop::new();
        stop.request();
        stop.request();
        assert!(matches!(
            conversation
                .submit_prepared_with_stop(intent, &stop, &cancellation)
                .await,
            Err(AssistantSubmissionError::Unavailable)
        ));
        assert!(stop.outcome().await);
        assert!(!receipt.is_recoverable());
        assert!(conversation.can_submit());

        // The next frame on the wire is the next submission.
        let intent = conversation.prepare_submit(&expected, NonZeroU64::MIN, "Hello")?;
        let (outcome, answered) =
            tokio::join!(conversation.submit_prepared(intent, &cancellation), async {
                let request = receive(&mut server, METHOD_ASSISTANT_SUBMIT).await?;
                answer_submit(&mut server, request, true).await
            });
        answered?;
        assert!(matches!(outcome?, AssistantSubmitOutcome::Completed { .. }));
        Ok(())
    }

    #[tokio::test]
    async fn exact_stop_follows_its_submission_in_either_reply_order() -> TestResult {
        for stop_first in [true, false] {
            let (mut conversation, mut server) = reviewed(true).await?;
            let cancellation = ConnectCancellation::new();
            let intent = conversation.prepare_submit(&selection()?, NonZeroU64::MIN, "Hello")?;
            let stop = AssistantSubmitStop::new();
            let (outcome, stopped, answered) = tokio::join!(
                conversation.submit_prepared_with_stop(intent, &stop, &cancellation),
                stop.outcome(),
                async {
                    let submit = receive(&mut server, METHOD_ASSISTANT_SUBMIT).await?;
                    stop.request();
                    let cancel = receive(&mut server, METHOD_ASSISTANT_SUBMIT_CANCEL).await?;
                    let exact: AssistantSubmitCancelRequest =
                        serde_json::from_value(cancel.params)?;
                    let sent: AssistantSubmitRequest =
                        serde_json::from_value(submit.params.clone())?;
                    assert_eq!(exact.request_id, sent.request_id);
                    assert_eq!(exact.config_revision, sent.config_revision);
                    assert!(exact.instance_id == sent.instance_id);
                    let reply = AssistantSubmitCancelReply {
                        request_id: exact.request_id,
                        stopped: true,
                    };
                    if stop_first {
                        answer(&mut server, cancel.id, reply).await?;
                        answer_submit(&mut server, submit, false).await
                    } else {
                        answer_submit(&mut server, submit, false).await?;
                        answer(&mut server, cancel.id, reply).await
                    }
                }
            );
            answered?;
            assert!(matches!(outcome?, AssistantSubmitOutcome::RefreshRequired));
            assert!(stopped);
            // The carrier stays usable for the next message.
            review(&mut conversation, &mut server).await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn refused_stop_leaves_the_submission_running() -> TestResult {
        let (mut conversation, mut server) = reviewed(true).await?;
        let cancellation = ConnectCancellation::new();
        let intent = conversation.prepare_submit(&selection()?, NonZeroU64::MIN, "Hello")?;
        let stop = AssistantSubmitStop::new();
        let (outcome, answered) = tokio::join!(
            conversation.submit_prepared_with_stop(intent, &stop, &cancellation),
            async {
                let submit = receive(&mut server, METHOD_ASSISTANT_SUBMIT).await?;
                stop.request();
                let cancel = receive(&mut server, METHOD_ASSISTANT_SUBMIT_CANCEL).await?;
                let busy = harw_session_ws::codec::error_response(
                    cancel.id,
                    harw_protocol::session_wire::error_codes::BUSY,
                    "busy",
                );
                server.send(encode_response(&busy)?).await?;
                assert!(!stop.outcome().await);
                answer_submit(&mut server, submit, true).await
            }
        );
        answered?;
        assert!(matches!(outcome?, AssistantSubmitOutcome::Completed { .. }));
        assert!(!stop.outcome().await);
        Ok(())
    }

    #[tokio::test]
    async fn completed_reply_outruns_a_stop() -> TestResult {
        let (mut conversation, mut server) = reviewed(true).await?;
        let cancellation = ConnectCancellation::new();
        let intent = conversation.prepare_submit(&selection()?, NonZeroU64::MIN, "Hello")?;
        let stop = AssistantSubmitStop::new();
        let (outcome, answered) = tokio::join!(
            conversation.submit_prepared_with_stop(intent, &stop, &cancellation),
            async {
                let submit = receive(&mut server, METHOD_ASSISTANT_SUBMIT).await?;
                stop.request();
                let _ = receive(&mut server, METHOD_ASSISTANT_SUBMIT_CANCEL).await?;
                answer_submit(&mut server, submit, true).await
            }
        );
        answered?;
        assert!(matches!(outcome?, AssistantSubmitOutcome::Completed { .. }));
        assert!(!stop.outcome().await);
        Ok(())
    }

    #[tokio::test]
    async fn older_server_never_receives_a_stop() -> TestResult {
        let (mut conversation, mut server) = reviewed(false).await?;
        let cancellation = ConnectCancellation::new();
        let intent = conversation.prepare_submit(&selection()?, NonZeroU64::MIN, "Hello")?;
        let stop = AssistantSubmitStop::new();
        let (outcome, answered) = tokio::join!(
            conversation.submit_prepared_with_stop(intent, &stop, &cancellation),
            async {
                let submit = receive(&mut server, METHOD_ASSISTANT_SUBMIT).await?;
                stop.request();
                assert!(!stop.outcome().await);
                answer_submit(&mut server, submit, true).await
            }
        );
        answered?;
        assert!(matches!(outcome?, AssistantSubmitOutcome::Completed { .. }));
        // The next frame is the history read, not a late stop.
        review(&mut conversation, &mut server).await
    }

    #[tokio::test]
    async fn dropped_submission_settles_its_stop() -> TestResult {
        let (mut conversation, mut server) = reviewed(true).await?;
        let cancellation = ConnectCancellation::new();
        let intent = conversation.prepare_submit(&selection()?, NonZeroU64::MIN, "Hello")?;
        let stop = AssistantSubmitStop::new();
        tokio::select! {
            _ = conversation.submit_prepared_with_stop(intent, &stop, &cancellation) => {
                return Err("submit must stay pending".into());
            }
            request = receive(&mut server, METHOD_ASSISTANT_SUBMIT) => { request?; }
        }
        assert!(!stop.outcome().await);
        assert!(!conversation.can_stop_submit());
        Ok(())
    }
}

#[cfg(test)]
mod drop_ack;
