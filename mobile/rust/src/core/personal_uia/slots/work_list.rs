//! Jobs of the assistant and their state. This function only reads, and each
//! read checks the current grant first. The host selectors `work` and `next`
//! are opaque, belong to this visit and grant nothing.

use super::super::MobilePersonalUiaSettingsStatus as Status;
use super::MobilePersonalUiaVisit;

#[cfg(feature = "onion")]
use {
    super::super::{PersonalUiaLane, valid_interval},
    harw_protocol::uia::{
        ASSISTANT_WORK_PAGE, AssistantCapability, AssistantPermissionsRequest, AssistantPresence,
        AssistantPresenceReason, AssistantPresenceState, AssistantWorkAttribution,
        AssistantWorkCause, AssistantWorkDetail, AssistantWorkEvidence, AssistantWorkFilter,
        AssistantWorkGap, AssistantWorkKind, AssistantWorkListAction, AssistantWorkListReply,
        AssistantWorkListRequest, AssistantWorkListResult, AssistantWorkOpen, AssistantWorkParty,
        AssistantWorkPlanKind, AssistantWorkPlanRef, AssistantWorkResultRef, AssistantWorkRow,
        AssistantWorkState, AssistantWorkTransition, AssistantWorkUsage, AssistantWorkWaiting,
    },
    std::time::{Duration, Instant},
};

/// Longest display of one answer without a new read.
#[cfg(feature = "onion")]
const LEASE_MILLIS: u64 = 90_000;

/// The host admits this path through the conversation right. The presentation
/// never reports the activity right, so each read checks that one.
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

/// What one row stands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaWorkKind {
    Wake,
    Cycle,
    Job,
    Goal,
    Request,
    Contribution,
    PeerWork,
}

/// The last confirmed state. An unknown outcome is neither finished nor failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaWorkState {
    Scheduled,
    Pending,
    Ready,
    Running,
    OutcomeUnknown,
    Blocked,
    Completed,
    Failed,
    TimedOut,
    Cancelled,
    Skipped,
}

/// Which states a page lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaWorkFilter {
    Running,
    Waiting,
    Finished,
}

/// What started the work.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaWorkCause {
    Owner,
    Message,
    Schedule,
    Watch,
    Assistant,
    Peer,
}

/// What the work waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaWorkWaiting {
    Question,
    Approval,
    Budget,
    OwnerBudget,
    Capacity,
    Paused,
    NotDue,
}

/// A part of the answer the host could not read. Never an empty result.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaWorkGap {
    ScanLimit,
    SchedulesUnreadable,
    JobsUnreadable,
    PeersUnreadable,
    HistoryIncomplete,
}

/// What the assistant does now, as derived by the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaPresenceState {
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

/// Why the host reports this presence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaPresenceReason {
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

/// Whether the linked record is a goal or a plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaWorkPlanKind {
    Goal,
    Plan,
}

/// The session or job behind the work. A name only, never a grant.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaWorkOpen {
    Session { node: String, session: String },
    Job { node: String, job: String },
}

/// Who did or started the work, as far as the host recorded it.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaWorkParty {
    Device {
        label: Option<String>,
    },
    Assistant {
        instance: Option<String>,
        name: Option<String>,
        node: Option<String>,
    },
}

/// The host derives this. The app never computes or corrects it.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobilePersonalUiaPresence {
    pub state: MobilePersonalUiaPresenceState,
    pub since: Option<String>,
    pub reason: Option<MobilePersonalUiaPresenceReason>,
    pub work: Option<String>,
}

/// One entry of the list.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobilePersonalUiaWorkRow {
    /// Opaque selector for `work_detail`. Never display it.
    pub work: String,
    pub kind: MobilePersonalUiaWorkKind,
    pub title: Option<String>,
    pub state: MobilePersonalUiaWorkState,
    pub revision: u64,
    pub started_at: Option<String>,
    pub updated_at: String,
    pub due_at: Option<String>,
    pub attempt: Option<u32>,
    pub cause: Option<MobilePersonalUiaWorkCause>,
    pub waiting: Option<MobilePersonalUiaWorkWaiting>,
    /// None means not counted, which is not the same as no evidence.
    pub evidence_count: Option<u32>,
}

