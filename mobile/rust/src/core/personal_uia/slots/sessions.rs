//! The other chats that this device may see through the selected assistant.
//! Every right stands alone and is only given on the coordinator. The owner
//! previews an instruction or a stop and confirms it. It is sent once, and
//! afterwards only its receipt is looked up. The app names a chat by its
//! position in the loaded list. It never sees a chat ID, a revision, a review
//! token or the end of a right, and nothing here answers an approval.
//!
//! The host answers a repeated change from its receipt. Without a receipt it
//! would act as long as the review is valid. So a lookup waits until the clock
//! of the host has passed that review, unless a receipt was already seen.

use super::super::MobilePersonalUiaSettingsStatus as Status;
use super::MobilePersonalUiaVisit;
use std::sync::Arc;

#[cfg(feature = "onion")]
use {
    super::super::{PersonalUiaLane, PersonalUiaReader, valid_interval},
    MobileAssistantSessionsCommand as Command, MobileAssistantSessionsResult as Shown,
    harw_protocol::uia::{
        ASSISTANT_SESSION_MESSAGES_PAGE, AssistantApprovalNotice, AssistantCapability,
        AssistantHistoryRole, AssistantInstanceKey, AssistantInstanceRef,
        AssistantPermissionsRequest, AssistantSessionAction as Action,
        AssistantSessionChange as Change, AssistantSessionControlState, AssistantSessionEvent,
        AssistantSessionGrant, AssistantSessionMessage, AssistantSessionReceipt,
        AssistantSessionReply, AssistantSessionRequest, AssistantSessionResult as Host,
        AssistantSessionRight as Right, AssistantSessionRow, AssistantSessionState as State,
        DefinitionRef,
    },
    harw_types::{NodeId, SessionId},
    jiff::Timestamp,
    serde::{Deserialize, Serialize},
    std::{
        num::NonZeroU64,
        sync::{
            Mutex, Weak,
            atomic::{AtomicBool, Ordering},
        },
        time::{Duration, Instant},
    },
};

/// Longest display of one answer without a new read.
#[cfg(feature = "onion")]
const LEASE_MILLIS: u64 = 90_000;
/// Time to read and to write an instruction. The host checks every step again.
#[cfg(feature = "onion")]
const WRITING_MILLIS: u64 = 900_000;
#[cfg(feature = "onion")]
const KEPT_MESSAGES: usize = 200;
/// Longest search for a chat that has moved in the list.
#[cfg(feature = "onion")]
const REFRESH_PAGES: usize = 3;
#[cfg(feature = "onion")]
const DOCUMENT_VERSION: u8 = 1;
#[cfg(feature = "onion")]
const MAX_DOCUMENT_BYTES: usize = 16 * 1024;

/// Only a candidate. The first read returns the rights of this device, and an
/// older host is noticed only then.
pub(super) fn available(visit: &MobilePersonalUiaVisit) -> bool {
    #[cfg(feature = "onion")]
    {
        visit
            .verified_presentation
            .capabilities
            .contains(&AssistantCapability::ReadConversation)
    }
    #[cfg(not(feature = "onion"))]
    {
        let _ = visit;
        false
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileAssistantSessionState {
    Idle,
    Running,
    WaitingForApproval,
    WaitingForChild,
    Queued,
    Interrupted,
    Failed,
    Closed,
    /// The host cannot tell. This does not mean idle or closed.
    Unknown,
}

/// The rights the host reported for at least one chat.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileAssistantSessionRights {
    pub list: bool,
    pub history: bool,
    pub follow: bool,
    /// Learn that an approval is open, never answer it.
    pub notices: bool,
    pub instruct: bool,
    pub stop: bool,
}

/// Only what is permitted for this chat and possible right now is true.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileAssistantSessionRow {
    pub name: Option<String>,
    pub state: MobileAssistantSessionState,
    /// None if the host did not record it.
    pub created_at: Option<String>,
    pub updated_at: String,
    /// An approval has been open since then. None if none is known.
    pub approval_since: Option<String>,
    pub can_read: bool,
    pub can_follow: bool,
    pub can_instruct: bool,
    pub can_stop: bool,
}

/// Untrusted text of a chat. Show it as plain text.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileAssistantSessionMessage {
    pub from_user: bool,
    pub text: String,
    /// None if the time is not known.
    pub at: Option<String>,
    pub truncated: bool,
}

#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileAssistantSessionChat {
    pub row: MobileAssistantSessionRow,
    /// Oldest first. None without the right to read them.
    pub messages: Option<Vec<MobileAssistantSessionMessage>>,
    pub older: bool,
    /// The last look was full, so more messages may already wait.
    pub behind: bool,
    /// The chat is over and has no newer message.
    pub ended: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileAssistantSessionOperation {
    Instruct,
    Stop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileAssistantSessionOutcome {
    /// Recorded only. This is no proof of a stop.
    Requested,
    /// The chat took the instruction, which is no proof that it followed it.
    Accepted,
    Stopped,
    AlreadyEnded,
    /// Nobody knows the effect. Never offer to repeat the change.
    Unknown,
}

#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileAssistantSessionChange {
    Instruct { text: String },
    Stop,
}

#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileAssistantSessionsCommand {
    /// Only the rights of this device.
    Load,
    List,
    More,
    /// Which of the chats wait for an approval.
    Notices,
    /// A position in all rows loaded so far.
    Open {
        index: u32,
    },
    Older,
    /// One bounded look at what is new.
    Follow,
    /// Reads the opened chat again after a conflict or an expired permission
    /// and keeps its messages.
    Refresh,
    Preview {
        change: MobileAssistantSessionChange,
    },
    /// Sends exactly the previewed change once.
    Confirm,
}

// Not `List`: the generated Kotlin class would hide the type of `rows`.
#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileAssistantSessionsResult {
    Rights,
    Chats {
        rows: Vec<MobileAssistantSessionRow>,
        more: bool,
        /// Chats outside of `rows` that wait for an approval. None if this was
        /// not read, which is not zero.
        other_approvals: Option<u32>,
        approvals_incomplete: bool,
    },
    Chat {
        chat: MobileAssistantSessionChat,
    },
    Review {
        operation: MobileAssistantSessionOperation,
        row: MobileAssistantSessionRow,
        text: Option<String>,
    },
    Receipt {
        operation: MobileAssistantSessionOperation,
        outcome: MobileAssistantSessionOutcome,
        recorded_at: String,
    },
    /// Too early to look for the receipt. Nothing was sent.
    Waiting {
        wait_millis: u64,
    },
    /// The chat is no longer as shown. Nothing was changed.
    Conflict,
    /// The opened chat is not in the newest part of the list any more.
    Gone,
    /// The host reported no right for this. Nothing was changed.
    Refused,
}

/// Permission for the next step on one page. A read leaves it usable, a
/// confirmation takes it.
#[derive(uniffi::Object)]
pub struct MobileAssistantSessionsReview {
    #[cfg(feature = "onion")]
    reader: Weak<PersonalUiaReader>,
    #[cfg(feature = "onion")]
    page: Mutex<Option<Authority>>,
}

/// One previewed change. The app saves it before the confirmation. Afterwards
/// it can only look up the receipt and never causes a second effect.
#[derive(uniffi::Object)]
pub struct MobileAssistantSessionRequest {
    #[cfg(feature = "onion")]
    saved: SavedRequest,
    /// The host has shown a receipt, so the same request cannot act any more.
    #[cfg(feature = "onion")]
    received: AtomicBool,
}

