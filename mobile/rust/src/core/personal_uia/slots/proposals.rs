//! Changes read from the messages of the owner. The owner previews a proposal
//! and confirms exactly that preview. A decision is sent once, and afterwards
//! only its status is read. The app names a proposal by its opaque ID and a
//! message by the selector of the visible page, or in a named conversation by
//! its commit time. It never supplies a revision, a digest or a review token.

use super::super::{MobileLearningScope, MobilePersonalUiaSettingsStatus as Status, MobileWeekday};
use super::{MobilePersonaEdit, MobilePersonalUiaVisit};
use std::sync::Arc;

#[cfg(feature = "onion")]
use {
    super::super::{
        PersonalUiaLane, PersonalUiaReader, history::VisibleNotes, settings::ReviewedOperation,
        valid_interval,
    },
    harw_protocol::uia::{
        AssistantCapability, AssistantHistoryMessage, AssistantHistoryRole, AssistantInstanceKey,
        AssistantIntentBlock, AssistantIntentBody, AssistantIntentCondition,
        AssistantIntentDecision, AssistantIntentEnd, AssistantIntentQuestion,
        AssistantIntentReceipt, AssistantIntentRepeat, AssistantIntentRow, AssistantIntentRule,
        AssistantIntentState, AssistantIntentTarget, AssistantIntentTargetKind,
        AssistantIntentWeekday, AssistantIntentWish, AssistantIntentsAction, AssistantIntentsReply,
        AssistantIntentsRequest, AssistantIntentsResult, AssistantPermissionsRequest,
        AssistantPersonaEdit, AssistantPersonaFieldEdit, AssistantThreadId,
        is_personal_interaction_item_id,
    },
    harw_types::{ItemId, SessionId, ThreadId},
    jiff::Timestamp,
    std::{
        num::NonZeroU64,
        sync::{Mutex, Weak},
        time::{Duration, Instant},
    },
};

/// Longest use of one answer without a new read.
#[cfg(feature = "onion")]
const LEASE_MILLIS: u64 = 90_000;
/// A preview needs this much of the grant of the list. Otherwise it reads the
/// grant again.
#[cfg(feature = "onion")]
const REVIEW_REST: Duration = Duration::from_secs(45);
/// More pages than any list has, with one new start.
#[cfg(feature = "onion")]
const MAX_READS: usize = 64;

/// Only a candidate. An older host is noticed on the first read.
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
pub enum MobileProposalState {
    Pending,
    NeedsAnswer,
    Confirmed,
    Started,
    /// The target feature recorded the change. No work has to be finished.
    Applied,
    Failed,
    /// Nobody knows the outcome. It is never tried again.
    Uncertain,
    Dismissed,
    Retracted,
    Expired,
}

/// What the owner still has to say in a new message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileProposalQuestion {
    Time,
    Source,
    Schedule,
    Target,
}

