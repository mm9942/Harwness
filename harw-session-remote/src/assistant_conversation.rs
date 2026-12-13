//! Explicitly admitted, one-shot submission on the selected history carrier.

use std::num::{NonZeroU16, NonZeroU64};
use std::time::Duration;

use harw_protocol::PortError;
use harw_protocol::channel::{ASSISTANT_HISTORY_FEATURE, ASSISTANT_SUBMIT_FEATURE};
use harw_protocol::methods::METHOD_ASSISTANT_SUBMIT;
use harw_protocol::session_wire::ClientCaps;
use harw_protocol::uia::{
    AssistantInstanceRef, AssistantSubmitProof, AssistantSubmitReply, AssistantSubmitRequest,
};
use harw_types::SessionId;
use tokio::time::Instant;

use crate::{
    AssistantHistoryConnection, AssistantHistoryCursor, AssistantHistoryPage, ConnectCancellation,
    ConnectOptions,
};

pub use harw_protocol::uia::{AssistantSubmitOutcome, MAX_ASSISTANT_SUBMIT_TEXT_BYTES};

const PROOF_TTL: Duration = Duration::from_secs(5 * 60);
const SUBMIT_TIMEOUT: Duration = Duration::from_secs(4 * 60);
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
        Self { history, proof: None }
    }

    /// Authority epoch reported by the pinned coordinator during negotiation.
    #[must_use]
    pub fn coordinator_epoch(&self) -> u64 {
        self.history.coordinator_epoch()
    }

    /// Whether this live carrier has an unconsumed newest-page proof.
    #[must_use]
    pub fn can_submit(&self) -> bool {
        self.proof.as_ref().is_some_and(LatestHistory::live)
            && self.history.channel().require_live().is_ok()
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
        let started = Instant::now();
        if before.is_none() || self.proof.as_ref().is_some_and(|proof| !proof.matches(expected, config_revision)) {
            self.proof = None;
        }
        let result = self.history.history_with_submit_proof(
            expected, config_revision, before, limit, cancellation,
        ).await;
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
            });
        }
        Ok(AssistantConversationPage { history, can_submit: self.can_submit() })
    }

    /// Attempt exactly one explicit send. After dispatch, a failed or
    /// uncorrelated response yields RefreshRequired. Read the newest history
    /// before making a new submission, reopening this exact route if it closed.
    pub async fn submit(
        &mut self,
        expected: &AssistantInstanceRef,
        config_revision: NonZeroU64,
        text: &str,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantSubmitOutcome, AssistantSubmissionError> {
        if cancellation.is_cancelled() || self.history.channel().require_target(expected).is_err() {
            self.proof = None;
            return Err(AssistantSubmissionError::Unavailable);
        }
        let Some(proof) = self.proof.as_ref().filter(|proof| {
            proof.matches(expected, config_revision) && proof.live()
        }) else {
            self.proof = None;
            return Err(AssistantSubmissionError::HistoryRequired);
        };
        let request = AssistantSubmitRequest {
            instance_id: expected.key.instance_id.clone(),
            config_revision,
            proof: proof.token,
            request_id: SessionId::new().as_str().to_owned(),
            text: text.to_owned(),
        };
        request.validate().map_err(|_| AssistantSubmissionError::InvalidMessage)?;
        self.proof = None;

        let channel = self.history.channel();
        let mut attempt = SubmissionAttempt { channel, valid_reply: false };
        let result: Result<AssistantSubmitReply, PortError> = channel.call_assistant_with_timeout(
            expected, METHOD_ASSISTANT_SUBMIT, &request, SUBMIT_TIMEOUT, cancellation,
        ).await;
        let Ok(reply) = result else {
            return Ok(AssistantSubmitOutcome::RefreshRequired);
        };
        if reply.request_id != request.request_id || reply.validate().is_err() {
            return Ok(AssistantSubmitOutcome::RefreshRequired);
        }
        attempt.valid_reply = true;
        Ok(reply.outcome)
    }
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
    options.features = vec![ASSISTANT_HISTORY_FEATURE.into(), ASSISTANT_SUBMIT_FEATURE.into()];
    options
}

