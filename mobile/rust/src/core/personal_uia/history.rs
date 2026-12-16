//! One live page per visit. Only random, page-local handles cross UniFFI.

use std::{
    num::NonZeroU16,
    sync::{Arc, Mutex},
    time::Duration,
};

use harw_protocol::uia::{
    AssistantHistoryMessage, AssistantHistoryRole, MAX_ASSISTANT_HISTORY_PAGE_MESSAGES,
    MAX_ASSISTANT_HISTORY_TEXT_BYTES,
};
use harw_session_remote::{
    AssistantHistoryConnection, AssistantHistoryCursor, AssistantHistoryPartCursor,
};
use harw_types::{ItemId, SessionId};

use super::{
    ConversationLane, MobileError, MobilePersonalUiaConversationPage, MobilePersonalUiaHistoryPage,
    MobilePersonalUiaMessage, MobilePersonalUiaMessageRole, MobilePersonalUiaVisit,
    PersonalUiaCarrier, PersonalUiaLane, unavailable,
};

enum Channel {
    History(PersonalUiaCarrier<AssistantHistoryConnection>),
    Conversation(ConversationLane),
}

pub(super) struct HistoryLane {
    channel: Channel,
    before: Option<AssistantHistoryCursor>,
    parts: PageParts<AssistantHistoryPartCursor>,
    // Only the explicit newest conversation page can grant this. A part
    // response must never turn a read-only or older page into a composer.
    submit_reviewed: bool,
}

impl HistoryLane {
    pub(super) fn sender(&self) -> Result<&ConversationLane, MobileError> {
        match &self.channel {
            Channel::Conversation(connection) if self.submit_reviewed => Ok(connection),
            _ => Err(unavailable()),
        }
    }

    pub(super) fn can_submit(&self) -> bool {
        self.sender()
            .is_ok_and(|connection| connection.can_submit())
    }

    pub(super) fn into_sender(self) -> Result<ConversationLane, MobileError> {
        match self.channel {
            Channel::Conversation(connection) if self.submit_reviewed => Ok(connection),
            _ => Err(unavailable()),
        }
    }
}

struct PendingPart<C> {
    local: SessionId,
    item: ItemId,
    role: AssistantHistoryRole,
    cursor: C,
}

struct PageParts<C> {
    interactive: bool,
    pending: Vec<PendingPart<C>>,
}

impl<C> PageParts<C> {
    fn project(
        interactive: bool,
        messages: Vec<AssistantHistoryMessage>,
        cursors: Vec<Option<C>>,
    ) -> Result<(Vec<MobilePersonalUiaMessage>, Self), MobileError> {
        if messages.len() != cursors.len()
            || messages.len() > usize::from(MAX_ASSISTANT_HISTORY_PAGE_MESSAGES)
        {
            return Err(unavailable());
        }
        let mut parts = Self {
            interactive,
            pending: Vec::new(),
        };
        let messages = messages
            .into_iter()
            .zip(cursors)
            .map(|(message, next)| parts.push(message, next))
            .collect::<Result<_, _>>()?;
        Ok((messages, parts))
    }

    fn push(
        &mut self,
        message: AssistantHistoryMessage,
        next: Option<C>,
    ) -> Result<MobilePersonalUiaMessage, MobileError> {
        // Old peers may truncate without offering another part.
        if message.text.is_empty()
            || message.text.len() > MAX_ASSISTANT_HISTORY_TEXT_BYTES
            || (next.is_some() && !message.truncated)
        {
            return Err(unavailable());
        }
        let continuation = next.map(|cursor| {
            let local = SessionId::new();
            let handle = local.as_str().to_owned();
            self.pending.push(PendingPart {
                local,
                item: message.id,
                role: message.role,
                cursor,
            });
            handle
        });
        Ok(MobilePersonalUiaMessage {
            role: match message.role {
                AssistantHistoryRole::User => MobilePersonalUiaMessageRole::User,
                AssistantHistoryRole::Assistant => MobilePersonalUiaMessageRole::Assistant,
            },
            text: message.text,
            truncated: message.truncated,
            continuation,
        })
    }

