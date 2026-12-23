//! Same-owner, same-coordinator peer contributions over explicitly shared evidence.
//!
//! The application supplies ordered owner/peer admission and an isolated
//! artifact reader. The ledger holds only typed scope, reservation and evidence
//! receipts. The first contribution kind verifies one artifact's current bytes
//! and does not invoke a model, a generic tool, or a peer's private history.
//! The other kinds, described by [`ContributionSpec`], let the recipient
//! analyse or review the granted artifacts in one model call without tools,
//! within the owner's grant.
//!
//! [`TeamContributionStore::submit`] admits a contribution as one durable job,
//! [`TeamContributionStore::run_admitted`] performs its single read and
//! [`TeamContributionStore::cancel_admitted`] stops it. The jobs live beside
//! the private ledger, where no generic worker can claim them. The ledger is
//! always written first: `Admitted` proves that no read began, and `Pending`
//! is never read again. An interrupted attempt is not retried or reclaimed.
//!
//! [`TeamContributionStore::ledgers`] lists every team of one owner. Its rows
//! carry derived handles, by which a grant can be revoked and a contribution
//! stopped, but never granted or started.

use std::{
    num::{NonZeroU32, NonZeroU64},
    path::{Path, PathBuf},
    sync::Arc,
};

use harw_authority::{
    Permission, PermissionSet, SandboxSpec, WorkspaceBinding, WorkspaceRegistration,
    WorkspaceRegistry,
};
use harw_core::admission::{
    AdmissionContext, IdempotencyKey, JobAdmissionError, JobAdmissionPolicy, JobAdmissionService,
    JobIntent, ResolvedAdmission, SubmitOptions, idempotent_work_id,
};
use harw_job_runtime::{Budget, JobKind, JobOutcome, JobState, RetryPolicy, StoredJob};
use harw_job_store::{RecordStore, StoreError};
use harw_macros::HarwError;
use harw_plan::{PlanId, RevisionId, TaskId};
use harw_protocol::uia::{AssistantInstanceRef, AssistantScope};
use harw_session_store::{
    CancelRequest, ClaimRequest, CompleteRequest, JobStore, SessionStoreError,
};
use harw_types::{ApprovalActor, ChannelId, Clock, ContentDigest, PeerId, WorkId, WorkspaceId};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

mod work;
pub use work::*;

const VERSION: u8 = 1;
const LEDGERS: &str = "contributions";
const MAX_ENTRIES: usize = 256;
/// Ledgers of one owner. One more fails the listing of all of them.
pub const MAX_TEAMS: usize = 256;
const MAX_LEDGER_BYTES: usize = 1024 * 1024;
pub const MAX_ARTIFACT_BYTES: u32 = 256 * 1024;
pub const MAX_TEAM_BYTES: u64 = 16 * 1024 * 1024;

/// The reserved team, plan and step for second opinions on security incidents
/// of one owner. Such a review belongs to no project of the owner.
pub const INCIDENT_TEAM: &str = "harw-dod-review";
pub const INCIDENT_PLAN: &str = "dod-review";
pub const INCIDENT_STEP: &str = "review";
const INCIDENT_PROJECT: &str = "dod-review-";
pub const MAX_INCIDENT_EVIDENCE_BYTES: u32 = 32 * 1024;
/// For one owner in total. A ledger never drops an entry.
pub const MAX_INCIDENT_REVIEWS: usize = MAX_ENTRIES;

/// The reserved ledgers, plan and step for requests which one assistant sends
/// to another under a standing permission of their owner.
const ASKING_TEAM: &str = "harw-ask-";
const ASKING_PROJECT: &str = "uia-ask-";
pub const ASKING_PLAN: &str = "uia-ask";
pub const ASKING_STEP: &str = "ask";
/// For one such ledger. Even full briefs stay below [`MAX_LEDGER_BYTES`].
pub const MAX_ASKS_PER_LEDGER: usize = 64;

const WORKER: &str = "personal-uia-local-verify-v1";
const FAILED: &str = "approved artifact could not be verified";
const STOPPED: &str = "exact local contribution cancelled";
const MAX_LEASE_SECS: i64 = 300;

#[derive(Debug, HarwError)]
pub enum TeamError {
    #[from]
    Storage(StoreError),
    #[from]
    Codec(serde_json::Error),
    #[msg("team authority or grant is unavailable")]
    Denied,
    #[msg("team approval or contribution conflicts with its recorded input")]
    Conflict,
    #[msg("contribution already admitted, check the exact receipt")]
    AlreadyStarted,
    #[msg("team reservation exceeds the remaining budget")]
    Budget,
    #[msg("team ledger is invalid")]
    InvalidLedger,
    #[msg("approved shared evidence is unavailable")]
    Evidence,
    #[msg("team job state is unavailable")]
    Job,
}

/// The exact live catalog version of each independently named assistant.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TeamPeer {
    pub instance: AssistantInstanceRef,
    pub config_revision: NonZeroU64,
}

/// Approved operation is verification of one shared content digest.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovedArtifact {
    pub digest: ContentDigest,
    pub max_bytes: NonZeroU32,
}

/// The reserved project label for the incident reviews of one owner.
pub fn incident_project(owner: ContentDigest) -> String {
    format!("{INCIDENT_PROJECT}{owner}")
}

/// The owner in a label of [`incident_project`]. None for every other label.
pub fn incident_owner(project: &str) -> Option<ContentDigest> {
    let text = project.strip_prefix(INCIDENT_PROJECT)?;
    let owner: ContentDigest = text.parse().ok()?;
    (owner.to_string() == text).then_some(owner)
}

/// Whether this is an incident review. The reserved team and the reserved
/// project are only valid together.
pub fn incident_review(team_id: &str, project: &str) -> TeamResult<bool> {
    match (team_id == INCIDENT_TEAM, incident_owner(project).is_some()) {
        (true, true) => Ok(true),
        (false, false) => Ok(false),
        _ => Err(TeamError::Denied),
    }
}

/// The reserved ledger for the requests inside one group. A ledger never
/// drops an entry, so a full one is followed by the next in the series.
pub fn asking_team(group: ContentDigest, series: u32) -> String {
    format!("{ASKING_TEAM}{group}-{series}")
}

/// The group and series in a name of [`asking_team`]. None for every other
/// name.
pub fn asking_group(team_id: &str) -> Option<(ContentDigest, u32)> {
    let (group, series) = team_id.strip_prefix(ASKING_TEAM)?.split_once('-')?;
    let found: (ContentDigest, u32) = (group.parse().ok()?, series.parse().ok()?);
    (asking_team(found.0, found.1) == team_id).then_some(found)
}

/// The reserved project label for the requests of one owner's assistants.
pub fn asking_project(owner: ContentDigest) -> String {
    format!("{ASKING_PROJECT}{owner}")
}

/// The owner in a label of [`asking_project`]. None for every other label.
pub fn asking_owner(project: &str) -> Option<ContentDigest> {
    let text = project.strip_prefix(ASKING_PROJECT)?;
    let owner: ContentDigest = text.parse().ok()?;
    (owner.to_string() == text).then_some(owner)
}

/// Whether this is work under a standing permission. The reserved team and
/// the reserved project are only valid together.
pub fn asking(team_id: &str, project: &str) -> TeamResult<bool> {
    match (
        asking_group(team_id).is_some(),
        asking_owner(project).is_some(),
    ) {
        (true, true) => Ok(true),
        (false, false) => Ok(false),
        _ => Err(TeamError::Denied),
    }
}

/// The exact bytes which a reviewer of one incident gets to see.
pub struct IncidentEvidence {
    bytes: Vec<u8>,
    artifact: ApprovedArtifact,
}

impl IncidentEvidence {
    /// Refuses a projection that is too large instead of shortening it.
    pub fn new(projection: &impl Serialize) -> TeamResult<Self> {
        let bytes = serde_json::to_vec(projection)?;
        let max_bytes = u32::try_from(bytes.len())
            .ok()
            .filter(|length| *length <= MAX_INCIDENT_EVIDENCE_BYTES)
            .and_then(NonZeroU32::new)
            .ok_or(TeamError::Evidence)?;
        let artifact = ApprovedArtifact {
            digest: ContentDigest::of(&bytes),
            max_bytes,
        };
        Ok(Self { bytes, artifact })
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn artifact(&self) -> ApprovedArtifact {
        self.artifact
    }
}

/// Locally authenticated owner approval for one directed role and plan revision.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerReadGrant {
    pub team_id: String,
    pub project: String,
    pub plan_id: PlanId,
    pub plan_revision: RevisionId,
    pub step: TaskId,
    pub contribution_revision: NonZeroU64,
    pub occurrence: NonZeroU64,
    pub issuer: TeamPeer,
    pub recipient: TeamPeer,
    pub artifact: ApprovedArtifact,
    pub revision: NonZeroU64,
    pub expires_at: Timestamp,
    pub team_bytes: NonZeroU64,
    pub revoked: bool,
    /// Terms of model work. None approves the verification of `artifact` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work: Option<WorkTerms>,
}

/// One logical contribution; reusing the selector with different data conflicts.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContributionRequest {
    pub team_id: String,
    pub project: String,
    pub plan_id: PlanId,
    pub plan_revision: RevisionId,
    pub step: TaskId,
    pub contribution_revision: NonZeroU64,
    pub occurrence: NonZeroU64,
    pub issuer: TeamPeer,
    pub recipient: TeamPeer,
    pub grant_revision: NonZeroU64,
    pub artifact: ApprovedArtifact,
    /// The requested model work. None only verifies `artifact`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work: Option<Box<ContributionSpec>>,
}

/// Trusted reader's verified outcome. No content is returned or persisted.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactRead {
    pub digest: ContentDigest,
    pub bytes: u32,
}

pub trait ApprovedArtifactReader {
    fn verify(&self, evidence: &ApprovedArtifact) -> TeamResult<ArtifactRead>;
}

/// Composition authenticates principals, holds the current catalog/plan and
/// owner/peer policies through the operation, and supplies trusted time.
/// Serializing a TeamPeer never authenticates the requester.
pub trait TeamAuthority {
    fn with_current_owner<T>(
        &self,
        grant: &PeerReadGrant,
        operation: impl FnOnce(&dyn Clock) -> TeamResult<T>,
    ) -> TeamResult<T>;

    fn with_current_peer<T>(
        &self,
        request: &ContributionRequest,
        operation: impl FnOnce(&dyn Clock) -> TeamResult<T>,
    ) -> TeamResult<T>;

    /// Settle an already admitted contribution. An implementation may accept
    /// the original earlier coordinator epoch, never a wider principal or scope.
    fn with_settling_owner<T>(
        &self,
        grant: &PeerReadGrant,
        operation: impl FnOnce(&dyn Clock) -> TeamResult<T>,
    ) -> TeamResult<T> {
        self.with_current_owner(grant, operation)
    }

