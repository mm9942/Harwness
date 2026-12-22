//! Host-to-runtime composition for one admitted personal conversation turn.
//! The caller owns transport admission, response replay, and delivery policy.

use std::{
    io,
    num::NonZeroU64,
    sync::{Arc, Mutex},
};

use harw_core::{
    ConversationHistory, CoreError, CoreResult, TurnOutcome,
    cancel::CancelToken,
    state_store::{StateStoreError, StateStoreResult},
    turn_loop::PersonalTurnPurpose,
};
use harw_extension_api::ExtFuture;
use harw_protocol::{Cursor, items::TurnItem, uia::AssistantCapability};
use harw_runtime::{
    PersonalTurnAuthority, PersonalTurnCheck, PersonalTurnDisclosure, PersonalTurnFuture,
    PersonalTurnLease, PersonalTurnMessage, PersonalUiaComposer, RuntimeError,
    personal_data::PersonalDataSection,
    personal_persona::PersonalPersonaDisclosureAuthority,
    personal_recall::{PersonalRecallCommitGate, PersonalRecallSelection},
};
use harw_session_host::{
    AssistantSubmitHorizon, AssistantTurnTarget, AssistantTurnWriter, HostConnection,
    canonical_persistent_uia_user_message_id, uia_catalog::PersonalUiaModelRoute,
};
use harw_session_store::SessionStoreError;
use harw_types::{ContentDigest, ItemId};

pub use harw_runtime::personal_recall::PersonalRecallInput as PersonalForegroundRecall;

/// Separate disclosure inputs supplied only by the authenticated submission handler.
#[derive(Default)]
pub struct PersonalForegroundDisclosure {
    pub recall: Option<PersonalRecallSelection>,
    pub persona: Option<Arc<dyn PersonalPersonaDisclosureAuthority>>,
    /// Further data sections. Each is checked again immediately before sending.
    pub data: Vec<PersonalDataSection>,
}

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

/// How one turn ended, and what is certain about its stored messages.
pub enum PersonalForegroundOutcome {
    Completed(PersonalForegroundReceipt),
    /// It is certain that no reply was stored.
    Unanswered {
        /// Absent when no stored user message is confirmed.
        user_message: Option<ItemId>,
        end: CoreResult<TurnOutcome>,
    },
    /// A reply may be stored without its receipt.
    Uncertain(CoreError),
}

impl PersonalForegroundOutcome {
    fn into_receipt(self) -> CoreResult<Option<PersonalForegroundReceipt>> {
        match self {
            Self::Completed(receipt) => Ok(Some(receipt)),
            Self::Unanswered { end, .. } => end.map(|_| None),
            Self::Uncertain(error) => Err(error),
        }
    }
}

#[derive(Default)]
struct DurableMessages {
    writer: Option<Arc<AssistantTurnWriter>>,
    user: Option<ItemId>,
    assistant: Option<ItemId>,
    /// Set before the first write of a reply. A failed write may be durable.
    replying: bool,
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
    compose_message(
        composer,
        HostTurnAuthority {
            connection,
            horizon: None,
            messages: None,
            max_history_bytes,
        },
        message,
        PersonalForegroundDisclosure::default(),
        cancel,
    )
    .await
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
    compose_personal_message_with_horizon_and_recall(
        composer,
        connection,
        horizon,
        message,
        max_history_bytes,
        cancel,
        None,
    )
    .await
}

/// Compose one foreground turn with an optional, independently authorized fact
/// selection. A requested fact that cannot be disclosed fails the turn.
///
/// # Errors
/// Rejects stale transcript, turn, source or processor authority.
pub async fn compose_personal_message_with_horizon_and_recall(
    composer: &mut PersonalUiaComposer,
    connection: Arc<HostConnection>,
    horizon: AssistantSubmitHorizon,
    message: PersonalForegroundMessage,
    max_history_bytes: NonZeroU64,
    cancel: CancelToken,
    recall: Option<PersonalForegroundRecall>,
) -> CoreResult<Option<PersonalForegroundReceipt>> {
    compose_personal_message_with_horizon_and_disclosure(
        composer,
        connection,
        horizon,
        message,
        max_history_bytes,
        cancel,
        PersonalForegroundDisclosure {
            recall: recall.map(Into::into),
            persona: None,
            data: Vec::new(),
        },
    )
    .await
}