/// One recorded change of state.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobilePersonalUiaWorkTransition {
    pub state: MobilePersonalUiaWorkState,
    pub at: String,
    pub attempt: Option<u32>,
}

/// The goal or plan the work belongs to.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobilePersonalUiaWorkPlan {
    pub kind: MobilePersonalUiaWorkPlanKind,
    pub id: String,
    pub title: Option<String>,
}

/// One recorded piece of evidence.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobilePersonalUiaWorkEvidence {
    pub label: String,
    pub digest: Option<String>,
    pub recorded_at: Option<String>,
}

/// The verified result. It does not replace the owner's decision.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobilePersonalUiaWorkResult {
    pub digest: String,
    pub revision: u64,
    pub requires_owner_acceptance: bool,
}

/// None means unknown, for example an unknown price, and is never zero.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobilePersonalUiaWorkUsage {
    pub tokens: Option<u64>,
    pub cost_micro_usd: Option<u64>,
    pub wall_seconds: Option<u64>,
    pub web_requests: Option<u32>,
}

/// Recorded facts only. None means the host holds no record.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobilePersonalUiaWorkAttribution {
    pub executor: Option<MobilePersonalUiaWorkParty>,
    pub initiator: Option<MobilePersonalUiaWorkParty>,
    pub purpose: Option<String>,
    pub budget: Option<MobilePersonalUiaWorkUsage>,
    pub usage: Option<MobilePersonalUiaWorkUsage>,
    pub parent_work: Option<String>,
}

/// Everything the host reports about one entry.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobilePersonalUiaWorkDetail {
    pub row: MobilePersonalUiaWorkRow,
    /// Oldest first. An omitted part is reported as a gap.
    pub history: Vec<MobilePersonalUiaWorkTransition>,
    pub summary: Option<String>,
    pub plan: Option<MobilePersonalUiaWorkPlan>,
    pub evidence: Vec<MobilePersonalUiaWorkEvidence>,
    pub result: Option<MobilePersonalUiaWorkResult>,
    pub open: Option<MobilePersonalUiaWorkOpen>,
    pub attribution: Option<MobilePersonalUiaWorkAttribution>,
}

/// One page or one detail. Without the status `Ready` everything is empty,
/// which says nothing about the work of the assistant.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobilePersonalUiaWorkList {
    pub status: Status,
    pub valid_for_millis: u64,
    pub checked_at: Option<String>,
    pub presence: Option<MobilePersonalUiaPresence>,
    pub rows: Vec<MobilePersonalUiaWorkRow>,
    /// Opaque selector of the next older page.
    pub next: Option<String>,
    pub gaps: Vec<MobilePersonalUiaWorkGap>,
    pub detail: Option<MobilePersonalUiaWorkDetail>,
}

impl MobilePersonalUiaWorkList {
    fn missing(status: Status) -> Self {
        Self {
            status,
            valid_for_millis: 0,
            checked_at: None,
            presence: None,
            rows: Vec::new(),
            next: None,
            gaps: Vec::new(),
            detail: None,
        }
    }
}

#[uniffi::export]
impl MobilePersonalUiaVisit {
    /// Read one page, newest first. A background read only refreshes the
    /// presence and never occupies the lane of a foreground read.
    pub async fn work_page(
        &self,
        filter: Option<MobilePersonalUiaWorkFilter>,
        after: Option<String>,
        background: bool,
    ) -> MobilePersonalUiaWorkList {
        #[cfg(feature = "onion")]
        {
            let (lane, limit) = if background {
                (PersonalUiaLane::Alert, 1)
            } else {
                (PersonalUiaLane::Activity, ASSISTANT_WORK_PAGE)
            };
            let action = AssistantWorkListAction::Page {
                state: filter.map(Into::into),
                after,
                limit,
            };
            self.read_work(action, lane)
                .await
                .unwrap_or_else(MobilePersonalUiaWorkList::missing)
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (filter, after, background);
            MobilePersonalUiaWorkList::missing(Status::Unsupported)
        }
    }

