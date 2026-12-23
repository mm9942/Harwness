//! Rules for the background work of the assistant. Stopping applies at once.
//! Every other change is one complete set of wishes, needs a host preview and
//! is sent at most once. The app never supplies a revision, a review token or a
//! part of a step-up. An age limit for memories is only shown and
//! travels along unchanged.

use super::super::MobilePersonalUiaSettingsStatus as Status;
use super::{MobilePersonalUiaVisit, notices::MobilePersonalUiaNoticeKind};
use std::sync::Arc;

#[cfg(feature = "onion")]
use {
    super::super::{
        MobilePersonalUiaSelection, PersonalUiaLane, PersonalUiaReader, valid_interval,
    },
    harw_protocol::{
        session_wire::{StepUpChallenge, StepUpConfirmParams},
        uia::{
            AssistantBackgroundMode, AssistantBudgetResource, AssistantCapability,
            AssistantNoticeKind, AssistantPermissionsRequest, AssistantPolicyAction,
            AssistantPolicyBudget, AssistantPolicyChange, AssistantPolicyDeletion,
            AssistantPolicyLimitSource, AssistantPolicyReply, AssistantPolicyRequest,
            AssistantPolicyResult, AssistantPolicyRetention, AssistantPolicySettings,
            AssistantPolicyStatus, AssistantPolicyUsage, AssistantPolicyView,
            AssistantResearchMode,
        },
    },
    harw_types::SessionId,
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
/// The only action a step-up of this function may name.
#[cfg(feature = "onion")]
const STEP_UP_ACTION: &str = "assistant.policy";

/// An older host or a missing release is noticed only on the first read, which
/// also needs the right to configure.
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
pub enum MobilePolicyMode {
    Off,
    Observe,
    ApprovedWork,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePolicyResearch {
    SuggestOnly,
    Authorized,
}

/// `Concurrent` is no daily value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePolicyResource {
    ModelCalls,
    Tokens,
    /// Millionths of a US dollar.
    CostMicroUsd,
    WallSeconds,
    WebRequests,
    Wakes,
    Concurrent,
}

/// Where an effective limit or mode comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePolicySource {
    Policy,
    BuiltIn,
    Grant,
    OwnerPool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePolicyState {
    /// Never set, so the existing behaviour continues.
    Default,
    Stored,
    /// No background work starts until the owner resets it on the server.
    Unreadable,
}

/// None sets no own limit and zero allows nothing.
#[derive(Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct MobilePolicyBudget {
    pub model_calls: Option<u32>,
    pub tokens: Option<u64>,
    pub cost_micro_usd: Option<u64>,
    pub wall_seconds: Option<u64>,
    pub web_requests: Option<u32>,
    pub wakes: Option<u32>,
    pub concurrent: Option<u16>,
}

/// For each list, None adds no restriction and an empty list allows nothing.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobilePolicySettings {
    pub background: MobilePolicyMode,
    pub memory_capture: bool,
    pub research: MobilePolicyResearch,
    pub topics: Option<Vec<String>>,
    pub sources: Option<Vec<String>>,
    pub projects: Option<Vec<String>>,
    pub sessions: Option<Vec<String>>,
    pub budget: MobilePolicyBudget,
    /// None keeps the records until they are deleted.
    pub research_days: Option<u16>,
    pub notice_days: Option<u16>,
    pub quiet_notices: Vec<MobilePersonalUiaNoticeKind>,
}

/// One effective limit. None means no limit in the first member and unknown in
/// the last three. Unknown is never zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobilePolicyUsage {
    pub resource: MobilePolicyResource,
    pub limit: Option<u64>,
    pub limit_source: Option<MobilePolicySource>,
    pub used: Option<u64>,
    pub reserved: Option<u64>,
    pub remaining: Option<u64>,
}

/// One changed field of a preview, whether it narrows or relaxes.
#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePolicyDifference {
    Paused {
        old: bool,
        new: bool,
    },
    Background {
        old: MobilePolicyMode,
        new: MobilePolicyMode,
    },
    MemoryCapture {
        old: bool,
        new: bool,
    },
    Research {
        old: MobilePolicyResearch,
        new: MobilePolicyResearch,
    },
    Topics {
        old: Option<Vec<String>>,
        new: Option<Vec<String>>,
    },
    Sources {
        old: Option<Vec<String>>,
        new: Option<Vec<String>>,
    },
    Projects {
        old: Option<Vec<String>>,
        new: Option<Vec<String>>,
    },
    Sessions {
        old: Option<Vec<String>>,
        new: Option<Vec<String>>,
    },
    Limit {
        resource: MobilePolicyResource,
        old: Option<u64>,
        new: Option<u64>,
    },
    ResearchDays {
        old: Option<u16>,
        new: Option<u16>,
    },
    NoticeDays {
        old: Option<u16>,
        new: Option<u16>,
    },
    QuietNotices {
        old: Vec<MobilePersonalUiaNoticeKind>,
        new: Vec<MobilePersonalUiaNoticeKind>,
    },
}

/// What a shorter retention deletes next. None means not counted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobilePolicyDeletion {
    pub memories: Option<u32>,
    pub research: Option<u32>,
    pub notices: Option<u32>,
}

/// The complete text of the host for a change that allows more. Its hash was
/// checked before it came here.
#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobilePolicyStepUp {
    pub text: String,
}

#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePolicyCommand {
    Inspect,
    /// Stops all background work at once. Works with any review or without one.
    Pause,
    /// Previews this complete set of wishes.
    Preview {
        settings: MobilePolicySettings,
    },
    PreviewResume,
    /// Sends exactly the previewed change once. A change that allows more also
    /// needs a fresh confirmation of the device owner.
    Confirm {
        authenticated: bool,
    },
}