/// Why a proposal cannot be confirmed now.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileProposalBlock {
    NotSupported,
    NotEnrolled,
    Paused,
    Expired,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileProposalDecision {
    Confirm,
    Dismiss,
    /// Only while the effect has not started.
    Withdraw,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileProposalTargetKind {
    Schedule,
    Work,
    Session,
    Goal,
    Project,
    Memory,
    Note,
    /// The label is no name. Show only the kind.
    Persona,
    /// The label is no name. Show only the kind.
    Conversation,
    /// A watch that this device created.
    Watch,
    /// A research topic of the notebook.
    Topic,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileProposalTarget {
    pub kind: MobileProposalTargetKind,
    pub label: String,
    /// None means that the target has no known revision.
    pub revision: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileProposalCondition {
    NeedsInput,
    Completed,
    Failed,
    Stale,
    Changed,
}

#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileProposalRule {
    Daily,
    Weekdays {
        days: Vec<MobileWeekday>,
    },
    /// A shorter month uses its last day.
    MonthDay {
        day: u8,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileProposalEnd {
    Until { at: String },
    Count { runs: u16 },
}

#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileProposalRepeat {
    pub rule: MobileProposalRule,
    /// None means that the owner named no end.
    pub end: Option<MobileProposalEnd>,
}

/// The exact change. A missing part is unknown, never empty or zero.
#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileProposalBody {
    Note {
        text: String,
    },
    Checklist {
        title: Option<String>,
        items: Vec<String>,
    },
    Remind {
        text: String,
        /// None means that the message named no usable time.
        due_at: Option<String>,
        time_zone: String,
        repeat: Option<MobileProposalRepeat>,
    },
    Research {
        topic: String,
        url: Option<String>,
        due_at: Option<String>,
        time_zone: String,
        repeat: Option<MobileProposalRepeat>,
    },
    Watch {
        /// None means that the message named no single target.
        target: Option<MobileProposalTarget>,
        condition: MobileProposalCondition,
        /// None lasts until the watch is removed.
        expires_at: Option<String>,
    },
    Plan {
        objective: String,
    },
    Execute {
        objective: String,
        /// None leaves the choice to the host.
        workspace: Option<String>,
    },
    /// Corrects one memory entry.
    Correct {
        target: MobileProposalTarget,
        text: String,
    },
    Cancel {
        /// None means that the message named no single target.
        target: Option<MobileProposalTarget>,
    },
    Persona {
        fields: Vec<MobilePersonaEdit>,
    },
    Remember {
        text: String,
        scope: Option<MobileLearningScope>,
        context: Option<String>,
    },
    SkipConversation,
    DoNotGeneralize,
    /// Think about a question of the owner again later.
    Reflect {
        text: String,
        due_at: Option<String>,
        time_zone: String,
        repeat: Option<MobileProposalRepeat>,
    },
    /// A regular short overview of new results.
    Briefing {
        text: String,
        due_at: Option<String>,
        time_zone: String,
        /// None is still a question, because an overview always repeats.
        repeat: Option<MobileProposalRepeat>,
    },
    /// Research on one existing topic over several sources.
    Survey {
        /// None means that the message named no single topic.
        target: Option<MobileProposalTarget>,
        text: String,
        due_at: Option<String>,
        time_zone: String,
        repeat: Option<MobileProposalRepeat>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileProposalReceipt {
    pub target: MobileProposalTarget,
    pub recorded_at: String,
}

#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileProposal {
    /// Opaque. Never display it.
    pub id: String,
    pub body: MobileProposalBody,
    pub state: MobileProposalState,
    pub question: Option<MobileProposalQuestion>,
    /// Possible answers to the question. Only a new message answers it.
    pub candidates: Vec<MobileProposalTarget>,
    /// Known only for a row of the list.
    pub block: Option<MobileProposalBlock>,
    pub receipt: Option<MobileProposalReceipt>,
    pub created_at: String,
    pub expires_at: String,
    pub can_confirm: bool,
    pub can_dismiss: bool,
    pub can_withdraw: bool,
}

#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileProposalResult {
    /// The proposal as the host would decide it now.
    Review {
        decision: MobileProposalDecision,
        row: MobileProposal,
    },
    Decided {
        row: MobileProposal,
        /// The host had already stored this decision.
        replayed: bool,
    },
    /// The host has no record of this request. That is no proof that nothing
    /// was changed.
    NoRecord,
    /// Nothing was changed.
    Refused { reason: MobileProposalBlock },
    /// The proposal is no longer as shown. Nothing was changed.
    Conflict,
    /// This device may read but not decide. Nothing was changed.
    Protected,
}

/// Names the rows of one read.
#[derive(uniffi::Object)]
pub struct MobileProposalList {
    #[cfg(feature = "onion")]
    reader: Weak<PersonalUiaReader>,
    #[cfg(feature = "onion")]
    grant: NonZeroU64,
    #[cfg(feature = "onion")]
    until: Instant,
    /// None is the main conversation.
    #[cfg(feature = "onion")]
    thread: Option<AssistantThreadId>,
    /// Newest first.
    #[cfg(feature = "onion")]
    rows: Vec<Listed>,
}

/// Single-use permission to send exactly the previewed decision.
#[derive(uniffi::Object)]
pub struct MobileProposalReview {
    #[cfg(feature = "onion")]
    reader: Weak<PersonalUiaReader>,
    #[cfg(feature = "onion")]
    saved: Mutex<Option<Authority>>,
}

/// Names one decision, also after a lost connection. It can only read the
/// status and never repeats the decision.
#[derive(uniffi::Object)]
pub struct MobileProposalRequest {
    #[cfg(feature = "onion")]
    instance: AssistantInstanceKey,
    #[cfg(feature = "onion")]
    request_id: String,
}

#[derive(uniffi::Record)]
pub struct MobileProposalsPage {
    pub status: Status,
    /// Whether this device may decide.
    pub writable: bool,
    /// False means that more proposals may exist.
    pub complete: bool,
    /// Newest first, without what was dismissed, withdrawn or has expired.
    pub rows: Vec<MobileProposal>,
    /// Present exactly with the status `Ready`.
    pub list: Option<Arc<MobileProposalList>>,
    /// False if the host answered only the list for older apps, so a newer kind
    /// can be missing.
    #[uniffi(default = false)]
    pub all_kinds: bool,
    /// The named conversation of these rows. None is the main one.
    #[uniffi(default = None)]
    pub thread: Option<String>,
}

impl MobileProposalsPage {
    fn missing(status: Status) -> Self {
        Self {
            status,
            writable: false,
            complete: false,
            rows: Vec::new(),
            list: None,
            all_kinds: false,
            thread: None,
        }
    }
}

#[derive(uniffi::Record)]
pub struct MobileProposalAnswer {
    pub status: Status,
    pub valid_for_millis: u64,
    pub result: Option<MobileProposalResult>,
    /// Present exactly with a preview.
    pub review: Option<Arc<MobileProposalReview>>,
    /// Present with a preview, so that it survives a lost decision, and after a
    /// decision without a final answer. Absent after a decision that changed
    /// nothing.
    pub request: Option<Arc<MobileProposalRequest>>,
}

impl MobileProposalAnswer {
    fn missing(status: Status) -> Self {
        Self {
            status,
            valid_for_millis: 0,
            result: None,
            review: None,
            request: None,
        }
    }
}

#[uniffi::export]
impl MobilePersonalUiaVisit {
    /// The proposals of the main conversation. It never occupies the lane of a
    /// foreground read. `Unsupported` means that the host does not have them.
    pub async fn proposals(&self) -> MobileProposalsPage {
        #[cfg(feature = "onion")]
        {
            self.list_proposals(None)
                .await
                .unwrap_or_else(MobileProposalsPage::missing)
        }
        #[cfg(not(feature = "onion"))]
        MobileProposalsPage::missing(Status::Unsupported)
    }

    /// The proposals of a named conversation. An invalid ID and the
    /// conversation of a project give no list, never the one of the main
    /// conversation.
    pub async fn thread_proposals(&self, thread: String) -> MobileProposalsPage {
        #[cfg(feature = "onion")]
        {
            match named_thread(&thread) {
                Some(thread) => self
                    .list_proposals(Some(thread))
                    .await
                    .unwrap_or_else(MobileProposalsPage::missing),
                None => MobileProposalsPage::missing(Status::Denied),
            }
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = thread;
            MobileProposalsPage::missing(Status::Unsupported)
        }
    }

    /// The IDs that belong below this message of the visible page, oldest
    /// first. The message is named by its selector, and in a named conversation
    /// by its commit time. This reads local state only.
    pub fn proposals_below(&self, list: Arc<MobileProposalList>, message: String) -> Vec<String> {
        #[cfg(feature = "onion")]
        {
            self.placed_proposals(&list, &message).unwrap_or_default()
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (list, message);
            Vec::new()
        }
    }

    /// The own message behind a proposal, if it is complete and on display.
    pub fn proposal_source(&self, list: Arc<MobileProposalList>, id: String) -> Option<String> {
        #[cfg(feature = "onion")]
        {
            let page = self.proposal_page(&list)?;
            source_text(&page.page.messages, &list.row(&id)?.source)
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (list, id);
            None
        }
    }

    /// Changes nothing and uses nothing up. The same preview may be asked for
    /// again.
    pub async fn preview_proposal(
        &self,
        list: Arc<MobileProposalList>,
        id: String,
        decision: MobileProposalDecision,
    ) -> MobileProposalAnswer {
        #[cfg(feature = "onion")]
        {
            self.review_proposal(&list, &id, decision)
                .await
                .unwrap_or_else(MobileProposalAnswer::missing)
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (list, id, decision);
            MobileProposalAnswer::missing(Status::Unsupported)
        }
    }

    /// Sends exactly the previewed decision once. This uses up the review, even
    /// if it fails.
    pub async fn decide_proposal(&self, review: Arc<MobileProposalReview>) -> MobileProposalAnswer {
        #[cfg(feature = "onion")]
        {
            self.apply_proposal(&review)
                .await
                .unwrap_or_else(MobileProposalAnswer::missing)
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = review;
            MobileProposalAnswer::missing(Status::Unsupported)
        }
    }

    /// Whether a sent decision belongs to the assistant of this visit.
    pub fn follows_proposal(&self, request: Arc<MobileProposalRequest>) -> bool {
        #[cfg(feature = "onion")]
        {
            request.instance == self.reader.expected.key
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = request;
            false
        }
    }

    /// Reads what became of one decision. Nothing is sent again. It never
    /// occupies the lane of a foreground read.
    pub async fn proposal_status(
        &self,
        request: Arc<MobileProposalRequest>,
    ) -> MobileProposalAnswer {
        #[cfg(feature = "onion")]
        {
            // The request stays readable whatever happens to this read.
            let mut answer = self
                .read_proposal_status(&request)
                .await
                .unwrap_or_else(MobileProposalAnswer::missing);
            if !settled(&answer) {
                answer.request = Some(request);
            }
            answer
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = request;
            MobileProposalAnswer::missing(Status::Unsupported)
        }
    }
}

/// Whether nothing more can become known about a decision.
#[cfg(feature = "onion")]
fn settled(answer: &MobileProposalAnswer) -> bool {
    use MobileProposalState as State;
    answer.result.as_ref().is_some_and(|result| {
        !matches!(
            result,
            MobileProposalResult::Decided { row, .. }
                if matches!(row.state, State::Confirmed | State::Started | State::Uncertain)
        )
    })
}

/// What the app may not supply about a listed proposal.
#[cfg(feature = "onion")]
struct Listed {
    id: String,
    revision: u64,
    source: ItemId,
}

#[cfg(feature = "onion")]
impl MobileProposalList {
    fn row(&self, id: &str) -> Option<&Listed> {
        self.rows.iter().find(|row| row.id == id)
    }
}

#[cfg(feature = "onion")]
struct Authority {
    grant: NonZeroU64,
    until: Instant,
    id: String,
    expected: u64,
    decision: AssistantIntentDecision,
    review: String,
    review_until: Timestamp,
    request_id: String,
}

/// The host can still refuse after it stored the decision, so then the outcome
/// is open. The permission read just before already ended the view of a
/// withdrawn grant, so a refused read never does.
#[cfg(feature = "onion")]
fn refused(status: Status, writing: bool, first: bool) -> Status {
    match status {
        Status::Revoked | Status::Denied | Status::Busy if writing => Status::Unconfirmed,
        // Refused before the request, so the host does not have the function.
        Status::Denied if first => Status::Unsupported,
        Status::Revoked => Status::Unavailable,
        status => status,
    }
}

/// Only an older host refuses the form that names every kind, and it answers
/// like a lost connection. After one answer in that form the host is no older
/// one.
#[cfg(feature = "onion")]
fn only_older(status: Status, all: bool, known: bool) -> bool {
    all && !known && status == Status::Unavailable
}

/// `all` also asks for the kinds that an older app cannot read.
#[cfg(feature = "onion")]
fn list_action(
    all: bool,
    thread: Option<AssistantThreadId>,
    offset: u16,
    expected: Option<u64>,
) -> AssistantIntentsAction {
    let include_closed = true;
    if all {
        AssistantIntentsAction::ListAll {
            thread,
            include_closed,
            offset,
            expected,
        }
    } else {
        AssistantIntentsAction::List {
            thread,
            include_closed,
            offset,
            expected,
        }
    }
}

/// None for an invalid ID and for the conversation of a project, which has no
/// proposals.
#[cfg(feature = "onion")]
fn named_thread(thread: &str) -> Option<AssistantThreadId> {
    AssistantThreadId::parse(thread)
        .ok()
        .filter(|thread| thread.project_part().is_none())
}

/// The only message with exactly this commit time, in the text form of the
/// visible page.
#[cfg(feature = "onion")]
fn at_time<'a>(
    messages: &'a [AssistantHistoryMessage],
    times: Option<&[Timestamp]>,
    message: &str,
) -> Option<&'a str> {
    let times = times.filter(|times| times.len() == messages.len())?;
    let mut matching = messages
        .iter()
        .zip(times)
        .filter(|(_, time)| time.to_string() == message);
    let (row, _) = matching.next()?;
    matching.next().is_none().then(|| row.id.as_str())
}