    /// Read one entry of a page of this visit.
    pub async fn work_detail(&self, work: String) -> MobilePersonalUiaWorkList {
        #[cfg(feature = "onion")]
        {
            self.read_work(
                AssistantWorkListAction::Detail { work },
                PersonalUiaLane::Activity,
            )
            .await
            .unwrap_or_else(MobilePersonalUiaWorkList::missing)
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = work;
            MobilePersonalUiaWorkList::missing(Status::Unsupported)
        }
    }
}

#[cfg(feature = "onion")]
impl MobilePersonalUiaVisit {
    async fn read_work(
        &self,
        action: AssistantWorkListAction,
        lane: PersonalUiaLane,
    ) -> Result<MobilePersonalUiaWorkList, Status> {
        if !self.reader.current() {
            return Err(Status::RefreshRequired);
        }
        let started = Instant::now();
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
        if !permissions
            .capabilities
            .contains(&AssistantCapability::ObserveActivity)
        {
            return Err(Status::Denied);
        }
        let budget =
            valid_interval(permissions.checked_at, permissions.expires_at).min(LEASE_MILLIS);
        let request = AssistantWorkListRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision: permissions.grant_revision,
            action,
        };
        request.validate().map_err(|_| Status::Unavailable)?;
        let operation = (false, Some(started + Duration::from_millis(budget)));
        let reply = match lane {
            PersonalUiaLane::Activity => self.exchange_work_list(request, operation).await?,
            PersonalUiaLane::Conversation | PersonalUiaLane::Alert => {
                self.reader
                    .exchange_work_list(request, operation, lane)
                    .await?
            }
        };
        let valid = valid_interval(reply.checked_at, reply.expires_at).min(LEASE_MILLIS);
        if Instant::now() >= started + Duration::from_millis(valid) || !self.reader.current() {
            return Err(Status::RefreshRequired);
        }
        Ok(project(reply, valid))
    }
}

#[cfg(feature = "onion")]
fn project(reply: AssistantWorkListReply, valid_for_millis: u64) -> MobilePersonalUiaWorkList {
    let (rows, next, gaps, detail) = match reply.result {
        AssistantWorkListResult::Page { rows, next, gaps } => (rows, next, gaps, None),
        AssistantWorkListResult::Detail { mut detail } => {
            let gaps = std::mem::take(&mut detail.gaps);
            (Vec::new(), None, gaps, Some((*detail).into()))
        }
    };
    MobilePersonalUiaWorkList {
        status: Status::Ready,
        valid_for_millis,
        checked_at: Some(reply.checked_at.to_string()),
        presence: Some(reply.presence.into()),
        rows: rows.into_iter().map(Into::into).collect(),
        next,
        gaps: gaps.into_iter().map(Into::into).collect(),
        detail,
    }
}

#[cfg(feature = "onion")]
macro_rules! projection {
    ($from:ident, $to:ident, $($variant:ident),+) => {
        impl From<$from> for $to {
            fn from(item: $from) -> Self {
                match item { $($from::$variant => Self::$variant),+ }
            }
        }
    };
}