#[derive(uniffi::Record)]
pub struct MobileAssistantSessionsPage {
    pub status: Status,
    pub valid_for_millis: u64,
    /// None without an answer. That is not the same as no right.
    pub rights: Option<MobileAssistantSessionRights>,
    pub result: Option<MobileAssistantSessionsResult>,
    /// Absent if nothing can follow.
    pub review: Option<Arc<MobileAssistantSessionsReview>>,
    /// Present only with a `Review` result. Save it before the confirmation.
    pub request: Option<Arc<MobileAssistantSessionRequest>>,
}

impl MobileAssistantSessionsPage {
    fn missing(status: Status) -> Self {
        Self {
            status,
            valid_for_millis: 0,
            rights: None,
            result: None,
            review: None,
            request: None,
        }
    }
}

#[uniffi::export]
impl MobilePersonalUiaVisit {
    /// `Load` and `List` need no review. Any other command needs the review of
    /// the page it belongs to. Only `Confirm` consumes it.
    pub async fn assistant_sessions(
        &self,
        command: MobileAssistantSessionsCommand,
        review: Option<Arc<MobileAssistantSessionsReview>>,
    ) -> MobileAssistantSessionsPage {
        #[cfg(feature = "onion")]
        {
            self.chats_step(command, review)
                .await
                .unwrap_or_else(MobileAssistantSessionsPage::missing)
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (command, review);
            MobileAssistantSessionsPage::missing(Status::Unsupported)
        }
    }

    /// Looks up what became of one confirmed change. It never acts, and like
    /// `Load` it never occupies the lane of a foreground read.
    pub async fn assistant_session_receipt(
        &self,
        request: Arc<MobileAssistantSessionRequest>,
    ) -> MobileAssistantSessionsPage {
        #[cfg(feature = "onion")]
        {
            self.chats_receipt(&request)
                .await
                .unwrap_or_else(MobileAssistantSessionsPage::missing)
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = request;
            MobileAssistantSessionsPage::missing(Status::Unsupported)
        }
    }

    /// Whether a change belongs to the assistant of this visit.
    pub fn follows_assistant_session(&self, request: Arc<MobileAssistantSessionRequest>) -> bool {
        #[cfg(feature = "onion")]
        {
            request.saved.belongs_to(&self.reader.expected)
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = request;
            false
        }
    }

    /// A change saved by an earlier run of the app. None if the document is
    /// damaged or belongs to another assistant.
    pub fn restore_assistant_session(
        &self,
        document: String,
    ) -> Option<Arc<MobileAssistantSessionRequest>> {
        #[cfg(feature = "onion")]
        {
            restored(&document, &self.reader.expected, &self.definition)
                .map(|saved| Arc::new(MobileAssistantSessionRequest::new(saved)))
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = document;
            None
        }
    }
}

#[uniffi::export]
impl MobileAssistantSessionRequest {
    /// For the encrypted storage of this device only. It holds the text of the
    /// instruction. Never log or display it.
    pub fn document(&self) -> Option<String> {
        #[cfg(feature = "onion")]
        {
            serde_json::to_string(&self.saved)
                .ok()
                .filter(|document| document.len() <= MAX_DOCUMENT_BYTES)
        }
        #[cfg(not(feature = "onion"))]
        None
    }

    pub fn operation(&self) -> MobileAssistantSessionOperation {
        #[cfg(feature = "onion")]
        {
            operation(&self.saved.change)
        }
        // No request exists in such a build.
        #[cfg(not(feature = "onion"))]
        MobileAssistantSessionOperation::Stop
    }

    pub fn chat_name(&self) -> Option<String> {
        #[cfg(feature = "onion")]
        {
            self.saved.name.clone()
        }
        #[cfg(not(feature = "onion"))]
        None
    }
}

/// Everything a repeated request must send unchanged.
#[cfg(feature = "onion")]
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedRequest {
    version: u8,
    instance: AssistantInstanceKey,
    node: NodeId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    request_id: String,
    change: Change,
    review: String,
    review_until: Timestamp,
}

#[cfg(feature = "onion")]
impl SavedRequest {
    fn belongs_to(&self, instance: &AssistantInstanceRef) -> bool {
        self.instance == instance.key && self.node == instance.coordinator.node
    }

    fn apply(&self) -> Action {
        Action::Apply {
            change: self.change.clone(),
            request_id: self.request_id.clone(),
            review: self.review.clone(),
            review_until: self.review_until,
        }
    }
}

#[cfg(feature = "onion")]
impl MobileAssistantSessionRequest {
    fn new(saved: SavedRequest) -> Self {
        Self {
            saved,
            received: AtomicBool::new(false),
        }
    }

    fn learn(&self, receipt: &AssistantSessionReceipt) -> Shown {
        self.received.store(true, Ordering::Release);
        Shown::Receipt {
            operation: operation(&self.saved.change),
            outcome: outcome(receipt.state),
            recorded_at: receipt.recorded_at.to_string(),
        }
    }
}

/// The change of a saved document, if it is complete and belongs here.
#[cfg(feature = "onion")]
fn restored(
    document: &str,
    instance: &AssistantInstanceRef,
    definition: &DefinitionRef,
) -> Option<SavedRequest> {
    if document.len() > MAX_DOCUMENT_BYTES {
        return None;
    }
    let saved: SavedRequest = serde_json::from_str(document).ok()?;
    if saved.version != DOCUMENT_VERSION || !saved.belongs_to(instance) {
        return None;
    }
    // The current revisions are filled in for each lookup.
    AssistantSessionRequest {
        instance: instance.clone(),
        definition: definition.clone(),
        config_revision: NonZeroU64::MIN,
        grant_revision: NonZeroU64::MIN,
        sharing_revision: Some(NonZeroU64::MIN),
        node: saved.node.clone(),
        action: saved.apply(),
    }
    .validate()
    .ok()?;
    Some(saved)
}

/// The revisions the host checks, and the end of this permission.
#[cfg(feature = "onion")]
#[derive(Clone, Copy)]
struct Lease {
    grant: NonZeroU64,
    /// Only an inspection returns it. It is not the revision of the grant.
    sharing: NonZeroU64,
    until: Instant,
}

#[cfg(feature = "onion")]
#[derive(Clone)]
struct Authority {
    lease: Lease,
    state: Bound,
}

/// What the next command can refer to.
#[cfg(feature = "onion")]
#[derive(Clone)]
enum Bound {
    List(Listing),
    Chat(Box<Chat>),
    Reviewed(Arc<MobileAssistantSessionRequest>),
}

#[cfg(feature = "onion")]
#[derive(Clone)]
struct Notices {
    rows: Vec<AssistantApprovalNotice>,
    incomplete: bool,
}

#[cfg(feature = "onion")]
#[derive(Clone)]
struct Listing {
    rights: Vec<AssistantSessionGrant>,
    rows: Vec<AssistantSessionRow>,
    next: Option<u16>,
    notices: Option<Notices>,
    /// The end of the time these rows may be shown.
    shown_until: Instant,
}

#[cfg(feature = "onion")]
impl Listing {
    /// A row that appears twice means that the list has moved meanwhile.
    fn append(&mut self, rows: Vec<AssistantSessionRow>) -> Result<(), Status> {
        for row in rows {
            if self.has(&row.session) {
                return Err(Status::RefreshRequired);
            }
            self.rows.push(row);
        }
        Ok(())
    }

