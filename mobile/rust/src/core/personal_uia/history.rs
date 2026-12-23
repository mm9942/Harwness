//! One live page per visit. Only random, page-local handles cross UniFFI.

use std::{
    num::NonZeroU16,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use harw_protocol::uia::{
    AssistantHistoryMessage, AssistantHistoryRole, AssistantHistoryV2Message, AssistantUsedTool,
    MAX_ASSISTANT_HISTORY_PAGE_MESSAGES, MAX_ASSISTANT_HISTORY_TEXT_BYTES,
};
use harw_session_remote::{
    AssistantConversationV2Page, AssistantHistoryConnection, AssistantHistoryCursor,
    AssistantHistoryPageWithParts, AssistantHistoryPartCursor, AssistantHistoryV2Cursor,
    AssistantHistoryV2PartCursor, ConnectCancellation, ConnectFailureKind,
};
use harw_types::{ItemId, SessionId, ThreadId};

use super::{
    ChoiceLane, ConversationLane, MobileError, MobilePersonalUiaConversationPage,
    MobilePersonalUiaHistoryPage, MobilePersonalUiaMessage, MobilePersonalUiaMessageFiles,
    MobilePersonalUiaMessageRole, MobilePersonalUiaVisit, MobileUsedTool, PersonalUiaCarrier,
    PersonalUiaLane, PersonalUiaReader, slots, unavailable,
};

/// The negotiated conversation version. Only the second carries a choice.
pub(super) enum Sender {
    First(ConversationLane),
    Second(ChoiceLane),
}

impl Sender {
    fn can_submit(&self) -> bool {
        match self {
            Self::First(connection) => connection.can_submit(),
            Self::Second(connection) => connection.can_submit(),
        }
    }

    pub(super) fn can_stop_submit(&self) -> bool {
        match self {
            Self::First(connection) => connection.can_stop_submit(),
            Self::Second(connection) => connection.can_stop_submit(),
        }
    }
}

enum Channel {
    History(PersonalUiaCarrier<AssistantHistoryConnection>),
    Conversation(Sender),
}

// A cursor belongs to the connection that issued it. One of the other version
// is an error and never a read from the start.
enum PageCursor {
    First(AssistantHistoryCursor),
    Second(AssistantHistoryV2Cursor),
}

impl PageCursor {
    fn first(cursor: Option<&Self>) -> Result<Option<&AssistantHistoryCursor>, MobileError> {
        match cursor {
            None => Ok(None),
            Some(Self::First(cursor)) => Ok(Some(cursor)),
            Some(Self::Second(_)) => Err(unavailable()),
        }
    }

    fn second(cursor: Option<&Self>) -> Result<Option<&AssistantHistoryV2Cursor>, MobileError> {
        match cursor {
            None => Ok(None),
            Some(Self::Second(cursor)) => Ok(Some(cursor)),
            Some(Self::First(_)) => Err(unavailable()),
        }
    }
}

enum PartCursor {
    First(AssistantHistoryPartCursor),
    Second(AssistantHistoryV2PartCursor),
}

/// One page of either version, before its local handles are made.
struct ReadPage {
    messages: Vec<AssistantHistoryMessage>,
    continuations: Vec<Option<PartCursor>>,
    next: Option<PageCursor>,
    recorded_at: Option<Vec<jiff::Timestamp>>,
    /// One slot per message, or empty for the first version.
    files: Vec<Option<Arc<MobilePersonalUiaMessageFiles>>>,
    /// Like `files`. None is unknown.
    tools: Vec<Option<Vec<AssistantUsedTool>>>,
}

impl ReadPage {
    fn first(
        page: AssistantHistoryPageWithParts,
        recorded_at: Option<Vec<jiff::Timestamp>>,
    ) -> Self {
        Self {
            messages: page.messages,
            continuations: page
                .continuations
                .into_iter()
                .map(|cursor| cursor.map(PartCursor::First))
                .collect(),
            next: page.next.map(PageCursor::First),
            recorded_at,
            files: Vec::new(),
            tools: Vec::new(),
        }
    }

    fn second(page: AssistantConversationV2Page) -> Self {
        let recorded_at = recorded_times(&page.messages);
        let mut messages = Vec::with_capacity(page.messages.len());
        let mut files = Vec::with_capacity(page.messages.len());
        let mut tools = Vec::with_capacity(page.messages.len());
        for row in page.messages {
            files.push(slots::message_files(
                &row.id,
                row.attachment_count,
                row.attachments,
            ));
            tools.push(row.tools);
            messages.push(AssistantHistoryMessage {
                id: row.id,
                role: row.role,
                text: row.text,
                truncated: row.truncated,
            });
        }
        Self {
            recorded_at,
            messages,
            files,
            tools,
            continuations: page
                .continuations
                .into_iter()
                .map(|cursor| cursor.map(PartCursor::Second))
                .collect(),
            next: page.next.map(PageCursor::Second),
        }
    }
}

/// The page takes all times or none, so one unknown time leaves all unknown.
fn recorded_times(rows: &[AssistantHistoryV2Message]) -> Option<Vec<jiff::Timestamp>> {
    rows.iter().map(|row| row.recorded_at).collect()
}

enum DialFailure {
    Older,
    Other(MobileError),
}

impl From<MobileError> for DialFailure {
    fn from(error: MobileError) -> Self {
        Self::Other(error)
    }
}

/// An older host refuses the unknown hello, or a partial negotiation leaves
/// the route unsupported. Nothing else proves an older server, a network
/// fault in particular does not.
fn older_server(kind: ConnectFailureKind) -> bool {
    matches!(
        kind,
        ConnectFailureKind::AuthorityDenied | ConnectFailureKind::UnsupportedRoute
    )
}

/// The dialer retires the second version while the managed enrollment and the
/// link disagree, but the first version still works. That is no older server.
fn first_version_only(reader: &PersonalUiaReader) -> bool {
    #[cfg(all(unix, feature = "android-vpn"))]
    {
        reader
            .shared
            .dialer
            .managed_for(&reader.profile, &reader.local)
            .is_some()
            != reader.link.backend.managed_rollover()
    }
    #[cfg(not(all(unix, feature = "android-vpn")))]
    {
        let _ = reader;
        false
    }
}

/// Dial the second version first. Only its answered refusal leads to the first
/// one and is remembered for this visit. Every other failure ends the read.
async fn open_sender(
    reader: &PersonalUiaReader,
    first_version: &AtomicBool,
    deadline: tokio::time::Instant,
    cancellation: &ConnectCancellation,
) -> Result<Sender, MobileError> {
    if !first_version.load(Ordering::Acquire) && !first_version_only(reader) {
        let dial = reader.shared.dialer.connect_assistant_conversation_v2(
            &reader.route,
            &reader.profile,
            &reader.local,
            reader.link.backend.managed_rollover(),
            deadline,
            cancellation,
        );
        let opened = PersonalUiaCarrier::open_classified(
            &reader.shared,
            || reader.current(),
            dial,
            |error| {
                if older_server(error.kind()) {
                    DialFailure::Older
                } else {
                    DialFailure::Other(unavailable())
                }
            },
        )
        .await;
        // A refused dial has already returned its carrier slot here.
        match opened {
            Ok(connection) => return Ok(Sender::Second(connection)),
            Err(DialFailure::Other(error)) => return Err(error),
            Err(DialFailure::Older) => first_version.store(true, Ordering::Release),
        }
    }
    reader
        .carrier(reader.shared.dialer.connect_assistant_conversation(
            &reader.route,
            &reader.profile,
            &reader.local,
            deadline,
            cancellation,
        ))
        .await
        .map(Sender::First)
}

pub(super) struct HistoryLane {
    channel: Channel,
    before: Option<PageCursor>,
    parts: PageParts<PartCursor>,
    // Only the explicit newest conversation page can grant this. A part
    // response must never turn a read-only or older page into a composer.
    submit_reviewed: bool,
    /// The named conversation or conversation of a project of this page. None
    /// is the main conversation.
    thread: Option<ThreadId>,
}

impl HistoryLane {
    pub(super) fn thread(&self) -> Option<&ThreadId> {
        self.thread.as_ref()
    }

    pub(super) fn sender(&self) -> Result<&Sender, MobileError> {
        match &self.channel {
            Channel::Conversation(sender) if self.submit_reviewed => Ok(sender),
            _ => Err(unavailable()),
        }
    }

    pub(super) fn can_submit(&self) -> bool {
        self.sender().is_ok_and(Sender::can_submit)
    }

    /// Whether the next message can carry a purpose and a restriction.
    fn supports_choice(&self) -> bool {
        self.can_submit() && matches!(self.sender(), Ok(Sender::Second(_)))
    }

    pub(super) fn into_sender(self) -> Result<Sender, MobileError> {
        match self.channel {
            Channel::Conversation(sender) if self.submit_reviewed => Ok(sender),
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
            files: None,
            tools: None,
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

/// Only the second version selects a named conversation or conversation of a
/// project, and only the interactive read speaks it. Everything else would
/// silently read the main conversation.
fn thread_allowed(thread: Option<&ThreadId>, interactive: bool, second: bool) -> bool {
    thread.is_none() || (interactive && second)
}

/// An older page continues only the retained read of the same kind and of the
/// same conversation.
fn continues<C>(
    parts: &PageParts<C>,
    has_older: bool,
    shown: Option<&ThreadId>,
    interactive: bool,
    thread: Option<&ThreadId>,
) -> bool {
    parts.interactive == interactive && has_older && shown == thread
}

/// Keep only the authenticated visible page. Never retain a submit
/// proof, cursor or earlier pages for note suggestions.
pub(super) struct VisibleNotes {
    pub(super) page: harw_protocol::uia::AssistantHistoryPage,
    /// The named conversation or conversation of a project of the page. None
    /// is the main conversation.
    pub(super) thread: Option<ThreadId>,
    /// When this page was asked for. Only a newest page has this.
    pub(super) newest: Option<jiff::Timestamp>,
    /// Commit times of all rows. None if one is unknown.
    pub(super) recorded_at: Option<Vec<jiff::Timestamp>>,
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
        self.read_page_in(older, interactive, target, None).await
    }

    /// `thread` is a selection and never a grant. A named conversation or
    /// conversation of a project that cannot be read is an error, never a page
    /// of the main conversation.
    pub(super) async fn read_page_in(
        &self,
        older: bool,
        interactive: bool,
        target: Option<ItemId>,
        thread: Option<ThreadId>,
    ) -> Result<MobilePersonalUiaConversationPage, MobileError> {
        if !thread_allowed(thread.as_ref(), interactive, true) {
            return Err(unavailable());
        }
        let history = Arc::clone(&self.history);
        let revision = self.config_revision;
        let cycle = Arc::clone(&self.cycle);
        let first_version = Arc::clone(&self.first_version);
        self.invalidate_inbox_page();
        self.invalidate_note_page();
        let asked = (!older).then(jiff::Timestamp::now);
        let ((history, lane, through, notes), _slot) = self
            .reader
            .run_exclusive(
                PersonalUiaLane::Conversation,
                Duration::from_secs(45),
                move |reader, deadline, cancellation| async move {
                    let (mut channel, before) = if older {
                        let mut state = history.lock().map_err(|_| unavailable())?;
                        if !state.as_ref().is_some_and(|lane| {
                            continues(
                                &lane.parts,
                                lane.before.is_some(),
                                lane.thread(),
                                interactive,
                                thread.as_ref(),
                            )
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
                                open_sender(&reader, &first_version, deadline, &cancellation)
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
                    let second = matches!(channel, Channel::Conversation(Sender::Second(_)));
                    if !thread_allowed(thread.as_ref(), interactive, second) {
                        return Err(unavailable());
                    }
                    let limit = NonZeroU16::new(MAX_ASSISTANT_HISTORY_PAGE_MESSAGES)
                        .ok_or_else(unavailable)?;
                    let (page, can_submit) = match &mut channel {
                        Channel::History(connection) => {
                            let page = connection
                                .history_with_observations(
                                    &reader.expected,
                                    revision,
                                    PageCursor::first(before.as_ref())?,
                                    limit,
                                    &cancellation,
                                )
                                .await
                                .map_err(|_| unavailable())?;
                            (ReadPage::first(page.page, page.recorded_at), false)
                        }
                        Channel::Conversation(Sender::First(connection)) => {
                            let page = connection
                                .history_with_observations(
                                    &reader.expected,
                                    revision,
                                    PageCursor::first(before.as_ref())?,
                                    limit,
                                    &cancellation,
                                )
                                .await
                                .map_err(|_| unavailable())?;
                            let can_submit =
                                !older && page.page.can_submit && connection.can_submit();
                            (
                                ReadPage::first(page.page.history, page.recorded_at),
                                can_submit,
                            )
                        }
                        Channel::Conversation(Sender::Second(connection)) => {
                            // No thread means the canonical conversation.
                            let page = connection
                                .history(
                                    &reader.expected,
                                    revision,
                                    thread.as_ref(),
                                    PageCursor::second(before.as_ref())?,
                                    limit,
                                    &cancellation,
                                )
                                .await
                                .map_err(|_| unavailable())?;
                            let can_submit = !older && page.can_submit && connection.can_submit();
                            (ReadPage::second(page), can_submit)
                        }
                    };
                    if cancellation.is_cancelled() {
                        return Err(MobileError::Disconnected);
                    }
                    {
                        let mut cycle = cycle.lock().map_err(|_| unavailable())?;
                        if thread.is_some() {
                            // The reply handles belong to the main conversation.
                            cycle.observe_page(true, false, &[]);
                        } else {
                            cycle.observe_page(older, can_submit, &page.messages);
                        }
                    }
                    // The inbox pointer also belongs to the main conversation.
                    let through = page
                        .messages
                        .last()
                        .filter(|_| !older && thread.is_none())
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
                    let recorded_at = page.recorded_at.clone();
                    let (mut messages, parts) = PageParts::observed(
                        interactive,
                        page.messages,
                        page.continuations,
                        page.recorded_at,
                    )?;
                    for (message, files) in messages.iter_mut().zip(page.files) {
                        message.files = files;
                    }
                    for (message, used) in messages.iter_mut().zip(page.tools) {
                        message.tools =
                            used.map(|used| used.into_iter().map(MobileUsedTool::from).collect());
                    }
                    if let Some(position) = linked {
                        messages
                            .get_mut(position)
                            .ok_or_else(unavailable)?
                            .linked_alert = true;
                    }
                    // A named conversation or conversation of a project has no
                    // notes to take from a message.
                    let selectors = if thread.is_some() {
                        vec![None; messages.len()]
                    } else {
                        note_selectors(&mut messages)
                    };
                    let notes = VisibleNotes {
                        page: visible,
                        thread: thread.clone(),
                        newest: asked,
                        recorded_at,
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
                        thread,
                    };
                    Ok((history, lane, through, notes))
                },
            )
            .await?;
        let choice = lane.supports_choice();
        let can_submit = self.publish_history(lane)?;
        *self.inbox_page.lock().map_err(|_| unavailable())? = through.map(Arc::new);
        publish(&self.visible_notes, Some(Arc::new(notes)), || {
            self.reader.current()
        })?;
        Ok(MobilePersonalUiaConversationPage {
            history,
            can_submit,
            choice_supported: choice && can_submit,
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
                    let (message, next) = match (&lane.channel, &pending.cursor) {
                        (Channel::History(connection), PartCursor::First(cursor)) => {
                            let part = connection
                                .history_part(&reader.expected, revision, cursor, &cancellation)
                                .await
                                .map_err(|_| unavailable())?;
                            (part.message, part.next.map(PartCursor::First))
                        }
                        (
                            Channel::Conversation(Sender::First(connection)),
                            PartCursor::First(cursor),
                        ) => {
                            let part = connection
                                .history_part(&reader.expected, revision, cursor, &cancellation)
                                .await
                                .map_err(|_| unavailable())?;
                            (part.message, part.next.map(PartCursor::First))
                        }
                        (
                            Channel::Conversation(Sender::Second(connection)),
                            PartCursor::Second(cursor),
                        ) => {
                            let part = connection
                                .history_part(
                                    &reader.expected,
                                    revision,
                                    lane.thread.as_ref(),
                                    cursor,
                                    &cancellation,
                                )
                                .await
                                .map_err(|_| unavailable())?;
                            (part.message, part.next.map(PartCursor::Second))
                        }
                        _ => return Err(unavailable()),
                    };
                    if cancellation.is_cancelled() {
                        return Err(MobileError::Disconnected);
                    }
                    let message = lane.parts.advance(pending, message, next)?;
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
    fn only_an_answered_refusal_is_an_older_server() {
        assert!(older_server(ConnectFailureKind::AuthorityDenied));
        assert!(older_server(ConnectFailureKind::UnsupportedRoute));
        for kind in [
            ConnectFailureKind::Configuration,
            ConnectFailureKind::MissingRoute,
            ConnectFailureKind::UnknownPeer,
            ConnectFailureKind::PinMismatch,
            ConnectFailureKind::AuthorityRevoked,
            ConnectFailureKind::Protocol,
            ConnectFailureKind::Unavailable,
            ConnectFailureKind::Timeout,
            ConnectFailureKind::Cancelled,
            ConnectFailureKind::InsufficientTransport,
        ] {
            assert!(!older_server(kind));
        }
    }

    fn thread(id: &str) -> Result<ThreadId, MobileError> {
        ThreadId::try_from_str(id).map_err(|_| unavailable())
    }

    #[test]
    fn a_named_conversation_needs_the_second_version_and_an_interactive_read()
    -> Result<(), MobileError> {
        let named = thread("named")?;
        for (interactive, second) in [(false, false), (false, true), (true, false), (true, true)] {
            assert!(thread_allowed(None, interactive, second));
            assert_eq!(
                thread_allowed(Some(&named), interactive, second),
                interactive && second
            );
        }
        Ok(())
    }

    #[test]
    fn a_project_is_read_only_as_its_own_conversation() -> Result<(), MobileError> {
        let project = thread(&format!("project-{}", "b".repeat(64)))?;
        let other = thread(&format!("project-{}", "c".repeat(64)))?;
        assert!(thread_allowed(Some(&project), true, true));
        for (interactive, second) in [(false, false), (false, true), (true, false)] {
            assert!(!thread_allowed(Some(&project), interactive, second));
        }
        let (_, parts) = PageParts::<u8>::project(true, vec![message("row", false)], vec![None])?;
        assert!(continues(
            &parts,
            true,
            Some(&project),
            true,
            Some(&project)
        ));
        for asked in [None, Some(&other)] {
            assert!(!continues(&parts, true, Some(&project), true, asked));
            assert!(!continues(&parts, true, asked, true, Some(&project)));
        }
        Ok(())
    }

    #[test]
    fn an_older_page_stays_in_its_own_conversation() -> Result<(), MobileError> {
        let (first, other) = (thread("first")?, thread("other")?);
        let (_, parts) = PageParts::<u8>::project(true, vec![message("row", false)], vec![None])?;
        assert!(continues(&parts, true, Some(&first), true, Some(&first)));
        assert!(continues(&parts, true, None, true, None));
        for (shown, asked) in [
            (Some(&first), None),
            (None, Some(&first)),
            (Some(&first), Some(&other)),
        ] {
            assert!(!continues(&parts, true, shown, true, asked));
        }
        assert!(!continues(&parts, false, Some(&first), true, Some(&first)));
        assert!(!continues(&parts, true, Some(&first), false, Some(&first)));
        Ok(())
    }

    #[test]
    fn one_unknown_time_leaves_all_times_of_a_page_unknown() {
        let row = |recorded_at| AssistantHistoryV2Message {
            id: ItemId::from_str("row"),
            role: AssistantHistoryRole::Assistant,
            text: "section".into(),
            truncated: false,
            recorded_at,
            turn: None,
            tools: None,
            attachment_count: 0,
            attachments: Vec::new(),
        };
        let time = jiff::Timestamp::UNIX_EPOCH;
        assert_eq!(
            recorded_times(&[row(Some(time)), row(Some(time))]),
            Some(vec![time, time])
        );
        assert_eq!(recorded_times(&[row(Some(time)), row(None)]), None);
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