    /// Continue or finish model work that has already begun. An implementation
    /// may leave out checks that only concern new work, never those of the
    /// principals, the plan or the grant.
    fn with_running_peer<T>(
        &self,
        request: &ContributionRequest,
        operation: impl FnOnce(&dyn Clock) -> TeamResult<T>,
    ) -> TeamResult<T> {
        self.with_current_peer(request, operation)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum ContributionStatus {
    /// The owner stopped this exact request before any read was reserved.
    CancelledBeforeDispatch,
    /// Reserved and admitted as a job. No read has started.
    Admitted,
    /// The no-repeat boundary was crossed. The outcome stays uncertain until
    /// the job record proves it, including after a crash or interruption.
    Pending,
    /// The work is done. For model work the evidence is the digest and size
    /// of its stored result, not of an artifact.
    Verified {
        evidence: ArtifactRead,
    },
    Failed,
    /// Stopped after admission. `started` means that a read may have happened.
    Cancelled {
        started: bool,
    },
}

/// Receipt for the exact contribution. Pending remains charged. Replaying a
/// receipt never dispatches a verification, including after cancellation.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContributionReceipt {
    pub request: ContributionRequest,
    pub intent: ContentDigest,
    /// Zero only for a request cancelled before admission. Existing admitted
    /// requests retain their original positive reservation on disk.
    pub reserved_bytes: u32,
    pub status: ContributionStatus,
}

/// One stored grant with its handle.
#[derive(Clone)]
pub struct TeamGrantRow {
    pub id: ContentDigest,
    pub grant: PeerReadGrant,
}

/// Whether the approval of a contribution still holds in its ledger. The plan
/// and the catalog are not checked here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContributionApproval {
    Current,
    /// The team has moved on to a later plan revision.
    PlanChanged,
    /// No grant approves exactly this request.
    Missing,
    Revoked,
    Expired,
}

/// One stored contribution with its handle and the state of its job.
#[derive(Clone)]
pub struct TeamContributionRow {
    pub id: ContentDigest,
    /// Rises with each recorded step.
    pub revision: NonZeroU64,
    /// The status is projected from the job, as in an observed receipt.
    pub receipt: ContributionReceipt,
    pub approval: ContributionApproval,
    /// Present exactly if the contribution was admitted as a job.
    pub work: Option<WorkId>,
    /// The read was started and the lease of its job is still valid.
    pub running: bool,
    /// None if the time was not recorded.
    pub updated_at: Option<Timestamp>,
    /// The untrusted result of completed model work.
    pub output: Option<Box<ContributionResult>>,
    /// Measured use. None if unknown, which is distinct from zero.
    pub tokens: Option<u64>,
    pub wall_secs: Option<u64>,
    /// The work has not started, and work it depends on is not done.
    pub open_dependencies: bool,
}

/// All grants and contributions of one team.
pub struct TeamLedgerView {
    pub team_id: String,
    pub grants: Vec<TeamGrantRow>,
    pub contributions: Vec<TeamContributionRow>,
}

/// Selects one listed grant or contribution at its expected revision.
pub struct TeamHandle<'a> {
    pub owner: &'a AssistantScope,
    pub team_id: &'a str,
    pub id: ContentDigest,
    pub expected: NonZeroU64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ledger {
    version: u8,
    team_id: String,
    owner: AssistantScope,
    project: String,
    plan_id: PlanId,
    plan_revision: RevisionId,
    team_bytes: NonZeroU64,
    grants: Vec<PeerReadGrant>,
    entries: Vec<ContributionReceipt>,
}

/// Single-coordinator durable ledger under a trusted private directory.
pub struct TeamContributionStore {
    store: RecordStore<()>,
    /// Private to this ledger. Its directory appears with the first job.
    jobs: Arc<JobStore>,
}

impl TeamContributionStore {
    /// The caller creates and pins a private per-profile directory before mount.
    pub fn open(path: &Path) -> TeamResult<Self> {
        Ok(Self {
            store: RecordStore::create_ambient(path)?,
            jobs: Arc::new(JobStore::new(path)),
        })
    }

    /// Open an existing private ledger tree without initializing storage.
    pub fn open_existing(path: &Path) -> TeamResult<Self> {
        let store = RecordStore::open_existing_ambient(path)?.ok_or(TeamError::Denied)?;
        Ok(Self {
            store,
            jobs: Arc::new(JobStore::new(path)),
        })
    }

    /// Create, revise or revoke the exact owner's grant with a revision CAS.
    pub fn replace_grant(
        &self,
        authority: &impl TeamAuthority,
        expected: Option<NonZeroU64>,
        grant: &PeerReadGrant,
    ) -> TeamResult<()> {
        check_grant(grant)?;
        let selector = ledger_selector(&grant.issuer.instance.key.scope, &grant.team_id)?;
        authority.with_current_owner(grant, |clock| {
            // A revocation must still be recordable after the old grant expires.
            let commit_allowed = || {
                if grant.revoked {
                    Ok(())
                } else {
                    check_deadline(clock, grant.expires_at)
                }
            };
            commit_allowed()?;
            let _lock = self.store.lock(&selector)?;
            let mut ledger = self.read_ledger(&selector)?.unwrap_or_else(|| Ledger {
                version: VERSION,
                team_id: grant.team_id.clone(),
                owner: grant.issuer.instance.key.scope.clone(),
                project: grant.project.clone(),
                plan_id: grant.plan_id.clone(),
                plan_revision: grant.plan_revision,
                team_bytes: grant.team_bytes,
                grants: Vec::new(),
                entries: Vec::new(),
            });
            if ledger.project != grant.project
                || ledger.plan_id != grant.plan_id
                || ledger.plan_revision > grant.plan_revision
                || ledger.team_bytes != grant.team_bytes
            {
                return Err(TeamError::Conflict);
            }
            if ledger.plan_revision < grant.plan_revision {
                ledger.plan_revision = grant.plan_revision;
                ledger.grants.clear();
            }
            let prior = ledger.grants.iter_mut().find(|row| same_slot(row, grant));
            if prior.as_ref().map(|row| row.revision) != expected
                || expected.map_or(Some(1), |r| r.get().checked_add(1))
                    != Some(grant.revision.get())
                || prior.as_ref().is_some_and(|row| {
                    row.issuer.instance.key != grant.issuer.instance.key
                        || row.recipient.instance.key != grant.recipient.instance.key
                })
            {
                return Err(TeamError::Conflict);
            }
            if let Some(prior) = prior {
                *prior = grant.clone();
            } else {
                if ledger.grants.len() == MAX_ENTRIES {
                    return Err(TeamError::Budget);
                }
                ledger.grants.push(grant.clone());
            }
            self.write_ledger_checked(&selector, &ledger, commit_allowed)
        })
    }

    /// Read the exact approved descriptor while holding the grant lock.
    /// For an external commit, use [`Self::with_approved_artifact_checked`]
    /// to recheck the same deadline at the point of publication.
    pub fn with_approved_artifact<T>(
        &self,
        authority: &impl TeamAuthority,
        grant: &PeerReadGrant,
        publish: impl FnOnce(&ApprovedArtifact) -> TeamResult<T>,
    ) -> TeamResult<T> {
        self.with_approved_artifact_checked(authority, grant, |artifact, _| publish(artifact))
    }

    /// The grant lock excludes concurrent replacement. Time can still pass
    /// while preparing the artifact, so check the supplied predicate again
    /// immediately before publishing it. A late reply is withheld too.
    pub fn with_approved_artifact_checked<T>(
        &self,
        authority: &impl TeamAuthority,
        grant: &PeerReadGrant,
        publish: impl FnOnce(&ApprovedArtifact, &dyn Fn() -> bool) -> TeamResult<T>,
    ) -> TeamResult<T> {
        self.with_granted_artifact_checked(authority, grant, &grant.artifact.digest, publish)
    }

    /// As [`Self::with_approved_artifact_checked`], for any one artifact that
    /// the grant names.
    pub fn with_granted_artifact_checked<T>(
        &self,
        authority: &impl TeamAuthority,
        grant: &PeerReadGrant,
        digest: &ContentDigest,
        publish: impl FnOnce(&ApprovedArtifact, &dyn Fn() -> bool) -> TeamResult<T>,
    ) -> TeamResult<T> {
        check_grant(grant)?;
        let artifact = grant
            .artifacts()
            .find(|artifact| artifact.digest == *digest)
            .ok_or(TeamError::Denied)?;
        let selector = ledger_selector(&grant.issuer.instance.key.scope, &grant.team_id)?;
        authority.with_current_owner(grant, |clock| {
            let _lock = self.store.lock(&selector)?;
            let ledger = self.read_ledger(&selector)?.ok_or(TeamError::Denied)?;
            if !ledger.grants.contains(grant) || grant.revoked {
                return Err(TeamError::Denied);
            }
            let current = || clock.now() < grant.expires_at;
            check_deadline(clock, grant.expires_at)?;
            let result = publish(artifact, &current)?;
            check_deadline(clock, grant.expires_at)?;
            Ok(result)
        })
    }

    /// Cancel one exact, unstarted contribution under the original owner's
    /// current authority. The cancellation competes for the same lock as
    /// reservation and never replaces an existing attempt or releases its budget.
    pub fn cancel_before_dispatch(
        &self,
        authority: &impl TeamAuthority,
        grant: &PeerReadGrant,
        request: &ContributionRequest,
    ) -> TeamResult<ContributionReceipt> {
        check_grant(grant)?;
        check_request(request)?;
        if !matches_approval(grant, request) {
            return Err(TeamError::Denied);
        }
        let selector = ledger_selector(&grant.issuer.instance.key.scope, &grant.team_id)?;
        authority.with_current_owner(grant, |clock| {
            let _lock = self.store.lock(&selector)?;
            let mut ledger = self.read_ledger(&selector)?.ok_or(TeamError::Denied)?;
            let still_current = || {
                if grant.revoked {
                    return Err(TeamError::Denied);
                }
                check_deadline(clock, grant.expires_at)
            };
            still_current()?;
            if !ledger.grants.contains(grant) {
                return Err(TeamError::Denied);
            }
            if let Some(row) = matching_receipt(&ledger, request)? {
                return match row.status {
                    ContributionStatus::CancelledBeforeDispatch => {
                        still_current()?;
                        Ok(row.clone())
                    }
                    ContributionStatus::Admitted
                    | ContributionStatus::Pending
                    | ContributionStatus::Verified { .. }
                    | ContributionStatus::Failed
                    | ContributionStatus::Cancelled { .. } => Err(TeamError::AlreadyStarted),
                };
            }
            if ledger.entries.len() >= MAX_ENTRIES {
                return Err(TeamError::Budget);
            }
            let receipt = ContributionReceipt {
                request: request.clone(),
                intent: intent_commitment(request)?,
                reserved_bytes: 0,
                status: ContributionStatus::CancelledBeforeDispatch,
            };
            ledger.entries.push(receipt.clone());
            // Recheck the deadline after syncing the temporary file, before rename.
            self.write_ledger_checked(&selector, &ledger, still_current)?;
            still_current()?;
            Ok(receipt)
        })
    }

    /// Reserve, execute one bounded read through the authenticated peer and
    /// persist its receipt before exposing it. An already observed input
    /// returns its original status without invoking the reader again. Expiry
    /// between reservation and the final rename leaves Pending charged.
    ///
    /// This synchronous form creates no job. The CLI uses [`Self::submit`]
    /// and [`Self::run_admitted`].
    pub fn execute(
        &self,
        authority: &impl TeamAuthority,
        reader: &impl ApprovedArtifactReader,
        request: &ContributionRequest,
    ) -> TeamResult<ContributionReceipt> {
        verify_only(request)?;
        self.with_ledger(
            authority,
            request,
            true,
            |selector, mut ledger, expires_at, clock| {
                if let Some(receipt) = matching_receipt(&ledger, request)? {
                    return Ok(receipt.clone());
                }
                let reserved_bytes = request.artifact.max_bytes.get();
                let next_total = reserved(&ledger.entries)?
                    .checked_add(u64::from(reserved_bytes))
                    .ok_or(TeamError::Budget)?;
                if ledger.entries.len() >= MAX_ENTRIES || next_total > ledger.team_bytes.get() {
                    return Err(TeamError::Budget);
                }
                let mut receipt = ContributionReceipt {
                    request: request.clone(),
                    intent: intent_commitment(request)?,
                    reserved_bytes,
                    status: ContributionStatus::Pending,
                };
                ledger.entries.push(receipt.clone());
                // Authority and ledger locks pin the exact grant through this
                // call. Its deadline can still pass while either sync blocks.
                let current = || check_deadline(clock, expires_at);
                self.write_ledger_checked(selector, &ledger, current)?;
                current()?;
                receipt.status = match reader.verify(&request.artifact) {
                    Ok(evidence)
                        if evidence.digest == request.artifact.digest
                            && evidence.bytes <= request.artifact.max_bytes.get() =>
                    {
                        ContributionStatus::Verified { evidence }
                    }
                    _ => ContributionStatus::Failed,
                };
                current()?;
                *ledger.entries.last_mut().ok_or(TeamError::InvalidLedger)? = receipt.clone();
                self.write_ledger_checked(selector, &ledger, current)?;
                Ok(receipt)
            },
        )
    }

