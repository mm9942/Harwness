//! Questions and approvals that the background work of the assistant waits
//! for. The list stays readable without the answer right, which only the list
//! itself reports. The app names a row by its position on the page and never by
//! an approval ID. An answer is sent once, and afterwards only its state is
//! read. These are not the approvals of an ordinary session.

use super::super::MobilePersonalUiaSettingsStatus as Status;
use super::MobilePersonalUiaVisit;
use std::sync::Arc;

#[cfg(feature = "onion")]
use {
    super::super::{PersonalUiaLane, PersonalUiaReader, valid_interval},
    harw_protocol::uia::{
        ASSISTANT_APPROVALS_PAGE, AssistantApprovalDecision, AssistantApprovalEffect,
        AssistantApprovalKind, AssistantApprovalLocalReason, AssistantApprovalRow,
        AssistantApprovalState, AssistantApprovalsAction, AssistantApprovalsReply,
        AssistantApprovalsRequest, AssistantApprovalsResult, AssistantCapability,
        AssistantInstanceKey, AssistantPermissionsRequest,
    },
    jiff::Timestamp,
    std::{
        num::NonZeroU64,
        sync::{Mutex, Weak},
        time::{Duration, Instant},
    },
};

/// Longest display of one answer without a new read.
#[cfg(feature = "onion")]
const LEASE_MILLIS: u64 = 90_000;
/// Time to read a question and to write a note. The approval ID commits to
/// everything the row shows, so the host refuses a changed question.
#[cfg(feature = "onion")]
const WRITING_MILLIS: u64 = 900_000;

/// Only a candidate. The first read asks for the right to observe activity,
/// and an older host is noticed only then.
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
pub enum MobileWorkApprovalKind {
    Question,
    Approval,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileWorkApprovalDecision {
    /// Releases exactly this one step of the job.
    Approve,
    /// Ends the job for good.
    Deny,
}

/// What an approval does with the note.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileWorkApprovalEffect {
    NoteToWorkers,
    /// Nobody reads a note, so do not offer one.
    RecheckOnly,
}

/// Why only the coordinator can answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileWorkApprovalLocalReason {
    QuestionIncomplete,
    QuestionTooLong,
    LaunchUnbound,
    /// The time of the job is used up, so no approval can continue it.
    Expired,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileWorkApprovalState {
    /// No answer was recorded.
    Pending,
    /// Recorded only. This is no proof that the job already continues.
    Approved,
    Denied,
    /// This question is no longer open, and no known answer belongs to it.
    Closed,
    /// Nobody knows the outcome. Neither a success nor a failure.
    Unknown,
}

/// One waiting job, complete and unshortened.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileWorkApproval {
    /// Only for display. No command accepts it.
    pub approval_id: Option<String>,
    pub local_only: Option<MobileWorkApprovalLocalReason>,
    pub kind: MobileWorkApprovalKind,
    pub title: Option<String>,
    pub question: String,
    pub workspace: Option<String>,
    pub scope: Option<String>,
    /// None means that the host did not report it.
    pub effect: Option<MobileWorkApprovalEffect>,
    pub created_at: String,
    /// None means that no expiry was reported.
    pub expires_at: Option<String>,
    /// How long this row can be answered, counted from the start of the call.
    /// Zero for a local row, without the answer right and after its expiry.
    pub answerable_for_millis: u64,
}

#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileWorkApprovalsCommand {
    /// The first page.
    Load,
    /// The page after the reviewed one.
    More,
    /// Sends exactly one answer once. `index` is a position on the reviewed
    /// page. `note` belongs only to an approval.
    Answer {
        index: u32,
        decision: MobileWorkApprovalDecision,
        note: Option<String>,
    },
}

#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileWorkApprovalsResult {
    Page {
        rows: Vec<MobileWorkApproval>,
        /// All open entries. None means not countable, which is not zero.
        pending: Option<u32>,
        more: bool,
    },
    State {
        state: MobileWorkApprovalState,
        /// None means that the time was not recorded.
        decided_at: Option<String>,
    },
    Answered {
        decision: MobileWorkApprovalDecision,
    },
    /// The question is no longer as shown. Nothing was changed.
    Conflict,
    /// This device has no answer right. Nothing was changed.
    Protected,
}

