//! Durable teams of the owner's own assistants, their cooperation grants and
//! contributions. No owner, tenant, coordinator node, artifact content, file
//! path, tool, transcript, persona or memory can enter a request. Members are
//! named by instance only, because owner and tenant are always those of the
//! authenticated request. Membership grants no right, and there is no action
//! that creates a grant.
//!
//! A proposal for a plan step is data and grants nothing. It is approved by the
//! same `RequestContribution` that a hand-written request uses.
//!
//! Groups, grants, contributions, proposals, evidence and one receipt are
//! separate reads. All of them together would exceed the shared envelope of
//! one review message.

use std::num::{NonZeroU32, NonZeroU64};

use harw_types::{ContentDigest, WorkId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{
    AssistantInstanceId, AssistantInstanceRef, DefinitionRef, UiaProtocolError, activity_work_id,
    notebook2::{digest_set, distinct, filled, fresh, page, token},
    safe_text, scope_id,
    workbench::id_valid,
};

pub const ASSISTANT_GROUP_MEMBERS: usize = 8;
pub const ASSISTANT_COOPERATION_PAGE: usize = 8;
/// A proposal carries the whole assignment, so fewer of them fit one message.
pub const ASSISTANT_PROPOSAL_PAGE: usize = 4;
pub const ASSISTANT_BRIEF_BYTES: usize = 4096;
pub const ASSISTANT_CONTRIBUTION_CRITERIA: usize = 8;
pub const ASSISTANT_CONTRIBUTION_DEPENDENCIES: usize = 8;
pub const ASSISTANT_CONTRIBUTION_ARTIFACTS: usize = 8;
pub const ASSISTANT_CONTRIBUTION_FINDINGS: usize = 16;
/// Most rows that one section can list.
pub const ASSISTANT_COOPERATION_ROWS: u16 = 256;
const NAME_CHARS: usize = 80;
const GOAL_BYTES: usize = 1024;
const CRITERION_BYTES: usize = 256;

/// Group, team, project and step names, as in the stored team ledger.
fn label(value: &str) -> bool {
    (1..=96).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn texts_valid(rows: &[String], count: usize, bytes: usize) -> bool {
    rows.len() <= count && rows.iter().all(|row| filled(row, bytes, true))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantGroupRole {
    Contributor,
    Reviewer,
}

/// The role describes intended work. It gives no read, work or memory right.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantGroupMember {
    pub instance: AssistantInstanceId,
    pub role: AssistantGroupRole,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantGroupGoal {
    Text {
        text: String,
    },
    /// Reference to one exact plan revision.
    Plan {
        project: String,
        plan: String,
        revision: u64,
    },
}

impl AssistantGroupGoal {
    fn valid(&self) -> bool {
        match self {
            Self::Text { text } => filled(text, GOAL_BYTES, true),
            Self::Plan { project, plan, .. } => label(project) && scope_id(plan),
        }
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantGroupBudget {
    pub max_tokens: NonZeroU64,
    pub wall_secs: NonZeroU32,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantGroupContent {
    pub name: String,
    pub members: Vec<AssistantGroupMember>,
    /// One of the members.
    pub coordinator: AssistantInstanceId,
    pub goal: AssistantGroupGoal,
    pub budget: AssistantGroupBudget,
    pub deadline: Timestamp,
}

impl AssistantGroupContent {
    fn valid(&self) -> bool {
        safe_text(&self.name, NAME_CHARS)
            && (1..=ASSISTANT_GROUP_MEMBERS).contains(&self.members.len())
            && self.members.iter().enumerate().all(|(index, member)| {
                !self.members[..index]
                    .iter()
                    .any(|other| other.instance == member.instance)
            })
            && self
                .members
                .iter()
                .any(|member| member.instance == self.coordinator)
            && self.goal.valid()
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantGroup {
    pub id: String,
    pub revision: NonZeroU64,
    pub content: AssistantGroupContent,
    pub archived: bool,
    /// None means that the use is not known. It never stands for zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_wall_secs: Option<u64>,
}

impl AssistantGroup {
    fn valid(&self) -> bool {
        label(&self.id) && self.content.valid()
    }
}

/// The kind fixes the closed return schema. `VerifyArtifact` compares the
/// bytes of one artifact without a model and returns no text. `Analysis` and
/// `Review` return exactly an [`AssistantContributionResult`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantContributionKind {
    VerifyArtifact,
    Analysis,
    Review,
}

/// Everything the recipient may see is this text and the listed artifacts.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantContributionSpec {
    pub brief: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub criteria: Vec<String>,
    /// Work that must be completed first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependencies: Vec<WorkId>,
    /// Digests the owner approves for sharing. The host checks each again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<ContentDigest>,
    pub max_tokens: NonZeroU64,
    pub wall_secs: NonZeroU32,
    pub deadline: Timestamp,
}

impl AssistantContributionSpec {
    fn valid(&self, kind: AssistantContributionKind) -> bool {
        filled(&self.brief, ASSISTANT_BRIEF_BYTES, true)
            && self.criteria.len() <= ASSISTANT_CONTRIBUTION_CRITERIA
            && self
                .criteria
                .iter()
                .all(|text| filled(text, CRITERION_BYTES, false))
            && distinct(&self.criteria)
            && self.dependencies.len() <= ASSISTANT_CONTRIBUTION_DEPENDENCIES
            && self
                .dependencies
                .iter()
                .all(|work| activity_work_id(work.as_str()))
            && distinct(&self.dependencies)
            && self.artifacts.len() <= ASSISTANT_CONTRIBUTION_ARTIFACTS
            && self.artifacts.iter().all(digest_set)
            && distinct(&self.artifacts)
            && (kind != AssistantContributionKind::VerifyArtifact || self.artifacts.len() == 1)
    }
}

/// An existing locally approved grant between two assistants. It can be
/// listed and revoked here, never created, renewed or enlarged.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantCooperationGrant {
    pub id: String,
    pub revision: NonZeroU64,
    pub team: String,
    /// Present only if a group with exactly this team name exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    pub issuer: AssistantInstanceId,
    pub recipient: AssistantInstanceId,
    pub kind: AssistantContributionKind,
    pub project: String,
    pub plan: String,
    pub plan_revision: u64,
    pub step: String,
    /// None means that the grant states no such limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wall_secs: Option<u64>,
    pub expires_at: Timestamp,
    pub revoked: bool,
    pub can_revoke: bool,
}

impl AssistantCooperationGrant {
    fn valid(&self, writable: bool) -> bool {
        token(&self.id)
            && label(&self.team)
            && self.group.as_ref().is_none_or(|group| *group == self.team)
            && self.issuer != self.recipient
            && label(&self.project)
            && scope_id(&self.plan)
            && label(&self.step)
            && (!self.can_revoke || (writable && !self.revoked))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantContributionState {
    Blocked,
    Admitted,
    Running,
    /// Work may have happened. It is reconciled and never sent again.
    OutcomeUnknown,
    Completed,
    Failed,
    Cancelled,
    /// Cancelled with the proof that no work began.
    CancelledBeforeStart,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantBlockedReason {
    DependencyOpen,
    GrantMissing,
    GrantExpired,
    GrantRevoked,
    BudgetExhausted,
    DeadlinePassed,
    PlanChanged,
    MemberUnavailable,
    WorkPaused,
    AwaitingApproval,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantContribution {
    pub id: String,
    pub revision: NonZeroU64,
    /// None for an older contribution that was never admitted as a job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work: Option<WorkId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    pub issuer: AssistantInstanceId,
    pub recipient: AssistantInstanceId,
    pub kind: AssistantContributionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    pub state: AssistantContributionState,
    /// Present exactly while the state is `Blocked`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<AssistantBlockedReason>,
    /// Whether the plan or an input changed since. None if not checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale: Option<bool>,
    /// Digest of the verified result, only when completed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<ContentDigest>,
    /// None if the time was not recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<Timestamp>,
    pub can_cancel: bool,
}

impl AssistantContribution {
    fn valid(&self, checked_at: Timestamp, writable: bool) -> bool {
        use AssistantContributionState as S;
        token(&self.id)
            && self
                .work
                .as_ref()
                .is_none_or(|work| activity_work_id(work.as_str()))
            && self.group.as_deref().is_none_or(label)
            && self.issuer != self.recipient
            && self.step.as_deref().is_none_or(label)
            && self.blocked.is_some() == (self.state == S::Blocked)
            && self
                .result
                .as_ref()
                .is_none_or(|digest| self.state == S::Completed && digest_set(digest))
            && self.updated_at.is_none_or(|at| at <= checked_at)
            && (!self.can_cancel
                || (writable && matches!(self.state, S::Blocked | S::Admitted | S::Running)))
    }
}

/// The existing owner grant that a proposal would use.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantProposalGrant {
    pub id: String,
    pub revision: NonZeroU64,
}

/// A plan step suggested for one member of a group. It grants and starts
/// nothing. The owner approves it with exactly the change of
/// [`Self::approval`], over the assistant that coordinates the group.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantStepProposal {
    pub group: String,
    pub project: String,
    pub plan: String,
    pub plan_revision: u64,
    pub step: String,
    pub revision: NonZeroU64,
    /// Commits to the whole proposal.
    pub request_id: String,
    pub participant: AssistantInstanceId,
    pub kind: AssistantContributionKind,
    pub spec: AssistantContributionSpec,
    /// None if no grant covers the step. Then it cannot be approved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<AssistantProposalGrant>,
    /// The contribution that this proposal became.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contribution: Option<String>,
    /// Present exactly while the proposal is open and not stale.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<AssistantBlockedReason>,
    /// Whether the plan or the group moved on. None if the plan is unreadable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale: Option<bool>,
}

impl AssistantStepProposal {
    /// The exact change that approves this proposal. None without a grant.
    #[must_use]
    pub fn approval(&self) -> Option<AssistantCooperationChange> {
        let grant = self.grant.as_ref()?;
        Some(AssistantCooperationChange::RequestContribution {
            request_id: self.request_id.clone(),
            group: self.group.clone(),
            grant: grant.id.clone(),
            grant_revision: grant.revision,
            recipient: self.participant.clone(),
            kind: self.kind,
            spec: Box::new(self.spec.clone()),
        })
    }

    fn valid(&self) -> bool {
        label(&self.group)
            && label(&self.project)
            && scope_id(&self.plan)
            && label(&self.step)
            && id_valid(&self.request_id)
            && self.kind != AssistantContributionKind::VerifyArtifact
            && self.spec.valid(self.kind)
            && self.grant.as_ref().is_none_or(|grant| token(&grant.id))
            && self.contribution.as_deref().is_none_or(token)
            && self.blocked.is_some() == (self.contribution.is_none() && self.stale == Some(false))
            && (self.blocked != Some(AssistantBlockedReason::AwaitingApproval)
                || self.grant.is_some())
    }

    fn same_step(&self, other: &Self) -> bool {
        self.group == other.group
            && self.project == other.project
            && self.plan == other.plan
            && self.step == other.step
    }
}

/// A finished contribution as evidence for its plan step. It never completes
/// the step, because the checks in a result are untrusted model output.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantStepEvidence {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    pub contribution: String,
    pub work: WorkId,
    pub project: String,
    pub plan: String,
    /// Plan revision that the result was made from.
    pub plan_revision: u64,
    pub step: String,
    pub result: ContentDigest,
    /// Content of the step and its dependencies at that revision. None if it
    /// was not recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<ContentDigest>,
    /// Whether the plan names this result. None if the plan is unreadable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linked: Option<bool>,
    /// Whether the step or its sources changed since. None if not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale: Option<bool>,
}

impl AssistantStepEvidence {
    fn valid(&self) -> bool {
        self.group.as_deref().is_none_or(label)
            && token(&self.contribution)
            && activity_work_id(self.work.as_str())
            && label(&self.project)
            && scope_id(&self.plan)
            && label(&self.step)
            && digest_set(&self.result)
            && self.source.as_ref().is_none_or(digest_set)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantCheckOutcome {
    Met,
    NotMet,
    Unresolved,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantContributionCheck {
    /// Text of the requested criterion.
    pub criterion: String,
    pub outcome: AssistantCheckOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Untrusted model output of another assistant. It is data for the owner and
/// neither accepts a result nor starts work.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantContributionResult {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub limitations: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open_questions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<AssistantContributionCheck>,
}

impl AssistantContributionResult {
    pub(super) fn valid(&self) -> bool {
        texts_valid(&self.findings, ASSISTANT_CONTRIBUTION_FINDINGS, 1024)
            && texts_valid(&self.limitations, 8, 512)
            && texts_valid(&self.open_questions, 8, 512)
            && self.checks.len() <= ASSISTANT_CONTRIBUTION_CRITERIA
            && self.checks.iter().enumerate().all(|(index, check)| {
                filled(&check.criterion, CRITERION_BYTES, false)
                    && check
                        .note
                        .as_deref()
                        .is_none_or(|note| filled(note, CRITERION_BYTES, true))
                    && !self.checks[..index]
                        .iter()
                        .any(|other| other.criterion == check.criterion)
            })
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantContributionReceipt {
    pub contribution: AssistantContribution,
    /// Only for a completed contribution, None if its kind returns no text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<AssistantContributionResult>,
    /// Measured use. None if unknown, which is distinct from zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wall_secs: Option<u64>,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantCooperationChange {
    CreateGroup {
        id: String,
        content: Box<AssistantGroupContent>,
    },
    /// Must repeat the current coordinator. The host answers `Protected` to
    /// a different one, because only `ReassignCoordinator` invalidates the
    /// open proposals of the previous coordinator.
    UpdateGroup {
        id: String,
        expected: u64,
        content: Box<AssistantGroupContent>,
    },
    ReassignCoordinator {
        id: String,
        expected: u64,
        coordinator: AssistantInstanceId,
    },
    ArchiveGroup {
        id: String,
        expected: u64,
    },
    RevokeGrant {
        id: String,
        expected: u64,
    },
    CancelContribution {
        id: String,
        expected: u64,
    },
    /// The kind and artifacts are approvals which the host still checks
    /// against the exact named grant.
    RequestContribution {
        /// Repeating it with the same request returns the same contribution.
        request_id: String,
        group: String,
        grant: String,
        grant_revision: NonZeroU64,
        recipient: AssistantInstanceId,
        /// Not `kind` on the wire, because that names the change itself.
        #[serde(rename = "contribution_kind")]
        kind: AssistantContributionKind,
        spec: Box<AssistantContributionSpec>,
    },
    /// Suggest the ready steps of the group's plan. It creates proposals only,
    /// neither a grant nor work.
    ProposeSteps {
        group: String,
        plan_revision: u64,
    },
    /// Attach every finished result of this plan revision to its step. This
    /// raises the plan revision and so ends its open grants. No step changes
    /// its status.
    LinkEvidence {
        group: String,
        plan_revision: u64,
    },
}

impl AssistantCooperationChange {
    /// Check a change that is not part of a request, as in a local command.
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        self.valid()
            .then_some(())
            .ok_or(UiaProtocolError::Capabilities)
    }

    fn valid(&self) -> bool {
        let current = |expected: &u64| (1..u64::MAX).contains(expected);
        match self {
            Self::CreateGroup { id, content } => label(id) && content.valid(),
            Self::UpdateGroup {
                id,
                expected,
                content,
            } => label(id) && current(expected) && content.valid(),
            Self::ReassignCoordinator { id, expected, .. }
            | Self::ArchiveGroup { id, expected } => label(id) && current(expected),
            Self::RevokeGrant { id, expected } | Self::CancelContribution { id, expected } => {
                token(id) && current(expected)
            }
            Self::RequestContribution {
                request_id,
                group,
                grant,
                kind,
                spec,
                ..
            } => id_valid(request_id) && label(group) && token(grant) && spec.valid(*kind),
            Self::ProposeSteps {
                group,
                plan_revision,
            }
            | Self::LinkEvidence {
                group,
                plan_revision,
            } => label(group) && current(plan_revision),
        }
    }

    /// Whether the written object has the revision of this change, or a later
    /// one for the stored receipt of an older change.
    fn revised(&self, revision: NonZeroU64, replay: bool) -> bool {
        let written = match self {
            Self::CreateGroup { .. } | Self::RequestContribution { .. } => 1,
            Self::UpdateGroup { expected, .. }
            | Self::ReassignCoordinator { expected, .. }
            | Self::ArchiveGroup { expected, .. }
            | Self::RevokeGrant { expected, .. }
            | Self::CancelContribution { expected, .. } => expected.saturating_add(1),
            // These are answered with a count, not with a revised object.
            Self::ProposeSteps { .. } | Self::LinkEvidence { .. } => return false,
        };
        revision.get() == written || (replay && revision.get() > written)
    }

    fn saved_group(&self, group: &AssistantGroup, replay: bool) -> bool {
        let (Self::CreateGroup { id, .. }
        | Self::UpdateGroup { id, .. }
        | Self::ReassignCoordinator { id, .. }
        | Self::ArchiveGroup { id, .. }) = self
        else {
            return false;
        };
        // A later revision may already contain other owner changes.
        let later = replay && !self.revised(group.revision, false);
        group.valid()
            && group.id == *id
            && self.revised(group.revision, replay)
            && (later
                || match self {
                    Self::CreateGroup { content, .. } | Self::UpdateGroup { content, .. } => {
                        group.content == **content && !group.archived
                    }
                    Self::ReassignCoordinator { coordinator, .. } => {
                        group.content.coordinator == *coordinator && !group.archived
                    }
                    Self::ArchiveGroup { .. } => group.archived,
                    _ => false,
                })
    }

    fn saved_contribution(&self, row: &AssistantContribution, replay: bool) -> bool {
        use AssistantContributionState as S;
        self.revised(row.revision, replay)
            && match self {
                Self::CancelContribution { id, .. } => {
                    row.id == *id
                        // A cancel can come too late. The answer then says so.
                        && matches!(
                            row.state,
                            S::Cancelled
                                | S::CancelledBeforeStart
                                | S::OutcomeUnknown
                                | S::Completed
                                | S::Failed
                        )
                }
                Self::RequestContribution {
                    group,
                    recipient,
                    kind,
                    ..
                } => {
                    row.group.as_ref() == Some(group)
                        && row.recipient == *recipient
                        && row.kind == *kind
                        && row.work.is_some()
                }
                _ => false,
            }
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantCooperationAction {
    Groups {
        /// Also include archived groups.
        archived: bool,
        offset: u16,
    },
    Grants {
        /// None lists every group and free team name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        group: Option<String>,
        offset: u16,
    },
    Contributions {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        group: Option<String>,
        offset: u16,
    },
    Receipt {
        contribution: String,
    },
    /// Suggested plan steps, the open ones first.
    Proposals {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        group: Option<String>,
        offset: u16,
    },
    /// Finished contributions with their plan steps.
    Evidence {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        group: Option<String>,
        offset: u16,
    },
    Preview {
        change: AssistantCooperationChange,
    },
    /// Repeats the exact previewed change.
    Apply {
        change: AssistantCooperationChange,
        review: String,
        review_until: Timestamp,
    },
}

impl AssistantCooperationAction {
    #[must_use]
    pub fn writes(&self) -> bool {
        matches!(self, Self::Apply { .. })
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantCooperationRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    /// Obtained on a first page, then bound to every other action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sharing_revision: Option<NonZeroU64>,
    pub action: AssistantCooperationAction,
}

impl AssistantCooperationRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        use AssistantCooperationAction as A;
        self.instance.validate()?;
        self.definition.validate()?;
        let bound = self.sharing_revision.is_some();
        let start = |offset: u16| offset <= ASSISTANT_COOPERATION_ROWS && (offset == 0 || bound);
        let valid = match &self.action {
            A::Groups { offset, .. } => start(*offset),
            A::Grants { group, offset }
            | A::Contributions { group, offset }
            | A::Proposals { group, offset }
            | A::Evidence { group, offset } => start(*offset) && group.as_deref().is_none_or(label),
            A::Receipt { contribution } => bound && token(contribution),
            A::Preview { change } => bound && change.valid(),
            A::Apply { change, review, .. } => bound && change.valid() && token(review),
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

/// One artifact that would become readable for the recipient.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantSharedItem {
    pub digest: ContentDigest,
    /// None if the size is not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u32>,
}

/// The host previews exactly the approved artifacts, no more and no fewer.
fn shares(change: &AssistantCooperationChange, shared: &[AssistantSharedItem]) -> bool {
    let approved: &[ContentDigest] = match change {
        AssistantCooperationChange::RequestContribution { spec, .. } => &spec.artifacts,
        _ => &[],
    };
    shared.len() == approved.len()
        && approved
            .iter()
            .all(|digest| shared.iter().any(|item| item.digest == *digest))
}

// Braces on variants without data make serde refuse unknown fields there
// too. A plain unit variant of a tagged enum silently ignores them.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantCooperationResult {
    Groups {
        rows: Vec<AssistantGroup>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_offset: Option<u16>,
    },
    Grants {
        rows: Vec<AssistantCooperationGrant>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_offset: Option<u16>,
    },
    Contributions {
        rows: Vec<AssistantContribution>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_offset: Option<u16>,
    },
    Receipt {
        receipt: Box<AssistantContributionReceipt>,
    },
    Proposals {
        rows: Vec<AssistantStepProposal>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_offset: Option<u16>,
    },
    Evidence {
        rows: Vec<AssistantStepEvidence>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_offset: Option<u16>,
    },
    Review {
        review: String,
        review_until: Timestamp,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        shared: Vec<AssistantSharedItem>,
        /// Open proposals that this group change invalidates.
        invalidated: u16,
    },
    GroupSaved {
        group: AssistantGroup,
        replay: bool,
    },
    GrantRevoked {
        grant: AssistantCooperationGrant,
        replay: bool,
    },
    ContributionSaved {
        contribution: AssistantContribution,
        replay: bool,
    },
    StepsProposed {
        group: String,
        plan_revision: u64,
        /// Open proposals of the group for this plan revision.
        proposals: u16,
    },
    EvidenceLinked {
        group: String,
        /// The new revision of the plan.
        plan_revision: u64,
        linked: u16,
    },
    Conflict {
        /// None if the object does not exist.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        current_revision: Option<u64>,
    },
    Protected {},
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantCooperationReply {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub sharing_revision: NonZeroU64,
    pub checked_at: Timestamp,
    /// End of this reply, at most one review window after the check.
    pub expires_at: Timestamp,
    pub writable: bool,
    /// Digest of the whole state this section was taken from. Sections belong
    /// together only if it is equal. Absent for a review or a change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<ContentDigest>,
    pub result: AssistantCooperationResult,
}

impl AssistantCooperationReply {
    /// Exactly the sections name the state they were taken from.
    fn snapshot_valid(&self) -> bool {
        use AssistantCooperationResult as R;
        match self.result {
            R::Groups { .. }
            | R::Grants { .. }
            | R::Contributions { .. }
            | R::Receipt { .. }
            | R::Proposals { .. }
            | R::Evidence { .. } => self.snapshot.as_ref().is_some_and(digest_set),
            _ => self.snapshot.is_none(),
        }
    }

    pub fn validate_for(
        &self,
        request: &AssistantCooperationRequest,
    ) -> Result<(), UiaProtocolError> {
        use AssistantCooperationAction as A;
        use AssistantCooperationChange as C;
        use AssistantCooperationResult as R;
        request.validate()?;
        if self.instance != request.instance
            || self.definition != request.definition
            || self.config_revision != request.config_revision
            || self.grant_revision != request.grant_revision
            || request
                .sharing_revision
                .is_some_and(|revision| revision != self.sharing_revision)
            || !fresh(self.expires_at, self.checked_at)
            || (matches!(request.action, A::Preview { .. } | A::Apply { .. }) && !self.writable)
            || !self.snapshot_valid()
        {
            return Err(UiaProtocolError::Capabilities);
        }
        let paged = |offset: u16, rows: usize, next: Option<u16>| {
            page(
                offset,
                rows,
                next,
                ASSISTANT_COOPERATION_PAGE,
                ASSISTANT_COOPERATION_ROWS,
            )
        };
        let reviewed = |until: Timestamp, replay: bool| replay || fresh(until, self.checked_at);
        let counted = |rows: u16| (1..=ASSISTANT_COOPERATION_ROWS).contains(&rows);
        let valid = match (&request.action, &self.result) {
            (A::Groups { archived, offset }, R::Groups { rows, next_offset }) => {
                paged(*offset, rows.len(), *next_offset)
                    && rows.iter().enumerate().all(|(index, row)| {
                        row.valid()
                            && (*archived || !row.archived)
                            && !rows[..index].iter().any(|other| other.id == row.id)
                    })
            }
            (A::Grants { group, offset }, R::Grants { rows, next_offset }) => {
                paged(*offset, rows.len(), *next_offset)
                    && rows.iter().enumerate().all(|(index, row)| {
                        row.valid(self.writable)
                            && (group.is_none() || row.group == *group)
                            && !rows[..index].iter().any(|other| other.id == row.id)
                    })
            }
            (A::Contributions { group, offset }, R::Contributions { rows, next_offset }) => {
                paged(*offset, rows.len(), *next_offset)
                    && rows.iter().enumerate().all(|(index, row)| {
                        row.valid(self.checked_at, self.writable)
                            && (group.is_none() || row.group == *group)
                            && !rows[..index].iter().any(|other| other.id == row.id)
                    })
            }
            (A::Receipt { contribution }, R::Receipt { receipt }) => {
                let row = &receipt.contribution;
                row.id == *contribution
                    && row.valid(self.checked_at, self.writable)
                    && receipt.output.as_ref().is_none_or(|output| {
                        row.state == AssistantContributionState::Completed && output.valid()
                    })
            }
            (A::Proposals { group, offset }, R::Proposals { rows, next_offset }) => {
                page(
                    *offset,
                    rows.len(),
                    *next_offset,
                    ASSISTANT_PROPOSAL_PAGE,
                    ASSISTANT_COOPERATION_ROWS,
                ) && rows.iter().enumerate().all(|(index, row)| {
                    row.valid()
                        && group.as_ref().is_none_or(|group| row.group == *group)
                        && !rows[..index]
                            .iter()
                            .any(|other| other.request_id == row.request_id || other.same_step(row))
                })
            }
            (A::Evidence { group, offset }, R::Evidence { rows, next_offset }) => {
                paged(*offset, rows.len(), *next_offset)
                    && rows.iter().enumerate().all(|(index, row)| {
                        row.valid()
                            && (group.is_none() || row.group == *group)
                            && !rows[..index]
                                .iter()
                                .any(|other| other.contribution == row.contribution)
                    })
            }
            (
                A::Preview { change },
                R::Review {
                    review,
                    review_until,
                    shared,
                    invalidated,
                },
            ) => {
                token(review)
                    && fresh(*review_until, self.checked_at)
                    && *review_until <= self.expires_at
                    && shares(change, shared)
                    && (*invalidated == 0
                        || matches!(
                            change,
                            C::UpdateGroup { .. }
                                | C::ReassignCoordinator { .. }
                                | C::ArchiveGroup { .. }
                        ))
            }
            (
                A::Apply {
                    change,
                    review_until,
                    ..
                },
                R::GroupSaved { group, replay },
            ) => change.saved_group(group, *replay) && reviewed(*review_until, *replay),
            (
                A::Apply {
                    change,
                    review_until,
                    ..
                },
                R::GrantRevoked { grant, replay },
            ) => {
                matches!(change, C::RevokeGrant { id, .. } if grant.id == *id)
                    && grant.valid(self.writable)
                    && grant.revoked
                    && change.revised(grant.revision, *replay)
                    && reviewed(*review_until, *replay)
            }
            (
                A::Apply {
                    change,
                    review_until,
                    ..
                },
                R::ContributionSaved {
                    contribution,
                    replay,
                },
            ) => {
                contribution.valid(self.checked_at, self.writable)
                    && change.saved_contribution(contribution, *replay)
                    && reviewed(*review_until, *replay)
            }
            (
                A::Apply {
                    change:
                        C::ProposeSteps {
                            group: asked,
                            plan_revision: expected,
                        },
                    review_until,
                    ..
                },
                R::StepsProposed {
                    group,
                    plan_revision,
                    proposals,
                },
            ) => {
                group == asked
                    && plan_revision == expected
                    && counted(*proposals)
                    && reviewed(*review_until, false)
            }
            (
                A::Apply {
                    change:
                        C::LinkEvidence {
                            group: asked,
                            plan_revision: expected,
                        },
                    review_until,
                    ..
                },
                R::EvidenceLinked {
                    group,
                    plan_revision,
                    linked,
                },
            ) => {
                group == asked
                    && plan_revision > expected
                    && counted(*linked)
                    && reviewed(*review_until, false)
            }
            (A::Preview { .. } | A::Apply { .. }, R::Conflict { current_revision }) => {
                current_revision.is_none_or(|revision| revision > 0)
            }
            (A::Preview { .. } | A::Apply { .. }, R::Protected {}) => true,
            _ => false,
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn at(second: i64) -> TestResult<Timestamp> {
        Ok(Timestamp::from_second(second)?)
    }

    fn select(action: AssistantCooperationAction) -> TestResult<AssistantCooperationRequest> {
        Ok(serde_json::from_value(json!({
            "instance": {
                "key":{"scope":{"issuer":"issuer", "issuer_key_fingerprint":vec![1u8;32],"tenant":"t","user_id":"account"},"instance_id":"one"},
                "coordinator":{"node":"host","key_fingerprint":vec![2u8;32],"epoch":1}
            },
            "definition":{"id":"fixture","revision":1,"digest":"ab".repeat(32)},
            "config_revision":5, "grant_revision":2, "sharing_revision":7, "action":action
        }))?)
    }

    fn result(
        request: &AssistantCooperationRequest,
        result: AssistantCooperationResult,
    ) -> TestResult<AssistantCooperationReply> {
        use AssistantCooperationResult as R;
        let snapshot = matches!(
            result,
            R::Groups { .. }
                | R::Grants { .. }
                | R::Contributions { .. }
                | R::Receipt { .. }
                | R::Proposals { .. }
                | R::Evidence { .. }
        )
        .then(|| ContentDigest::of(b"state"));
        Ok(AssistantCooperationReply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: request.grant_revision,
            sharing_revision: request.sharing_revision.ok_or("revision")?,
            checked_at: Timestamp::UNIX_EPOCH,
            expires_at: at(90)?,
            writable: true,
            snapshot,
            result,
        })
    }

    fn content() -> TestResult<AssistantGroupContent> {
        Ok(serde_json::from_value(json!({
            "name":"Travel team",
            "members":[
                {"instance":"one","role":"contributor"},
                {"instance":"two","role":"reviewer"}
            ],
            "coordinator":"one",
            "goal":{"kind":"text","text":"Plan the trip"},
            "budget":{"max_tokens":1000,"wall_secs":600},
            "deadline":at(5000)?
        }))?)
    }

    fn group(revision: u64) -> TestResult<AssistantGroup> {
        Ok(AssistantGroup {
            id: "travel".into(),
            revision: NonZeroU64::new(revision).ok_or("revision")?,
            content: content()?,
            archived: false,
            used_tokens: None,
            used_wall_secs: Some(0),
        })
    }

    fn create() -> TestResult<AssistantCooperationChange> {
        Ok(AssistantCooperationChange::CreateGroup {
            id: "travel".into(),
            content: Box::new(content()?),
        })
    }

    fn ask(
        kind: AssistantContributionKind,
        artifacts: Vec<ContentDigest>,
    ) -> TestResult<AssistantCooperationChange> {
        Ok(AssistantCooperationChange::RequestContribution {
            request_id: "ask-1".into(),
            group: "travel".into(),
            grant: "ef".repeat(32),
            grant_revision: NonZeroU64::MIN,
            recipient: AssistantInstanceId::parse("two")?,
            kind,
            spec: Box::new(AssistantContributionSpec {
                brief: "Compare both routes".into(),
                criteria: vec!["Names the faster route".into()],
                dependencies: vec![],
                artifacts,
                max_tokens: NonZeroU64::MIN,
                wall_secs: NonZeroU32::MIN,
                deadline: at(5000)?,
            }),
        })
    }

    fn contribution(state: &str) -> TestResult<AssistantContribution> {
        Ok(serde_json::from_value(json!({
            "id":"12".repeat(32),
            "revision":1,
            "work":"work:1",
            "group":"travel",
            "issuer":"one",
            "recipient":"two",
            "kind":"analysis",
            "state":state,
            "updated_at":Timestamp::UNIX_EPOCH,
            "can_cancel":false
        }))?)
    }

    fn apply(change: AssistantCooperationChange) -> TestResult<AssistantCooperationRequest> {
        select(AssistantCooperationAction::Apply {
            change,
            review: "cd".repeat(32),
            review_until: at(90)?,
        })
    }

    #[test]
    fn saved_group_is_bound_to_scope_revisions_and_review() -> TestResult {
        let request = apply(create()?)?;
        let saved = |revision, replay| -> TestResult<AssistantCooperationResult> {
            Ok(AssistantCooperationResult::GroupSaved {
                group: group(revision)?,
                replay,
            })
        };
        let answer = result(&request, saved(1, false)?)?;
        answer.validate_for(&request)?;
        let copy: AssistantCooperationRequest =
            serde_json::from_str(&serde_json::to_string(&request)?)?;
        assert!(copy == request);
        let copy: AssistantCooperationReply =
            serde_json::from_str(&serde_json::to_string(&answer)?)?;
        assert!(copy == answer);

        for field in ["actor", "owner", "tenant", "path", "capability"] {
            for pointer in [
                "",
                "/action",
                "/action/change",
                "/action/change/content",
                "/action/change/content/members/0",
            ] {
                let mut injected = json!(request);
                injected.pointer_mut(pointer).ok_or("object")?[field] = json!("other");
                assert!(serde_json::from_value::<AssistantCooperationRequest>(injected).is_err());
            }
        }
        let mut unbound = request.clone();
        unbound.sharing_revision = None;
        assert!(unbound.validate().is_err());
        for field in ["config_revision", "grant_revision", "sharing_revision"] {
            let mut wrong = json!(answer);
            wrong[field] = json!(99);
            assert!(
                serde_json::from_value::<AssistantCooperationReply>(wrong)?
                    .validate_for(&request)
                    .is_err()
            );
        }
        let mut wrong = answer.clone();
        wrong.instance.key.scope.user_id = "other".into();
        assert!(wrong.validate_for(&request).is_err());
        let mut wrong = answer.clone();
        wrong.writable = false;
        assert!(wrong.validate_for(&request).is_err());
        let mut wrong = answer.clone();
        wrong.expires_at = at(91)?;
        assert!(wrong.validate_for(&request).is_err());
        for review in ["c".repeat(63), "CD".repeat(32)] {
            let bad = select(AssistantCooperationAction::Apply {
                change: create()?,
                review,
                review_until: at(90)?,
            })?;
            assert!(bad.validate().is_err());
        }
        assert!(
            result(&request, saved(2, false)?)?
                .validate_for(&request)
                .is_err()
        );
        let mut late = answer;
        late.checked_at = at(500)?;
        late.expires_at = at(590)?;
        assert!(late.validate_for(&request).is_err());
        late.result = saved(1, true)?;
        late.validate_for(&request)?;
        late.result = saved(4, true)?;
        late.validate_for(&request)?;

        // Usage that is not reported stays absent on the wire.
        let row = json!(group(1)?);
        assert!(row.get("used_tokens").is_none());
        assert_eq!(row["used_wall_secs"], json!(0));
        assert!(serde_json::from_value::<AssistantGroup>(row)? == group(1)?);
        Ok(())
    }

    #[test]
    fn groups_have_unique_members_and_an_inside_coordinator() -> TestResult {
        let accepted = |pointer: &str, value| -> TestResult<bool> {
            let mut wrong = json!(content()?);
            *wrong.pointer_mut(pointer).ok_or("field")? = value;
            Ok(select(AssistantCooperationAction::Preview {
                change: AssistantCooperationChange::CreateGroup {
                    id: "travel".into(),
                    content: serde_json::from_value(wrong)?,
                },
            })?
            .validate()
            .is_ok())
        };
        let member = json!({"instance":"one","role":"contributor"});
        assert!(accepted("/coordinator", json!("two"))?);
        assert!(!accepted("/coordinator", json!("three"))?);
        assert!(!accepted("/members", json!([]))?);
        assert!(!accepted("/members", json!([member, member]))?);
        let many = (0..9)
            .map(|index| {
                let instance = if index == 0 {
                    "one".to_owned()
                } else {
                    format!("m{index}")
                };
                json!({"instance":instance,"role":"contributor"})
            })
            .collect::<Vec<_>>();
        assert!(!accepted("/members", json!(many))?);
        assert!(!accepted("/name", json!("a".repeat(81)))?);
        assert!(!accepted("/goal/text", json!("a".repeat(GOAL_BYTES + 1)))?);
        Ok(())
    }

    #[test]
    fn a_review_lists_exactly_the_approved_artifacts() -> TestResult {
        let digest = ContentDigest::of(b"route");
        let item = |content: &[u8]| AssistantSharedItem {
            digest: ContentDigest::of(content),
            bytes: None,
        };
        let accepted = |change: &AssistantCooperationChange,
                        seconds,
                        shared,
                        invalidated|
         -> TestResult<bool> {
            let request = select(AssistantCooperationAction::Preview {
                change: change.clone(),
            })?;
            Ok(result(
                &request,
                AssistantCooperationResult::Review {
                    review: "cd".repeat(32),
                    review_until: at(seconds)?,
                    shared,
                    invalidated,
                },
            )?
            .validate_for(&request)
            .is_ok())
        };
        let change = ask(AssistantContributionKind::Analysis, vec![digest])?;
        assert!(accepted(&change, 90, vec![item(b"route")], 0)?);
        assert!(!accepted(&change, 91, vec![item(b"route")], 0)?);
        assert!(!accepted(&change, 90, vec![], 0)?);
        assert!(!accepted(&change, 90, vec![item(b"other")], 0)?);
        assert!(!accepted(
            &change,
            90,
            vec![item(b"route"), item(b"other")],
            0
        )?);
        assert!(!accepted(&change, 90, vec![item(b"route")], 1)?);
        assert!(!accepted(&create()?, 90, vec![item(b"route")], 0)?);
        let archive = AssistantCooperationChange::ArchiveGroup {
            id: "travel".into(),
            expected: 1,
        };
        assert!(accepted(&archive, 90, vec![], 2)?);

        for artifacts in [vec![], vec![digest, ContentDigest::of(b"other")]] {
            let request = select(AssistantCooperationAction::Preview {
                change: ask(AssistantContributionKind::VerifyArtifact, artifacts)?,
            })?;
            assert!(request.validate().is_err());
        }
        for artifacts in [
            vec![digest, digest],
            (0..9u8).map(|index| ContentDigest::of(&[index])).collect(),
        ] {
            let request = select(AssistantCooperationAction::Preview {
                change: ask(AssistantContributionKind::Analysis, artifacts)?,
            })?;
            assert!(request.validate().is_err());
        }
        Ok(())
    }

    #[test]
    fn a_requested_kind_is_separate_from_the_change_kind() -> TestResult {
        let request = apply(ask(AssistantContributionKind::Analysis, vec![])?)?;
        request.validate()?;
        let wire = json!(request);
        let change = &wire["action"]["change"];
        assert_eq!(change["kind"], json!("request_contribution"));
        assert_eq!(change["contribution_kind"], json!("analysis"));
        let copy: AssistantCooperationRequest =
            serde_json::from_str(&serde_json::to_string(&request)?)?;
        assert!(copy == request);

        let mut missing = wire;
        missing
            .pointer_mut("/action/change")
            .and_then(|change| change.as_object_mut())
            .ok_or("change")?
            .remove("contribution_kind");
        assert!(serde_json::from_value::<AssistantCooperationRequest>(missing).is_err());
        Ok(())
    }

    #[test]
    fn contribution_states_are_reported_truthfully() -> TestResult {
        let request = apply(ask(AssistantContributionKind::Analysis, vec![])?)?;
        let saved = |request: &AssistantCooperationRequest, contribution| {
            result(
                request,
                AssistantCooperationResult::ContributionSaved {
                    contribution,
                    replay: false,
                },
            )
        };
        saved(&request, contribution("admitted")?)?.validate_for(&request)?;
        let mut unadmitted = contribution("admitted")?;
        unadmitted.work = None;
        assert!(saved(&request, unadmitted)?.validate_for(&request).is_err());
        let mut elsewhere = contribution("admitted")?;
        elsewhere.recipient = AssistantInstanceId::parse("three")?;
        assert!(saved(&request, elsewhere)?.validate_for(&request).is_err());

        let cancel = apply(AssistantCooperationChange::CancelContribution {
            id: "12".repeat(32),
            expected: 1,
        })?;
        for (state, accepted) in [
            ("cancelled", true),
            ("cancelled_before_start", true),
            ("outcome_unknown", true),
            ("completed", true),
            ("failed", true),
            ("running", false),
            ("admitted", false),
        ] {
            let mut row = contribution(state)?;
            row.revision = NonZeroU64::new(2).ok_or("revision")?;
            assert_eq!(
                saved(&cancel, row)?.validate_for(&cancel).is_ok(),
                accepted,
                "{state}"
            );
        }

        let request = select(AssistantCooperationAction::Contributions {
            group: Some("travel".into()),
            offset: 0,
        })?;
        let accepted = |rows| -> TestResult<bool> {
            Ok(result(
                &request,
                AssistantCooperationResult::Contributions {
                    rows,
                    next_offset: None,
                },
            )?
            .validate_for(&request)
            .is_ok())
        };
        assert!(accepted(vec![contribution("running")?])?);
        assert!(!accepted(vec![contribution("blocked")?])?);
        let mut blocked = contribution("blocked")?;
        blocked.blocked = Some(AssistantBlockedReason::DependencyOpen);
        assert!(accepted(vec![blocked])?);
        let mut early = contribution("running")?;
        early.result = Some(ContentDigest::of(b"result"));
        assert!(!accepted(vec![early])?);
        let mut finished = contribution("completed")?;
        finished.can_cancel = true;
        assert!(!accepted(vec![finished])?);
        let mut foreign = contribution("running")?;
        foreign.group = Some("other".into());
        assert!(!accepted(vec![foreign])?);
        assert!(!accepted(vec![
            contribution("running")?,
            contribution("running")?
        ])?);

        let request = select(AssistantCooperationAction::Receipt {
            contribution: "12".repeat(32),
        })?;
        for (state, valid) in [("completed", true), ("failed", false)] {
            let receipt = AssistantContributionReceipt {
                contribution: contribution(state)?,
                output: Some(AssistantContributionResult {
                    findings: vec!["The coast is faster".into()],
                    limitations: vec![],
                    open_questions: vec![],
                    checks: vec![AssistantContributionCheck {
                        criterion: "Names the faster route".into(),
                        outcome: AssistantCheckOutcome::Met,
                        note: None,
                    }],
                }),
                tokens: None,
                wall_secs: None,
            };
            assert!(json!(receipt).get("tokens").is_none());
            let answer = result(
                &request,
                AssistantCooperationResult::Receipt {
                    receipt: Box::new(receipt),
                },
            )?;
            assert_eq!(answer.validate_for(&request).is_ok(), valid);
        }
        Ok(())
    }

    #[test]
    fn only_sections_name_the_state_they_were_taken_from() -> TestResult {
        let request = select(AssistantCooperationAction::Contributions {
            group: None,
            offset: 0,
        })?;
        let mut row = contribution("running")?;
        row.updated_at = None;
        assert!(json!(row).get("updated_at").is_none());
        let section = result(
            &request,
            AssistantCooperationResult::Contributions {
                rows: vec![row],
                next_offset: None,
            },
        )?;
        section.validate_for(&request)?;
        let mut unbound = section.clone();
        unbound.snapshot = None;
        assert!(json!(unbound).get("snapshot").is_none());
        assert!(unbound.validate_for(&request).is_err());
        unbound.snapshot = Some("00".repeat(32).parse()?);
        assert!(unbound.validate_for(&request).is_err());

        let preview = select(AssistantCooperationAction::Preview { change: create()? })?;
        let review = result(
            &preview,
            AssistantCooperationResult::Review {
                review: "cd".repeat(32),
                review_until: at(90)?,
                shared: vec![],
                invalidated: 0,
            },
        )?;
        let apply = apply(create()?)?;
        let saved = result(
            &apply,
            AssistantCooperationResult::GroupSaved {
                group: group(1)?,
                replay: false,
            },
        )?;
        for (request, mut reply) in [(preview, review), (apply, saved)] {
            reply.validate_for(&request)?;
            reply.snapshot = section.snapshot;
            assert!(reply.validate_for(&request).is_err());
        }
        Ok(())
    }

    #[test]
    fn a_change_can_be_checked_without_a_request() -> TestResult {
        create()?.validate()?;
        let unknown = AssistantCooperationChange::ArchiveGroup {
            id: "travel".into(),
            expected: 0,
        };
        assert!(unknown.validate().is_err());
        Ok(())
    }

    #[test]
    fn a_grant_can_only_be_revoked() -> TestResult {
        let request = apply(AssistantCooperationChange::RevokeGrant {
            id: "ef".repeat(32),
            expected: 1,
        })?;
        let grant: AssistantCooperationGrant = serde_json::from_value(json!({
            "id":"ef".repeat(32),
            "revision":2,
            "team":"travel",
            "group":"travel",
            "issuer":"one",
            "recipient":"two",
            "kind":"verify_artifact",
            "project":"trip",
            "plan":"p-1",
            "plan_revision":0,
            "step":"routes",
            "max_bytes":4096,
            "expires_at":at(5000)?,
            "revoked":true,
            "can_revoke":false
        }))?;
        let accepted = |grant| -> TestResult<bool> {
            Ok(result(
                &request,
                AssistantCooperationResult::GrantRevoked {
                    grant,
                    replay: false,
                },
            )?
            .validate_for(&request)
            .is_ok())
        };
        assert!(accepted(grant.clone())?);
        for (field, value) in [
            ("revoked", json!(false)),
            ("can_revoke", json!(true)),
            ("group", json!("other")),
            ("recipient", json!("one")),
            ("revision", json!(3)),
            ("id", json!("12".repeat(32))),
        ] {
            let mut wrong = json!(grant);
            wrong[field] = value;
            assert!(!accepted(serde_json::from_value(wrong)?)?, "{field}");
        }
        let mut create = json!(request.action);
        create["change"]["kind"] = json!("create_grant");
        assert!(serde_json::from_value::<AssistantCooperationAction>(create).is_err());
        Ok(())
    }

    /// An open proposal with a grant, for the step `step-<index>`.
    fn proposal(index: usize) -> TestResult<AssistantStepProposal> {
        Ok(serde_json::from_value(json!({
            "group":"travel",
            "project":"trip",
            "plan":"p-1",
            "plan_revision":4,
            "step":format!("step-{index}"),
            "revision":2,
            "request_id":format!("proposal-{index}"),
            "participant":"two",
            "kind":"analysis",
            "spec":{
                "brief":"Compare both routes", "criteria":["Names the faster route"],
                "artifacts":[ContentDigest::of(b"route")],
                "max_tokens":100, "wall_secs":60, "deadline":at(5000)?
            },
            "grant":{"id":"ef".repeat(32),"revision":3},
            "blocked":"awaiting_approval",
            "stale":false
        }))?)
    }

    fn step_evidence(id: &str) -> TestResult<AssistantStepEvidence> {
        Ok(serde_json::from_value(json!({
            "group":"travel", "contribution":id.repeat(32), "work":"work:1", "project":"trip",
            "plan":"p-1", "plan_revision":4, "step":"routes",
            "result":ContentDigest::of(b"result"), "source":ContentDigest::of(b"source"),
            "linked":true, "stale":false
        }))?)
    }

    #[test]
    fn proposals_and_evidence_are_paged_sections_of_one_state() -> TestResult {
        let ask = |offset| {
            select(AssistantCooperationAction::Proposals {
                group: Some("travel".into()),
                offset,
            })
        };
        let page = |rows, next_offset| AssistantCooperationResult::Proposals { rows, next_offset };
        let rows = (0..ASSISTANT_PROPOSAL_PAGE)
            .map(proposal)
            .collect::<TestResult<Vec<_>>>()?;
        let request = ask(0)?;
        let answer = result(&request, page(rows.clone(), Some(4)))?;
        answer.validate_for(&request)?;
        let copy: AssistantCooperationReply =
            serde_json::from_str(&serde_json::to_string(&answer)?)?;
        assert!(copy == answer);
        let mut unbound = answer;
        unbound.snapshot = None;
        assert!(unbound.validate_for(&request).is_err());
        let accepted = |rows, next| -> TestResult<bool> {
            Ok(result(&request, page(rows, next))?
                .validate_for(&request)
                .is_ok())
        };
        assert!(!accepted(rows.clone(), Some(8))?);
        assert!(!accepted(rows[..3].to_vec(), Some(3))?);
        assert!(!accepted(vec![proposal(0)?, proposal(0)?], None)?);
        let mut more = rows;
        more.push(proposal(4)?);
        assert!(!accepted(more, None)?);
        let mut foreign = proposal(0)?;
        foreign.group = "other".into();
        assert!(!accepted(vec![foreign], None)?);
        let mut unbound = ask(4)?;
        unbound.validate()?;
        unbound.sharing_revision = None;
        assert!(unbound.validate().is_err());

        let request = select(AssistantCooperationAction::Evidence {
            group: None,
            offset: 0,
        })?;
        let accepted = |rows| -> TestResult<bool> {
            let section = AssistantCooperationResult::Evidence {
                rows,
                next_offset: None,
            };
            let answer = result(&request, section)?;
            let copy: AssistantCooperationReply =
                serde_json::from_str(&serde_json::to_string(&answer)?)?;
            Ok(copy == answer && answer.validate_for(&request).is_ok())
        };
        assert!(accepted(vec![step_evidence("12")?, step_evidence("34")?])?);
        assert!(!accepted(vec![step_evidence("12")?, step_evidence("12")?])?);
        let mut unknown = step_evidence("12")?;
        (unknown.linked, unknown.stale, unknown.source) = (None, None, None);
        let wire = json!(unknown);
        for field in ["linked", "stale", "source"] {
            assert!(wire.get(field).is_none());
        }
        assert!(accepted(vec![unknown])?);

        for (row, name) in [(json!(proposal(0)?), "proposal"), (wire, "evidence")] {
            let mut injected = row;
            injected["owner"] = json!("other");
            let refused = if name == "proposal" {
                serde_json::from_value::<AssistantStepProposal>(injected).is_err()
            } else {
                serde_json::from_value::<AssistantStepEvidence>(injected).is_err()
            };
            assert!(refused, "{name}");
        }
        Ok(())
    }

    #[test]
    fn only_an_open_proposal_names_what_blocks_it() -> TestResult {
        let valid = |change: fn(&mut AssistantStepProposal)| -> TestResult<bool> {
            let mut row = proposal(0)?;
            change(&mut row);
            Ok(row.valid())
        };
        assert!(valid(|_| {})?);
        assert!(valid(|row| {
            row.grant = None;
            row.blocked = Some(AssistantBlockedReason::GrantMissing);
        })?);
        assert!(valid(|row| (row.stale, row.blocked) = (Some(true), None))?);
        assert!(valid(|row| (row.stale, row.blocked) = (None, None))?);
        assert!(valid(|row| {
            row.contribution = Some("12".repeat(32));
            row.blocked = None;
        })?);
        let refused: [fn(&mut AssistantStepProposal); 8] = [
            |row| row.blocked = None,
            |row| row.stale = Some(true),
            |row| row.stale = None,
            |row| row.contribution = Some("12".repeat(32)),
            |row| row.grant = None,
            |row| row.kind = AssistantContributionKind::VerifyArtifact,
            |row| row.spec.brief.clear(),
            |row| row.step = "two words".into(),
        ];
        for change in refused {
            assert!(!valid(change)?);
        }
        Ok(())
    }

    #[test]
    fn a_proposal_is_approved_by_the_ordinary_request() -> TestResult {
        let row = proposal(7)?;
        let change = row.approval().ok_or("approval")?;
        change.validate()?;
        let expected = AssistantCooperationChange::RequestContribution {
            request_id: "proposal-7".into(),
            group: "travel".into(),
            grant: "ef".repeat(32),
            grant_revision: NonZeroU64::new(3).ok_or("revision")?,
            recipient: AssistantInstanceId::parse("two")?,
            kind: AssistantContributionKind::Analysis,
            spec: Box::new(row.spec.clone()),
        };
        assert!(change == expected);
        let mut ungranted = row;
        ungranted.grant = None;
        assert!(ungranted.approval().is_none());
        Ok(())
    }

    #[test]
    fn plan_changes_answer_for_their_group_and_revision() -> TestResult {
        let propose = |group: &str, plan_revision| AssistantCooperationChange::ProposeSteps {
            group: group.into(),
            plan_revision,
        };
        let link = |group: &str, plan_revision| AssistantCooperationChange::LinkEvidence {
            group: group.into(),
            plan_revision,
        };
        for change in [
            propose("travel", 0),
            propose("two words", 4),
            link("travel", u64::MAX),
        ] {
            assert!(change.validate().is_err());
        }
        let proposed =
            |group: &str, plan_revision, proposals| AssistantCooperationResult::StepsProposed {
                group: group.into(),
                plan_revision,
                proposals,
            };
        let linked =
            |group: &str, plan_revision, linked| AssistantCooperationResult::EvidenceLinked {
                group: group.into(),
                plan_revision,
                linked,
            };
        for (change, answer, accepted) in [
            (propose("travel", 4), proposed("travel", 4, 2), true),
            (propose("travel", 4), proposed("other", 4, 2), false),
            (propose("travel", 4), proposed("travel", 5, 2), false),
            (propose("travel", 4), proposed("travel", 4, 0), false),
            (propose("travel", 4), proposed("travel", 4, 257), false),
            (propose("travel", 4), linked("travel", 5, 1), false),
            (link("travel", 4), linked("travel", 6, 2), true),
            (link("travel", 4), linked("other", 6, 2), false),
            (link("travel", 4), linked("travel", 4, 2), false),
            (link("travel", 4), linked("travel", 6, 0), false),
            (link("travel", 4), proposed("travel", 4, 2), false),
        ] {
            let request = apply(change)?;
            let mut reply = result(&request, answer)?;
            assert_eq!(reply.validate_for(&request).is_ok(), accepted);
            let copy: AssistantCooperationReply =
                serde_json::from_str(&serde_json::to_string(&reply)?)?;
            assert!(copy == reply);
            // Neither write is answered after its review has ended.
            reply.checked_at = at(500)?;
            reply.expires_at = at(590)?;
            assert!(reply.validate_for(&request).is_err());
        }
        Ok(())
    }
}
