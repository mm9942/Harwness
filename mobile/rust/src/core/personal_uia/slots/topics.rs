//! Research topics of the selected assistant. Saving a text decides no
//! hypothesis, and nothing here starts a check or grants network access. Every
//! change needs a host preview and one confirmation. The app never supplies a
//! revision, a sharing value or a review token.

use super::super::MobilePersonalUiaSettingsStatus as Status;
use super::MobilePersonalUiaVisit;
use std::sync::Arc;

#[cfg(feature = "onion")]
use {
    super::super::{PersonalUiaReader, valid_interval},
    harw_protocol::uia::{
        AssistantAutomationAction, AssistantAutomationKind, AssistantAutomationReply,
        AssistantAutomationRequest, AssistantAutomationResult, AssistantCapability,
        AssistantEvidenceStance, AssistantEvidenceState, AssistantHypothesis,
        AssistantHypothesisActor, AssistantHypothesisStatus, AssistantPermissionsRequest,
        AssistantRunOutcome, AssistantTopic, AssistantTopicChange, AssistantTopicContent,
        AssistantTopicEdit, AssistantTopicEvidence, AssistantTopicHypothesis, AssistantTopicRow,
        AssistantTopicState, AssistantTopicsAction, AssistantTopicsReply, AssistantTopicsRequest,
        AssistantTopicsResult,
    },
    harw_types::WorkId,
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
/// A page with less time left would expire before the owner could use it.
#[cfg(feature = "onion")]
const USABLE_PAGE: Duration = Duration::from_secs(1);

/// The host admits this path through the conversation rights and then decides
/// about its own local release.
pub(super) fn available(visit: &MobilePersonalUiaVisit) -> bool {
    #[cfg(feature = "onion")]
    {
        [
            AssistantCapability::ReadConversation,
            AssistantCapability::SendMessage,
        ]
        .iter()
        .all(|right| visit.verified_presentation.capabilities.contains(right))
    }
    #[cfg(not(feature = "onion"))]
    {
        let _ = visit;
        false
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileTopicState {
    Active,
    Paused,
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileHypothesisStatus {
    Open,
    Supported,
    Weakened,
    Rejected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileEvidenceStance {
    For,
    Against,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileHypothesisActor {
    Owner,
    Assistant,
}

/// Withdrawn or expired evidence no longer supports a conclusion.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileEvidenceState {
    Available,
    Withdrawn,
    Expired,
}

#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileTopicRow {
    /// Only recognizes a topic after a new read. It selects nothing.
    pub id: String,
    pub revision: u64,
    pub title: String,
    pub state: MobileTopicState,
    pub updated_at: String,
    /// A reminder for the owner. It schedules nothing.
    pub next_review_at: Option<String>,
    pub questions: u8,
    pub hypotheses: u8,
    pub evidence: u8,
    pub needs_review: bool,
}

/// Suggested by the assistant. The actual status stays unchanged.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileHypothesisProposal {
    pub status: MobileHypothesisStatus,
    pub reason: String,
    pub proposed_at: String,
}

#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileHypothesisStep {
    pub status: MobileHypothesisStatus,
    /// None for the initial status.
    pub reason: Option<String>,
    pub at: String,
    pub by: MobileHypothesisActor,
}

#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileHypothesis {
    pub id: String,
    pub statement: String,
    pub status: MobileHypothesisStatus,
    /// Reason and time of the current status. None while it was never reviewed.
    pub reason: Option<String>,
    pub reviewed_at: Option<String>,
    pub supporting: u8,
    pub opposing: u8,
    /// How many of these references are no longer available.
    pub unavailable: u8,
    pub needs_review: bool,
    pub proposal: Option<MobileHypothesisProposal>,
    /// Earlier statuses, newest first.
    pub history: Vec<MobileHypothesisStep>,
}

#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileTopicDetail {
    pub row: MobileTopicRow,
    pub objective: String,
    pub questions: Vec<String>,
    pub hypotheses: Vec<MobileHypothesis>,
    pub baseline: Option<String>,
    pub gaps: Vec<String>,
    pub stopping: Vec<String>,
}

#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileTopicEvidence {
    /// None if the evidence belongs to the topic without taking a side.
    pub hypothesis: Option<String>,
    /// None as well if the opened topic no longer has this hypothesis.
    pub statement: Option<String>,
    pub stance: Option<MobileEvidenceStance>,
    /// None if the host no longer names the source.
    pub url: Option<String>,
    pub observed_at: String,
    pub state: MobileEvidenceState,
}

#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileTopicHypothesisDraft {
    pub id: String,
    pub statement: String,
    /// True for a hypothesis the opened topic does not have. Its id must be
    /// new, also compared with the ones this draft removes.
    pub added: bool,
}

/// The complete text. Saving replaces everything, so an omitted part is gone.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileTopicContent {
    pub title: String,
    pub objective: String,
    pub questions: Vec<String>,
    pub hypotheses: Vec<MobileTopicHypothesisDraft>,
    pub baseline: Option<String>,
    pub gaps: Vec<String>,
    pub next_review_at: Option<String>,
    pub stopping: Vec<String>,
}

/// One regular check whose finished runs can serve as evidence.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileTopicCheck {
    pub url: Option<String>,
    pub term: Option<String>,
    pub last_run_at: Option<String>,
}

#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileTopicRun {
    pub url: String,
    pub observed_at: String,
    /// Untrusted page text.
    pub excerpt: Option<String>,
}

#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileTopicTarget {
    pub hypothesis: String,
    pub stance: MobileEvidenceStance,
}