/// Single-use permission for the next step on one page.
#[derive(uniffi::Object)]
pub struct MobileWorkApprovalsReview {
    #[cfg(feature = "onion")]
    reader: Weak<PersonalUiaReader>,
    #[cfg(feature = "onion")]
    page: Mutex<Option<Authority>>,
}

/// Names one answered row, also after a lost connection. It can only read the
/// state and never repeats the answer.
#[derive(uniffi::Object)]
pub struct MobileWorkApprovalRequest {
    #[cfg(feature = "onion")]
    instance: AssistantInstanceKey,
    #[cfg(feature = "onion")]
    approval_id: String,
}

#[derive(uniffi::Record)]
pub struct MobileWorkApprovalsPage {
    pub status: Status,
    pub valid_for_millis: u64,
    /// Whether this device may answer. The permissions do not report it.
    pub can_answer: bool,
    pub result: Option<MobileWorkApprovalsResult>,
    /// Absent if nothing can follow.
    pub review: Option<Arc<MobileWorkApprovalsReview>>,
    /// Present while the outcome of an answer is open.
    pub request: Option<Arc<MobileWorkApprovalRequest>>,
}

impl MobileWorkApprovalsPage {
    fn missing(status: Status) -> Self {
        Self {
            status,
            valid_for_millis: 0,
            can_answer: false,
            result: None,
            review: None,
            request: None,
        }
    }
}

#[uniffi::export]
impl MobilePersonalUiaVisit {
    /// `Load` needs no review. Any other command consumes the review of the
    /// page before, even if it fails.
    pub async fn approvals(
        &self,
        command: MobileWorkApprovalsCommand,
        reviewed: Option<Arc<MobileWorkApprovalsReview>>,
    ) -> MobileWorkApprovalsPage {
        #[cfg(feature = "onion")]
        {
            self.visit_approvals(command, reviewed)
                .await
                .unwrap_or_else(MobileWorkApprovalsPage::missing)
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (command, reviewed);
            MobileWorkApprovalsPage::missing(Status::Unsupported)
        }
    }

    /// Names the row an answer is about to be sent for, so that its state stays
    /// readable even if the app loses the call. Does not use up the review.
    pub fn approval_request(
        &self,
        review: Arc<MobileWorkApprovalsReview>,
        index: u32,
    ) -> Option<Arc<MobileWorkApprovalRequest>> {
        #[cfg(feature = "onion")]
        {
            if !review.reader.ptr_eq(&Arc::downgrade(&self.reader)) {
                return None;
            }
            let page = review.page.lock().ok()?;
            let shown = page.as_ref()?.row(index)?;
            Some(self.approval_reference(shown.approval_id.clone()))
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (review, index);
            None
        }
    }

    /// Whether an answer belongs to the assistant of this visit.
    pub fn follows_approval(&self, request: Arc<MobileWorkApprovalRequest>) -> bool {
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

    /// Reads what became of one answer. Nothing is sent again, and the lane of
    /// a foreground read stays free.
    pub async fn approval_state(
        &self,
        request: Arc<MobileWorkApprovalRequest>,
    ) -> MobileWorkApprovalsPage {
        #[cfg(feature = "onion")]
        {
            // The request stays readable whatever happens to this read.
            let mut page = self
                .read_approval(&request)
                .await
                .unwrap_or_else(MobileWorkApprovalsPage::missing);
            if !settled(&page) {
                page.request = Some(request);
            }
            page
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = request;
            MobileWorkApprovalsPage::missing(Status::Unsupported)
        }
    }
}

/// Whether the outcome of an answer is known.
#[cfg(feature = "onion")]
fn settled(page: &MobileWorkApprovalsPage) -> bool {
    page.result.as_ref().is_some_and(|result| {
        !matches!(
            result,
            MobileWorkApprovalsResult::State {
                state: MobileWorkApprovalState::Unknown,
                ..
            }
        )
    })
}

/// What the next command can refer to.
#[cfg(feature = "onion")]
struct Authority {
    grant: NonZeroU64,
    until: Instant,
    /// One entry for each row on display. None cannot be answered here.
    rows: Vec<Option<Shown>>,
    next: Option<String>,
}

#[cfg(feature = "onion")]
#[derive(Clone)]
struct Shown {
    approval_id: String,
    until: Instant,
}

#[cfg(feature = "onion")]
impl Authority {
    fn row(&self, index: u32) -> Option<&Shown> {
        self.rows.get(usize::try_from(index).ok()?)?.as_ref()
    }