/// Compose from the authenticated horizon with independently authorized context.
pub async fn compose_personal_message_with_horizon_and_disclosure(
    composer: &mut PersonalUiaComposer,
    connection: Arc<HostConnection>,
    horizon: AssistantSubmitHorizon,
    message: PersonalForegroundMessage,
    max_history_bytes: NonZeroU64,
    cancel: CancelToken,
    disclosure: PersonalForegroundDisclosure,
) -> CoreResult<Option<PersonalForegroundReceipt>> {
    compose_personal_turn(
        composer,
        connection,
        horizon,
        message,
        max_history_bytes,
        cancel,
        disclosure,
    )
    .await
    .into_receipt()
}

/// Like [`compose_personal_message_with_horizon_and_disclosure`], but keeps
/// apart a turn that certainly stored no reply and one that may have.
pub async fn compose_personal_turn(
    composer: &mut PersonalUiaComposer,
    connection: Arc<HostConnection>,
    horizon: AssistantSubmitHorizon,
    message: PersonalForegroundMessage,
    max_history_bytes: NonZeroU64,
    cancel: CancelToken,
    disclosure: PersonalForegroundDisclosure,
) -> PersonalForegroundOutcome {
    let messages = Arc::new(Mutex::new(DurableMessages::default()));
    let text_digest = ContentDigest::of(message.text.as_bytes());
    let end = compose_message(
        composer,
        HostTurnAuthority {
            connection,
            horizon: Some(horizon),
            messages: Some(Arc::clone(&messages)),
            max_history_bytes,
        },
        message,
        disclosure,
        cancel,
    )
    .await;
    let Ok(DurableMessages {
        writer,
        user,
        assistant,
        replying,
    }) = messages
        .lock()
        .map(|mut messages| std::mem::take(&mut *messages))
    else {
        return PersonalForegroundOutcome::Uncertain(reconciliation());
    };
    let completed = matches!(end, Ok(TurnOutcome::Completed));
    let (writer, user_message, assistant_message) = match (writer, user, assistant) {
        (Some(writer), Some(user), Some(assistant)) if completed => (writer, user, assistant),
        (_, user, _) => return unconfirmed(replying, user, end),
    };
    let receipt = tokio::task::spawn_blocking(move || {
        writer
            .complete_foreground_receipt(&user_message, &assistant_message, text_digest)
            .ok()?;
        Some(PersonalForegroundReceipt {
            user_message,
            assistant_message,
        })
    })
    .await
    .ok()
    .flatten();
    match receipt {
        Some(receipt) => PersonalForegroundOutcome::Completed(receipt),
        None => PersonalForegroundOutcome::Uncertain(reconciliation()),
    }
}

/// A stored reply without its receipt is not the same as no reply. The output
/// limit also stores a partial reply before the turn goes on.
fn unconfirmed(
    replying: bool,
    user_message: Option<ItemId>,
    end: CoreResult<TurnOutcome>,
) -> PersonalForegroundOutcome {
    if replying {
        PersonalForegroundOutcome::Uncertain(end.err().unwrap_or_else(reconciliation))
    } else {
        PersonalForegroundOutcome::Unanswered { user_message, end }
    }
}

fn reconciliation() -> CoreError {
    CoreError::TurnRejected("personal UIA transcript requires reconciliation".into())
}

async fn compose_message(
    composer: &mut PersonalUiaComposer,
    authority: HostTurnAuthority,
    message: PersonalForegroundMessage,
    disclosure: PersonalForegroundDisclosure,
    cancel: CancelToken,
) -> CoreResult<TurnOutcome> {
    let id = canonical_persistent_uia_user_message_id(
        &composer.binding().instance.key,
        authority.connection.identity(),
        &message.client_message_id,
    )
    .map_err(|_| CoreError::TurnRejected("invalid personal message identity".into()))?;
    let expected_head = message.expected_head;
    let purpose = message.purpose;
    let message = PersonalTurnMessage {
        id,
        text: message.text,
    };
    let recall = match disclosure.recall {
        Some(recall) => Some(
            composer
                .prepare_recall(expected_head, purpose, &message, recall)
                .await?,
        ),
        None => None,
    };
    let persona = match disclosure.persona {
        Some(persona) => Some(
            composer
                .prepare_persona(expected_head, purpose, &message, persona)
                .await?,
        ),
        None => None,
    };
    let data = if disclosure.data.is_empty() {
        None
    } else {
        Some(
            composer
                .prepare_data(expected_head, purpose, &message, disclosure.data)
                .await?,
        )
    };
    composer
        .compose_with_disclosure(
            &authority,
            expected_head,
            purpose,
            message,
            cancel,
            PersonalTurnDisclosure {
                recall,
                persona,
                data,
            },
        )
        .await
}