/// The message below which the proposals of `source` belong: its reply, or
/// itself while no complete reply is on the page.
#[cfg(feature = "onion")]
fn place<'a>(messages: &'a [AssistantHistoryMessage], source: &ItemId) -> Option<&'a ItemId> {
    // Only such a message has a selector.
    let selectable = |row: &&AssistantHistoryMessage| !row.truncated && !row.text.trim().is_empty();
    let mut rows = messages.iter().skip_while(|row| row.id != *source);
    let message = rows
        .next()
        .filter(|row| row.role == AssistantHistoryRole::User)?;
    rows.find(|row| !is_personal_interaction_item_id(&row.id))
        .filter(|row| row.role == AssistantHistoryRole::Assistant)
        .filter(selectable)
        .or_else(|| Some(message).filter(selectable))
        .map(|row| &row.id)
}

#[cfg(feature = "onion")]
fn source_text(messages: &[AssistantHistoryMessage], source: &ItemId) -> Option<String> {
    let mut matching = messages.iter().filter(|row| row.id == *source);
    let row = matching.next()?;
    (matching.next().is_none() && row.role == AssistantHistoryRole::User && !row.truncated)
        .then(|| row.text.clone())
}

#[cfg(feature = "onion")]
impl MobilePersonalUiaVisit {
    /// The current grant and the time until this device must ask again.
    async fn proposal_grant(&self, lane: PersonalUiaLane) -> Result<(NonZeroU64, u64), Status> {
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
        Ok((
            permissions.grant_revision,
            valid_interval(permissions.checked_at, permissions.expires_at),
        ))
    }