#[cfg(feature = "onion")]
projection!(
    AssistantWorkKind,
    MobilePersonalUiaWorkKind,
    Wake,
    Cycle,
    Job,
    Goal,
    Request,
    Contribution,
    PeerWork
);
#[cfg(feature = "onion")]
projection!(
    AssistantWorkState,
    MobilePersonalUiaWorkState,
    Scheduled,
    Pending,
    Ready,
    Running,
    OutcomeUnknown,
    Blocked,
    Completed,
    Failed,
    TimedOut,
    Cancelled,
    Skipped
);
#[cfg(feature = "onion")]
projection!(
    MobilePersonalUiaWorkFilter,
    AssistantWorkFilter,
    Running,
    Waiting,
    Finished
);
#[cfg(feature = "onion")]
projection!(
    AssistantWorkCause,
    MobilePersonalUiaWorkCause,
    Owner,
    Message,
    Schedule,
    Watch,
    Assistant,
    Peer
);
#[cfg(feature = "onion")]
projection!(
    AssistantWorkWaiting,
    MobilePersonalUiaWorkWaiting,
    Question,
    Approval,
    Budget,
    OwnerBudget,
    Capacity,
    Paused,
    NotDue
);
#[cfg(feature = "onion")]
projection!(
    AssistantWorkGap,
    MobilePersonalUiaWorkGap,
    ScanLimit,
    SchedulesUnreadable,
    JobsUnreadable,
    PeersUnreadable,
    HistoryIncomplete
);
#[cfg(feature = "onion")]
projection!(
    AssistantPresenceState,
    MobilePersonalUiaPresenceState,
    Idle,
    Scheduled,
    Observing,
    Reasoning,
    WaitingForApproval,
    Delegated,
    Blocked,
    Paused,
    Degraded
);
#[cfg(feature = "onion")]
projection!(
    AssistantPresenceReason,
    MobilePersonalUiaPresenceReason,
    Work,
    Schedule,
    Question,
    InstancePaused,
    WorkPaused,
    PolicyPaused,
    BudgetUsed,
    RouteUnavailable,
    RecordsUnreadable
);
#[cfg(feature = "onion")]
projection!(
    AssistantWorkPlanKind,
    MobilePersonalUiaWorkPlanKind,
    Goal,
    Plan
);

