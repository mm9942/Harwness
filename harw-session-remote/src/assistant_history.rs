//! Bounded read-only history of one selected personal Assistant.

use std::num::{NonZeroU16, NonZeroU64};
use std::sync::Arc;

use harw_protocol::PortError;
use harw_protocol::channel::{
    ASSISTANT_HISTORY_FEATURE, ASSISTANT_HISTORY_OBSERVATION_FEATURE,
    ASSISTANT_HISTORY_PART_FEATURE,
};
use harw_protocol::methods::{METHOD_ASSISTANT_HISTORY, METHOD_ASSISTANT_HISTORY_PART};
use harw_protocol::uia::{
    AssistantHistoryPage as WireHistoryPage, AssistantHistoryPart as WireHistoryPart,
    AssistantHistoryPartRequest, AssistantHistoryRequest, AssistantHistoryToken,
    AssistantInstanceRef, AssistantObservedHistoryPage, AssistantSubmitProof,
    MAX_ASSISTANT_HISTORY_MESSAGE_BYTES,
};

use crate::{
    AssistantPresentationConnection, ConnectCancellation, ConnectOptions, assistant_presentation,
};

pub use harw_protocol::uia::{AssistantHistoryMessage, AssistantHistoryRole};

/// One verified read-only Assistant history connection.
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

/// A continuation issued for one visible message on this exact history visit.
/// The offset is measured in UTF-8 bytes and cannot be supplied by the caller.
#[derive(Clone)]
pub struct AssistantHistoryPartCursor {
    visit: Arc<()>,
    instance: AssistantInstanceRef,
    request: AssistantHistoryPartRequest,
}

/// The next text fragment only. Append it to the message that issued the cursor.
pub struct AssistantHistoryPart {
    pub message: AssistantHistoryMessage,
    pub next: Option<AssistantHistoryPartCursor>,
}

/// One chronological page of visible text from the selected conversation.
pub struct AssistantHistoryPage {
    pub messages: Vec<AssistantHistoryMessage>,
    pub next: Option<AssistantHistoryCursor>,
}

/// A chronological page with optional text continuations for its messages.
/// Read any further fragments before fetching another page on this visit.
pub struct AssistantHistoryPageWithParts {
    pub messages: Vec<AssistantHistoryMessage>,
    /// One slot per message. Only negotiated, truncated messages have a cursor.
    pub continuations: Vec<Option<AssistantHistoryPartCursor>>,
    pub next: Option<AssistantHistoryCursor>,
}

/// Exact record times by message index. Older peers omit the entire list.
/// Keep each value with its original message when appending text fragments.
pub struct AssistantHistoryObservation {
    pub page: AssistantHistoryPageWithParts,
    pub recorded_at: Option<Vec<harw_protocol::uia::AssistantHistoryRecordedAt>>,
}

impl AssistantHistoryPageWithParts {
    pub(crate) fn without_parts(self) -> AssistantHistoryPage {
        AssistantHistoryPage {
            messages: self.messages,
            next: self.next,
        }
    }
}

impl AssistantHistoryConnection {
    pub(crate) fn new(channel: AssistantPresentationConnection) -> Self {
        Self {
            channel,
            visit: Arc::new(()),
        }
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
        self.history_with_parts(expected, config_revision, before, limit, cancellation)
            .await
            .map(AssistantHistoryPageWithParts::without_parts)
    }