    fn has(&self, session: &SessionId) -> bool {
        self.rows.iter().any(|row| row.session == *session)
    }

    fn approval_since(&self, session: &SessionId) -> Option<Timestamp> {
        self.notices
            .as_ref()?
            .rows
            .iter()
            .filter(|notice| notice.session == *session)
            .map(|notice| notice.requested_at)
            .min()
    }

    /// Chats with an open approval that are not in the loaded rows.
    fn other_approvals(&self) -> Option<u32> {
        let mut others: Vec<&SessionId> = Vec::new();
        for notice in &self.notices.as_ref()?.rows {
            if !self.has(&notice.session) && !others.contains(&&notice.session) {
                others.push(&notice.session);
            }
        }
        u32::try_from(others.len()).ok()
    }

    fn shown(&self) -> Shown {
        Shown::Chats {
            rows: self
                .rows
                .iter()
                .map(|row| shown_row(row, self.approval_since(&row.session), &self.rights))
                .collect(),
            more: self.next.is_some(),
            other_approvals: self.other_approvals(),
            approvals_incomplete: self
                .notices
                .as_ref()
                .is_some_and(|notices| notices.incomplete),
        }
    }
}

#[cfg(feature = "onion")]
#[derive(Clone)]
struct Chat {
    rights: Vec<AssistantSessionGrant>,
    row: AssistantSessionRow,
    approval_since: Option<Timestamp>,
    /// Oldest first. None without the right to read them.
    messages: Option<Vec<AssistantSessionMessage>>,
    /// Cursor for older messages.
    before: Option<u64>,
    /// Cursor for newer messages. It stays 0 without the right to read them.
    after: u64,
    behind: bool,
    ended: bool,
}

#[cfg(feature = "onion")]
impl Chat {
    fn covers(&self, right: Right) -> bool {
        covers(&self.rights, right, &self.row.session)
    }

    fn renew(&mut self, rights: Vec<AssistantSessionGrant>) {
        self.rights = rights;
        if !self.covers(Right::ReadHistory) {
            self.messages = None;
            self.before = None;
            self.after = 0;
            self.behind = false;
        }
    }

    /// Whether one more page fits.
    fn older(&self) -> bool {
        self.before.is_some()
            && self.messages.as_ref().is_some_and(|messages| {
                messages.len() + ASSISTANT_SESSION_MESSAGES_PAGE <= KEPT_MESSAGES
            })
    }

    /// Adds a page, newest message first, before the shown ones.
    fn prepend(&mut self, page: Vec<AssistantSessionMessage>, next: Option<u64>) {
        let mut messages: Vec<_> = page.into_iter().rev().collect();
        messages.append(&mut self.messages.take().unwrap_or_default());
        self.messages = Some(messages);
        self.before = next;
    }

    /// A state that was not reported changes nothing, and so does a time.
    fn learn(&mut self, state: State, at: Option<Timestamp>) {
        self.row.state = state;
        if let Some(at) = at {
            self.row.updated_at = at;
        }
        if !matches!(state, State::WaitingForApproval | State::Unknown) {
            self.approval_since = None;
        }
    }

    /// Adds what one look has found after the cursor, oldest event first.
    fn advance(
        &mut self,
        events: Vec<AssistantSessionEvent>,
        next: u64,
        reported: Option<(State, Option<Timestamp>)>,
    ) {
        let full = events.len() == ASSISTANT_SESSION_MESSAGES_PAGE;
        let mut newest = None;
        let mut texts = Vec::new();
        for event in events {
            match event {
                AssistantSessionEvent::State { at, state, .. } => newest = Some((state, Some(at))),
                AssistantSessionEvent::Message { message } => texts.push(message),
            }
        }
        if let Some((state, at)) = reported.or(newest) {
            self.learn(state, at);
        }
        if let Some(messages) = self.messages.as_mut() {
            messages.append(&mut texts);
            let surplus = messages.len().saturating_sub(KEPT_MESSAGES);
            if surplus > 0 {
                messages.drain(..surplus);
                self.before = messages.first().map(|message| message.sequence);
            }
            self.after = next;
            self.behind = full;
        }
    }

    /// The exact change of this chat as shown, if it is permitted and possible.
    fn change(&self, change: MobileAssistantSessionChange) -> Option<Change> {
        let session = self.row.session.clone();
        let expected = self.row.revision;
        match change {
            MobileAssistantSessionChange::Instruct { text }
                if can_instruct(&self.row, &self.rights) =>
            {
                Some(Change::Steer {
                    session,
                    expected,
                    text,
                })
            }
            MobileAssistantSessionChange::Stop if can_stop(&self.row, &self.rights) => {
                Some(Change::Cancel { session, expected })
            }
            _ => None,
        }
    }

    fn shown_row(&self) -> MobileAssistantSessionRow {
        shown_row(&self.row, self.approval_since, &self.rights)
    }

    fn shown(&self) -> Shown {
        Shown::Chat {
            chat: MobileAssistantSessionChat {
                row: self.shown_row(),
                messages: self
                    .messages
                    .as_ref()
                    .map(|messages| messages.iter().map(shown_message).collect()),
                older: self.older(),
                behind: self.behind,
                ended: self.ended,
            },
        }
    }
}

/// Whether a reported right covers exactly this chat. No right implies another.
#[cfg(feature = "onion")]
fn covers(rights: &[AssistantSessionGrant], right: Right, session: &SessionId) -> bool {
    rights
        .iter()
        .any(|grant| grant.right == right && grant.scope.covers(session))
}

#[cfg(feature = "onion")]
fn reported(rights: &[AssistantSessionGrant], right: Right) -> bool {
    rights.iter().any(|grant| grant.right == right)
}

#[cfg(feature = "onion")]
fn can_instruct(row: &AssistantSessionRow, rights: &[AssistantSessionGrant]) -> bool {
    covers(rights, Right::Steer, &row.session)
        && !matches!(row.state, State::Closed | State::Interrupted)
}

/// The host never stops a chat that waits for an approval.
#[cfg(feature = "onion")]
fn can_stop(row: &AssistantSessionRow, rights: &[AssistantSessionGrant]) -> bool {
    covers(rights, Right::Cancel, &row.session)
        && matches!(
            row.state,
            State::Running | State::WaitingForChild | State::Queued | State::Unknown
        )
}

#[cfg(feature = "onion")]
fn shown_rights(rights: &[AssistantSessionGrant]) -> MobileAssistantSessionRights {
    MobileAssistantSessionRights {
        list: reported(rights, Right::ObserveMetadata),
        history: reported(rights, Right::ReadHistory),
        follow: reported(rights, Right::Follow),
        notices: reported(rights, Right::ApprovalNotices),
        instruct: reported(rights, Right::Steer),
        stop: reported(rights, Right::Cancel),
    }
}

#[cfg(feature = "onion")]
fn shown_row(
    row: &AssistantSessionRow,
    approval_since: Option<Timestamp>,
    rights: &[AssistantSessionGrant],
) -> MobileAssistantSessionRow {
    MobileAssistantSessionRow {
        name: row.name.clone(),
        state: row.state.into(),
        created_at: row.created_at.map(|time| time.to_string()),
        updated_at: row.updated_at.to_string(),
        approval_since: approval_since.map(|time| time.to_string()),
        can_read: covers(rights, Right::ReadHistory, &row.session),
        can_follow: covers(rights, Right::Follow, &row.session),
        can_instruct: can_instruct(row, rights),
        can_stop: can_stop(row, rights),
    }
}