    /// Reserve one contribution and admit it as a durable job, without reading
    /// any evidence. Repeating the exact request settles a finished job or
    /// completes an interrupted admission and never creates a second one.
    ///
    /// `workspace_root` is the private evidence directory the job is bound to.
    pub fn submit(
        &self,
        authority: &impl TeamAuthority,
        workspace_root: &Path,
        request: &ContributionRequest,
    ) -> TeamResult<ContributionReceipt> {
        verify_only(request)?;
        self.admit(authority, workspace_root, request, |_, _| Ok(()))
    }

    /// `allow` decides on a new entry only, under the ledger lock.
    fn admit(
        &self,
        authority: &impl TeamAuthority,
        workspace_root: &Path,
        request: &ContributionRequest,
        allow: impl FnOnce(&Ledger, &dyn Clock) -> TeamResult<()>,
    ) -> TeamResult<ContributionReceipt> {
        self.with_ledger(
            authority,
            request,
            true,
            |selector, mut ledger, expires_at, clock| {
                let current = || check_deadline(clock, expires_at);
                let (index, row) = if let Some(index) = entry_index(&ledger, request)? {
                    let row = self.settle(selector, &mut ledger, index, current)?;
                    if row.status != ContributionStatus::Admitted || self.job(&row)?.is_some() {
                        return Ok(row);
                    }
                    (index, row)
                } else {
                    allow(&ledger, clock)?;
                    let reserved_bytes = allowance(request)?;
                    let next_total = reserved(&ledger.entries)?
                        .checked_add(u64::from(reserved_bytes))
                        .ok_or(TeamError::Budget)?;
                    if ledger.entries.len() >= MAX_ENTRIES || next_total > ledger.team_bytes.get() {
                        return Err(TeamError::Budget);
                    }
                    let row = ContributionReceipt {
                        request: request.clone(),
                        intent: intent_commitment(request)?,
                        reserved_bytes,
                        status: ContributionStatus::Admitted,
                    };
                    let index = ledger.entries.len();
                    ledger.entries.push(row.clone());
                    check_headroom(&ledger, request)?;
                    // The reservation precedes the job. A crash in between
                    // leaves an entry that this method can still admit.
                    self.write_ledger_checked(selector, &ledger, current)?;
                    (index, row)
                };
                current()?;
                self.admit_job(&row, workspace_root, clock.now())?;
                self.settle(selector, &mut ledger, index, current)
            },
        )
    }

    /// Perform the single bounded read of an admitted, unstarted job. Any
    /// other state is returned without invoking the reader. Lease expiry or a
    /// lost reply never makes the same contribution eligible again.
    pub fn run_admitted(
        &self,
        authority: &impl TeamAuthority,
        reader: &impl ApprovedArtifactReader,
        request: &ContributionRequest,
    ) -> TeamResult<ContributionReceipt> {
        verify_only(request)?;
        self.with_ledger(
            authority,
            request,
            true,
            |selector, mut ledger, expires_at, clock| {
                let current = || check_deadline(clock, expires_at);
                let index = entry_index(&ledger, request)?.ok_or(TeamError::Denied)?;
                let row = self.settle(selector, &mut ledger, index, current)?;
                if row.status != ContributionStatus::Admitted {
                    return Ok(row);
                }
                let job = self.job(&row)?.ok_or(TeamError::Denied)?;
                let now = clock.now();
                let lease_ttl = expires_at
                    .duration_since(now)
                    .min(SignedDuration::from_secs(MAX_LEASE_SECS));
                if job.job.state != JobState::Ready
                    || job.lease_epoch != 0
                    || now < job.not_before
                    || lease_ttl <= SignedDuration::ZERO
                {
                    return Err(TeamError::Denied);
                }
                // Durable no-repeat boundary, deliberately ahead of the claim.
                // An interruption from here on stays Pending and charged.
                self.record(
                    selector,
                    &mut ledger,
                    index,
                    ContributionStatus::Pending,
                    current,
                )?;
                current()?;
                let claim = self
                    .jobs
                    .claim_exact(
                        &job,
                        &ClaimRequest {
                            worker_id: WORKER.into(),
                            lease_ttl,
                            now,
                        },
                    )
                    .map_err(|_| TeamError::Job)?;
                let read = self
                    .jobs
                    .with_admitted_endpoint_attempt(
                        &job.job.id,
                        1,
                        claim.lease.epoch,
                        claim.token.endpoint_commitment(),
                        |_| reader.verify(&request.artifact),
                    )
                    .map_err(|_| TeamError::Job)?
                    .ok_or(TeamError::Denied)?;
                let outcome = match read {
                    Ok(evidence)
                        if evidence.digest == request.artifact.digest
                            && evidence.bytes <= request.artifact.max_bytes.get() =>
                    {
                        JobOutcome::Succeeded {
                            result: serde_json::to_value(evidence)?,
                        }
                    }
                    _ => JobOutcome::Failed {
                        reason: FAILED.into(),
                    },
                };
                current()?;
                self.jobs
                    .complete_checked(
                        &job.job.id,
                        &CompleteRequest {
                            token: claim.token,
                            completed_at: clock.now(),
                            outcome,
                        },
                        |deadline| {
                            let now = clock.now();
                            now < deadline && now < expires_at
                        },
                    )
                    .map_err(|_| TeamError::Job)?;
                self.settle(selector, &mut ledger, index, current)
            },
        )
    }

    /// Stop one admitted contribution under the original owner's authority.
    /// An unstarted job releases its reservation. Once a read may have begun
    /// the reservation stays charged. A finished outcome is never replaced.
    pub fn cancel_admitted(
        &self,
        authority: &impl TeamAuthority,
        grant: &PeerReadGrant,
        request: &ContributionRequest,
        actor: ApprovalActor,
    ) -> TeamResult<ContributionReceipt> {
        check_grant(grant)?;
        check_request(request)?;
        if !matches_approval(grant, request) {
            return Err(TeamError::Denied);
        }
        let selector = ledger_selector(&grant.issuer.instance.key.scope, &grant.team_id)?;
        authority.with_settling_owner(grant, |clock| {
            let _lock = self.store.lock(&selector)?;
            let mut ledger = self.read_ledger(&selector)?.ok_or(TeamError::Denied)?;
            let still_current = || {
                if grant.revoked {
                    return Err(TeamError::Denied);
                }
                check_deadline(clock, grant.expires_at)
            };
            still_current()?;
            if !ledger.grants.contains(grant) {
                return Err(TeamError::Denied);
            }
            let index = entry_index(&ledger, request)?.ok_or(TeamError::Denied)?;
            let mut row = self.settle(&selector, &mut ledger, index, still_current)?;
            match row.status {
                ContributionStatus::CancelledBeforeDispatch
                | ContributionStatus::Cancelled { .. } => {}
                ContributionStatus::Verified { .. } | ContributionStatus::Failed => {
                    return Err(TeamError::AlreadyStarted);
                }
                ContributionStatus::Admitted | ContributionStatus::Pending => {
                    row = self.stop(&selector, &mut ledger, index, actor, clock, &still_current)?;
                }
            }
            still_current()?;
            Ok(row)
        })
    }

    /// Stop an entry that is not finished yet, under the ledger lock.
    fn stop(
        &self,
        selector: &str,
        ledger: &mut Ledger,
        index: usize,
        actor: ApprovalActor,
        clock: &dyn Clock,
        current: &dyn Fn() -> TeamResult<()>,
    ) -> TeamResult<ContributionReceipt> {
        let row = ledger.entries.get(index).ok_or(TeamError::InvalidLedger)?;
        if let Some(job) = self.job(row)? {
            current()?;
            self.jobs
                .cancel(
                    &job.job.id,
                    &CancelRequest {
                        cancelled_at: clock.now(),
                        cancelled_by: actor,
                        reason: STOPPED.into(),
                    },
                )
                .map_err(|_| TeamError::Job)?;
            self.settle(selector, ledger, index, current)
        } else if row.status == ContributionStatus::Admitted {
            self.record(
                selector,
                ledger,
                index,
                ContributionStatus::Cancelled { started: false },
                current,
            )
        } else {
            // A read reserved without a job cannot be fenced.
            Err(TeamError::AlreadyStarted)
        }
    }

    /// All teams of one owner. Takes no lock and writes nothing. One corrupt
    /// or foreign ledger fails the whole listing.
    pub fn ledgers(
        &self,
        owner: &AssistantScope,
        now: Timestamp,
    ) -> TeamResult<Vec<TeamLedgerView>> {
        let directory = match self.store.root_dir().open_dir(LEDGERS) {
            Ok(directory) => directory,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(StoreError::from(error).into()),
        };
        let mut views = Vec::new();
        for entry in directory.entries().map_err(StoreError::from)? {
            let name = entry.map_err(StoreError::from)?.file_name();
            // Temporary and quarantined files have other names.
            let Some(selector) = name.to_str().and_then(ledger_name) else {
                continue;
            };
            if views.len() == MAX_TEAMS {
                return Err(TeamError::InvalidLedger);
            }
            let ledger = self
                .read_ledger(selector)?
                .ok_or(TeamError::InvalidLedger)?;
            if ledger.owner != *owner {
                return Err(TeamError::Denied);
            }
            views.push(TeamLedgerView {
                grants: ledger
                    .grants
                    .iter()
                    .map(|grant| {
                        Ok(TeamGrantRow {
                            id: grant_id(grant)?,
                            grant: grant.clone(),
                        })
                    })
                    .collect::<TeamResult<_>>()?,
                contributions: ledger
                    .entries
                    .iter()
                    .map(|entry| self.contribution_row(&ledger, entry, now))
                    .collect::<TeamResult<_>>()?,
                team_id: ledger.team_id,
            });
        }
        views.sort_by(|a, b| a.team_id.cmp(&b.team_id));
        Ok(views)
    }

    /// Withdraw one grant by its handle. This only removes authority, so
    /// neither the plan revision, the epoch nor the expiry has to be current.
    ///
    /// The caller holds the current owner's authority through the whole call.
    /// `current` is checked again at the commit.
    pub fn revoke_grant(
        &self,
        handle: &TeamHandle<'_>,
        current: &dyn Fn() -> bool,
    ) -> TeamResult<TeamGrantRow> {
        let selector = ledger_selector(handle.owner, handle.team_id)?;
        let _lock = self.store.lock(&selector)?;
        let mut ledger = self.read_ledger(&selector)?.ok_or(TeamError::Denied)?;
        let ids = ledger
            .grants
            .iter()
            .map(grant_id)
            .collect::<TeamResult<Vec<_>>>()?;
        let index = ids
            .iter()
            .position(|id| *id == handle.id)
            .ok_or(TeamError::Denied)?;
        let grant = &mut ledger.grants[index];
        if grant.revoked || grant.revision != handle.expected {
            return Err(TeamError::Conflict);
        }
        grant.revision = grant.revision.checked_add(1).ok_or(TeamError::Conflict)?;
        grant.revoked = true;
        let grant = grant.clone();
        self.write_ledger_checked(&selector, &ledger, || still_owner(current))?;
        Ok(TeamGrantRow {
            id: handle.id,
            grant,
        })
    }

