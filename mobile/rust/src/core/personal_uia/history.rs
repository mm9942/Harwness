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
    recorded_at: Option<jiff::Timestamp>,
    cursor: C,
}

struct PageParts<C> {
    interactive: bool,
    pending: Vec<PendingPart<C>>,
}

impl<C> PageParts<C> {
    #[cfg(test)]
    fn project(
        interactive: bool,
        messages: Vec<AssistantHistoryMessage>,
        cursors: Vec<Option<C>>,
    ) -> Result<(Vec<MobilePersonalUiaMessage>, Self), MobileError> {
        Self::observed(interactive, messages, cursors, None)
    }

    fn observed(
        interactive: bool,
        messages: Vec<AssistantHistoryMessage>,
        cursors: Vec<Option<C>>,
        recorded_at: Option<Vec<jiff::Timestamp>>,
    ) -> Result<(Vec<MobilePersonalUiaMessage>, Self), MobileError> {
        if messages.len() != cursors.len()
            || recorded_at
                .as_ref()
                .is_some_and(|times| times.len() != messages.len())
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
            .enumerate()
            .map(|(index, (message, next))| {
                let timestamp = recorded_at
                    .as_ref()
                    .and_then(|times| times.get(index))
                    .copied();
                parts.push(message, next, timestamp)
            })
            .collect::<Result<_, _>>()?;
        Ok((messages, parts))
    }