#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePolicyResult {
    View {
        state: MobilePolicyState,
        paused: bool,
        /// The separate pause of new work, only shown here. None means unknown.
        work_paused: Option<bool>,
        /// None exactly for unreadable rules.
        settings: Option<MobilePolicySettings>,
        /// Only shown. No host applies it yet.
        memory_days: Option<u16>,
        /// The effective mode after every other limit.
        background: MobilePolicyMode,
        background_source: Option<MobilePolicySource>,
        usage: Vec<MobilePolicyUsage>,
        time_zone: Option<String>,
        resets_at: Option<String>,
        /// False if this device may only read. True does not say whether it may
        /// also allow more.
        writable: bool,
    },
    Review {
        differences: Vec<MobilePolicyDifference>,
        relaxes: bool,
        /// Present exactly for a change that needs a confirmation of the owner.
        step_up: Option<MobilePolicyStepUp>,
        /// None means that no retention gets shorter.
        deletes: Option<MobilePolicyDeletion>,
    },
    Applied {
        revision: u64,
    },
    /// Already so. Nothing was sent, or the host was already paused.
    Unchanged,
    /// A value is outside its bounds. Nothing was sent.
    Invalid,
    Conflict,
    Protected,
}

/// Single-use permission for the next step on one page.
#[derive(uniffi::Object)]
pub struct MobilePolicyReview {
    #[cfg(feature = "onion")]
    reader: Weak<PersonalUiaReader>,
    #[cfg(feature = "onion")]
    page: Mutex<Option<Authority>>,
}

#[derive(uniffi::Record)]
pub struct MobilePolicyPage {
    pub status: Status,
    pub valid_for_millis: u64,
    pub result: Option<MobilePolicyResult>,
    /// Absent if only a new read or a pause can follow. A draft that was
    /// refused without the host gets a new one.
    pub review: Option<Arc<MobilePolicyReview>>,
}

