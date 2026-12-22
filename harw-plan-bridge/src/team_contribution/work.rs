//! Analysis and review by the recipient's own model.
//!
//! The grant names every artifact, the kind and the limits. The request adds
//! the brief. Nothing else reaches the recipient. The work is one job of the
//! private store with the same no-repeat boundary as a verification:
//! [`TeamContributionStore::begin_work`] records `Pending` before the claim,
//! and an attempt that ends without a proven outcome stays charged for ever.
//!
//! The model call runs between `begin_work` and
//! [`TeamContributionStore::finish_work`], so that no lock is held during it.

use std::{
    num::{NonZeroU32, NonZeroU64},
    path::Path,
};

use harw_job_runtime::{BudgetUsage, JobKind, JobOutcome, JobState, LeaseToken, StoredJob};
use harw_protocol::uia::{
    ASSISTANT_CONTRIBUTION_ARTIFACTS, AssistantContributionKind, AssistantContributionSpec,
    AssistantCooperationChange,
};
use harw_session_store::{
    ClaimRequest, CompleteRequest, JobStore, RenewalRequest, SessionStoreError,
};
use harw_types::{ContentDigest, WorkId};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    ApprovedArtifact, ArtifactRead, ContributionReceipt, ContributionRequest, ContributionStatus,
    Ledger, MAX_ARTIFACT_BYTES, MAX_LEDGER_BYTES, PeerReadGrant, TeamAuthority,
    TeamContributionRow, TeamContributionStore, TeamError, TeamResult, check_deadline,
    check_request, contribution_id, entry_index, intent_commitment, job_id, matching_receipt,
};

/// The untrusted text that model work returns.
pub use harw_protocol::uia::AssistantContributionResult as ContributionResult;

pub const MAX_WORK_TOKENS: u64 = 1_000_000;
pub const MAX_WORK_WALL_SECS: u32 = 3600;

pub(super) const WORK: &str = "personal-uia-local-contribution-v1";
/// The measured use is stored with the job.
const WORK_FAILED: &str = "local contribution failed";
/// The use is unknown. The job is charged with the whole allowance.
const WORK_FAILED_UNMETERED: &str = "local contribution failed with unknown use";
const WORK_LEASE_SECS: i64 = 60;
/// Serialized size of a result that uses every limit of [`check_result`].
pub(super) const MAX_RESULT_BYTES: u32 = 64 * 1024;
/// New work leaves this much room, so that open entries can still be settled.
const LEDGER_RESERVE_BYTES: usize = 64 * 1024;

const FINDINGS: (usize, usize) = (16, 1024);
const NOTES: (usize, usize) = (8, 512);
const CHECK_NOTE_BYTES: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReturnSchema {
    /// Findings, limitations, open questions and one check per criterion.
    FindingsV1,
}

/// Part of the owner's grant. It approves one occurrence of model work on the
/// named artifacts within these limits.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkTerms {
    pub kind: AssistantContributionKind,
    /// Beyond the primary artifact of the grant.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<ApprovedArtifact>,
    pub max_tokens: NonZeroU64,
    pub wall_secs: NonZeroU32,
}

/// One bounded assignment. The recipient sees the brief, the criteria and the
/// artifacts, and none of the other fields.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContributionSpec {
    pub request_id: String,
    pub kind: AssistantContributionKind,
    pub return_schema: ReturnSchema,
    pub brief: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub criteria: Vec<String>,
    /// Work of the same team that must be done first. Its results are not
    /// handed on.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependencies: Vec<WorkId>,
    /// Beyond the primary artifact, in the order of the grant.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<ApprovedArtifact>,
    pub max_tokens: NonZeroU64,
    pub wall_secs: NonZeroU32,
    pub deadline: Timestamp,
}

impl PeerReadGrant {
    /// The primary artifact, then those of the work terms.
    pub fn artifacts(&self) -> impl Iterator<Item = &ApprovedArtifact> {
        std::iter::once(&self.artifact).chain(self.work.iter().flat_map(|terms| &terms.artifacts))
    }
}