    /// The one answer to a row on display, and until when it may be sent.
    fn answer(
        &self,
        index: u32,
        decision: MobileWorkApprovalDecision,
        note: Option<String>,
        now: Instant,
    ) -> Option<(AssistantApprovalsAction, Instant)> {
        let shown = self.row(index)?;
        let until = shown.until.min(self.until);
        (now < until).then(|| {
            let action = AssistantApprovalsAction::Answer {
                approval_id: shown.approval_id.clone(),
                decision: decision.into(),
                note,
            };
            (action, until)
        })
    }
}

/// Single use. Taken before any suspension.
#[cfg(feature = "onion")]
fn take(slot: &Mutex<Option<Authority>>, now: Instant) -> Option<Authority> {
    slot.lock()
        .ok()
        .and_then(|mut slot| slot.take())
        .filter(|saved| now < saved.until)
}

/// The host can still refuse after it recorded an answer, so then the outcome
/// is open. The permission read already ended the view of a withdrawn grant,
/// so a refused read never does.
#[cfg(feature = "onion")]
fn refused(status: Status, writing: bool) -> Status {
    match status {
        Status::Revoked | Status::Denied | Status::Busy if writing => Status::Unconfirmed,
        Status::Revoked => Status::Denied,
        status => status,
    }
}

#[cfg(feature = "onion")]
impl MobilePersonalUiaVisit {
    /// The current grant and the time until this device must ask again.
    async fn approval_grant(&self, lane: PersonalUiaLane) -> Result<(NonZeroU64, u64), Status> {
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
        if ![
            AssistantCapability::ReadConversation,
            AssistantCapability::ObserveActivity,
        ]
        .iter()
        .all(|right| permissions.capabilities.contains(right))
        {
            return Err(Status::Denied);
        }
        Ok((
            permissions.grant_revision,
            valid_interval(permissions.checked_at, permissions.expires_at),
        ))
    }

    fn approvals_request(
        &self,
        grant_revision: NonZeroU64,
        action: AssistantApprovalsAction,
    ) -> Option<AssistantApprovalsRequest> {
        let request = AssistantApprovalsRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision,
            action,
        };
        request.validate().is_ok().then_some(request)
    }

    async fn send_approvals(
        &self,
        request: AssistantApprovalsRequest,
        until: Instant,
        lane: PersonalUiaLane,
    ) -> Result<AssistantApprovalsReply, Status> {
        let writing = request.action.writes();
        self.reader
            .exchange_approvals(request, (writing, Some(until)), lane)
            .await
            .map_err(|status| refused(status, writing))
    }

    fn approval_reference(&self, approval_id: String) -> Arc<MobileWorkApprovalRequest> {
        Arc::new(MobileWorkApprovalRequest {
            instance: self.reader.expected.key.clone(),
            approval_id,
        })
    }

    async fn visit_approvals(
        &self,
        command: MobileWorkApprovalsCommand,
        reviewed: Option<Arc<MobileWorkApprovalsReview>>,
    ) -> Result<MobileWorkApprovalsPage, Status> {
        let saved = match command {
            MobileWorkApprovalsCommand::Load => None,
            MobileWorkApprovalsCommand::More | MobileWorkApprovalsCommand::Answer { .. } => Some(
                reviewed
                    .filter(|review| review.reader.ptr_eq(&Arc::downgrade(&self.reader)))
                    .and_then(|review| take(&review.page, Instant::now()))
                    .ok_or(Status::RefreshRequired)?,
            ),
        };
        if !self.reader.current() {
            return Err(Status::RefreshRequired);
        }
        match (command, saved) {
            (
                MobileWorkApprovalsCommand::Answer {
                    index,
                    decision,
                    note,
                },
                Some(saved),
            ) => self.send_approval(&saved, index, decision, note).await,
            (_, saved) => self.read_approvals(saved).await,
        }
    }

