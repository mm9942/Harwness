//! Bounded read-only history of one selected personal Assistant.

use std::num::{NonZeroU16, NonZeroU64};
use std::sync::Arc;

use harw_protocol::PortError;
use harw_protocol::channel::ASSISTANT_HISTORY_FEATURE;
use harw_protocol::methods::METHOD_ASSISTANT_HISTORY;
use harw_protocol::uia::{
    AssistantHistoryPage as WireHistoryPage, AssistantHistoryRequest, AssistantHistoryToken,
    AssistantInstanceRef, AssistantSubmitProof, MAX_ASSISTANT_HISTORY_MESSAGE_BYTES,
};

use crate::{
    AssistantPresentationConnection, ConnectCancellation, ConnectOptions,
    assistant_presentation,
};

pub use harw_protocol::uia::{AssistantHistoryMessage, AssistantHistoryRole};

/// One verified Assistant connection with only the history feature negotiated.
pub struct AssistantHistoryConnection {
    channel: AssistantPresentationConnection,
    visit: Arc<()>,
}

/// Client-only proof that this token came from a page on this exact visit,
/// for the same selected instance and presentation configuration revision.
pub struct AssistantHistoryCursor {
    visit: Arc<()>,
    instance: AssistantInstanceRef,
    config_revision: NonZeroU64,
    token: AssistantHistoryToken,
}

/// One chronological page of visible text from the selected conversation.
pub struct AssistantHistoryPage {
    pub messages: Vec<AssistantHistoryMessage>,
    pub next: Option<AssistantHistoryCursor>,
}

impl AssistantHistoryConnection {
    pub(crate) fn new(channel: AssistantPresentationConnection) -> Self {
        Self { channel, visit: Arc::new(()) }
    }

    /// Authority epoch reported by the pinned coordinator during negotiation.
    #[must_use]
    pub fn coordinator_epoch(&self) -> u64 {
        self.channel.coordinator_epoch()
    }

    pub(crate) fn channel(&self) -> &AssistantPresentationConnection {
        &self.channel
    }