    async fn send_intents(
        &self,
        grant_revision: NonZeroU64,
        action: AssistantIntentsAction,
        operation: ReviewedOperation,
        lane: PersonalUiaLane,
    ) -> Result<AssistantIntentsReply, Status> {
        let writing = action.writes();
        let first = matches!(
            action,
            AssistantIntentsAction::List { offset: 0, .. }
                | AssistantIntentsAction::ListAll { offset: 0, .. }
        );
        let request = AssistantIntentsRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision,
            action,
        };
        request.validate().map_err(|_| Status::RefreshRequired)?;
        self.reader
            .exchange_intents(request, operation, lane)
            .await
            .map_err(|status| refused(status, writing, first))
    }

    fn proposal_request(&self, request_id: String) -> Arc<MobileProposalRequest> {
        Arc::new(MobileProposalRequest {
            instance: self.reader.expected.key.clone(),
            request_id,
        })
    }

    /// The visible page of the conversation of a list, for a list of this visit.
    fn proposal_page(&self, list: &MobileProposalList) -> Option<Arc<VisibleNotes>> {
        if !list.reader.ptr_eq(&Arc::downgrade(&self.reader)) || !self.reader.current() {
            return None;
        }
        self.visible_notes
            .lock()
            .ok()
            .and_then(|page| page.clone())
            // A list never belongs to a page of another conversation.
            .filter(|page| {
                page.thread.as_ref().map(ThreadId::as_str)
                    == list.thread.as_ref().map(AssistantThreadId::as_str)
            })
    }

    fn placed_proposals(&self, list: &MobileProposalList, message: &str) -> Option<Vec<String>> {
        let page = self.proposal_page(list)?;
        let item = if page.thread.is_none() {
            page.item(message)
        } else {
            // A message of a named conversation has no selector.
            at_time(&page.page.messages, page.recorded_at.as_deref(), message)
        }?;
        Some(
            list.rows
                .iter()
                .rev()
                .filter(|row| {
                    place(&page.page.messages, &row.source).is_some_and(|id| id.as_str() == item)
                })
                .map(|row| row.id.clone())
                .collect(),
        )
    }

    async fn list_proposals(
        &self,
        thread: Option<AssistantThreadId>,
    ) -> Result<MobileProposalsPage, Status> {
        if !self.reader.current() {
            return Err(Status::RefreshRequired);
        }
        let started = Instant::now();
        let lane = PersonalUiaLane::Alert;
        let (grant, budget) = self.proposal_grant(lane).await?;
        let until = started + Duration::from_millis(budget.min(LEASE_MILLIS));
        let mut found = Vec::new();
        let mut writable = false;
        let mut complete = false;
        let mut restarted = false;
        let mut all = true;
        let mut known = false;
        let (mut offset, mut expected) = (0, None);
        for _ in 0..MAX_READS {
            let action = list_action(all, thread.clone(), offset, expected);
            let reply = match self
                .send_intents(grant, action, (false, Some(until)).into(), lane)
                .await
            {
                Ok(reply) => reply,
                // Asked again once. Neither read changes anything there.
                Err(status) if only_older(status, all, known) => {
                    all = false;
                    continue;
                }
                Err(status) if offset == 0 => return Err(status),
                // What was read stays, but it is not the whole list.
                Err(_) => break,
            };
            known = true;
            match reply.result {
                AssistantIntentsResult::Proposals { rows, next_offset } => {
                    writable = reply.writable;
                    found.extend(rows.into_iter().map(|row| (row, reply.checked_at)));
                    let Some(next) = next_offset else {
                        complete = true;
                        break;
                    };
                    offset = next;
                    expected = Some(reply.revision);
                }
                // The list changed between two pages.
                AssistantIntentsResult::Conflict {} if !restarted => {
                    restarted = true;
                    found.clear();
                    offset = 0;
                    expected = None;
                }
                AssistantIntentsResult::Conflict {} => break,
                _ => return Err(Status::Unavailable),
            }
        }
        if !self.reader.current() {
            return Err(Status::RefreshRequired);
        }
        found.retain(|(row, _)| kept(row.state));
        let list = MobileProposalList {
            reader: Arc::downgrade(&self.reader),
            grant,
            until,
            thread,
            rows: found
                .iter()
                .map(|(row, _)| Listed {
                    id: row.id.clone(),
                    revision: row.revision,
                    source: row.source.message.clone(),
                })
                .collect(),
        };
        Ok(MobileProposalsPage {
            status: Status::Ready,
            writable,
            complete,
            rows: found
                .into_iter()
                .map(|(row, checked_at)| shown(row, writable, checked_at))
                .collect(),
            all_kinds: all,
            thread: list
                .thread
                .as_ref()
                .map(|thread| thread.as_str().to_owned()),
            list: Some(Arc::new(list)),
        })
    }

    async fn review_proposal(
        &self,
        list: &MobileProposalList,
        id: &str,
        decision: MobileProposalDecision,
    ) -> Result<MobileProposalAnswer, Status> {
        if !list.reader.ptr_eq(&Arc::downgrade(&self.reader)) || !self.reader.current() {
            return Err(Status::RefreshRequired);
        }
        let expected = list.row(id).ok_or(Status::RefreshRequired)?.revision;
        let started = Instant::now();
        let lane = PersonalUiaLane::Activity;
        let (grant, until) = if list.until.saturating_duration_since(started) >= REVIEW_REST {
            (list.grant, list.until)
        } else {
            let (grant, budget) = self.proposal_grant(lane).await?;
            let budget = Duration::from_millis(budget.min(LEASE_MILLIS));
            (grant, started + budget)
        };
        let action = AssistantIntentsAction::Preview {
            id: id.to_owned(),
            expected,
            decision: decision.into(),
        };
        let reply = self
            .send_intents(grant, action, (false, Some(until)).into(), lane)
            .await?;
        let request_id = SessionId::new().as_str().to_owned();
        let (result, next, expires) = match reply.result {
            AssistantIntentsResult::Review {
                review,
                review_until,
                row,
            } => (
                MobileProposalResult::Review {
                    decision,
                    row: shown(*row, reply.writable, reply.checked_at),
                },
                Some((review, review_until)),
                reply.expires_at.min(review_until),
            ),
            AssistantIntentsResult::Refused { reason } => (
                MobileProposalResult::Refused {
                    reason: reason.into(),
                },
                None,
                reply.expires_at,
            ),
            AssistantIntentsResult::Conflict {} => {
                (MobileProposalResult::Conflict, None, reply.expires_at)
            }
            AssistantIntentsResult::Protected {} => {
                (MobileProposalResult::Protected, None, reply.expires_at)
            }
            _ => return Err(Status::Unavailable),
        };
        let valid_for_millis = valid_interval(reply.checked_at, expires).min(LEASE_MILLIS);
        let until = until.min(started + Duration::from_millis(valid_for_millis));
        if Instant::now() >= until || !self.reader.current() {
            return Err(Status::RefreshRequired);
        }
        let request = next
            .is_some()
            .then(|| self.proposal_request(request_id.clone()));
        let review = next.map(|(review, review_until)| {
            Arc::new(MobileProposalReview {
                reader: Arc::downgrade(&self.reader),
                saved: Mutex::new(Some(Authority {
                    grant,
                    until,
                    id: id.to_owned(),
                    expected,
                    decision: decision.into(),
                    review,
                    review_until,
                    request_id,
                })),
            })
        });
        Ok(MobileProposalAnswer {
            status: Status::Ready,
            valid_for_millis,
            result: Some(result),
            review,
            request,
        })
    }

    /// Single use. Taken before any suspension.
    fn proposal_authority(&self, review: &MobileProposalReview) -> Result<Authority, Status> {
        if !review.reader.ptr_eq(&Arc::downgrade(&self.reader)) {
            return Err(Status::RefreshRequired);
        }
        review
            .saved
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
            .filter(|saved| Instant::now() < saved.until && self.reader.current())
            .ok_or(Status::RefreshRequired)
    }

    async fn apply_proposal(
        &self,
        review: &MobileProposalReview,
    ) -> Result<MobileProposalAnswer, Status> {
        let saved = self.proposal_authority(review)?;
        let request = self.proposal_request(saved.request_id.clone());
        let action = AssistantIntentsAction::Apply {
            id: saved.id,
            expected: saved.expected,
            decision: saved.decision,
            review: saved.review,
            review_until: saved.review_until,
            request_id: saved.request_id,
        };
        let sent = self
            .send_intents(
                saved.grant,
                action,
                (true, Some(saved.until)).into(),
                PersonalUiaLane::Activity,
            )
            .await;
        match sent.and_then(answered) {
            Ok(answer) if settled(&answer) => Ok(answer),
            Ok(answer) => Ok(MobileProposalAnswer {
                request: Some(request),
                ..answer
            }),
            // Only now can the decision have taken effect without an answer.
            Err(Status::Unconfirmed) => Ok(MobileProposalAnswer {
                request: Some(request),
                ..MobileProposalAnswer::missing(Status::Unconfirmed)
            }),
            Err(status) => Err(status),
        }
    }

    async fn read_proposal_status(
        &self,
        request: &MobileProposalRequest,
    ) -> Result<MobileProposalAnswer, Status> {
        if !self.reader.current() || request.instance != self.reader.expected.key {
            return Err(Status::RefreshRequired);
        }
        let started = Instant::now();
        let lane = PersonalUiaLane::Alert;
        let (grant, budget) = self.proposal_grant(lane).await?;
        let until = started + Duration::from_millis(budget.min(LEASE_MILLIS));
        let action = AssistantIntentsAction::Status {
            request_id: request.request_id.clone(),
        };
        let reply = self
            .send_intents(grant, action, (false, Some(until)).into(), lane)
            .await?;
        answered(reply).map_err(|_| Status::Unavailable)
    }
}