#[cfg(feature = "onion")]
fn shown_message(message: &AssistantSessionMessage) -> MobileAssistantSessionMessage {
    MobileAssistantSessionMessage {
        from_user: message.role == AssistantHistoryRole::User,
        text: message.text.clone(),
        at: message.at.map(|time| time.to_string()),
        truncated: message.truncated,
    }
}

#[cfg(feature = "onion")]
fn operation(change: &Change) -> MobileAssistantSessionOperation {
    match change {
        Change::Steer { .. } => MobileAssistantSessionOperation::Instruct,
        Change::Cancel { .. } => MobileAssistantSessionOperation::Stop,
    }
}

#[cfg(feature = "onion")]
fn outcome(state: AssistantSessionControlState) -> MobileAssistantSessionOutcome {
    match state {
        AssistantSessionControlState::Requested => MobileAssistantSessionOutcome::Requested,
        AssistantSessionControlState::Accepted => MobileAssistantSessionOutcome::Accepted,
        AssistantSessionControlState::Ended => MobileAssistantSessionOutcome::Stopped,
        AssistantSessionControlState::AlreadyEnded => MobileAssistantSessionOutcome::AlreadyEnded,
        AssistantSessionControlState::OutcomeUnknown => MobileAssistantSessionOutcome::Unknown,
    }
}

#[cfg(feature = "onion")]
impl From<State> for MobileAssistantSessionState {
    fn from(state: State) -> Self {
        match state {
            State::Idle => Self::Idle,
            State::Running => Self::Running,
            State::WaitingForApproval => Self::WaitingForApproval,
            State::WaitingForChild => Self::WaitingForChild,
            State::Queued => Self::Queued,
            State::Interrupted => Self::Interrupted,
            State::Failed => Self::Failed,
            State::Closed => Self::Closed,
            State::Unknown => Self::Unknown,
        }
    }
}

/// The permission read just before already ended the view of a withdrawn
/// grant, so a refused inspection means that the host has no such function.
#[cfg(feature = "onion")]
fn refused_inspect(status: Status) -> Status {
    match status {
        Status::Denied => Status::Unsupported,
        Status::Revoked => Status::Unavailable,
        status => status,
    }
}

/// One changed right or revision ends the page, not the visit.
#[cfg(feature = "onion")]
fn refused_read(status: Status) -> Status {
    match status {
        Status::Revoked => Status::RefreshRequired,
        status => status,
    }
}

/// The host can still refuse after it stored the change, so then the outcome
/// is open.
#[cfg(feature = "onion")]
fn refused_write(status: Status) -> Status {
    match status {
        Status::Revoked | Status::Denied | Status::Busy => Status::Unconfirmed,
        status => status,
    }
}

/// Whether the same request can no longer act. Only the clock of the host
/// counts here, never the clock of this device.
#[cfg(feature = "onion")]
fn may_look_up(received: bool, checked_at: Timestamp, review_until: Timestamp) -> bool {
    received || checked_at >= review_until
}

#[cfg(feature = "onion")]
fn shown_millis(reply: &AssistantSessionReply) -> u64 {
    valid_interval(reply.checked_at, reply.expires_at).min(LEASE_MILLIS)
}

/// The time from `started` to `until`, for the clock of the app.
#[cfg(feature = "onion")]
fn millis_until(until: Instant, started: Instant) -> u64 {
    u64::try_from(until.saturating_duration_since(started).as_millis()).unwrap_or(u64::MAX)
}

/// The answer to a sent change. The outcome counts at any age.
#[cfg(feature = "onion")]
fn answered(reply: &AssistantSessionReply, result: Shown) -> MobileAssistantSessionsPage {
    MobileAssistantSessionsPage {
        valid_for_millis: shown_millis(reply),
        rights: Some(shown_rights(&reply.rights)),
        result: Some(result),
        ..MobileAssistantSessionsPage::missing(Status::Ready)
    }
}

/// One read as far as a page needs it.
#[cfg(feature = "onion")]
struct Answer {
    checked_at: Timestamp,
    valid: u64,
    rights: Vec<AssistantSessionGrant>,
    result: Host,
}

#[cfg(feature = "onion")]
impl MobileAssistantSessionsReview {
    /// Taken before any suspension. Only a confirmation uses it up, so a failed
    /// read can be repeated.
    fn open(&self, confirm: bool) -> Option<Authority> {
        let mut slot = self.page.lock().ok()?;
        let reviewed = matches!(slot.as_ref()?.state, Bound::Reviewed(_));
        match (reviewed, confirm) {
            (true, true) => slot.take(),
            (false, false) => slot.clone(),
            _ => None,
        }
    }
}

#[cfg(feature = "onion")]
impl MobilePersonalUiaVisit {
    async fn chats_step(
        &self,
        command: MobileAssistantSessionsCommand,
        review: Option<Arc<MobileAssistantSessionsReview>>,
    ) -> Result<MobileAssistantSessionsPage, Status> {
        if !self.reader.current() {
            return Err(Status::RefreshRequired);
        }
        let started = Instant::now();
        match command {
            Command::Load => return self.chats_load(started).await,
            Command::List => return self.chats_list(started).await,
            _ => {}
        }
        let confirm = matches!(command, Command::Confirm);
        // It asks for the current permission itself, so an expired one can end here.
        let renews = matches!(command, Command::Refresh);
        let Authority { lease, state } = review
            .filter(|review| review.reader.ptr_eq(&Arc::downgrade(&self.reader)))
            .and_then(|review| review.open(confirm))
            .filter(|saved| renews || started < saved.lease.until)
            .ok_or(Status::RefreshRequired)?;
        match (command, state) {
            (Command::More, Bound::List(listing)) => {
                let offset = listing.next.ok_or(Status::RefreshRequired)?;
                self.chats_rows(started, lease, listing, offset).await
            }
            (Command::Notices, Bound::List(listing)) => {
                self.chats_notices(started, lease, listing).await
            }
            (Command::Open { index }, Bound::List(listing)) => {
                self.chats_open(started, lease, listing, index).await
            }
            (Command::Older, Bound::Chat(chat)) => self.chats_older(started, lease, *chat).await,
            (Command::Follow, Bound::Chat(chat)) => self.chats_follow(started, lease, *chat).await,
            (Command::Refresh, Bound::Chat(chat)) => self.chats_refresh(started, *chat).await,
            (Command::Preview { change }, Bound::Chat(chat)) => {
                self.chats_preview(started, lease, *chat, change).await
            }
            (Command::Confirm, Bound::Reviewed(request)) => {
                self.chats_confirm(lease, &request).await
            }
            _ => Err(Status::RefreshRequired),
        }
    }