#[cfg(test)]
mod tests {
    use futures_util::{SinkExt, StreamExt};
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
        -> Result<(), Box<dyn std::error::Error>>
    {
        let expected = selection()?;
        let selected = expected.clone();
        let revision = NonZeroU64::MIN;
        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let (finish, held) = tokio::sync::oneshot::channel();
        let mut server = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
        let peer = tokio::spawn(async move {
            let limits = WsLimits::default();
            let hello = server.next().await.ok_or("missing hello")?.map_err(|_| "read hello")?;
            let Inbound::Request(hello) = decode(hello, &limits).map_err(|_| "decode hello")? else {
                return Err("expected hello");
            };
            let params: HelloParams = serde_json::from_value(hello.params).map_err(|_| "hello params")?;
            assert_eq!(hello.method, METHOD_SESSION_HELLO);
            assert_eq!(params.features.as_slice(), [ASSISTANT_HISTORY_FEATURE, ASSISTANT_SUBMIT_FEATURE]);
            assert_eq!(params.requested_caps, Some(SUBMIT_CAPS));
            let mut ack = HelloAck {
                wire_minor: SESSION_WIRE_MINOR,
                features: vec![ASSISTANT_HISTORY_FEATURE.into()],
                host_epoch: 1,
                granted: ClientCaps::OBSERVE,
            };
            assert!(!crate::assistant_presentation::negotiated(&ack, &connect_options()));
            ack.features.push(ASSISTANT_SUBMIT_FEATURE.into());
            ack.granted = SUBMIT_CAPS;
            assert!(crate::assistant_presentation::negotiated(&ack, &connect_options()));
            let reply = ok_response(hello.id, serde_json::to_value(ack).map_err(|_| "ack")?);
            server.send(encode_response(&reply).map_err(|_| "encode hello ack")?)
                .await.map_err(|_| "send hello ack")?;

            for attempt in 0..3 {
                let raw = server.next().await.ok_or("no history request")?.map_err(|_| "read request")?;
                let Inbound::Request(request) = decode(raw, &limits).map_err(|_| "decode request")? else {
                    return Err("expected history request");
                };
                assert_eq!(request.method, METHOD_ASSISTANT_HISTORY);
                let query: AssistantHistoryRequest = serde_json::from_value(request.params)
                    .map_err(|_| "history params")?;
                assert!(query.before.is_none());
                assert_eq!(query.config_revision, revision);
                let proof = AssistantSubmitProof::from_opaque_digest(ContentDigest::of(&[attempt]));
                let page = WireHistoryPage {
                    instance: selected.clone(),
                    config_revision: revision,
                    messages: Vec::new(),
                    next: None,
                    submit_proof: Some(proof),
                };
                let reply = ok_response(request.id, serde_json::to_value(page).map_err(|_| "page")?);
                server.send(encode_response(&reply).map_err(|_| "response")?)
                    .await.map_err(|_| "send history page")?;

                let raw = server.next().await.ok_or("no submit request")?.map_err(|_| "read request")?;
                let Inbound::Request(request) = decode(raw, &limits).map_err(|_| "decode request")? else {
                    return Err("expected submit request");
                };
                assert_eq!(request.method, METHOD_ASSISTANT_SUBMIT);
                let submit: AssistantSubmitRequest = serde_json::from_value(request.params)
                    .map_err(|_| "submit params")?;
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
                    request_id: if attempt == 2 { "another-request".to_owned() } else { submit.request_id },
                    outcome,
                };
                let reply = ok_response(request.id, serde_json::to_value(reply).map_err(|_| "reply")?);
                server.send(encode_response(&reply).map_err(|_| "response")?)
                    .await.map_err(|_| "send submit reply")?;
            }
            held.await.map_err(|_| "client fixture ended")?;
            Ok::<_, &'static str>(())
        });

        let ws = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
        let node = expected.coordinator.node.clone();
        let remote = crate::conn::start(ws, &connect_options(), Some(node.clone()), false).await?;
        let channel = crate::AssistantPresentationConnection::new(remote, node, [2; 32]);
        let mut conversation = AssistantConversationConnection::new(AssistantHistoryConnection::new(channel));
        let cancellation = ConnectCancellation::new();
        assert!(matches!(
            conversation.submit(&expected, revision, "Hello", &cancellation).await,
            Err(AssistantSubmissionError::HistoryRequired)
        ));
        let page = conversation.history(&expected, revision, None, NonZeroU16::MIN, &cancellation).await?;
        assert!(page.can_submit);
        assert!(matches!(
            conversation.submit(&expected, revision, "", &cancellation).await,
            Err(AssistantSubmissionError::InvalidMessage)
        ));
        assert!(conversation.can_submit());
        assert!(matches!(
            conversation.submit(&expected, revision, "Hello", &cancellation).await?,
            AssistantSubmitOutcome::Completed { .. }
        ));
        assert!(!conversation.can_submit());
        assert!(matches!(
            conversation.submit(&expected, revision, "Hello", &cancellation).await,
            Err(AssistantSubmissionError::HistoryRequired)
        ));
        let page = conversation.history(&expected, revision, None, NonZeroU16::MIN, &cancellation).await?;
        assert!(page.can_submit);
        assert!(matches!(
            conversation.submit(&expected, revision, "Hello", &cancellation).await?,
            AssistantSubmitOutcome::RefreshRequired
        ));
        assert!(!conversation.can_submit());
        assert!(matches!(
            conversation.submit(&expected, revision, "Hello", &cancellation).await,
            Err(AssistantSubmissionError::HistoryRequired)
        ));
        let page = conversation.history(&expected, revision, None, NonZeroU16::MIN, &cancellation).await?;
        assert!(page.can_submit);
        assert!(matches!(
            conversation.submit(&expected, revision, "Hello", &cancellation).await?,
            AssistantSubmitOutcome::RefreshRequired
        ));
        assert!(!conversation.can_submit());
        assert!(conversation.history(&expected, revision, None, NonZeroU16::MIN, &cancellation).await.is_err());
        finish.send(()).map_err(|_| "server fixture ended")?;
        peer.await??;
        Ok(())
    }
}