    /// Stop one contribution by its handle, also after its grant has ended.
    /// Reservations are settled as in [`Self::cancel_admitted`]. If the work
    /// finished first, its unchanged outcome is returned.
    ///
    /// The caller holds the current owner's authority through the whole call.
    /// `current` is checked again at the commit.
    pub fn stop_contribution(
        &self,
        handle: &TeamHandle<'_>,
        actor: ApprovalActor,
        clock: &dyn Clock,
        current: &dyn Fn() -> bool,
    ) -> TeamResult<TeamContributionRow> {
        let selector = ledger_selector(handle.owner, handle.team_id)?;
        let still_current = || still_owner(current);
        let _lock = self.store.lock(&selector)?;
        let mut ledger = self.read_ledger(&selector)?.ok_or(TeamError::Denied)?;
        let ids = ledger
            .entries
            .iter()
            .map(|entry| contribution_id(&entry.request))
            .collect::<TeamResult<Vec<_>>>()?;
        let index = ids
            .iter()
            .position(|id| *id == handle.id)
            .ok_or(TeamError::Denied)?;
        still_current()?;
        let status = self
            .settle(&selector, &mut ledger, index, still_current)?
            .status;
        let open = matches!(
            status,
            ContributionStatus::Admitted | ContributionStatus::Pending
        );
        let revision = status_revision(status);
        if revision == handle.expected && open {
            self.stop(&selector, &mut ledger, index, actor, clock, &still_current)?;
        } else if open || handle.expected.checked_add(1) != Some(revision) {
            return Err(TeamError::Conflict);
        }
        let entry = ledger.entries.get(index).ok_or(TeamError::InvalidLedger)?;
        self.contribution_row(&ledger, entry, clock.now())
    }

    /// One read of the job supplies the status, the work ID and the time.
    fn contribution_row(
        &self,
        ledger: &Ledger,
        entry: &ContributionReceipt,
        now: Timestamp,
    ) -> TeamResult<TeamContributionRow> {
        let job = self.job(entry)?;
        let status = project_job(entry, job.as_ref())?;
        let lease = job.as_ref().and_then(|job| job.lease.as_ref());
        let updated_at = job
            .as_ref()
            .map(|job| match (&job.completion, lease) {
                (Some(completion), _) => completion.completed_at,
                (None, Some(lease)) => lease.heartbeat_at,
                (None, None) => job.submitted_at,
            })
            .filter(|at| *at <= now);
        let outcome = work_outcome(entry, status, job.as_ref())?;
        Ok(TeamContributionRow {
            id: contribution_id(&entry.request)?,
            revision: status_revision(status),
            approval: approval(ledger, &entry.request, now),
            running: status == ContributionStatus::Pending
                && lease.is_some_and(|lease| !lease.is_expired(now)),
            receipt: ContributionReceipt {
                status,
                ..entry.clone()
            },
            work: job.map(|job| job.job.id),
            updated_at,
            output: outcome.output,
            tokens: outcome.tokens,
            wall_secs: outcome.wall_secs,
            open_dependencies: status == ContributionStatus::Admitted
                && self.waits(ledger, &entry.request)?,
        })
    }

    /// The work ID of this contribution, if it was admitted as a job.
    pub fn work_id(&self, request: &ContributionRequest) -> TeamResult<Option<WorkId>> {
        check_request(request)?;
        let id = job_id(request)?;
        match self.jobs.get(&id) {
            Ok(_) => Ok(Some(id)),
            Err(SessionStoreError::JobNotFound { .. }) => Ok(None),
            Err(_) => Err(TeamError::Job),
        }
    }

    /// Observe the exact current authorized input without dispatching it.
    pub fn receipt(
        &self,
        authority: &impl TeamAuthority,
        request: &ContributionRequest,
    ) -> TeamResult<Option<ContributionReceipt>> {
        // The atomic snapshot orders this read against a concurrent grant
        // replacement. An existing Pending entry can be observed while its
        // writer is still running, without creating or acquiring a write lock.
        // A job that is already ahead of this snapshot supplies its outcome.
        self.with_ledger(authority, request, false, |_, ledger, _, _| {
            let Some(row) = matching_receipt(&ledger, request)? else {
                return Ok(None);
            };
            Ok(Some(ContributionReceipt {
                status: self.project(row)?,
                ..row.clone()
            }))
        })
    }

    fn admit_job(
        &self,
        row: &ContributionReceipt,
        workspace_root: &Path,
        now: Timestamp,
    ) -> TeamResult<()> {
        let request = &row.request;
        let tenant = request.recipient.instance.key.scope.tenant.clone();
        let workspace = job_workspace(request)?;
        let (Some(parent), Some(name)) = (workspace_root.parent(), workspace_root.file_name())
        else {
            return Err(TeamError::Denied);
        };
        let registry = WorkspaceRegistry::build(
            parent,
            [WorkspaceRegistration {
                tenant: tenant.clone(),
                workspace: workspace.clone(),
                root: PathBuf::from(name),
            }],
        )
        .map_err(|_| TeamError::Denied)?;
        let resolved = registry
            .resolve(&tenant, &workspace)
            .map_err(|_| TeamError::Denied)?;
        let context = AdmissionContext::new(tenant, job_actor(request)?);
        let intent = JobIntent {
            workspace: workspace.as_str().to_owned(),
            task: job_task(row)?,
        };
        let policy = LocalPolicy {
            context: context.clone(),
            workspace: resolved,
            task: intent.task.clone(),
            kind: worker_kind(request),
            budget: job_budget(request),
        };
        let options = SubmitOptions {
            idempotency_key: Some(occurrence_key(request)?),
            requested_budget: Some(job_budget(request)),
        };
        JobAdmissionService::new(self.jobs.clone(), Arc::new(registry), policy)
            .submit(intent, &options, &context, now)
            .map_err(|_| TeamError::Job)?;
        Ok(())
    }

    /// The job of exactly this entry. Reads one record and creates nothing.
    fn job(&self, row: &ContributionReceipt) -> TeamResult<Option<StoredJob>> {
        let request = &row.request;
        let id = job_id(request)?;
        let job = match self.jobs.get(&id) {
            Ok(job) => job,
            Err(SessionStoreError::JobNotFound { .. }) => return Ok(None),
            Err(_) => return Err(TeamError::Job),
        };
        if job.job.id != id
            || job.input != job_task(row)?
            || job.scope.tenant() != &request.recipient.instance.key.scope.tenant
            || job.scope.submitter() != &job_actor(request)?
            || job.scope.workspace() != &job_workspace(request)?
            || job.job.kind != JobKind::Custom(worker_kind(request).into())
            || job.job.budget != job_budget(request)
            || job.job.retry != job_retry().map_err(|_| TeamError::Job)?
        {
            return Err(TeamError::Conflict);
        }
        Ok(Some(job))
    }

    /// Derive the status from the job, which can be ahead of the ledger after
    /// a crash or while its writer is still running. Entries without a job
    /// keep their status, so an older Pending read is never refunded.
    fn project(&self, row: &ContributionReceipt) -> TeamResult<ContributionStatus> {
        if !matches!(
            row.status,
            ContributionStatus::Admitted | ContributionStatus::Pending
        ) {
            return Ok(row.status);
        }
        project_job(row, self.job(row)?.as_ref())
    }

    /// Bring one ledger entry up to date with its job. Writes only a change.
    fn settle(
        &self,
        selector: &str,
        ledger: &mut Ledger,
        index: usize,
        current: impl FnOnce() -> TeamResult<()>,
    ) -> TeamResult<ContributionReceipt> {
        let row = ledger.entries.get(index).ok_or(TeamError::InvalidLedger)?;
        let status = self.project(row)?;
        if status == row.status {
            return Ok(row.clone());
        }
        self.record(selector, ledger, index, status, current)
    }

    fn record(
        &self,
        selector: &str,
        ledger: &mut Ledger,
        index: usize,
        status: ContributionStatus,
        current: impl FnOnce() -> TeamResult<()>,
    ) -> TeamResult<ContributionReceipt> {
        let row = ledger
            .entries
            .get_mut(index)
            .ok_or(TeamError::InvalidLedger)?;
        row.status = status;
        let receipt = row.clone();
        self.write_ledger_checked(selector, ledger, current)?;
        Ok(receipt)
    }

    fn with_ledger<T>(
        &self,
        authority: &impl TeamAuthority,
        request: &ContributionRequest,
        mutating: bool,
        operation: impl FnOnce(&str, Ledger, Timestamp, &dyn Clock) -> TeamResult<T>,
    ) -> TeamResult<T> {
        check_request(request)?;
        authority.with_current_peer(request, |clock| {
            self.in_ledger(request, mutating, clock, operation)
        })
    }

    /// The part of [`Self::with_ledger`] under the authority of the caller.
    fn in_ledger<T>(
        &self,
        request: &ContributionRequest,
        mutating: bool,
        clock: &dyn Clock,
        operation: impl FnOnce(&str, Ledger, Timestamp, &dyn Clock) -> TeamResult<T>,
    ) -> TeamResult<T> {
        let selector = ledger_selector(&request.issuer.instance.key.scope, &request.team_id)?;
        let _lock = mutating.then(|| self.store.lock(&selector)).transpose()?;
        let ledger = self.read_ledger(&selector)?.ok_or(TeamError::Denied)?;
        let grant = ledger
            .grants
            .iter()
            .find(|grant| matches_approval(grant, request))
            .ok_or(TeamError::Denied)?;
        if grant.revoked {
            return Err(TeamError::Denied);
        }
        let expires_at = grant.expires_at;
        check_deadline(clock, expires_at)?;
        let result = operation(&selector, ledger, expires_at, clock)?;
        // A delayed acknowledgement, replay or read-only lookup must
        // not expose a receipt beyond the grant's disclosure window.
        check_deadline(clock, expires_at)?;
        Ok(result)
    }

    fn read_ledger(&self, selector: &str) -> TeamResult<Option<Ledger>> {
        let Some(bytes) = self.store.read_sidecar(LEDGERS, selector)? else {
            return Ok(None);
        };
        if bytes.len() > MAX_LEDGER_BYTES {
            return Err(TeamError::InvalidLedger);
        }
        let ledger: Ledger = serde_json::from_slice(&bytes)?;
        if ledger.version != VERSION
            || ledger.entries.len() > MAX_ENTRIES
            || ledger.grants.len() > MAX_ENTRIES
            || ledger_selector(&ledger.owner, &ledger.team_id)? != selector
            || reserved(&ledger.entries)? > ledger.team_bytes.get()
        {
            return Err(TeamError::InvalidLedger);
        }
        for (index, grant) in ledger.grants.iter().enumerate() {
            check_grant(grant)?;
            if grant.team_id != ledger.team_id
                || grant.project != ledger.project
                || grant.plan_id != ledger.plan_id
                || grant.plan_revision != ledger.plan_revision
                || grant.issuer.instance.key.scope != ledger.owner
                || grant.team_bytes != ledger.team_bytes
                || ledger.grants[..index]
                    .iter()
                    .any(|prior| same_slot(prior, grant))
            {
                return Err(TeamError::InvalidLedger);
            }
        }
        for (index, row) in ledger.entries.iter().enumerate() {
            let request = &row.request;
            if check_request(request).is_err()
                || request.team_id != ledger.team_id
                || request.project != ledger.project
                || request.plan_id != ledger.plan_id
                || request.plan_revision > ledger.plan_revision
                || request.issuer.instance.key.scope != ledger.owner
                || row.intent != intent_commitment(request)?
                || ledger.entries[..index]
                    .iter()
                    .any(|prior| entry_matches(&prior.request, request))
            {
                return Err(TeamError::InvalidLedger);
            }
        }
        Ok(Some(ledger))
    }

