//! One request's visible text, retained only for an explicit user stop.

use super::{
    AgentSession, Arc, CancelReason, CoreResult, ModelRequest, Mutex, PoisonError, StateStore,
    TurnEvent, TurnHandle, cancel_owned_background_children, emit, persist_last,
};
use crate::stream::{ModelStreamEvent, StreamSink};

pub(super) struct PartialReply(Option<Arc<Mutex<Option<String>>>>);

impl PartialReply {
    // Wrap only the live sink the request already has. Do not enable streaming
    // or collect provider reasoning, tool arguments, or private compose text.
    pub(super) fn attach(request: &mut ModelRequest, personal: bool) -> Self {
        if personal {
            return Self(None);
        }
        let Some(live) = request.stream.take() else {
            return Self(None);
        };
        let open = Arc::new(Mutex::new(Some(String::new())));
        let capture = Arc::clone(&open);
        request.stream = Some(StreamSink::new(move |event| {
            let mut state = capture.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(text) = state.as_mut() else {
                return;
            };
            if let ModelStreamEvent::TextDelta(delta) = &event {
                text.push_str(delta);
            }
            live.emit(event);
        }));
        Self(Some(open))
    }

    // Close before awaiting a write. A provider may still hold a cloned sink.
    pub(super) fn close(&self) -> Option<String> {
        self.0
            .as_ref()?
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .filter(|text| !text.is_empty())
    }
}

async fn save_item(
    session: &AgentSession,
    store: &dyn StateStore,
    handle: &TurnHandle,
) -> CoreResult<()> {
    if let Err(error) = persist_last(session, store).await {
        cancel_owned_background_children(session, CancelReason::User);
        return Err(error);
    }
    if let Some(item) = session.history().last().cloned() {
        emit(
            session,
            TurnEvent::ItemAdded {
                turn_id: handle.turn_id.clone(),
                item,
            },
        );
    }
    Ok(())
}

pub(super) async fn record_user_stop(
    session: &mut AgentSession,
    store: &dyn StateStore,
    handle: &TurnHandle,
    partial: Option<String>,
) -> CoreResult<()> {
    // Never label the interrupted reply as a completed final answer.
    if let Some(text) = partial {
        session.history_mut().push_assistant_text(text, None);
        save_item(session, store, handle).await?;
    }
    session
        .history_mut()
        .push_error(crate::history::CANCELLED_TURN_NOTICE, false);
    save_item(session, store, handle).await
}