/// The answer to a decision or to a status read. An unexpected one proves
/// nothing about the decision.
#[cfg(feature = "onion")]
fn answered(reply: AssistantIntentsReply) -> Result<MobileProposalAnswer, Status> {
    let decided = |row: AssistantIntentRow, replayed| MobileProposalResult::Decided {
        row: shown(row, reply.writable, reply.checked_at),
        replayed,
    };
    let result = match reply.result {
        AssistantIntentsResult::Applied { row, replayed } => decided(*row, replayed),
        AssistantIntentsResult::Outcome { row: Some(row) } => decided(*row, true),
        AssistantIntentsResult::Outcome { row: None } => MobileProposalResult::NoRecord,
        AssistantIntentsResult::Refused { reason } => MobileProposalResult::Refused {
            reason: reason.into(),
        },
        AssistantIntentsResult::Conflict {} => MobileProposalResult::Conflict,
        AssistantIntentsResult::Protected {} => MobileProposalResult::Protected,
        _ => return Err(Status::Unconfirmed),
    };
    Ok(MobileProposalAnswer {
        status: Status::Ready,
        valid_for_millis: valid_interval(reply.checked_at, reply.expires_at).min(LEASE_MILLIS),
        result: Some(result),
        review: None,
        request: None,
    })
}

/// A proposal that ended without an effect needs no card.
#[cfg(feature = "onion")]
fn kept(state: AssistantIntentState) -> bool {
    !matches!(
        state,
        AssistantIntentState::Dismissed
            | AssistantIntentState::Retracted
            | AssistantIntentState::Expired
    )
}

/// The host decides again. A pending proposal has only one way to end without
/// an effect, because dismissing and withdrawing it are the same.
#[cfg(feature = "onion")]
fn shown(row: AssistantIntentRow, writable: bool, checked_at: Timestamp) -> MobileProposal {
    use AssistantIntentState as State;
    MobileProposal {
        can_confirm: writable && row.confirmable(checked_at),
        can_dismiss: writable
            && matches!(row.state, State::Pending | State::NeedsAnswer)
            && checked_at < row.expires_at,
        can_withdraw: writable && row.state == State::Confirmed,
        id: row.id,
        body: row.body.into(),
        state: row.state.into(),
        question: row.question.map(Into::into),
        candidates: row.candidates.into_iter().map(Into::into).collect(),
        block: row.block.map(Into::into),
        receipt: row.receipt.map(Into::into),
        created_at: row.created_at.to_string(),
        expires_at: row.expires_at.to_string(),
    }
}

#[cfg(feature = "onion")]
fn persona_edit(row: AssistantPersonaFieldEdit) -> MobilePersonaEdit {
    MobilePersonaEdit {
        field: row.field.into(),
        value: match row.edit {
            AssistantPersonaEdit::Inherit {} => None,
            AssistantPersonaEdit::Set { value } => Some(value.into()),
        },
    }
}