    #[cfg(test)]
    fn write_ledger(&self, selector: &str, ledger: &Ledger) -> TeamResult<()> {
        self.write_ledger_checked(selector, ledger, || Ok(()))
    }

    fn write_ledger_checked(
        &self,
        selector: &str,
        ledger: &Ledger,
        commit_ok: impl FnOnce() -> TeamResult<()>,
    ) -> TeamResult<()> {
        let bytes = serde_json::to_vec(ledger)?;
        if bytes.len() > MAX_LEDGER_BYTES {
            return Err(TeamError::Budget);
        }
        self.store
            .write_sidecar_checked(LEDGERS, selector, &bytes, commit_ok)
    }
}

/// The status of an entry in view of its job, if it has one.
fn project_job(
    row: &ContributionReceipt,
    job: Option<&StoredJob>,
) -> TeamResult<ContributionStatus> {
    let (ContributionStatus::Admitted | ContributionStatus::Pending, Some(job)) = (row.status, job)
    else {
        return Ok(row.status);
    };
    let outcome = job
        .completion
        .as_ref()
        .map(|completion| &completion.outcome);
    match (job.job.state, outcome) {
        (JobState::Ready, None) => Ok(row.status),
        (JobState::Running, None) => Ok(ContributionStatus::Pending),
        (JobState::Completed, Some(JobOutcome::Succeeded { result }))
            if row.request.work.is_some() =>
        {
            Ok(ContributionStatus::Verified {
                evidence: work_evidence(&row.request, result)?,
            })
        }
        (JobState::Failed, Some(JobOutcome::Failed { reason }))
            if row.request.work.is_some() && work_failure(reason) =>
        {
            Ok(ContributionStatus::Failed)
        }
        (JobState::Completed, Some(JobOutcome::Succeeded { result })) => {
            let evidence: ArtifactRead =
                serde_json::from_value(result.clone()).map_err(|_| TeamError::Conflict)?;
            if evidence.digest != row.request.artifact.digest || evidence.bytes > row.reserved_bytes
            {
                return Err(TeamError::Conflict);
            }
            Ok(ContributionStatus::Verified { evidence })
        }
        (JobState::Failed, Some(JobOutcome::Failed { reason }))
            if row.request.work.is_none() && reason == FAILED =>
        {
            Ok(ContributionStatus::Failed)
        }
        (JobState::Cancelled, Some(JobOutcome::Cancelled { reason })) if reason == STOPPED => {
            Ok(ContributionStatus::Cancelled {
                started: row.status == ContributionStatus::Pending || job.lease_epoch != 0,
            })
        }
        _ => Err(TeamError::Conflict),
    }
}

struct LocalPolicy {
    context: AdmissionContext,
    workspace: WorkspaceBinding,
    task: Value,
    kind: &'static str,
    budget: Budget,
}

impl JobAdmissionPolicy for LocalPolicy {
    fn resolve(
        &self,
        context: &AdmissionContext,
        workspace: &WorkspaceBinding,
        task: &Value,
    ) -> Result<ResolvedAdmission, JobAdmissionError> {
        if &self.context != context || &self.workspace != workspace || &self.task != task {
            return Err(JobAdmissionError::PolicyRejected(
                "local contribution scope".into(),
            ));
        }
        Ok(ResolvedAdmission {
            kind: JobKind::Custom(self.kind.into()),
            budget: self.budget.clone(),
            retry: job_retry()?,
            sandbox: SandboxSpec::from_resolved(
                workspace.clone(),
                PermissionSet::from_policy([Permission::ReadWorkspace]),
            ),
        })
    }
}

fn worker_kind(request: &ContributionRequest) -> &'static str {
    if request.work.is_some() { WORK } else { WORKER }
}

fn job_budget(request: &ContributionRequest) -> Budget {
    if let Some(spec) = &request.work {
        return Budget {
            max_tokens: Some(spec.max_tokens.get()),
            max_tool_calls: Some(0),
            max_wall: Some(SignedDuration::from_secs(i64::from(spec.wall_secs.get()))),
        };
    }
    Budget {
        max_tokens: Some(0),
        max_tool_calls: Some(0),
        max_wall: Some(SignedDuration::from_secs(MAX_LEASE_SECS)),
    }
}

fn job_retry() -> Result<RetryPolicy, JobAdmissionError> {
    let delay = SignedDuration::from_secs(1);
    Ok(RetryPolicy::try_new(1, delay, 1.0, delay)?)
}

fn digest(value: &impl Serialize) -> TeamResult<ContentDigest> {
    Ok(ContentDigest::of(&serde_json::to_vec(value)?))
}

// Exactly the fields that make a ledger slot unique. No epoch, artifact or
// grant revision can open a second job for the same occurrence.
fn occurrence_key(request: &ContributionRequest) -> TeamResult<IdempotencyKey> {
    let key = digest(&(
        "harw.team.contribution.occurrence/v1",
        &request.issuer.instance.key.scope,
        &request.team_id,
        &request.project,
        &request.plan_id,
        request.plan_revision,
        &request.step,
        request.contribution_revision,
        request.occurrence,
    ))?;
    IdempotencyKey::parse(&key.to_string()).map_err(|_| TeamError::Job)
}

/// Neither the revision, artifact nor epoch is part of a handle, so it stays
/// the same through the whole life of its slot.
fn grant_id(grant: &PeerReadGrant) -> TeamResult<ContentDigest> {
    digest(&(
        "harw.team.grant/v1",
        &grant.issuer.instance.key.scope,
        &grant.team_id,
        &grant.project,
        &grant.plan_id,
        grant.plan_revision,
        &grant.step,
        grant.contribution_revision,
        grant.occurrence,
    ))
}

fn contribution_id(request: &ContributionRequest) -> TeamResult<ContentDigest> {
    digest(&(
        "harw.team.contribution/v1",
        &request.issuer.instance.key.scope,
        &request.team_id,
        &request.project,
        &request.plan_id,
        request.plan_revision,
        &request.step,
        request.contribution_revision,
        request.occurrence,
    ))
}

/// Derived from the status, because the ledger stores no revision. It rises
/// with every possible transition, and by exactly one when work is stopped.
fn status_revision(status: ContributionStatus) -> NonZeroU64 {
    let step = match status {
        ContributionStatus::CancelledBeforeDispatch | ContributionStatus::Admitted => 0,
        ContributionStatus::Pending | ContributionStatus::Cancelled { started: false } => 1,
        ContributionStatus::Verified { .. }
        | ContributionStatus::Failed
        | ContributionStatus::Cancelled { started: true } => 2,
    };
    NonZeroU64::MIN.saturating_add(step)
}

fn approval(
    ledger: &Ledger,
    request: &ContributionRequest,
    now: Timestamp,
) -> ContributionApproval {
    if ledger.plan_revision > request.plan_revision {
        return ContributionApproval::PlanChanged;
    }
    let grant = ledger.grants.iter().find(|grant| {
        grant.step == request.step
            && grant.contribution_revision == request.contribution_revision
            && grant.occurrence == request.occurrence
    });
    match grant {
        None => ContributionApproval::Missing,
        Some(grant) if grant.revoked => ContributionApproval::Revoked,
        Some(grant) if !matches_approval(grant, request) => ContributionApproval::Missing,
        Some(grant) if grant.expires_at <= now => ContributionApproval::Expired,
        Some(_) => ContributionApproval::Current,
    }
}

fn still_owner(current: &dyn Fn() -> bool) -> TeamResult<()> {
    current().then_some(()).ok_or(TeamError::Denied)
}

fn job_actor(request: &ContributionRequest) -> TeamResult<ApprovalActor> {
    let id = digest(&(
        "harw.team.contribution.actor/v1",
        &request.issuer.instance.key,
    ))?;
    Ok(ApprovalActor::ChannelPeer {
        channel: ChannelId::from_str("personal-uia-local-v1"),
        peer: PeerId::from_str(id.to_string()),
    })
}

fn job_workspace(request: &ContributionRequest) -> TeamResult<WorkspaceId> {
    let id = digest(&(
        "harw.team.contribution.workspace/v1",
        &request.recipient.instance.key,
    ))?;
    Ok(WorkspaceId::from_str(format!("team-{id}")))
}

fn job_id(request: &ContributionRequest) -> TeamResult<WorkId> {
    Ok(idempotent_work_id(
        &request.recipient.instance.key.scope.tenant,
        &job_workspace(request)?,
        &job_actor(request)?,
        &occurrence_key(request)?,
    ))
}

// Commitments only. The task never names an instance, a user or a path.
fn job_task(row: &ContributionReceipt) -> TeamResult<Value> {
    Ok(json!({
        "kind": worker_kind(&row.request),
        "logical_key": occurrence_key(&row.request)?.as_str(),
        "intent": row.intent,
        "evidence": row.request.artifact,
    }))
}

fn check_deadline(clock: &dyn Clock, expires_at: Timestamp) -> TeamResult<()> {
    if clock.now() >= expires_at {
        return Err(TeamError::Denied);
    }
    Ok(())
}

fn check_grant(grant: &PeerReadGrant) -> TeamResult<()> {
    check_pair(&grant.issuer, &grant.recipient)?;
    if PlanId::parse(grant.plan_id.as_str()).is_err()
        || !label(&grant.team_id)
        || !label(&grant.project)
        || !label(grant.step.as_str())
        || grant.artifact.digest.as_bytes() == &[0; 32]
        || grant.artifact.max_bytes.get() > MAX_ARTIFACT_BYTES
        || u64::from(grant.artifact.max_bytes.get()) > grant.team_bytes.get()
        || grant.team_bytes.get() > MAX_TEAM_BYTES
    {
        return Err(TeamError::Denied);
    }
    check_terms(grant)
}

fn check_request(request: &ContributionRequest) -> TeamResult<()> {
    check_pair(&request.issuer, &request.recipient)?;
    if !label(&request.team_id)
        || !label(&request.project)
        || !label(request.step.as_str())
        || PlanId::parse(request.plan_id.as_str()).is_err()
        || request.artifact.digest.as_bytes() == &[0; 32]
        || request.artifact.max_bytes.get() > MAX_ARTIFACT_BYTES
    {
        return Err(TeamError::Denied);
    }
    check_spec(request)
}

/// The explicit case for two instances of one owner on the same coordinator.
/// Remote peer grants refuse such a pair and demand separate coordinators.
fn check_pair(issuer: &TeamPeer, recipient: &TeamPeer) -> TeamResult<()> {
    let (a, b) = (&issuer.instance, &recipient.instance);
    if a.validate().is_err()
        || b.validate().is_err()
        || a.key.scope != b.key.scope
        || a.key.instance_id == b.key.instance_id
        || a.coordinator != b.coordinator
    {
        return Err(TeamError::Denied);
    }
    Ok(())
}