    /// One exchange. A request that is refused here was not sent.
    async fn chats_send(
        &self,
        grant_revision: NonZeroU64,
        sharing_revision: Option<NonZeroU64>,
        action: Action,
        until: Instant,
        lane: PersonalUiaLane,
        refused: fn(Status) -> Status,
    ) -> Result<AssistantSessionReply, Status> {
        let writing = action.writes();
        let request = AssistantSessionRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision,
            sharing_revision,
            node: self.reader.expected.coordinator.node.clone(),
            action,
        };
        request.validate().map_err(|_| Status::RefreshRequired)?;
        self.reader
            .exchange_session_control(request, (writing, Some(until)), lane)
            .await
            .map_err(refused)
    }

    /// The current rights over chats and the revisions for the next steps.
    async fn chats_permit(
        &self,
        started: Instant,
        lane: PersonalUiaLane,
    ) -> Result<(Lease, AssistantSessionReply), Status> {
        let permissions = self
            .reader
            .exchange_permissions(
                AssistantPermissionsRequest {
                    instance: self.reader.expected.clone(),
                    definition: self.definition.clone(),
                    config_revision: self.config_revision,
                },
                false,
                lane,
            )
            .await?;
        let grant = permissions.grant_revision;
        let budget = valid_interval(permissions.checked_at, permissions.expires_at);
        let until = started + Duration::from_millis(budget.min(WRITING_MILLIS));
        let action = Action::Inspect {};
        let reply = self
            .chats_send(grant, None, action, until, lane, refused_inspect)
            .await?;
        match reply.result {
            Host::Rights {} => {
                let sharing = reply.sharing_revision;
                let lease = Lease {
                    grant,
                    sharing,
                    until,
                };
                Ok((lease, reply))
            }
            Host::Unsupported {} => Err(Status::Unsupported),
            _ => Err(Status::Unavailable),
        }
    }

    async fn chats_read(
        &self,
        lease: Lease,
        action: Action,
        lane: PersonalUiaLane,
    ) -> Result<Answer, Status> {
        let reply = self
            .chats_send(
                lease.grant,
                Some(lease.sharing),
                action,
                lease.until,
                lane,
                refused_read,
            )
            .await?;
        Ok(Answer {
            checked_at: reply.checked_at,
            valid: shown_millis(&reply),
            rights: reply.rights,
            result: reply.result,
        })
    }

    /// One page. Its time counts from the start of the call and never exceeds
    /// the permission for the next step.
    fn chats_page(
        &self,
        started: Instant,
        valid: u64,
        rights: &[AssistantSessionGrant],
        result: Shown,
        next: Option<Authority>,
    ) -> Result<MobileAssistantSessionsPage, Status> {
        let valid = next.as_ref().map_or(valid, |next| {
            valid.min(millis_until(next.lease.until, started))
        });
        if Instant::now() >= started + Duration::from_millis(valid) || !self.reader.current() {
            return Err(Status::RefreshRequired);
        }
        Ok(MobileAssistantSessionsPage {
            status: Status::Ready,
            valid_for_millis: valid,
            rights: Some(shown_rights(rights)),
            result: Some(result),
            review: next.map(|authority| {
                Arc::new(MobileAssistantSessionsReview {
                    reader: Arc::downgrade(&self.reader),
                    page: Mutex::new(Some(authority)),
                })
            }),
            request: None,
        })
    }

    /// Any answer other than the asked content.
    fn chats_declined(
        &self,
        started: Instant,
        valid: u64,
        rights: &[AssistantSessionGrant],
        result: &Host,
    ) -> Result<MobileAssistantSessionsPage, Status> {
        match result {
            Host::NotGranted { .. } => {
                self.chats_page(started, valid, rights, Shown::Refused, None)
            }
            Host::Unsupported {} => Err(Status::Unsupported),
            _ => Err(Status::Unavailable),
        }
    }

    fn chats_listing(
        &self,
        started: Instant,
        valid: u64,
        lease: Lease,
        listing: Listing,
    ) -> Result<MobileAssistantSessionsPage, Status> {
        let rights = listing.rights.clone();
        let result = listing.shown();
        let state = Bound::List(listing);
        self.chats_page(
            started,
            valid,
            &rights,
            result,
            Some(Authority { lease, state }),
        )
    }

    fn chats_chat(
        &self,
        started: Instant,
        valid: u64,
        lease: Lease,
        chat: Chat,
    ) -> Result<MobileAssistantSessionsPage, Status> {
        let rights = chat.rights.clone();
        let result = chat.shown();
        let state = Bound::Chat(Box::new(chat));
        self.chats_page(
            started,
            valid,
            &rights,
            result,
            Some(Authority { lease, state }),
        )
    }

    async fn chats_load(&self, started: Instant) -> Result<MobileAssistantSessionsPage, Status> {
        let (_, reply) = self.chats_permit(started, PersonalUiaLane::Alert).await?;
        let valid = shown_millis(&reply);
        self.chats_page(started, valid, &reply.rights, Shown::Rights, None)
    }

    async fn chats_list(&self, started: Instant) -> Result<MobileAssistantSessionsPage, Status> {
        let lane = PersonalUiaLane::Activity;
        let (lease, reply) = self.chats_permit(started, lane).await?;
        let valid = shown_millis(&reply);
        let listing = Listing {
            rights: reply.rights,
            rows: Vec::new(),
            next: None,
            notices: None,
            shown_until: started + Duration::from_millis(valid),
        };
        if !reported(&listing.rights, Right::ObserveMetadata) {
            // Another right can still have something to show.
            return self.chats_listing(started, valid, lease, listing);
        }
        self.chats_rows(started, lease, listing, 0).await
    }

    async fn chats_rows(
        &self,
        started: Instant,
        lease: Lease,
        mut listing: Listing,
        offset: u16,
    ) -> Result<MobileAssistantSessionsPage, Status> {
        let action = Action::List { offset };
        let Answer {
            valid,
            rights,
            result,
            ..
        } = self
            .chats_read(lease, action, PersonalUiaLane::Activity)
            .await?;
        match result {
            Host::Sessions { rows, next_offset } => {
                listing.append(rows)?;
                listing.next = next_offset;
                listing.rights = rights;
                listing.shown_until = started + Duration::from_millis(valid);
                self.chats_listing(started, valid, lease, listing)
            }
            other => self.chats_declined(started, valid, &rights, &other),
        }
    }

    /// The first page only. A longer list is marked as incomplete.
    async fn chats_notices(
        &self,
        started: Instant,
        lease: Lease,
        mut listing: Listing,
    ) -> Result<MobileAssistantSessionsPage, Status> {
        let action = Action::Notices { offset: 0 };
        let Answer {
            valid,
            rights,
            result,
            ..
        } = self
            .chats_read(lease, action, PersonalUiaLane::Activity)
            .await?;
        match result {
            Host::Notices { rows, next_offset } => {
                listing.notices = Some(Notices {
                    rows,
                    incomplete: next_offset.is_some(),
                });
                listing.rights = rights;
                listing.shown_until = started + Duration::from_millis(valid);
                self.chats_listing(started, valid, lease, listing)
            }
            other => self.chats_declined(started, valid, &rights, &other),
        }
    }

    async fn chats_open(
        &self,
        started: Instant,
        lease: Lease,
        listing: Listing,
        index: u32,
    ) -> Result<MobileAssistantSessionsPage, Status> {
        let row = usize::try_from(index)
            .ok()
            .and_then(|index| listing.rows.get(index))
            .cloned()
            .ok_or(Status::RefreshRequired)?;
        let mut chat = Chat {
            approval_since: listing.approval_since(&row.session),
            rights: listing.rights,
            row,
            messages: None,
            before: None,
            after: 0,
            behind: false,
            ended: false,
        };
        if !chat.covers(Right::ReadHistory) {
            // Nothing new was read, so the row stays only as long as its list.
            let valid = millis_until(listing.shown_until, started);
            return self.chats_chat(started, valid, lease, chat);
        }
        let action = Action::History {
            session: chat.row.session.clone(),
            before: None,
        };
        let Answer {
            valid,
            rights,
            result,
            ..
        } = self
            .chats_read(lease, action, PersonalUiaLane::Activity)
            .await?;
        match result {
            Host::History { rows, next, .. } => {
                // Without this, following would start at the oldest message.
                chat.after = rows.first().map_or(0, |message| message.sequence);
                chat.prepend(rows, next);
                chat.renew(rights);
                self.chats_chat(started, valid, lease, chat)
            }
            other => self.chats_declined(started, valid, &rights, &other),
        }
    }

    async fn chats_older(
        &self,
        started: Instant,
        lease: Lease,
        mut chat: Chat,
    ) -> Result<MobileAssistantSessionsPage, Status> {
        if !chat.older() {
            return Err(Status::RefreshRequired);
        }
        let action = Action::History {
            session: chat.row.session.clone(),
            before: chat.before,
        };
        let Answer {
            valid,
            rights,
            result,
            ..
        } = self
            .chats_read(lease, action, PersonalUiaLane::Activity)
            .await?;
        match result {
            Host::History { rows, next, .. } => {
                chat.prepend(rows, next);
                chat.renew(rights);
                self.chats_chat(started, valid, lease, chat)
            }
            other => self.chats_declined(started, valid, &rights, &other),
        }
    }

    async fn chats_follow(
        &self,
        started: Instant,
        lease: Lease,
        mut chat: Chat,
    ) -> Result<MobileAssistantSessionsPage, Status> {
        let action = Action::Follow {
            session: chat.row.session.clone(),
            after: chat.after,
        };
        let Answer {
            valid,
            rights,
            result,
            ..
        } = self
            .chats_read(lease, action, PersonalUiaLane::Alert)
            .await?;
        match result {
            Host::Followed {
                rows,
                next,
                ended,
                state,
                state_at,
                ..
            } => {
                chat.renew(rights);
                chat.advance(rows, next, state.map(|state| (state, state_at)));
                chat.ended = ended;
                self.chats_chat(started, valid, lease, chat)
            }
            other => self.chats_declined(started, valid, &rights, &other),
        }
    }

    /// Under a new permission. Only the list has the current revision of the chat.
    async fn chats_refresh(
        &self,
        started: Instant,
        mut chat: Chat,
    ) -> Result<MobileAssistantSessionsPage, Status> {
        let lane = PersonalUiaLane::Activity;
        let (lease, _) = self.chats_permit(started, lane).await?;
        let mut offset = 0;
        let mut pages = 0;
        loop {
            let action = Action::List { offset };
            let Answer {
                valid,
                rights,
                result,
                ..
            } = self
                .chats_read(lease, action, PersonalUiaLane::Activity)
                .await?;
            let (rows, next_offset) = match result {
                Host::Sessions { rows, next_offset } => (rows, next_offset),
                other => return self.chats_declined(started, valid, &rights, &other),
            };
            chat.renew(rights);
            if let Some(row) = rows.into_iter().find(|row| row.session == chat.row.session) {
                chat.learn(row.state, None);
                chat.ended &= row.state == State::Closed;
                chat.row = row;
                return self.chats_chat(started, valid, lease, chat);
            }
            pages += 1;
            match next_offset.filter(|_| pages < REFRESH_PAGES) {
                Some(next) => offset = next,
                None => {
                    return self.chats_page(started, valid, &chat.rights, Shown::Gone, None);
                }
            }
        }
    }

    async fn chats_preview(
        &self,
        started: Instant,
        lease: Lease,
        chat: Chat,
        change: MobileAssistantSessionChange,
    ) -> Result<MobileAssistantSessionsPage, Status> {
        let change = chat.change(change).ok_or(Status::Denied)?;
        let action = Action::Preview {
            change: change.clone(),
        };
        let Answer {
            checked_at,
            valid,
            rights,
            result,
        } = self
            .chats_read(lease, action, PersonalUiaLane::Activity)
            .await?;
        let (review, review_until) = match result {
            Host::Review {
                review,
                review_until,
            } => (review, review_until),
            Host::Conflict { .. } => {
                return self.chats_page(started, valid, &rights, Shown::Conflict, None);
            }
            other => return self.chats_declined(started, valid, &rights, &other),
        };
        let valid = valid.min(valid_interval(checked_at, review_until));
        let shown = Shown::Review {
            operation: operation(&change),
            row: chat.shown_row(),
            text: match &change {
                Change::Steer { text, .. } => Some(text.clone()),
                Change::Cancel { .. } => None,
            },
        };
        let request = Arc::new(MobileAssistantSessionRequest::new(SavedRequest {
            version: DOCUMENT_VERSION,
            instance: self.reader.expected.key.clone(),
            node: self.reader.expected.coordinator.node.clone(),
            name: chat.row.name,
            // Made once for this preview and never again.
            request_id: SessionId::new().as_str().to_owned(),
            change,
            review,
            review_until,
        }));
        let next = Authority {
            lease: Lease {
                until: lease.until.min(started + Duration::from_millis(valid)),
                ..lease
            },
            state: Bound::Reviewed(Arc::clone(&request)),
        };
        let page = self.chats_page(started, valid, &rights, shown, Some(next))?;
        Ok(MobileAssistantSessionsPage {
            request: Some(request),
            ..page
        })
    }

    /// Sends the change once. After that no local check may hide the outcome.
    async fn chats_confirm(
        &self,
        lease: Lease,
        request: &MobileAssistantSessionRequest,
    ) -> Result<MobileAssistantSessionsPage, Status> {
        let reply = self
            .chats_send(
                lease.grant,
                Some(lease.sharing),
                request.saved.apply(),
                lease.until,
                PersonalUiaLane::Activity,
                refused_write,
            )
            .await?;
        let result = match &reply.result {
            Host::Applied { receipt } => request.learn(receipt),
            // The first answer to this request, so nothing was changed.
            Host::Conflict { .. } => Shown::Conflict,
            Host::NotGranted { .. } => Shown::Refused,
            _ => return Err(Status::Unconfirmed),
        };
        Ok(answered(&reply, result))
    }

    async fn chats_receipt(
        &self,
        request: &MobileAssistantSessionRequest,
    ) -> Result<MobileAssistantSessionsPage, Status> {
        let saved = &request.saved;
        if !self.reader.current() || !saved.belongs_to(&self.reader.expected) {
            return Err(Status::RefreshRequired);
        }
        let started = Instant::now();
        let lane = PersonalUiaLane::Alert;
        let (lease, reply) = self.chats_permit(started, lane).await?;
        let right = match saved.change {
            Change::Steer { .. } => Right::Steer,
            Change::Cancel { .. } => Right::Cancel,
        };
        if !covers(&reply.rights, right, saved.change.session()) {
            return Err(Status::Denied);
        }
        let received = request.received.load(Ordering::Acquire);
        if !may_look_up(received, reply.checked_at, saved.review_until) {
            let wait_millis = valid_interval(reply.checked_at, saved.review_until) + 1;
            return Ok(answered(&reply, Shown::Waiting { wait_millis }));
        }
        let action = saved.apply();
        let reply = self
            .chats_send(
                lease.grant,
                Some(lease.sharing),
                action,
                lease.until,
                lane,
                refused_write,
            )
            .await
            .map_err(|_| Status::Unconfirmed)?;
        // Every other answer, also a conflict, says nothing about the change.
        match &reply.result {
            Host::Applied { receipt } => Ok(answered(&reply, request.learn(receipt))),
            _ => Err(Status::Unconfirmed),
        }
    }
}