#[cfg(feature = "onion")]
impl From<AssistantPresence> for MobilePersonalUiaPresence {
    fn from(item: AssistantPresence) -> Self {
        Self {
            state: item.state.into(),
            since: item.since.map(|time| time.to_string()),
            reason: item.reason.map(Into::into),
            work: item.work,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantWorkRow> for MobilePersonalUiaWorkRow {
    fn from(item: AssistantWorkRow) -> Self {
        Self {
            work: item.work,
            kind: item.kind.into(),
            title: item.title,
            state: item.state.into(),
            revision: item.revision,
            started_at: item.started_at.map(|time| time.to_string()),
            updated_at: item.updated_at.to_string(),
            due_at: item.due_at.map(|time| time.to_string()),
            attempt: item.attempt,
            cause: item.cause.map(Into::into),
            waiting: item.waiting.map(Into::into),
            evidence_count: item.evidence_count,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantWorkTransition> for MobilePersonalUiaWorkTransition {
    fn from(item: AssistantWorkTransition) -> Self {
        Self {
            state: item.state.into(),
            at: item.at.to_string(),
            attempt: item.attempt,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantWorkPlanRef> for MobilePersonalUiaWorkPlan {
    fn from(item: AssistantWorkPlanRef) -> Self {
        Self {
            kind: item.target.into(),
            id: item.id,
            title: item.title,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantWorkEvidence> for MobilePersonalUiaWorkEvidence {
    fn from(item: AssistantWorkEvidence) -> Self {
        Self {
            label: item.label,
            digest: item.digest.map(|digest| digest.to_string()),
            recorded_at: item.recorded_at.map(|time| time.to_string()),
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantWorkResultRef> for MobilePersonalUiaWorkResult {
    fn from(item: AssistantWorkResultRef) -> Self {
        Self {
            digest: item.digest.to_string(),
            revision: item.revision,
            requires_owner_acceptance: item.requires_owner_acceptance,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantWorkOpen> for MobilePersonalUiaWorkOpen {
    fn from(item: AssistantWorkOpen) -> Self {
        match item {
            AssistantWorkOpen::Session { node, session } => Self::Session {
                node: node.to_string(),
                session: session.to_string(),
            },
            AssistantWorkOpen::Job { node, job } => Self::Job {
                node: node.to_string(),
                job: job.to_string(),
            },
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantWorkParty> for MobilePersonalUiaWorkParty {
    fn from(item: AssistantWorkParty) -> Self {
        match item {
            AssistantWorkParty::Device { label } => Self::Device { label },
            AssistantWorkParty::Assistant {
                instance,
                name,
                node,
            } => Self::Assistant {
                instance: instance.map(|instance| instance.as_str().to_owned()),
                name,
                node: node.map(|node| node.to_string()),
            },
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantWorkUsage> for MobilePersonalUiaWorkUsage {
    fn from(item: AssistantWorkUsage) -> Self {
        Self {
            tokens: item.tokens,
            cost_micro_usd: item.cost_micro_usd,
            wall_seconds: item.wall_seconds,
            web_requests: item.web_requests,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantWorkAttribution> for MobilePersonalUiaWorkAttribution {
    fn from(item: AssistantWorkAttribution) -> Self {
        Self {
            executor: item.executor.map(Into::into),
            initiator: item.initiator.map(Into::into),
            purpose: item.purpose,
            budget: item.budget.map(Into::into),
            usage: item.usage.map(Into::into),
            parent_work: item.parent_work,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantWorkDetail> for MobilePersonalUiaWorkDetail {
    fn from(item: AssistantWorkDetail) -> Self {
        Self {
            row: item.row.into(),
            history: item.history.into_iter().map(Into::into).collect(),
            summary: item.summary,
            plan: item.plan.map(Into::into),
            evidence: item.evidence.into_iter().map(Into::into).collect(),
            result: item.result.map(Into::into),
            open: item.open.map(Into::into),
            attribution: item.attribution.map(Into::into),
        }
    }
}

#[cfg(all(test, feature = "onion"))]
mod tests {
    use super::*;

    fn row(evidence_count: Option<u32>) -> Result<AssistantWorkRow, jiff::Error> {
        Ok(AssistantWorkRow {
            work: "job".into(),
            kind: AssistantWorkKind::PeerWork,
            title: None,
            state: AssistantWorkState::OutcomeUnknown,
            revision: u64::MAX,
            started_at: None,
            updated_at: jiff::Timestamp::from_second(50)?,
            due_at: None,
            attempt: None,
            cause: None,
            waiting: None,
            evidence_count,
        })
    }

    #[test]
    fn unknown_values_stay_unknown_and_an_open_outcome_is_not_finished() -> Result<(), jiff::Error>
    {
        for count in [None, Some(0), Some(3)] {
            let shown = MobilePersonalUiaWorkRow::from(row(count)?);
            assert_eq!(shown.evidence_count, count);
            assert_eq!(shown.state, MobilePersonalUiaWorkState::OutcomeUnknown);
            assert_eq!(shown.revision, u64::MAX);
            assert!(shown.started_at.is_none() && shown.attempt.is_none());
        }
        Ok(())
    }

    #[test]
    fn an_unknown_price_is_not_free() {
        let shown = MobilePersonalUiaWorkUsage::from(AssistantWorkUsage {
            tokens: Some(0),
            ..Default::default()
        });
        assert_eq!(shown.tokens, Some(0));
        assert!(shown.cost_micro_usd.is_none() && shown.wall_seconds.is_none());
        assert!(shown.web_requests.is_none());
    }

    #[test]
    fn a_failed_read_reports_no_presence_and_no_time_to_show() {
        for status in [Status::Denied, Status::Unsupported, Status::Busy] {
            let shown = MobilePersonalUiaWorkList::missing(status);
            assert_eq!(shown.status, status);
            assert_eq!(shown.valid_for_millis, 0);
            assert!(shown.presence.is_none() && shown.checked_at.is_none());
        }
    }
}