impl ContributionRequest {
    /// The primary artifact, then those of the assignment.
    pub fn artifacts(&self) -> impl Iterator<Item = &ApprovedArtifact> {
        std::iter::once(&self.artifact).chain(self.work.iter().flat_map(|spec| &spec.artifacts))
    }

    /// The request for the one occurrence that this grant approves.
    pub fn for_grant(grant: &PeerReadGrant, work: Option<Box<ContributionSpec>>) -> Self {
        Self {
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
            work,
        }
    }

    /// The handle of the listed row that stores this request.
    pub fn handle(&self) -> TeamResult<ContentDigest> {
        contribution_id(self)
    }
}

/// The handle that a contribution under this grant has or will have.
pub fn contribution_handle(grant: &PeerReadGrant) -> TeamResult<ContentDigest> {
    ContributionRequest::for_grant(grant, None).handle()
}

/// Shared limits for all model work of one team.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TeamLimit {
    pub max_tokens: u64,
    pub wall_secs: u64,
    pub deadline: Timestamp,
}

impl TeamLimit {
    /// Whether the new work fits beside everything that is used or reserved.
    pub fn admits(&self, rows: &[TeamContributionRow], spec: &ContributionSpec) -> bool {
        let new = (spec.max_tokens.get(), u64::from(spec.wall_secs.get()));
        let total = rows
            .iter()
            .map(TeamContributionRow::reserved_use)
            .try_fold(new, |sum, row| {
                Some((sum.0.checked_add(row.0)?, sum.1.checked_add(row.1)?))
            });
        spec.deadline <= self.deadline
            && total.is_some_and(|(tokens, wall)| {
                tokens <= self.max_tokens && wall <= self.wall_secs
            })
    }
}

impl TeamContributionRow {
    /// Tokens and seconds that count against a [`TeamLimit`]. Open, uncertain
    /// and unmeasured work counts with its whole allowance.
    pub fn reserved_use(&self) -> (u64, u64) {
        let Some(spec) = &self.receipt.request.work else {
            return (0, 0);
        };
        let allowance = (spec.max_tokens.get(), u64::from(spec.wall_secs.get()));
        match self.receipt.status {
            ContributionStatus::CancelledBeforeDispatch
            | ContributionStatus::Cancelled { started: false } => (0, 0),
            ContributionStatus::Verified { .. } | ContributionStatus::Failed => (
                self.tokens.unwrap_or(allowance.0),
                self.wall_secs.unwrap_or(allowance.1),
            ),
            ContributionStatus::Admitted
            | ContributionStatus::Pending
            | ContributionStatus::Cancelled { started: true } => allowance,
        }
    }
}

/// The only permission to make the model call of one contribution. A lost
/// value cannot be obtained again.
#[derive(Clone)]
pub struct StartedWork {
    token: LeaseToken,
    destination: ContentDigest,
    started: Timestamp,
}

impl StartedWork {
    /// Commits to the model destination that was approved at the start.
    pub fn destination(&self) -> &ContentDigest {
        &self.destination
    }

    pub fn started(&self) -> Timestamp {
        self.started
    }
}

/// What the single model call returned.
pub struct WorkReport {
    /// None if there is no usable result.
    pub result: Option<ContributionResult>,
    /// None if the call may have used tokens that nobody measured.
    pub tokens: Option<u64>,
    pub wall_secs: u64,
}

/// The stored success document of a job.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkDone {
    schema: ReturnSchema,
    result: ContributionResult,
    tokens: Option<u64>,
    wall_secs: u64,
}

/// Outcome columns of one [`TeamContributionRow`].
#[derive(Default)]
pub(super) struct WorkOutcome {
    pub(super) output: Option<Box<ContributionResult>>,
    pub(super) tokens: Option<u64>,
    pub(super) wall_secs: Option<u64>,
}