    /// Read the newest page or continue backwards on the same connection.
    /// The coordinator resolves the visible conversation from its current grant.
    pub async fn history(
        &self,
        expected: &AssistantInstanceRef,
        config_revision: NonZeroU64,
        before: Option<&AssistantHistoryCursor>,
        limit: NonZeroU16,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantHistoryPage, PortError> {
        let (page, proof) = self.history_with_submit_proof(
            expected, config_revision, before, limit, cancellation,
        ).await?;
        if proof.is_some() {
            return Err(PortError::Protocol("submit proof on read-only Assistant history".into()));
        }
        Ok(page)
    }

    pub(crate) async fn history_with_submit_proof(
        &self,
        expected: &AssistantInstanceRef,
        config_revision: NonZeroU64,
        before: Option<&AssistantHistoryCursor>,
        limit: NonZeroU16,
        cancellation: &ConnectCancellation,
    ) -> Result<(AssistantHistoryPage, Option<AssistantSubmitProof>), PortError> {
        if before.is_some_and(|cursor| {
            !Arc::ptr_eq(&self.visit, &cursor.visit)
                || &cursor.instance != expected
                || cursor.config_revision != config_revision
        }) {
            return Err(PortError::Denied("Assistant history cursor changed scope".into()));
        }
        let query = AssistantHistoryRequest {
            instance_id: expected.key.instance_id.clone(),
            config_revision,
            before: before.map(|cursor| cursor.token),
            limit,
        };
        query.validate().map_err(|_| PortError::Protocol("invalid Assistant history limit".into()))?;
        let page: WireHistoryPage = self.channel.call_assistant(
            expected,
            METHOD_ASSISTANT_HISTORY,
            &query,
            cancellation,
        ).await?;
        validate_page(expected, &query, &page)?;
        self.channel.require_live()?;
        if cancellation.is_cancelled() {
            return Err(PortError::Transport("Assistant history cancelled".into()));
        }
        if before.is_some() && page.submit_proof.is_some() {
            return Err(PortError::Protocol("submit proof on older Assistant history".into()));
        }
        Ok((
            AssistantHistoryPage {
                messages: page.messages,
                next: page.next.map(|token| AssistantHistoryCursor {
                    visit: Arc::clone(&self.visit),
                    instance: expected.clone(),
                    config_revision,
                    token,
                }),
            },
            page.submit_proof,
        ))
    }
}

pub(crate) fn connect_options() -> ConnectOptions {
    assistant_presentation::read_connect_options(
        "Harwness Assistant history",
        ASSISTANT_HISTORY_FEATURE,
        MAX_ASSISTANT_HISTORY_MESSAGE_BYTES,
    )
}

fn validate_page(
    expected: &AssistantInstanceRef,
    request: &AssistantHistoryRequest,
    page: &WireHistoryPage,
) -> Result<(), PortError> {
    if &page.instance != expected
        || page.config_revision != request.config_revision
        || page.messages.len() > usize::from(request.limit.get())
        || (page.next.is_some() && page.next == request.before)
        || page.validate().is_err()
    {
        return Err(PortError::Protocol("invalid Assistant history page".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use futures_util::{SinkExt, StreamExt};
    use harw_protocol::session_wire::{ClientCaps, HelloAck, HelloParams, SESSION_WIRE_MINOR};
    use harw_protocol::uia::{
        AssistantInstanceId, AssistantInstanceKey, AssistantScope, CoordinatorRef,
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
    async fn history_pagination_uses_only_the_current_visit_and_exact_configuration()
        -> Result<(), Box<dyn std::error::Error>>
    {
        let expected = selection()?;
        let instance = expected.clone();
        let revision = NonZeroU64::MIN;
        let token = AssistantHistoryToken::from_opaque_digest(ContentDigest::of(b"opaque"));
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
            assert_eq!(hello.method, harw_protocol::methods::METHOD_SESSION_HELLO);
            assert_eq!(params.features.as_slice(), [ASSISTANT_HISTORY_FEATURE]);
            assert_eq!(params.requested_caps, Some(ClientCaps::OBSERVE));
            let ack = HelloAck {
                wire_minor: SESSION_WIRE_MINOR,
                features: vec![ASSISTANT_HISTORY_FEATURE.to_owned()],
                host_epoch: 1,
                granted: ClientCaps::OBSERVE,
            };
            assert!(assistant_presentation::negotiated(&ack, &connect_options()));
            assert!(!assistant_presentation::negotiated(&ack, &assistant_presentation::connect_options()));
            let reply = ok_response(hello.id, serde_json::to_value(ack).map_err(|_| "ack")?);
            server.send(encode_response(&reply).map_err(|_| "encode hello ack")?)
                .await.map_err(|_| "send hello ack")?;

            for prior in [None, Some(token)] {
                let raw = server.next().await.ok_or("missing history request")?.map_err(|_| "read request")?;
                let Inbound::Request(request) = decode(raw, &limits).map_err(|_| "decode request")? else {
                    return Err("expected history request");
                };
                assert_eq!(request.method, METHOD_ASSISTANT_HISTORY);
                let query: AssistantHistoryRequest = serde_json::from_value(request.params)
                    .map_err(|_| "history params")?;
                assert_eq!(query.instance_id.as_str(), "assistant-1");
                assert_eq!(query.config_revision, revision);
                assert_eq!(query.limit, NonZeroU16::MIN);
                assert!(query.before == prior);

                let page = WireHistoryPage {
                    instance: instance.clone(),
                    config_revision: if prior.is_none() {
                        revision
                    } else {
                        NonZeroU64::new(2).ok_or("test revision")?
                    },
                    messages: vec![AssistantHistoryMessage {
                        id: ItemId::from_str("message"),
                        role: AssistantHistoryRole::Assistant,
                        text: "visible text".to_owned(),
                        truncated: false,
                    }],
                    next: prior.is_none().then_some(token),
                    submit_proof: None,
                };
                let reply = ok_response(request.id, serde_json::to_value(page).map_err(|_| "page")?);
                server.send(encode_response(&reply).map_err(|_| "response")?)
                    .await.map_err(|_| "send history page")?;
            }
            held.await.map_err(|_| "client fixture ended")?;
            Ok::<_, &'static str>(())
        });

        let ws = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
        let node = expected.coordinator.node.clone();
        let connection = crate::conn::start(ws, &connect_options(), Some(node.clone()), false).await?;
        let history = AssistantHistoryConnection::new(
            AssistantPresentationConnection::new(
                connection, node, [2; 32],
                crate::assistant_submit_receipt::AssistantReceiptSource::fixture(),
            ),
        );
        let cancellation = ConnectCancellation::new();
        let foreign = AssistantHistoryCursor {
            visit: Arc::new(()),
            instance: expected.clone(),
            config_revision: revision,
            token,
        };
        assert!(matches!(
            history.history(&expected, revision, Some(&foreign), NonZeroU16::MIN, &cancellation).await,
            Err(PortError::Denied(_))
        ));
        let page = history.history(&expected, revision, None, NonZeroU16::MIN, &cancellation).await?;
        let message = page.messages.first().ok_or("first page missing")?;
        assert_eq!(message.text, "visible text");
        let next = page.next.ok_or("cursor missing")?;
        assert!(matches!(
            history.history(&expected, revision, Some(&next), NonZeroU16::MIN, &cancellation).await,
            Err(PortError::Protocol(_))
        ));
        finish.send(()).map_err(|_| "server fixture ended")?;
        peer.await??;
        Ok(())
    }
}