    fn push(
        &mut self,
        message: AssistantHistoryMessage,
        next: Option<C>,
        recorded_at: Option<jiff::Timestamp>,
    ) -> Result<MobilePersonalUiaMessage, MobileError> {
        // Old peers may truncate without offering another part.
        if message.text.is_empty()
            || message.text.len() > MAX_ASSISTANT_HISTORY_TEXT_BYTES
            || (next.is_some() && !message.truncated)
        {
            return Err(unavailable());
        }
        let assistant_initiated = message.role == AssistantHistoryRole::Assistant
            && harw_protocol::uia::is_personal_interaction_item_id(&message.id);
        let continuation = next.map(|cursor| {
            let local = SessionId::new();
            let handle = local.as_str().to_owned();
            self.pending.push(PendingPart {
                local,
                item: message.id,
                role: message.role,
                recorded_at,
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
            assistant_initiated,
            linked_alert: false,
            recorded_at: recorded_at.map(|timestamp| timestamp.to_string()),
            note_selector: None,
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
        self.push(message, next, previous.recorded_at)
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

fn alert_index(messages: &[AssistantHistoryMessage], id: &ItemId) -> Result<usize, MobileError> {
    let mut matching = messages.iter().enumerate().filter(|(_, row)| &row.id == id);
    let (index, row) = matching.next().ok_or_else(unavailable)?;
    if row.role != AssistantHistoryRole::Assistant || matching.next().is_some() {
        return Err(unavailable());
    }
    Ok(index)
}

/// Keep only the authenticated visible page. Never retain a submit
/// proof, cursor or earlier pages for note suggestions.
pub(super) struct VisibleNotes {
    pub(super) page: harw_protocol::uia::AssistantHistoryPage,
    selectors: Vec<Option<SessionId>>,
}

fn note_selectors(messages: &mut [MobilePersonalUiaMessage]) -> Vec<Option<SessionId>> {
    messages
        .iter_mut()
        .map(|message| {
            message.note_selector = None;
            if message.truncated
                || message.continuation.is_some()
                || message.text.trim().is_empty()
                || message.text.len() > harw_protocol::uia::ASSISTANT_NOTE_BYTES
            {
                return None;
            }
            let selector = SessionId::new();
            message.note_selector = Some(selector.as_str().to_owned());
            Some(selector)
        })
        .collect()
}

impl VisibleNotes {
    pub(super) fn item(&self, selector: &str) -> Option<&str> {
        let index = self
            .selectors
            .iter()
            .position(|candidate| candidate.as_ref().is_some_and(|id| id.as_str() == selector))?;
        self.page.messages.get(index).map(|row| row.id.as_str())
    }
}

impl MobilePersonalUiaVisit {
    pub(super) fn invalidate_note_page(&self) {
        if let Ok(mut page) = self.visible_notes.lock() {
            *page = None;
        }
    }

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
        self.read_page_targeted(older, interactive, None).await
    }

    pub(super) async fn read_page_targeted(
        &self,
        older: bool,
        interactive: bool,
        target: Option<ItemId>,
    ) -> Result<MobilePersonalUiaConversationPage, MobileError> {
        let history = Arc::clone(&self.history);
        let revision = self.config_revision;
        let cycle = Arc::clone(&self.cycle);
        self.invalidate_inbox_page();
        self.invalidate_note_page();
        let ((history, lane, through, notes), _slot) = self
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
                    let (page, can_submit, recorded_at) = match &mut channel {
                        Channel::History(connection) => {
                            let page = connection
                                .history_with_observations(
                                    &reader.expected,
                                    revision,
                                    before.as_ref(),
                                    limit,
                                    &cancellation,
                                )
                                .await
                                .map_err(|_| unavailable())?;
                            (page.page, false, page.recorded_at)
                        }
                        Channel::Conversation(connection) => {
                            let page = connection
                                .history_with_observations(
                                    &reader.expected,
                                    revision,
                                    before.as_ref(),
                                    limit,
                                    &cancellation,
                                )
                                .await
                                .map_err(|_| unavailable())?;
                            (
                                page.page.history,
                                !older && page.page.can_submit && connection.can_submit(),
                                page.recorded_at,
                            )
                        }
                    };
                    if cancellation.is_cancelled() {
                        return Err(MobileError::Disconnected);
                    }
                    cycle.lock().map_err(|_| unavailable())?.observe_page(
                        older,
                        can_submit,
                        &page.messages,
                    );
                    let through = page
                        .messages
                        .last()
                        .filter(|_| !older)
                        .map(|row| row.id.clone());
                    let linked = target
                        .as_ref()
                        .map(|id| alert_index(&page.messages, id))
                        .transpose()?;
                    let visible = harw_protocol::uia::AssistantHistoryPage {
                        instance: reader.expected.clone(),
                        config_revision: revision,
                        messages: page.messages.clone(),
                        next: None,
                        submit_proof: None,
                    };
                    let (mut messages, parts) = PageParts::observed(
                        interactive,
                        page.messages,
                        page.continuations,
                        recorded_at,
                    )?;
                    if let Some(position) = linked {
                        messages
                            .get_mut(position)
                            .ok_or_else(unavailable)?
                            .linked_alert = true;
                    }
                    let selectors = note_selectors(&mut messages);
                    let notes = VisibleNotes {
                        page: visible,
                        selectors,
                    };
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
                    Ok((history, lane, through, notes))
                },
            )
            .await?;
        let can_submit = self.publish_history(lane)?;
        *self.inbox_page.lock().map_err(|_| unavailable())? = through.map(Arc::new);
        publish(&self.visible_notes, Some(Arc::new(notes)), || {
            self.reader.current()
        })?;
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
    fn only_a_complete_item_on_the_exact_current_page_can_supply_a_note_selector()
    -> Result<(), MobileError> {
        let (mut rows, _) = PageParts::<u8>::project(
            false,
            vec![message("stable", false), message("partial", true)],
            vec![None, Some(3)],
        )?;
        let first = note_selectors(&mut rows);
        assert!(rows.get(1).is_some_and(|item| item.note_selector.is_none()));
        let selector = rows
            .first()
            .and_then(|item| item.note_selector.clone())
            .ok_or_else(unavailable)?;
        assert_ne!(selector, "stable");
        assert_eq!(
            first
                .first()
                .and_then(Option::as_ref)
                .map(SessionId::as_str),
            Some(selector.as_str())
        );
        let second = note_selectors(&mut rows);
        assert!(!second.iter().flatten().any(|id| id.as_str() == selector));
        Ok(())
    }

    #[test]
    fn original_message_time_survives_parts_and_never_comes_from_the_phone()
    -> Result<(), MobileError> {
        let instant = jiff::Timestamp::UNIX_EPOCH;
        let (rows, mut parts) = PageParts::observed(
            false,
            vec![message("a", true)],
            vec![Some(1u8)],
            Some(vec![instant]),
        )?;
        let first = rows.first().ok_or_else(unavailable)?;
        assert_eq!(first.recorded_at, Some(instant.to_string()));
        let handle = first.continuation.as_deref().ok_or_else(unavailable)?;
        let pending = parts.take(handle, false)?;
        let next = parts.advance(pending, message("a", false), None)?;
        assert_eq!(next.recorded_at, first.recorded_at);
        let (legacy, _) = PageParts::<u8>::project(false, vec![message("a", false)], vec![None])?;
        assert!(legacy.first().is_some_and(|row| row.recorded_at.is_none()));
        assert!(
            PageParts::<u8>::observed(false, vec![message("a", false)], vec![None], Some(vec![]))
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn alert_links_require_one_exact_visible_assistant_message() {
        let target = ItemId::from_str("reply");
        let mut row = message("reply", false);
        row.role = AssistantHistoryRole::Assistant;
        assert_eq!(
            alert_index(std::slice::from_ref(&row), &target).ok(),
            Some(0)
        );
        assert!(alert_index(&[], &target).is_err());
        assert!(alert_index(&[message("other", false)], &target).is_err());
        row.role = AssistantHistoryRole::User;
        assert!(alert_index(&[row], &target).is_err());
        assert!(alert_index(&[message("reply", false), message("reply", false)], &target).is_err());
    }

    #[test]
    fn only_a_canonical_assistant_item_is_marked_as_an_opening() -> Result<(), MobileError> {
        let id = format!("uia-opening-v1-{}", "a".repeat(64));
        let mut user = message(&id, false);
        user.role = AssistantHistoryRole::User;
        let (rows, _) = PageParts::<u8>::project(
            false,
            vec![
                message(&id, false),
                message("uia-opening-v1-invalid", false),
                user,
            ],
            vec![None; 3],
        )?;
        assert_eq!(
            rows.iter()
                .map(|row| row.assistant_initiated)
                .collect::<Vec<_>>(),
            [true, false, false]
        );
        Ok(())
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