impl TeamContributionStore {
    /// Reserve model work and admit it as a durable job, with the replay rules
    /// of [`Self::submit`]. No artifact is read and no model is called.
    ///
    /// Dependencies, the deadline and `limit` decide on new work only.
    pub fn submit_work(
        &self,
        authority: &impl TeamAuthority,
        workspace_root: &Path,
        request: &ContributionRequest,
        limit: Option<&TeamLimit>,
    ) -> TeamResult<ContributionReceipt> {
        let spec = request.work.as_deref().ok_or(TeamError::Denied)?;
        self.admit(authority, workspace_root, request, |ledger, clock| {
            let now = clock.now();
            let known = work_ids(ledger)?;
            if now >= spec.deadline || spec.dependencies.iter().any(|work| !known.contains(work)) {
                return Err(TeamError::Denied);
            }
            if let Some(limit) = limit {
                let rows = ledger
                    .entries
                    .iter()
                    .map(|entry| self.contribution_row(ledger, entry, now))
                    .collect::<TeamResult<Vec<_>>>()?;
                if !limit.admits(&rows, spec) {
                    return Err(TeamError::Budget);
                }
            }
            Ok(())
        })
    }

    /// Cross the no-repeat boundary of admitted work. None means that there is
    /// nothing to start: another state, an open dependency or a past deadline.
    ///
    /// `destination` commits to the approved model destination. If it fails,
    /// the work stays admitted.
    pub fn begin_work(
        &self,
        authority: &impl TeamAuthority,
        request: &ContributionRequest,
        destination: impl FnOnce() -> TeamResult<ContentDigest>,
    ) -> TeamResult<Option<StartedWork>> {
        let spec = request.work.as_deref().ok_or(TeamError::Denied)?;
        self.with_ledger(
            authority,
            request,
            true,
            |selector, mut ledger, expires_at, clock| {
                let current = || check_deadline(clock, expires_at);
                let index = entry_index(&ledger, request)?.ok_or(TeamError::Denied)?;
                let row = self.settle(selector, &mut ledger, index, current)?;
                if row.status != ContributionStatus::Admitted
                    || clock.now() >= spec.deadline
                    || self.waits(&ledger, request)?
                {
                    return Ok(None);
                }
                let job = self.job(&row)?.ok_or(TeamError::Denied)?;
                if job.job.state != JobState::Ready
                    || job.lease_epoch != 0
                    || clock.now() < job.not_before
                {
                    return Err(TeamError::Denied);
                }
                let destination = destination()?;
                // As in `run_admitted`, the boundary is durable before the
                // claim. An interruption from here on is never repeated.
                self.record(
                    selector,
                    &mut ledger,
                    index,
                    ContributionStatus::Pending,
                    current,
                )?;
                current()?;
                let now = clock.now();
                let claim = self
                    .jobs
                    .claim_exact(
                        &job,
                        &ClaimRequest {
                            worker_id: WORK.into(),
                            lease_ttl: SignedDuration::from_secs(WORK_LEASE_SECS),
                            now,
                        },
                    )
                    .map_err(|_| TeamError::Job)?;
                Ok(Some(StartedWork {
                    token: claim.token,
                    destination,
                    started: now,
                }))
            },
        )
    }

    /// False if the job was only locked for a moment. An error means that the
    /// lease is lost, and the caller has to drop its model call.
    pub fn renew_work(&self, started: &StartedWork) -> TeamResult<bool> {
        match self.jobs.renew(&RenewalRequest {
            token: started.token.clone(),
            now: Timestamp::now(),
        }) {
            Ok(_) => Ok(true),
            Err(SessionStoreError::JobLockContended { .. }) => Ok(false),
            Err(_) => Err(TeamError::Job),
        }
    }

    /// Run `operation` only while exactly this attempt is live and approved.
    /// Reads the ledger and the job without a ledger lock.
    pub fn with_running_work<T>(
        &self,
        authority: &impl TeamAuthority,
        request: &ContributionRequest,
        started: &StartedWork,
        operation: impl FnOnce() -> TeamResult<T>,
    ) -> TeamResult<T> {
        if request.work.is_none() {
            return Err(TeamError::Denied);
        }
        check_request(request)?;
        authority.with_running_peer(request, |clock| {
            self.in_ledger(request, false, clock, |_, ledger, _, clock| {
                let row = matching_receipt(&ledger, request)?.ok_or(TeamError::Denied)?;
                let job = self.job(row)?.ok_or(TeamError::Denied)?;
                if row.status != ContributionStatus::Pending {
                    return Err(TeamError::Job);
                }
                held(&job, started, clock.now())?;
                operation()
            })
        })
    }