/// `binding.canonical_session` is the thread session for the composer of a named
/// thread. The host refuses a horizon that covers another conversation.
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
            let writer = tokio::task::spawn_blocking(move || match horizon {
                Some(horizon) => connection
                    .acquire_persistent_uia_writer_with_horizon(admission, target, &horizon),
                None => connection.acquire_persistent_uia_writer(admission, target),
            })
            .await
            .map_err(|_| admission_failed())?
            .map_err(|_| admission_failed())?;
            let writer = Arc::new(writer);
            if let Some(messages) = &self.messages {
                messages.lock().map_err(|_| admission_failed())?.writer = Some(Arc::clone(&writer));
            }
            let lease: Box<dyn PersonalTurnLease> = Box::new(HostTurnLease {
                writer,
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
            writer
                .upgrade()
                .is_some_and(|writer| writer.revalidate().is_ok())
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
        self.append_item(item, None)
    }

    fn append_disclosed_reply<'a>(
        &'a self,
        item: &'a TurnItem,
        gate: PersonalRecallCommitGate,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        self.append_disclosed_reply_until(item, gate, jiff::Timestamp::MAX)
    }

    fn append_disclosed_reply_until<'a>(
        &'a self,
        item: &'a TurnItem,
        gate: PersonalRecallCommitGate,
        expires_at: jiff::Timestamp,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        self.append_item(item, Some((gate, expires_at)))
    }
}

impl HostTurnLease {
    fn append_item<'a>(
        &'a self,
        item: &'a TurnItem,
        gate: Option<(PersonalRecallCommitGate, jiff::Timestamp)>,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        let writer = Arc::clone(&self.writer);
        let item = item.clone();
        let messages = self.messages.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                if let (TurnItem::AssistantMessage(_), Some(messages)) = (&item, &messages) {
                    messages.lock().map_err(|_| transcript_failed())?.replying = true;
                }
                match gate {
                    Some((gate, expires_at)) => {
                        writer.append_disclosed_reply_until(&item, expires_at, |append| {
                            gate(&mut || append().map_err(|_| transcript_failed()))
                                .map_err(|_| harw_session_host::HostError::Revoked)
                        })
                    }
                    None => writer.append_turn(&item),
                }
                .map_err(|_| transcript_failed())?;
                if let Some(messages) = messages {
                    let mut messages = messages.lock().map_err(|_| transcript_failed())?;
                    match item {
                        TurnItem::UserMessage(user) => messages.user = Some(user.id),
                        TurnItem::AssistantMessage(assistant) => {
                            messages.assistant = Some(assistant.id)
                        }
                        _ => {}
                    }
                }
                Ok(())
            })
            .await
            .map_err(|_| transcript_failed())?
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

#[cfg(test)]
mod tests {
    use super::*;

    fn rejected() -> CoreResult<TurnOutcome> {
        Err(CoreError::TurnRejected("fixture".into()))
    }

    #[test]
    fn only_a_turn_that_never_wrote_a_reply_is_certainly_unanswered() {
        for end in [
            Ok(TurnOutcome::Completed),
            Ok(TurnOutcome::Truncated),
            rejected(),
        ] {
            let failed = end.is_err();
            let user = ItemId::new();
            let outcome = unconfirmed(false, Some(user.clone()), end);
            assert!(matches!(
                &outcome,
                PersonalForegroundOutcome::Unanswered { user_message: Some(id), .. }
                    if *id == user
            ));
            // The older entry point reports a missing reply or the error.
            match outcome.into_receipt() {
                Ok(receipt) => assert!(!failed && receipt.is_none()),
                Err(_) => assert!(failed),
            }
        }
        for end in [Ok(TurnOutcome::Truncated), rejected()] {
            let outcome = unconfirmed(true, Some(ItemId::new()), end);
            assert!(matches!(outcome, PersonalForegroundOutcome::Uncertain(_)));
            assert!(outcome.into_receipt().is_err());
        }
    }

    #[test]
    fn a_confirmed_pair_keeps_its_receipt() {
        let receipt = PersonalForegroundReceipt {
            user_message: ItemId::from_str("user-1"),
            assistant_message: ItemId::from_str("assistant-1"),
        };
        assert!(matches!(
            PersonalForegroundOutcome::Completed(receipt).into_receipt(),
            Ok(Some(receipt)) if receipt.assistant_message.as_str() == "assistant-1"
        ));
    }
}