#[cfg(all(test, feature = "onion"))]
mod tests {
    use super::*;
    use harw_protocol::uia::AssistantSessionScope;
    use serde_json::json;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn at(second: i64) -> TestResult<Timestamp> {
        Ok(Timestamp::from_second(second)?)
    }

    fn session(id: &str) -> TestResult<SessionId> {
        Ok(SessionId::try_from_str(id)?)
    }

    fn instance(id: &str) -> TestResult<AssistantInstanceRef> {
        Ok(serde_json::from_value(json!({
            "key": {
                "scope": {
                    "issuer": "issuer",
                    "issuer_key_fingerprint": vec![1u8; 32],
                    "tenant": "t",
                    "user_id": "account",
                },
                "instance_id": id,
            },
            "coordinator": {"node": "host", "key_fingerprint": vec![2u8; 32], "epoch": 1},
        }))?)
    }

    fn definition() -> TestResult<DefinitionRef> {
        Ok(serde_json::from_value(json!({
            "id": "fixture", "revision": 1, "digest": "ab".repeat(32),
        }))?)
    }

    fn row(id: &str, state: State) -> TestResult<AssistantSessionRow> {
        Ok(AssistantSessionRow {
            session: session(id)?,
            revision: 4,
            name: None,
            state,
            created_at: None,
            updated_at: at(10)?,
        })
    }