    fn retain(&self, has_older: bool, can_submit: bool) -> bool {
        has_older || !self.pending.is_empty() || (self.interactive && can_submit)
    }

    fn take(&mut self, id: &str, interactive: bool) -> Result<PendingPart<C>, MobileError> {
        if self.interactive != interactive {
            return Err(unavailable());
        }
        let index = self
            .pending
            .iter()
            .position(|part| part.local.as_str() == id)
            .ok_or_else(unavailable)?;
        Ok(self.pending.swap_remove(index))
    }

    fn advance(
        &mut self,
        previous: PendingPart<C>,
        message: AssistantHistoryMessage,
        next: Option<C>,
    ) -> Result<MobilePersonalUiaMessage, MobileError> {
        if message.id != previous.item || message.role != previous.role {
            return Err(unavailable());
        }
        self.push(message, next)
    }
}

// The caller still owns the operation permit when the runtime replies.
// Retirement cancels the reader before clearing this same slot. A late
// reply must neither revive the page nor displace a newer one.
fn publish<L>(
    slot: &Mutex<Option<L>>,
    next: Option<L>,
    current: impl FnOnce() -> bool,
) -> Result<(), MobileError> {
    let mut state = slot.lock().map_err(|_| unavailable())?;
    if state.is_some() || !current() {
        return Err(MobileError::Disconnected);
    }
    *state = next;
    Ok(())
}

impl MobilePersonalUiaVisit {
    fn publish_history(&self, lane: HistoryLane) -> Result<bool, MobileError> {
        let can_submit = lane.can_submit();
        let keep = lane.parts.retain(lane.before.is_some(), can_submit);
        publish(&self.history, keep.then_some(lane), || {
            self.reader.current()
        })?;
        Ok(can_submit)
    }

    pub(super) async fn read_page(
        &self,
        older: bool,
        interactive: bool,
    ) -> Result<MobilePersonalUiaConversationPage, MobileError> {
        let history = Arc::clone(&self.history);
        let revision = self.config_revision;
        let cycle = Arc::clone(&self.cycle);
        let ((history, lane), _slot) = self
            .reader
            .run_exclusive(
                PersonalUiaLane::Conversation,
                Duration::from_secs(45),
                move |reader, deadline, cancellation| async move {
                    let (mut channel, before) = if older {
                        let mut state = history.lock().map_err(|_| unavailable())?;
                        if !state.as_ref().is_some_and(|lane| {
                            lane.parts.interactive == interactive && lane.before.is_some()
                        }) {
                            return Err(unavailable());
                        }
                        let lane = state.take().ok_or_else(unavailable)?;
                        (lane.channel, lane.before)
                    } else {
                        // Release the prior slot and all its handles before a fresh dial.
                        drop(history.lock().map_err(|_| unavailable())?.take());
                        let channel = if interactive {
                            Channel::Conversation(
                                reader
                                    .carrier(reader.shared.dialer.connect_assistant_conversation(
                                        &reader.route,
                                        &reader.profile,
                                        &reader.local,
                                        deadline,
                                        &cancellation,
                                    ))
                                    .await?,
                            )
                        } else {
                            Channel::History(
                                reader
                                    .carrier(reader.shared.dialer.connect_assistant_history(
                                        &reader.route,
                                        &reader.profile,
                                        &reader.local,
                                        deadline,
                                        &cancellation,
                                    ))
                                    .await?,
                            )
                        };
                        (channel, None)
                    };
                    if !reader.current() {
                        return Err(MobileError::Disconnected);
                    }
                    let limit = NonZeroU16::new(MAX_ASSISTANT_HISTORY_PAGE_MESSAGES)
                        .ok_or_else(unavailable)?;
                    let (page, can_submit) = match &mut channel {
                        Channel::History(connection) => {
                            let page = connection
                                .history_with_parts(
                                    &reader.expected,
                                    revision,
                                    before.as_ref(),
                                    limit,
                                    &cancellation,
                                )
                                .await
                                .map_err(|_| unavailable())?;
                            (page, false)
                        }
                        Channel::Conversation(connection) => {
                            let page = connection
                                .history_with_parts(
                                    &reader.expected,
                                    revision,
                                    before.as_ref(),
                                    limit,
                                    &cancellation,
                                )
                                .await
                                .map_err(|_| unavailable())?;
                            (
                                page.history,
                                !older && page.can_submit && connection.can_submit(),
                            )
                        }
                    };
                    if cancellation.is_cancelled() {
                        return Err(MobileError::Disconnected);
                    }
                    cycle
                        .lock()
                        .map_err(|_| unavailable())?
                        .observe_page(older, can_submit, &page.messages);
                    let (messages, parts) =
                        PageParts::project(interactive, page.messages, page.continuations)?;
                    let history = MobilePersonalUiaHistoryPage {
                        messages,
                        has_older: page.next.is_some(),
                    };
                    let lane = HistoryLane {
                        channel,
                        before: page.next,
                        parts,
                        submit_reviewed: can_submit,
                    };
                    Ok((history, lane))
                },
            )
            .await?;
        let can_submit = self.publish_history(lane)?;
        Ok(MobilePersonalUiaConversationPage {
            history,
            can_submit,
        })
    }

