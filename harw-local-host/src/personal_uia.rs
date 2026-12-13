//! Host-to-runtime composition for one admitted personal conversation turn.
//! The caller owns transport admission, response replay, and delivery policy.

use std::{io, num::NonZeroU64, sync::{Arc, Mutex}};

use harw_core::{
    ConversationHistory, CoreResult, TurnOutcome,
    cancel::CancelToken,
    state_store::{StateStoreError, StateStoreResult},
    turn_loop::PersonalTurnPurpose,
};
use harw_extension_api::ExtFuture;
use harw_protocol::{Cursor, items::TurnItem, uia::AssistantCapability};
use harw_runtime::{
    PersonalTurnAuthority, PersonalTurnCheck, PersonalTurnFuture, PersonalTurnLease,
    PersonalTurnMessage, PersonalUiaComposer, RuntimeError,
};
use harw_session_host::{
    AssistantSubmitHorizon, AssistantTurnTarget, AssistantTurnWriter, ClientIdentity, HostConnection,
    uia_catalog::PersonalUiaModelRoute,
};
use harw_session_store::SessionStoreError;
use harw_types::{ContentDigest, ItemId};

/// A foreground message and the caller's last verified durable cursor.
pub struct PersonalForegroundMessage {
    pub expected_head: Cursor,
    pub purpose: PersonalTurnPurpose,
    pub client_message_id: ItemId,
    pub text: String,
}

/// Message IDs from records appended by one completed authorized turn.
pub struct PersonalForegroundReceipt {
    pub user_message: ItemId,
    pub assistant_message: ItemId,
}

#[derive(Default)]
struct DurableMessages {
    user: Option<ItemId>,
    assistant: Option<ItemId>,
}

/// Submit a text turn from a currently authenticated, explicitly admitted
/// connection. Every transcript operation goes through the host's ordered
/// writer. The coordinator must authorize delivery separately and reconcile
/// the durable cursor if a response is lost.
///
/// # Errors
/// Rejects stale authority, mismatched routing, and invalid or failed turns.
pub async fn compose_personal_message(
    composer: &mut PersonalUiaComposer,
    connection: Arc<HostConnection>,
    message: PersonalForegroundMessage,
    max_history_bytes: NonZeroU64,
    cancel: CancelToken,
) -> CoreResult<TurnOutcome> {
    compose_message(composer, connection, message, None, None, max_history_bytes, cancel).await
}

/// Compose from the authenticated history horizon supplied by the same device
/// and carrier. The writer verifies the sealed prefix while holding its lease.
pub async fn compose_personal_message_with_horizon(
    composer: &mut PersonalUiaComposer,
    connection: Arc<HostConnection>,
    horizon: AssistantSubmitHorizon,
    message: PersonalForegroundMessage,
    max_history_bytes: NonZeroU64,
    cancel: CancelToken,
) -> CoreResult<Option<PersonalForegroundReceipt>> {
    let messages = Arc::new(Mutex::new(DurableMessages::default()));
    let outcome = compose_message(
        composer, connection, message, Some(horizon), Some(Arc::clone(&messages)),
        max_history_bytes, cancel,
    ).await?;
    if !matches!(outcome, TurnOutcome::Completed) {
        return Ok(None);
    }
    let mut messages = messages.lock().map_err(|_| {
        harw_core::CoreError::TurnRejected("personal UIA transcript requires reconciliation".into())
    })?;
    Ok(messages.user.take().zip(messages.assistant.take()).map(
        |(user_message, assistant_message)| PersonalForegroundReceipt { user_message, assistant_message },
    ))
}

async fn compose_message(
    composer: &mut PersonalUiaComposer,
    connection: Arc<HostConnection>,
    message: PersonalForegroundMessage,
    horizon: Option<AssistantSubmitHorizon>,
    messages: Option<Arc<Mutex<DurableMessages>>>,
    max_history_bytes: NonZeroU64,
    cancel: CancelToken,
) -> CoreResult<TurnOutcome> {
    let id = canonical_message_id(
        &composer.binding().instance.key,
        connection.identity(),
        &message.client_message_id,
    )?;
    composer
        .compose(
            &HostTurnAuthority {
                connection,
                horizon,
                messages,
                max_history_bytes,
            },
            message.expected_head,
            message.purpose,
            PersonalTurnMessage {
                id,
                text: message.text,
            },
            cancel,
        )
        .await
}