    /// Every named right covers exactly the chat `s1`.
    fn rights(rights: &[Right]) -> TestResult<Vec<AssistantSessionGrant>> {
        rights
            .iter()
            .map(|right| -> TestResult<AssistantSessionGrant> {
                Ok(AssistantSessionGrant {
                    right: *right,
                    revision: NonZeroU64::MIN,
                    scope: AssistantSessionScope::Selected {
                        sessions: vec![session("s1")?],
                    },
                    expires_at: at(100)?,
                })
            })
            .collect()
    }

    fn message(sequence: u64) -> AssistantSessionMessage {
        AssistantSessionMessage {
            sequence,
            at: None,
            role: AssistantHistoryRole::User,
            text: format!("Message {sequence}"),
            truncated: false,
        }
    }

    fn event(sequence: u64) -> AssistantSessionEvent {
        AssistantSessionEvent::Message {
            message: message(sequence),
        }
    }

    fn chat(granted: &[Right]) -> TestResult<Chat> {
        Ok(Chat {
            rights: rights(granted)?,
            row: row("s1", State::Running)?,
            approval_since: None,
            messages: None,
            before: None,
            after: 0,
            behind: false,
            ended: false,
        })
    }

    fn sequences(chat: &Chat) -> Vec<u64> {
        chat.messages
            .iter()
            .flatten()
            .map(|message| message.sequence)
            .collect()
    }

    fn saved() -> TestResult<SavedRequest> {
        Ok(SavedRequest {
            version: DOCUMENT_VERSION,
            instance: instance("one")?.key,
            node: NodeId::try_from_str("host")?,
            name: Some("Build".into()),
            request_id: "request-1".into(),
            change: Change::Steer {
                session: session("s1")?,
                expected: 4,
                text: "Stop after\nthe \"tests\"".into(),
            },
            review: "cd".repeat(32),
            review_until: at(90)?,
        })
    }

    #[test]
    fn a_step_needs_its_own_right_for_this_chat_and_a_fitting_state() -> TestResult {
        let acting = rights(&[Right::Steer, Right::Cancel])?;
        for (state, instruct, stop) in [
            (State::Idle, true, false),
            (State::Running, true, true),
            (State::WaitingForApproval, true, false),
            (State::WaitingForChild, true, true),
            (State::Queued, true, true),
            (State::Interrupted, false, false),
            (State::Failed, true, false),
            (State::Closed, false, false),
            (State::Unknown, true, true),
        ] {
            let shown = shown_row(&row("s1", state)?, None, &acting);
            assert_eq!((shown.can_instruct, shown.can_stop), (instruct, stop));
            assert!(!shown.can_read && !shown.can_follow);
            let other = shown_row(&row("s2", state)?, None, &acting);
            assert!(!other.can_instruct && !other.can_stop);
        }
        let seeing = rights(&[
            Right::ObserveMetadata,
            Right::ReadHistory,
            Right::Follow,
            Right::ApprovalNotices,
        ])?;
        let shown = shown_row(&row("s1", State::Running)?, None, &seeing);
        assert!(shown.can_read && shown.can_follow);
        assert!(!shown.can_instruct && !shown.can_stop);
        let reported = shown_rights(&seeing);
        assert!(reported.list && reported.history && reported.follow && reported.notices);
        assert!(!reported.instruct && !reported.stop);
        Ok(())
    }