/// Positions refer to the page the review belongs to.
#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileTopicsCommand {
    List {
        closed: bool,
    },
    Next,
    Open {
        index: u32,
    },
    /// Reads the topic of this page again.
    Reload,
    Evidence,
    Create {
        id: String,
        content: MobileTopicContent,
    },
    Save {
        content: MobileTopicContent,
    },
    ReviewHypothesis {
        hypothesis: String,
        status: MobileHypothesisStatus,
        reason: String,
    },
    SetState {
        state: MobileTopicState,
    },
    Checks,
    Runs {
        index: u32,
    },
    AddEvidence {
        index: u32,
        target: Option<MobileTopicTarget>,
    },
    /// Sends exactly the previewed change once.
    Confirm,
}

/// The previewed change in the words the owner confirms.
#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileTopicChange {
    Create {
        content: MobileTopicContent,
    },
    Save {
        content: MobileTopicContent,
        /// Statements of the hypotheses this change removes.
        removed: Vec<String>,
    },
    ReviewHypothesis {
        statement: String,
        status: MobileHypothesisStatus,
        reason: String,
    },
    SetState {
        state: MobileTopicState,
    },
    AddEvidence {
        url: String,
        observed_at: String,
        /// Both None if the evidence belongs to the topic only.
        statement: Option<String>,
        stance: Option<MobileEvidenceStance>,
    },
}

#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobileTopicsResult {
    Topics {
        rows: Vec<MobileTopicRow>,
        closed: bool,
        more: bool,
        /// False if this device may only read.
        writable: bool,
    },
    Topic {
        topic: MobileTopicDetail,
        writable: bool,
    },
    Evidence {
        title: String,
        rows: Vec<MobileTopicEvidence>,
        more: bool,
    },
    /// A page without a suitable check can still have a next page.
    Checks {
        rows: Vec<MobileTopicCheck>,
        more: bool,
    },
    Runs {
        rows: Vec<MobileTopicRun>,
        more: bool,
    },
    /// Finished checks cannot be read. The topic stays usable.
    ChecksUnavailable,
    Review {
        id: String,
        /// Zero for a new topic.
        revision: u64,
        change: MobileTopicChange,
    },
    Applied {
        replay: bool,
        /// A later revision exists already.
        newer: bool,
    },
    Conflict {
        /// None if the topic no longer exists.
        current_revision: Option<u64>,
    },
    Protected,
}

/// Single-use permission for the next step on one page.
#[derive(uniffi::Object)]
pub struct MobileTopicsReview {
    #[cfg(feature = "onion")]
    reader: Weak<PersonalUiaReader>,
    #[cfg(feature = "onion")]
    page: Mutex<Option<Authority>>,
}

#[derive(uniffi::Record)]
pub struct MobileTopicsPage {
    pub status: Status,
    pub valid_for_millis: u64,
    pub result: Option<MobileTopicsResult>,
    /// Absent if only a new list can follow.
    pub review: Option<Arc<MobileTopicsReview>>,
}

#[uniffi::export]
impl MobilePersonalUiaVisit {
    /// Only `List` starts without a review. Any other command consumes the
    /// review of the page before, even if it fails.
    pub async fn research_topics(
        &self,
        command: MobileTopicsCommand,
        reviewed: Option<Arc<MobileTopicsReview>>,
    ) -> MobileTopicsPage {
        #[cfg(feature = "onion")]
        let status = match self.review_topics(command, reviewed).await {
            Ok(page) => return page,
            Err(status) => status,
        };
        #[cfg(not(feature = "onion"))]
        let status = {
            let _ = (command, reviewed);
            Status::Unsupported
        };
        MobileTopicsPage {
            status,
            valid_for_millis: 0,
            result: None,
            review: None,
        }
    }
}

#[cfg(feature = "onion")]
struct Authority {
    grant: NonZeroU64,
    /// Release of the topics. The one of the checks stays in their state.
    sharing: NonZeroU64,
    until: Instant,
    state: Bound,
}

/// The topic the owner saw. A change is built from it, never from an id or a
/// revision of the app.
#[cfg(feature = "onion")]
#[derive(Clone)]
struct Loaded {
    id: String,
    revision: u64,
    content: AssistantTopicContent,
    writable: bool,
}

#[cfg(feature = "onion")]
#[derive(Clone)]
struct Run {
    work: WorkId,
    shown: MobileTopicRun,
}

#[cfg(feature = "onion")]
#[derive(Clone)]
enum Bound {
    Topics {
        ids: Vec<String>,
        closed: bool,
        next: Option<u16>,
        writable: bool,
    },
    Topic {
        topic: Box<Loaded>,
    },
    Evidence {
        topic: Box<Loaded>,
        next: Option<u16>,
    },
    Checks {
        topic: Box<Loaded>,
        automation: NonZeroU64,
        schedules: Vec<String>,
        next: Option<u16>,
    },
    Runs {
        topic: Box<Loaded>,
        automation: NonZeroU64,
        schedule: String,
        runs: Vec<Run>,
        next: Option<WorkId>,
    },
    Reviewed {
        change: Box<AssistantTopicChange>,
        review: String,
        review_until: Timestamp,
    },
}

/// One read of the finished checks. `automation` is their own release.
#[cfg(feature = "onion")]
enum Check {
    Schedules {
        automation: Option<NonZeroU64>,
        offset: u16,
    },
    Runs {
        automation: NonZeroU64,
        schedule: String,
        after: Option<WorkId>,
    },
}

#[cfg(feature = "onion")]
enum Step {
    Topics {
        action: AssistantTopicsAction,
        context: Context,
    },
    Checks {
        topic: Box<Loaded>,
        read: Check,
    },
}

/// What the answer of a topic call needs from the page before.
#[cfg(feature = "onion")]
enum Context {
    None,
    Evidence(Box<Loaded>),
    Preview {
        change: Box<AssistantTopicChange>,
        shown: MobileTopicChange,
    },
}

