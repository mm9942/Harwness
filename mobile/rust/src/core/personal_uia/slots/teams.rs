//! Teams that work with the assistant. One page is one host read, and rows of
//! two pages are never joined. The app names rows by position on one page. It
//! never supplies a stored id, a revision or a review token. A draft may
//! outlive its page, because the host compares every revision again. Only a
//! host preview makes one change confirmable, and it is sent once.

use super::super::MobilePersonalUiaSettingsStatus as Status;
use super::MobilePersonalUiaVisit;
use std::sync::Arc;

#[cfg(feature = "onion")]
use {
    super::super::{PersonalUiaReader, valid_interval},
    harw_protocol::uia::{
        ASSISTANT_COOPERATION_ROWS, AssistantBlockedReason, AssistantCapability,
        AssistantCheckOutcome, AssistantContribution, AssistantContributionKind,
        AssistantContributionReceipt, AssistantContributionSpec, AssistantContributionState,
        AssistantCooperationAction, AssistantCooperationChange, AssistantCooperationGrant,
        AssistantCooperationReply, AssistantCooperationRequest, AssistantCooperationResult,
        AssistantGroup, AssistantGroupBudget, AssistantGroupContent, AssistantGroupGoal,
        AssistantGroupMember, AssistantGroupRole, AssistantInstanceId, AssistantPermissionsRequest,
        AssistantStepEvidence, AssistantStepProposal,
    },
    harw_types::{ContentDigest, WorkId},
    jiff::Timestamp,
    serde::Serialize,
    std::{
        num::{NonZeroU32, NonZeroU64},
        sync::{Mutex, Weak},
        time::{Duration, Instant},
    },
};

/// Longest display of one answer without a new read.
#[cfg(feature = "onion")]
const LEASE_MILLIS: u64 = 90_000;

/// Always false. The entry is a button in the owner reviews, which has to
/// explain a missing function, so the conversation never lists it.
pub(super) fn available(_: &MobilePersonalUiaVisit) -> bool {
    false
}