    pub(super) async fn read_part(
        &self,
        continuation: String,
        interactive: bool,
    ) -> Result<MobilePersonalUiaMessage, MobileError> {
        let history = Arc::clone(&self.history);
        let revision = self.config_revision;
        let ((result, lane), _slot) = self
            .reader
            .run_exclusive(
                PersonalUiaLane::Conversation,
                Duration::from_secs(45),
                move |reader, _, cancellation| async move {
                    let (mut lane, pending) = {
                        let mut state = history.lock().map_err(|_| unavailable())?;
                        let pending = state
                            .as_mut()
                            .ok_or_else(unavailable)?
                            .parts
                            .take(&continuation, interactive)?;
                        (state.take().ok_or_else(unavailable)?, pending)
                    };
                    // The carrier belongs exclusively to this in-flight read.
                    // No lock spans the RPC, and a failed read cannot reinstall it.
                    if !reader.current() {
                        return Err(MobileError::Disconnected);
                    }
                    let part = match &lane.channel {
                        Channel::History(connection) => {
                            connection
                                .history_part(
                                    &reader.expected,
                                    revision,
                                    &pending.cursor,
                                    &cancellation,
                                )
                                .await
                        }
                        Channel::Conversation(connection) => {
                            connection
                                .history_part(
                                    &reader.expected,
                                    revision,
                                    &pending.cursor,
                                    &cancellation,
                                )
                                .await
                        }
                    }
                    .map_err(|_| unavailable())?;
                    if cancellation.is_cancelled() {
                        return Err(MobileError::Disconnected);
                    }
                    let message = lane.parts.advance(pending, part.message, part.next)?;
                    Ok((message, lane))
                },
            )
            .await?;
        self.publish_history(lane)?;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(id: &str, truncated: bool) -> AssistantHistoryMessage {
        AssistantHistoryMessage {
            id: ItemId::from_str(id),
            role: AssistantHistoryRole::Assistant,
            text: "section".into(),
            truncated,
        }
    }

    #[test]
    fn local_parts_rotate_independently_and_reject_other_pages_and_lanes() -> Result<(), MobileError>
    {
        let page = || {
            PageParts::project(
                true,
                vec![message("first", true), message("second", true)],
                vec![Some("remote-a"), Some("remote-b")],
            )
        };
        let (rows, mut parts) = page()?;
        let first = rows
            .first()
            .and_then(|row| row.continuation.as_deref())
            .ok_or_else(unavailable)?;
        let second = rows
            .last()
            .and_then(|row| row.continuation.as_deref())
            .ok_or_else(unavailable)?;
        assert_ne!(first, second);
        let (_, mut replacement) = page()?;
        assert!(replacement.take(first, true).is_err());
        assert!(parts.take(first, false).is_err());
        assert!(parts.take("first", true).is_err());
        assert!(parts.take("remote-a", true).is_err());

        let pending = parts.take(first, true)?;
        assert_eq!(pending.cursor, "remote-a");
        let more = parts.advance(pending, message("first", true), Some("remote-c"))?;
        let next = more.continuation.as_deref().ok_or_else(unavailable)?;
        assert_ne!(first, next);
        assert!(parts.take(first, true).is_err());
        assert_eq!(parts.take(second, true)?.cursor, "remote-b");
        assert!(parts.retain(false, false));
        let pending = parts.take(next, true)?;
        assert_eq!(pending.cursor, "remote-c");
        let last = parts.advance(pending, message("first", false), None)?;
        assert!(!last.truncated && last.continuation.is_none());
        assert!(!parts.retain(false, false));
        assert!(parts.retain(true, false));
        assert!(parts.retain(false, true));
        Ok(())
    }

    #[test]
    fn legacy_truncation_and_read_only_parts_never_grant_submission() -> Result<(), MobileError> {
        let (rows, mut parts) = PageParts::project(
            false,
            vec![
                message("legacy", true),
                message("complete", false),
                message("read", true),
            ],
            vec![None, None, Some(1u8)],
        )?;
        let legacy = rows.first().ok_or_else(unavailable)?;
        assert!(legacy.truncated && legacy.continuation.is_none());
        assert!(
            rows.get(1)
                .is_some_and(|row| !row.truncated && row.continuation.is_none())
        );
        let handle = rows
            .last()
            .and_then(|row| row.continuation.as_deref())
            .ok_or_else(unavailable)?;
        assert!(parts.take(handle, true).is_err());
        let pending = parts.take(handle, false)?;
        let last = parts.advance(pending, message("read", false), None)?;
        assert!(last.continuation.is_none());
        assert!(!parts.retain(false, true));
        assert!(parts.retain(true, false));
        Ok(())
    }

    #[test]
    fn history_part_rejects_misaligned_cursors_and_changed_messages() -> Result<(), MobileError> {
        assert!(PageParts::<u8>::project(false, vec![message("a", true)], vec![]).is_err());
        assert!(PageParts::project(false, vec![], vec![Some(1u8)]).is_err());
        assert!(PageParts::project(false, vec![message("a", false)], vec![Some(1u8)]).is_err());
        let mut wrong_role = message("a", false);
        wrong_role.role = AssistantHistoryRole::User;
        let mut empty = message("a", false);
        empty.text.clear();
        let mut huge = message("a", false);
        huge.text = "ü".repeat(MAX_ASSISTANT_HISTORY_TEXT_BYTES / 2 + 1);
        for reply in [wrong_role, message("b", false), empty, huge] {
            let (rows, mut parts) =
                PageParts::project(false, vec![message("a", true)], vec![Some(1u8)])?;
            let handle = rows
                .first()
                .and_then(|row| row.continuation.as_deref())
                .ok_or_else(unavailable)?;
            let pending = parts.take(handle, false)?;
            assert!(parts.advance(pending, reply, None).is_err());
            assert!(parts.take(handle, false).is_err());
        }
        Ok(())
    }

    #[test]
    fn late_page_delivery_cannot_revive_a_visit_or_overwrite_a_newer_page()
    -> Result<(), MobileError> {
        let state = Mutex::new(None);
        assert!(publish(&state, Some(1), || false).is_err());
        assert!(state.lock().map_err(|_| unavailable())?.is_none());
        publish(&state, Some(2), || true)?;
        assert!(publish(&state, Some(1), || true).is_err());
        assert_eq!(*state.lock().map_err(|_| unavailable())?, Some(2));
        Ok(())
    }
}
