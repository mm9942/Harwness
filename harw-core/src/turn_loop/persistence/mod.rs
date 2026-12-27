//! Transcript and title-seed persistence helpers.

use super::*;

/// Persistiert das zuletzt angehängte History-Item über den `StateStore`.
///
/// Emits a `transcript.persist` debug event with `records_written = 1` when a
/// record is actually saved, or `records_written = 0` when the history is empty.
/// Never logs the content of the record (redaction-by-default).
pub(super) async fn persist_last(session: &AgentSession, store: &dyn StateStore) -> CoreResult<()> {
    if let Some(item) = session.history().last() {
        store
            .save_turn(session.id(), item)
            .await
            .map_err(|error| state_store_error(error, "persistence"))?;
        tracing::debug!(records_written = 1u64, "transcript.persist");
    } else {
        tracing::debug!(records_written = 0u64, "transcript.persist");
    }
    Ok(())
}

pub(super) async fn persist_title_seed_last(
    session: &AgentSession,
    store: &dyn StateStore,
) -> CoreResult<Option<harw_session_store::title_seed::TitleSeedLocation>> {
    let Some(item) = session.history().last() else {
        return Ok(None);
    };
    store
        .save_title_seed_item(session.id(), item)
        .await
        .map_err(|error| state_store_error(error, "persistence"))
}

pub(super) async fn bind_title_user(
    store: &dyn StateStore,
    ctx: &TurnInputContext,
    user: Option<harw_session_store::title_seed::TitleSeedLocation>,
) {
    if store
        .attach_title_seed_user(&ctx.session_id, &ctx.turn_id, user)
        .await
        .is_err()
    {
        tracing::warn!("title source user origin was not confirmed");
    }
}

pub(super) async fn settle_title_seed_failure(
    store: &dyn StateStore,
    ctx: &TurnInputContext,
    result: &CoreResult<TurnOutcome>,
) {
    let known_not_completed = !matches!(
        result,
        Ok(TurnOutcome::Completed
            | TurnOutcome::AwaitingApproval { .. }
            | TurnOutcome::AwaitingChild { .. })
    );
    if known_not_completed
        && store
            .finish_title_seed(&ctx.session_id, &ctx.turn_id, false, None)
            .await
            .is_err()
    {
        tracing::warn!("title source terminal state was not confirmed");
    }
}

pub(super) fn state_store_error(error: StateStoreError, operation_name: &str) -> CoreError {
    match error {
        StateStoreError::PoisonedMutex { operation } => CoreError::TurnRejected(format!(
            "state store {operation_name} failed during {operation}"
        )),
        StateStoreError::SessionStore(error) => CoreError::SessionStore(error),
        StateStoreError::SequenceExhausted { session } => CoreError::TurnRejected(format!(
            "state store {operation_name} failed: transcript sequence exhausted for session {}",
            session.as_str()
        )),
    }
}

/// Keep the last failed prompt understandable after an embedded client restarts.
/// Only fixed messages may enter the transcript. In particular, authentication
/// failures can contain server-controlled text and transport diagnostics.
pub(super) fn model_failure_notice(error: &CoreError) -> Option<&'static str> {
    use crate::model::ModelError;
    let CoreError::Model(failure) = error else {
        return None;
    };
    Some(match failure {
        ModelError::Cancelled => return None,
        ModelError::EmptyResponse => "The model returned no visible answer.",
        ModelError::Auth { .. } => "The provider rejected the credentials for this request.",
        ModelError::QuotaExceeded { .. } => "The provider reported that the quota is exhausted.",
        ModelError::RateLimited { .. }
        | ModelError::Transient {
            status: Some(429), ..
        } => "The provider temporarily limited requests.",
        ModelError::Timeout { .. } => "The model request timed out.",
        _ => "The model request failed before a complete reply was available.",
    })
}

/// The fixed notice for images that were refused for good, see
/// `ConversationHistory::refused_images_notice`. `RequestFailed` carries no HTTP
/// status, so an unrelated permanent refusal such as an unknown model name is
/// treated the same way; it only concerns images that wait for an answer. Only
/// the typed `ImageLimit` reaches older images, and the images sent with the
/// refused message are kept as long as older ones can go first. Provider text
/// never enters the transcript; the failure event still carries it.
pub(super) fn rejected_images_notice(
    error: &CoreError,
    images: crate::history::RefusedImages,
) -> Option<&'static str> {
    use crate::model::ModelError;
    let CoreError::Model(failure) = error else {
        return None;
    };
    match failure {
        ModelError::ImageLimit { .. } if images.older => {
            Some(crate::history::ANSWERED_IMAGES_NOTICE)
        }
        ModelError::RequestFailed(_)
        | ModelError::ContextLength { .. }
        | ModelError::ImageLimit { .. } => images.waiting,
        _ => None,
    }
}