fn matches_approval(grant: &PeerReadGrant, request: &ContributionRequest) -> bool {
    grant.team_id == request.team_id
        && grant.step == request.step
        && grant.contribution_revision == request.contribution_revision
        && grant.occurrence == request.occurrence
        && grant.project == request.project
        && grant.plan_id == request.plan_id
        && grant.plan_revision == request.plan_revision
        && grant.issuer == request.issuer
        && grant.recipient == request.recipient
        && grant.revision == request.grant_revision
        && grant.artifact.digest == request.artifact.digest
        && request.artifact.max_bytes <= grant.artifact.max_bytes
        && matches_terms(grant, request)
}

fn same_slot(a: &PeerReadGrant, b: &PeerReadGrant) -> bool {
    a.step == b.step
        && a.contribution_revision == b.contribution_revision
        && a.occurrence == b.occurrence
}

fn label(input: &str) -> bool {
    !input.is_empty()
        && input.len() <= 96
        && input
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_' | b'.'))
}

fn ledger_selector(scope: &AssistantScope, team: &str) -> TeamResult<String> {
    if !label(team) {
        return Err(TeamError::Denied);
    }
    Ok(ContentDigest::of(&serde_json::to_vec(&("harw.team.ledger/v1", scope, team))?).to_string())
}