#[cfg(feature = "onion")]
impl From<AssistantIntentBody> for MobileProposalBody {
    fn from(body: AssistantIntentBody) -> Self {
        let time = |at: Option<Timestamp>| at.map(|at| at.to_string());
        match body {
            AssistantIntentBody::Note { text } => Self::Note { text },
            AssistantIntentBody::Checklist { title, items } => Self::Checklist { title, items },
            AssistantIntentBody::Remind {
                text,
                due_at,
                time_zone,
                repeat,
            } => Self::Remind {
                text,
                due_at: time(due_at),
                time_zone,
                repeat: repeat.map(Into::into),
            },
            AssistantIntentBody::Research {
                topic,
                url,
                due_at,
                time_zone,
                repeat,
            } => Self::Research {
                topic,
                url,
                due_at: time(due_at),
                time_zone,
                repeat: repeat.map(Into::into),
            },
            AssistantIntentBody::Watch {
                target,
                condition,
                expires_at,
            } => Self::Watch {
                target: target.map(Into::into),
                condition: condition.into(),
                expires_at: time(expires_at),
            },
            AssistantIntentBody::Plan { objective } => Self::Plan { objective },
            AssistantIntentBody::Execute {
                objective,
                workspace,
            } => Self::Execute {
                objective,
                workspace,
            },
            AssistantIntentBody::Correct { target, text } => Self::Correct {
                target: target.into(),
                text,
            },
            AssistantIntentBody::Cancel { target } => Self::Cancel {
                target: target.map(Into::into),
            },
            AssistantIntentBody::PersonaPatch { fields } => Self::Persona {
                fields: fields.into_iter().map(persona_edit).collect(),
            },
            AssistantIntentBody::LearningWish { wish } => match wish {
                AssistantIntentWish::Remember {
                    text,
                    scope,
                    context,
                } => Self::Remember {
                    text,
                    scope: scope.map(Into::into),
                    context,
                },
                AssistantIntentWish::SkipConversation {} => Self::SkipConversation,
                AssistantIntentWish::DoNotGeneralize {} => Self::DoNotGeneralize,
            },
            AssistantIntentBody::Reflect {
                text,
                due_at,
                time_zone,
                repeat,
            } => Self::Reflect {
                text,
                due_at: time(due_at),
                time_zone,
                repeat: repeat.map(Into::into),
            },
            AssistantIntentBody::Briefing {
                text,
                due_at,
                time_zone,
                repeat,
            } => Self::Briefing {
                text,
                due_at: time(due_at),
                time_zone,
                repeat: repeat.map(Into::into),
            },
            AssistantIntentBody::Survey {
                target,
                text,
                due_at,
                time_zone,
                repeat,
            } => Self::Survey {
                target: target.map(Into::into),
                text,
                due_at: time(due_at),
                time_zone,
                repeat: repeat.map(Into::into),
            },
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantIntentTarget> for MobileProposalTarget {
    fn from(item: AssistantIntentTarget) -> Self {
        Self {
            kind: item.kind.into(),
            label: item.label,
            revision: item.revision,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantIntentReceipt> for MobileProposalReceipt {
    fn from(item: AssistantIntentReceipt) -> Self {
        Self {
            target: item.target.into(),
            recorded_at: item.recorded_at.to_string(),
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantIntentRepeat> for MobileProposalRepeat {
    fn from(item: AssistantIntentRepeat) -> Self {
        Self {
            rule: match item.rule {
                AssistantIntentRule::Daily {} => MobileProposalRule::Daily,
                AssistantIntentRule::Weekdays { days } => MobileProposalRule::Weekdays {
                    days: days.into_iter().map(Into::into).collect(),
                },
                AssistantIntentRule::MonthDay { day } => MobileProposalRule::MonthDay { day },
            },
            end: item.end.map(|end| match end {
                AssistantIntentEnd::Until { at } => MobileProposalEnd::Until { at: at.to_string() },
                AssistantIntentEnd::Count { runs } => MobileProposalEnd::Count { runs },
            }),
        }
    }
}

#[cfg(feature = "onion")]
macro_rules! projection {
    ($wire:ident, $mobile:ident, $($variant:ident),+) => {
        impl From<$wire> for $mobile {
            fn from(item: $wire) -> Self {
                match item {
                    $($wire::$variant => Self::$variant,)+
                }
            }
        }
    };
}

#[cfg(feature = "onion")]
projection!(
    AssistantIntentState,
    MobileProposalState,
    Pending,
    NeedsAnswer,
    Confirmed,
    Started,
    Applied,
    Failed,
    Uncertain,
    Dismissed,
    Retracted,
    Expired
);
#[cfg(feature = "onion")]
projection!(
    AssistantIntentQuestion,
    MobileProposalQuestion,
    Time,
    Source,
    Schedule,
    Target
);
#[cfg(feature = "onion")]
projection!(
    AssistantIntentBlock,
    MobileProposalBlock,
    NotSupported,
    NotEnrolled,
    Paused,
    Expired
);
#[cfg(feature = "onion")]
projection!(
    AssistantIntentTargetKind,
    MobileProposalTargetKind,
    Schedule,
    Work,
    Session,
    Goal,
    Project,
    Memory,
    Note,
    Persona,
    Conversation,
    Watch,
    Topic
);
#[cfg(feature = "onion")]
projection!(
    AssistantIntentCondition,
    MobileProposalCondition,
    NeedsInput,
    Completed,
    Failed,
    Stale,
    Changed
);
#[cfg(feature = "onion")]
projection!(
    AssistantIntentWeekday,
    MobileWeekday,
    Monday,
    Tuesday,
    Wednesday,
    Thursday,
    Friday,
    Saturday,
    Sunday
);

#[cfg(feature = "onion")]
impl From<MobileProposalDecision> for AssistantIntentDecision {
    fn from(item: MobileProposalDecision) -> Self {
        match item {
            MobileProposalDecision::Confirm => Self::Confirm,
            MobileProposalDecision::Dismiss => Self::Dismiss,
            MobileProposalDecision::Withdraw => Self::Retract,
        }
    }
}

#[cfg(all(test, feature = "onion"))]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn wire(state: &str) -> Value {
        json!({
            "id":"a1".repeat(32),"revision":3,
            "source":{"message":"item-1","digest":"b2".repeat(32)},
            "body":{"kind":"remind","text":"Water the garden","due_at":"2026-01-03T08:00:00Z",
                    "time_zone":"Europe/Berlin"},
            "state":state,"candidates":[],
            "created_at":"2026-01-02T09:00:00Z","expires_at":"2026-01-03T09:00:00Z"
        })
    }

    fn proposal(row: Value, writable: bool) -> TestResult<MobileProposal> {
        let row: AssistantIntentRow = serde_json::from_value(row)?;
        Ok(shown(row, writable, "2026-01-02T10:00:00Z".parse()?))
    }

    fn body(body: Value) -> TestResult<MobileProposalBody> {
        let mut row = wire("pending");
        row["body"] = body;
        Ok(proposal(row, true)?.body)
    }

    fn message(id: &str, role: AssistantHistoryRole, truncated: bool) -> AssistantHistoryMessage {
        AssistantHistoryMessage {
            id: ItemId(id.into()),
            role,
            text: "text".into(),
            truncated,
        }
    }

    fn placed(messages: &[AssistantHistoryMessage]) -> Option<&str> {
        place(messages, &ItemId("item-1".into())).map(ItemId::as_str)
    }

    #[test]
    fn a_proposal_belongs_below_the_reply_to_its_message() {
        use AssistantHistoryRole::{Assistant, User};
        let own = || message("item-1", User, false);
        let before = || message("reply-0", Assistant, false);
        let reply = |truncated| message("reply-1", Assistant, truncated);
        let opening = || {
            let id = format!("uia-opening-v1-{}", "ab".repeat(32));
            message(&id, Assistant, false)
        };

        assert_eq!(placed(&[before(), own(), reply(false)]), Some("reply-1"));
        assert_eq!(placed(&[own(), opening(), reply(false)]), Some("reply-1"));
        assert_eq!(placed(&[before(), own()]), Some("item-1"));
        assert_eq!(placed(&[own(), opening()]), Some("item-1"));
        assert_eq!(
            placed(&[own(), message("item-2", User, false), reply(false)]),
            Some("item-1")
        );
        assert_eq!(placed(&[own(), reply(true)]), Some("item-1"));
        assert_eq!(placed(&[message("item-1", User, true), reply(true)]), None);
        assert_eq!(
            placed(&[message("item-1", Assistant, false), reply(false)]),
            None
        );
        assert_eq!(placed(&[before()]), None);
    }

    #[test]
    fn only_one_complete_own_message_can_become_a_draft() {
        use AssistantHistoryRole::{Assistant, User};
        let text = |rows: &[AssistantHistoryMessage]| source_text(rows, &ItemId("item-1".into()));
        let own = || message("item-1", User, false);
        assert_eq!(text(&[own()]).as_deref(), Some("text"));
        assert!(text(&[own(), own()]).is_none());
        assert!(text(&[message("item-1", User, true)]).is_none());
        assert!(text(&[message("item-1", Assistant, false)]).is_none());
        assert!(text(&[]).is_none());
    }

    #[test]
    fn only_an_open_and_unblocked_proposal_offers_its_confirmation() -> TestResult {
        let rights = |row: Value, writable| -> TestResult<(bool, bool, bool)> {
            let row = proposal(row, writable)?;
            Ok((row.can_confirm, row.can_dismiss, row.can_withdraw))
        };
        assert_eq!(rights(wire("pending"), true)?, (true, true, false));
        assert_eq!(rights(wire("pending"), false)?, (false, false, false));

        let mut blocked = wire("pending");
        blocked["block"] = json!("not_enrolled");
        assert_eq!(rights(blocked, true)?, (false, true, false));

        let mut expired = wire("pending");
        expired["expires_at"] = json!("2026-01-02T10:00:00Z");
        assert_eq!(rights(expired, true)?, (false, false, false));

        let mut question = wire("needs_answer");
        question["question"] = json!("time");
        assert_eq!(rights(question, true)?, (false, true, false));

        assert_eq!(rights(wire("confirmed"), true)?, (false, false, true));
        assert_eq!(rights(wire("confirmed"), false)?, (false, false, false));
        for state in ["started", "applied", "failed", "uncertain", "dismissed"] {
            assert_eq!(rights(wire(state), true)?, (false, false, false), "{state}");
        }
        Ok(())
    }

    #[test]
    fn a_missing_part_stays_missing() -> TestResult {
        assert!(matches!(
            body(json!({"kind":"remind","text":"x","time_zone":"UTC"}))?,
            MobileProposalBody::Remind { due_at: None, repeat: None, time_zone, .. }
                if time_zone == "UTC"
        ));
        assert!(matches!(
            body(json!({"kind":"remind","text":"x","due_at":"2026-01-03T08:00:00Z",
                        "time_zone":"UTC","repeat":{"rule":{"kind":"weekdays",
                        "days":["monday","sunday"]}}}))?,
            MobileProposalBody::Remind { due_at: Some(due_at), repeat: Some(repeat), .. }
                if due_at == "2026-01-03T08:00:00Z" && repeat.end.is_none()
                    && matches!(&repeat.rule, MobileProposalRule::Weekdays { days }
                        if *days == [MobileWeekday::Monday, MobileWeekday::Sunday])
        ));
        assert!(matches!(
            body(json!({"kind":"watch","condition":"failed"}))?,
            MobileProposalBody::Watch {
                target: None,
                condition: MobileProposalCondition::Failed,
                expires_at: None,
            }
        ));
        assert!(matches!(
            body(json!({"kind":"cancel"}))?,
            MobileProposalBody::Cancel { target: None }
        ));
        assert!(matches!(
            body(json!({"kind":"execute","objective":"x"}))?,
            MobileProposalBody::Execute {
                workspace: None,
                ..
            }
        ));
        Ok(())
    }

    #[test]
    fn a_newer_kind_keeps_what_is_still_missing() -> TestResult {
        let due = "2026-01-03T08:00:00Z";
        assert!(matches!(
            body(json!({"kind":"reflect","text":"x","time_zone":"UTC"}))?,
            MobileProposalBody::Reflect { text, due_at: None, time_zone, repeat: None }
                if text == "x" && time_zone == "UTC"
        ));
        assert!(matches!(
            body(json!({"kind":"briefing","text":"x","due_at":due,"time_zone":"UTC",
                        "repeat":{"rule":{"kind":"daily"},"end":{"kind":"count","runs":4}}}))?,
            MobileProposalBody::Briefing { due_at: Some(at), repeat: Some(repeat), .. }
                if at == due && matches!(repeat.rule, MobileProposalRule::Daily)
                    && repeat.end == Some(MobileProposalEnd::Count { runs: 4 })
        ));
        assert!(matches!(
            body(json!({"kind":"briefing","text":"x","due_at":due,"time_zone":"UTC"}))?,
            MobileProposalBody::Briefing { repeat: None, .. }
        ));
        assert!(matches!(
            body(json!({"kind":"survey","text":"x","due_at":due,"time_zone":"UTC"}))?,
            MobileProposalBody::Survey { target: None, .. }
        ));
        let target = |kind: &str| json!({"kind":kind,"id":"target-1","label":"Garden"});
        assert!(matches!(
            body(json!({"kind":"survey","target":target("topic"),"text":"x","time_zone":"UTC"}))?,
            MobileProposalBody::Survey { target: Some(target), due_at: None, .. }
                if target.kind == MobileProposalTargetKind::Topic
                    && target.label == "Garden" && target.revision.is_none()
        ));
        assert!(matches!(
            body(json!({"kind":"cancel","target":target("watch")}))?,
            MobileProposalBody::Cancel { target: Some(target) }
                if target.kind == MobileProposalTargetKind::Watch
        ));
        Ok(())
    }

    #[test]
    fn a_list_request_names_its_form_and_its_conversation() -> TestResult {
        assert_eq!(
            serde_json::to_value(list_action(true, None, 0, None))?,
            json!({"kind":"list_all","include_closed":true,"offset":0})
        );
        let thread = named_thread("thread-1").ok_or("thread")?;
        for (all, kind) in [(true, "list_all"), (false, "list")] {
            assert_eq!(
                serde_json::to_value(list_action(all, Some(thread.clone()), 16, Some(9)))?,
                json!({"kind":kind,"thread":"thread-1","include_closed":true,
                       "offset":16,"expected":9})
            );
        }
        assert_eq!(
            serde_json::to_value(list_action(false, None, 0, None))?,
            json!({"kind":"list","include_closed":true,"offset":0})
        );
        Ok(())
    }

    #[test]
    fn only_an_older_host_is_asked_for_the_older_list() {
        assert!(only_older(Status::Unavailable, true, false));
        assert!(!only_older(Status::Unavailable, true, true));
        assert!(!only_older(Status::Unavailable, false, false));
        for status in [
            Status::Denied,
            Status::Unsupported,
            Status::Busy,
            Status::RefreshRequired,
        ] {
            assert!(!only_older(status, true, false), "{status:?}");
        }
    }

    #[test]
    fn a_project_and_an_invalid_id_name_no_conversation() {
        assert_eq!(
            named_thread("thread-1")
                .as_ref()
                .map(AssistantThreadId::as_str),
            Some("thread-1")
        );
        assert!(named_thread(&format!("project-{}", "ab".repeat(32))).is_none());
        assert!(named_thread("").is_none());
    }

    #[test]
    fn a_commit_time_names_at_most_one_message() -> TestResult {
        use AssistantHistoryRole::{Assistant, User};
        let rows = [
            message("item-1", User, false),
            message("reply-1", Assistant, false),
        ];
        let first: Timestamp = "2026-01-02T09:00:00Z".parse()?;
        let second: Timestamp = "2026-01-02T09:00:00.5Z".parse()?;
        let name = second.to_string();
        assert_eq!(
            at_time(&rows, Some(&[first, second]), &name),
            Some("reply-1")
        );
        assert_eq!(at_time(&rows, Some(&[second, second]), &name), None);
        assert_eq!(at_time(&rows, Some(&[first, first]), &name), None);
        assert_eq!(at_time(&rows, Some(&[second]), &name), None);
        assert_eq!(at_time(&rows, None, &name), None);
        Ok(())
    }

    #[test]
    fn every_target_kind_of_the_host_is_known() -> TestResult {
        for (name, kind) in [
            ("schedule", MobileProposalTargetKind::Schedule),
            ("work", MobileProposalTargetKind::Work),
            ("note", MobileProposalTargetKind::Note),
            ("persona", MobileProposalTargetKind::Persona),
            ("conversation", MobileProposalTargetKind::Conversation),
            ("watch", MobileProposalTargetKind::Watch),
            ("topic", MobileProposalTargetKind::Topic),
        ] {
            let mut row = wire("applied");
            row["receipt"] = json!({
                "target":{"kind":name,"id":"target-1","label":"Garden","revision":4},
                "receipt":"ef".repeat(32),"recorded_at":"2026-01-02T10:00:00Z"
            });
            let receipt = proposal(row, true)?.receipt.ok_or("receipt")?;
            assert_eq!(receipt.target.kind, kind);
            assert_eq!(receipt.target.revision, Some(4));
        }
        Ok(())
    }

    #[test]
    fn a_dropped_owner_value_is_no_empty_value() -> TestResult {
        let shown = body(json!({"kind":"persona_patch","fields":[
            {"field":"name","edit":{"kind":"set","value":{"kind":"text","text":"Mira"}}},
            {"field":"humor","edit":{"kind":"inherit"}}
        ]}))?;
        let MobileProposalBody::Persona { fields } = shown else {
            return Err("no persona".into());
        };
        assert_eq!(
            fields
                .iter()
                .map(|row| row.value.is_some())
                .collect::<Vec<_>>(),
            [true, false]
        );
        Ok(())
    }

    #[test]
    fn an_open_decision_can_only_be_looked_up() -> TestResult {
        let answer = |result| MobileProposalAnswer {
            result,
            ..MobileProposalAnswer::missing(Status::Ready)
        };
        assert!(!settled(&answer(None)));
        for (state, end) in [
            ("confirmed", false),
            ("started", false),
            ("uncertain", false),
            ("applied", true),
            ("failed", true),
            ("dismissed", true),
            ("retracted", true),
        ] {
            let decided = MobileProposalResult::Decided {
                row: proposal(wire(state), true)?,
                replayed: false,
            };
            assert_eq!(settled(&answer(Some(decided))), end, "{state}");
        }
        for result in [
            MobileProposalResult::NoRecord,
            MobileProposalResult::Conflict,
            MobileProposalResult::Protected,
            MobileProposalResult::Refused {
                reason: MobileProposalBlock::Paused,
            },
        ] {
            assert!(settled(&answer(Some(result))));
        }
        Ok(())
    }

    #[test]
    fn a_refusal_means_something_else_for_a_read_and_for_a_decision() {
        for status in [Status::Revoked, Status::Denied, Status::Busy] {
            assert_eq!(refused(status, true, false), Status::Unconfirmed);
        }
        assert_eq!(refused(Status::Denied, false, true), Status::Unsupported);
        assert_eq!(refused(Status::Denied, false, false), Status::Denied);
        assert_eq!(refused(Status::Revoked, false, true), Status::Unavailable);
        assert_eq!(refused(Status::Revoked, false, false), Status::Unavailable);
        assert_eq!(refused(Status::Busy, false, true), Status::Busy);
        assert_eq!(
            refused(Status::Unavailable, true, false),
            Status::Unavailable
        );
    }

    #[test]
    fn only_a_proposal_that_ended_without_effect_loses_its_card() {
        use AssistantIntentState as State;
        for state in [
            State::Pending,
            State::Applied,
            State::Failed,
            State::Uncertain,
        ] {
            assert!(kept(state));
        }
        for state in [State::Dismissed, State::Retracted, State::Expired] {
            assert!(!kept(state));
        }
    }
}

#[cfg(all(test, not(feature = "onion")))]
#[tokio::test]
async fn proposals_need_a_verified_visit() {
    let visit = MobilePersonalUiaVisit {};
    assert!(!available(&visit));
    let page = visit.proposals().await;
    assert_eq!(page.status, Status::Unsupported);
    assert!(page.rows.is_empty() && page.list.is_none() && !page.complete);
    let named = visit.thread_proposals("thread-1".into()).await;
    assert_eq!(named.status, Status::Unsupported);
    assert!(named.rows.is_empty() && named.list.is_none() && named.thread.is_none());
    let list = Arc::new(MobileProposalList {});
    assert!(
        visit
            .proposals_below(list.clone(), "message".into())
            .is_empty()
    );
    assert!(visit.proposal_source(list.clone(), "id".into()).is_none());
    let answer = visit
        .preview_proposal(list, "id".into(), MobileProposalDecision::Confirm)
        .await;
    assert_eq!(answer.status, Status::Unsupported);
    assert!(answer.review.is_none() && answer.request.is_none());
    let review = Arc::new(MobileProposalReview {});
    assert_eq!(
        visit.decide_proposal(review).await.status,
        Status::Unsupported
    );
    let request = Arc::new(MobileProposalRequest {});
    assert!(!visit.follows_proposal(request.clone()));
    assert_eq!(
        visit.proposal_status(request).await.status,
        Status::Unsupported
    );
}