/// Intended work. It gives no right.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileTeamRole {
    Contributor,
    Reviewer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileContributionKind {
    VerifyArtifact,
    Analysis,
    Review,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileContributionState {
    Blocked,
    Admitted,
    Running,
    /// Work may have happened. It is never sent again.
    OutcomeUnknown,
    Completed,
    Failed,
    Cancelled,
    CancelledBeforeStart,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileBlockedReason {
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileCheckOutcome {
    Met,
    NotMet,
    Unresolved,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileTeamMember {
    pub instance: String,
    pub role: MobileTeamRole,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileTeamGoal {
    Text {
        text: String,
    },
    Plan {
        project: String,
        plan: String,
        revision: u64,
    },
}

/// Local entries for a new or changed team.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileTeamDraft {
    pub name: String,
    pub members: Vec<MobileTeamMember>,
    pub coordinator: String,
    pub goal: MobileTeamGoal,
    pub max_tokens: u64,
    pub wall_secs: u32,
    /// None keeps the stored deadline and is refused for a new team.
    #[uniffi(default = None)]
    pub lifetime_secs: Option<u32>,
}

/// Local entries for one contribution.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileContributionDraft {
    pub brief: String,
    pub criteria: Vec<String>,
    pub dependencies: Vec<String>,
    /// Digests typed by the owner. The listed grant does not name them.
    pub artifacts: Vec<String>,
    pub max_tokens: u64,
    pub wall_secs: u32,
    /// None is as long as the grant.
    #[uniffi(default = None)]
    pub lifetime_secs: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileTeamContent {
    pub name: String,
    pub members: Vec<MobileTeamMember>,
    pub coordinator: String,
    pub goal: MobileTeamGoal,
    pub max_tokens: u64,
    pub wall_secs: u32,
    pub deadline: String,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileTeam {
    pub id: String,
    pub revision: u64,
    pub archived: bool,
    pub content: MobileTeamContent,
    /// None is unknown, which is distinct from zero.
    pub used_tokens: Option<u64>,
    pub used_wall_secs: Option<u64>,
    pub editable: bool,
    /// The selected assistant coordinates this team and its goal is a plan.
    pub plannable: bool,
}

/// One step of an exact plan revision.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileTeamStep {
    pub project: String,
    pub plan: String,
    pub plan_revision: u64,
    pub step: String,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileTeamGrant {
    pub team: String,
    pub issuer: String,
    pub recipient: String,
    pub kind: MobileContributionKind,
    pub step: MobileTeamStep,
    /// None is not stated, which is distinct from zero.
    pub max_bytes: Option<u64>,
    pub max_tokens: Option<u64>,
    pub wall_secs: Option<u64>,
    pub expires_at: String,
    pub revoked: bool,
    pub revocable: bool,
    /// The selected assistant can use this grant for a contribution.
    pub requestable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileContribution {
    pub team: Option<String>,
    pub issuer: String,
    pub recipient: String,
    pub kind: MobileContributionKind,
    pub step: Option<String>,
    pub state: MobileContributionState,
    pub blocked: Option<MobileBlockedReason>,
    /// None if nobody compared it with the plan.
    pub stale: Option<bool>,
    pub updated_at: Option<String>,
    pub cancellable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileContributionSpec {
    pub brief: String,
    pub criteria: Vec<String>,
    pub dependencies: Vec<String>,
    pub max_tokens: u64,
    pub wall_secs: u32,
    pub deadline: String,
}

/// A suggested plan step. It grants and starts nothing.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileTeamProposal {
    pub team: String,
    pub recipient: String,
    pub kind: MobileContributionKind,
    pub step: MobileTeamStep,
    pub spec: MobileContributionSpec,
    /// An existing grant covers the step.
    pub granted: bool,
    /// The step was approved already.
    pub used: bool,
    pub blocked: Option<MobileBlockedReason>,
    pub stale: Option<bool>,
    pub approvable: bool,
}

/// A finished contribution next to its plan step. It completes no step.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileTeamEvidence {
    pub team: Option<String>,
    pub work: String,
    pub step: MobileTeamStep,
    pub result: String,
    /// None if the plan could not be read.
    pub linked: Option<bool>,
    pub stale: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileContributionCheck {
    pub criterion: String,
    pub outcome: MobileCheckOutcome,
    pub note: Option<String>,
}

/// Unverified text of another assistant.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileContributionOutput {
    pub findings: Vec<String>,
    pub limitations: Vec<String>,
    pub open_questions: Vec<String>,
    pub checks: Vec<MobileContributionCheck>,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileContributionReceipt {
    pub contribution: MobileContribution,
    /// None is no text to show, which is not an empty result.
    pub output: Option<MobileContributionOutput>,
    pub tokens: Option<u64>,
    pub wall_secs: Option<u64>,
}

/// Content that would become readable for the recipient.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileTeamSharedItem {
    pub digest: String,
    /// None is an unknown size.
    pub bytes: Option<u32>,
}

/// Every position refers to the page of the passed review.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileTeamsCommand {
    /// These five start without a review.
    Teams {
        archived: bool,
    },
    Grants,
    Contributions,
    Proposals,
    Evidence,
    /// The same sections for one shown team.
    TeamGrants {
        index: u32,
    },
    TeamContributions {
        index: u32,
    },
    TeamProposals {
        index: u32,
    },
    TeamEvidence {
        index: u32,
    },
    Next,
    Receipt {
        index: u32,
    },
    PreviewCreate {
        /// None derives one from the content.
        id: Option<String>,
        draft: MobileTeamDraft,
    },
    PreviewUpdate {
        index: u32,
        draft: MobileTeamDraft,
    },
    PreviewReassign {
        index: u32,
        coordinator: String,
    },
    PreviewArchive {
        index: u32,
    },
    PreviewPropose {
        index: u32,
    },
    PreviewLink {
        index: u32,
    },
    PreviewRevoke {
        index: u32,
    },
    PreviewRequest {
        index: u32,
        draft: MobileContributionDraft,
    },
    PreviewApprove {
        index: u32,
    },
    PreviewCancel {
        index: u32,
    },
    /// Sends exactly the previewed change once.
    Confirm,
}

/// Exactly what the host has reviewed.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileTeamsChange {
    Create {
        id: String,
        content: MobileTeamContent,
    },
    Update {
        id: String,
        revision: u64,
        content: MobileTeamContent,
    },
    Reassign {
        id: String,
        revision: u64,
        coordinator: String,
    },
    Archive {
        id: String,
        revision: u64,
    },
    Propose {
        id: String,
        plan_revision: u64,
    },
    Link {
        id: String,
        plan_revision: u64,
    },
    Revoke {
        grant: MobileTeamGrant,
        revision: u64,
    },
    Request {
        id: String,
        recipient: String,
        kind: MobileContributionKind,
        grant_revision: u64,
        spec: MobileContributionSpec,
    },
    Cancel {
        contribution: MobileContribution,
        revision: u64,
    },
}

/// Facts of one listed page.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileTeamsSection {
    /// The one listed team. None lists all of them.
    pub team: Option<String>,
    /// False if this device may only view.
    pub writable: bool,
    pub more: bool,
    /// The list ended at its limit, so older rows may be missing.
    pub limited: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileTeamsResult {
    Teams {
        rows: Vec<MobileTeam>,
        section: MobileTeamsSection,
    },
    Grants {
        rows: Vec<MobileTeamGrant>,
        section: MobileTeamsSection,
    },
    Contributions {
        rows: Vec<MobileContribution>,
        section: MobileTeamsSection,
    },
    Proposals {
        rows: Vec<MobileTeamProposal>,
        section: MobileTeamsSection,
    },
    Evidence {
        rows: Vec<MobileTeamEvidence>,
        section: MobileTeamsSection,
    },
    /// The contribution is row 0 of this page.
    Receipt {
        receipt: MobileContributionReceipt,
    },
    Review {
        change: MobileTeamsChange,
        shared: Vec<MobileTeamSharedItem>,
        /// Open proposals that this change makes void.
        invalidated: u16,
        review_until: String,
    },
    TeamSaved {
        team: MobileTeam,
        /// The same change had already been stored.
        replay: bool,
    },
    GrantRevoked {
        replay: bool,
    },
    ContributionSaved {
        contribution: MobileContribution,
        replay: bool,
    },
    StepsProposed {
        count: u16,
    },
    EvidenceLinked {
        count: u16,
        plan_revision: u64,
    },
    Conflict {
        /// None if the entry no longer exists.
        current_revision: Option<u64>,
    },
    Protected,
    /// The entries do not fit the rows. Nothing was sent.
    Invalid,
    /// The owner has not released this access for this device.
    NotReleased,
}

/// Single-use permission for the next step on one page.
#[derive(uniffi::Object)]
pub struct MobileTeamsReview {
    #[cfg(feature = "onion")]
    reader: Weak<PersonalUiaReader>,
    #[cfg(feature = "onion")]
    page: Mutex<Option<Authority>>,
}

#[derive(uniffi::Record)]
pub struct MobileTeamsPage {
    pub status: Status,
    pub valid_for_millis: u64,
    pub result: Option<MobileTeamsResult>,
    /// The next step on this page. Absent if nothing can follow.
    pub review: Option<Arc<MobileTeamsReview>>,
    /// Only with a preview: the rows before it, for a changed draft.
    #[uniffi(default = None)]
    pub back: Option<Arc<MobileTeamsReview>>,
    /// The selected assistant, to compare it with members.
    #[uniffi(default = None)]
    pub instance: Option<String>,
}

#[uniffi::export]
impl MobilePersonalUiaVisit {
    /// Only the first page of a section starts without a review. Any other
    /// command consumes the review of the page before, even if it fails. If
    /// nothing was decided, the answer returns the same rows for a new try.
    pub async fn teams(
        &self,
        command: MobileTeamsCommand,
        reviewed: Option<Arc<MobileTeamsReview>>,
    ) -> MobileTeamsPage {
        #[cfg(feature = "onion")]
        let status = match self.review_teams(command, reviewed).await {
            Ok(page) => return page,
            Err(status) => status,
        };
        #[cfg(not(feature = "onion"))]
        let status = {
            let _ = (command, reviewed);
            Status::Unsupported
        };
        MobileTeamsPage {
            status,
            valid_for_millis: 0,
            result: None,
            review: None,
            back: None,
            instance: None,
        }
    }
}

#[cfg(feature = "onion")]
struct Authority {
    grant: NonZeroU64,
    sharing: NonZeroU64,
    /// Only a confirmation ends here. Rows are compared by the host.
    until: Instant,
    state: Bound,
}

#[cfg(feature = "onion")]
enum Bound {
    Rows(Arc<Shown>),
    Reviewed(Box<Reviewed>),
}

#[cfg(feature = "onion")]
struct Shown {
    own: AssistantInstanceId,
    writable: bool,
    checked: Timestamp,
    rows: Rows,
    next: Option<AssistantCooperationAction>,
}

#[cfg(feature = "onion")]
enum Rows {
    Groups(Vec<AssistantGroup>),
    Grants(Vec<AssistantCooperationGrant>),
    Contributions(Vec<AssistantContribution>),
    Proposals(Vec<AssistantStepProposal>),
    Evidence(Vec<AssistantStepEvidence>),
}

#[cfg(feature = "onion")]
struct Reviewed {
    change: AssistantCooperationChange,
    review: String,
    review_until: Timestamp,
}

/// A previewed change with its display.
#[cfg(feature = "onion")]
type Preview = (AssistantCooperationChange, MobileTeamsChange);

/// The next host action of a page.
#[cfg(feature = "onion")]
struct Step {
    action: AssistantCooperationAction,
    preview: Option<Preview>,
}

#[cfg(feature = "onion")]
fn first(command: &MobileTeamsCommand) -> Option<AssistantCooperationAction> {
    let (group, offset) = (None, 0);
    Some(match command {
        MobileTeamsCommand::Teams { archived } => AssistantCooperationAction::Groups {
            archived: *archived,
            offset,
        },
        MobileTeamsCommand::Grants => AssistantCooperationAction::Grants { group, offset },
        MobileTeamsCommand::Contributions => {
            AssistantCooperationAction::Contributions { group, offset }
        }
        MobileTeamsCommand::Proposals => AssistantCooperationAction::Proposals { group, offset },
        MobileTeamsCommand::Evidence => AssistantCooperationAction::Evidence { group, offset },
        _ => return None,
    })
}

/// The offset and team of a listing, and the same listing from another row on.
#[cfg(feature = "onion")]
fn listing(
    action: &AssistantCooperationAction,
    next: Option<u16>,
) -> Option<(u16, Option<String>, Option<AssistantCooperationAction>)> {
    use AssistantCooperationAction as Action;
    Some(match action {
        Action::Groups { archived, offset } => (
            *offset,
            None,
            next.map(|offset| Action::Groups {
                archived: *archived,
                offset,
            }),
        ),
        Action::Grants { group, offset } => {
            let same = group.clone();
            let next = next.map(|offset| Action::Grants {
                group: same,
                offset,
            });
            (*offset, group.clone(), next)
        }
        Action::Contributions { group, offset } => {
            let same = group.clone();
            let next = next.map(|offset| Action::Contributions {
                group: same,
                offset,
            });
            (*offset, group.clone(), next)
        }
        Action::Proposals { group, offset } => {
            let same = group.clone();
            let next = next.map(|offset| Action::Proposals {
                group: same,
                offset,
            });
            (*offset, group.clone(), next)
        }
        Action::Evidence { group, offset } => {
            let same = group.clone();
            let next = next.map(|offset| Action::Evidence {
                group: same,
                offset,
            });
            (*offset, group.clone(), next)
        }
        Action::Receipt { .. } | Action::Preview { .. } | Action::Apply { .. } => return None,
    })
}

/// Whole seconds after the host's own check, never by the local clock.
#[cfg(feature = "onion")]
fn end(checked: Timestamp, lifetime_secs: u32) -> Result<Timestamp, Status> {
    if lifetime_secs == 0 {
        return Err(Status::Denied);
    }
    checked
        .as_second()
        .checked_add(i64::from(lifetime_secs))
        .and_then(|second| Timestamp::from_second(second).ok())
        .ok_or(Status::Denied)
}

/// The same content always has the same name, so the host recognizes a
/// repeated request.
#[cfg(feature = "onion")]
fn named(content: &impl Serialize) -> Result<String, Status> {
    let bytes = serde_json::to_vec(content).map_err(|_| Status::Denied)?;
    Ok(blake3::hash(&bytes).to_hex().to_string())
}

#[cfg(feature = "onion")]
fn instance(id: &str) -> Result<AssistantInstanceId, Status> {
    AssistantInstanceId::parse(id).map_err(|_| Status::Denied)
}

#[cfg(feature = "onion")]
fn budget(max_tokens: u64, wall_secs: u32) -> Result<AssistantGroupBudget, Status> {
    Ok(AssistantGroupBudget {
        max_tokens: NonZeroU64::new(max_tokens).ok_or(Status::Denied)?,
        wall_secs: NonZeroU32::new(wall_secs).ok_or(Status::Denied)?,
    })
}

#[cfg(feature = "onion")]
fn at<T>(rows: &[T], index: u32) -> Result<&T, Status> {
    usize::try_from(index)
        .ok()
        .and_then(|index| rows.get(index))
        .ok_or(Status::RefreshRequired)
}

#[cfg(feature = "onion")]
impl MobileTeamDraft {
    fn content(
        self,
        checked: Timestamp,
        stored: Option<Timestamp>,
    ) -> Result<AssistantGroupContent, Status> {
        Ok(AssistantGroupContent {
            members: self
                .members
                .iter()
                .map(|member| {
                    Ok(AssistantGroupMember {
                        instance: instance(&member.instance)?,
                        role: member.role.into(),
                    })
                })
                .collect::<Result<_, Status>>()?,
            coordinator: instance(&self.coordinator)?,
            budget: budget(self.max_tokens, self.wall_secs)?,
            deadline: match self.lifetime_secs {
                Some(lifetime) => end(checked, lifetime)?,
                None => stored.ok_or(Status::Denied)?,
            },
            name: self.name,
            goal: match self.goal {
                MobileTeamGoal::Text { text } => AssistantGroupGoal::Text { text },
                MobileTeamGoal::Plan {
                    project,
                    plan,
                    revision,
                } => AssistantGroupGoal::Plan {
                    project,
                    plan,
                    revision,
                },
            },
        })
    }
}

#[cfg(feature = "onion")]
impl Shown {
    fn group(&self, index: u32) -> Result<&AssistantGroup, Status> {
        match &self.rows {
            Rows::Groups(rows) => at(rows, index),
            _ => Err(Status::RefreshRequired),
        }
    }

    fn active(&self, index: u32) -> Result<&AssistantGroup, Status> {
        self.group(index).and_then(|row| {
            if row.archived {
                Err(Status::Denied)
            } else {
                Ok(row)
            }
        })
    }

    /// Plan steps belong to the assistant that coordinates the team.
    fn plan(&self, row: &AssistantGroup) -> Option<u64> {
        match row.content.goal {
            AssistantGroupGoal::Plan { revision, .. }
                if self.writable
                    && !row.archived
                    && revision > 0
                    && row.content.coordinator == self.own =>
            {
                Some(revision)
            }
            _ => None,
        }
    }

    /// Only the issuer itself can use a live grant of an existing team.
    fn requestable(&self, row: &AssistantCooperationGrant) -> bool {
        self.writable
            && row.group.is_some()
            && !row.revoked
            && row.kind != AssistantContributionKind::VerifyArtifact
            && row.issuer == self.own
    }

    /// The host still checks the coordinating assistant and the whole grant.
    fn approvable(&self, row: &AssistantStepProposal) -> bool {
        self.writable
            && row.contribution.is_none()
            && row.grant.is_some()
            && row.blocked == Some(AssistantBlockedReason::AwaitingApproval)
    }

    fn step(&self, command: MobileTeamsCommand) -> Result<Step, Status> {
        use AssistantCooperationAction as Action;
        let offset = 0;
        let team = |index| self.group(index).map(|row| Some(row.id.clone()));
        let action = match command {
            MobileTeamsCommand::TeamGrants { index } => Action::Grants {
                group: team(index)?,
                offset,
            },
            MobileTeamsCommand::TeamContributions { index } => Action::Contributions {
                group: team(index)?,
                offset,
            },
            MobileTeamsCommand::TeamProposals { index } => Action::Proposals {
                group: team(index)?,
                offset,
            },
            MobileTeamsCommand::TeamEvidence { index } => Action::Evidence {
                group: team(index)?,
                offset,
            },
            MobileTeamsCommand::Next => self.next.clone().ok_or(Status::RefreshRequired)?,
            MobileTeamsCommand::Receipt { index } => Action::Receipt {
                contribution: match &self.rows {
                    Rows::Contributions(rows) => at(rows, index)?.id.clone(),
                    Rows::Evidence(rows) => at(rows, index)?.contribution.clone(),
                    _ => return Err(Status::RefreshRequired),
                },
            },
            command => {
                let change = self.change(command)?;
                change.validate().map_err(|_| Status::Denied)?;
                let shown = self.display(&change)?;
                return Ok(Step {
                    action: Action::Preview {
                        change: change.clone(),
                    },
                    preview: Some((change, shown)),
                });
            }
        };
        Ok(Step {
            action,
            preview: None,
        })
    }

    /// The exact host change for a shown row. Its revision comes from the row,
    /// so the host notices every change since then.
    fn change(&self, command: MobileTeamsCommand) -> Result<AssistantCooperationChange, Status> {
        use AssistantCooperationChange as Change;
        if !self.writable {
            return Err(Status::Denied);
        }
        Ok(match command {
            MobileTeamsCommand::PreviewCreate { id, draft } => {
                let content = draft.content(self.checked, None)?;
                Change::CreateGroup {
                    id: match id {
                        Some(id) => id,
                        None => {
                            let name = named(&("mobile/teams/group/v1", &content))?;
                            format!("team-{}", &name[..32])
                        }
                    },
                    content: Box::new(content),
                }
            }
            MobileTeamsCommand::PreviewUpdate { index, draft } => {
                let row = self.active(index)?;
                let content = draft.content(self.checked, Some(row.content.deadline))?;
                // Moving the coordination is a separate change.
                if content.coordinator != row.content.coordinator {
                    return Err(Status::Denied);
                }
                Change::UpdateGroup {
                    id: row.id.clone(),
                    expected: row.revision.get(),
                    content: Box::new(content),
                }
            }
            MobileTeamsCommand::PreviewReassign { index, coordinator } => {
                let row = self.active(index)?;
                let coordinator = instance(&coordinator)?;
                let members = &row.content.members;
                if coordinator == row.content.coordinator
                    || !members.iter().any(|member| member.instance == coordinator)
                {
                    return Err(Status::Denied);
                }
                Change::ReassignCoordinator {
                    id: row.id.clone(),
                    expected: row.revision.get(),
                    coordinator,
                }
            }
            MobileTeamsCommand::PreviewArchive { index } => {
                let row = self.active(index)?;
                Change::ArchiveGroup {
                    id: row.id.clone(),
                    expected: row.revision.get(),
                }
            }
            MobileTeamsCommand::PreviewPropose { index } => {
                let row = self.active(index)?;
                Change::ProposeSteps {
                    group: row.id.clone(),
                    plan_revision: self.plan(row).ok_or(Status::Denied)?,
                }
            }
            MobileTeamsCommand::PreviewLink { index } => {
                let row = self.active(index)?;
                Change::LinkEvidence {
                    group: row.id.clone(),
                    plan_revision: self.plan(row).ok_or(Status::Denied)?,
                }
            }
            MobileTeamsCommand::PreviewRevoke { index } => {
                let Rows::Grants(rows) = &self.rows else {
                    return Err(Status::RefreshRequired);
                };
                let row = at(rows, index)?;
                if !row.can_revoke {
                    return Err(Status::Denied);
                }
                Change::RevokeGrant {
                    id: row.id.clone(),
                    expected: row.revision.get(),
                }
            }
            MobileTeamsCommand::PreviewCancel { index } => {
                let Rows::Contributions(rows) = &self.rows else {
                    return Err(Status::RefreshRequired);
                };
                let row = at(rows, index)?;
                if !row.can_cancel {
                    return Err(Status::Denied);
                }
                Change::CancelContribution {
                    id: row.id.clone(),
                    expected: row.revision.get(),
                }
            }
            MobileTeamsCommand::PreviewApprove { index } => {
                let Rows::Proposals(rows) = &self.rows else {
                    return Err(Status::RefreshRequired);
                };
                let row = at(rows, index)?;
                if !self.approvable(row) {
                    return Err(Status::Denied);
                }
                row.approval().ok_or(Status::Denied)?
            }
            MobileTeamsCommand::PreviewRequest { index, draft } => {
                let Rows::Grants(rows) = &self.rows else {
                    return Err(Status::RefreshRequired);
                };
                self.request(at(rows, index)?, draft)?
            }
            MobileTeamsCommand::Teams { .. }
            | MobileTeamsCommand::Grants
            | MobileTeamsCommand::Contributions
            | MobileTeamsCommand::Proposals
            | MobileTeamsCommand::Evidence
            | MobileTeamsCommand::TeamGrants { .. }
            | MobileTeamsCommand::TeamContributions { .. }
            | MobileTeamsCommand::TeamProposals { .. }
            | MobileTeamsCommand::TeamEvidence { .. }
            | MobileTeamsCommand::Next
            | MobileTeamsCommand::Receipt { .. }
            | MobileTeamsCommand::Confirm => return Err(Status::RefreshRequired),
        })
    }

    fn request(
        &self,
        row: &AssistantCooperationGrant,
        draft: MobileContributionDraft,
    ) -> Result<AssistantCooperationChange, Status> {
        let over = |limit: Option<u64>, asked: u64| limit.is_some_and(|most| asked > most);
        if !self.requestable(row)
            || over(row.max_tokens, draft.max_tokens)
            || over(row.wall_secs, u64::from(draft.wall_secs))
        {
            return Err(Status::Denied);
        }
        let limit = budget(draft.max_tokens, draft.wall_secs)?;
        let spec = AssistantContributionSpec {
            brief: draft.brief,
            criteria: draft.criteria,
            dependencies: draft
                .dependencies
                .into_iter()
                .map(WorkId::try_from_str)
                .collect::<Result<_, _>>()
                .map_err(|_| Status::Denied)?,
            artifacts: draft
                .artifacts
                .iter()
                .map(|digest| digest.parse::<ContentDigest>())
                .collect::<Result<_, _>>()
                .map_err(|_| Status::Denied)?,
            max_tokens: limit.max_tokens,
            wall_secs: limit.wall_secs,
            // A request never outlives its grant.
            deadline: match draft.lifetime_secs {
                Some(lifetime) => end(self.checked, lifetime)?.min(row.expires_at),
                None => row.expires_at,
            },
        };
        Ok(AssistantCooperationChange::RequestContribution {
            request_id: named(&("mobile/teams/request/v1", &row.id, row.revision, &spec))?,
            group: row.group.clone().ok_or(Status::Denied)?,
            grant: row.id.clone(),
            grant_revision: row.revision,
            recipient: row.recipient.clone(),
            kind: row.kind,
            spec: Box::new(spec),
        })
    }

    fn display(&self, change: &AssistantCooperationChange) -> Result<MobileTeamsChange, Status> {
        use AssistantCooperationChange as Change;
        Ok(match change {
            Change::CreateGroup { id, content } => MobileTeamsChange::Create {
                id: id.clone(),
                content: (&**content).into(),
            },
            Change::UpdateGroup {
                id,
                expected,
                content,
            } => MobileTeamsChange::Update {
                id: id.clone(),
                revision: *expected,
                content: (&**content).into(),
            },
            Change::ReassignCoordinator {
                id,
                expected,
                coordinator,
            } => MobileTeamsChange::Reassign {
                id: id.clone(),
                revision: *expected,
                coordinator: coordinator.as_str().to_owned(),
            },
            Change::ArchiveGroup { id, expected } => MobileTeamsChange::Archive {
                id: id.clone(),
                revision: *expected,
            },
            Change::ProposeSteps {
                group,
                plan_revision,
            } => MobileTeamsChange::Propose {
                id: group.clone(),
                plan_revision: *plan_revision,
            },
            Change::LinkEvidence {
                group,
                plan_revision,
            } => MobileTeamsChange::Link {
                id: group.clone(),
                plan_revision: *plan_revision,
            },
            Change::RevokeGrant { id, expected } => {
                let Rows::Grants(rows) = &self.rows else {
                    return Err(Status::RefreshRequired);
                };
                let row = rows.iter().find(|row| row.id == *id);
                MobileTeamsChange::Revoke {
                    grant: self.grant(row.ok_or(Status::RefreshRequired)?),
                    revision: *expected,
                }
            }
            Change::CancelContribution { id, expected } => {
                let Rows::Contributions(rows) = &self.rows else {
                    return Err(Status::RefreshRequired);
                };
                let row = rows.iter().find(|row| row.id == *id);
                MobileTeamsChange::Cancel {
                    contribution: row.ok_or(Status::RefreshRequired)?.into(),
                    revision: *expected,
                }
            }
            Change::RequestContribution {
                group,
                grant_revision,
                recipient,
                kind,
                spec,
                ..
            } => MobileTeamsChange::Request {
                id: group.clone(),
                recipient: recipient.as_str().to_owned(),
                kind: (*kind).into(),
                grant_revision: grant_revision.get(),
                spec: (&**spec).into(),
            },
        })
    }

    fn team(&self, row: &AssistantGroup) -> MobileTeam {
        MobileTeam {
            id: row.id.clone(),
            revision: row.revision.get(),
            archived: row.archived,
            content: (&row.content).into(),
            used_tokens: row.used_tokens,
            used_wall_secs: row.used_wall_secs,
            editable: self.writable && !row.archived,
            plannable: self.plan(row).is_some(),
        }
    }

    fn grant(&self, row: &AssistantCooperationGrant) -> MobileTeamGrant {
        MobileTeamGrant {
            team: row.team.clone(),
            issuer: row.issuer.as_str().to_owned(),
            recipient: row.recipient.as_str().to_owned(),
            kind: row.kind.into(),
            step: MobileTeamStep {
                project: row.project.clone(),
                plan: row.plan.clone(),
                plan_revision: row.plan_revision,
                step: row.step.clone(),
            },
            max_bytes: row.max_bytes,
            max_tokens: row.max_tokens,
            wall_secs: row.wall_secs,
            expires_at: row.expires_at.to_string(),
            revoked: row.revoked,
            revocable: row.can_revoke,
            requestable: self.requestable(row),
        }
    }

    fn proposal(&self, row: &AssistantStepProposal) -> MobileTeamProposal {
        MobileTeamProposal {
            team: row.group.clone(),
            recipient: row.participant.as_str().to_owned(),
            kind: row.kind.into(),
            step: MobileTeamStep {
                project: row.project.clone(),
                plan: row.plan.clone(),
                plan_revision: row.plan_revision,
                step: row.step.clone(),
            },
            spec: (&row.spec).into(),
            granted: row.grant.is_some(),
            used: row.contribution.is_some(),
            blocked: row.blocked.map(Into::into),
            stale: row.stale,
            approvable: self.approvable(row),
        }
    }

    fn listed(&self, section: MobileTeamsSection) -> MobileTeamsResult {
        match &self.rows {
            Rows::Groups(rows) => MobileTeamsResult::Teams {
                rows: rows.iter().map(|row| self.team(row)).collect(),
                section,
            },
            Rows::Grants(rows) => MobileTeamsResult::Grants {
                rows: rows.iter().map(|row| self.grant(row)).collect(),
                section,
            },
            Rows::Contributions(rows) => MobileTeamsResult::Contributions {
                rows: rows.iter().map(Into::into).collect(),
                section,
            },
            Rows::Proposals(rows) => MobileTeamsResult::Proposals {
                rows: rows.iter().map(|row| self.proposal(row)).collect(),
                section,
            },
            Rows::Evidence(rows) => MobileTeamsResult::Evidence {
                rows: rows.iter().map(Into::into).collect(),
                section,
            },
        }
    }
}

#[cfg(feature = "onion")]
impl Rows {
    fn len(&self) -> usize {
        match self {
            Self::Groups(rows) => rows.len(),
            Self::Grants(rows) => rows.len(),
            Self::Contributions(rows) => rows.len(),
            Self::Proposals(rows) => rows.len(),
            Self::Evidence(rows) => rows.len(),
        }
    }
}

/// Everything that one answer makes possible.
#[cfg(feature = "onion")]
struct Projected {
    result: MobileTeamsResult,
    next: Option<Bound>,
    back: Option<Bound>,
    expires: Timestamp,
}

/// `before` are the rows that a preview was made on.
#[cfg(feature = "onion")]
fn project(
    reply: AssistantCooperationReply,
    own: AssistantInstanceId,
    action: &AssistantCooperationAction,
    preview: Option<Preview>,
    before: Option<Arc<Shown>>,
) -> Result<Projected, Status> {
    use AssistantCooperationResult as Outcome;
    let expires = reply.expires_at;
    let answer = |result| Projected {
        result,
        next: None,
        back: None,
        expires,
    };
    let mut shown = Shown {
        own,
        writable: reply.writable,
        checked: reply.checked_at,
        rows: Rows::Groups(Vec::new()),
        next: None,
    };
    let (rows, next) = match reply.result {
        Outcome::Groups { rows, next_offset } => (Rows::Groups(rows), next_offset),
        Outcome::Grants { rows, next_offset } => (Rows::Grants(rows), next_offset),
        Outcome::Contributions { rows, next_offset } => (Rows::Contributions(rows), next_offset),
        Outcome::Proposals { rows, next_offset } => (Rows::Proposals(rows), next_offset),
        Outcome::Evidence { rows, next_offset } => (Rows::Evidence(rows), next_offset),
        Outcome::Receipt { receipt } => {
            let result = MobileTeamsResult::Receipt {
                receipt: (&*receipt).into(),
            };
            shown.rows = Rows::Contributions(vec![receipt.contribution]);
            return Ok(Projected {
                next: Some(Bound::Rows(Arc::new(shown))),
                ..answer(result)
            });
        }
        Outcome::Review {
            review,
            review_until,
            shared,
            invalidated,
        } => {
            let (change, display) = preview.ok_or(Status::Unavailable)?;
            return Ok(Projected {
                result: MobileTeamsResult::Review {
                    change: display,
                    shared: shared
                        .iter()
                        .map(|item| MobileTeamSharedItem {
                            digest: item.digest.to_string(),
                            bytes: item.bytes,
                        })
                        .collect(),
                    invalidated,
                    review_until: review_until.to_string(),
                },
                next: Some(Bound::Reviewed(Box::new(Reviewed {
                    change,
                    review,
                    review_until,
                }))),
                back: before.map(Bound::Rows),
                expires: expires.min(review_until),
            });
        }
        // The draft can be corrected on the same rows.
        Outcome::Protected {} => {
            return Ok(Projected {
                next: before.map(Bound::Rows),
                ..answer(MobileTeamsResult::Protected)
            });
        }
        Outcome::GroupSaved { group, replay } => {
            return Ok(answer(MobileTeamsResult::TeamSaved {
                team: shown.team(&group),
                replay,
            }));
        }
        Outcome::GrantRevoked { replay, .. } => {
            return Ok(answer(MobileTeamsResult::GrantRevoked { replay }));
        }
        Outcome::ContributionSaved {
            contribution,
            replay,
        } => {
            return Ok(answer(MobileTeamsResult::ContributionSaved {
                contribution: (&contribution).into(),
                replay,
            }));
        }
        Outcome::StepsProposed { proposals, .. } => {
            return Ok(answer(MobileTeamsResult::StepsProposed {
                count: proposals,
            }));
        }
        Outcome::EvidenceLinked {
            plan_revision,
            linked,
            ..
        } => {
            return Ok(answer(MobileTeamsResult::EvidenceLinked {
                count: linked,
                plan_revision,
            }));
        }
        Outcome::Conflict { current_revision } => {
            return Ok(answer(MobileTeamsResult::Conflict { current_revision }));
        }
    };
    let (offset, team, following) = listing(action, next).ok_or(Status::Unavailable)?;
    let section = MobileTeamsSection {
        team,
        writable: shown.writable,
        more: following.is_some(),
        limited: following.is_none()
            && usize::from(offset) + rows.len() >= usize::from(ASSISTANT_COOPERATION_ROWS),
    };
    shown.rows = rows;
    shown.next = following;
    let result = shown.listed(section);
    Ok(Projected {
        next: Some(Bound::Rows(Arc::new(shown))),
        ..answer(result)
    })
}

/// How a failed exchange is reported.
#[cfg(feature = "onion")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failed {
    /// An open session without a release for this device.
    NotReleased,
    Status(Status),
}

/// A `bound` call named the release of the page before.
#[cfg(feature = "onion")]
fn failed(status: Status, writing: bool, bound: bool) -> Failed {
    match status {
        // The host can still answer these after it stored the change.
        Status::Revoked | Status::Denied | Status::Busy if writing => {
            Failed::Status(Status::Unconfirmed)
        }
        // That release may only be outdated, which a new read can tell.
        Status::Revoked if bound => Failed::Status(Status::RefreshRequired),
        // The rights of the device were just read again, so only the separate
        // release for teams is missing.
        Status::Revoked => Failed::NotReleased,
        // Such a host refuses the session itself.
        Status::Denied => Failed::Status(Status::Unsupported),
        status => Failed::Status(status),
    }
}

#[cfg(feature = "onion")]
impl MobilePersonalUiaVisit {
    fn hold(
        &self,
        grant: NonZeroU64,
        sharing: NonZeroU64,
        until: Instant,
        state: Bound,
    ) -> Arc<MobileTeamsReview> {
        Arc::new(MobileTeamsReview {
            reader: Arc::downgrade(&self.reader),
            page: Mutex::new(Some(Authority {
                grant,
                sharing,
                until,
                state,
            })),
        })
    }

    async fn teams_permission(&self, started: Instant) -> Result<(NonZeroU64, Instant), Status> {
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
        let required = [
            AssistantCapability::Discover,
            AssistantCapability::ReadConversation,
            AssistantCapability::SendMessage,
        ];
        if !required
            .iter()
            .all(|right| permissions.capabilities.contains(right))
        {
            return Err(Status::Denied);
        }
        let budget =
            valid_interval(permissions.checked_at, permissions.expires_at).min(LEASE_MILLIS);
        Ok((
            permissions.grant_revision,
            started + Duration::from_millis(budget),
        ))
    }

    async fn review_teams(
        &self,
        command: MobileTeamsCommand,
        reviewed: Option<Arc<MobileTeamsReview>>,
    ) -> Result<MobileTeamsPage, Status> {
        let started = Instant::now();
        if !self.reader.current() {
            return Err(Status::RefreshRequired);
        }
        let own = self.reader.expected.key.instance_id.clone();
        let page = |status, result, review| MobileTeamsPage {
            status,
            valid_for_millis: LEASE_MILLIS,
            result,
            review,
            back: None,
            instance: Some(own.as_str().to_owned()),
        };
        let (grant_revision, sharing_revision, until, step, before) = match reviewed {
            None => {
                let action = first(&command).ok_or(Status::RefreshRequired)?;
                let (grant, until) = self.teams_permission(started).await?;
                let step = Step {
                    action,
                    preview: None,
                };
                (grant, None, until, step, None)
            }
            Some(review) if review.reader.ptr_eq(&Arc::downgrade(&self.reader)) => {
                // Single use. Taken before any suspension.
                let saved = review
                    .page
                    .lock()
                    .ok()
                    .and_then(|mut slot| slot.take())
                    .ok_or(Status::RefreshRequired)?;
                match saved.state {
                    Bound::Reviewed(reviewed) => {
                        if command != MobileTeamsCommand::Confirm || started >= saved.until {
                            return Err(Status::RefreshRequired);
                        }
                        let Reviewed {
                            change,
                            review,
                            review_until,
                        } = *reviewed;
                        let step = Step {
                            action: AssistantCooperationAction::Apply {
                                change,
                                review,
                                review_until,
                            },
                            preview: None,
                        };
                        (saved.grant, Some(saved.sharing), saved.until, step, None)
                    }
                    Bound::Rows(shown) => {
                        let step = match shown.step(command) {
                            Ok(step) => step,
                            Err(Status::Denied) => {
                                let rows = Bound::Rows(shown);
                                let same = self.hold(saved.grant, saved.sharing, saved.until, rows);
                                let invalid = Some(MobileTeamsResult::Invalid);
                                return Ok(page(Status::Ready, invalid, Some(same)));
                            }
                            Err(status) => return Err(status),
                        };
                        let (grant, until) = match self.teams_permission(started).await {
                            Ok(permitted) => permitted,
                            Err(status @ (Status::Busy | Status::Unavailable)) => {
                                let rows = Bound::Rows(shown);
                                let same = self.hold(saved.grant, saved.sharing, saved.until, rows);
                                return Ok(page(status, None, Some(same)));
                            }
                            Err(status) => return Err(status),
                        };
                        // A draft ends with the device grant it was made under.
                        if grant != saved.grant {
                            return Err(Status::RefreshRequired);
                        }
                        (grant, Some(saved.sharing), until, step, Some(shown))
                    }
                }
            }
            Some(_) => return Err(Status::RefreshRequired),
        };
        let Step { action, preview } = step;
        let writing = action.writes();
        let request = AssistantCooperationRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision,
            sharing_revision,
            action: action.clone(),
        };
        request.validate().map_err(|_| Status::Denied)?;
        let reply = match self
            .exchange_cooperation(request, (writing, Some(until)))
            .await
        {
            Ok(reply) => reply,
            Err(status) => match failed(status, writing, sharing_revision.is_some()) {
                Failed::NotReleased => {
                    let missing = Some(MobileTeamsResult::NotReleased);
                    return Ok(page(Status::Ready, missing, None));
                }
                Failed::Status(status) => {
                    // A read that did not arrive leaves the rows usable.
                    return match (before, sharing_revision) {
                        (Some(rows), Some(sharing))
                            if matches!(status, Status::Busy | Status::Unavailable) =>
                        {
                            let same = self.hold(grant_revision, sharing, until, Bound::Rows(rows));
                            Ok(page(status, None, Some(same)))
                        }
                        _ => Err(status),
                    };
                }
            },
        };
        let (sharing, checked_at) = (reply.sharing_revision, reply.checked_at);
        let Projected {
            result,
            next,
            back,
            expires,
        } = project(reply, own.clone(), &action, preview, before)?;
        let valid_for_millis = valid_interval(checked_at, expires).min(LEASE_MILLIS);
        let until = started + Duration::from_millis(valid_for_millis);
        if Instant::now() >= until || !self.reader.current() {
            return Err(if writing {
                Status::Unconfirmed
            } else {
                Status::RefreshRequired
            });
        }
        let bind = |state| self.hold(grant_revision, sharing, until, state);
        Ok(MobileTeamsPage {
            status: Status::Ready,
            valid_for_millis,
            result: Some(result),
            review: next.map(bind),
            back: back.map(bind),
            instance: Some(own.as_str().to_owned()),
        })
    }
}

#[cfg(feature = "onion")]
macro_rules! shown_as {
    ($host:ident, $mobile:ident, $($variant:ident),+) => {
        impl From<$host> for $mobile {
            fn from(item: $host) -> Self {
                match item { $($host::$variant => Self::$variant),+ }
            }
        }
    };
}

#[cfg(feature = "onion")]
shown_as!(AssistantGroupRole, MobileTeamRole, Contributor, Reviewer);
#[cfg(feature = "onion")]
shown_as!(
    AssistantContributionKind,
    MobileContributionKind,
    VerifyArtifact,
    Analysis,
    Review
);
#[cfg(feature = "onion")]
shown_as!(
    AssistantContributionState,
    MobileContributionState,
    Blocked,
    Admitted,
    Running,
    OutcomeUnknown,
    Completed,
    Failed,
    Cancelled,
    CancelledBeforeStart
);
#[cfg(feature = "onion")]
shown_as!(
    AssistantBlockedReason,
    MobileBlockedReason,
    DependencyOpen,
    GrantMissing,
    GrantExpired,
    GrantRevoked,
    BudgetExhausted,
    DeadlinePassed,
    PlanChanged,
    MemberUnavailable,
    WorkPaused,
    AwaitingApproval
);
#[cfg(feature = "onion")]
shown_as!(
    AssistantCheckOutcome,
    MobileCheckOutcome,
    Met,
    NotMet,
    Unresolved
);

#[cfg(feature = "onion")]
impl From<MobileTeamRole> for AssistantGroupRole {
    fn from(role: MobileTeamRole) -> Self {
        match role {
            MobileTeamRole::Contributor => Self::Contributor,
            MobileTeamRole::Reviewer => Self::Reviewer,
        }
    }
}

#[cfg(feature = "onion")]
impl From<&AssistantGroupContent> for MobileTeamContent {
    fn from(item: &AssistantGroupContent) -> Self {
        Self {
            name: item.name.clone(),
            members: item
                .members
                .iter()
                .map(|member| MobileTeamMember {
                    instance: member.instance.as_str().to_owned(),
                    role: member.role.into(),
                })
                .collect(),
            coordinator: item.coordinator.as_str().to_owned(),
            goal: match &item.goal {
                AssistantGroupGoal::Text { text } => MobileTeamGoal::Text { text: text.clone() },
                AssistantGroupGoal::Plan {
                    project,
                    plan,
                    revision,
                } => MobileTeamGoal::Plan {
                    project: project.clone(),
                    plan: plan.clone(),
                    revision: *revision,
                },
            },
            max_tokens: item.budget.max_tokens.get(),
            wall_secs: item.budget.wall_secs.get(),
            deadline: item.deadline.to_string(),
        }
    }
}

#[cfg(feature = "onion")]
impl From<&AssistantContributionSpec> for MobileContributionSpec {
    fn from(item: &AssistantContributionSpec) -> Self {
        Self {
            brief: item.brief.clone(),
            criteria: item.criteria.clone(),
            dependencies: item
                .dependencies
                .iter()
                .map(|work| work.as_str().to_owned())
                .collect(),
            max_tokens: item.max_tokens.get(),
            wall_secs: item.wall_secs.get(),
            deadline: item.deadline.to_string(),
        }
    }
}

#[cfg(feature = "onion")]
impl From<&AssistantContribution> for MobileContribution {
    fn from(item: &AssistantContribution) -> Self {
        Self {
            team: item.group.clone(),
            issuer: item.issuer.as_str().to_owned(),
            recipient: item.recipient.as_str().to_owned(),
            kind: item.kind.into(),
            step: item.step.clone(),
            state: item.state.into(),
            blocked: item.blocked.map(Into::into),
            stale: item.stale,
            updated_at: item.updated_at.map(|time| time.to_string()),
            cancellable: item.can_cancel,
        }
    }
}

#[cfg(feature = "onion")]
impl From<&AssistantStepEvidence> for MobileTeamEvidence {
    fn from(item: &AssistantStepEvidence) -> Self {
        Self {
            team: item.group.clone(),
            work: item.work.as_str().to_owned(),
            step: MobileTeamStep {
                project: item.project.clone(),
                plan: item.plan.clone(),
                plan_revision: item.plan_revision,
                step: item.step.clone(),
            },
            result: item.result.to_string(),
            linked: item.linked,
            stale: item.stale,
        }
    }
}

#[cfg(feature = "onion")]
impl From<&AssistantContributionReceipt> for MobileContributionReceipt {
    fn from(item: &AssistantContributionReceipt) -> Self {
        Self {
            contribution: (&item.contribution).into(),
            output: item.output.as_ref().map(|output| MobileContributionOutput {
                findings: output.findings.clone(),
                limitations: output.limitations.clone(),
                open_questions: output.open_questions.clone(),
                checks: output
                    .checks
                    .iter()
                    .map(|check| MobileContributionCheck {
                        criterion: check.criterion.clone(),
                        outcome: check.outcome.into(),
                        note: check.note.clone(),
                    })
                    .collect(),
            }),
            tokens: item.tokens,
            wall_secs: item.wall_secs,
        }
    }
}

#[cfg(all(test, feature = "onion"))]
mod tests {
    use super::*;
    use serde_json::json;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn grant() -> TestResult<AssistantCooperationGrant> {
        Ok(serde_json::from_value(json!({
            "id":"ab".repeat(32), "revision":3, "team":"travel", "group":"travel",
            "issuer":"one", "recipient":"two", "kind":"analysis", "project":"p",
            "plan":"plan", "plan_revision":2, "step":"step", "max_tokens":500,
            "wall_secs":60, "expires_at":Timestamp::from_second(8_000)?,
            "revoked":false, "can_revoke":true,
        }))?)
    }

    fn group() -> TestResult<AssistantGroup> {
        Ok(serde_json::from_value(json!({
            "id":"travel", "revision":5, "archived":false, "used_wall_secs":0,
            "content":{
                "name":"Travel",
                "members":[
                    {"instance":"one", "role":"contributor"},
                    {"instance":"two", "role":"reviewer"},
                ],
                "coordinator":"one",
                "goal":{"kind":"plan", "project":"p", "plan":"plan", "revision":2},
                "budget":{"max_tokens":1000, "wall_secs":600},
                "deadline":Timestamp::from_second(9_000)?,
            },
        }))?)
    }

    fn contribution(can_cancel: bool) -> TestResult<AssistantContribution> {
        Ok(serde_json::from_value(json!({
            "id":"cd".repeat(32), "revision":4, "issuer":"one", "recipient":"two",
            "kind":"analysis", "state":"outcome_unknown", "can_cancel":can_cancel,
        }))?)
    }

    fn shown(rows: Rows) -> TestResult<Shown> {
        Ok(Shown {
            own: AssistantInstanceId::parse("one")?,
            writable: true,
            // The host clock is deliberately not on a whole second.
            checked: Timestamp::from_millisecond(7_000_900)?,
            rows,
            next: None,
        })
    }

    fn draft(coordinator: &str, lifetime_secs: Option<u32>) -> TestResult<MobileTeamDraft> {
        let content = MobileTeamContent::from(&group()?.content);
        Ok(MobileTeamDraft {
            name: content.name,
            members: content.members,
            coordinator: coordinator.into(),
            goal: content.goal,
            max_tokens: content.max_tokens,
            wall_secs: content.wall_secs,
            lifetime_secs,
        })
    }

    fn request(max_tokens: u64, lifetime_secs: Option<u32>) -> MobileTeamsCommand {
        MobileTeamsCommand::PreviewRequest {
            index: 0,
            draft: MobileContributionDraft {
                brief: "Compare both routes".into(),
                criteria: Vec::new(),
                dependencies: Vec::new(),
                artifacts: Vec::new(),
                max_tokens,
                wall_secs: 60,
                lifetime_secs,
            },
        }
    }

    #[test]
    fn a_lost_or_refused_change_is_never_reported_as_final() {
        for status in [Status::Revoked, Status::Denied, Status::Busy] {
            assert_eq!(
                failed(status, true, true),
                Failed::Status(Status::Unconfirmed)
            );
        }
        assert_eq!(failed(Status::Revoked, false, false), Failed::NotReleased);
        // The owner may have released the teams again since the shown page.
        assert_eq!(
            failed(Status::Revoked, false, true),
            Failed::Status(Status::RefreshRequired)
        );
        for bound in [true, false] {
            assert_eq!(
                failed(Status::Denied, false, bound),
                Failed::Status(Status::Unsupported)
            );
        }
        for writing in [true, false] {
            assert_eq!(
                failed(Status::Unavailable, writing, true),
                Failed::Status(Status::Unavailable)
            );
        }
    }

    #[test]
    fn a_position_outside_of_the_page_is_refused() -> TestResult {
        let teams = shown(Rows::Groups(vec![group()?]))?;
        for command in [
            MobileTeamsCommand::TeamGrants { index: 1 },
            MobileTeamsCommand::PreviewArchive { index: 1 },
            // These rows are on another page.
            MobileTeamsCommand::Receipt { index: 0 },
            MobileTeamsCommand::PreviewRevoke { index: 0 },
            MobileTeamsCommand::Next,
            MobileTeamsCommand::Confirm,
        ] {
            assert_eq!(teams.step(command).err(), Some(Status::RefreshRequired));
        }
        let step = teams
            .step(MobileTeamsCommand::TeamGrants { index: 0 })
            .map_err(|_| "grants")?;
        assert!(matches!(
            step.action,
            AssistantCooperationAction::Grants { group: Some(group), offset: 0 } if group == "travel"
        ));
        Ok(())
    }

    #[test]
    fn a_team_change_keeps_the_shown_revision_deadline_and_coordinator() -> TestResult {
        let teams = shown(Rows::Groups(vec![group()?]))?;
        let update = |draft| MobileTeamsCommand::PreviewUpdate { index: 0, draft };
        let kept = teams
            .change(update(draft("one", None)?))
            .map_err(|_| "update")?;
        assert!(matches!(
            kept,
            AssistantCooperationChange::UpdateGroup { expected: 5, content, .. }
                if content.deadline == Timestamp::from_second(9_000)?
        ));
        let later = teams
            .change(update(draft("one", Some(60))?))
            .map_err(|_| "update")?;
        assert!(matches!(
            later,
            AssistantCooperationChange::UpdateGroup { content, .. }
                if content.deadline == Timestamp::from_second(7_060)?
        ));
        let refused = teams.change(update(draft("two", None)?));
        assert_eq!(refused.err(), Some(Status::Denied));
        let create = MobileTeamsCommand::PreviewCreate {
            id: None,
            draft: draft("one", None)?,
        };
        assert_eq!(teams.change(create).err(), Some(Status::Denied));
        // Unknown use stays apart from no use.
        let row = teams.team(&group()?);
        assert_eq!((row.used_tokens, row.used_wall_secs), (None, Some(0)));
        assert!(row.editable && row.plannable);
        Ok(())
    }

    #[test]
    fn a_request_stays_within_its_grant_and_keeps_its_name() -> TestResult {
        let grants = shown(Rows::Grants(vec![grant()?]))?;
        let asked = |command| -> TestResult<(String, Timestamp)> {
            match grants.change(command).map_err(|_| "request")? {
                AssistantCooperationChange::RequestContribution {
                    request_id, spec, ..
                } => Ok((request_id, spec.deadline)),
                _ => Err("request".into()),
            }
        };
        let (first, deadline) = asked(request(500, Some(60)))?;
        assert_eq!(first.len(), 64);
        assert_eq!(deadline, Timestamp::from_second(7_060)?);
        assert_eq!(first, asked(request(500, Some(60)))?.0);
        assert_ne!(first, asked(request(400, Some(60)))?.0);
        assert_eq!(
            asked(request(500, Some(86_400)))?.1,
            Timestamp::from_second(8_000)?
        );
        assert_eq!(
            grants.change(request(501, None)).err(),
            Some(Status::Denied)
        );
        let row = grants.grant(&grant()?);
        assert_eq!((row.max_bytes, row.max_tokens), (None, Some(500)));
        let mut foreign = grant()?;
        foreign.issuer = AssistantInstanceId::parse("two")?;
        assert!(!grants.requestable(&foreign));
        Ok(())
    }

    #[test]
    fn only_a_cancellable_row_can_be_cancelled_and_unknown_stays_unknown() -> TestResult {
        for can_cancel in [true, false] {
            let row = contribution(can_cancel)?;
            let page = shown(Rows::Contributions(vec![row.clone()]))?;
            let cancel = page.step(MobileTeamsCommand::PreviewCancel { index: 0 });
            assert_eq!(cancel.is_ok(), can_cancel);
            let row = MobileContribution::from(&row);
            assert_eq!(row.state, MobileContributionState::OutcomeUnknown);
            assert_eq!((row.stale, row.updated_at), (None, None));
        }
        let mut read_only = shown(Rows::Contributions(vec![contribution(true)?]))?;
        read_only.writable = false;
        let cancel = read_only.step(MobileTeamsCommand::PreviewCancel { index: 0 });
        assert_eq!(cancel.err(), Some(Status::Denied));
        Ok(())
    }

    #[test]
    fn a_review_is_consumed_once() -> TestResult {
        let review = MobileTeamsReview {
            reader: Weak::new(),
            page: Mutex::new(Some(Authority {
                grant: NonZeroU64::MIN,
                sharing: NonZeroU64::MIN,
                until: Instant::now(),
                state: Bound::Rows(Arc::new(shown(Rows::Groups(Vec::new()))?)),
            })),
        };
        let take = || review.page.lock().ok().and_then(|mut slot| slot.take());
        assert!(take().is_some());
        assert!(take().is_none());
        Ok(())
    }
}
