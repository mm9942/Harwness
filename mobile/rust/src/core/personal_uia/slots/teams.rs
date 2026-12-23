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
        AssistantContributionReceipt, AssistantContributionResult, AssistantContributionSpec,
        AssistantContributionState, AssistantCooperationAction, AssistantCooperationChange,
        AssistantCooperationGrant, AssistantCooperationReply, AssistantCooperationRequest,
        AssistantCooperationResult, AssistantGrantPreview, AssistantGroup, AssistantGroupBudget,
        AssistantGroupContent, AssistantGroupGoal, AssistantGroupMember, AssistantGroupRole,
        AssistantInstanceId, AssistantPermissionsRequest, AssistantRequestGrant,
        AssistantRequestMode, AssistantResultComparison, AssistantSharedItem,
        AssistantStepEvidence, AssistantStepProposal, AssistantTask, AssistantTaskRecipient,
        AssistantWishState, AssistantWorkGrant, AssistantWorkWish,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileAskingMode {
    /// Several requests up to the limit.
    Standing,
    /// Exactly one request.
    OneTask,
    /// Each request only becomes a proposal that the owner decides about.
    AskFirst,
}

/// As far as the host tells it. Allowed does not mean that a request is
/// possible now.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileAskingState {
    Allowed,
    UsedUp,
    Expired,
    Withdrawn,
}

/// What became of work that an assistant proposed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileWishState {
    Open,
    Accepted,
    Declined,
    /// Too old, or its permission has ended.
    Ended,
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
    /// Exactly the content of the shown grant. The owner types the digests
    /// only if the grant does not name them.
    pub artifacts: Vec<String>,
    pub max_tokens: u64,
    pub wall_secs: u32,
    /// None is as long as the grant.
    #[uniffi(default = None)]
    pub lifetime_secs: Option<u32>,
}

/// One assistant of a task, named by the position of its grant.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileTaskShare {
    pub index: u32,
    pub max_tokens: u64,
    pub wall_secs: u32,
}

/// Local entries for one task that several assistants receive.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileTaskDraft {
    pub shares: Vec<MobileTaskShare>,
    pub brief: String,
    pub criteria: Vec<String>,
    pub dependencies: Vec<String>,
    /// Exactly the content that each of the shown grants names.
    pub artifacts: Vec<String>,
    /// None is as long as each grant.
    #[uniffi(default = None)]
    pub lifetime_secs: Option<u32>,
}

/// Local entries for one permission. The selected assistant is the one that
/// asks.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileAskingDraft {
    pub recipient: String,
    pub kind: MobileContributionKind,
    pub mode: MobileAskingMode,
    pub max_requests: u32,
    /// Limit of each request.
    pub max_tokens: u64,
    /// None stands until it is withdrawn.
    #[uniffi(default = None)]
    pub lifetime_secs: Option<u32>,
}

/// Local entries for one new grant. The selected assistant is the one that
/// can use it, once.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileWorkGrantDraft {
    pub recipient: String,
    pub kind: MobileContributionKind,
    pub brief: String,
    /// Step of the plan of the team. None for work outside of any plan.
    #[uniffi(default = None)]
    pub step: Option<String>,
    /// Finished results that the recipient may read too, by their positions on
    /// the shown contributions of the team.
    #[uniffi(default = [])]
    pub results: Vec<u32>,
    pub max_tokens: u64,
    pub wall_secs: u32,
    /// None is until the deadline of the team.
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
    /// The selected assistant can be allowed to ask another member of this
    /// team.
    #[uniffi(default = false)]
    pub askable: bool,
}

/// The owner's permission for one assistant to ask another by itself.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileAskingPermission {
    pub id: String,
    pub team: String,
    /// The assistant that may ask.
    pub issuer: String,
    /// The assistant that may be asked.
    pub recipient: String,
    pub kind: MobileContributionKind,
    pub mode: MobileAskingMode,
    pub max_requests: u32,
    /// Limit of each request.
    pub max_tokens: u64,
    /// None stands until it is withdrawn.
    #[uniffi(default = None)]
    pub expires_at: Option<String>,
    pub state: MobileAskingState,
    /// None is unknown, which is distinct from zero.
    #[uniffi(default = None)]
    pub used: Option<u32>,
    /// Only over the asking assistant, and only on a device that may write.
    #[uniffi(default = false)]
    pub withdrawable: bool,
    /// `max_requests` and `used` count per 24 hours, and no request needs a
    /// grant of its own.
    #[uniffi(default = false)]
    pub daily: bool,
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
    /// False for work outside of any plan. `step` is then technical and never
    /// shown.
    #[uniffi(default = true)]
    pub has_step: bool,
    /// None is not stated, which is distinct from zero.
    pub max_bytes: Option<u64>,
    pub max_tokens: Option<u64>,
    pub wall_secs: Option<u64>,
    pub expires_at: String,
    pub revoked: bool,
    pub revocable: bool,
    /// The selected assistant can use this grant for a contribution.
    pub requestable: bool,
    /// Digests of the approved content. Empty if the host does not name them.
    #[uniffi(default = [])]
    pub artifacts: Vec<String>,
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
    /// Its result can be shared in a new grant of its team.
    #[uniffi(default = false)]
    pub finished: bool,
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

/// One assistant of a reviewed task with its own limits.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileTaskRecipient {
    pub recipient: String,
    pub grant_revision: u64,
    pub max_tokens: u64,
    pub wall_secs: u32,
    pub deadline: String,
}

/// What became of one part of a task.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileTaskAnswer {
    pub recipient: String,
    /// None if no accepted work is recorded, which is not a failure.
    pub contribution: Option<MobileContribution>,
}

/// One answer to a compared task, also without a result.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileComparisonRow {
    pub contribution: MobileContribution,
    /// One entry for each criterion in their order. Empty without a result.
    pub outcomes: Vec<MobileCheckOutcome>,
    pub output: Option<MobileContributionOutput>,
    /// There is a result, but its text is only in the receipt.
    pub omitted: bool,
    /// None is unknown, which is distinct from zero.
    pub tokens: Option<u64>,
    pub wall_secs: Option<u64>,
    /// Only text for a command on the server. Absent without a result.
    pub server_id: Option<String>,
}

/// The unverified answers of several assistants to one task. Positions of
/// criteria name where they differ. No answer is preferred.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileComparison {
    pub team: Option<String>,
    pub issuer: String,
    pub kind: MobileContributionKind,
    pub brief: String,
    pub criteria: Vec<String>,
    /// Met for one assistant and not met for another one.
    pub disagreements: Vec<u32>,
    pub unresolved: Vec<u32>,
    pub rows: Vec<MobileComparisonRow>,
    /// Unused grants for a critique of one of these results.
    pub critiques: Vec<MobileTeamGrant>,
    /// More answers exist than are shown.
    pub limited: bool,
}

/// Content that would become readable for the recipient.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileTeamSharedItem {
    pub digest: String,
    /// None is an unknown size.
    pub bytes: Option<u32>,
}

/// A finished contribution whose result a new grant shares.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileSharedResult {
    pub contribution: MobileContribution,
    pub digest: String,
}

/// Everything that a new grant would allow, as the host would write it.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileGrantPreview {
    pub team: String,
    pub issuer: String,
    pub recipient: String,
    pub kind: MobileContributionKind,
    pub brief: String,
    /// None for work outside of any plan.
    pub step: Option<MobileTeamStep>,
    pub max_tokens: u64,
    pub wall_secs: u32,
    pub expires_at: String,
    /// Where the recipient sends all of this.
    pub provider: String,
    pub model: String,
}

/// Work that one assistant proposes to ask another for. It grants and starts
/// nothing.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileWorkWish {
    /// Name of the permission that asks the owner first.
    pub permission: String,
    pub team: String,
    pub issuer: String,
    pub recipient: String,
    pub kind: MobileContributionKind,
    /// Untrusted text of the asking assistant, only while the proposal is open.
    pub brief: Option<String>,
    pub max_tokens: u64,
    pub wall_secs: u32,
    pub asked_at: String,
    pub expires_at: String,
    pub state: MobileWishState,
    /// Only over the asking assistant, and only on a device that may write.
    #[uniffi(default = false)]
    pub answerable: bool,
}