#[uniffi::export]
impl MobilePersonalUiaVisit {
    /// `Inspect` and `Pause` start without a review. Any other command consumes
    /// the review of the page before, even if it fails. After `Unconfirmed` the
    /// change may be stored, so only a new read can tell.
    pub async fn policy(
        &self,
        command: MobilePolicyCommand,
        review: Option<Arc<MobilePolicyReview>>,
    ) -> MobilePolicyPage {
        #[cfg(feature = "onion")]
        let status = match self.review_policy(command, review).await {
            Ok(page) => return page,
            Err(status) => status,
        };
        #[cfg(not(feature = "onion"))]
        let status = {
            let _ = (command, review);
            Status::Unsupported
        };
        MobilePolicyPage {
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
    sharing: NonZeroU64,
    expected: u64,
    until: Instant,
    state: Bound,
}

#[cfg(feature = "onion")]
#[derive(Clone)]
enum Bound {
    /// The rules the owner saw, with the parts that are never shown for editing.
    View {
        paused: bool,
        base: Box<AssistantPolicySettings>,
    },
    Reviewed {
        change: AssistantPolicyChange,
        review: String,
        review_until: Timestamp,
        relaxes: bool,
        step_up: Option<StepUpConfirmParams>,
    },
}

/// What a command on a page leads to.
#[cfg(feature = "onion")]
enum Step {
    Send(Box<AssistantPolicyAction>),
    /// Decided here. Nothing is sent and the page stays usable.
    Refuse(MobilePolicyResult),
}

/// The previewed change with everything the owner has to see of it.
#[cfg(feature = "onion")]
struct Previewed {
    change: AssistantPolicyChange,
    differences: Vec<MobilePolicyDifference>,
}

#[cfg(feature = "onion")]
impl From<AssistantBackgroundMode> for MobilePolicyMode {
    fn from(item: AssistantBackgroundMode) -> Self {
        match item {
            AssistantBackgroundMode::Off => Self::Off,
            AssistantBackgroundMode::Observe => Self::Observe,
            AssistantBackgroundMode::ApprovedWork => Self::ApprovedWork,
        }
    }
}

#[cfg(feature = "onion")]
impl From<MobilePolicyMode> for AssistantBackgroundMode {
    fn from(item: MobilePolicyMode) -> Self {
        match item {
            MobilePolicyMode::Off => Self::Off,
            MobilePolicyMode::Observe => Self::Observe,
            MobilePolicyMode::ApprovedWork => Self::ApprovedWork,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantResearchMode> for MobilePolicyResearch {
    fn from(item: AssistantResearchMode) -> Self {
        match item {
            AssistantResearchMode::SuggestOnly => Self::SuggestOnly,
            AssistantResearchMode::Authorized => Self::Authorized,
        }
    }
}

#[cfg(feature = "onion")]
impl From<MobilePolicyResearch> for AssistantResearchMode {
    fn from(item: MobilePolicyResearch) -> Self {
        match item {
            MobilePolicyResearch::SuggestOnly => Self::SuggestOnly,
            MobilePolicyResearch::Authorized => Self::Authorized,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantBudgetResource> for MobilePolicyResource {
    fn from(item: AssistantBudgetResource) -> Self {
        match item {
            AssistantBudgetResource::ModelCalls => Self::ModelCalls,
            AssistantBudgetResource::Tokens => Self::Tokens,
            AssistantBudgetResource::CostMicroUsd => Self::CostMicroUsd,
            AssistantBudgetResource::WallSeconds => Self::WallSeconds,
            AssistantBudgetResource::WebRequests => Self::WebRequests,
            AssistantBudgetResource::Wakes => Self::Wakes,
            AssistantBudgetResource::Concurrent => Self::Concurrent,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantPolicyLimitSource> for MobilePolicySource {
    fn from(item: AssistantPolicyLimitSource) -> Self {
        match item {
            AssistantPolicyLimitSource::Policy => Self::Policy,
            AssistantPolicyLimitSource::BuiltIn => Self::BuiltIn,
            AssistantPolicyLimitSource::Grant => Self::Grant,
            AssistantPolicyLimitSource::OwnerPool => Self::OwnerPool,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantPolicyStatus> for MobilePolicyState {
    fn from(item: AssistantPolicyStatus) -> Self {
        match item {
            AssistantPolicyStatus::Default => Self::Default,
            AssistantPolicyStatus::Stored => Self::Stored,
            AssistantPolicyStatus::Unreadable => Self::Unreadable,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantPolicyUsage> for MobilePolicyUsage {
    fn from(item: AssistantPolicyUsage) -> Self {
        let AssistantPolicyUsage {
            resource,
            limit,
            limit_source,
            used,
            reserved,
        } = item;
        Self {
            resource: resource.into(),
            limit,
            limit_source: limit_source.map(Into::into),
            used,
            reserved,
            // A rest of unknown parts would be a guess.
            remaining: match (limit, used, reserved) {
                (Some(limit), Some(used), Some(reserved)) => {
                    Some(limit.saturating_sub(used.saturating_add(reserved)))
                }
                _ => None,
            },
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantPolicyDeletion> for MobilePolicyDeletion {
    fn from(item: AssistantPolicyDeletion) -> Self {
        Self {
            memories: item.memories,
            research: item.research,
            notices: item.notices,
        }
    }
}

#[cfg(feature = "onion")]
impl From<AssistantPolicyBudget> for MobilePolicyBudget {
    fn from(item: AssistantPolicyBudget) -> Self {
        let AssistantPolicyBudget {
            model_calls,
            tokens,
            cost_micro_usd,
            wall_seconds,
            web_requests,
            wakes,
            concurrent,
        } = item;
        Self {
            model_calls,
            tokens,
            cost_micro_usd,
            wall_seconds,
            web_requests,
            wakes,
            concurrent,
        }
    }
}

#[cfg(feature = "onion")]
impl From<MobilePolicyBudget> for AssistantPolicyBudget {
    fn from(item: MobilePolicyBudget) -> Self {
        let MobilePolicyBudget {
            model_calls,
            tokens,
            cost_micro_usd,
            wall_seconds,
            web_requests,
            wakes,
            concurrent,
        } = item;
        Self {
            model_calls,
            tokens,
            cost_micro_usd,
            wall_seconds,
            web_requests,
            wakes,
            concurrent,
        }
    }
}

/// Without the age limit for memories, which has its own member in the view.
#[cfg(feature = "onion")]
impl From<&AssistantPolicySettings> for MobilePolicySettings {
    fn from(item: &AssistantPolicySettings) -> Self {
        Self {
            background: item.background.into(),
            memory_capture: item.memory_capture,
            research: item.research.into(),
            topics: item.topics.clone(),
            sources: item.sources.clone(),
            projects: item.projects.clone(),
            sessions: session_names(item.sessions.as_deref()),
            budget: item.budget.into(),
            research_days: item.retention.research_days,
            notice_days: item.retention.notice_days,
            quiet_notices: notice_kinds(&item.quiet_notices),
        }
    }
}

#[cfg(feature = "onion")]
fn session_names(sessions: Option<&[SessionId]>) -> Option<Vec<String>> {
    sessions.map(|rows| rows.iter().map(ToString::to_string).collect())
}

#[cfg(feature = "onion")]
fn notice_kinds(kinds: &[AssistantNoticeKind]) -> Vec<MobilePersonalUiaNoticeKind> {
    kinds.iter().copied().map(Into::into).collect()
}

#[cfg(feature = "onion")]
fn notice_kind(kind: MobilePersonalUiaNoticeKind) -> AssistantNoticeKind {
    match kind {
        MobilePersonalUiaNoticeKind::Reminder => AssistantNoticeKind::Reminder,
        MobilePersonalUiaNoticeKind::Research => AssistantNoticeKind::Research,
        MobilePersonalUiaNoticeKind::Outreach => AssistantNoticeKind::Outreach,
        MobilePersonalUiaNoticeKind::Watch => AssistantNoticeKind::Watch,
        MobilePersonalUiaNoticeKind::Briefing => AssistantNoticeKind::Briefing,
        MobilePersonalUiaNoticeKind::Proposal => AssistantNoticeKind::Proposal,
        MobilePersonalUiaNoticeKind::Work => AssistantNoticeKind::Work,
        MobilePersonalUiaNoticeKind::Approval => AssistantNoticeKind::Approval,
        MobilePersonalUiaNoticeKind::Security => AssistantNoticeKind::Security,
    }
}

/// The order of a list means nothing, so the same rows are no change.
#[cfg(feature = "onion")]
fn settled<T: Clone + PartialEq>(next: Vec<T>, base: &[T]) -> Vec<T> {
    let same = next.len() == base.len()
        && next.iter().all(|row| base.contains(row))
        && base.iter().all(|row| next.contains(row));
    if same { base.to_vec() } else { next }
}

/// Keeps the difference between no restriction and an empty list.
#[cfg(feature = "onion")]
fn settled_list<T: Clone + PartialEq>(
    next: Option<Vec<T>>,
    base: Option<&Vec<T>>,
) -> Option<Vec<T>> {
    next.map(|rows| match base {
        Some(base) => settled(rows, base),
        None => rows,
    })
}

/// The complete new settings, or nothing if a value is outside its bounds.
#[cfg(feature = "onion")]
fn wanted(
    base: &AssistantPolicySettings,
    draft: MobilePolicySettings,
) -> Option<AssistantPolicySettings> {
    let MobilePolicySettings {
        background,
        memory_capture,
        research,
        topics,
        sources,
        projects,
        sessions,
        budget,
        research_days,
        notice_days,
        quiet_notices,
    } = draft;
    let sessions: Option<Vec<_>> = match sessions {
        Some(rows) => Some(
            rows.into_iter()
                .map(|row| SessionId::try_from_str(row).ok())
                .collect::<Option<_>>()?,
        ),
        None => None,
    };
    let next = AssistantPolicySettings {
        background: background.into(),
        memory_capture,
        research: research.into(),
        topics: settled_list(topics, base.topics.as_ref()),
        sources: settled_list(sources, base.sources.as_ref()),
        projects: settled_list(projects, base.projects.as_ref()),
        sessions: settled_list(sessions, base.sessions.as_ref()),
        budget: budget.into(),
        retention: AssistantPolicyRetention {
            memory_days: base.retention.memory_days,
            research_days,
            notice_days,
        },
        quiet_notices: settled(
            quiet_notices.into_iter().map(notice_kind).collect(),
            &base.quiet_notices,
        ),
    };
    next.validate().ok()?;
    Some(next)
}

/// Every changed field, also the ones that allow less. The host names only the
/// others in its step-up.
#[cfg(feature = "onion")]
fn differences(
    base: &AssistantPolicySettings,
    next: &AssistantPolicySettings,
) -> Vec<MobilePolicyDifference> {
    use MobilePolicyDifference as D;
    let (old, new) = (
        MobilePolicySettings::from(base),
        MobilePolicySettings::from(next),
    );
    let mut rows = Vec::new();
    if old.background != new.background {
        rows.push(D::Background {
            old: old.background,
            new: new.background,
        });
    }
    if old.memory_capture != new.memory_capture {
        rows.push(D::MemoryCapture {
            old: old.memory_capture,
            new: new.memory_capture,
        });
    }
    if old.research != new.research {
        rows.push(D::Research {
            old: old.research,
            new: new.research,
        });
    }
    if old.topics != new.topics {
        rows.push(D::Topics {
            old: old.topics,
            new: new.topics,
        });
    }
    if old.sources != new.sources {
        rows.push(D::Sources {
            old: old.sources,
            new: new.sources,
        });
    }
    if old.projects != new.projects {
        rows.push(D::Projects {
            old: old.projects,
            new: new.projects,
        });
    }
    if old.sessions != new.sessions {
        rows.push(D::Sessions {
            old: old.sessions,
            new: new.sessions,
        });
    }
    for ((resource, old), (_, new)) in limits(old.budget).into_iter().zip(limits(new.budget)) {
        if old != new {
            rows.push(D::Limit { resource, old, new });
        }
    }
    if old.research_days != new.research_days {
        rows.push(D::ResearchDays {
            old: old.research_days,
            new: new.research_days,
        });
    }
    if old.notice_days != new.notice_days {
        rows.push(D::NoticeDays {
            old: old.notice_days,
            new: new.notice_days,
        });
    }
    if old.quiet_notices != new.quiet_notices {
        rows.push(D::QuietNotices {
            old: old.quiet_notices,
            new: new.quiet_notices,
        });
    }
    rows
}

#[cfg(feature = "onion")]
fn limits(budget: MobilePolicyBudget) -> [(MobilePolicyResource, Option<u64>); 7] {
    use MobilePolicyResource as R;
    [
        (R::ModelCalls, budget.model_calls.map(u64::from)),
        (R::Tokens, budget.tokens),
        (R::CostMicroUsd, budget.cost_micro_usd),
        (R::WallSeconds, budget.wall_seconds),
        (R::WebRequests, budget.web_requests.map(u64::from)),
        (R::Wakes, budget.wakes.map(u64::from)),
        (R::Concurrent, budget.concurrent.map(u64::from)),
    ]
}

#[cfg(feature = "onion")]
impl Bound {
    /// The next host action, with the change of a preview.
    fn step(
        &self,
        command: MobilePolicyCommand,
        expected: u64,
    ) -> Result<(Step, Option<Previewed>), Status> {
        let preview = |change: AssistantPolicyChange, differences| {
            let action = AssistantPolicyAction::Preview {
                expected,
                change: change.clone(),
            };
            let previewed = Previewed {
                change,
                differences,
            };
            (Step::Send(Box::new(action)), Some(previewed))
        };
        let refuse = |result| Ok((Step::Refuse(result), None));
        match (self, command) {
            (Self::View { base, .. }, MobilePolicyCommand::Preview { settings }) => {
                let Some(next) = wanted(base, settings) else {
                    return refuse(MobilePolicyResult::Invalid);
                };
                if next == **base {
                    return refuse(MobilePolicyResult::Unchanged);
                }
                let rows = differences(base, &next);
                let settings = Box::new(next);
                Ok(preview(AssistantPolicyChange::Replace { settings }, rows))
            }
            (Self::View { paused, .. }, MobilePolicyCommand::PreviewResume) => {
                if !*paused {
                    return refuse(MobilePolicyResult::Unchanged);
                }
                let rows = vec![MobilePolicyDifference::Paused {
                    old: true,
                    new: false,
                }];
                Ok(preview(AssistantPolicyChange::Resume, rows))
            }
            (
                Self::Reviewed {
                    change,
                    review,
                    review_until,
                    relaxes,
                    step_up,
                },
                MobilePolicyCommand::Confirm { authenticated },
            ) if authenticated || !*relaxes => {
                let action = AssistantPolicyAction::Apply {
                    expected,
                    change: change.clone(),
                    review: review.clone(),
                    review_until: *review_until,
                    step_up: step_up.clone(),
                };
                Ok((Step::Send(Box::new(action)), None))
            }
            _ => Err(Status::RefreshRequired),
        }
    }
}

/// The confirmation of a challenge which names exactly this action and
/// assistant and whose hash commits to the shown text.
#[cfg(feature = "onion")]
fn confirmation(
    challenge: &StepUpChallenge,
    instance: &str,
) -> Result<(MobilePolicyStepUp, StepUpConfirmParams), Status> {
    if challenge.action != STEP_UP_ACTION || challenge.target != instance {
        return Err(Status::Unavailable);
    }
    crate::manage::verify_challenge_parts(
        &challenge.stepup_id,
        &challenge.nonce,
        &challenge.text,
        &challenge.hash,
    )
    .map_err(|_| Status::Unavailable)?;
    Ok((
        MobilePolicyStepUp {
            text: challenge.text.clone(),
        },
        StepUpConfirmParams {
            stepup_id: challenge.stepup_id.clone(),
            hash: challenge.hash.clone(),
        },
    ))
}

/// What the page shows, what may follow it and the earliest end of both.
#[cfg(feature = "onion")]
fn project(
    result: AssistantPolicyResult,
    expires: Timestamp,
    writable: bool,
    previewed: Option<Previewed>,
    instance: &str,
) -> Result<(MobilePolicyResult, Option<Bound>, Timestamp), Status> {
    Ok(match result {
        AssistantPolicyResult::View { view } => {
            let AssistantPolicyView {
                status,
                paused,
                work_paused,
                settings,
                background,
                background_source,
                usage,
                time_zone,
                resets_at,
            } = *view;
            let shown = MobilePolicyResult::View {
                state: status.into(),
                paused,
                work_paused,
                settings: settings.as_ref().map(Into::into),
                memory_days: settings
                    .as_ref()
                    .and_then(|settings| settings.retention.memory_days),
                background: background.into(),
                background_source: background_source.map(Into::into),
                usage: usage.into_iter().map(Into::into).collect(),
                time_zone,
                resets_at: resets_at.map(|time| time.to_string()),
                writable,
            };
            let bound = settings.filter(|_| writable).map(|settings| Bound::View {
                paused,
                base: Box::new(settings),
            });
            (shown, bound, expires)
        }
        AssistantPolicyResult::Review {
            review,
            review_until,
            relaxes,
            step_up,
            deletes,
        } => {
            let Previewed {
                change,
                differences,
            } = previewed.ok_or(Status::Unavailable)?;
            // A relaxation without a text to confirm is never offered.
            if relaxes && step_up.is_none() {
                return Err(Status::Unavailable);
            }
            let mut end = expires.min(review_until);
            let (text, step_up) = match step_up {
                Some(challenge) => {
                    end = end.min(challenge.expires_at);
                    let (text, answer) = confirmation(&challenge, instance)?;
                    (Some(text), Some(answer))
                }
                None => (None, None),
            };
            let relaxes = step_up.is_some();
            let shown = MobilePolicyResult::Review {
                differences,
                relaxes,
                step_up: text,
                deletes: deletes.map(Into::into),
            };
            let bound = Bound::Reviewed {
                change,
                review,
                review_until,
                relaxes,
                step_up,
            };
            (shown, Some(bound), end)
        }
        AssistantPolicyResult::Applied { revision } => {
            (MobilePolicyResult::Applied { revision }, None, expires)
        }
        AssistantPolicyResult::Unchanged => (MobilePolicyResult::Unchanged, None, expires),
        AssistantPolicyResult::Conflict => (MobilePolicyResult::Conflict, None, expires),
        AssistantPolicyResult::Protected => (MobilePolicyResult::Protected, None, expires),
    })
}

/// The permission read just before the first page already ended the view of a
/// withdrawn grant. A refusal here is only about the separate release.
#[cfg(feature = "onion")]
fn refused_read(status: Status) -> Status {
    match status {
        // Refused before the request, so the host does not have the function.
        Status::Denied => Status::Unsupported,
        Status::Revoked => Status::Denied,
        status => status,
    }
}

/// The host can still answer all of these after it stored the change.
#[cfg(feature = "onion")]
fn lost(status: Status, writing: bool) -> Status {
    match status {
        Status::Revoked | Status::Denied | Status::Busy | Status::Unavailable if writing => {
            Status::Unconfirmed
        }
        status => status,
    }
}

#[cfg(feature = "onion")]
impl MobilePersonalUiaVisit {
    async fn review_policy(
        &self,
        command: MobilePolicyCommand,
        reviewed: Option<Arc<MobilePolicyReview>>,
    ) -> Result<MobilePolicyPage, Status> {
        let started = Instant::now();
        if !self.reader.current() {
            return Err(Status::RefreshRequired);
        }
        let own =
            |review: &Arc<MobilePolicyReview>| review.reader.ptr_eq(&Arc::downgrade(&self.reader));
        match command {
            MobilePolicyCommand::Inspect => {
                let (reply, _) = self.read_policy(started).await?;
                self.policy_page(started, reply, false, None)
            }
            MobilePolicyCommand::Pause => {
                // An expired or foreign page must not delay a stop.
                let saved = reviewed
                    .filter(own)
                    .and_then(|review| review.take(started).ok());
                self.pause_policy(started, saved).await
            }
            command => {
                let review = reviewed.filter(own).ok_or(Status::RefreshRequired)?;
                // Single use. Taken before any suspension.
                let saved = review.take(started)?;
                let (step, previewed) = saved.state.step(command, saved.expected)?;
                let action = match step {
                    Step::Send(action) => *action,
                    Step::Refuse(result) => return Ok(self.policy_kept(started, saved, result)),
                };
                let writing = action.writes();
                let reply = self
                    .send_policy(saved.grant, Some(saved.sharing), action, saved.until)
                    .await?;
                self.policy_page(started, reply, writing, previewed)
            }
        }
    }

    /// The first page and the end of everything that starts with it.
    async fn read_policy(
        &self,
        started: Instant,
    ) -> Result<(AssistantPolicyReply, Instant), Status> {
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
        if !permissions
            .capabilities
            .contains(&AssistantCapability::Configure)
        {
            return Err(Status::Denied);
        }
        let budget =
            valid_interval(permissions.checked_at, permissions.expires_at).min(LEASE_MILLIS);
        let until = started + Duration::from_millis(budget);
        let reply = self
            .send_policy(
                permissions.grant_revision,
                None,
                AssistantPolicyAction::Inspect,
                until,
            )
            .await
            .map_err(refused_read)?;
        Ok((reply, until))
    }

    /// Never waits for a preview or a confirmation.
    async fn pause_policy(
        &self,
        started: Instant,
        saved: Option<Authority>,
    ) -> Result<MobilePolicyPage, Status> {
        let (grant, sharing, until) = match saved {
            Some(saved) => (saved.grant, saved.sharing, saved.until),
            None => {
                let (mut reply, until) = self.read_policy(started).await?;
                if !reply.writable {
                    reply.result = AssistantPolicyResult::Protected;
                    return self.policy_page(started, reply, false, None);
                }
                (reply.grant_revision, reply.sharing_revision, until)
            }
        };
        let reply = self
            .send_policy(grant, Some(sharing), AssistantPolicyAction::Pause, until)
            .await?;
        self.policy_page(started, reply, true, None)
    }

    async fn send_policy(
        &self,
        grant_revision: NonZeroU64,
        sharing_revision: Option<NonZeroU64>,
        action: AssistantPolicyAction,
        until: Instant,
    ) -> Result<AssistantPolicyReply, Status> {
        let writing = action.writes();
        let request = AssistantPolicyRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision,
            sharing_revision,
            action,
        };
        request.validate().map_err(|_| Status::RefreshRequired)?;
        self.exchange_policy(request, (writing, Some(until)))
            .await
            .map_err(|status| lost(status, writing))
    }

    /// The same page once more for a draft that never left the device.
    fn policy_kept(
        &self,
        started: Instant,
        saved: Authority,
        result: MobilePolicyResult,
    ) -> MobilePolicyPage {
        let left = saved.until.saturating_duration_since(started).as_millis();
        MobilePolicyPage {
            status: Status::Ready,
            valid_for_millis: u64::try_from(left).unwrap_or(LEASE_MILLIS),
            result: Some(result),
            review: Some(Arc::new(MobilePolicyReview {
                reader: Arc::downgrade(&self.reader),
                page: Mutex::new(Some(saved)),
            })),
        }
    }

    fn policy_page(
        &self,
        started: Instant,
        reply: AssistantPolicyReply,
        writing: bool,
        previewed: Option<Previewed>,
    ) -> Result<MobilePolicyPage, Status> {
        let AssistantPolicyReply {
            grant_revision,
            sharing_revision,
            policy_revision,
            checked_at,
            expires_at,
            writable,
            result,
            ..
        } = reply;
        let instance = self.reader.expected.key.instance_id.as_str();
        let (result, next, expires) = project(result, expires_at, writable, previewed, instance)?;
        let valid_for_millis = valid_interval(checked_at, expires).min(LEASE_MILLIS);
        let until = started + Duration::from_millis(valid_for_millis);
        if Instant::now() >= until || !self.reader.current() {
            return Err(if writing {
                Status::Unconfirmed
            } else {
                Status::RefreshRequired
            });
        }
        // Unreadable rules have no revision and offer nothing.
        let review = next.zip(policy_revision).map(|(state, expected)| {
            Arc::new(MobilePolicyReview {
                reader: Arc::downgrade(&self.reader),
                page: Mutex::new(Some(Authority {
                    grant: grant_revision,
                    sharing: sharing_revision,
                    expected,
                    until,
                    state,
                })),
            })
        });
        Ok(MobilePolicyPage {
            status: Status::Ready,
            valid_for_millis,
            result: Some(result),
            review,
        })
    }
}

#[cfg(feature = "onion")]
impl MobilePolicyReview {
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

/// Kinds whose notices stay in the inbox without an alert on this device. Any
/// doubt returns none, so a failure never hides an alert.
#[cfg(feature = "onion")]
pub(super) async fn quiet_kinds(
    reader: &Arc<PersonalUiaReader>,
    selection: &MobilePersonalUiaSelection,
    grant_revision: NonZeroU64,
    until: Instant,
) -> Vec<AssistantNoticeKind> {
    let request = AssistantPolicyRequest {
        instance: selection.expected.clone(),
        definition: selection.definition.clone(),
        config_revision: selection.config_revision,
        grant_revision,
        sharing_revision: None,
        action: AssistantPolicyAction::Inspect,
    };
    if request.validate().is_err() {
        return Vec::new();
    }
    match reader
        .exchange_policy(request, (false, Some(until)), PersonalUiaLane::Alert)
        .await
    {
        Ok(reply) if Instant::now() < until && reader.current() => quiet(reply.result),
        _ => Vec::new(),
    }
}

/// A security alert always arrives, whatever the rules say.
#[cfg(feature = "onion")]
fn quiet(result: AssistantPolicyResult) -> Vec<AssistantNoticeKind> {
    let AssistantPolicyResult::View { view } = result else {
        return Vec::new();
    };
    let mut kinds = view
        .settings
        .map(|settings| settings.quiet_notices)
        .unwrap_or_default();
    kinds.retain(|kind| *kind != AssistantNoticeKind::Security);
    kinds
}

#[cfg(all(test, feature = "onion"))]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const INSTANCE: &str = "one";

    fn settings() -> AssistantPolicySettings {
        AssistantPolicySettings {
            background: AssistantBackgroundMode::Observe,
            memory_capture: true,
            research: AssistantResearchMode::SuggestOnly,
            topics: Some(vec!["Garden".into(), "Music".into()]),
            sources: None,
            projects: None,
            sessions: Some(Vec::new()),
            budget: AssistantPolicyBudget {
                tokens: Some(0),
                ..Default::default()
            },
            retention: AssistantPolicyRetention {
                memory_days: Some(30),
                ..Default::default()
            },
            quiet_notices: vec![AssistantNoticeKind::Security, AssistantNoticeKind::Research],
        }
    }

    fn draft() -> MobilePolicySettings {
        MobilePolicySettings::from(&settings())
    }

    fn view(paused: bool) -> Bound {
        Bound::View {
            paused,
            base: Box::new(settings()),
        }
    }

    fn policy(status: AssistantPolicyStatus) -> AssistantPolicyResult {
        let readable = status != AssistantPolicyStatus::Unreadable;
        AssistantPolicyResult::View {
            view: Box::new(AssistantPolicyView {
                status,
                paused: false,
                work_paused: None,
                settings: readable.then(settings),
                background: AssistantBackgroundMode::Off,
                background_source: None,
                usage: Vec::new(),
                time_zone: None,
                resets_at: None,
            }),
        }
    }

    fn expires() -> Result<Timestamp, jiff::Error> {
        "2026-05-01T10:05:00Z".parse()
    }

    fn challenge() -> Result<StepUpChallenge, Box<dyn std::error::Error>> {
        let nonce = "cd".repeat(32);
        let text = String::from("harw step-up v1\naktion: assistant.policy\nassistent: one");
        let hash = crate::manage::stepup_hash(&nonce, &text).ok_or("hash")?;
        Ok(StepUpChallenge {
            stepup_id: "ab".repeat(16),
            action: STEP_UP_ACTION.into(),
            target: INSTANCE.into(),
            text,
            nonce,
            hash,
            expires_at: "2026-05-01T10:01:00Z".parse()?,
        })
    }

    fn review(step_up: Option<StepUpChallenge>) -> Result<AssistantPolicyResult, jiff::Error> {
        Ok(AssistantPolicyResult::Review {
            review: "ef".repeat(32),
            review_until: "2026-05-01T10:01:30Z".parse()?,
            relaxes: step_up.is_some(),
            step_up: step_up.map(Box::new),
            deletes: None,
        })
    }

    fn resume() -> Option<Previewed> {
        Some(Previewed {
            change: AssistantPolicyChange::Resume,
            differences: Vec::new(),
        })
    }

    fn refused(step: Result<(Step, Option<Previewed>), Status>) -> Option<MobilePolicyResult> {
        match step {
            Ok((Step::Refuse(result), None)) => Some(result),
            _ => None,
        }
    }

    #[test]
    fn a_rest_needs_every_part_and_never_falls_below_zero() {
        let row = |limit, used, reserved| {
            MobilePolicyUsage::from(AssistantPolicyUsage {
                resource: AssistantBudgetResource::Tokens,
                limit,
                limit_source: None,
                used,
                reserved,
            })
            .remaining
        };
        assert_eq!(row(Some(10), Some(4), Some(3)), Some(3));
        assert_eq!(row(Some(10), Some(u64::MAX), Some(3)), Some(0));
        assert_eq!(row(None, Some(4), Some(3)), None);
        assert_eq!(row(Some(10), None, Some(3)), None);
        assert_eq!(row(Some(10), Some(4), None), None);
    }

    #[test]
    fn a_change_carries_the_hidden_age_limit_and_shows_every_field() -> TestResult {
        let mut wish = draft();
        wish.topics = Some(vec!["Music".into()]);
        wish.sessions = None;
        wish.budget.tokens = None;
        let command = MobilePolicyCommand::Preview { settings: wish };
        let Ok((Step::Send(action), Some(previewed))) = view(false).step(command, 4) else {
            return Err("a change must be previewed".into());
        };
        let AssistantPolicyAction::Preview {
            expected: 4,
            change: AssistantPolicyChange::Replace { settings },
        } = *action
        else {
            return Err("wrong action".into());
        };
        assert_eq!(settings.retention.memory_days, Some(30));
        assert!(settings.sessions.is_none());
        assert_eq!(previewed.differences.len(), 3);
        let sessions = MobilePolicyDifference::Sessions {
            old: Some(Vec::new()),
            new: None,
        };
        let tokens = MobilePolicyDifference::Limit {
            resource: MobilePolicyResource::Tokens,
            old: Some(0),
            new: None,
        };
        assert!(previewed.differences.contains(&sessions));
        assert!(previewed.differences.contains(&tokens));
        Ok(())
    }

    #[test]
    fn an_unchanged_or_invalid_draft_is_never_sent() {
        let step =
            |settings| refused(view(false).step(MobilePolicyCommand::Preview { settings }, 4));
        assert!(step(draft()) == Some(MobilePolicyResult::Unchanged));
        // Another order of the same rows is no change.
        let mut same = draft();
        same.topics = Some(vec!["Music".into(), "Garden".into()]);
        assert!(step(same) == Some(MobilePolicyResult::Unchanged));
        let mut wrong = draft();
        wrong.sources = Some(vec!["*.example.org".into()]);
        assert!(step(wrong) == Some(MobilePolicyResult::Invalid));
        let mut wrong = draft();
        wrong.sessions = Some(vec![String::new()]);
        assert!(step(wrong) == Some(MobilePolicyResult::Invalid));
        let running = view(false).step(MobilePolicyCommand::PreviewResume, 4);
        assert!(refused(running) == Some(MobilePolicyResult::Unchanged));
        let paused = view(true).step(MobilePolicyCommand::PreviewResume, 4);
        assert!(matches!(paused, Ok((Step::Send(_), Some(_)))));
    }

    #[test]
    fn a_relaxation_needs_the_exact_text_and_the_owner() -> TestResult {
        let shown = |step_up| -> Result<_, Box<dyn std::error::Error>> {
            Ok(project(review(step_up)?, expires()?, true, resume(), INSTANCE).ok())
        };
        let changes: [fn(&mut StepUpChallenge); 4] = [
            |item| item.text.push('.'),
            |item| item.hash = "ab".repeat(32),
            |item| item.action = "models.set".into(),
            |item| item.target = "two".into(),
        ];
        for change in changes {
            let mut changed = challenge()?;
            change(&mut changed);
            assert!(shown(Some(changed))?.is_none());
        }
        let Some((result, Some(state), end)) = shown(Some(challenge()?))? else {
            return Err("missing review".into());
        };
        let MobilePolicyResult::Review {
            relaxes: true,
            step_up: Some(text),
            ..
        } = result
        else {
            return Err("missing text".into());
        };
        assert!(text.text == challenge()?.text);
        assert_eq!(end, challenge()?.expires_at);
        let confirm = |authenticated| state.step(MobilePolicyCommand::Confirm { authenticated }, 4);
        assert!(matches!(confirm(false), Err(Status::RefreshRequired)));
        assert!(matches!(
            confirm(true),
            Ok((Step::Send(action), None)) if matches!(
                &*action,
                AssistantPolicyAction::Apply { expected: 4, step_up: Some(_), .. }
            )
        ));
        let Some((_, Some(narrow), _)) = shown(None)? else {
            return Err("missing review".into());
        };
        let command = MobilePolicyCommand::Confirm {
            authenticated: false,
        };
        assert!(narrow.step(command, 4).is_ok());
        Ok(())
    }

    #[test]
    fn a_review_is_used_once_and_never_after_its_end() {
        let now = Instant::now();
        let page = |until| MobilePolicyReview {
            reader: Weak::new(),
            page: Mutex::new(Some(Authority {
                grant: NonZeroU64::MIN,
                sharing: NonZeroU64::MIN,
                expected: 4,
                until,
                state: view(false),
            })),
        };
        let review = page(now + Duration::from_secs(1));
        assert!(review.take(now).is_ok());
        assert!(matches!(review.take(now), Err(Status::RefreshRequired)));
        assert!(matches!(page(now).take(now), Err(Status::RefreshRequired)));
    }

    #[test]
    fn only_readable_rules_of_a_writing_device_offer_a_change() -> TestResult {
        for (status, writable, offered) in [
            (AssistantPolicyStatus::Default, true, true),
            (AssistantPolicyStatus::Stored, false, false),
            (AssistantPolicyStatus::Unreadable, true, false),
        ] {
            let page = project(policy(status), expires()?, writable, None, INSTANCE);
            let Ok((shown, next, _)) = page else {
                return Err("missing view".into());
            };
            assert_eq!(next.is_some(), offered);
            let MobilePolicyResult::View {
                settings,
                work_paused: None,
                ..
            } = shown
            else {
                return Err("wrong page".into());
            };
            assert_eq!(
                settings.is_some(),
                status != AssistantPolicyStatus::Unreadable
            );
        }
        Ok(())
    }

    #[test]
    fn a_lost_change_is_unconfirmed_and_a_missing_release_ends_no_visit() {
        for status in [
            Status::Revoked,
            Status::Denied,
            Status::Busy,
            Status::Unavailable,
        ] {
            assert_eq!(lost(status, true), Status::Unconfirmed);
            assert_eq!(lost(status, false), status);
        }
        assert_eq!(refused_read(Status::Revoked), Status::Denied);
        assert_eq!(refused_read(Status::Denied), Status::Unsupported);
    }

    #[test]
    fn a_security_alert_is_never_quiet() {
        assert_eq!(
            quiet(policy(AssistantPolicyStatus::Stored)),
            [AssistantNoticeKind::Research]
        );
        assert!(quiet(policy(AssistantPolicyStatus::Unreadable)).is_empty());
        assert!(quiet(AssistantPolicyResult::Protected).is_empty());
    }
}

#[cfg(all(test, not(feature = "onion")))]
#[tokio::test]
async fn the_rules_need_a_verified_visit() {
    let visit = MobilePersonalUiaVisit {};
    let page = visit.policy(MobilePolicyCommand::Inspect, None).await;
    assert_eq!(page.status, Status::Unsupported);
    assert!(page.result.is_none() && page.review.is_none());
}