fn canonical_message_id(
    instance: &harw_protocol::uia::AssistantInstanceKey,
    identity: &ClientIdentity,
    client_id: &ItemId,
) -> CoreResult<ItemId> {
    let reject = || harw_core::CoreError::TurnRejected("invalid personal message identity".into());
    if !(1..=96).contains(&client_id.as_str().len())
        || !client_id
            .as_str()
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
        || identity.tenant.as_ref() != Some(&instance.scope.tenant)
    {
        return Err(reject());
    }
    let device = identity.device.as_ref().ok_or_else(reject)?;
    let node = identity.authenticated_node.as_ref().ok_or_else(reject)?;
    let fingerprint = identity
        .authenticated_key_fingerprint
        .filter(|value| *value != [0; 32])
        .ok_or_else(reject)?;
    let scope = &instance.scope;
    let mut scoped = b"harw.personal-uia.user-message.v1\0".to_vec();
    for field in [
        scope.issuer.as_str().as_bytes(),
        &scope.issuer_key_fingerprint,
        scope.tenant.as_str().as_bytes(),
        scope.user_id.as_bytes(),
        instance.instance_id.as_str().as_bytes(),
        device.as_str().as_bytes(),
        node.as_str().as_bytes(),
        &fingerprint,
        client_id.as_str().as_bytes(),
    ] {
        scoped.extend_from_slice(&(field.len() as u64).to_be_bytes());
        scoped.extend_from_slice(field);
    }
    ItemId::try_from_str(format!("personal-{}", ContentDigest::of(&scoped))).map_err(|_| reject())
}

struct HostTurnAuthority {
    connection: Arc<HostConnection>,
    horizon: Option<AssistantSubmitHorizon>,
    messages: Option<Arc<Mutex<DurableMessages>>>,
    max_history_bytes: NonZeroU64,
}

impl PersonalTurnAuthority for HostTurnAuthority {
    fn acquire<'a>(
        &'a self,
        check: PersonalTurnCheck<'a>,
    ) -> PersonalTurnFuture<'a, Box<dyn PersonalTurnLease + 'a>> {
        Box::pin(async move {
            let binding = check.binding;
            let admission = self
                .connection
                .admit_persistent_uia(
                    binding.instance.key.instance_id.clone(),
                    AssistantCapability::SendMessage,
                )
                .await
                .map_err(|_| admission_failed())?;
            let target = AssistantTurnTarget {
                instance: binding.instance.clone(),
                canonical_session: binding.canonical_session.clone(),
                definition: binding.definition.clone(),
                config_revision: binding.config_revision,
                model_route: PersonalUiaModelRoute {
                    provider: check.provider.clone(),
                    model: check.model.clone(),
                },
                expected_head: check.expected_head,
            };
            let connection = Arc::clone(&self.connection);
            let horizon = self.horizon.clone();
            let writer = tokio::task::spawn_blocking(move || {
                match horizon {
                    Some(horizon) => connection.acquire_persistent_uia_writer_with_horizon(
                        admission, target, &horizon,
                    ),
                    None => connection.acquire_persistent_uia_writer(admission, target),
                }
            })
            .await
            .map_err(|_| admission_failed())?
            .map_err(|_| admission_failed())?;
            let lease: Box<dyn PersonalTurnLease> = Box::new(HostTurnLease {
                writer: Arc::new(writer),
                messages: self.messages.clone(),
                max_history_bytes: self.max_history_bytes,
            });
            Ok(lease)
        })
    }
}

struct HostTurnLease {
    writer: Arc<AssistantTurnWriter>,
    messages: Option<Arc<Mutex<DurableMessages>>>,
    max_history_bytes: NonZeroU64,
}

impl PersonalTurnLease for HostTurnLease {
    fn revalidate(&self) -> PersonalTurnFuture<'_, ()> {
        let writer = Arc::clone(&self.writer);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || writer.revalidate())
                .await
                .map_err(|_| admission_failed())?
                .map_err(|_| admission_failed())
        })
    }

    fn provider_pre_send(&self) -> Option<Arc<dyn Fn() -> bool + Send + Sync>> {
        let writer = Arc::downgrade(&self.writer);
        Some(Arc::new(move || {
            writer.upgrade().is_some_and(|writer| writer.revalidate().is_ok())
        }))
    }

    fn load_history(&self) -> ExtFuture<'_, StateStoreResult<ConversationHistory>> {
        let writer = Arc::clone(&self.writer);
        let max_history_bytes = self.max_history_bytes;
        Box::pin(async move {
            let items = tokio::task::spawn_blocking(move || writer.read_history(max_history_bytes))
                .await
                .map_err(|_| transcript_failed())?
                .map_err(|_| transcript_failed())?;
            Ok(ConversationHistory::from_items(items))
        })
    }

    fn append_turn<'a>(&'a self, item: &'a TurnItem) -> ExtFuture<'a, StateStoreResult<()>> {
        let writer = Arc::clone(&self.writer);
        let item = item.clone();
        let messages = self.messages.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                writer.append_turn(&item).map_err(|_| transcript_failed())?;
                if let Some(messages) = messages {
                    let mut messages = messages.lock().map_err(|_| transcript_failed())?;
                    match item {
                        TurnItem::UserMessage(user) => messages.user = Some(user.id),
                        TurnItem::AssistantMessage(assistant) => messages.assistant = Some(assistant.id),
                        _ => {}
                    }
                }
                Ok(())
            }).await.map_err(|_| transcript_failed())?
        })
    }
}

fn admission_failed() -> RuntimeError {
    RuntimeError::Trust {
        detail: "personal UIA turn admission unavailable".into(),
    }
}

fn transcript_failed() -> StateStoreError {
    StateStoreError::SessionStore(SessionStoreError::Io(io::Error::other(
        "personal UIA transcript requires reconciliation",
    )))
}