    async fn read_approvals(
        &self,
        before: Option<Authority>,
    ) -> Result<MobileWorkApprovalsPage, Status> {
        let after = match &before {
            Some(saved) => Some(saved.next.clone().ok_or(Status::RefreshRequired)?),
            None => None,
        };
        let started = Instant::now();
        let lane = PersonalUiaLane::Activity;
        let (grant, budget) = self.approval_grant(lane).await?;
        if before.as_ref().is_some_and(|saved| saved.grant != grant) {
            return Err(Status::RefreshRequired);
        }
        let action = AssistantApprovalsAction::Page {
            after,
            limit: ASSISTANT_APPROVALS_PAGE,
        };
        let request = self
            .approvals_request(grant, action)
            .ok_or(Status::RefreshRequired)?;
        let until = started + Duration::from_millis(budget.min(LEASE_MILLIS));
        let reply = self
            .send_approvals(request, until, lane)
            .await
            // A refused further page means that the list has changed.
            .map_err(|status| match status {
                Status::Denied if before.is_some() => Status::RefreshRequired,
                status => status,
            })?;
        let budget = budget.min(WRITING_MILLIS);
        let valid_for_millis = valid_interval(reply.checked_at, reply.expires_at)
            .min(budget)
            .min(LEASE_MILLIS);
        let (result, rows, next) = shown(&reply, budget, started).ok_or(Status::Unavailable)?;
        if Instant::now() >= started + Duration::from_millis(valid_for_millis)
            || !self.reader.current()
        {
            return Err(Status::RefreshRequired);
        }
        let review = (next.is_some() || rows.iter().any(Option::is_some)).then(|| {
            Arc::new(MobileWorkApprovalsReview {
                reader: Arc::downgrade(&self.reader),
                page: Mutex::new(Some(Authority {
                    grant,
                    until: started + Duration::from_millis(budget),
                    rows,
                    next,
                })),
            })
        });
        Ok(MobileWorkApprovalsPage {
            status: Status::Ready,
            valid_for_millis,
            can_answer: reply.can_answer,
            result: Some(result),
            review,
            request: None,
        })
    }

    async fn send_approval(
        &self,
        saved: &Authority,
        index: u32,
        decision: MobileWorkApprovalDecision,
        note: Option<String>,
    ) -> Result<MobileWorkApprovalsPage, Status> {
        let (action, until) = saved
            .answer(index, decision, note, Instant::now())
            .ok_or(Status::RefreshRequired)?;
        let AssistantApprovalsAction::Answer { approval_id, .. } = &action else {
            return Err(Status::RefreshRequired);
        };
        let reference = self.approval_reference(approval_id.clone());
        let request = self
            .approvals_request(saved.grant, action)
            .ok_or(Status::RefreshRequired)?;
        let started = Instant::now();
        let lane = PersonalUiaLane::Activity;
        let (grant, budget) = self.approval_grant(lane).await?;
        if grant != saved.grant {
            return Err(Status::RefreshRequired);
        }
        let until = until.min(started + Duration::from_millis(budget));
        if Instant::now() >= until {
            return Err(Status::RefreshRequired);
        }
        let sending = Instant::now();
        let sent = self.send_approvals(request, until, lane).await;
        match sent.and_then(|reply| answered(&reply, sending)) {
            Ok(page) => Ok(page),
            // Only now can the answer have been recorded without a reply.
            Err(Status::Unconfirmed) => Ok(MobileWorkApprovalsPage {
                request: Some(reference),
                ..MobileWorkApprovalsPage::missing(Status::Unconfirmed)
            }),
            Err(status) => Err(status),
        }
    }

    async fn read_approval(
        &self,
        request: &MobileWorkApprovalRequest,
    ) -> Result<MobileWorkApprovalsPage, Status> {
        if !self.reader.current() || request.instance != self.reader.expected.key {
            return Err(Status::RefreshRequired);
        }
        let started = Instant::now();
        let lane = PersonalUiaLane::Alert;
        let (grant, budget) = self.approval_grant(lane).await?;
        let until = started + Duration::from_millis(budget.min(LEASE_MILLIS));
        let action = AssistantApprovalsAction::Inspect {
            approval_id: request.approval_id.clone(),
        };
        let inspect = self
            .approvals_request(grant, action)
            .ok_or(Status::Unavailable)?;
        let reply = self.send_approvals(inspect, until, lane).await?;
        let AssistantApprovalsResult::State {
            state, decided_at, ..
        } = &reply.result
        else {
            return Err(Status::Unavailable);
        };
        let result = MobileWorkApprovalsResult::State {
            state: (*state).into(),
            decided_at: decided_at.map(|time| time.to_string()),
        };
        Ok(finished(&reply, result))
    }
}