    /// Store the only outcome of an attempt. A missing or invalid result, or
    /// use above the limit, is a failure with its true use. Refused once the
    /// work is cancelled or its lease has ended.
    pub fn finish_work(
        &self,
        authority: &impl TeamAuthority,
        request: &ContributionRequest,
        started: &StartedWork,
        report: WorkReport,
    ) -> TeamResult<ContributionReceipt> {
        let spec = request.work.as_deref().ok_or(TeamError::Denied)?;
        check_request(request)?;
        authority.with_running_peer(request, |clock| {
            self.in_ledger(
                request,
                true,
                clock,
                |selector, mut ledger, expires_at, clock| {
                    let current = || check_deadline(clock, expires_at);
                    let index = entry_index(&ledger, request)?.ok_or(TeamError::Denied)?;
                    let row = self.settle(selector, &mut ledger, index, current)?;
                    let job = self.job(&row)?.ok_or(TeamError::Denied)?;
                    if row.status != ContributionStatus::Pending {
                        return Err(TeamError::Job);
                    }
                    held(&job, started, clock.now())?;
                    let WorkReport {
                        result,
                        tokens,
                        wall_secs,
                    } = report;
                    let limit = spec.max_tokens.get();
                    let result = result.filter(|result| {
                        tokens.is_none_or(|used| used <= limit) && check_result(spec, result)
                    });
                    let outcome = match result {
                        Some(result) => JobOutcome::Succeeded {
                            result: serde_json::to_value(WorkDone {
                                schema: spec.return_schema,
                                result,
                                tokens,
                                wall_secs,
                            })?,
                        },
                        None => failure(tokens),
                    };
                    current()?;
                    self.close(
                        started,
                        tokens.unwrap_or(limit),
                        wall_secs,
                        outcome,
                        clock.now(),
                        |deadline| {
                            let now = clock.now();
                            now < deadline && now < expires_at
                        },
                    )?;
                    self.settle(selector, &mut ledger, index, current)
                },
            )
        })
    }

    /// Record that this attempt ended without a result. It needs no grant, so
    /// that work whose authority has ended does not stay uncertain. The lease
    /// is the only proof required, and nothing but a failure can be stored.
    pub fn fail_work(
        &self,
        started: &StartedWork,
        tokens: Option<u64>,
        wall_secs: u64,
    ) -> TeamResult<()> {
        let job = self
            .jobs
            .get(&started.token.work_id)
            .map_err(|_| TeamError::Job)?;
        if job.job.kind != JobKind::Custom(WORK.into()) {
            return Err(TeamError::Job);
        }
        held(&job, started, Timestamp::now())?;
        let limit = job.job.budget.max_tokens.ok_or(TeamError::Job)?;
        self.close(
            started,
            tokens.unwrap_or(limit),
            wall_secs,
            failure(tokens),
            Timestamp::now(),
            |deadline| Timestamp::now() < deadline,
        )
    }

    /// The job of this request, for budget accounting only.
    pub fn work_job(&self, request: &ContributionRequest) -> TeamResult<Option<StoredJob>> {
        check_request(request)?;
        if request.work.is_none() {
            return Err(TeamError::Denied);
        }
        self.job(&ContributionReceipt {
            request: request.clone(),
            intent: intent_commitment(request)?,
            reserved_bytes: 0,
            status: ContributionStatus::Admitted,
        })
    }

    /// The private job store, for budget accounting only. No generic worker
    /// may poll it, because its jobs run under the rules of this ledger.
    pub fn jobs(&self) -> &JobStore {
        &self.jobs
    }