    #[test]
    fn a_change_is_bound_to_the_shown_revision_and_right() -> TestResult {
        let instruct = || MobileAssistantSessionChange::Instruct {
            text: "Be brief".into(),
        };
        let steering = chat(&[Right::Steer])?;
        assert!(matches!(
            steering.change(instruct()),
            Some(Change::Steer { expected: 4, text, .. }) if text == "Be brief"
        ));
        assert!(
            steering
                .change(MobileAssistantSessionChange::Stop)
                .is_none()
        );
        let mut stopping = chat(&[Right::Cancel])?;
        assert!(stopping.change(instruct()).is_none());
        assert!(matches!(
            stopping.change(MobileAssistantSessionChange::Stop),
            Some(Change::Cancel { expected: 4, .. })
        ));
        stopping.row.state = State::WaitingForApproval;
        assert!(
            stopping
                .change(MobileAssistantSessionChange::Stop)
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn notices_join_their_rows_and_unread_is_not_zero() -> TestResult {
        let mut listing = Listing {
            rights: rights(&[Right::ObserveMetadata])?,
            rows: Vec::new(),
            next: None,
            notices: None,
            shown_until: Instant::now(),
        };
        let first = vec![row("s1", State::WaitingForApproval)?];
        listing.append(first).map_err(|_| "first page")?;
        assert!(matches!(
            listing.shown(),
            Shown::Chats {
                other_approvals: None,
                approvals_incomplete: false,
                ..
            }
        ));
        let notice = |id: &str, second| -> TestResult<AssistantApprovalNotice> {
            Ok(AssistantApprovalNotice {
                notice: "ef".repeat(32),
                session: session(id)?,
                requested_at: at(second)?,
            })
        };
        listing.notices = Some(Notices {
            rows: vec![
                notice("s1", 9)?,
                notice("s1", 5)?,
                notice("s2", 6)?,
                notice("s2", 7)?,
            ],
            incomplete: true,
        });
        let Shown::Chats {
            rows,
            other_approvals: Some(1),
            approvals_incomplete: true,
            ..
        } = listing.shown()
        else {
            return Err("no joined list".into());
        };
        assert_eq!(rows[0].approval_since, Some(at(5)?.to_string()));

        let second = vec![row("s2", State::WaitingForApproval)?];
        listing.append(second).map_err(|_| "second page")?;
        assert_eq!(listing.other_approvals(), Some(0));
        assert_eq!(
            listing.append(vec![row("s1", State::Idle)?]),
            Err(Status::RefreshRequired)
        );
        Ok(())
    }

    #[test]
    fn messages_stay_in_order_and_bounded() -> TestResult {
        let mut chat = chat(&[Right::ReadHistory, Right::Follow])?;
        chat.prepend((301..=308).rev().map(message).collect(), Some(301));
        assert_eq!(sequences(&chat), (301..=308).collect::<Vec<_>>());
        chat.prepend((293..=300).rev().map(message).collect(), Some(293));
        assert_eq!(sequences(&chat), (293..=308).collect::<Vec<_>>());
        assert!(chat.older() && chat.before == Some(293));

        chat.advance((309..=316).map(event).collect(), 316, None);
        assert!(chat.behind && chat.after == 316);
        let mut next = 317;
        while next < 500 {
            chat.advance((next..next + 4).map(event).collect(), next + 3, None);
            next += 4;
        }
        assert!(!chat.behind);
        let kept = sequences(&chat);
        assert_eq!(kept.len(), KEPT_MESSAGES);
        assert_eq!(chat.before, kept.first().copied());
        assert_eq!(kept.last().copied(), Some(chat.after));
        // Another page would not fit.
        assert!(!chat.older());
        Ok(())
    }

    #[test]
    fn a_missing_state_changes_neither_state_nor_time() -> TestResult {
        let mut chat = chat(&[Right::Follow])?;
        chat.row.state = State::WaitingForApproval;
        chat.approval_since = Some(at(8)?);
        chat.advance(Vec::new(), 0, None);
        assert!(chat.row.state == State::WaitingForApproval && chat.row.updated_at == at(10)?);
        assert!(chat.approval_since.is_some());

        chat.advance(Vec::new(), 0, Some((State::Unknown, None)));
        assert!(chat.row.state == State::Unknown && chat.row.updated_at == at(10)?);
        assert!(chat.approval_since.is_some());

        let event = AssistantSessionEvent::State {
            sequence: 5,
            at: at(20)?,
            state: State::Running,
        };
        chat.advance(vec![event], 5, None);
        assert!(chat.row.state == State::Running && chat.row.updated_at == at(20)?);
        assert!(chat.approval_since.is_none());
        // Without the right to read messages the cursor does not move.
        assert!(chat.after == 0 && !chat.behind && chat.messages.is_none());
        // Only the list has a new revision.
        assert_eq!(chat.row.revision, 4);
        Ok(())
    }

    #[test]
    fn a_withdrawn_history_right_hides_the_messages() -> TestResult {
        let mut chat = chat(&[Right::ReadHistory])?;
        chat.prepend(vec![message(3), message(2)], Some(2));
        chat.after = 3;
        chat.renew(rights(&[Right::Follow])?);
        assert!(chat.messages.is_none() && chat.before.is_none() && chat.after == 0);
        Ok(())
    }

    #[test]
    fn only_a_confirmation_uses_up_its_review() -> TestResult {
        let review = |state| MobileAssistantSessionsReview {
            reader: Weak::new(),
            page: Mutex::new(Some(Authority {
                lease: Lease {
                    grant: NonZeroU64::MIN,
                    sharing: NonZeroU64::MIN,
                    until: Instant::now(),
                },
                state,
            })),
        };
        let shown = review(Bound::Chat(Box::new(chat(&[Right::Steer])?)));
        assert!(shown.open(false).is_some() && shown.open(false).is_some());
        assert!(shown.open(true).is_none() && shown.open(false).is_some());

        let request = Arc::new(MobileAssistantSessionRequest::new(saved()?));
        let previewed = review(Bound::Reviewed(request));
        assert!(previewed.open(false).is_none());
        assert!(previewed.open(true).is_some());
        assert!(previewed.open(true).is_none());
        Ok(())
    }

    #[test]
    fn a_saved_request_returns_only_to_its_assistant() -> TestResult {
        let here = instance("one")?;
        let definition = definition()?;
        let request = MobileAssistantSessionRequest::new(saved()?);
        let document = request.document().ok_or("document")?;
        let back = restored(&document, &here, &definition).ok_or("restored")?;
        assert!(back == saved()? && back.apply() == saved()?.apply());
        assert_eq!(
            request.operation(),
            MobileAssistantSessionOperation::Instruct
        );
        assert_eq!(request.chat_name().as_deref(), Some("Build"));

        let mut restarted = here.clone();
        restarted.coordinator.epoch = NonZeroU64::new(2).ok_or("epoch")?;
        assert!(restored(&document, &restarted, &definition).is_some());
        assert!(restored(&document, &instance("two")?, &definition).is_none());
        let mut moved = here.clone();
        moved.coordinator.node = NodeId::try_from_str("other")?;
        assert!(restored(&document, &moved, &definition).is_none());

        for (field, value) in [
            ("version", json!(2)),
            ("review", json!("short")),
            ("request_id", json!("")),
            ("extra", json!(true)),
        ] {
            let mut changed: serde_json::Value = serde_json::from_str(&document)?;
            changed[field] = value;
            assert!(restored(&changed.to_string(), &here, &definition).is_none());
        }
        let padded = document + &" ".repeat(MAX_DOCUMENT_BYTES);
        assert!(restored(&padded, &here, &definition).is_none());
        assert!(restored("", &here, &definition).is_none());
        Ok(())
    }

    #[test]
    fn a_lookup_waits_until_the_change_can_no_longer_act() -> TestResult {
        let end = at(90)?;
        assert!(!may_look_up(false, at(89)?, end));
        assert!(may_look_up(false, end, end));
        assert!(may_look_up(false, at(91)?, end));
        assert!(may_look_up(true, at(1)?, end));

        let request = MobileAssistantSessionRequest::new(saved()?);
        assert!(!request.received.load(Ordering::Acquire));
        let shown = request.learn(&AssistantSessionReceipt {
            request_id: "request-1".into(),
            session: session("s1")?,
            state: AssistantSessionControlState::Requested,
            recorded_at: at(5)?,
            replay: false,
        });
        assert!(request.received.load(Ordering::Acquire));
        assert!(matches!(
            shown,
            Shown::Receipt {
                outcome: MobileAssistantSessionOutcome::Requested,
                ..
            }
        ));
        Ok(())
    }

    #[test]
    fn a_requested_stop_is_never_a_stopped_one() {
        use AssistantSessionControlState as Reported;
        use MobileAssistantSessionOutcome as Outcome;
        for (state, expected) in [
            (Reported::Requested, Outcome::Requested),
            (Reported::Accepted, Outcome::Accepted),
            (Reported::Ended, Outcome::Stopped),
            (Reported::AlreadyEnded, Outcome::AlreadyEnded),
            (Reported::OutcomeUnknown, Outcome::Unknown),
        ] {
            assert_eq!(outcome(state), expected);
        }
    }

    #[test]
    fn a_refused_write_leaves_the_outcome_open() {
        for status in [Status::Revoked, Status::Denied, Status::Busy] {
            assert_eq!(refused_write(status), Status::Unconfirmed);
        }
        // The connection failed, so nothing was sent.
        assert_eq!(refused_write(Status::Unavailable), Status::Unavailable);
        assert_eq!(refused_inspect(Status::Denied), Status::Unsupported);
        assert_eq!(refused_inspect(Status::Revoked), Status::Unavailable);
        assert_eq!(refused_read(Status::Revoked), Status::RefreshRequired);
        assert_eq!(refused_read(Status::Denied), Status::Denied);
        assert_eq!(refused_read(Status::Busy), Status::Busy);
    }
}

#[cfg(all(test, not(feature = "onion")))]
#[tokio::test]
async fn other_chats_need_a_verified_visit() {
    let visit = MobilePersonalUiaVisit {};
    let page = visit
        .assistant_sessions(MobileAssistantSessionsCommand::Load, None)
        .await;
    assert_eq!(page.status, Status::Unsupported);
    assert!(page.rights.is_none() && page.result.is_none() && page.review.is_none());
    assert!(visit.restore_assistant_session(String::new()).is_none());
}