/// One page for display and what each of its rows permits.
#[cfg(feature = "onion")]
type Visible = (
    MobileWorkApprovalsResult,
    Vec<Option<Shown>>,
    Option<String>,
);

/// `budget` is the time this device may use the grant, from `started` on.
#[cfg(feature = "onion")]
fn shown(reply: &AssistantApprovalsReply, budget: u64, started: Instant) -> Option<Visible> {
    let AssistantApprovalsResult::Page {
        rows,
        next,
        pending,
    } = &reply.result
    else {
        return None;
    };
    let mut visible = Vec::with_capacity(rows.len());
    let mut answers = Vec::with_capacity(rows.len());
    for item in rows {
        let millis = answerable(item, reply.can_answer, reply.checked_at, budget);
        answers.push(
            item.approval_id
                .clone()
                .filter(|_| millis > 0)
                .map(|approval_id| Shown {
                    approval_id,
                    until: started + Duration::from_millis(millis),
                }),
        );
        visible.push(row(item, millis));
    }
    let result = MobileWorkApprovalsResult::Page {
        rows: visible,
        pending: *pending,
        more: next.is_some(),
    };
    Some((result, answers, next.clone()))
}

/// Compares only times of the host, never the clock of this device.
#[cfg(feature = "onion")]
fn answerable(
    row: &AssistantApprovalRow,
    can_answer: bool,
    checked_at: Timestamp,
    budget: u64,
) -> u64 {
    if !can_answer || row.approval_id.is_none() || row.local_only.is_some() {
        return 0;
    }
    row.expires_at.map_or(budget, |expires| {
        if expires > checked_at {
            valid_interval(checked_at, expires).min(budget)
        } else {
            0
        }
    })
}

/// The reply to an answer. A late or unexpected one proves nothing.
#[cfg(feature = "onion")]
fn answered(
    reply: &AssistantApprovalsReply,
    sending: Instant,
) -> Result<MobileWorkApprovalsPage, Status> {
    let result = match &reply.result {
        AssistantApprovalsResult::Answered { decision, .. } => {
            MobileWorkApprovalsResult::Answered {
                decision: (*decision).into(),
            }
        }
        AssistantApprovalsResult::Conflict { .. } => MobileWorkApprovalsResult::Conflict,
        AssistantApprovalsResult::Protected => MobileWorkApprovalsResult::Protected,
        AssistantApprovalsResult::Unconfirmed { .. }
        | AssistantApprovalsResult::Page { .. }
        | AssistantApprovalsResult::State { .. } => return Err(Status::Unconfirmed),
    };
    let valid = valid_interval(reply.checked_at, reply.expires_at);
    if sending.elapsed() >= Duration::from_millis(valid) {
        return Err(Status::Unconfirmed);
    }
    Ok(finished(reply, result))
}

#[cfg(feature = "onion")]
fn finished(
    reply: &AssistantApprovalsReply,
    result: MobileWorkApprovalsResult,
) -> MobileWorkApprovalsPage {
    MobileWorkApprovalsPage {
        status: Status::Ready,
        valid_for_millis: valid_interval(reply.checked_at, reply.expires_at).min(LEASE_MILLIS),
        can_answer: reply.can_answer,
        result: Some(result),
        review: None,
        request: None,
    }
}

#[cfg(feature = "onion")]
fn row(item: &AssistantApprovalRow, answerable_for_millis: u64) -> MobileWorkApproval {
    MobileWorkApproval {
        approval_id: item.approval_id.clone(),
        local_only: item.local_only.map(Into::into),
        kind: item.kind.into(),
        title: item.title.clone(),
        question: item.question.clone(),
        workspace: item.workspace.clone(),
        scope: item.scope.clone(),
        effect: item.effect.map(Into::into),
        created_at: item.created_at.to_string(),
        expires_at: item.expires_at.map(|time| time.to_string()),
        answerable_for_millis,
    }
}