    /// Like [`Self::history`], with cursors for [`Self::history_part`] on this page.
    /// Without negotiated part support, every continuation slot is `None`.
    pub async fn history_with_parts(
        &self,
        expected: &AssistantInstanceRef,
        config_revision: NonZeroU64,
        before: Option<&AssistantHistoryCursor>,
        limit: NonZeroU16,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantHistoryPageWithParts, PortError> {
        self.history_with_observations(expected, config_revision, before, limit, cancellation)
            .await
            .map(|observed| observed.page)
    }

    /// The same authenticated page with original capture times when supported.
    pub async fn history_with_observations(
        &self,
        expected: &AssistantInstanceRef,
        config_revision: NonZeroU64,
        before: Option<&AssistantHistoryCursor>,
        limit: NonZeroU16,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantHistoryObservation, PortError> {
        let (page, proof) = self
            .history_with_submit_proof(expected, config_revision, before, limit, cancellation)
            .await?;
        if proof.is_some() {
            return Err(PortError::Protocol(
                "submit proof on read-only Assistant history".into(),
            ));
        }
        Ok(page)
    }

    /// Read another fragment of a truncated message without fetching a new page.
    pub async fn history_part(
        &self,
        expected: &AssistantInstanceRef,
        config_revision: NonZeroU64,
        cursor: &AssistantHistoryPartCursor,
        cancellation: &ConnectCancellation,
    ) -> Result<AssistantHistoryPart, PortError> {
        if !self.channel.has_feature(ASSISTANT_HISTORY_PART_FEATURE)
            || !Arc::ptr_eq(&self.visit, &cursor.visit)
            || &cursor.instance != expected
            || cursor.request.config_revision != config_revision
        {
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
        let message = AssistantHistoryMessage {
            id: reply.item_id,
            role: reply.role,
            text: reply.text,
            truncated: reply.has_more,
        };
        let next = self.continuation(expected, config_revision, &message, query.offset)?;
        self.require_current(cancellation)?;
        Ok(AssistantHistoryPart { message, next })
    }

    fn continuation(
        &self,
        expected: &AssistantInstanceRef,
        config_revision: NonZeroU64,
        message: &AssistantHistoryMessage,
        offset: u32,
    ) -> Result<Option<AssistantHistoryPartCursor>, PortError> {
        if !message.truncated || !self.channel.has_feature(ASSISTANT_HISTORY_PART_FEATURE) {
            return Ok(None);
        }
        let invalid = || PortError::Protocol("invalid Assistant history offset".into());
        let bytes = u32::try_from(message.text.len()).map_err(|_| invalid())?;
        let request = AssistantHistoryPartRequest {
            instance_id: expected.key.instance_id.clone(),
            config_revision,
            item_id: message.id.clone(),
            role: message.role,
            offset: offset.checked_add(bytes).ok_or_else(invalid)?,
        };
        request.validate().map_err(|_| invalid())?;
        Ok(Some(AssistantHistoryPartCursor {
            visit: Arc::clone(&self.visit),
            instance: expected.clone(),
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

    pub(crate) async fn history_with_submit_proof(
        &self,
        expected: &AssistantInstanceRef,
        config_revision: NonZeroU64,
        before: Option<&AssistantHistoryCursor>,
        limit: NonZeroU16,
        cancellation: &ConnectCancellation,
    ) -> Result<(AssistantHistoryObservation, Option<AssistantSubmitProof>), PortError> {
        if before.is_some_and(|cursor| {
            !Arc::ptr_eq(&self.visit, &cursor.visit)
                || &cursor.instance != expected
                || cursor.config_revision != config_revision
        }) {
            return Err(PortError::Denied(
                "Assistant history cursor changed scope".into(),
            ));
        }
        let query = AssistantHistoryRequest {
            instance_id: expected.key.instance_id.clone(),
            config_revision,
            before: before.map(|cursor| cursor.token),
            limit,
        };
        query
            .validate()
            .map_err(|_| PortError::Protocol("invalid Assistant history limit".into()))?;
        let (page, recorded_at) = if self
            .channel
            .has_feature(ASSISTANT_HISTORY_OBSERVATION_FEATURE)
        {
            let observed: AssistantObservedHistoryPage = self
                .channel
                .call_assistant(expected, METHOD_ASSISTANT_HISTORY, &query, cancellation)
                .await?;
            observed.validate().map_err(|_| {
                PortError::Protocol("invalid Assistant history observations".into())
            })?;
            let times = observed
                .observations
                .into_iter()
                .map(|record| record.recorded_at)
                .collect();
            (observed.page, Some(times))
        } else {
            let page: WireHistoryPage = self
                .channel
                .call_assistant(expected, METHOD_ASSISTANT_HISTORY, &query, cancellation)
                .await?;
            (page, None)
        };
        validate_page(expected, &query, &page)?;
        let continuations = page
            .messages
            .iter()
            .map(|message| self.continuation(expected, config_revision, message, 0))
            .collect::<Result<Vec<_>, _>>()?;
        self.require_current(cancellation)?;
        if before.is_some() && page.submit_proof.is_some() {
            return Err(PortError::Protocol(
                "submit proof on older Assistant history".into(),
            ));
        }
        Ok((
            AssistantHistoryObservation {
                page: AssistantHistoryPageWithParts {
                    messages: page.messages,
                    continuations,
                    next: page.next.map(|token| AssistantHistoryCursor {
                        visit: Arc::clone(&self.visit),
                        instance: expected.clone(),
                        config_revision,
                        token,
                    }),
                },
                recorded_at,
            },
            page.submit_proof,
        ))
    }
}

pub(crate) fn connect_options() -> ConnectOptions {
    let mut options = assistant_presentation::read_connect_options(
        "Harwness Assistant history",
        ASSISTANT_HISTORY_FEATURE,
        MAX_ASSISTANT_HISTORY_MESSAGE_BYTES,
    );
    options.features.push(ASSISTANT_HISTORY_PART_FEATURE.into());
    options
        .features
        .push(ASSISTANT_HISTORY_OBSERVATION_FEATURE.into());
    options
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
    use harw_protocol::channel::ASSISTANT_SUBMIT_CANCEL_FEATURE;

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

    #[test]
    fn history_extensions_must_be_an_exact_ordered_prefix() {
        for options in [
            connect_options(),
            crate::assistant_conversation::connect_options(),
        ] {
            let mut ack = HelloAck {
                wire_minor: SESSION_WIRE_MINOR,
                features: options.features.clone(),
                host_epoch: 1,
                granted: options.requested_caps.unwrap_or(ClientCaps::NONE),
            };
            assert!(assistant_presentation::negotiated(&ack, &options));
            // Only the conversation offer ends with the stop feature.
            if ack
                .features
                .pop_if(|name| name.as_str() == ASSISTANT_SUBMIT_CANCEL_FEATURE)
                .is_some()
            {
                assert!(assistant_presentation::negotiated(&ack, &options));
            }
            assert_eq!(
                ack.features.pop().as_deref(),
                Some(ASSISTANT_HISTORY_OBSERVATION_FEATURE)
            );
            assert!(assistant_presentation::negotiated(&ack, &options));
            assert_eq!(
                ack.features.pop().as_deref(),
                Some(ASSISTANT_HISTORY_PART_FEATURE)
            );
            ack.features
                .push(ASSISTANT_HISTORY_OBSERVATION_FEATURE.into());
            assert!(!assistant_presentation::negotiated(&ack, &options));
            ack.features.pop();
            assert!(assistant_presentation::negotiated(&ack, &options));
            ack.features.pop();
            assert!(!assistant_presentation::negotiated(&ack, &options));
            ack.features.push(ASSISTANT_HISTORY_PART_FEATURE.into());
            assert!(!assistant_presentation::negotiated(&ack, &options));
            ack.features = options.features.clone();
            ack.features.reverse();
            assert!(!assistant_presentation::negotiated(&ack, &options));
            ack.features = options.features.clone();
            ack.features.push(ASSISTANT_HISTORY_PART_FEATURE.into());
            assert!(!assistant_presentation::negotiated(&ack, &options));
            ack.features = options.features.clone();
            ack.granted.steer = !ack.granted.steer;
            assert!(!assistant_presentation::negotiated(&ack, &options));
        }
    }

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
    type Peer = WebSocketStream<tokio::io::DuplexStream>;

    async fn receive(peer: &mut Peer, method: &str) -> TestResult<harw_protocol::RequestEnvelope> {
        let frame = peer.next().await.ok_or("missing request")??;
        let Inbound::Request(request) = decode(frame, &WsLimits::default())? else {
            return Err("expected request".into());
        };
        assert_eq!(request.method, method);
        Ok(request)
    }

    async fn respond(peer: &mut Peer, id: String, data: impl serde::Serialize) -> TestResult {
        let reply = ok_response(id, serde_json::to_value(data)?);
        peer.send(encode_response(&reply)?).await?;
        Ok(())
    }

    #[tokio::test]
    async fn history_parts_bind_the_visit_and_advance_in_utf8_bytes() -> TestResult {
        use harw_protocol::methods::METHOD_SESSION_HELLO;
        use harw_protocol::uia::MAX_ASSISTANT_HISTORY_TEXT_BYTES as MAX;
        use harw_session_ws::codec::CloseReason;

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let mut peer = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
        let expected = selection()?;
        let revision = NonZeroU64::MIN;
        let options = connect_options();
        let server = async {
            let hello = receive(&mut peer, METHOD_SESSION_HELLO).await?;
            let params: HelloParams = serde_json::from_value(hello.params)?;
            assert_eq!(params.features, options.features);
            assert_eq!(params.requested_caps, Some(ClientCaps::OBSERVE));
            let ack = HelloAck {
                wire_minor: SESSION_WIRE_MINOR,
                features: params.features,
                host_epoch: 1,
                granted: ClientCaps::OBSERVE,
            };
            respond(&mut peer, hello.id, ack).await?;

            let request = receive(&mut peer, METHOD_ASSISTANT_HISTORY).await?;
            let id = ItemId::from_str("reply");
            let role = AssistantHistoryRole::Assistant;
            // A four-byte character does not fit in the last three bytes.
            let prefix = format!("{}x", "é".repeat((MAX - 4) / 2));
            assert_eq!(prefix.len(), MAX - 3);
            let page = WireHistoryPage {
                instance: expected.clone(),
                config_revision: revision,
                messages: vec![
                    AssistantHistoryMessage {
                        id: ItemId::from_str("question"),
                        role: AssistantHistoryRole::User,
                        text: "question".to_owned(),
                        truncated: false,
                    },
                    AssistantHistoryMessage {
                        id: id.clone(),
                        role,
                        text: prefix,
                        truncated: true,
                    },
                ],
                next: None,
                submit_proof: None,
            };
            let mut observed = AssistantObservedHistoryPage {
                observations: page
                    .messages
                    .iter()
                    .zip([10, 9])
                    .map(|(message, second)| {
                        Ok(harw_protocol::uia::AssistantRecordedItem {
                            id: message.id.clone(),
                            recorded_at: harw_protocol::uia::AssistantHistoryRecordedAt::new(
                                second,
                                123_456_789,
                            )?,
                        })
                    })
                    .collect::<TestResult<Vec<_>>>()?,
                page,
            };
            observed.validate()?;
            observed.observations.reverse();
            assert!(observed.validate().is_err());
            observed.observations.reverse();
            respond(&mut peer, request.id, &observed).await?;
            observed.observations.pop();
            assert!(observed.validate().is_err());

            let middle = "🌍".repeat(MAX / 4);
            for attempt in 0..8 {
                let request = receive(&mut peer, METHOD_ASSISTANT_HISTORY_PART).await?;
                let query: AssistantHistoryPartRequest = serde_json::from_value(request.params)?;
                query.validate()?;
                assert_eq!(query.instance_id.as_str(), "assistant-1");
                assert_eq!(query.config_revision, revision);
                assert_eq!(query.item_id.as_str(), id.as_str());
                assert_eq!(query.role, role);
                let offset = if attempt == 0 { MAX - 3 } else { 2 * MAX - 3 };
                assert_eq!(query.offset, u32::try_from(offset)?);
                let mut part = WireHistoryPart {
                    instance: expected.clone(),
                    config_revision: revision,
                    item_id: id.clone(),
                    role,
                    offset: query.offset,
                    text: "tail".into(),
                    has_more: false,
                };
                match attempt {
                    0 => {
                        part.text = middle.clone();
                        part.has_more = true;
                    }
                    1 => part.instance.key.scope.user_id = "another-owner".into(),
                    2 => part.offset += 1,
                    3 => part.role = AssistantHistoryRole::User,
                    4 => part.item_id = ItemId::from_str("question"),
                    5 => part.config_revision = NonZeroU64::new(2).ok_or("revision")?,
                    6 => part.text.clear(),
                    _ => {}
                }
                respond(&mut peer, request.id, part).await?;
            }
            let _ = receive(&mut peer, METHOD_ASSISTANT_HISTORY_PART).await?;
            peer.close(Some(CloseReason::Revoked.to_close_frame()))
                .await?;
            Ok::<_, Box<dyn std::error::Error>>(())
        };
        let client = async {
            let ws = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
            let node = expected.coordinator.node.clone();
            let remote = crate::conn::start(ws, &options, Some(node.clone()), false).await?;
            assert!(assistant_presentation::negotiated_connection(
                &remote, &options
            ));
            let history = AssistantHistoryConnection::new(AssistantPresentationConnection::new(
                remote,
                node,
                [2; 32],
                crate::assistant_submit_receipt::AssistantReceiptSource::fixture(),
            ));
            let cancel = ConnectCancellation::new();
            let limit = NonZeroU16::new(2).ok_or("page size")?;
            let observed = history
                .history_with_observations(&expected, revision, None, limit, &cancel)
                .await?;
            let page = observed.page;
            assert_eq!(
                observed.recorded_at.ok_or("missing capture times")?,
                [
                    harw_protocol::uia::AssistantHistoryRecordedAt::new(10, 123_456_789)?,
                    harw_protocol::uia::AssistantHistoryRecordedAt::new(9, 123_456_789)?,
                ]
            );
            let [None, Some(cursor)] = page.continuations.as_slice() else {
                return Err("expected one continuation on the second message".into());
            };
            let mut foreign = cursor.clone();
            foreign.visit = Arc::new(());
            let mut other = expected.clone();
            other.key.scope.user_id = "another-owner".into();
            let newer = NonZeroU64::new(2).ok_or("revision")?;
            for (selection, revision, cursor) in [
                (&expected, revision, &foreign),
                (&other, revision, cursor),
                (&expected, newer, cursor),
            ] {
                assert!(matches!(
                    history
                        .history_part(selection, revision, cursor, &cancel)
                        .await,
                    Err(PortError::Denied(_))
                ));
            }
            let cancelled = ConnectCancellation::new();
            cancelled.cancel();
            assert!(matches!(
                history
                    .history_part(&expected, revision, cursor, &cancelled)
                    .await,
                Err(PortError::Transport(_))
            ));
            let second = history
                .history_part(&expected, revision, cursor, &cancel)
                .await?;
            assert_eq!(second.message.text, "🌍".repeat(MAX / 4));
            assert!(second.message.truncated);
            let next = second.next.ok_or("missing next fragment")?;
            for _ in 0..6 {
                assert!(matches!(
                    history
                        .history_part(&expected, revision, &next, &cancel)
                        .await,
                    Err(PortError::Protocol(_))
                ));
            }
            let tail = history
                .history_part(&expected, revision, &next, &cancel)
                .await?;
            assert_eq!(tail.message.id.as_str(), "reply");
            assert_eq!(tail.message.text, "tail");
            assert!(!tail.message.truncated && tail.next.is_none());
            assert!(matches!(
                history
                    .history_part(&expected, revision, &next, &cancel)
                    .await,
                Err(PortError::Revoked)
            ));
            Ok::<_, Box<dyn std::error::Error>>(())
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::try_join!(server, client)
        })
        .await??;
        Ok(())
    }

    #[tokio::test]
    async fn history_pagination_uses_only_the_current_visit_and_exact_configuration()
    -> Result<(), Box<dyn std::error::Error>> {
        let expected = selection()?;
        let instance = expected.clone();
        let revision = NonZeroU64::MIN;
        let token = AssistantHistoryToken::from_opaque_digest(ContentDigest::of(b"opaque"));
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
            assert_eq!(hello.method, harw_protocol::methods::METHOD_SESSION_HELLO);
            assert_eq!(
                params.features.as_slice(),
                [
                    ASSISTANT_HISTORY_FEATURE,
                    ASSISTANT_HISTORY_PART_FEATURE,
                    ASSISTANT_HISTORY_OBSERVATION_FEATURE,
                ]
            );
            assert_eq!(params.requested_caps, Some(ClientCaps::OBSERVE));
            let ack = HelloAck {
                wire_minor: SESSION_WIRE_MINOR,
                features: vec![ASSISTANT_HISTORY_FEATURE.to_owned()],
                host_epoch: 1,
                granted: ClientCaps::OBSERVE,
            };
            assert!(assistant_presentation::negotiated(&ack, &connect_options()));
            assert!(!assistant_presentation::negotiated(
                &ack,
                &assistant_presentation::connect_options()
            ));
            let reply = ok_response(hello.id, serde_json::to_value(ack).map_err(|_| "ack")?);
            server
                .send(encode_response(&reply).map_err(|_| "encode hello ack")?)
                .await
                .map_err(|_| "send hello ack")?;

            for prior in [None, None, Some(token)] {
                let raw = server
                    .next()
                    .await
                    .ok_or("missing history request")?
                    .map_err(|_| "read request")?;
                let Inbound::Request(request) =
                    decode(raw, &limits).map_err(|_| "decode request")?
                else {
                    return Err("expected history request");
                };
                assert_eq!(request.method, METHOD_ASSISTANT_HISTORY);
                let query: AssistantHistoryRequest =
                    serde_json::from_value(request.params).map_err(|_| "history params")?;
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
                        text: "x".repeat(harw_protocol::uia::MAX_ASSISTANT_HISTORY_TEXT_BYTES),
                        truncated: true,
                    }],
                    next: prior.is_none().then_some(token),
                    submit_proof: None,
                };
                let reply =
                    ok_response(request.id, serde_json::to_value(page).map_err(|_| "page")?);
                server
                    .send(encode_response(&reply).map_err(|_| "response")?)
                    .await
                    .map_err(|_| "send history page")?;
            }
            held.await.map_err(|_| "client fixture ended")?;
            Ok::<_, &'static str>(())
        });

        let ws = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
        let node = expected.coordinator.node.clone();
        let connection =
            crate::conn::start(ws, &connect_options(), Some(node.clone()), false).await?;
        let history = AssistantHistoryConnection::new(AssistantPresentationConnection::new(
            connection,
            node,
            [2; 32],
            crate::assistant_submit_receipt::AssistantReceiptSource::fixture(),
        ));
        let cancellation = ConnectCancellation::new();
        let foreign = AssistantHistoryCursor {
            visit: Arc::new(()),
            instance: expected.clone(),
            config_revision: revision,
            token,
        };
        assert!(matches!(
            history
                .history(
                    &expected,
                    revision,
                    Some(&foreign),
                    NonZeroU16::MIN,
                    &cancellation
                )
                .await,
            Err(PortError::Denied(_))
        ));
        let AssistantHistoryPage { messages, next } = history
            .history(&expected, revision, None, NonZeroU16::MIN, &cancellation)
            .await?;
        let message = messages.first().ok_or("first page missing")?;
        assert_eq!(
            message.text.len(),
            harw_protocol::uia::MAX_ASSISTANT_HISTORY_TEXT_BYTES
        );
        assert!(message.truncated);
        assert!(next.is_some());
        let page: crate::AssistantHistoryPageWithParts = history
            .history_with_parts(&expected, revision, None, NonZeroU16::MIN, &cancellation)
            .await?;
        assert!(page.messages == messages);
        assert!(matches!(page.continuations.as_slice(), [None]));
        let next = page.next.ok_or("cursor missing")?;
        assert!(matches!(
            history
                .history(
                    &expected,
                    revision,
                    Some(&next),
                    NonZeroU16::MIN,
                    &cancellation
                )
                .await,
            Err(PortError::Protocol(_))
        ));
        finish.send(()).map_err(|_| "server fixture ended")?;
        peer.await??;
        Ok(())
    }
}
