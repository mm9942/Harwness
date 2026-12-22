//! Read-only pages of the work of one assistant and its host-derived
//! presence. Rows not provably bound to the instance are neither counted nor
//! hinted at. No prompt, transcript, path or worker output crosses this API.

use std::{collections::HashSet, num::NonZeroU64};

use harw_types::{ContentDigest, NodeId, SessionId, WorkId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{
    AssistantInstanceId, AssistantInstanceRef, AssistantJobState, DefinitionRef, UiaProtocolError,
    notices::{body, cursor, label, page, unique},
    opaque_token, scope_id,
    workbench::id_valid,
};

pub const ASSISTANT_WORK_PAGE: u8 = 20;
pub const ASSISTANT_WORK_SUMMARY_BYTES: usize = 4096;
pub const ASSISTANT_WORK_HISTORY: usize = 32;
pub const ASSISTANT_WORK_EVIDENCE: usize = 16;

/// Opaque to clients. The host resolves it against this instance only.
pub(super) fn work_handle(value: &str) -> bool {
    value.len() <= 128 && opaque_token(value)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantWorkKind {
    Wake,
    Cycle,
    Job,
    Goal,
    Request,
    Contribution,
    PeerWork,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantWorkState {
    Scheduled,
    Pending,
    Ready,
    Running,
    /// The observed attempt has no current lease and no confirmed outcome.
    OutcomeUnknown,
    Blocked,
    Completed,
    Failed,
    TimedOut,
    Cancelled,
    /// A missed occurrence that is not replayed.
    Skipped,
}

impl AssistantWorkState {
    /// An unknown outcome counts as running, because no end is confirmed.
    #[must_use]
    pub const fn filter(self) -> AssistantWorkFilter {
        match self {
            Self::Running | Self::OutcomeUnknown => AssistantWorkFilter::Running,
            Self::Scheduled | Self::Pending | Self::Ready | Self::Blocked => {
                AssistantWorkFilter::Waiting
            }
            Self::Completed | Self::Failed | Self::TimedOut | Self::Cancelled | Self::Skipped => {
                AssistantWorkFilter::Finished
            }
        }
    }
}

impl From<AssistantJobState> for AssistantWorkState {
    fn from(state: AssistantJobState) -> Self {
        match state {
            AssistantJobState::Pending => Self::Pending,
            AssistantJobState::Ready => Self::Ready,
            AssistantJobState::Running => Self::Running,
            AssistantJobState::OutcomeUnknown => Self::OutcomeUnknown,
            AssistantJobState::Blocked => Self::Blocked,
            AssistantJobState::Completed => Self::Completed,
            AssistantJobState::Failed => Self::Failed,
            AssistantJobState::TimedOut => Self::TimedOut,
            AssistantJobState::Cancelled => Self::Cancelled,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantWorkFilter {
    Running,
    Waiting,
    Finished,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantWorkCause {
    Owner,
    Message,
    Schedule,
    Watch,
    Assistant,
    Peer,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantWorkWaiting {
    Question,
    Approval,
    Budget,
    OwnerBudget,
    Capacity,
    Paused,
    NotDue,
}

/// A part of the answer that could not be read. Never an empty result.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantWorkGap {
    ScanLimit,
    SchedulesUnreadable,
    JobsUnreadable,
    PeersUnreadable,
    HistoryIncomplete,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantPresenceState {
    Idle,
    Scheduled,
    Observing,
    Reasoning,
    WaitingForApproval,
    Delegated,
    Blocked,
    Paused,
    Degraded,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantPresenceReason {
    Work,
    Schedule,
    Question,
    InstancePaused,
    WorkPaused,
    PolicyPaused,
    BudgetUsed,
    RouteUnavailable,
    RecordsUnreadable,
}

/// The host derives this with a fixed precedence. Clients never compute it.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantPresence {
    pub state: AssistantPresenceState,
    /// None means the begin is not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<AssistantPresenceReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work: Option<String>,
}

impl AssistantPresence {
    fn valid(&self, checked_at: Timestamp) -> bool {
        self.since.is_none_or(|time| time <= checked_at)
            && self.work.as_deref().is_none_or(work_handle)
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantWorkRow {
    pub work: String,
    pub kind: AssistantWorkKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub state: AssistantWorkState,
    /// Zero is the real revision of a fresh job.
    pub revision: u64,
    /// None means not started or not reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<Timestamp>,
    pub updated_at: Timestamp,
    /// Present only for a scheduled wake.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<AssistantWorkCause>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<AssistantWorkWaiting>,
    /// None means not counted, which is not the same as no evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_count: Option<u32>,
}

impl AssistantWorkRow {
    fn valid(&self, checked_at: Timestamp) -> bool {
        let timing = if self.state == AssistantWorkState::Scheduled {
            self.started_at.is_none()
        } else {
            self.due_at.is_none()
        };
        timing
            && work_handle(&self.work)
            && self.title.as_deref().is_none_or(label)
            && self.updated_at <= checked_at
            && self.started_at.is_none_or(|time| time <= self.updated_at)
            && (self.waiting.is_none() || self.state.filter() == AssistantWorkFilter::Waiting)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantWorkTransition {
    pub state: AssistantWorkState,
    pub at: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantWorkPlanKind {
    Goal,
    Plan,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantWorkPlanRef {
    pub target: AssistantWorkPlanKind,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

impl AssistantWorkPlanRef {
    fn valid(&self) -> bool {
        id_valid(&self.id) && self.title.as_deref().is_none_or(label)
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantWorkEvidence {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<ContentDigest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_at: Option<Timestamp>,
}

/// The verified result of completed work. It cannot itself mark the owner's
/// goal achieved.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantWorkResultRef {
    pub digest: ContentDigest,
    pub revision: u64,
    pub requires_owner_acceptance: bool,
}

/// Present only if this device may open the target, and still no grant.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantWorkOpen {
    Session { node: NodeId, session: SessionId },
    Job { node: NodeId, job: WorkId },
}

impl AssistantWorkOpen {
    fn valid(&self) -> bool {
        match self {
            Self::Session { node, session } => {
                scope_id(node.as_str()) && scope_id(session.as_str())
            }
            Self::Job { node, job } => scope_id(node.as_str()) && work_handle(job.as_str()),
        }
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantWorkParty {
    Device {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    Assistant {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instance: Option<AssistantInstanceId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        node: Option<NodeId>,
    },
}

impl AssistantWorkParty {
    fn valid(&self) -> bool {
        match self {
            Self::Device { label: name } => name.as_deref().is_none_or(label),
            Self::Assistant { name, node, .. } => {
                name.as_deref().is_none_or(label)
                    && node.as_ref().is_none_or(|node| scope_id(node.as_str()))
            }
        }
    }
}

/// None means unknown, for example an unknown price, and is never zero.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantWorkUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_micro_usd: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wall_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_requests: Option<u32>,
}

/// Recorded facts only, never inferred from free text. None means the host
/// holds no record.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantWorkAttribution {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executor: Option<AssistantWorkParty>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initiator: Option<AssistantWorkParty>,
    /// A stable snake_case word: `analysis`, `review`, `verify_artifact` or
    /// `text_review`. Never the text of a request. Clients show an unknown
    /// word as it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<AssistantWorkUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<AssistantWorkUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_work: Option<String>,
}

impl AssistantWorkAttribution {
    fn valid(&self, work: &str) -> bool {
        self.executor.as_ref().is_none_or(AssistantWorkParty::valid)
            && self
                .initiator
                .as_ref()
                .is_none_or(AssistantWorkParty::valid)
            && self.purpose.as_deref().is_none_or(label)
            && self
                .parent_work
                .as_deref()
                .is_none_or(|parent| work_handle(parent) && parent != work)
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantWorkDetail {
    pub row: AssistantWorkRow,
    /// Oldest first. An omitted part is reported as a gap.
    pub history: Vec<AssistantWorkTransition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<AssistantWorkPlanRef>,
    pub evidence: Vec<AssistantWorkEvidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<AssistantWorkResultRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open: Option<AssistantWorkOpen>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution: Option<AssistantWorkAttribution>,
    pub gaps: Vec<AssistantWorkGap>,
}

impl AssistantWorkDetail {
    fn valid(&self, checked_at: Timestamp) -> bool {
        let row = &self.row;
        row.valid(checked_at)
            && self.history.len() <= ASSISTANT_WORK_HISTORY
            && self.history.is_sorted_by_key(|step| step.at)
            && self.history.last().is_none_or(|step| step.at <= checked_at)
            && self.summary.as_deref().is_none_or(|text| {
                row.state.filter() == AssistantWorkFilter::Finished
                    && body(text, ASSISTANT_WORK_SUMMARY_BYTES)
            })
            && self.plan.as_ref().is_none_or(AssistantWorkPlanRef::valid)
            && self.evidence.len() <= ASSISTANT_WORK_EVIDENCE
            && self.evidence.iter().all(|item| {
                label(&item.label) && item.recorded_at.is_none_or(|time| time <= checked_at)
            })
            && row.evidence_count.is_none_or(|count| {
                usize::try_from(count).is_ok_and(|count| count >= self.evidence.len())
            })
            && (self.result.is_none() || row.state == AssistantWorkState::Completed)
            && self.open.as_ref().is_none_or(AssistantWorkOpen::valid)
            && self
                .attribution
                .as_ref()
                .is_none_or(|found| found.valid(&row.work))
            && unique(&self.gaps)
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantWorkListAction {
    /// Most recently updated first.
    Page {
        /// None lists every state.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state: Option<AssistantWorkFilter>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<String>,
        limit: u8,
    },
    Detail {
        work: String,
    },
}

impl AssistantWorkListAction {
    /// This kind only reads.
    #[must_use]
    pub fn writes(&self) -> bool {
        false
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantWorkListRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub action: AssistantWorkListAction,
}

impl AssistantWorkListRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        use AssistantWorkListAction::*;
        self.instance.validate()?;
        self.definition.validate()?;
        let valid = match &self.action {
            Page { after, limit, .. } => {
                (1..=ASSISTANT_WORK_PAGE).contains(limit) && after.as_deref().is_none_or(cursor)
            }
            Detail { work } => work_handle(work),
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantWorkListResult {
    Page {
        rows: Vec<AssistantWorkRow>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next: Option<String>,
        gaps: Vec<AssistantWorkGap>,
    },
    Detail {
        detail: Box<AssistantWorkDetail>,
    },
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantWorkListReply {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub checked_at: Timestamp,
    pub expires_at: Timestamp,
    pub presence: AssistantPresence,
    pub result: AssistantWorkListResult,
}

impl AssistantWorkListReply {
    pub fn validate_for(&self, request: &AssistantWorkListRequest) -> Result<(), UiaProtocolError> {
        use AssistantWorkListAction as A;
        use AssistantWorkListResult as R;
        request.validate()?;
        if self.instance != request.instance
            || self.definition != request.definition
            || self.config_revision != request.config_revision
            || self.grant_revision != request.grant_revision
            || self.checked_at >= self.expires_at
            || !self.presence.valid(self.checked_at)
        {
            return Err(UiaProtocolError::Capabilities);
        }
        let valid = match (&request.action, &self.result) {
            (
                A::Page {
                    state,
                    after,
                    limit,
                },
                R::Page { rows, next, gaps },
            ) => {
                let mut works = HashSet::new();
                page(
                    rows.len(),
                    usize::from(*limit),
                    after.as_deref(),
                    next.as_deref(),
                ) && rows
                    .iter()
                    .all(|row| row.valid(self.checked_at) && works.insert(row.work.as_str()))
                    && rows.is_sorted_by(|newer, older| newer.updated_at >= older.updated_at)
                    && state
                        .is_none_or(|filter| rows.iter().all(|row| row.state.filter() == filter))
                    && unique(gaps)
            }
            (A::Detail { work }, R::Detail { detail }) => {
                detail.row.work == *work && detail.valid(self.checked_at)
            }
            _ => false,
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uia::notices::fixture::{
        TestResult, at, bindings, fits, request, round, strict, wide,
    };
    use serde_json::{Value, json};

    fn select(action: AssistantWorkListAction) -> TestResult<AssistantWorkListRequest> {
        Ok(serde_json::from_value(request(None, &action))?)
    }

    fn list(state: Option<AssistantWorkFilter>) -> AssistantWorkListAction {
        AssistantWorkListAction::Page {
            state,
            after: None,
            limit: ASSISTANT_WORK_PAGE,
        }
    }

    fn row(work: &str, state: AssistantWorkState) -> TestResult<AssistantWorkRow> {
        Ok(AssistantWorkRow {
            work: work.into(),
            kind: AssistantWorkKind::Job,
            title: Some("Compare offers".into()),
            state,
            revision: 0,
            started_at: None,
            updated_at: at(50)?,
            due_at: None,
            attempt: Some(1),
            cause: Some(AssistantWorkCause::Owner),
            waiting: None,
            evidence_count: None,
        })
    }

    fn detail(row: AssistantWorkRow) -> TestResult<AssistantWorkDetail> {
        Ok(AssistantWorkDetail {
            row,
            history: vec![AssistantWorkTransition {
                state: AssistantWorkState::Pending,
                at: at(10)?,
                attempt: None,
            }],
            summary: None,
            plan: None,
            evidence: Vec::new(),
            result: None,
            open: None,
            attribution: None,
            gaps: Vec::new(),
        })
    }

    fn reply(
        request: &AssistantWorkListRequest,
        result: AssistantWorkListResult,
    ) -> TestResult<AssistantWorkListReply> {
        Ok(AssistantWorkListReply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: request.grant_revision,
            checked_at: at(100)?,
            expires_at: at(1000)?,
            presence: AssistantPresence {
                state: AssistantPresenceState::Delegated,
                since: Some(at(50)?),
                reason: Some(AssistantPresenceReason::Work),
                work: Some("job".into()),
            },
            result,
        })
    }

    fn rows_valid(
        request: &AssistantWorkListRequest,
        rows: Vec<AssistantWorkRow>,
    ) -> TestResult<bool> {
        let result = AssistantWorkListResult::Page {
            rows,
            next: None,
            gaps: Vec::new(),
        };
        Ok(reply(request, result)?.validate_for(request).is_ok())
    }

    fn detail_valid(detail: AssistantWorkDetail) -> TestResult<bool> {
        let request = select(AssistantWorkListAction::Detail { work: "job".into() })?;
        let result = AssistantWorkListResult::Detail {
            detail: Box::new(detail),
        };
        Ok(reply(&request, result)?.validate_for(&request).is_ok())
    }

    #[test]
    fn job_states_keep_their_names_and_an_unknown_outcome_is_not_finished() -> TestResult {
        use AssistantWorkFilter::*;
        for (job, filter) in [
            (AssistantJobState::Pending, Waiting),
            (AssistantJobState::Ready, Waiting),
            (AssistantJobState::Running, Running),
            (AssistantJobState::OutcomeUnknown, Running),
            (AssistantJobState::Blocked, Waiting),
            (AssistantJobState::Completed, Finished),
            (AssistantJobState::Failed, Finished),
            (AssistantJobState::TimedOut, Finished),
            (AssistantJobState::Cancelled, Finished),
        ] {
            let state = AssistantWorkState::from(job);
            assert_eq!(serde_json::to_value(state)?, serde_json::to_value(job)?);
            assert_eq!(state.filter(), filter);
        }
        assert_eq!(AssistantWorkState::Scheduled.filter(), Waiting);
        assert_eq!(AssistantWorkState::Skipped.filter(), Finished);
        Ok(())
    }

    #[test]
    fn a_page_is_bound_filtered_and_keeps_unknown_counts_unknown() -> TestResult {
        use AssistantWorkState::{Completed, Running, Scheduled};
        let request = select(list(None))?;
        assert!(!request.action.writes());
        let answer = reply(
            &request,
            AssistantWorkListResult::Page {
                rows: vec![row("job", Running)?],
                next: Some("more".into()),
                gaps: vec![AssistantWorkGap::ScanLimit],
            },
        )?;
        round(&request)?;
        round(&answer)?;
        strict(&request, &["", "/action"])?;
        strict(&answer, &["", "/presence", "/result", "/result/rows/0"])?;
        bindings(&answer, |value: Value| {
            serde_json::from_value::<AssistantWorkListReply>(value)
                .is_ok_and(|reply| reply.validate_for(&request).is_ok())
        })?;

        let mut counted = row("job", Running)?;
        assert!(json!(counted).get("evidence_count").is_none());
        counted.evidence_count = Some(0);
        round(&counted)?;
        assert_eq!(json!(counted)["evidence_count"], json!(0));

        assert!(!rows_valid(
            &request,
            vec![row("job", Running)?, row("job", Running)?]
        )?);
        let mut newer = row("new", Running)?;
        newer.updated_at = at(60)?;
        assert!(rows_valid(
            &request,
            vec![newer.clone(), row("job", Running)?]
        )?);
        assert!(!rows_valid(&request, vec![row("job", Running)?, newer])?);

        let finished = select(list(Some(AssistantWorkFilter::Finished)))?;
        assert!(rows_valid(&finished, vec![row("job", Completed)?])?);
        assert!(!rows_valid(&finished, vec![row("job", Running)?])?);

        let mut due = row("wake", Scheduled)?;
        due.due_at = Some(at(500)?);
        due.waiting = Some(AssistantWorkWaiting::NotDue);
        assert!(rows_valid(&request, vec![due.clone()])?);
        due.state = Running;
        assert!(!rows_valid(&request, vec![due.clone()])?);
        due.due_at = None;
        assert!(!rows_valid(&request, vec![due])?);

        let mut early = answer;
        early.presence.since = Some(at(101)?);
        assert!(early.validate_for(&request).is_err());
        Ok(())
    }

    #[test]
    fn a_detail_reports_results_only_for_finished_work() -> TestResult {
        use AssistantWorkState::{Completed, Failed, Running};
        let request = select(AssistantWorkListAction::Detail { work: "job".into() })?;
        let mut done = detail(row("job", Completed)?)?;
        done.summary = Some("Two offers match.".into());
        done.evidence.push(AssistantWorkEvidence {
            label: "Checkpoint".into(),
            digest: Some(ContentDigest::of(b"checkpoint")),
            recorded_at: Some(at(40)?),
        });
        done.result = Some(AssistantWorkResultRef {
            digest: ContentDigest::of(b"result"),
            revision: 3,
            requires_owner_acceptance: true,
        });
        done.open = Some(AssistantWorkOpen::Job {
            node: "host".try_into()?,
            job: "job".try_into()?,
        });
        done.attribution = Some(AssistantWorkAttribution {
            executor: Some(AssistantWorkParty::Assistant {
                instance: None,
                name: Some("Research".into()),
                node: None,
            }),
            initiator: Some(AssistantWorkParty::Device { label: None }),
            purpose: None,
            budget: Some(AssistantWorkUsage {
                tokens: Some(0),
                ..Default::default()
            }),
            usage: None,
            parent_work: Some("parent".into()),
        });
        let answer = reply(
            &request,
            AssistantWorkListResult::Detail {
                detail: Box::new(done.clone()),
            },
        )?;
        answer.validate_for(&request)?;
        round(&answer)?;
        strict(
            &answer,
            &[
                "/result/detail",
                "/result/detail/row",
                "/result/detail/history/0",
                "/result/detail/evidence/0",
                "/result/detail/result",
                "/result/detail/open",
                "/result/detail/attribution",
                "/result/detail/attribution/executor",
                "/result/detail/attribution/budget",
            ],
        )?;
        assert!(answer.validate_for(&select(list(None))?).is_err());

        let mut own = done.clone();
        if let Some(found) = &mut own.attribution {
            found.parent_work = Some("job".into());
        }
        assert!(!detail_valid(own)?);
        let mut counted = done.clone();
        counted.row.evidence_count = Some(0);
        assert!(!detail_valid(counted)?);
        let mut failed = done.clone();
        failed.row.state = Failed;
        assert!(!detail_valid(failed.clone())?);
        failed.result = None;
        assert!(detail_valid(failed)?);
        let mut running = done;
        running.result = None;
        running.row.state = Running;
        assert!(!detail_valid(running.clone())?);
        running.summary = None;
        assert!(detail_valid(running.clone())?);
        running.history.push(AssistantWorkTransition {
            state: Running,
            at: at(5)?,
            attempt: None,
        });
        assert!(!detail_valid(running)?);
        assert!(!detail_valid(detail(row("other", Running)?)?)?);
        Ok(())
    }

    #[test]
    fn full_escaped_answers_fit_one_message() -> TestResult {
        use AssistantWorkGap::*;
        let long = "\"".repeat(256);
        let gaps = vec![
            ScanLimit,
            SchedulesUnreadable,
            JobsUnreadable,
            PeersUnreadable,
            HistoryIncomplete,
        ];
        let paged: AssistantWorkListRequest =
            serde_json::from_value(wide(request(None, &list(None))))?;
        let mut rows = Vec::new();
        for index in 0..ASSISTANT_WORK_PAGE {
            let mut full = row(
                &format!("{index:0>128}"),
                AssistantWorkState::OutcomeUnknown,
            )?;
            full.kind = AssistantWorkKind::Contribution;
            full.title = Some(long.clone());
            full.revision = u64::MAX;
            full.started_at = Some(at(20)?);
            full.attempt = Some(u32::MAX);
            full.evidence_count = Some(u32::MAX);
            rows.push(full);
        }
        let answer = reply(
            &paged,
            AssistantWorkListResult::Page {
                rows,
                next: Some("n".repeat(256)),
                gaps: gaps.clone(),
            },
        )?;
        answer.validate_for(&paged)?;
        fits(&answer)?;

        let work = "w".repeat(128);
        let name = "\"".repeat(192);
        let single: AssistantWorkListRequest = serde_json::from_value(wide(request(
            None,
            &AssistantWorkListAction::Detail { work: work.clone() },
        )))?;
        let mut full = detail(row(&work, AssistantWorkState::Completed)?)?;
        full.row.title = Some(long.clone());
        full.history = vec![
            AssistantWorkTransition {
                state: AssistantWorkState::OutcomeUnknown,
                at: at(10)?,
                attempt: Some(u32::MAX),
            };
            ASSISTANT_WORK_HISTORY
        ];
        full.summary = Some("\"\n".repeat(ASSISTANT_WORK_SUMMARY_BYTES / 2));
        full.plan = Some(AssistantWorkPlanRef {
            target: AssistantWorkPlanKind::Goal,
            id: "g".repeat(80),
            title: Some(long.clone()),
        });
        full.evidence = vec![
            AssistantWorkEvidence {
                label: long.clone(),
                digest: Some(ContentDigest::of(b"evidence")),
                recorded_at: Some(at(10)?),
            };
            ASSISTANT_WORK_EVIDENCE
        ];
        full.open = Some(AssistantWorkOpen::Session {
            node: name.as_str().try_into()?,
            session: name.as_str().try_into()?,
        });
        let party = AssistantWorkParty::Assistant {
            instance: Some(AssistantInstanceId::parse(&"i".repeat(96))?),
            name: Some(long.clone()),
            node: Some(name.as_str().try_into()?),
        };
        let usage = AssistantWorkUsage {
            tokens: Some(u64::MAX),
            cost_micro_usd: Some(u64::MAX),
            wall_seconds: Some(u64::MAX),
            web_requests: Some(u32::MAX),
        };
        full.attribution = Some(AssistantWorkAttribution {
            executor: Some(party.clone()),
            initiator: Some(party),
            purpose: Some(long),
            budget: Some(usage),
            usage: Some(usage),
            parent_work: Some("p".repeat(128)),
        });
        full.gaps = gaps;
        let answer = reply(
            &single,
            AssistantWorkListResult::Detail {
                detail: Box::new(full),
            },
        )?;
        answer.validate_for(&single)?;
        fits(&answer)
    }
}