#[cfg(feature = "onion")]
impl From<AssistantApprovalKind> for MobileWorkApprovalKind {
    fn from(item: AssistantApprovalKind) -> Self {
        match item {
            AssistantApprovalKind::Question => Self::Question,
            AssistantApprovalKind::Approval => Self::Approval,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantApprovalDecision> for MobileWorkApprovalDecision {
    fn from(item: AssistantApprovalDecision) -> Self {
        match item {
            AssistantApprovalDecision::Approve => Self::Approve,
            AssistantApprovalDecision::Deny => Self::Deny,
        }
    }
}

#[cfg(feature = "onion")]
impl From<MobileWorkApprovalDecision> for AssistantApprovalDecision {
    fn from(item: MobileWorkApprovalDecision) -> Self {
        match item {
            MobileWorkApprovalDecision::Approve => Self::Approve,
            MobileWorkApprovalDecision::Deny => Self::Deny,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantApprovalEffect> for MobileWorkApprovalEffect {
    fn from(item: AssistantApprovalEffect) -> Self {
        match item {
            AssistantApprovalEffect::NoteToWorkers => Self::NoteToWorkers,
            AssistantApprovalEffect::RecheckOnly => Self::RecheckOnly,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantApprovalLocalReason> for MobileWorkApprovalLocalReason {
    fn from(item: AssistantApprovalLocalReason) -> Self {
        match item {
            AssistantApprovalLocalReason::QuestionIncomplete => Self::QuestionIncomplete,
            AssistantApprovalLocalReason::QuestionTooLong => Self::QuestionTooLong,
            AssistantApprovalLocalReason::LaunchUnbound => Self::LaunchUnbound,
            AssistantApprovalLocalReason::Expired => Self::Expired,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantApprovalState> for MobileWorkApprovalState {
    fn from(item: AssistantApprovalState) -> Self {
        match item {
            AssistantApprovalState::Pending => Self::Pending,
            AssistantApprovalState::Approved => Self::Approved,
            AssistantApprovalState::Denied => Self::Denied,
            AssistantApprovalState::Closed => Self::Closed,
            AssistantApprovalState::Unknown => Self::Unknown,
        }
    }
}

#[cfg(all(test, feature = "onion"))]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn id(work: &str) -> String {
        format!("{work}@{}", "cd".repeat(32))
    }

    fn item(work: &str) -> Value {
        json!({
            "work":work, "approval_id":id(work), "kind":"approval",
            "question":"Continue with the draft?", "scope":"One step of this job",
            "created_at":"2026-05-01T10:00:00Z", "expires_at":"2026-05-01T10:02:00Z",
        })
    }

    /// Only the parts that this module reads. The protocol tests the bindings.
    fn reply(can_answer: bool, result: Value) -> serde_json::Result<AssistantApprovalsReply> {
        serde_json::from_value(json!({
            "instance":{
                "key":{
                    "scope":{
                        "issuer":"issuer", "issuer_key_fingerprint":vec![1_u8; 32],
                        "tenant":"t", "user_id":"account",
                    },
                    "instance_id":"one",
                },
                "coordinator":{"node":"host", "key_fingerprint":vec![2_u8; 32], "epoch":1},
            },
            "definition":{"id":"fixture", "revision":1, "digest":"ab".repeat(32)},
            "config_revision":1, "grant_revision":1,
            "checked_at":"2026-05-01T10:01:00Z", "expires_at":"2026-05-01T10:05:00Z",
            "can_answer":can_answer, "result":result,
        }))
    }

    fn page(can_answer: bool, rows: &[Value]) -> serde_json::Result<AssistantApprovalsReply> {
        reply(
            can_answer,
            json!({"kind":"page", "rows":rows, "next":"more"}),
        )
    }

    /// The page of `reply` as it can be answered from `started` on.
    fn authority(reply: &AssistantApprovalsReply, started: Instant) -> Option<Authority> {
        let (_, rows, next) = shown(reply, WRITING_MILLIS, started)?;
        Some(Authority {
            grant: reply.grant_revision,
            until: started + Duration::from_millis(WRITING_MILLIS),
            rows,
            next,
        })
    }

    #[test]
    fn only_an_answerable_row_on_display_yields_its_own_id() -> TestResult {
        use MobileWorkApprovalDecision::{Approve, Deny};
        let started = Instant::now();
        let mut local = item("local");
        local["local_only"] = json!("expired");
        local.as_object_mut().ok_or("row")?.remove("approval_id");
        let mut endless = item("endless");
        endless.as_object_mut().ok_or("row")?.remove("expires_at");
        let rows = [item("first"), local, endless];

        let saved = authority(&page(true, &rows)?, started).ok_or("page")?;
        let (action, until) = saved
            .answer(0, Approve, Some("Be brief".into()), started)
            .ok_or("answer")?;
        assert!(matches!(
            action,
            AssistantApprovalsAction::Answer {
                approval_id,
                decision: AssistantApprovalDecision::Approve,
                note: Some(note),
            } if approval_id == id("first") && note == "Be brief"
        ));
        // One minute of the question is left.
        assert!(until <= started + Duration::from_secs(60));
        assert!(saved.answer(0, Deny, None, until).is_none());
        assert!(saved.answer(2, Deny, None, until).is_some());
        for index in [1, 3, u32::MAX] {
            assert!(saved.answer(index, Deny, None, started).is_none());
        }

        let reader = authority(&page(false, &rows)?, started).ok_or("page")?;
        assert!((0..4).all(|index| reader.answer(index, Approve, None, started).is_none()));
        Ok(())
    }

    #[test]
    fn a_review_works_once_and_not_after_its_time() -> TestResult {
        let started = Instant::now();
        let reply = page(true, &[item("first")])?;
        let slot = Mutex::new(authority(&reply, started));
        assert!(take(&slot, started).is_some());
        assert!(take(&slot, started).is_none());
        let late = Mutex::new(authority(&reply, started));
        assert!(take(&late, started + Duration::from_millis(WRITING_MILLIS)).is_none());
        Ok(())
    }

    #[test]
    fn unknown_values_stay_unknown() -> TestResult {
        let started = Instant::now();
        let mut bare = item("first");
        bare.as_object_mut().ok_or("row")?.remove("expires_at");
        let reply = page(false, &[bare])?;
        let (visible, answers, next) = shown(&reply, 1_000, started).ok_or("page")?;
        let MobileWorkApprovalsResult::Page {
            rows,
            pending,
            more,
        } = visible
        else {
            return Err("no page".into());
        };
        assert!(pending.is_none() && more && next.is_some());
        assert!(rows[0].effect.is_none() && rows[0].expires_at.is_none());
        assert!(rows[0].answerable_for_millis == 0 && answers[0].is_none());
        Ok(())
    }

    #[test]
    fn a_reply_that_proves_nothing_leaves_the_outcome_open() -> TestResult {
        let now = Instant::now();
        let named = |kind: &str| json!({"kind":kind, "approval_id":id("first")});
        let mut done = named("answered");
        done["decision"] = json!("deny");
        assert!(matches!(
            answered(&reply(true, done.clone())?, now),
            Ok(MobileWorkApprovalsPage {
                result: Some(MobileWorkApprovalsResult::Answered {
                    decision: MobileWorkApprovalDecision::Deny,
                }),
                request: None,
                ..
            })
        ));
        assert!(matches!(
            answered(&reply(true, named("unconfirmed"))?, now),
            Err(Status::Unconfirmed)
        ));
        let mut late = reply(true, done)?;
        late.expires_at = late.checked_at;
        assert!(matches!(answered(&late, now), Err(Status::Unconfirmed)));
        for status in [
            Status::Denied,
            Status::Revoked,
            Status::Busy,
            Status::Unconfirmed,
        ] {
            assert_eq!(refused(status, true), Status::Unconfirmed);
        }
        // These end the attempt before the answer has left this device.
        for status in [
            Status::Unsupported,
            Status::Unavailable,
            Status::RefreshRequired,
        ] {
            assert_eq!(refused(status, true), status);
        }
        Ok(())
    }

    #[test]
    fn only_a_known_state_ends_the_checks() {
        use MobileWorkApprovalState as State;
        for (state, known) in [
            (State::Pending, true),
            (State::Approved, true),
            (State::Denied, true),
            (State::Closed, true),
            (State::Unknown, false),
        ] {
            let page = MobileWorkApprovalsPage {
                result: Some(MobileWorkApprovalsResult::State {
                    state,
                    decided_at: None,
                }),
                ..MobileWorkApprovalsPage::missing(Status::Ready)
            };
            assert_eq!(settled(&page), known);
        }
        assert!(!settled(&MobileWorkApprovalsPage::missing(
            Status::Unavailable
        )));
    }
}