    /// The use is recorded first. A crash in between leaves a charged attempt.
    fn close(
        &self,
        started: &StartedWork,
        tokens: u64,
        wall_secs: u64,
        outcome: JobOutcome,
        completed_at: Timestamp,
        publish: impl FnOnce(Timestamp) -> bool,
    ) -> TeamResult<()> {
        let work = &started.token.work_id;
        self.jobs
            .record_usage(
                work,
                &started.token,
                &BudgetUsage {
                    tokens,
                    wall: SignedDuration::from_secs(i64::try_from(wall_secs).unwrap_or(i64::MAX)),
                    tool_calls: 0,
                },
            )
            .map_err(|_| TeamError::Job)?;
        self.jobs
            .complete_checked(
                work,
                &CompleteRequest {
                    token: started.token.clone(),
                    completed_at,
                    outcome,
                },
                publish,
            )
            .map_err(|_| TeamError::Job)?;
        Ok(())
    }

    /// Whether some work named by this request is not done.
    pub(super) fn waits(
        &self,
        ledger: &Ledger,
        request: &ContributionRequest,
    ) -> TeamResult<bool> {
        let Some(spec) = request
            .work
            .as_deref()
            .filter(|spec| !spec.dependencies.is_empty())
        else {
            return Ok(false);
        };
        let known = work_ids(ledger)?;
        for work in &spec.dependencies {
            let entry = known
                .iter()
                .position(|id| id == work)
                .and_then(|index| ledger.entries.get(index));
            let done = match entry {
                Some(entry) => matches!(self.project(entry)?, ContributionStatus::Verified { .. }),
                None => false,
            };
            if !done {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// The work IDs of all entries, in their order. Also defined for an entry that
/// has no job.
fn work_ids(ledger: &Ledger) -> TeamResult<Vec<WorkId>> {
    ledger
        .entries
        .iter()
        .map(|entry| job_id(&entry.request))
        .collect()
}

fn held(job: &StoredJob, started: &StartedWork, now: Timestamp) -> TeamResult<()> {
    let live = job.job.state == JobState::Running
        && job.completion.is_none()
        && job.cancellation.is_none()
        && job
            .lease
            .as_ref()
            .is_some_and(|lease| lease.matches_token(&started.token) && !lease.is_expired(now));
    live.then_some(()).ok_or(TeamError::Job)
}

fn failure(tokens: Option<u64>) -> JobOutcome {
    let reason = if tokens.is_some() {
        WORK_FAILED
    } else {
        WORK_FAILED_UNMETERED
    };
    JobOutcome::Failed {
        reason: reason.into(),
    }
}

pub(super) fn work_failure(reason: &str) -> bool {
    reason == WORK_FAILED || reason == WORK_FAILED_UNMETERED
}

/// The older entry points never touch model work.
pub(super) fn verify_only(request: &ContributionRequest) -> TeamResult<()> {
    if request.work.is_some() {
        return Err(TeamError::Denied);
    }
    Ok(())
}

/// The bytes that a request reserves. At most eight artifacts fit in u32.
pub(super) fn allowance(request: &ContributionRequest) -> TeamResult<u32> {
    request
        .artifacts()
        .try_fold(0_u32, |sum, artifact| {
            sum.checked_add(artifact.max_bytes.get())
        })
        .ok_or(TeamError::InvalidLedger)
}

pub(super) fn check_headroom(ledger: &Ledger, request: &ContributionRequest) -> TeamResult<()> {
    if request.work.is_some()
        && serde_json::to_vec(ledger)?.len() > MAX_LEDGER_BYTES - LEDGER_RESERVE_BYTES
    {
        return Err(TeamError::Budget);
    }
    Ok(())
}

fn artifacts_valid<'a>(artifacts: impl Iterator<Item = &'a ApprovedArtifact>) -> bool {
    let artifacts = artifacts.collect::<Vec<_>>();
    artifacts.len() <= ASSISTANT_CONTRIBUTION_ARTIFACTS
        && artifacts.iter().enumerate().all(|(index, artifact)| {
            artifact.digest.as_bytes() != &[0; 32]
                && artifact.max_bytes.get() <= MAX_ARTIFACT_BYTES
                && !artifacts[..index]
                    .iter()
                    .any(|other| other.digest == artifact.digest)
        })
}

fn limits_valid(max_tokens: NonZeroU64, wall_secs: NonZeroU32) -> bool {
    max_tokens.get() <= MAX_WORK_TOKENS && wall_secs.get() <= MAX_WORK_WALL_SECS
}

pub(super) fn check_terms(grant: &PeerReadGrant) -> TeamResult<()> {
    let Some(terms) = &grant.work else {
        return Ok(());
    };
    let bytes = grant
        .artifacts()
        .map(|artifact| u64::from(artifact.max_bytes.get()))
        .try_fold(0_u64, u64::checked_add);
    if terms.kind == AssistantContributionKind::VerifyArtifact
        || !artifacts_valid(grant.artifacts())
        || bytes.is_none_or(|bytes| bytes > grant.team_bytes.get())
        || !limits_valid(terms.max_tokens, terms.wall_secs)
    {
        return Err(TeamError::Denied);
    }
    Ok(())
}

/// The text rules are those of the public protocol, so that every stored
/// request can also be shown there.
pub(super) fn check_spec(request: &ContributionRequest) -> TeamResult<()> {
    let Some(spec) = &request.work else {
        return Ok(());
    };
    let change = AssistantCooperationChange::RequestContribution {
        request_id: spec.request_id.clone(),
        group: request.team_id.clone(),
        // Not part of a stored request. Any well-formed handle will do.
        grant: ContentDigest::of(b"harw.team.contribution-check/v1").to_string(),
        grant_revision: request.grant_revision,
        recipient: request.recipient.instance.key.instance_id.clone(),
        kind: spec.kind,
        spec: Box::new(AssistantContributionSpec {
            brief: spec.brief.clone(),
            criteria: spec.criteria.clone(),
            dependencies: spec.dependencies.clone(),
            artifacts: request
                .artifacts()
                .map(|artifact| artifact.digest)
                .collect(),
            max_tokens: spec.max_tokens,
            wall_secs: spec.wall_secs,
            deadline: spec.deadline,
        }),
    };
    if spec.kind == AssistantContributionKind::VerifyArtifact
        || !artifacts_valid(request.artifacts())
        || !limits_valid(spec.max_tokens, spec.wall_secs)
        || change.validate().is_err()
    {
        return Err(TeamError::Denied);
    }
    Ok(())
}

/// The primary artifact is compared by the caller.
pub(super) fn matches_terms(grant: &PeerReadGrant, request: &ContributionRequest) -> bool {
    match (&grant.work, &request.work) {
        (None, None) => true,
        (Some(terms), Some(spec)) => {
            terms.kind == spec.kind
                && terms.artifacts.len() == spec.artifacts.len()
                && terms
                    .artifacts
                    .iter()
                    .zip(&spec.artifacts)
                    .all(|(granted, asked)| {
                        granted.digest == asked.digest && asked.max_bytes <= granted.max_bytes
                    })
                && spec.max_tokens <= terms.max_tokens
                && spec.wall_secs <= terms.wall_secs
                && spec.deadline <= grant.expires_at
        }
        _ => false,
    }
}

/// Whether a result answers every criterion of the request exactly once, says
/// anything at all and keeps the text rules of the public protocol. A looser
/// rule here would make a whole listing unreadable there.
pub fn check_result(spec: &ContributionSpec, result: &ContributionResult) -> bool {
    let said =
        result.findings.len() + result.limitations.len() + result.open_questions.len() > 0;
    said
        && texts(&result.findings, FINDINGS)
        && texts(&result.limitations, NOTES)
        && texts(&result.open_questions, NOTES)
        && result.checks.len() == spec.criteria.len()
        && spec.criteria.iter().all(|criterion| {
            result
                .checks
                .iter()
                .filter(|check| check.criterion == *criterion)
                .count()
                == 1
        })
        && result.checks.iter().all(|check| {
            check
                .note
                .as_deref()
                .is_none_or(|note| text(note, CHECK_NOTE_BYTES))
        })
}

fn texts(rows: &[String], (count, bytes): (usize, usize)) -> bool {
    rows.len() <= count && rows.iter().all(|row| text(row, bytes))
}

/// Not blank, no control characters except line break and tab, and nothing
/// that changes the direction of the surrounding text.
fn text(value: &str, bytes: usize) -> bool {
    value.len() <= bytes
        && !value.trim().is_empty()
        && !value.chars().any(|ch| {
            (ch.is_control() && !matches!(ch, '\n' | '\t'))
                || matches!(
                    ch,
                    '\u{061c}'
                        | '\u{200e}'..='\u{200f}'
                        | '\u{2028}'..='\u{202e}'
                        | '\u{2066}'..='\u{206f}'
                )
        })
}

fn result_evidence(result: &ContributionResult) -> TeamResult<ArtifactRead> {
    let bytes = serde_json::to_vec(result)?;
    let size = u32::try_from(bytes.len())
        .ok()
        .filter(|size| (1..=MAX_RESULT_BYTES).contains(size))
        .ok_or(TeamError::Conflict)?;
    Ok(ArtifactRead {
        digest: ContentDigest::of(&bytes),
        bytes: size,
    })
}

fn read_done(request: &ContributionRequest, stored: &Value) -> TeamResult<WorkDone> {
    let spec = request.work.as_deref().ok_or(TeamError::Conflict)?;
    let done: WorkDone = serde_json::from_value(stored.clone()).map_err(|_| TeamError::Conflict)?;
    if done.schema != spec.return_schema
        || done.tokens.is_some_and(|used| used > spec.max_tokens.get())
        || !check_result(spec, &done.result)
    {
        return Err(TeamError::Conflict);
    }
    Ok(done)
}

pub(super) fn work_evidence(
    request: &ContributionRequest,
    stored: &Value,
) -> TeamResult<ArtifactRead> {
    result_evidence(&read_done(request, stored)?.result)
}

/// The recorded outcome of a row with this projected status.
pub(super) fn work_outcome(
    entry: &ContributionReceipt,
    status: ContributionStatus,
    job: Option<&StoredJob>,
) -> TeamResult<WorkOutcome> {
    if entry.request.work.is_none() {
        // A verification calls no model. Its time is not recorded.
        return Ok(WorkOutcome {
            tokens: Some(0),
            ..WorkOutcome::default()
        });
    }
    let outcome = job
        .and_then(|job| job.completion.as_ref())
        .map(|completion| &completion.outcome);
    match status {
        ContributionStatus::CancelledBeforeDispatch
        | ContributionStatus::Admitted
        | ContributionStatus::Cancelled { started: false } => Ok(WorkOutcome {
            output: None,
            tokens: Some(0),
            wall_secs: Some(0),
        }),
        ContributionStatus::Pending | ContributionStatus::Cancelled { started: true } => {
            Ok(WorkOutcome::default())
        }
        ContributionStatus::Verified { evidence } => {
            let Some(JobOutcome::Succeeded { result }) = outcome else {
                return Err(TeamError::Conflict);
            };
            let done = read_done(&entry.request, result)?;
            if result_evidence(&done.result)? != evidence {
                return Err(TeamError::Conflict);
            }
            Ok(WorkOutcome {
                output: Some(Box::new(done.result)),
                tokens: done.tokens,
                wall_secs: Some(done.wall_secs),
            })
        }
        ContributionStatus::Failed => {
            let (Some(JobOutcome::Failed { reason }), Some(job)) = (outcome, job) else {
                return Err(TeamError::Conflict);
            };
            if !work_failure(reason) {
                return Err(TeamError::Conflict);
            }
            Ok(WorkOutcome {
                output: None,
                tokens: (reason == WORK_FAILED).then_some(job.job.usage.tokens),
                wall_secs: u64::try_from(job.job.usage.wall.as_secs()).ok(),
            })
        }
    }
}

#[cfg(test)]
mod tests;