#[cfg(feature = "onion")]
macro_rules! mirrored {
    ($host:ident, $mobile:ident, $($variant:ident),+) => {
        impl From<$host> for $mobile {
            fn from(item: $host) -> Self {
                match item { $($host::$variant => Self::$variant),+ }
            }
        }

        impl From<$mobile> for $host {
            fn from(item: $mobile) -> Self {
                match item { $($mobile::$variant => Self::$variant),+ }
            }
        }
    };
}

#[cfg(feature = "onion")]
mirrored!(
    AssistantTopicState,
    MobileTopicState,
    Active,
    Paused,
    Closed
);
#[cfg(feature = "onion")]
mirrored!(
    AssistantHypothesisStatus,
    MobileHypothesisStatus,
    Open,
    Supported,
    Weakened,
    Rejected
);
#[cfg(feature = "onion")]
mirrored!(AssistantEvidenceStance, MobileEvidenceStance, For, Against);
#[cfg(feature = "onion")]
mirrored!(
    AssistantHypothesisActor,
    MobileHypothesisActor,
    Owner,
    Assistant
);
#[cfg(feature = "onion")]
mirrored!(
    AssistantEvidenceState,
    MobileEvidenceState,
    Available,
    Withdrawn,
    Expired
);

#[cfg(feature = "onion")]
impl From<AssistantTopicRow> for MobileTopicRow {
    fn from(item: AssistantTopicRow) -> Self {
        Self {
            id: item.id,
            revision: item.revision,
            title: item.title,
            state: item.state.into(),
            updated_at: item.updated_at.to_string(),
            next_review_at: item.next_review_at.map(|at| at.to_string()),
            questions: item.questions,
            hypotheses: item.hypotheses,
            evidence: item.evidence,
            needs_review: item.needs_review,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantHypothesis> for MobileHypothesis {
    fn from(item: AssistantHypothesis) -> Self {
        Self {
            id: item.id,
            statement: item.statement,
            status: item.status.into(),
            reason: item.reason,
            reviewed_at: item.reviewed_at.map(|at| at.to_string()),
            supporting: item.supporting,
            opposing: item.opposing,
            unavailable: item.unavailable,
            needs_review: item.needs_review,
            proposal: item.proposal.map(|proposal| MobileHypothesisProposal {
                status: proposal.status.into(),
                reason: proposal.reason,
                proposed_at: proposal.proposed_at.to_string(),
            }),
            history: item
                .history
                .into_iter()
                .map(|step| MobileHypothesisStep {
                    status: step.status.into(),
                    reason: step.reason,
                    at: step.at.to_string(),
                    by: step.by.into(),
                })
                .collect(),
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantTopic> for MobileTopicDetail {
    fn from(item: AssistantTopic) -> Self {
        Self {
            row: item.row.into(),
            objective: item.objective,
            questions: item.questions,
            hypotheses: item.hypotheses.into_iter().map(Into::into).collect(),
            baseline: item.baseline,
            gaps: item.gaps,
            stopping: item.stopping,
        }
    }
}

#[cfg(feature = "onion")]
impl MobileTopicContent {
    /// Hypotheses keep their id. An unchanged date keeps its exact value.
    fn build(&self, saved: Option<&AssistantTopicContent>) -> Result<AssistantTopicContent, Status> {
        let known = |id: &str| {
            saved.is_some_and(|saved| saved.hypotheses.iter().any(|row| row.id == id))
        };
        // A reused id would inherit the status and evidence of another one.
        if self.hypotheses.iter().any(|row| row.added == known(&row.id)) {
            return Err(Status::Denied);
        }
        let next_review_at = match &self.next_review_at {
            None => None,
            Some(text) => Some(
                match saved
                    .and_then(|saved| saved.next_review_at)
                    .filter(|at| at.to_string() == *text)
                {
                    Some(at) => at,
                    None => text.parse().map_err(|_| Status::Denied)?,
                },
            ),
        };
        Ok(AssistantTopicContent {
            title: self.title.clone(),
            objective: self.objective.clone(),
            questions: self.questions.clone(),
            hypotheses: self
                .hypotheses
                .iter()
                .map(|row| AssistantTopicHypothesis {
                    id: row.id.clone(),
                    statement: row.statement.clone(),
                })
                .collect(),
            baseline: self.baseline.clone(),
            gaps: self.gaps.clone(),
            next_review_at,
            stopping: self.stopping.clone(),
        })
    }
}

#[cfg(feature = "onion")]
impl Loaded {
    fn new(topic: &AssistantTopic, writable: bool) -> Self {
        Self {
            id: topic.row.id.clone(),
            revision: topic.row.revision,
            content: AssistantTopicContent {
                title: topic.row.title.clone(),
                objective: topic.objective.clone(),
                questions: topic.questions.clone(),
                hypotheses: topic
                    .hypotheses
                    .iter()
                    .map(|row| AssistantTopicHypothesis {
                        id: row.id.clone(),
                        statement: row.statement.clone(),
                    })
                    .collect(),
                baseline: topic.baseline.clone(),
                gaps: topic.gaps.clone(),
                next_review_at: topic.row.next_review_at,
                stopping: topic.stopping.clone(),
            },
            writable,
        }
    }

    fn statement(&self, hypothesis: &str) -> Option<&str> {
        self.content
            .hypotheses
            .iter()
            .find(|row| row.id == hypothesis)
            .map(|row| row.statement.as_str())
    }

    fn preview(self, edit: AssistantTopicEdit, shown: MobileTopicChange) -> Result<Step, Status> {
        if !self.writable {
            return Err(Status::Denied);
        }
        Ok(preview(self.id, self.revision, edit, shown))
    }

    fn edit(self, command: MobileTopicsCommand) -> Result<Step, Status> {
        match command {
            MobileTopicsCommand::Save { content } => {
                let built = content.build(Some(&self.content))?;
                let removed = self
                    .content
                    .hypotheses
                    .iter()
                    .filter(|row| !built.hypotheses.iter().any(|kept| kept.id == row.id))
                    .map(|row| row.statement.clone())
                    .collect();
                let edit = AssistantTopicEdit::Save {
                    content: Box::new(built),
                };
                self.preview(edit, MobileTopicChange::Save { content, removed })
            }
            MobileTopicsCommand::ReviewHypothesis {
                hypothesis,
                status,
                reason,
            } => {
                let statement = self
                    .statement(&hypothesis)
                    .ok_or(Status::Denied)?
                    .to_owned();
                let shown = MobileTopicChange::ReviewHypothesis {
                    statement,
                    status,
                    reason: reason.clone(),
                };
                let edit = AssistantTopicEdit::ReviewHypothesis {
                    hypothesis,
                    status: status.into(),
                    reason,
                };
                self.preview(edit, shown)
            }
            MobileTopicsCommand::SetState { state } => {
                let edit = AssistantTopicEdit::SetState {
                    state: state.into(),
                };
                self.preview(edit, MobileTopicChange::SetState { state })
            }
            _ => Err(Status::RefreshRequired),
        }
    }

    fn add_evidence(
        self,
        schedule: String,
        run: Run,
        target: Option<MobileTopicTarget>,
    ) -> Result<Step, Status> {
        let statement = match &target {
            None => None,
            Some(target) => Some(
                self.statement(&target.hypothesis)
                    .ok_or(Status::Denied)?
                    .to_owned(),
            ),
        };
        let stance = target.as_ref().map(|target| target.stance);
        let edit = AssistantTopicEdit::AddEvidence {
            hypothesis: target.map(|target| target.hypothesis),
            stance: stance.map(Into::into),
            schedule,
            run: run.work,
        };
        let shown = MobileTopicChange::AddEvidence {
            url: run.shown.url,
            observed_at: run.shown.observed_at,
            statement,
            stance,
        };
        self.preview(edit, shown)
    }
}

#[cfg(feature = "onion")]
fn preview(id: String, expected: u64, edit: AssistantTopicEdit, shown: MobileTopicChange) -> Step {
    let change = AssistantTopicChange { id, expected, edit };
    Step::Topics {
        action: AssistantTopicsAction::Preview {
            change: change.clone(),
        },
        context: Context::Preview {
            change: Box::new(change),
            shown,
        },
    }
}

#[cfg(feature = "onion")]
fn evidence(topic: Box<Loaded>, offset: u16) -> Step {
    Step::Topics {
        action: AssistantTopicsAction::Evidence {
            id: topic.id.clone(),
            offset,
        },
        context: Context::Evidence(topic),
    }
}

#[cfg(feature = "onion")]
fn read(action: AssistantTopicsAction) -> Step {
    Step::Topics {
        action,
        context: Context::None,
    }
}

#[cfg(feature = "onion")]
fn picked<T>(rows: Vec<T>, index: u32) -> Result<T, Status> {
    usize::try_from(index)
        .ok()
        .and_then(|index| rows.into_iter().nth(index))
        .ok_or(Status::Denied)
}

#[cfg(feature = "onion")]
impl Bound {
    /// The one next host call this page allows for the command.
    fn step(self, command: MobileTopicsCommand) -> Result<Step, Status> {
        use MobileTopicsCommand as C;
        match (self, command) {
            (
                Self::Topics {
                    closed,
                    next: Some(offset),
                    ..
                },
                C::Next,
            ) => Ok(read(AssistantTopicsAction::Page { offset, closed })),
            (Self::Topics { ids, .. }, C::Open { index }) => {
                let id = picked(ids, index)?;
                Ok(read(AssistantTopicsAction::Get { id }))
            }
            (Self::Topics { writable, .. }, C::Create { id, content }) => {
                if !writable {
                    return Err(Status::Denied);
                }
                let edit = AssistantTopicEdit::Save {
                    content: Box::new(content.build(None)?),
                };
                Ok(preview(id, 0, edit, MobileTopicChange::Create { content }))
            }
            (
                Self::Topic { topic }
                | Self::Evidence { topic, .. }
                | Self::Checks { topic, .. }
                | Self::Runs { topic, .. },
                C::Reload,
            ) => Ok(read(AssistantTopicsAction::Get { id: topic.id })),
            // An unconfirmed preview changed nothing, so its topic can be read.
            (Self::Reviewed { change, .. }, C::Reload) if change.expected > 0 => {
                Ok(read(AssistantTopicsAction::Get { id: change.id }))
            }
            (Self::Topic { topic }, C::Evidence) => Ok(evidence(topic, 0)),
            (
                Self::Evidence {
                    topic,
                    next: Some(offset),
                },
                C::Next,
            ) => Ok(evidence(topic, offset)),
            (Self::Topic { topic } | Self::Runs { topic, .. }, C::Checks) => {
                if !topic.writable {
                    return Err(Status::Denied);
                }
                let read = Check::Schedules {
                    automation: None,
                    offset: 0,
                };
                Ok(Step::Checks { topic, read })
            }
            (
                Self::Checks {
                    topic,
                    automation,
                    next: Some(offset),
                    ..
                },
                C::Next,
            ) => {
                let read = Check::Schedules {
                    automation: Some(automation),
                    offset,
                };
                Ok(Step::Checks { topic, read })
            }
            (
                Self::Checks {
                    topic,
                    automation,
                    schedules,
                    ..
                },
                C::Runs { index },
            ) => {
                let read = Check::Runs {
                    automation,
                    schedule: picked(schedules, index)?,
                    after: None,
                };
                Ok(Step::Checks { topic, read })
            }
            (
                Self::Runs {
                    topic,
                    automation,
                    schedule,
                    next: Some(after),
                    ..
                },
                C::Next,
            ) => {
                let read = Check::Runs {
                    automation,
                    schedule,
                    after: Some(after),
                };
                Ok(Step::Checks { topic, read })
            }
            (
                Self::Runs {
                    topic,
                    schedule,
                    runs,
                    ..
                },
                C::AddEvidence { index, target },
            ) => topic.add_evidence(schedule, picked(runs, index)?, target),
            (Self::Topic { topic }, command) => topic.edit(command),
            (
                Self::Reviewed {
                    change,
                    review,
                    review_until,
                },
                C::Confirm,
            ) => Ok(read(AssistantTopicsAction::Apply {
                change: *change,
                review,
                review_until,
            })),
            _ => Err(Status::RefreshRequired),
        }
    }
}

/// What the page shows, what may follow it and the earliest end of both.
#[cfg(feature = "onion")]
fn project(
    result: AssistantTopicsResult,
    closed: bool,
    writable: bool,
    expires: Timestamp,
    context: Context,
) -> Result<(MobileTopicsResult, Option<Bound>, Timestamp), Status> {
    Ok(match (result, context) {
        (AssistantTopicsResult::Topics { rows, next_offset }, Context::None) => {
            let bound = Bound::Topics {
                ids: rows.iter().map(|row| row.id.clone()).collect(),
                closed,
                next: next_offset,
                writable,
            };
            let shown = MobileTopicsResult::Topics {
                rows: rows.into_iter().map(Into::into).collect(),
                closed,
                more: next_offset.is_some(),
                writable,
            };
            (shown, Some(bound), expires)
        }
        (AssistantTopicsResult::Topic { topic }, Context::None) => {
            let bound = Bound::Topic {
                topic: Box::new(Loaded::new(&topic, writable)),
            };
            let shown = MobileTopicsResult::Topic {
                topic: (*topic).into(),
                writable,
            };
            (shown, Some(bound), expires)
        }
        (
            AssistantTopicsResult::Evidence {
                revision,
                rows,
                next_offset,
                ..
            },
            Context::Evidence(mut topic),
        ) => {
            // The statements of the opened revision no longer fit.
            if revision != topic.revision {
                return Err(Status::RefreshRequired);
            }
            topic.writable = writable;
            let rows = rows
                .into_iter()
                .map(|row| {
                    let AssistantTopicEvidence {
                        hypothesis,
                        stance,
                        url,
                        observed_at,
                        state,
                        ..
                    } = row;
                    MobileTopicEvidence {
                        statement: hypothesis
                            .as_deref()
                            .and_then(|id| topic.statement(id))
                            .map(str::to_owned),
                        hypothesis,
                        stance: stance.map(Into::into),
                        url,
                        observed_at: observed_at.to_string(),
                        state: state.into(),
                    }
                })
                .collect();
            let shown = MobileTopicsResult::Evidence {
                title: topic.content.title.clone(),
                rows,
                more: next_offset.is_some(),
            };
            let bound = Bound::Evidence {
                topic,
                next: next_offset,
            };
            (shown, Some(bound), expires)
        }
        (
            AssistantTopicsResult::Review {
                review,
                review_until,
            },
            Context::Preview { change, shown },
        ) => {
            let page = MobileTopicsResult::Review {
                id: change.id.clone(),
                revision: change.expected,
                change: shown,
            };
            let bound = Bound::Reviewed {
                change,
                review,
                review_until,
            };
            (page, Some(bound), expires.min(review_until))
        }
        (
            AssistantTopicsResult::Applied {
                revision,
                current_revision,
                replay,
                ..
            },
            _,
        ) => {
            let shown = MobileTopicsResult::Applied {
                replay,
                newer: current_revision > revision,
            };
            (shown, None, expires)
        }
        (
            AssistantTopicsResult::Conflict {
                current_revision, ..
            },
            _,
        ) => (
            MobileTopicsResult::Conflict { current_revision },
            None,
            expires,
        ),
        (AssistantTopicsResult::Protected { .. }, _) => {
            (MobileTopicsResult::Protected, None, expires)
        }
        _ => return Err(Status::Unavailable),
    })
}

/// Only research and only observations whose evidence is still available. The
/// other rows are dropped, so a page can be empty and still have a next one.
#[cfg(feature = "onion")]
fn project_checks(
    result: AssistantAutomationResult,
    automation: NonZeroU64,
    topic: Box<Loaded>,
) -> Result<(MobileTopicsResult, Bound), Status> {
    Ok(match result {
        AssistantAutomationResult::Schedules { rows, next_offset } => {
            let (schedules, rows) = rows
                .into_iter()
                .filter(|row| row.kind == AssistantAutomationKind::Research)
                .map(|row| {
                    let shown = MobileTopicCheck {
                        url: row.url,
                        term: row.term,
                        last_run_at: row.last_run_at.map(|at| at.to_string()),
                    };
                    (row.id, shown)
                })
                .unzip();
            (
                MobileTopicsResult::Checks {
                    rows,
                    more: next_offset.is_some(),
                },
                Bound::Checks {
                    topic,
                    automation,
                    schedules,
                    next: next_offset,
                },
            )
        }
        AssistantAutomationResult::Runs {
            schedule,
            rows,
            next,
        } => {
            let runs: Vec<_> = rows
                .into_iter()
                .filter_map(|row| match row.outcome {
                    AssistantRunOutcome::Measured {
                        url,
                        observed_at,
                        evidence: AssistantEvidenceState::Available,
                        excerpt,
                        ..
                    } => Some(Run {
                        work: row.work,
                        shown: MobileTopicRun {
                            url,
                            observed_at: observed_at.to_string(),
                            excerpt,
                        },
                    }),
                    _ => None,
                })
                .collect();
            (
                MobileTopicsResult::Runs {
                    rows: runs.iter().map(|run| run.shown.clone()).collect(),
                    more: next.is_some(),
                },
                Bound::Runs {
                    topic,
                    automation,
                    schedule,
                    runs,
                    next,
                },
            )
        }
        _ => return Err(Status::Unavailable),
    })
}

#[cfg(feature = "onion")]
impl MobilePersonalUiaVisit {
    async fn review_topics(
        &self,
        command: MobileTopicsCommand,
        reviewed: Option<Arc<MobileTopicsReview>>,
    ) -> Result<MobileTopicsPage, Status> {
        let started = Instant::now();
        if !self.reader.current() {
            return Err(Status::RefreshRequired);
        }
        let (grant_revision, sharing_revision, until, step) = match (reviewed, command) {
            (None, MobileTopicsCommand::List { closed }) => {
                let permissions = self
                    .exchange_permissions(
                        AssistantPermissionsRequest {
                            instance: self.reader.expected.clone(),
                            definition: self.definition.clone(),
                            config_revision: self.config_revision,
                        },
                        false,
                    )
                    .await?;
                let budget = valid_interval(permissions.checked_at, permissions.expires_at)
                    .min(LEASE_MILLIS);
                (
                    permissions.grant_revision,
                    None,
                    started + Duration::from_millis(budget),
                    read(AssistantTopicsAction::Page { offset: 0, closed }),
                )
            }
            (Some(review), command) if review.reader.ptr_eq(&Arc::downgrade(&self.reader)) => {
                // Single use. Taken before any suspension.
                let saved = review.take(started)?;
                let step = saved.state.step(command)?;
                (saved.grant, Some(saved.sharing), saved.until, step)
            }
            _ => return Err(Status::RefreshRequired),
        };
        let (action, context) = match step {
            Step::Topics { action, context } => (action, context),
            Step::Checks { topic, read } => {
                let sharing = sharing_revision.ok_or(Status::RefreshRequired)?;
                return self
                    .read_checks(topic, read, (grant_revision, sharing), started, until)
                    .await;
            }
        };
        let writing = action.writes();
        let closed = matches!(action, AssistantTopicsAction::Page { closed: true, .. });
        let request = AssistantTopicsRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision,
            sharing_revision,
            action,
        };
        request.validate().map_err(|_| Status::Denied)?;
        let AssistantTopicsReply {
            grant_revision,
            sharing_revision,
            checked_at,
            expires_at,
            writable,
            result,
            ..
        } = self
            .exchange_topics(request, (writing, Some(until)))
            .await
            .map_err(|status| {
                // The host can still answer these after it stored the change.
                match status {
                    Status::Revoked | Status::Denied | Status::Busy if writing => {
                        Status::Unconfirmed
                    }
                    status => status,
                }
            })?;
        let late = if writing {
            Status::Unconfirmed
        } else {
            Status::RefreshRequired
        };
        let (result, next, expires) = project(result, closed, writable, expires_at, context)
            .map_err(|status| if writing { late } else { status })?;
        let valid_for_millis = valid_interval(checked_at, expires).min(LEASE_MILLIS);
        let authority = (grant_revision, sharing_revision);
        self.topics_page(authority, started, valid_for_millis, result, next)
            .ok_or(late)
    }

    /// Reads finished checks under their own release. A refusal keeps the
    /// topic usable for the time its page still has.
    async fn read_checks(
        &self,
        topic: Box<Loaded>,
        read: Check,
        authority: (NonZeroU64, NonZeroU64),
        started: Instant,
        until: Instant,
    ) -> Result<MobileTopicsPage, Status> {
        let (sharing_revision, action) = match read {
            Check::Schedules { automation, offset } => {
                (automation, AssistantAutomationAction::Page { offset })
            }
            Check::Runs {
                automation,
                schedule,
                after,
            } => (
                Some(automation),
                AssistantAutomationAction::Runs { schedule, after },
            ),
        };
        let request = AssistantAutomationRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision: authority.0,
            sharing_revision,
            action,
        };
        request.validate().map_err(|_| Status::Denied)?;
        let (result, next, lifetime) =
            match self.exchange_automation(request, (false, Some(until))).await {
                Ok(AssistantAutomationReply {
                    sharing_revision,
                    checked_at,
                    expires_at,
                    result,
                    ..
                }) => {
                    let (shown, next) = project_checks(result, sharing_revision, topic)?;
                    let lifetime = valid_interval(checked_at, expires_at).min(LEASE_MILLIS);
                    (shown, next, lifetime)
                }
                Err(Status::Unsupported | Status::Denied | Status::Unavailable)
                    if until.saturating_duration_since(Instant::now()) >= USABLE_PAGE =>
                {
                    let lifetime = until.saturating_duration_since(started).as_millis();
                    (
                        MobileTopicsResult::ChecksUnavailable,
                        Bound::Topic { topic },
                        u64::try_from(lifetime).unwrap_or_default(),
                    )
                }
                Err(status) => return Err(status),
            };
        self.topics_page(authority, started, lifetime, result, Some(next))
            .ok_or(Status::RefreshRequired)
    }

    /// None if the answer came too late to be shown.
    fn topics_page(
        &self,
        (grant, sharing): (NonZeroU64, NonZeroU64),
        started: Instant,
        valid_for_millis: u64,
        result: MobileTopicsResult,
        next: Option<Bound>,
    ) -> Option<MobileTopicsPage> {
        let until = started + Duration::from_millis(valid_for_millis);
        if Instant::now() >= until || !self.reader.current() {
            return None;
        }
        let review = next.map(|state| {
            Arc::new(MobileTopicsReview {
                reader: Arc::downgrade(&self.reader),
                page: Mutex::new(Some(Authority {
                    grant,
                    sharing,
                    until,
                    state,
                })),
            })
        });
        Some(MobileTopicsPage {
            status: Status::Ready,
            valid_for_millis,
            result: Some(result),
            review,
        })
    }
}

#[cfg(feature = "onion")]
impl MobileTopicsReview {
    /// Empty after the first use, also if that use is late.
    fn take(&self, now: Instant) -> Result<Authority, Status> {
        self.page
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
            .filter(|saved| now < saved.until)
            .ok_or(Status::RefreshRequired)
    }
}

#[cfg(all(test, feature = "onion"))]
mod tests {
    use super::*;
    use harw_protocol::uia::{AssistantRunChange, AssistantRunRow};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const REVIEW_AT: &str = "2026-05-01T10:01:30.123456789Z";
    const AUTOMATION: NonZeroU64 = NonZeroU64::MAX;

    fn hypothesis(id: &str, statement: &str) -> AssistantTopicHypothesis {
        AssistantTopicHypothesis {
            id: id.into(),
            statement: statement.into(),
        }
    }

    fn loaded(writable: bool) -> Result<Box<Loaded>, jiff::Error> {
        Ok(Box::new(Loaded {
            id: "rail".into(),
            revision: 4,
            content: AssistantTopicContent {
                title: "Rail strike".into(),
                objective: "Find out if trains run".into(),
                questions: Vec::new(),
                hypotheses: vec![hypothesis("one", "It ends"), hypothesis("two", "It goes on")],
                baseline: None,
                gaps: Vec::new(),
                next_review_at: Some(REVIEW_AT.parse()?),
                stopping: Vec::new(),
            },
            writable,
        }))
    }

    fn draft(rows: &[(&str, bool)]) -> MobileTopicContent {
        MobileTopicContent {
            title: "Rail strike".into(),
            objective: "Find out if trains run".into(),
            questions: Vec::new(),
            hypotheses: rows
                .iter()
                .map(|(id, added)| MobileTopicHypothesisDraft {
                    id: (*id).to_owned(),
                    statement: "It ends".into(),
                    added: *added,
                })
                .collect(),
            baseline: None,
            gaps: Vec::new(),
            next_review_at: Some(REVIEW_AT.into()),
            stopping: Vec::new(),
        }
    }

    fn previewed(step: Result<Step, Status>) -> Option<(AssistantTopicChange, MobileTopicChange)> {
        match step.ok()? {
            Step::Topics {
                action: AssistantTopicsAction::Preview { change },
                context: Context::Preview { shown, .. },
            } => Some((change, shown)),
            _ => None,
        }
    }

    fn run(evidence: AssistantEvidenceState) -> Result<AssistantRunRow, serde_json::Error> {
        serde_json::from_value(serde_json::json!({
            "work": "cycle-1",
            "due_at": "2026-05-01T10:00:00Z",
            "completed_at": "2026-05-01T10:01:00Z",
            "outcome": {
                "kind": "measured", "url": "https://rail.example/", "digest": "ab".repeat(32),
                "observed_at": "2026-05-01T10:00:30Z", "change": AssistantRunChange::Baseline,
                "evidence": evidence
            }
        }))
    }

    #[test]
    fn a_review_is_used_once_and_never_after_its_end() -> TestResult {
        let now = Instant::now();
        let page = |until| -> Result<_, jiff::Error> {
            Ok(MobileTopicsReview {
                reader: Weak::new(),
                page: Mutex::new(Some(Authority {
                    grant: NonZeroU64::MIN,
                    sharing: NonZeroU64::MIN,
                    until,
                    state: Bound::Topic {
                        topic: loaded(true)?,
                    },
                })),
            })
        };
        let review = page(now + Duration::from_secs(1))?;
        assert!(review.take(now).is_ok());
        assert!(matches!(review.take(now), Err(Status::RefreshRequired)));
        assert!(matches!(page(now)?.take(now), Err(Status::RefreshRequired)));
        Ok(())
    }

    #[test]
    fn a_command_must_fit_the_page_and_a_read_only_page_refuses_changes() -> TestResult {
        let topic = |writable| -> Result<_, jiff::Error> {
            Ok(Bound::Topic {
                topic: loaded(writable)?,
            })
        };
        for command in [
            MobileTopicsCommand::Confirm,
            MobileTopicsCommand::Next,
            MobileTopicsCommand::List { closed: true },
            MobileTopicsCommand::Open { index: 0 },
            MobileTopicsCommand::AddEvidence {
                index: 0,
                target: None,
            },
        ] {
            assert!(matches!(
                topic(true)?.step(command),
                Err(Status::RefreshRequired)
            ));
        }
        let changes = [
            MobileTopicsCommand::Save {
                content: draft(&[("one", false)]),
            },
            MobileTopicsCommand::ReviewHypothesis {
                hypothesis: "one".into(),
                status: MobileHypothesisStatus::Supported,
                reason: "Both operators say so".into(),
            },
            MobileTopicsCommand::SetState {
                state: MobileTopicState::Paused,
            },
        ];
        for command in changes {
            assert!(previewed(topic(true)?.step(command.clone())).is_some());
            assert!(matches!(topic(false)?.step(command), Err(Status::Denied)));
        }
        assert!(matches!(
            topic(false)?.step(MobileTopicsCommand::Checks),
            Err(Status::Denied)
        ));
        let list = Bound::Topics {
            ids: vec!["rail".into()],
            closed: false,
            next: None,
            writable: false,
        };
        let create = MobileTopicsCommand::Create {
            id: "topic-new".into(),
            content: draft(&[]),
        };
        assert!(matches!(list.clone().step(create), Err(Status::Denied)));
        assert!(matches!(
            list.step(MobileTopicsCommand::Open { index: 1 }),
            Err(Status::Denied)
        ));
        Ok(())
    }

    #[test]
    fn a_removed_hypothesis_is_named_and_its_id_is_not_reused() -> TestResult {
        let topic = loaded(true)?;
        let save = |rows: &[(&str, bool)]| {
            previewed(topic.clone().edit(MobileTopicsCommand::Save {
                content: draft(rows),
            }))
        };
        let Some((change, MobileTopicChange::Save { removed, .. })) =
            save(&[("one", false), ("h-new", true)])
        else {
            return Err("missing preview".into());
        };
        assert!(change.id == "rail" && change.expected == 4);
        assert!(removed == ["It goes on"]);
        // `two` was removed and may not come back as another hypothesis.
        assert!(save(&[("one", false), ("two", true)]).is_none());
        assert!(save(&[("unknown", false)]).is_none());
        Ok(())
    }

    #[test]
    fn an_unchanged_review_date_keeps_its_exact_value() -> TestResult {
        let topic = loaded(true)?;
        let built = draft(&[]).build(Some(&topic.content)).map_err(|_| "build")?;
        assert!(built.next_review_at == topic.content.next_review_at);
        assert!(built.baseline.is_none());
        let mut cleared = draft(&[]);
        cleared.next_review_at = None;
        let built = cleared.build(Some(&topic.content)).map_err(|_| "build")?;
        assert!(built.next_review_at.is_none());
        cleared.next_review_at = Some("tomorrow".into());
        assert!(cleared.build(Some(&topic.content)).is_err());
        Ok(())
    }

    #[test]
    fn a_confirmation_repeats_the_previewed_change() -> TestResult {
        let command = MobileTopicsCommand::Save {
            content: draft(&[("one", false)]),
        };
        let (change, shown) = previewed(loaded(true)?.edit(command)).ok_or("preview")?;
        let until: Timestamp = "2026-05-01T10:01:30Z".parse()?;
        let expires: Timestamp = "2026-05-01T10:05:00Z".parse()?;
        let result = AssistantTopicsResult::Review {
            review: "ab".repeat(32),
            review_until: until,
        };
        let context = Context::Preview {
            change: Box::new(change.clone()),
            shown,
        };
        let Ok((_, Some(state), end)) = project(result.clone(), false, true, expires, context)
        else {
            return Err("missing review".into());
        };
        assert_eq!(end, until);
        assert!(project(result, false, true, expires, Context::None).is_err());
        assert!(matches!(
            state.clone().step(MobileTopicsCommand::Checks),
            Err(Status::RefreshRequired)
        ));
        assert!(matches!(
            state.step(MobileTopicsCommand::Confirm),
            Ok(Step::Topics {
                action: AssistantTopicsAction::Apply { change: sent, review_until, .. },
                ..
            }) if sent == change && review_until == until
        ));
        Ok(())
    }

    #[test]
    fn checks_keep_their_own_release_and_offer_only_available_evidence() -> TestResult {
        let runs = AssistantAutomationResult::Runs {
            schedule: "daily".into(),
            rows: vec![
                run(AssistantEvidenceState::Expired)?,
                run(AssistantEvidenceState::Available)?,
            ],
            next: None,
        };
        let Ok((MobileTopicsResult::Runs { rows, more: false }, state)) =
            project_checks(runs, AUTOMATION, loaded(true)?)
        else {
            return Err("missing runs".into());
        };
        assert_eq!(rows.len(), 1);
        assert!(rows[0].excerpt.is_none());
        // Going back to the checks starts a new first page without a release.
        assert!(matches!(
            state.clone().step(MobileTopicsCommand::Checks),
            Ok(Step::Checks {
                read: Check::Schedules { automation: None, offset: 0 },
                ..
            })
        ));
        assert!(matches!(
            state.clone().step(MobileTopicsCommand::Reload),
            Ok(Step::Topics { action: AssistantTopicsAction::Get { id }, .. }) if id == "rail"
        ));
        let add = |hypothesis: &str| MobileTopicsCommand::AddEvidence {
            index: 0,
            target: Some(MobileTopicTarget {
                hypothesis: hypothesis.into(),
                stance: MobileEvidenceStance::Against,
            }),
        };
        assert!(matches!(
            state.clone().step(add("other")),
            Err(Status::Denied)
        ));
        let (change, _) = previewed(state.step(add("two"))).ok_or("preview")?;
        assert!(matches!(
            change.edit,
            AssistantTopicEdit::AddEvidence { stance: Some(AssistantEvidenceStance::Against), schedule, .. }
                if schedule == "daily"
        ));
        let empty = AssistantAutomationResult::Schedules {
            rows: Vec::new(),
            next_offset: Some(10),
        };
        let Ok((MobileTopicsResult::Checks { more: true, .. }, state)) =
            project_checks(empty, AUTOMATION, loaded(true)?)
        else {
            return Err("an empty page can have a next one".into());
        };
        assert!(matches!(
            state.step(MobileTopicsCommand::Next),
            Ok(Step::Checks {
                read: Check::Schedules { automation: Some(release), offset: 10 },
                ..
            }) if release == AUTOMATION
        ));
        Ok(())
    }

    #[test]
    fn a_missing_topic_has_no_revision() {
        let result = AssistantTopicsResult::Conflict {
            id: "rail".into(),
            current_revision: None,
        };
        assert!(matches!(
            project(result, false, true, Timestamp::MAX, Context::None),
            Ok((
                MobileTopicsResult::Conflict {
                    current_revision: None
                },
                None,
                _
            ))
        ));
    }
}