/// Every position refers to the page of the passed review.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MobileTeamsCommand {
    /// These six and `Wishes` start without a review.
    Teams {
        archived: bool,
    },
    Grants,
    Contributions,
    Proposals,
    Evidence,
    /// The permissions of all assistants of the owner to ask another one.
    Requests,
    /// What assistants would like to ask another one for.
    Wishes,
    /// The other sections for one shown team.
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
    /// Every answer to the task of this contribution. After a task was
    /// assigned, the position counts only its accepted parts.
    Compare {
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
    /// On a comparison the position names a grant for a critique.
    PreviewRequest {
        index: u32,
        draft: MobileContributionDraft,
    },
    PreviewAssign {
        draft: MobileTaskDraft,
    },
    PreviewApprove {
        index: u32,
    },
    PreviewCancel {
        index: u32,
    },
    /// The position names the team.
    PreviewAllow {
        index: u32,
        draft: MobileAskingDraft,
    },
    /// The position names a permission.
    PreviewWithdraw {
        index: u32,
    },
    /// The position names the team. None stands for the listed contributions
    /// of one team, whose positions the results name.
    PreviewGrant {
        index: Option<u32>,
        draft: MobileWorkGrantDraft,
    },
    /// The position names a proposal of an assistant.
    PreviewAccept {
        index: u32,
    },
    PreviewDecline {
        index: u32,
    },
    /// Sends exactly the previewed change once.
    Confirm,
    /// Only after a lost answer to a new grant. It previews exactly the same
    /// request again and never writes.
    Recheck,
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
    Assign {
        id: String,
        kind: MobileContributionKind,
        brief: String,
        criteria: Vec<String>,
        dependencies: Vec<String>,
        recipients: Vec<MobileTaskRecipient>,
        /// All assistants together. None if the sum is too large to show.
        total_tokens: Option<u64>,
        total_wall_secs: Option<u64>,
    },
    Cancel {
        contribution: MobileContribution,
        revision: u64,
    },
    AllowRequests {
        id: String,
        team: String,
        issuer: String,
        recipient: String,
        kind: MobileContributionKind,
        mode: MobileAskingMode,
        max_requests: u32,
        max_tokens: u64,
        /// None stands until it is withdrawn.
        expires_at: Option<String>,
        /// The number counts per 24 hours, and no request needs a grant of its own.
        daily: bool,
    },
    WithdrawRequests {
        permission: MobileAskingPermission,
        revision: u64,
    },
    /// One grant for one use. Its terms are in the preview of the host.
    CreateGrant {
        results: Vec<MobileSharedResult>,
    },
    /// Lets exactly this work start, once.
    AcceptWish {
        wish: MobileWorkWish,
    },
    DeclineWish {
        wish: MobileWorkWish,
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
    /// The listed team, only on its contributions, if the selected assistant
    /// can get a new grant there.
    #[uniffi(default = None)]
    pub grantable: Option<MobileTeam>,
    /// Permissions that ask the owner first could not be read.
    #[uniffi(default = false)]
    pub reduced: bool,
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
    Requests {
        rows: Vec<MobileAskingPermission>,
        section: MobileTeamsSection,
    },
    Wishes {
        rows: Vec<MobileWorkWish>,
        section: MobileTeamsSection,
    },
    /// The contribution is row 0 of this page.
    Receipt {
        receipt: MobileContributionReceipt,
    },
    /// A receipt is named by its row and a request by its critique grant.
    Comparison {
        comparison: MobileComparison,
    },
    Review {
        change: MobileTeamsChange,
        shared: Vec<MobileTeamSharedItem>,
        /// Open proposals that this change makes void.
        invalidated: u16,
        review_until: String,
        /// Exactly for a new grant and an accepted proposal.
        grant: Option<Box<MobileGrantPreview>>,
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
    TaskAssigned {
        rows: Vec<MobileTaskAnswer>,
        /// Every part had been accepted before.
        replay: bool,
    },
    RequestsSaved {
        permission: MobileAskingPermission,
        replay: bool,
    },
    /// It starts nothing. The grant is row 0 of this page.
    GrantCreated {
        grant: MobileTeamGrant,
        /// The text that was granted, for the request that uses it.
        brief: String,
        replay: bool,
    },
    /// Exactly this request created its grant before.
    GrantExists,
    WishDeclined {
        wish: MobileWorkWish,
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
    /// A new grant whose answer got lost. It can only be previewed again.
    Unanswered(Box<Preview>),
}

#[cfg(feature = "onion")]
struct Shown {
    own: AssistantInstanceId,
    writable: bool,
    checked: Timestamp,
    rows: Rows,
    next: Option<AssistantCooperationAction>,
    /// The team whose contributions these are, as an earlier page showed it.
    source: Option<AssistantGroup>,
}

#[cfg(feature = "onion")]
enum Rows {
    Groups(Vec<AssistantGroup>),
    Grants(Vec<AssistantCooperationGrant>),
    Contributions(Vec<AssistantContribution>),
    Proposals(Vec<AssistantStepProposal>),
    Evidence(Vec<AssistantStepEvidence>),
    Requests(Vec<AssistantRequestGrant>),
    Wishes(Vec<AssistantWorkWish>),
    Comparison {
        answers: Vec<AssistantContribution>,
        critiques: Vec<AssistantCooperationGrant>,
    },
}

#[cfg(feature = "onion")]
struct Reviewed {
    change: AssistantCooperationChange,
    display: MobileTeamsChange,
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
        MobileTeamsCommand::Requests => AssistantCooperationAction::Requests {
            offset,
            ask_first: true,
        },
        MobileTeamsCommand::Wishes => AssistantCooperationAction::Wishes { offset },
        _ => return None,
    })
}

/// Forms that a host from before them refuses like a broken message.
#[cfg(feature = "onion")]
fn newer(action: &AssistantCooperationAction) -> bool {
    use AssistantCooperationAction as Action;
    use AssistantCooperationChange as Change;
    match action {
        Action::Requests {
            offset: 0,
            ask_first: true,
        }
        | Action::Wishes { offset: 0 } => true,
        Action::Preview { change } => matches!(
            change,
            Change::CreateGrant { .. }
                | Change::AllowRequests {
                    ask_first: true,
                    ..
                }
        ),
        _ => false,
    }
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
        Action::Requests { offset, ask_first } => (
            *offset,
            None,
            next.map(|offset| Action::Requests {
                offset,
                ask_first: *ask_first,
            }),
        ),
        Action::Wishes { offset } => (*offset, None, next.map(|offset| Action::Wishes { offset })),
        Action::Receipt { .. }
        | Action::Compare { .. }
        | Action::Preview { .. }
        | Action::Apply { .. } => return None,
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
fn works(ids: Vec<String>) -> Result<Vec<WorkId>, Status> {
    ids.into_iter()
        .map(WorkId::try_from_str)
        .collect::<Result<_, _>>()
        .map_err(|_| Status::Denied)
}

#[cfg(feature = "onion")]
fn digests(texts: &[String]) -> Result<Vec<ContentDigest>, Status> {
    texts
        .iter()
        .map(|digest| digest.parse::<ContentDigest>())
        .collect::<Result<_, _>>()
        .map_err(|_| Status::Denied)
}

/// Whether these are exactly the artifacts that the grant names.
#[cfg(feature = "onion")]
fn covers(row: &AssistantCooperationGrant, artifacts: &[ContentDigest]) -> bool {
    row.artifacts.len() == artifacts.len()
        && row
            .artifacts
            .iter()
            .all(|item| artifacts.contains(&item.digest))
}

/// The result of a contribution that a new grant can share.
#[cfg(feature = "onion")]
fn finished(row: &AssistantContribution) -> Option<&ContentDigest> {
    row.result.as_ref().filter(|_| {
        row.state == AssistantContributionState::Completed
            && row.kind != AssistantContributionKind::VerifyArtifact
            && row.group.is_some()
    })
}

#[cfg(feature = "onion")]
fn asking_mode(mode: AssistantRequestMode, ask_first: bool) -> MobileAskingMode {
    if ask_first {
        MobileAskingMode::AskFirst
    } else {
        mode.into()
    }
}

#[cfg(feature = "onion")]
fn shared_items(items: &[AssistantSharedItem]) -> Vec<MobileTeamSharedItem> {
    items
        .iter()
        .map(|item| MobileTeamSharedItem {
            digest: item.digest.to_string(),
            bytes: item.bytes,
        })
        .collect()
}

/// The full preview of a grant. For a new one it has to share the text and
/// then exactly the chosen results in their order.
#[cfg(feature = "onion")]
fn granted(
    found: &AssistantGrantPreview,
    display: &MobileTeamsChange,
) -> Result<MobileGrantPreview, Status> {
    let exact = match display {
        MobileTeamsChange::CreateGrant { results } => {
            let others = found.shared.iter().skip(1);
            others
                .map(|item| item.digest.to_string())
                .eq(results.iter().map(|result| result.digest.clone()))
        }
        MobileTeamsChange::AcceptWish { .. } => true,
        _ => false,
    };
    if !exact {
        return Err(Status::Unavailable);
    }
    let step = match (
        &found.project,
        &found.plan,
        found.plan_revision,
        &found.step,
    ) {
        (Some(project), Some(plan), Some(plan_revision), Some(step)) => Some(MobileTeamStep {
            project: project.clone(),
            plan: plan.clone(),
            plan_revision,
            step: step.clone(),
        }),
        _ => None,
    };
    Ok(MobileGrantPreview {
        team: found.group.clone(),
        issuer: found.issuer.as_str().to_owned(),
        recipient: found.recipient.as_str().to_owned(),
        kind: found.kind.into(),
        brief: found.brief.clone(),
        step,
        max_tokens: found.max_tokens.get(),
        wall_secs: found.wall_secs.get(),
        expires_at: found.expires_at.to_string(),
        provider: found.recipient_provider.clone(),
        model: found.recipient_model.clone(),
    })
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

    /// The team with this name, as far as this page or the one before showed it.
    fn known(&self, id: &str) -> Option<AssistantGroup> {
        match &self.rows {
            Rows::Groups(rows) => rows.iter().find(|row| row.id == id).cloned(),
            _ => self.source.clone().filter(|row| row.id == id),
        }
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

    /// Whether the selected assistant can be allowed to ask here. The host
    /// still checks both assistants.
    fn askable(&self, row: &AssistantGroup) -> bool {
        let members = &row.content.members;
        self.writable
            && !row.archived
            && row.content.deadline > self.checked
            && members.len() > 1
            && members.iter().any(|member| member.instance == self.own)
    }

    /// The host lists the permissions of every assistant, but ends one only
    /// over the assistant that asks. An expired one can still be withdrawn.
    fn withdrawable(&self, row: &AssistantRequestGrant) -> bool {
        self.writable && !row.revoked && row.from == self.own
    }

    /// The host lists the proposals of every assistant, but takes a decision
    /// only over the one that asks.
    fn answerable(&self, row: &AssistantWorkWish) -> bool {
        self.writable && row.state == AssistantWishState::Open && row.from == self.own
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
                    Rows::Comparison { answers, .. } => at(answers, index)?.id.clone(),
                    _ => return Err(Status::RefreshRequired),
                },
            },
            MobileTeamsCommand::Compare { index } => Action::Compare {
                contribution: match &self.rows {
                    Rows::Contributions(rows) => {
                        let row = at(rows, index)?;
                        // A compared file has no answer that could differ.
                        if row.kind == AssistantContributionKind::VerifyArtifact {
                            return Err(Status::Denied);
                        }
                        row.id.clone()
                    }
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
                let (Rows::Grants(rows)
                | Rows::Comparison {
                    critiques: rows, ..
                }) = &self.rows
                else {
                    return Err(Status::RefreshRequired);
                };
                self.request(at(rows, index)?, draft)?
            }
            MobileTeamsCommand::PreviewAssign { draft } => {
                let Rows::Grants(rows) = &self.rows else {
                    return Err(Status::RefreshRequired);
                };
                self.assign(rows, draft)?
            }
            MobileTeamsCommand::PreviewAllow { index, draft } => {
                self.allow(self.active(index)?, draft)?
            }
            MobileTeamsCommand::PreviewWithdraw { index } => {
                let Rows::Requests(rows) = &self.rows else {
                    return Err(Status::RefreshRequired);
                };
                let row = at(rows, index)?;
                if !self.withdrawable(row) {
                    return Err(Status::Denied);
                }
                Change::WithdrawRequests {
                    id: row.id.clone(),
                    expected: row.revision.get(),
                }
            }
            MobileTeamsCommand::PreviewGrant { index, draft } => match (index, &self.rows) {
                (Some(index), Rows::Groups(_)) => self.create(self.active(index)?, &[], draft)?,
                (None, Rows::Contributions(rows)) => {
                    let team = self.source.as_ref().ok_or(Status::RefreshRequired)?;
                    self.create(team, rows, draft)?
                }
                _ => return Err(Status::RefreshRequired),
            },
            MobileTeamsCommand::PreviewAccept { index } => {
                let row = self.open_wish(index)?;
                Change::AcceptWish {
                    id: row.id.clone(),
                    expected: row.revision.get(),
                }
            }
            MobileTeamsCommand::PreviewDecline { index } => {
                let row = self.open_wish(index)?;
                Change::DeclineWish {
                    id: row.id.clone(),
                    expected: row.revision.get(),
                }
            }
            MobileTeamsCommand::Teams { .. }
            | MobileTeamsCommand::Grants
            | MobileTeamsCommand::Contributions
            | MobileTeamsCommand::Proposals
            | MobileTeamsCommand::Evidence
            | MobileTeamsCommand::Requests
            | MobileTeamsCommand::Wishes
            | MobileTeamsCommand::TeamGrants { .. }
            | MobileTeamsCommand::TeamContributions { .. }
            | MobileTeamsCommand::TeamProposals { .. }
            | MobileTeamsCommand::TeamEvidence { .. }
            | MobileTeamsCommand::Next
            | MobileTeamsCommand::Receipt { .. }
            | MobileTeamsCommand::Compare { .. }
            | MobileTeamsCommand::Confirm
            | MobileTeamsCommand::Recheck => return Err(Status::RefreshRequired),
        })
    }

    fn open_wish(&self, index: u32) -> Result<&AssistantWorkWish, Status> {
        let Rows::Wishes(rows) = &self.rows else {
            return Err(Status::RefreshRequired);
        };
        let row = at(rows, index)?;
        if self.answerable(row) {
            Ok(row)
        } else {
            Err(Status::Denied)
        }
    }

    /// Limits within those of a grant that the selected assistant can use.
    fn allowed(
        &self,
        row: &AssistantCooperationGrant,
        max_tokens: u64,
        wall_secs: u32,
    ) -> Result<AssistantGroupBudget, Status> {
        let over = |limit: Option<u64>, asked: u64| limit.is_some_and(|most| asked > most);
        if !self.requestable(row)
            || over(row.max_tokens, max_tokens)
            || over(row.wall_secs, u64::from(wall_secs))
        {
            return Err(Status::Denied);
        }
        budget(max_tokens, wall_secs)
    }

    /// A request never outlives its grant.
    fn until(
        &self,
        row: &AssistantCooperationGrant,
        lifetime_secs: Option<u32>,
    ) -> Result<Timestamp, Status> {
        Ok(match lifetime_secs {
            Some(lifetime) => end(self.checked, lifetime)?.min(row.expires_at),
            None => row.expires_at,
        })
    }

    fn request(
        &self,
        row: &AssistantCooperationGrant,
        draft: MobileContributionDraft,
    ) -> Result<AssistantCooperationChange, Status> {
        let limit = self.allowed(row, draft.max_tokens, draft.wall_secs)?;
        let artifacts = digests(&draft.artifacts)?;
        // An empty list only means that the host does not name them.
        if !row.artifacts.is_empty() && !covers(row, &artifacts) {
            return Err(Status::Denied);
        }
        let spec = AssistantContributionSpec {
            brief: draft.brief,
            criteria: draft.criteria,
            dependencies: works(draft.dependencies)?,
            artifacts,
            max_tokens: limit.max_tokens,
            wall_secs: limit.wall_secs,
            deadline: self.until(row, draft.lifetime_secs)?,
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

    /// One task for the assistants of several grants. They belong to one team
    /// and have the same kind and exactly the same content.
    fn assign(
        &self,
        rows: &[AssistantCooperationGrant],
        draft: MobileTaskDraft,
    ) -> Result<AssistantCooperationChange, Status> {
        let artifacts = digests(&draft.artifacts)?;
        let mut terms = None;
        let mut recipients = Vec::with_capacity(draft.shares.len());
        for share in &draft.shares {
            let row = at(rows, share.index)?;
            let limit = self.allowed(row, share.max_tokens, share.wall_secs)?;
            let (group, kind) = *terms.get_or_insert((&row.group, row.kind));
            if *group != row.group || kind != row.kind || !covers(row, &artifacts) {
                return Err(Status::Denied);
            }
            recipients.push(AssistantTaskRecipient {
                grant: row.id.clone(),
                grant_revision: row.revision,
                recipient: row.recipient.clone(),
                max_tokens: limit.max_tokens,
                wall_secs: limit.wall_secs,
                deadline: self.until(row, draft.lifetime_secs)?,
            });
        }
        let (group, kind) = terms.ok_or(Status::Denied)?;
        let group = group.clone().ok_or(Status::Denied)?;
        let task = AssistantTask {
            brief: draft.brief,
            criteria: draft.criteria,
            dependencies: works(draft.dependencies)?,
            artifacts,
        };
        Ok(AssistantCooperationChange::AssignTask {
            request_id: named(&("mobile/teams/task/v1", &group, kind, &recipients, &task))?,
            group,
            kind,
            recipients,
            task: Box::new(task),
        })
    }

    /// Another member of a shown team, for something that it can be asked for.
    fn colleague(
        &self,
        row: &AssistantGroup,
        recipient: &str,
        kind: MobileContributionKind,
    ) -> Result<(AssistantInstanceId, AssistantContributionKind), Status> {
        let to = instance(recipient)?;
        let members = &row.content.members;
        if !self.askable(row)
            || to == self.own
            || !members.iter().any(|member| member.instance == to)
        {
            return Err(Status::Denied);
        }
        match kind {
            MobileContributionKind::Analysis => Ok((to, AssistantContributionKind::Analysis)),
            MobileContributionKind::Review => Ok((to, AssistantContributionKind::Review)),
            // Nobody can be asked to compare a file.
            MobileContributionKind::VerifyArtifact => Err(Status::Denied),
        }
    }

    /// One grant for one use by the selected assistant. `rows` are the shown
    /// contributions of the team. The other bounds are checked with the whole
    /// change.
    fn create(
        &self,
        team: &AssistantGroup,
        rows: &[AssistantContribution],
        draft: MobileWorkGrantDraft,
    ) -> Result<AssistantCooperationChange, Status> {
        let (recipient, kind) = self.colleague(team, &draft.recipient, draft.kind)?;
        let planned = matches!(team.content.goal, AssistantGroupGoal::Plan { .. });
        if draft.step.is_some() && !planned {
            return Err(Status::Denied);
        }
        let mut results = Vec::with_capacity(draft.results.len());
        for index in &draft.results {
            let row = at(rows, *index)?;
            // Nobody reviews its own result.
            let author = kind == AssistantContributionKind::Review && row.recipient == recipient;
            if finished(row).is_none() || row.group.as_ref() != Some(&team.id) || author {
                return Err(Status::Denied);
            }
            results.push(row.id.clone());
        }
        let limit = budget(draft.max_tokens, draft.wall_secs)?;
        let deadline = team.content.deadline;
        let expires_at = match draft.lifetime_secs {
            Some(lifetime) => end(self.checked, lifetime)?.min(deadline),
            None => deadline,
        };
        // The time of the check makes a new name for each page, and a repeat
        // on the same page keeps it.
        let request_id = named(&(
            "mobile/teams/grant/v1",
            &self.own,
            self.checked,
            &team.id,
            &recipient,
            kind,
            &draft.brief,
            &draft.step,
            &results,
            limit.max_tokens,
            limit.wall_secs,
            expires_at,
        ))?;
        Ok(AssistantCooperationChange::CreateGrant {
            grant: Box::new(AssistantWorkGrant {
                request_id,
                group: team.id.clone(),
                recipient,
                kind,
                brief: draft.brief,
                step: draft.step,
                results,
                max_tokens: limit.max_tokens,
                wall_secs: limit.wall_secs,
                expires_at,
            }),
        })
    }

    /// Permission for the selected assistant to ask another member of a shown
    /// team. The bounds of its numbers are checked with the whole change.
    fn allow(
        &self,
        row: &AssistantGroup,
        draft: MobileAskingDraft,
    ) -> Result<AssistantCooperationChange, Status> {
        let (to, purpose) = self.colleague(row, &draft.recipient, draft.kind)?;
        let mode = AssistantRequestMode::from(draft.mode);
        let ask_first = draft.mode == MobileAskingMode::AskFirst;
        let max_requests = NonZeroU32::new(draft.max_requests).ok_or(Status::Denied)?;
        let max_tokens = NonZeroU64::new(draft.max_tokens).ok_or(Status::Denied)?;
        let expires_at = draft
            .lifetime_secs
            .map(|lifetime| end(self.checked, lifetime))
            .transpose()?;
        // The host never accepts a name again, also not after a withdrawal.
        // The time of its check makes a new one for each page, and a repeat on
        // the same page keeps it.
        let name = named(&(
            "mobile/teams/allow/v1",
            &self.own,
            self.checked,
            &row.id,
            &to,
            purpose,
            mode,
            max_requests,
            max_tokens,
            expires_at,
            ask_first,
        ))?;
        Ok(AssistantCooperationChange::AllowRequests {
            id: format!("ask-{}", &name[..32]),
            group: row.id.clone(),
            to,
            purpose,
            mode,
            max_requests,
            max_tokens,
            expires_at,
            daily: draft.mode == MobileAskingMode::Standing,
            ask_first,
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
            Change::AllowRequests {
                id,
                group,
                to,
                purpose,
                mode,
                max_requests,
                max_tokens,
                expires_at,
                daily,
                ask_first,
            } => MobileTeamsChange::AllowRequests {
                id: id.clone(),
                team: group.clone(),
                // The host always means the assistant of the request.
                issuer: self.own.as_str().to_owned(),
                recipient: to.as_str().to_owned(),
                kind: (*purpose).into(),
                mode: asking_mode(*mode, *ask_first),
                max_requests: max_requests.get(),
                max_tokens: max_tokens.get(),
                expires_at: expires_at.map(|end| end.to_string()),
                daily: *daily,
            },
            Change::WithdrawRequests { id, expected } => {
                let Rows::Requests(rows) = &self.rows else {
                    return Err(Status::RefreshRequired);
                };
                let row = rows.iter().find(|row| row.id == *id);
                MobileTeamsChange::WithdrawRequests {
                    permission: self.asking(row.ok_or(Status::RefreshRequired)?),
                    revision: *expected,
                }
            }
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
            Change::AssignTask {
                group,
                kind,
                recipients,
                task,
                ..
            } => MobileTeamsChange::Assign {
                id: group.clone(),
                kind: (*kind).into(),
                brief: task.brief.clone(),
                criteria: task.criteria.clone(),
                dependencies: task
                    .dependencies
                    .iter()
                    .map(|work| work.as_str().to_owned())
                    .collect(),
                recipients: recipients
                    .iter()
                    .map(|to| MobileTaskRecipient {
                        recipient: to.recipient.as_str().to_owned(),
                        grant_revision: to.grant_revision.get(),
                        max_tokens: to.max_tokens.get(),
                        wall_secs: to.wall_secs.get(),
                        deadline: to.deadline.to_string(),
                    })
                    .collect(),
                total_tokens: recipients
                    .iter()
                    .try_fold(0_u64, |sum, to| sum.checked_add(to.max_tokens.get())),
                total_wall_secs: recipients
                    .iter()
                    .try_fold(0_u64, |sum, to| sum.checked_add(to.wall_secs.get().into())),
            },
            Change::CreateGrant { grant } => {
                let rows: &[AssistantContribution] = match &self.rows {
                    Rows::Contributions(rows) => rows,
                    _ => &[],
                };
                MobileTeamsChange::CreateGrant {
                    results: grant
                        .results
                        .iter()
                        .map(|id| {
                            let row = rows.iter().find(|row| row.id == *id);
                            let row = row.ok_or(Status::RefreshRequired)?;
                            let digest = finished(row).ok_or(Status::RefreshRequired)?;
                            Ok(MobileSharedResult {
                                contribution: row.into(),
                                digest: digest.to_string(),
                            })
                        })
                        .collect::<Result<_, Status>>()?,
                }
            }
            Change::AcceptWish { id, .. } => MobileTeamsChange::AcceptWish {
                wish: self.shown_wish(id)?,
            },
            Change::DeclineWish { id, .. } => MobileTeamsChange::DeclineWish {
                wish: self.shown_wish(id)?,
            },
        })
    }

    fn shown_wish(&self, id: &str) -> Result<MobileWorkWish, Status> {
        let Rows::Wishes(rows) = &self.rows else {
            return Err(Status::RefreshRequired);
        };
        let row = rows.iter().find(|row| row.id == id);
        Ok(self.wish(row.ok_or(Status::RefreshRequired)?))
    }

    fn wish(&self, row: &AssistantWorkWish) -> MobileWorkWish {
        MobileWorkWish {
            permission: row.permission.clone(),
            team: row.group.clone(),
            issuer: row.from.as_str().to_owned(),
            recipient: row.to.as_str().to_owned(),
            kind: row.purpose.into(),
            brief: row.brief.clone(),
            max_tokens: row.max_tokens.get(),
            wall_secs: row.wall_secs.get(),
            asked_at: row.asked_at.to_string(),
            expires_at: row.expires_at.to_string(),
            state: row.state.into(),
            answerable: self.answerable(row),
        }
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
            askable: self.askable(row),
        }
    }

    fn asking(&self, row: &AssistantRequestGrant) -> MobileAskingPermission {
        let state = if row.revoked {
            MobileAskingState::Withdrawn
        } else if row.expires_at.is_some_and(|end| end <= self.checked) {
            MobileAskingState::Expired
        } else if row.used.is_some_and(|used| used >= row.max_requests.get()) {
            MobileAskingState::UsedUp
        } else {
            // Unknown use is not used up.
            MobileAskingState::Allowed
        };
        MobileAskingPermission {
            id: row.id.clone(),
            team: row.group.clone(),
            issuer: row.from.as_str().to_owned(),
            recipient: row.to.as_str().to_owned(),
            kind: row.purpose.into(),
            mode: asking_mode(row.mode, row.ask_first),
            max_requests: row.max_requests.get(),
            max_tokens: row.max_tokens.get(),
            expires_at: row.expires_at.map(|end| end.to_string()),
            state,
            used: row.used,
            withdrawable: self.withdrawable(row),
            daily: row.daily,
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
            has_step: row.has_step(),
            max_bytes: row.max_bytes,
            max_tokens: row.max_tokens,
            wall_secs: row.wall_secs,
            expires_at: row.expires_at.to_string(),
            revoked: row.revoked,
            revocable: row.can_revoke,
            requestable: self.requestable(row),
            artifacts: row
                .artifacts
                .iter()
                .map(|item| item.digest.to_string())
                .collect(),
        }
    }

    fn comparison(&self, found: &AssistantResultComparison) -> MobileComparison {
        let task = &found.task;
        let marked = |marked: &dyn Fn(usize) -> bool| -> Vec<u32> {
            (0_u32..)
                .zip(0..task.criteria.len())
                .filter(|(_, index)| marked(*index))
                .map(|(position, _)| position)
                .collect()
        };
        MobileComparison {
            team: task.group.clone(),
            issuer: task.issuer.as_str().to_owned(),
            kind: task.kind.into(),
            brief: task.brief.clone(),
            criteria: task.criteria.clone(),
            disagreements: marked(&|index| found.disagreement(index)),
            unresolved: marked(&|index| found.unresolved(index)),
            rows: found
                .rows
                .iter()
                .map(|row| MobileComparisonRow {
                    contribution: (&row.contribution).into(),
                    outcomes: row.outcomes.iter().map(|item| (*item).into()).collect(),
                    output: row.output.as_ref().map(Into::into),
                    omitted: row.omitted,
                    tokens: row.tokens,
                    wall_secs: row.wall_secs,
                    server_id: (row.output.is_some() || row.omitted)
                        .then(|| row.contribution.id.clone()),
                })
                .collect(),
            critiques: found.critiques.iter().map(|row| self.grant(row)).collect(),
            limited: found.limited,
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

    /// None for rows that are no section.
    fn listed(&self, section: MobileTeamsSection) -> Option<MobileTeamsResult> {
        Some(match &self.rows {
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
            Rows::Requests(rows) => MobileTeamsResult::Requests {
                rows: rows.iter().map(|row| self.asking(row)).collect(),
                section,
            },
            Rows::Wishes(rows) => MobileTeamsResult::Wishes {
                rows: rows.iter().map(|row| self.wish(row)).collect(),
                section,
            },
            Rows::Comparison { .. } => return None,
        })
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
            Self::Requests(rows) => rows.len(),
            Self::Wishes(rows) => rows.len(),
            Self::Comparison { answers, .. } => answers.len(),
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
    use AssistantCooperationAction as Action;
    use AssistantCooperationChange as Change;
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
        source: None,
    };
    let (rows, next) = match reply.result {
        Outcome::Groups { rows, next_offset } => (Rows::Groups(rows), next_offset),
        Outcome::Grants { rows, next_offset } => (Rows::Grants(rows), next_offset),
        Outcome::Contributions { rows, next_offset } => (Rows::Contributions(rows), next_offset),
        Outcome::Proposals { rows, next_offset } => (Rows::Proposals(rows), next_offset),
        Outcome::Evidence { rows, next_offset } => (Rows::Evidence(rows), next_offset),
        Outcome::Requests { rows, next_offset } => (Rows::Requests(rows), next_offset),
        Outcome::Wishes { rows, next_offset } => (Rows::Wishes(rows), next_offset),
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
        Outcome::Comparison { comparison } => {
            let result = MobileTeamsResult::Comparison {
                comparison: shown.comparison(&comparison),
            };
            let AssistantResultComparison {
                rows, critiques, ..
            } = *comparison;
            shown.rows = Rows::Comparison {
                answers: rows.into_iter().map(|row| row.contribution).collect(),
                critiques,
            };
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
            // These two are never confirmed without the whole grant.
            if matches!(
                display,
                MobileTeamsChange::CreateGrant { .. } | MobileTeamsChange::AcceptWish { .. }
            ) {
                return Err(Status::Unavailable);
            }
            return Ok(Projected {
                result: MobileTeamsResult::Review {
                    change: display.clone(),
                    shared: shared_items(&shared),
                    invalidated,
                    review_until: review_until.to_string(),
                    grant: None,
                },
                next: Some(Bound::Reviewed(Box::new(Reviewed {
                    change,
                    display,
                    review,
                    review_until,
                }))),
                back: before.map(Bound::Rows),
                expires: expires.min(review_until),
            });
        }
        Outcome::GrantReview {
            review,
            review_until,
            preview: found,
        } => {
            let (change, display) = preview.ok_or(Status::Unavailable)?;
            let grant = granted(&found, &display)?;
            return Ok(Projected {
                result: MobileTeamsResult::Review {
                    change: display.clone(),
                    shared: shared_items(&found.shared),
                    invalidated: 0,
                    review_until: review_until.to_string(),
                    grant: Some(Box::new(grant)),
                },
                next: Some(Bound::Reviewed(Box::new(Reviewed {
                    change,
                    display,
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
        // The accepted parts can be compared without another listing.
        Outcome::TaskAssigned { rows, replay } => {
            let result = MobileTeamsResult::TaskAssigned {
                rows: rows
                    .iter()
                    .map(|row| MobileTaskAnswer {
                        recipient: row.recipient.as_str().to_owned(),
                        contribution: row.contribution.as_ref().map(Into::into),
                    })
                    .collect(),
                replay,
            };
            let accepted = rows.into_iter().filter_map(|row| row.contribution);
            shown.rows = Rows::Contributions(accepted.collect());
            return Ok(Projected {
                next: Some(Bound::Rows(Arc::new(shown))),
                ..answer(result)
            });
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
        // A new grant has no entry that could be gone. A revision is the one of
        // the grant that this request created before.
        Outcome::Conflict { current_revision }
            if matches!(
                action,
                Action::Preview {
                    change: Change::CreateGrant { .. }
                } | Action::Apply {
                    change: Change::CreateGrant { .. },
                    ..
                }
            ) =>
        {
            return Ok(if current_revision.is_some() {
                answer(MobileTeamsResult::GrantExists)
            } else {
                Projected {
                    next: before.map(Bound::Rows),
                    ..answer(MobileTeamsResult::Protected)
                }
            });
        }
        Outcome::Conflict { current_revision } => {
            return Ok(answer(MobileTeamsResult::Conflict { current_revision }));
        }
        // The new grant can be used without another listing.
        Outcome::GrantCreated { grant, replay } => {
            let Action::Apply {
                change: Change::CreateGrant { grant: terms },
                ..
            } = action
            else {
                return Err(Status::Unavailable);
            };
            let result = MobileTeamsResult::GrantCreated {
                grant: shown.grant(&grant),
                brief: terms.brief.clone(),
                replay,
            };
            shown.rows = Rows::Grants(vec![grant]);
            return Ok(Projected {
                next: Some(Bound::Rows(Arc::new(shown))),
                ..answer(result)
            });
        }
        Outcome::WishDeclined { wish, replay } => {
            return Ok(answer(MobileTeamsResult::WishDeclined {
                wish: shown.wish(&wish),
                replay,
            }));
        }
        Outcome::RequestsSaved { grant, replay } => {
            return Ok(answer(MobileTeamsResult::RequestsSaved {
                permission: shown.asking(&grant),
                replay,
            }));
        }
    };
    let (offset, team, following) = listing(action, next).ok_or(Status::Unavailable)?;
    if let (Action::Contributions { .. }, Some(id), Some(before)) = (action, &team, &before) {
        shown.source = before.known(id);
    }
    let grantable = shown.source.as_ref().filter(|row| shown.askable(row));
    let section = MobileTeamsSection {
        team,
        writable: shown.writable,
        more: following.is_some(),
        limited: following.is_none()
            && usize::from(offset) + rows.len() >= usize::from(ASSISTANT_COOPERATION_ROWS),
        grantable: grantable.map(|row| shown.team(row)),
        reduced: matches!(
            action,
            Action::Requests {
                ask_first: false,
                ..
            }
        ),
    };
    shown.rows = rows;
    shown.next = following;
    let result = shown.listed(section).ok_or(Status::Unavailable)?;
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

    /// The request for one action, checked before anything is sent.
    fn asked(
        &self,
        grant_revision: NonZeroU64,
        sharing_revision: Option<NonZeroU64>,
        action: &AssistantCooperationAction,
    ) -> Result<AssistantCooperationRequest, Status> {
        let request = AssistantCooperationRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision,
            sharing_revision,
            action: action.clone(),
        };
        request.validate().map_err(|_| Status::Denied)?;
        Ok(request)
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
                            display,
                            review,
                            review_until,
                        } = *reviewed;
                        // Only a new grant can be asked for again.
                        let preview =
                            matches!(change, AssistantCooperationChange::CreateGrant { .. })
                                .then(|| (change.clone(), display));
                        let step = Step {
                            action: AssistantCooperationAction::Apply {
                                change,
                                review,
                                review_until,
                            },
                            preview,
                        };
                        (saved.grant, Some(saved.sharing), saved.until, step, None)
                    }
                    // The same request keeps its name, so the host tells
                    // whether its grant exists. This never writes.
                    Bound::Unanswered(preview) => {
                        if command != MobileTeamsCommand::Recheck {
                            return Err(Status::RefreshRequired);
                        }
                        let (grant, until) = match self.teams_permission(started).await {
                            Ok(permitted) => permitted,
                            Err(status @ (Status::Busy | Status::Unavailable)) => {
                                let lost = Bound::Unanswered(preview);
                                let same = self.hold(saved.grant, saved.sharing, saved.until, lost);
                                return Ok(page(status, None, Some(same)));
                            }
                            Err(status) => return Err(status),
                        };
                        if grant != saved.grant {
                            return Err(Status::RefreshRequired);
                        }
                        let (change, display) = *preview;
                        let step = Step {
                            action: AssistantCooperationAction::Preview {
                                change: change.clone(),
                            },
                            preview: Some((change, display)),
                        };
                        (grant, Some(saved.sharing), until, step, None)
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
        let Step {
            mut action,
            preview,
        } = step;
        let writing = action.writes();
        // Without rows this is the new grant whose answer can get lost.
        let lost = before.is_none().then(|| preview.clone()).flatten();
        let request = self.asked(grant_revision, sharing_revision, &action)?;
        let mut answer = self
            .exchange_cooperation(request, (writing, Some(until)))
            .await;
        // A host from before a new form refuses it, which looks exactly like a
        // lost read. One read in a form that every host knows tells them
        // apart. Both only read, and no change is ever repeated.
        if matches!(answer, Err(Status::Unavailable))
            && !writing
            && lost.is_none()
            && newer(&action)
        {
            let plain = AssistantCooperationAction::Requests {
                offset: 0,
                ask_first: false,
            };
            let request = self.asked(grant_revision, sharing_revision, &plain)?;
            let known = self
                .exchange_cooperation(request, (false, Some(until)))
                .await;
            match known {
                Ok(reply) if matches!(action, AssistantCooperationAction::Requests { .. }) => {
                    action = plain;
                    answer = Ok(reply);
                }
                Ok(_) => answer = Err(Status::Unsupported),
                // Such a host names a missing release only in the known form.
                Err(Status::Revoked) => answer = Err(Status::Revoked),
                Err(_) => {}
            }
        }
        let reply = match answer {
            Ok(reply) => reply,
            Err(status) => match failed(status, writing, sharing_revision.is_some()) {
                Failed::NotReleased => {
                    let missing = Some(MobileTeamsResult::NotReleased);
                    return Ok(page(Status::Ready, missing, None));
                }
                Failed::Status(status) => {
                    let unreached = matches!(status, Status::Busy | Status::Unavailable);
                    let state = match (lost, before) {
                        (Some(preview), _) if unreached || status == Status::Unconfirmed => {
                            Bound::Unanswered(Box::new(preview))
                        }
                        // A read that did not arrive leaves the rows usable, and
                        // so does a form that this host does not know.
                        (_, Some(rows))
                            if unreached || (status == Status::Unsupported && newer(&action)) =>
                        {
                            Bound::Rows(rows)
                        }
                        _ => return Err(status),
                    };
                    let sharing = sharing_revision.ok_or(status)?;
                    let same = self.hold(grant_revision, sharing, until, state);
                    return Ok(page(status, None, Some(same)));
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
        let bind = |state| self.hold(grant_revision, sharing, until, state);
        let current = self.reader.current();
        if Instant::now() >= until || !current {
            let status = if writing {
                Status::Unconfirmed
            } else {
                Status::RefreshRequired
            };
            // An answer that came too late counts as lost.
            return match lost {
                Some(preview) if writing && current => {
                    let same = bind(Bound::Unanswered(Box::new(preview)));
                    Ok(page(status, None, Some(same)))
                }
                _ => Err(status),
            };
        }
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
shown_as!(AssistantRequestMode, MobileAskingMode, Standing, OneTask);
#[cfg(feature = "onion")]
shown_as!(
    AssistantWishState,
    MobileWishState,
    Open,
    Accepted,
    Declined,
    Ended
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
impl From<MobileAskingMode> for AssistantRequestMode {
    fn from(mode: MobileAskingMode) -> Self {
        match mode {
            // Asking the owner first is a separate mark on the wire.
            MobileAskingMode::Standing | MobileAskingMode::AskFirst => Self::Standing,
            MobileAskingMode::OneTask => Self::OneTask,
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
            finished: finished(item).is_some(),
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
impl From<&AssistantContributionResult> for MobileContributionOutput {
    fn from(item: &AssistantContributionResult) -> Self {
        Self {
            findings: item.findings.clone(),
            limitations: item.limitations.clone(),
            open_questions: item.open_questions.clone(),
            checks: item
                .checks
                .iter()
                .map(|check| MobileContributionCheck {
                    criterion: check.criterion.clone(),
                    outcome: check.outcome.into(),
                    note: check.note.clone(),
                })
                .collect(),
        }
    }
}

#[cfg(feature = "onion")]
impl From<&AssistantContributionReceipt> for MobileContributionReceipt {
    fn from(item: &AssistantContributionReceipt) -> Self {
        Self {
            contribution: (&item.contribution).into(),
            output: item.output.as_ref().map(Into::into),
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
            source: None,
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

    /// Unused grant for this assistant that names its content.
    fn listed(id: &str, recipient: &str) -> TestResult<AssistantCooperationGrant> {
        let mut row = grant()?;
        row.id = id.repeat(32);
        row.recipient = AssistantInstanceId::parse(recipient)?;
        row.artifacts = vec![serde_json::from_value(json!({"digest":"12".repeat(32)}))?];
        Ok(row)
    }

    fn task(shares: &[(u32, u64)], artifacts: Vec<String>) -> MobileTeamsCommand {
        MobileTeamsCommand::PreviewAssign {
            draft: MobileTaskDraft {
                shares: shares
                    .iter()
                    .map(|(index, max_tokens)| MobileTaskShare {
                        index: *index,
                        max_tokens: *max_tokens,
                        wall_secs: 60,
                    })
                    .collect(),
                brief: "Compare both routes".into(),
                criteria: vec!["Times fit".into()],
                dependencies: Vec::new(),
                artifacts,
                lifetime_secs: Some(60),
            },
        }
    }

    #[test]
    fn a_task_names_every_assistant_and_exactly_the_listed_content() -> TestResult {
        let mut other = listed("ae", "four")?;
        other.kind = AssistantContributionKind::Review;
        let grants = shown(Rows::Grants(vec![
            listed("ab", "two")?,
            listed("ac", "three")?,
            listed("ad", "two")?,
            other,
        ]))?;
        let content = || vec!["12".repeat(32)];
        let step = grants
            .step(task(&[(0, 500), (1, 50)], content()))
            .map_err(|_| "task")?;
        let Some((
            change,
            MobileTeamsChange::Assign {
                recipients,
                total_tokens,
                ..
            },
        )) = step.preview
        else {
            return Err("assign".into());
        };
        assert_eq!(total_tokens, Some(550));
        assert_eq!(recipients.len(), 2);
        assert_eq!(recipients[1].recipient, "three");
        let again = grants.change(task(&[(0, 500), (1, 50)], content()));
        assert!(again.is_ok_and(|again| again == change));
        for refused in [
            task(&[(0, 500)], content()),
            task(&[(0, 500), (1, 501)], content()),
            task(&[(0, 500), (1, 50)], vec!["34".repeat(32)]),
            task(&[(0, 500), (1, 50)], Vec::new()),
            task(&[(0, 500), (2, 50)], content()),
            task(&[(0, 500), (3, 50)], content()),
        ] {
            assert_eq!(grants.step(refused).err(), Some(Status::Denied));
        }
        let outside = grants.step(task(&[(0, 500), (4, 50)], content()));
        assert_eq!(outside.err(), Some(Status::RefreshRequired));
        // A single request also keeps to the listed content.
        assert_eq!(
            grants.step(request(500, Some(60))).err(),
            Some(Status::Denied)
        );
        assert_eq!(grants.grant(&listed("ab", "two")?).artifacts, content());
        Ok(())
    }

    #[test]
    fn a_comparison_names_answers_and_critique_grants_apart() -> TestResult {
        let mut critique = listed("ac", "four")?;
        critique.kind = AssistantContributionKind::Review;
        let done = |id: &str, recipient: &str, outcome: &str| {
            json!({
                "contribution":{
                    "id":id.repeat(32), "revision":4, "issuer":"one", "recipient":recipient,
                    "kind":"analysis", "state":"completed", "result":"12".repeat(32),
                    "can_cancel":false,
                },
                "outcomes":[outcome, "unresolved"], "omitted":true, "tokens":0,
            })
        };
        let found: AssistantResultComparison = serde_json::from_value(json!({
            "task":{
                "issuer":"one", "kind":"analysis", "brief":"Compare both routes",
                "criteria":["Times fit", "Costs fit"],
            },
            "rows":[
                {"contribution":contribution(false)?, "omitted":false},
                done("d1", "three", "met"),
                done("d2", "two", "not_met"),
            ],
            "critiques":[critique.clone()], "limited":false,
        }))?;
        let shown = shown(Rows::Comparison {
            answers: found
                .rows
                .iter()
                .map(|row| row.contribution.clone())
                .collect(),
            critiques: vec![critique],
        })?;
        let display = shown.comparison(&found);
        assert_eq!(
            (display.disagreements, display.unresolved),
            (vec![0], vec![1])
        );
        assert!(display.rows[0].outcomes.is_empty() && display.rows[0].server_id.is_none());
        assert_eq!(
            (display.rows[1].tokens, display.rows[1].wall_secs),
            (Some(0), None)
        );
        assert!(display.critiques[0].requestable);
        let receipt = shown
            .step(MobileTeamsCommand::Receipt { index: 2 })
            .map_err(|_| "receipt")?;
        assert!(matches!(
            receipt.action,
            AssistantCooperationAction::Receipt { contribution } if contribution == "d2".repeat(32)
        ));
        let MobileTeamsCommand::PreviewRequest { index, mut draft } = request(500, Some(60)) else {
            return Err("request".into());
        };
        draft.artifacts = display.critiques[0].artifacts.clone();
        let asked = shown.change(MobileTeamsCommand::PreviewRequest { index, draft });
        assert!(asked.is_ok());
        let again = shown.step(MobileTeamsCommand::PreviewRevoke { index: 0 });
        assert_eq!(again.err(), Some(Status::RefreshRequired));
        Ok(())
    }

    #[test]
    fn only_work_with_a_task_is_compared() -> TestResult {
        let mut file = contribution(false)?;
        file.kind = AssistantContributionKind::VerifyArtifact;
        let page = shown(Rows::Contributions(vec![contribution(false)?, file]))?;
        let step = page
            .step(MobileTeamsCommand::Compare { index: 0 })
            .map_err(|_| "compare")?;
        assert!(matches!(
            step.action,
            AssistantCooperationAction::Compare { .. }
        ));
        assert!(step.preview.is_none());
        let refused = page.step(MobileTeamsCommand::Compare { index: 1 });
        assert_eq!(refused.err(), Some(Status::Denied));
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

    fn permission(from: &str, revoked: bool) -> TestResult<AssistantRequestGrant> {
        let to = if from == "two" { "one" } else { "two" };
        Ok(serde_json::from_value(json!({
            "id":"reviews", "revision":3, "group":"travel", "from":from, "to":to,
            "purpose":"review", "mode":"standing", "max_requests":3, "max_tokens":400,
            "revoked":revoked,
        }))?)
    }

    fn asking() -> MobileAskingDraft {
        MobileAskingDraft {
            recipient: "two".into(),
            kind: MobileContributionKind::Review,
            mode: MobileAskingMode::Standing,
            max_requests: 3,
            max_tokens: 400,
            lifetime_secs: None,
        }
    }

    fn allow(draft: MobileAskingDraft) -> MobileTeamsCommand {
        MobileTeamsCommand::PreviewAllow { index: 0, draft }
    }

    #[test]
    fn a_permission_to_ask_names_the_shown_team_and_stands_until_withdrawn() -> TestResult {
        let mut teams = shown(Rows::Groups(vec![group()?]))?;
        assert!(teams.team(&group()?).askable);
        let step = teams.step(allow(asking())).map_err(|_| "allow")?;
        let Some((change, display)) = step.preview else {
            return Err("preview".into());
        };
        assert!(matches!(
            step.action,
            AssistantCooperationAction::Preview { change: sent } if sent == change
        ));
        let AssistantCooperationChange::AllowRequests {
            id,
            group: team,
            to,
            expires_at,
            ..
        } = &change
        else {
            return Err("change".into());
        };
        assert_eq!((team.as_str(), to.as_str()), ("travel", "two"));
        assert!(expires_at.is_none());
        assert_eq!(id.len(), 36);
        assert_eq!(
            display,
            MobileTeamsChange::AllowRequests {
                id: id.clone(),
                team: "travel".into(),
                issuer: "one".into(),
                recipient: "two".into(),
                kind: MobileContributionKind::Review,
                mode: MobileAskingMode::Standing,
                max_requests: 3,
                max_tokens: 400,
                expires_at: None,
                daily: true,
            }
        );
        let again = teams.change(allow(asking()));
        assert!(again.is_ok_and(|again| again == change));
        let limited = MobileAskingDraft {
            lifetime_secs: Some(60),
            ..asking()
        };
        let end = Timestamp::from_second(7_060)?;
        assert!(matches!(
            teams.change(allow(limited)),
            Ok(AssistantCooperationChange::AllowRequests { expires_at: Some(at), .. }) if at == end
        ));
        // A withdrawn name is never accepted again, so a later page has another.
        teams.checked = Timestamp::from_second(7_010)?;
        assert!(matches!(
            teams.change(allow(asking())),
            Ok(AssistantCooperationChange::AllowRequests { id: other, .. }) if other != *id
        ));
        Ok(())
    }

    #[test]
    fn a_permission_to_ask_is_refused_outside_of_its_bounds() -> TestResult {
        let teams = shown(Rows::Groups(vec![group()?]))?;
        let one = MobileAskingDraft {
            mode: MobileAskingMode::OneTask,
            max_requests: 1,
            ..asking()
        };
        assert!(teams.step(allow(one.clone())).is_ok());
        assert!(matches!(
            teams.change(allow(one.clone())),
            Ok(AssistantCooperationChange::AllowRequests { daily: false, .. })
        ));
        let requests = |max_requests| MobileAskingDraft {
            max_requests,
            ..asking()
        };
        let tokens = |max_tokens| MobileAskingDraft {
            max_tokens,
            ..asking()
        };
        let to = |recipient: &str| MobileAskingDraft {
            recipient: recipient.into(),
            ..asking()
        };
        for draft in [
            MobileAskingDraft {
                kind: MobileContributionKind::VerifyArtifact,
                ..asking()
            },
            MobileAskingDraft {
                max_requests: 2,
                ..one
            },
            requests(0),
            requests(1),
            requests(101),
            tokens(0),
            tokens(1_000_001),
            MobileAskingDraft {
                lifetime_secs: Some(0),
                ..asking()
            },
            to("one"),
            to("three"),
        ] {
            assert_eq!(teams.step(allow(draft)).err(), Some(Status::Denied));
        }
        for refused in [
            MobileTeamsCommand::PreviewAllow {
                index: 1,
                draft: asking(),
            },
            MobileTeamsCommand::PreviewWithdraw { index: 0 },
        ] {
            assert_eq!(teams.step(refused).err(), Some(Status::RefreshRequired));
        }
        let grants = shown(Rows::Grants(vec![grant()?]))?;
        assert_eq!(
            grants.step(allow(asking())).err(),
            Some(Status::RefreshRequired)
        );

        let mut archived = group()?;
        archived.archived = true;
        let archived = shown(Rows::Groups(vec![archived]))?;
        let mut late = shown(Rows::Groups(vec![group()?]))?;
        late.checked = Timestamp::from_second(9_000)?;
        let mut read_only = shown(Rows::Groups(vec![group()?]))?;
        read_only.writable = false;
        let mut outside = shown(Rows::Groups(vec![group()?]))?;
        outside.own = AssistantInstanceId::parse("three")?;
        for page in [archived, late, read_only, outside] {
            assert_eq!(page.step(allow(asking())).err(), Some(Status::Denied));
            let row = page.group(0).map_err(|_| "row")?;
            assert!(!page.team(row).askable);
        }
        Ok(())
    }

    #[test]
    fn only_the_asking_assistant_withdraws_an_open_permission() -> TestResult {
        let withdraw = MobileTeamsCommand::PreviewWithdraw { index: 0 };
        let mut expired = permission("one", false)?;
        expired.expires_at = Some(Timestamp::from_second(6_000)?);
        for row in [permission("one", false)?, expired] {
            let page = shown(Rows::Requests(vec![row]))?;
            let step = page.step(withdraw.clone()).map_err(|_| "withdraw")?;
            let Some((
                AssistantCooperationChange::WithdrawRequests { id, expected: 3 },
                MobileTeamsChange::WithdrawRequests {
                    permission,
                    revision: 3,
                },
            )) = step.preview
            else {
                return Err("preview".into());
            };
            assert_eq!(
                (id.as_str(), permission.id.as_str()),
                ("reviews", "reviews")
            );
            assert!(permission.withdrawable);
        }
        let foreign = shown(Rows::Requests(vec![permission("two", false)?]))?;
        let withdrawn = shown(Rows::Requests(vec![permission("one", true)?]))?;
        let mut read_only = shown(Rows::Requests(vec![permission("one", false)?]))?;
        read_only.writable = false;
        for page in [foreign, withdrawn, read_only] {
            assert_eq!(page.step(withdraw.clone()).err(), Some(Status::Denied));
            let Rows::Requests(rows) = &page.rows else {
                return Err("rows".into());
            };
            assert!(!page.asking(&rows[0]).withdrawable);
        }
        Ok(())
    }

    #[test]
    fn unknown_use_of_a_permission_is_neither_zero_nor_used_up() -> TestResult {
        let page = shown(Rows::Requests(Vec::new()))?;
        let mut row = permission("one", false)?;
        for (used, state) in [
            (None, MobileAskingState::Allowed),
            (Some(0), MobileAskingState::Allowed),
            (Some(3), MobileAskingState::UsedUp),
        ] {
            row.used = used;
            let display = page.asking(&row);
            assert_eq!((display.used, display.state), (used, state));
        }
        row.expires_at = Some(page.checked);
        assert_eq!(page.asking(&row).state, MobileAskingState::Expired);
        row.revoked = true;
        assert_eq!(page.asking(&row).state, MobileAskingState::Withdrawn);
        assert!(!page.asking(&row).daily);
        row.daily = true;
        assert!(page.asking(&row).daily);
        Ok(())
    }

    #[test]
    fn the_permissions_are_listed_page_by_page() -> TestResult {
        let action = first(&MobileTeamsCommand::Requests).ok_or("requests")?;
        assert!(matches!(
            listing(&action, Some(8)),
            Some((
                0,
                None,
                Some(AssistantCooperationAction::Requests {
                    offset: 8,
                    ask_first: true,
                })
            ))
        ));
        assert!(matches!(listing(&action, None), Some((0, None, None))));
        Ok(())
    }

    #[test]
    fn a_permission_that_asks_the_owner_first_stays_apart_from_a_daily_one() -> TestResult {
        let teams = shown(Rows::Groups(vec![group()?]))?;
        let first_asked = |max_requests| {
            allow(MobileAskingDraft {
                mode: MobileAskingMode::AskFirst,
                max_requests,
                ..asking()
            })
        };
        let step = teams.step(first_asked(3)).map_err(|_| "allow")?;
        let Some((
            AssistantCooperationChange::AllowRequests {
                id,
                mode: AssistantRequestMode::Standing,
                daily: false,
                ask_first: true,
                ..
            },
            MobileTeamsChange::AllowRequests {
                mode: MobileAskingMode::AskFirst,
                daily: false,
                ..
            },
        )) = step.preview
        else {
            return Err("preview".into());
        };
        assert!(matches!(
            teams.change(allow(asking())),
            Ok(AssistantCooperationChange::AllowRequests { id: other, ask_first: false, .. })
                if other != id
        ));
        for refused in [1, 101] {
            let refused = teams.step(first_asked(refused));
            assert_eq!(refused.err(), Some(Status::Denied));
        }
        let mut row = permission("one", false)?;
        assert_eq!(teams.asking(&row).mode, MobileAskingMode::Standing);
        row.ask_first = true;
        assert_eq!(teams.asking(&row).mode, MobileAskingMode::AskFirst);
        Ok(())
    }

    fn granting() -> MobileWorkGrantDraft {
        MobileWorkGrantDraft {
            recipient: "two".into(),
            kind: MobileContributionKind::Analysis,
            brief: "Compare both routes".into(),
            step: None,
            results: Vec::new(),
            max_tokens: 400,
            wall_secs: 600,
            lifetime_secs: Some(60),
        }
    }

    fn on_team(draft: MobileWorkGrantDraft) -> MobileTeamsCommand {
        MobileTeamsCommand::PreviewGrant {
            index: Some(0),
            draft,
        }
    }

    fn on_results(results: Vec<u32>) -> MobileTeamsCommand {
        MobileTeamsCommand::PreviewGrant {
            index: None,
            draft: MobileWorkGrantDraft {
                results,
                ..granting()
            },
        }
    }

    fn new_grant(page: &Shown, command: MobileTeamsCommand) -> TestResult<AssistantWorkGrant> {
        match page.change(command).map_err(|_| "grant")? {
            AssistantCooperationChange::CreateGrant { grant } => Ok(*grant),
            _ => Err("grant".into()),
        }
    }

    /// A finished contribution of the shown team.
    fn done(id: &str, recipient: &str) -> TestResult<AssistantContribution> {
        Ok(serde_json::from_value(json!({
            "id":id.repeat(32), "revision":4, "group":"travel", "issuer":"one",
            "recipient":recipient, "kind":"analysis", "state":"completed",
            "result":id.repeat(32), "can_cancel":false,
        }))?)
    }

    #[test]
    fn a_new_grant_keeps_its_name_on_one_page_and_ends_with_the_team() -> TestResult {
        let mut teams = shown(Rows::Groups(vec![group()?]))?;
        let planned = MobileWorkGrantDraft {
            step: Some("routes".into()),
            ..granting()
        };
        let found = new_grant(&teams, on_team(planned))?;
        assert!(found.group == "travel" && found.recipient.as_str() == "two");
        assert!(found.kind == AssistantContributionKind::Analysis);
        assert!(found.brief == "Compare both routes" && found.results.is_empty());
        assert_eq!(found.step.as_deref(), Some("routes"));
        assert_eq!((found.max_tokens.get(), found.wall_secs.get()), (400, 600));
        assert_eq!(found.expires_at, Timestamp::from_second(7_060)?);
        for lifetime_secs in [None, Some(86_400)] {
            let draft = MobileWorkGrantDraft {
                lifetime_secs,
                ..granting()
            };
            let long = new_grant(&teams, on_team(draft))?;
            assert_eq!(long.expires_at, Timestamp::from_second(9_000)?);
        }
        let step = teams.step(on_team(granting())).map_err(|_| "grant")?;
        assert!(matches!(
            step.preview,
            Some((_, MobileTeamsChange::CreateGrant { results })) if results.is_empty()
        ));
        let plain = new_grant(&teams, on_team(granting()))?;
        assert_eq!(plain.request_id.len(), 64);
        assert!(plain == new_grant(&teams, on_team(granting()))?);
        assert_ne!(plain.request_id, found.request_id);
        teams.checked = Timestamp::from_second(7_010)?;
        let later = new_grant(&teams, on_team(granting()))?;
        assert_ne!(plain.request_id, later.request_id);
        Ok(())
    }

    #[test]
    fn a_new_grant_is_refused_outside_of_its_bounds() -> TestResult {
        let teams = shown(Rows::Groups(vec![group()?]))?;
        for draft in [
            MobileWorkGrantDraft {
                recipient: "one".into(),
                ..granting()
            },
            MobileWorkGrantDraft {
                recipient: "three".into(),
                ..granting()
            },
            MobileWorkGrantDraft {
                kind: MobileContributionKind::VerifyArtifact,
                ..granting()
            },
            MobileWorkGrantDraft {
                brief: "a".repeat(4_097),
                ..granting()
            },
            MobileWorkGrantDraft {
                max_tokens: 1_000_001,
                ..granting()
            },
            MobileWorkGrantDraft {
                max_tokens: 0,
                ..granting()
            },
            MobileWorkGrantDraft {
                wall_secs: 3_601,
                ..granting()
            },
            MobileWorkGrantDraft {
                lifetime_secs: Some(0),
                ..granting()
            },
        ] {
            assert_eq!(teams.step(on_team(draft)).err(), Some(Status::Denied));
        }
        let mut unplanned = group()?;
        unplanned.content.goal = AssistantGroupGoal::Text {
            text: "Plan the trip".into(),
        };
        let unplanned = shown(Rows::Groups(vec![unplanned]))?;
        assert!(unplanned.step(on_team(granting())).is_ok());
        let step = on_team(MobileWorkGrantDraft {
            step: Some("routes".into()),
            ..granting()
        });
        assert_eq!(unplanned.step(step).err(), Some(Status::Denied));

        let mut archived = group()?;
        archived.archived = true;
        let archived = shown(Rows::Groups(vec![archived]))?;
        let mut late = shown(Rows::Groups(vec![group()?]))?;
        late.checked = Timestamp::from_second(9_000)?;
        let mut read_only = shown(Rows::Groups(vec![group()?]))?;
        read_only.writable = false;
        for page in [archived, late, read_only] {
            let refused = page.step(on_team(granting()));
            assert_eq!(refused.err(), Some(Status::Denied));
        }
        // A team page shows no results.
        let results = on_team(MobileWorkGrantDraft {
            results: vec![0],
            ..granting()
        });
        assert_eq!(teams.step(results).err(), Some(Status::RefreshRequired));
        Ok(())
    }

    #[test]
    fn a_new_grant_shares_only_finished_results_of_its_team() -> TestResult {
        let mut foreign = done("ef", "two")?;
        foreign.group = Some("other".into());
        let rows = vec![
            done("ab", "two")?,
            done("ac", "three")?,
            contribution(false)?,
            foreign,
        ];
        let mut page = shown(Rows::Contributions(rows))?;
        // Without the row of the team nothing says who belongs to it.
        let unnamed = page.step(on_results(Vec::new()));
        assert_eq!(unnamed.err(), Some(Status::RefreshRequired));
        page.source = Some(group()?);
        let step = page.step(on_results(vec![1, 0])).map_err(|_| "grant")?;
        let Some((
            AssistantCooperationChange::CreateGrant { grant },
            MobileTeamsChange::CreateGrant { results },
        )) = step.preview
        else {
            return Err("preview".into());
        };
        assert_eq!(grant.results, ["ac".repeat(32), "ab".repeat(32)]);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].digest, "ac".repeat(32));
        assert!(results[0].contribution.recipient == "three" && results[0].contribution.finished);
        assert!(!MobileContribution::from(&contribution(false)?).finished);
        for refused in [vec![2], vec![3], vec![0, 0]] {
            let refused = page.step(on_results(refused));
            assert_eq!(refused.err(), Some(Status::Denied));
        }
        let outside = page.step(on_results(vec![4]));
        assert_eq!(outside.err(), Some(Status::RefreshRequired));
        // Nobody reviews its own result.
        let review = |results| MobileTeamsCommand::PreviewGrant {
            index: None,
            draft: MobileWorkGrantDraft {
                kind: MobileContributionKind::Review,
                results,
                ..granting()
            },
        };
        assert_eq!(page.step(review(vec![0])).err(), Some(Status::Denied));
        assert!(page.step(review(vec![1])).is_ok());
        Ok(())
    }

    fn previewed() -> TestResult<serde_json::Value> {
        Ok(json!({
            "group":"travel", "issuer":"one", "recipient":"two", "kind":"analysis",
            "brief":"Compare both routes",
            "shared":[
                {"digest":"12".repeat(32), "bytes":19},
                {"digest":"ab".repeat(32), "bytes":6},
                {"digest":"ac".repeat(32), "bytes":0},
            ],
            "max_tokens":400, "wall_secs":600, "expires_at":Timestamp::from_second(8_000)?,
            "recipient_provider":"provider", "recipient_model":"model",
        }))
    }

    #[test]
    fn a_new_grant_is_shown_only_with_exactly_the_chosen_results() -> TestResult {
        let chosen = |ids: &[&str]| -> TestResult<MobileTeamsChange> {
            let results = ids
                .iter()
                .map(|id| {
                    Ok(MobileSharedResult {
                        contribution: (&done(id, "two")?).into(),
                        digest: id.repeat(32),
                    })
                })
                .collect::<TestResult<Vec<_>>>()?;
            Ok(MobileTeamsChange::CreateGrant { results })
        };
        let found: AssistantGrantPreview = serde_json::from_value(previewed()?)?;
        let grant = granted(&found, &chosen(&["ab", "ac"])?).map_err(|_| "granted")?;
        assert_eq!(
            (grant.provider.as_str(), grant.model.as_str()),
            ("provider", "model")
        );
        assert_eq!((grant.max_tokens, grant.wall_secs), (400, 600));
        assert!(grant.step.is_none());
        for other in [
            chosen(&[])?,
            chosen(&["ab"])?,
            chosen(&["ac", "ab"])?,
            chosen(&["ab", "ac", "ad"])?,
            MobileTeamsChange::Archive {
                id: "travel".into(),
                revision: 5,
            },
        ] {
            assert_eq!(granted(&found, &other).err(), Some(Status::Unavailable));
        }
        let mut planned = previewed()?;
        planned["project"] = json!("p");
        planned["plan"] = json!("plan");
        planned["plan_revision"] = json!(2);
        planned["step"] = json!("routes");
        let planned: AssistantGrantPreview = serde_json::from_value(planned)?;
        let grant = granted(&planned, &chosen(&["ab", "ac"])?).map_err(|_| "granted")?;
        let step = grant.step.ok_or("step")?;
        assert_eq!((step.step.as_str(), step.plan_revision), ("routes", 2));
        Ok(())
    }

    fn reply(result: AssistantCooperationResult) -> TestResult<AssistantCooperationReply> {
        Ok(serde_json::from_value(json!({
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
            "config_revision":5, "grant_revision":2, "sharing_revision":7,
            "checked_at":Timestamp::from_second(7_000)?,
            "expires_at":Timestamp::from_second(7_090)?,
            "writable":true, "result":result,
        }))?)
    }

    #[test]
    fn a_new_grant_is_usable_at_once_and_an_existing_one_is_named() -> TestResult {
        use AssistantCooperationAction as Action;
        use AssistantCooperationResult as Outcome;
        let own = AssistantInstanceId::parse("one")?;
        let teams = Arc::new(shown(Rows::Groups(vec![group()?]))?);
        let action = Action::Contributions {
            group: Some("travel".into()),
            offset: 0,
        };
        let listed = reply(Outcome::Contributions {
            rows: vec![done("ab", "two")?],
            next_offset: None,
        })?;
        let listed = project(listed, own.clone(), &action, None, Some(teams));
        let listed = listed.map_err(|_| "contributions")?;
        let MobileTeamsResult::Contributions { section, .. } = listed.result else {
            return Err("contributions".into());
        };
        assert!(section.grantable.is_some_and(|row| row.id == "travel"));
        let Some(Bound::Rows(page)) = listed.next else {
            return Err("rows".into());
        };
        let step = page.step(on_results(vec![0])).map_err(|_| "grant")?;
        let (change, display) = step.preview.ok_or("preview")?;
        // An ordinary review never stands for the whole grant.
        let short = reply(Outcome::Review {
            review: "ab".repeat(32),
            review_until: Timestamp::from_second(7_060)?,
            shared: Vec::new(),
            invalidated: 0,
        })?;
        let preview = Some((change.clone(), display));
        let short = project(short, own.clone(), &step.action, preview, None);
        assert_eq!(short.err(), Some(Status::Unavailable));
        for (current_revision, expected) in [
            (Some(1), MobileTeamsResult::GrantExists),
            (None, MobileTeamsResult::Protected),
        ] {
            let answer = reply(Outcome::Conflict { current_revision })?;
            let answer = project(answer, own.clone(), &step.action, None, None);
            assert_eq!(answer.map_err(|_| "conflict")?.result, expected);
        }
        let apply = Action::Apply {
            change,
            review: "ab".repeat(32),
            review_until: Timestamp::from_second(7_060)?,
        };
        let created = reply(Outcome::GrantCreated {
            grant: grant()?,
            replay: false,
        })?;
        let created = project(created, own, &apply, None, None).map_err(|_| "created")?;
        assert!(matches!(
            created.result,
            MobileTeamsResult::GrantCreated { brief, .. } if brief == "Compare both routes"
        ));
        let Some(Bound::Rows(page)) = created.next else {
            return Err("grant".into());
        };
        assert!(page.step(request(500, Some(60))).is_ok());
        Ok(())
    }

    fn proposed(from: &str, state: &str) -> TestResult<AssistantWorkWish> {
        let to = if from == "two" { "one" } else { "two" };
        let mut row = json!({
            "id":"34".repeat(32), "revision":6, "permission":"reviews", "group":"travel",
            "from":from, "to":to, "purpose":"review", "max_tokens":400, "wall_secs":900,
            "asked_at":Timestamp::from_second(6_000)?,
            "expires_at":Timestamp::from_second(9_000)?, "state":state,
        });
        if state == "open" {
            row["brief"] = json!("Look at the routes");
        }
        Ok(serde_json::from_value(row)?)
    }

    #[test]
    fn only_an_open_proposal_of_this_assistant_is_answered() -> TestResult {
        let accept = MobileTeamsCommand::PreviewAccept { index: 0 };
        let decline = MobileTeamsCommand::PreviewDecline { index: 0 };
        let page = shown(Rows::Wishes(vec![proposed("one", "open")?]))?;
        let step = page.step(accept.clone()).map_err(|_| "accept")?;
        assert!(matches!(
            step.preview,
            Some((
                AssistantCooperationChange::AcceptWish { id, expected: 6 },
                MobileTeamsChange::AcceptWish { wish },
            )) if id == "34".repeat(32) && wish.answerable
                && wish.brief.as_deref() == Some("Look at the routes")
        ));
        let step = page.step(decline.clone()).map_err(|_| "decline")?;
        assert!(matches!(
            step.preview,
            Some((
                AssistantCooperationChange::DeclineWish { expected: 6, .. },
                MobileTeamsChange::DeclineWish { .. },
            ))
        ));
        let mut read_only = shown(Rows::Wishes(vec![proposed("one", "open")?]))?;
        read_only.writable = false;
        let mut pages = vec![
            read_only,
            shown(Rows::Wishes(vec![proposed("two", "open")?]))?,
        ];
        for state in ["accepted", "declined", "ended"] {
            pages.push(shown(Rows::Wishes(vec![proposed("one", state)?]))?);
        }
        for page in pages {
            for command in [accept.clone(), decline.clone()] {
                assert_eq!(page.step(command).err(), Some(Status::Denied));
            }
            let Rows::Wishes(rows) = &page.rows else {
                return Err("rows".into());
            };
            let row = page.wish(&rows[0]);
            assert!(!row.answerable);
            assert_eq!(row.brief.is_some(), row.state == MobileWishState::Open);
        }
        let teams = shown(Rows::Groups(vec![group()?]))?;
        assert_eq!(teams.step(accept).err(), Some(Status::RefreshRequired));
        let action = first(&MobileTeamsCommand::Wishes).ok_or("wishes")?;
        assert!(matches!(
            listing(&action, Some(4)),
            Some((
                0,
                None,
                Some(AssistantCooperationAction::Wishes { offset: 4 })
            ))
        ));
        Ok(())
    }

    #[test]
    fn only_the_newer_forms_are_told_apart_from_a_lost_read() -> TestResult {
        use AssistantCooperationAction as Action;
        let teams = shown(Rows::Groups(vec![group()?]))?;
        let ask_first = allow(MobileAskingDraft {
            mode: MobileAskingMode::AskFirst,
            ..asking()
        });
        let previewed = |command| -> TestResult<AssistantCooperationChange> {
            Ok(teams.change(command).map_err(|_| "change")?)
        };
        for command in [on_team(granting()), ask_first] {
            let change = previewed(command)?;
            assert!(newer(&Action::Preview {
                change: change.clone()
            }));
            // A change is never sent a second time.
            assert!(!newer(&Action::Apply {
                change,
                review: "ab".repeat(32),
                review_until: Timestamp::from_second(7_060)?,
            }));
        }
        for (offset, ask_first, expected) in [(0, true, true), (8, true, false), (0, false, false)]
        {
            assert_eq!(newer(&Action::Requests { offset, ask_first }), expected);
        }
        assert!(newer(&Action::Wishes { offset: 0 }));
        assert!(!newer(&Action::Wishes { offset: 4 }));
        let archive = previewed(MobileTeamsCommand::PreviewArchive { index: 0 })?;
        for change in [previewed(allow(asking()))?, archive] {
            assert!(!newer(&Action::Preview { change }));
        }
        assert!(!newer(&Action::Grants {
            group: None,
            offset: 0
        }));
        Ok(())
    }

    #[test]
    fn work_without_a_plan_names_no_step() -> TestResult {
        let page = shown(Rows::Grants(Vec::new()))?;
        assert!(page.grant(&grant()?).has_step);
        let mut free = grant()?;
        free.plan = "uia-work".into();
        assert!(page.grant(&free).has_step);
        free.project = "uia-work-x".into();
        assert!(!page.grant(&free).has_step);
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