/// The selector of a published ledger file.
fn ledger_name(name: &str) -> Option<&str> {
    name.strip_suffix(".json").filter(|selector| {
        selector.len() == 64
            && selector
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn intent_commitment(request: &ContributionRequest) -> TeamResult<ContentDigest> {
    let domain = if request.work.is_some() {
        "harw.team.contribution-work/v1"
    } else {
        "harw.team.verify-artifact/v1"
    };
    Ok(ContentDigest::of(&serde_json::to_vec(&(domain, request))?))
}

fn matching_receipt<'a>(
    ledger: &'a Ledger,
    request: &ContributionRequest,
) -> TeamResult<Option<&'a ContributionReceipt>> {
    let receipt = ledger
        .entries
        .iter()
        .find(|row| entry_matches(&row.request, request));
    if let Some(row) = receipt
        && (row.request != *request || row.intent != intent_commitment(request)?)
    {
        return Err(TeamError::Conflict);
    }
    Ok(receipt)
}

fn entry_index(ledger: &Ledger, request: &ContributionRequest) -> TeamResult<Option<usize>> {
    // Refuse a changed request for an occupied slot before selecting it.
    matching_receipt(ledger, request)?;
    Ok(ledger
        .entries
        .iter()
        .position(|row| entry_matches(&row.request, request)))
}

fn entry_matches(a: &ContributionRequest, b: &ContributionRequest) -> bool {
    a.plan_revision == b.plan_revision
        && a.step == b.step
        && a.contribution_revision == b.contribution_revision
        && a.occurrence == b.occurrence
}

fn reserved(entries: &[ContributionReceipt]) -> TeamResult<u64> {
    entries.iter().try_fold(0_u64, |total, row| {
        let expected = match row.status {
            ContributionStatus::CancelledBeforeDispatch => 0,
            _ => allowance(&row.request)?,
        };
        if row.reserved_bytes != expected {
            return Err(TeamError::InvalidLedger);
        }
        let charge = match row.status {
            ContributionStatus::CancelledBeforeDispatch
            | ContributionStatus::Cancelled { started: false } => 0,
            // The recipient's model has received every artifact. Its evidence
            // describes the stored result.
            ContributionStatus::Verified { evidence }
                if row.request.work.is_some()
                    && (1..=MAX_RESULT_BYTES).contains(&evidence.bytes) =>
            {
                row.reserved_bytes
            }
            ContributionStatus::Verified { evidence }
                if row.request.work.is_none()
                    && evidence.digest == row.request.artifact.digest
                    && evidence.bytes <= row.reserved_bytes =>
            {
                evidence.bytes
            }
            ContributionStatus::Verified { .. } => return Err(TeamError::InvalidLedger),
            // Until an exact read is verified, any part of the allowance may
            // already have been consumed. Keep it charged across restart. An
            // admitted job still holds its reservation.
            ContributionStatus::Admitted
            | ContributionStatus::Pending
            | ContributionStatus::Failed
            | ContributionStatus::Cancelled { started: true } => row.reserved_bytes,
        };
        total
            .checked_add(u64::from(charge))
            .ok_or(TeamError::InvalidLedger)
    })
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod incident_tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn evidence_is_bound_to_its_exact_bytes() -> TestResult {
        let evidence = IncidentEvidence::new(&json!({"withheld": ["conclusion"]}))?;
        let artifact = evidence.artifact();
        assert_eq!(evidence.bytes(), br#"{"withheld":["conclusion"]}"#);
        assert_eq!(artifact.digest, ContentDigest::of(evidence.bytes()));
        assert_eq!(artifact.max_bytes.get() as usize, evidence.bytes().len());
        Ok(())
    }

    #[test]
    fn evidence_which_is_too_large_is_refused() -> TestResult {
        // The quotes count too.
        let most = MAX_INCIDENT_EVIDENCE_BYTES as usize - 2;
        assert!(IncidentEvidence::new(&"x".repeat(most)).is_ok());
        assert!(matches!(
            IncidentEvidence::new(&"x".repeat(most + 1)),
            Err(TeamError::Evidence)
        ));
        Ok(())
    }

    #[test]
    fn only_the_exact_label_names_an_owner() {
        let owner = ContentDigest::of(b"owner");
        let project = incident_project(owner);
        assert!(label(&project) && label(INCIDENT_TEAM));
        assert_eq!(incident_owner(&project), Some(owner));
        let digest = owner.to_string();
        for other in [
            digest.clone(),
            "dod-review-".to_owned(),
            "dod-review-../../etc".to_owned(),
            format!("dod-review-{}", &digest[1..]),
            format!("dod-review-{}", "AB".repeat(32)),
            format!("{project}/x"),
            format!("x{project}"),
        ] {
            assert_eq!(incident_owner(&other), None, "{other}");
        }
    }

    #[test]
    fn the_reserved_team_and_project_belong_together() -> TestResult {
        let project = incident_project(ContentDigest::of(b"owner"));
        assert!(incident_review(INCIDENT_TEAM, &project)?);
        assert!(!incident_review("travel", "harw")?);
        for (team, project) in [(INCIDENT_TEAM, "harw"), ("travel", project.as_str())] {
            assert!(matches!(
                incident_review(team, project),
                Err(TeamError::Denied)
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod asking_tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn only_the_exact_name_leads_to_a_group() {
        let group = ContentDigest::of(b"group");
        for series in [0, 1, u32::MAX] {
            let team = asking_team(group, series);
            assert!(label(&team), "{team}");
            assert_eq!(asking_group(&team), Some((group, series)));
        }
        let digest = group.to_string();
        for other in [
            "travel".to_owned(),
            "harw-ask-".to_owned(),
            format!("harw-ask-{digest}"),
            format!("harw-ask-{digest}-"),
            format!("harw-ask-{digest}-01"),
            format!("harw-ask-{digest}-+1"),
            format!("harw-ask-{digest}-1-1"),
            format!("harw-ask-{}-1", "AB".repeat(32)),
            format!("xharw-ask-{digest}-1"),
            INCIDENT_TEAM.to_owned(),
        ] {
            assert_eq!(asking_group(&other), None, "{other}");
        }
    }

    #[test]
    fn only_the_exact_label_names_an_owner() {
        let owner = ContentDigest::of(b"owner");
        let project = asking_project(owner);
        assert!(label(&project) && label(ASKING_PLAN) && label(ASKING_STEP));
        assert_eq!(asking_owner(&project), Some(owner));
        assert_eq!(incident_owner(&project), None);
        assert_eq!(asking_owner(&incident_project(owner)), None);
        for other in ["uia-ask-", "uia-ask", "uia-ask-../../etc", "harw"] {
            assert_eq!(asking_owner(other), None, "{other}");
        }
    }

    #[test]
    fn the_reserved_team_and_project_belong_together() -> TestResult {
        let digest = ContentDigest::of(b"owner");
        let (team, project) = (asking_team(digest, 0), asking_project(digest));
        assert!(asking(&team, &project)?);
        assert!(!asking("travel", "harw")?);
        for (team, project) in [(team.as_str(), "harw"), ("travel", project.as_str())] {
            assert!(matches!(asking(team, project), Err(TeamError::Denied)));
        }
        Ok(())
    }
}

#[cfg(test)]
mod job_tests {
    //! Real admission service, file-backed leases and restarts at every write.
    use std::{
        cell::Cell,
        fs,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    use harw_protocol::uia::{AssistantInstanceId, AssistantInstanceKey, CoordinatorRef};
    use harw_session_store::JobListQuery;
    use harw_types::{NodeId, TenantId};

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    const UNLIMITED: usize = usize::MAX;

    /// Real time, because the JobStore checks its leases against it. The
    /// grant's expiry is reported once the allowed samples are used up.
    struct Authority {
        issuer: TeamPeer,
        recipient: TeamPeer,
        expires_at: Timestamp,
        samples: AtomicUsize,
        restarted: AtomicBool,
    }

    impl Authority {
        fn allow_samples(&self, samples: usize) {
            self.samples.store(samples, Ordering::SeqCst);
        }

        fn matches(&self, issuer: &TeamPeer, recipient: &TeamPeer) -> bool {
            issuer == &self.issuer && recipient == &self.recipient
        }
    }

    impl Clock for Authority {
        fn now(&self) -> Timestamp {
            match self.samples.load(Ordering::SeqCst) {
                UNLIMITED => Timestamp::now(),
                0 => self.expires_at,
                left => {
                    self.samples.store(left - 1, Ordering::SeqCst);
                    Timestamp::now()
                }
            }
        }
    }

    impl TeamAuthority for Authority {
        fn with_current_owner<T>(
            &self,
            grant: &PeerReadGrant,
            operation: impl FnOnce(&dyn Clock) -> TeamResult<T>,
        ) -> TeamResult<T> {
            if self.restarted.load(Ordering::SeqCst) {
                return Err(TeamError::Denied);
            }
            self.with_settling_owner(grant, operation)
        }

        fn with_current_peer<T>(
            &self,
            request: &ContributionRequest,
            operation: impl FnOnce(&dyn Clock) -> TeamResult<T>,
        ) -> TeamResult<T> {
            if self.restarted.load(Ordering::SeqCst)
                || !self.matches(&request.issuer, &request.recipient)
            {
                return Err(TeamError::Denied);
            }
            operation(self)
        }

        fn with_settling_owner<T>(
            &self,
            grant: &PeerReadGrant,
            operation: impl FnOnce(&dyn Clock) -> TeamResult<T>,
        ) -> TeamResult<T> {
            if !self.matches(&grant.issuer, &grant.recipient) {
                return Err(TeamError::Denied);
            }
            operation(self)
        }
    }

    struct Evidence {
        reads: Cell<u32>,
        available: bool,
    }

    impl ApprovedArtifactReader for Evidence {
        fn verify(&self, evidence: &ApprovedArtifact) -> TeamResult<ArtifactRead> {
            self.reads.set(self.reads.get() + 1);
            if !self.available {
                return Err(TeamError::Evidence);
            }
            Ok(ArtifactRead {
                digest: evidence.digest,
                bytes: 3,
            })
        }
    }

    struct Fixture {
        directory: tempfile::TempDir,
        authority: Authority,
        grant: PeerReadGrant,
        request: ContributionRequest,
        evidence: Evidence,
    }

    impl Fixture {
        /// The current grant is stored. It allows 8 of the team's 10 bytes.
        fn new() -> TestResult<Self> {
            let scope = AssistantScope {
                issuer: NodeId::try_from_str("owner-authority")?,
                issuer_key_fingerprint: [1; 32],
                tenant: TenantId::from_str("tenant"),
                user_id: "operator".into(),
            };
            let peer = |name: &str| -> TestResult<TeamPeer> {
                Ok(TeamPeer {
                    instance: AssistantInstanceRef {
                        key: AssistantInstanceKey {
                            scope: scope.clone(),
                            instance_id: AssistantInstanceId::try_from(name.to_owned())?,
                        },
                        coordinator: CoordinatorRef {
                            node: NodeId::try_from_str("coordinator")?,
                            key_fingerprint: [2; 32],
                            epoch: NonZeroU64::MIN,
                        },
                    },
                    config_revision: NonZeroU64::MIN,
                })
            };
            let grant = PeerReadGrant {
                team_id: "review".into(),
                project: "release-project".into(),
                plan_id: PlanId::parse("release")?,
                plan_revision: RevisionId::new(4),
                step: TaskId::new("verify-evidence"),
                contribution_revision: NonZeroU64::MIN,
                occurrence: NonZeroU64::MIN,
                issuer: peer("first-assistant")?,
                recipient: peer("second-assistant")?,
                artifact: ApprovedArtifact {
                    digest: ContentDigest::of(b"one"),
                    max_bytes: NonZeroU32::new(8).ok_or("test limit")?,
                },
                revision: NonZeroU64::MIN,
                expires_at: Timestamp::now().checked_add(SignedDuration::from_secs(600))?,
                team_bytes: NonZeroU64::new(10).ok_or("test budget")?,
                revoked: false,
                work: None,
            };
            let request = ContributionRequest {
                team_id: grant.team_id.clone(),
                project: grant.project.clone(),
                plan_id: grant.plan_id.clone(),
                plan_revision: grant.plan_revision,
                step: grant.step.clone(),
                contribution_revision: grant.contribution_revision,
                occurrence: grant.occurrence,
                issuer: grant.issuer.clone(),
                recipient: grant.recipient.clone(),
                grant_revision: grant.revision,
                artifact: grant.artifact,
                work: None,
            };
            let fixture = Self {
                directory: tempfile::tempdir()?,
                authority: Authority {
                    issuer: grant.issuer.clone(),
                    recipient: grant.recipient.clone(),
                    expires_at: grant.expires_at,
                    samples: AtomicUsize::new(UNLIMITED),
                    restarted: AtomicBool::new(false),
                },
                grant,
                request,
                evidence: Evidence {
                    reads: Cell::new(0),
                    available: true,
                },
            };
            fs::create_dir(fixture.root())?;
            fixture
                .open()?
                .replace_grant(&fixture.authority, None, &fixture.grant)?;
            Ok(fixture)
        }

        fn root(&self) -> PathBuf {
            self.directory.path().join("evidence")
        }

        fn open(&self) -> TeamResult<TeamContributionStore> {
            TeamContributionStore::open(&self.directory.path().join("ledger"))
        }

        fn submit(&self) -> TeamResult<ContributionReceipt> {
            self.open()?
                .submit(&self.authority, &self.root(), &self.request)
        }

        fn run(&self) -> TeamResult<ContributionReceipt> {
            self.open()?
                .run_admitted(&self.authority, &self.evidence, &self.request)
        }

        fn cancel(&self) -> TeamResult<ContributionReceipt> {
            self.open()?.cancel_admitted(
                &self.authority,
                &self.grant,
                &self.request,
                ApprovalActor::Operator {
                    id: "owner-device".into(),
                },
            )
        }

        fn receipt(&self) -> TestResult<ContributionReceipt> {
            Ok(self
                .open()?
                .receipt(&self.authority, &self.request)?
                .ok_or("missing receipt")?)
        }

        fn stored(&self) -> TestResult<ContributionStatus> {
            Ok(matching_receipt(&self.ledger()?, &self.request)?
                .ok_or("missing entry")?
                .status)
        }

        fn charge(&self) -> TestResult<u64> {
            Ok(reserved(&self.ledger()?.entries)?)
        }

        fn ledger(&self) -> TestResult<Ledger> {
            let selector =
                ledger_selector(&self.grant.issuer.instance.key.scope, &self.grant.team_id)?;
            Ok(self
                .open()?
                .read_ledger(&selector)?
                .ok_or("missing ledger")?)
        }

        fn jobs(&self) -> TestResult<Vec<StoredJob>> {
            Ok(self.open()?.jobs.list(&JobListQuery::default())?.jobs)
        }

        fn scope(&self) -> &AssistantScope {
            &self.grant.issuer.instance.key.scope
        }

        /// The only team of the owner, through a newly opened store.
        fn view(&self, now: Timestamp) -> TestResult<TeamLedgerView> {
            let mut views = self.open()?.ledgers(self.scope(), now)?;
            assert_eq!(views.len(), 1);
            Ok(views.remove(0))
        }

        fn row(&self) -> TestResult<TeamContributionRow> {
            let mut rows = self.view(Timestamp::now())?.contributions;
            assert_eq!(rows.len(), 1);
            Ok(rows.remove(0))
        }

        fn revoke(&self, id: ContentDigest, expected: u64) -> TeamResult<TeamGrantRow> {
            self.open()?
                .revoke_grant(&self.handle(id, expected)?, &|| true)
        }

        fn stop(&self, id: ContentDigest, expected: u64) -> TeamResult<TeamContributionRow> {
            self.open()?.stop_contribution(
                &self.handle(id, expected)?,
                ApprovalActor::Operator {
                    id: "owner-device".into(),
                },
                &harw_types::SystemClock,
                &|| true,
            )
        }

        fn handle(&self, id: ContentDigest, expected: u64) -> TeamResult<TeamHandle<'_>> {
            Ok(TeamHandle {
                owner: self.scope(),
                team_id: &self.grant.team_id,
                id,
                expected: NonZeroU64::new(expected).ok_or(TeamError::Conflict)?,
            })
        }

        fn next_occurrence(&mut self) -> TestResult {
            self.grant.occurrence = NonZeroU64::new(2).ok_or("sibling occurrence")?;
            self.request.occurrence = self.grant.occurrence;
            self.open()?
                .replace_grant(&self.authority, None, &self.grant)?;
            Ok(())
        }
    }

    #[test]
    fn admission_creates_exactly_one_ready_job_without_reading() -> TestResult {
        let fixture = Fixture::new()?;
        let store = fixture.open()?;
        assert!(store.work_id(&fixture.request)?.is_none());
        assert!(matches!(fixture.run(), Err(TeamError::Denied)));
        assert!(matches!(fixture.cancel(), Err(TeamError::Denied)));

        let first = fixture.submit()?;
        assert!(first.status == ContributionStatus::Admitted);
        assert_eq!(first.reserved_bytes, 8);
        let id = store.work_id(&fixture.request)?.ok_or("work id")?;
        let jobs = fixture.jobs()?;
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].job.id, id);
        assert_eq!(jobs[0].job.state, JobState::Ready);
        assert_eq!(jobs[0].job.budget.max_tokens, Some(0));
        let task = serde_json::to_string(&jobs[0].input)?;
        assert!(!task.contains("assistant") && !task.contains("operator"));

        let again = fixture.submit()?;
        assert_eq!(serde_json::to_value(&again)?, serde_json::to_value(&first)?);
        assert_eq!(store.work_id(&fixture.request)?, Some(id));
        assert_eq!(fixture.jobs()?, jobs);
        assert!(matches!(
            store.cancel_before_dispatch(&fixture.authority, &fixture.grant, &fixture.request),
            Err(TeamError::AlreadyStarted)
        ));
        assert_eq!(fixture.charge()?, 8);
        assert_eq!(fixture.evidence.reads.get(), 0);
        Ok(())
    }

    #[test]
    fn a_restarted_worker_reads_once_and_every_replay_is_settled() -> TestResult {
        let fixture = Fixture::new()?;
        fixture.submit()?;
        let verified = fixture.run()?;
        assert!(matches!(
            verified.status,
            ContributionStatus::Verified { evidence } if evidence.bytes == 3
        ));
        for replay in [fixture.run()?, fixture.submit()?, fixture.receipt()?] {
            assert!(replay.status == verified.status);
        }
        assert!(matches!(fixture.cancel(), Err(TeamError::AlreadyStarted)));
        assert_eq!(fixture.evidence.reads.get(), 1);
        assert_eq!(fixture.charge()?, 3);
        assert_eq!(fixture.jobs()?.len(), 1);
        Ok(())
    }

    #[test]
    fn a_failed_read_is_final_and_stays_charged() -> TestResult {
        let mut fixture = Fixture::new()?;
        fixture.evidence.available = false;
        fixture.submit()?;
        assert!(fixture.run()?.status == ContributionStatus::Failed);
        fixture.evidence.available = true;
        assert!(fixture.run()?.status == ContributionStatus::Failed);
        assert!(matches!(fixture.cancel(), Err(TeamError::AlreadyStarted)));
        assert_eq!(fixture.evidence.reads.get(), 1);
        assert_eq!(fixture.charge()?, 8);
        Ok(())
    }

    #[test]
    fn an_admitted_job_can_be_cancelled_after_a_coordinator_restart() -> TestResult {
        let mut fixture = Fixture::new()?;
        fixture.submit()?;
        // Only the settling owner still accepts the original epoch.
        fixture.authority.restarted.store(true, Ordering::SeqCst);
        assert!(matches!(fixture.submit(), Err(TeamError::Denied)));
        assert!(matches!(fixture.run(), Err(TeamError::Denied)));
        let stopped = ContributionStatus::Cancelled { started: false };
        assert!(fixture.cancel()?.status == stopped);
        assert!(fixture.cancel()?.status == stopped);
        fixture.authority.restarted.store(false, Ordering::SeqCst);

        for replay in [fixture.run()?, fixture.submit()?, fixture.receipt()?] {
            assert!(replay.status == stopped);
        }
        assert_eq!(fixture.jobs()?[0].job.state, JobState::Cancelled);
        assert_eq!(fixture.evidence.reads.get(), 0);
        assert_eq!(fixture.charge()?, 0);
        // The released reservation leaves room for another occurrence.
        fixture.next_occurrence()?;
        assert!(fixture.submit()?.status == ContributionStatus::Admitted);
        assert_eq!(fixture.charge()?, 8);
        Ok(())
    }

    #[test]
    fn an_interrupted_attempt_is_never_repeated_or_refunded() -> TestResult {
        // Samples of one run: admission, lease, Pending rename, claim, read
        // returned, completion time, completion rename, settled rename.
        for (samples, reads) in [(3, 0), (4, 1), (5, 1), (6, 1)] {
            let fixture = Fixture::new()?;
            fixture.submit()?;
            fixture.authority.allow_samples(samples);
            assert!(fixture.run().is_err(), "after {samples} samples");
            fixture.authority.allow_samples(UNLIMITED);

            for replay in [fixture.receipt()?, fixture.run()?, fixture.submit()?] {
                assert!(replay.status == ContributionStatus::Pending);
            }
            assert_eq!(fixture.evidence.reads.get(), reads);
            assert_eq!(fixture.charge()?, 8);
            assert_eq!(fixture.jobs()?.len(), 1);

            let stopped = ContributionStatus::Cancelled { started: true };
            assert!(fixture.cancel()?.status == stopped);
            assert!(fixture.run()?.status == stopped);
            assert_eq!(fixture.evidence.reads.get(), reads);
            assert_eq!(fixture.charge()?, 8);
        }
        Ok(())
    }

    #[test]
    fn an_attempt_refused_before_the_boundary_can_still_run_once() -> TestResult {
        for samples in [0, 1, 2] {
            let fixture = Fixture::new()?;
            fixture.submit()?;
            fixture.authority.allow_samples(samples);
            assert!(matches!(fixture.run(), Err(TeamError::Denied)));
            fixture.authority.allow_samples(UNLIMITED);
            assert!(fixture.stored()? == ContributionStatus::Admitted);
            assert_eq!(fixture.evidence.reads.get(), 0);
            assert!(matches!(
                fixture.run()?.status,
                ContributionStatus::Verified { .. }
            ));
            assert_eq!(fixture.evidence.reads.get(), 1);
        }
        Ok(())
    }

    #[test]
    fn a_completed_job_settles_a_ledger_that_was_left_pending() -> TestResult {
        let fixture = Fixture::new()?;
        fixture.submit()?;
        fixture.authority.allow_samples(7);
        assert!(matches!(fixture.run(), Err(TeamError::Denied)));
        fixture.authority.allow_samples(UNLIMITED);
        assert!(fixture.stored()? == ContributionStatus::Pending);
        assert_eq!(fixture.jobs()?[0].job.state, JobState::Completed);

        // Observation reports the proven outcome and leaves the ledger alone.
        assert!(matches!(
            fixture.receipt()?.status,
            ContributionStatus::Verified { .. }
        ));
        assert!(fixture.stored()? == ContributionStatus::Pending);
        assert!(matches!(
            fixture.submit()?.status,
            ContributionStatus::Verified { .. }
        ));
        assert!(matches!(
            fixture.stored()?,
            ContributionStatus::Verified { .. }
        ));
        assert_eq!(fixture.evidence.reads.get(), 1);
        assert_eq!(fixture.charge()?, 3);
        Ok(())
    }

    #[test]
    fn a_reservation_without_its_job_can_be_admitted_or_cancelled() -> TestResult {
        for cancel in [false, true] {
            let fixture = Fixture::new()?;
            // Interrupted between the ledger rename and the job admission.
            fixture.authority.allow_samples(2);
            assert!(matches!(fixture.submit(), Err(TeamError::Denied)));
            fixture.authority.allow_samples(UNLIMITED);
            assert!(fixture.stored()? == ContributionStatus::Admitted);
            assert!(fixture.jobs()?.is_empty());
            assert!(fixture.receipt()?.status == ContributionStatus::Admitted);
            assert!(matches!(fixture.run(), Err(TeamError::Denied)));
            if cancel {
                let stopped = ContributionStatus::Cancelled { started: false };
                assert!(fixture.cancel()?.status == stopped);
                assert!(fixture.submit()?.status == stopped);
                assert!(fixture.jobs()?.is_empty());
                assert_eq!(fixture.charge()?, 0);
            } else {
                assert!(fixture.submit()?.status == ContributionStatus::Admitted);
                assert_eq!(fixture.jobs()?.len(), 1);
                assert_eq!(fixture.charge()?, 8);
            }
            assert_eq!(fixture.evidence.reads.get(), 0);
        }
        Ok(())
    }

    #[test]
    fn an_uncertain_entry_without_a_job_is_never_admitted_or_refunded() -> TestResult {
        let fixture = Fixture::new()?;
        // The synchronous form is interrupted right after its reservation.
        fixture.authority.allow_samples(2);
        assert!(matches!(
            fixture
                .open()?
                .execute(&fixture.authority, &fixture.evidence, &fixture.request),
            Err(TeamError::Denied)
        ));
        fixture.authority.allow_samples(UNLIMITED);
        for replay in [fixture.submit()?, fixture.run()?, fixture.receipt()?] {
            assert!(replay.status == ContributionStatus::Pending);
        }
        assert!(matches!(fixture.cancel(), Err(TeamError::AlreadyStarted)));
        assert!(fixture.jobs()?.is_empty());
        assert_eq!(fixture.evidence.reads.get(), 0);
        assert_eq!(fixture.charge()?, 8);
        Ok(())
    }

    #[test]
    fn jobs_keep_the_exact_request_current_grant_and_team_budget() -> TestResult {
        let mut fixture = Fixture::new()?;
        fixture.submit()?;
        let exact = fixture.request.clone();
        fixture.request.artifact.max_bytes = NonZeroU32::new(7).ok_or("other limit")?;
        assert!(matches!(fixture.submit(), Err(TeamError::Conflict)));
        assert!(matches!(fixture.run(), Err(TeamError::Conflict)));
        assert!(matches!(fixture.cancel(), Err(TeamError::Conflict)));
        fixture.request = exact.clone();

        let grant = fixture.grant.clone();
        fixture.next_occurrence()?;
        assert!(matches!(fixture.submit(), Err(TeamError::Budget)));
        assert_eq!(fixture.jobs()?.len(), 1);

        fixture.request = exact;
        let revoked = PeerReadGrant {
            revision: NonZeroU64::new(2).ok_or("revocation revision")?,
            revoked: true,
            ..grant.clone()
        };
        fixture
            .open()?
            .replace_grant(&fixture.authority, Some(grant.revision), &revoked)?;
        fixture.grant = grant;
        assert!(matches!(fixture.run(), Err(TeamError::Denied)));
        assert!(matches!(fixture.submit(), Err(TeamError::Denied)));
        assert!(matches!(fixture.cancel(), Err(TeamError::Denied)));
        assert_eq!(fixture.evidence.reads.get(), 0);
        Ok(())
    }

    #[test]
    fn a_listing_shows_grants_and_work_under_stable_handles() -> TestResult {
        let fixture = Fixture::new()?;
        assert!(fixture.view(Timestamp::now())?.contributions.is_empty());
        fixture.submit()?;
        // A temporary file beside the ledger is not a team.
        let ledgers = fixture.directory.path().join("ledger").join(LEDGERS);
        fs::write(ledgers.join("unrelated.json"), b"{")?;
        let now = Timestamp::now();
        let first = fixture.view(now)?;
        assert_eq!(first.team_id, "review");
        assert_eq!(first.grants.len(), 1);
        assert!(first.grants[0].grant == fixture.grant);
        let row = &first.contributions[0];
        assert!(row.receipt.status == ContributionStatus::Admitted);
        assert_eq!(row.revision.get(), 1);
        assert_eq!(row.approval, ContributionApproval::Current);
        assert_eq!(row.work, fixture.open()?.work_id(&fixture.request)?);
        assert!(row.work.is_some() && row.updated_at.is_some() && !row.running);

        fixture.run()?;
        let second = fixture.view(Timestamp::now())?;
        assert_eq!(second.grants[0].id, first.grants[0].id);
        assert_eq!(second.contributions[0].id, row.id);
        assert_eq!(second.contributions[0].revision.get(), 3);
        // A time after the check is not reported.
        assert_eq!(
            fixture.view(Timestamp::UNIX_EPOCH)?.contributions[0].updated_at,
            None
        );

        let mut foreign = fixture.scope().clone();
        foreign.user_id = "other".into();
        assert!(fixture.open()?.ledgers(&foreign, now).is_err());
        let handle = TeamHandle {
            owner: &foreign,
            ..fixture.handle(first.grants[0].id, 1)?
        };
        assert!(matches!(
            fixture.open()?.revoke_grant(&handle, &|| true),
            Err(TeamError::Denied)
        ));
        Ok(())
    }

    #[test]
    fn a_grant_is_revoked_by_its_handle_even_after_it_expired() -> TestResult {
        let fixture = Fixture::new()?;
        fixture.submit()?;
        let id = fixture.view(Timestamp::now())?.grants[0].id;
        assert_eq!(
            fixture.view(fixture.grant.expires_at)?.contributions[0].approval,
            ContributionApproval::Expired
        );
        assert!(matches!(
            fixture
                .open()?
                .revoke_grant(&fixture.handle(id, 1)?, &|| false),
            Err(TeamError::Denied)
        ));
        assert!(!fixture.view(Timestamp::now())?.grants[0].grant.revoked);
        // The authority reports the expiry from now on. It is not asked.
        fixture.authority.allow_samples(0);
        let revoked = fixture.revoke(id, 1)?;
        assert!(revoked.grant.revoked && revoked.id == id);
        assert_eq!(revoked.grant.revision.get(), 2);
        fixture.authority.allow_samples(UNLIMITED);
        for expected in [1, 2] {
            assert!(matches!(
                fixture.revoke(id, expected),
                Err(TeamError::Conflict)
            ));
        }
        assert_eq!(fixture.row()?.approval, ContributionApproval::Revoked);
        assert!(matches!(fixture.run(), Err(TeamError::Denied)));
        assert_eq!(fixture.evidence.reads.get(), 0);
        assert_eq!(fixture.charge()?, 8);
        Ok(())
    }

    #[test]
    fn work_can_be_stopped_by_its_handle_after_its_grant_ended() -> TestResult {
        let fixture = Fixture::new()?;
        fixture.submit()?;
        let grant = fixture.view(Timestamp::now())?.grants[0].id;
        fixture.revoke(grant, 1)?;
        let id = fixture.row()?.id;
        assert!(matches!(fixture.stop(grant, 1), Err(TeamError::Denied)));
        assert!(matches!(fixture.stop(id, 2), Err(TeamError::Conflict)));
        let stopped = fixture.stop(id, 1)?;
        assert!(stopped.receipt.status == ContributionStatus::Cancelled { started: false });
        assert_eq!(stopped.revision.get(), 2);
        assert_eq!(fixture.jobs()?[0].job.state, JobState::Cancelled);
        assert_eq!(fixture.charge()?, 0);
        assert_eq!(fixture.evidence.reads.get(), 0);
        // The same stop again reports the recorded outcome.
        assert_eq!(fixture.stop(id, 1)?.revision.get(), 2);
        assert!(matches!(fixture.stop(id, 2), Err(TeamError::Conflict)));
        Ok(())
    }

    #[test]
    fn a_stop_that_comes_too_late_returns_the_unchanged_outcome() -> TestResult {
        let fixture = Fixture::new()?;
        fixture.submit()?;
        fixture.run()?;
        let id = fixture.row()?.id;
        assert!(matches!(fixture.stop(id, 1), Err(TeamError::Conflict)));
        let row = fixture.stop(id, 2)?;
        assert!(matches!(
            row.receipt.status,
            ContributionStatus::Verified { .. }
        ));
        assert_eq!(row.revision.get(), 3);
        assert_eq!(fixture.charge()?, 3);
        assert_eq!(fixture.evidence.reads.get(), 1);
        Ok(())
    }

    #[test]
    fn an_uncertain_entry_without_a_job_is_listed_and_cannot_be_stopped() -> TestResult {
        let fixture = Fixture::new()?;
        fixture.authority.allow_samples(2);
        assert!(
            fixture
                .open()?
                .execute(&fixture.authority, &fixture.evidence, &fixture.request)
                .is_err()
        );
        fixture.authority.allow_samples(UNLIMITED);
        let row = fixture.row()?;
        assert!(row.receipt.status == ContributionStatus::Pending);
        assert!(row.work.is_none() && !row.running && row.updated_at.is_none());
        assert_eq!(row.revision.get(), 2);
        assert!(matches!(
            fixture.stop(row.id, 2),
            Err(TeamError::AlreadyStarted)
        ));
        assert_eq!(fixture.charge()?, 8);
        Ok(())
    }
}
