//! Project a final, fenced read-only cycle without creating a second ledger.
//! Both callers first resolve the original occurrence and a live observer.
//!
//! The owner's decision on one exact result lives in its own sidecar. It
//! changes no job, plan, grant, notice or message.

use std::{io, num::NonZeroU64, path::Path};

use harw_job_runtime::{JobDisposition, JobKind, JobOutcome, JobState, StoredJob};
use harw_job_store::{RecordStore, StoreError};
use harw_plan_bridge::{
    CYCLE_RECORD_SCHEMA, CycleRecord, CycleRunOutcome, CycleStore, CycleTerminal,
    INTENT_CYCLE_JOB_KIND,
    cycle_job::{IntentCycleJobInput, needs_personal_launcher},
    job_outcome,
    team_contribution::{
        ContributionResult, ContributionStatus, TeamContributionRow, TeamContributionStore,
    },
    trigger_cycle::PersonalTriggerCycles,
};
use harw_protocol::uia::{
    ASSISTANT_DECISION_HISTORY, ASSISTANT_DECISION_NOTE_BYTES, AssistantContributionCheck,
    AssistantCycleResult, AssistantDecisionRecord, AssistantInstanceKey, AssistantResultContent,
    AssistantResultDecision, AssistantResultDecisionChange, AssistantResultGap as Gap,
    AssistantResultReference, AssistantResultTarget,
};
#[cfg(feature = "onion-internal-probe")]
use harw_protocol::uia::{AssistantContributionKind, AssistantInstanceId, AssistantWorkState};
use harw_session_host::{HostError, uia_catalog::PersonalUiaRecord};
use harw_session_store::{
    ApprovalStore, JobStore, SessionStoreError, TriggerAdmissionStore,
    trigger::{TriggerJobState, TriggerJobStatus},
};
#[cfg(feature = "onion-internal-probe")]
use harw_types::NodeId;
use harw_types::{ApprovalActor, ContentDigest, WorkId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

#[cfg(feature = "onion-internal-probe")]
use crate::personal_uia_team::peer;
use crate::{
    personal_uia_cycle::{recover_owner_status, trigger_key},
    personal_uia_grant::Target,
    personal_uia_provision::open_private,
};

const DECISIONS: &str = "personal-result-decisions";
const DECISIONS_VERSION: u32 = 1;
const MAX_DECISIONS_BYTES: usize = 32 * 1024;
/// The current decision and every superseded one that is still shown.
const MAX_DECISIONS: usize = 1 + ASSISTANT_DECISION_HISTORY;

fn unavailable() -> HostError {
    HostError::Storage("A verified Personal UIA result is unavailable".into())
}

/// Only a successful terminal row has a completion proposal. Other states
/// remain individually observable, including blocked jobs and cancellations.
pub(crate) fn verified(
    jobs: &JobStore,
    status: &TriggerJobStatus,
) -> Result<Option<AssistantCycleResult>, HostError> {
    Ok(verified_checkpoint(jobs, status)?.map(|(result, _)| result))
}

fn verified_checkpoint(
    jobs: &JobStore,
    status: &TriggerJobStatus,
) -> Result<Option<(AssistantCycleResult, ContentDigest)>, HostError> {
    if status.state != TriggerJobState::Completed && status.disposition != JobDisposition::Succeeded
    {
        return Ok(None);
    }
    let job = jobs.get(&status.work_id).map_err(|_| unavailable())?;
    if !matches_completed_attempt(status, &job) {
        return Err(unavailable());
    }
    let store = CycleStore::open_existing_in_job_root(jobs.root())
        .map_err(|_| unavailable())?
        .ok_or_else(unavailable)?;
    let cycle = store
        .load(status.work_id.as_str())
        .map_err(|_| unavailable())?;
    let (result, digest) = project(&job, &cycle).ok_or_else(unavailable)?;
    // A replacement row can never inherit a prior completion. Reading a
    // result does not advance observation or delivery cursors.
    if jobs.get(&status.work_id).map_err(|_| unavailable())? != job {
        return Err(unavailable());
    }
    Ok(digest.map(|digest| (result, digest)))
}

fn matches_completed_attempt(status: &TriggerJobStatus, job: &StoredJob) -> bool {
    status.state == TriggerJobState::Completed
        && status.disposition == JobDisposition::Succeeded
        && status.revision != 0
        && job.job.id == status.work_id
        && job.revision == status.revision
        && job.job.updated_at == status.updated_at
        && job.job.state == JobState::Completed
        && job.disposition() == status.disposition
        && job.lease.is_none()
        && job.cancellation.is_none()
        && job
            .completion
            .as_ref()
            .is_some_and(|completion| completion.completed_at == status.updated_at)
}

fn project(
    job: &StoredJob,
    cycle: &CycleRecord,
) -> Option<(AssistantCycleResult, Option<ContentDigest>)> {
    let input = IntentCycleJobInput::from_job(job).ok()?;
    let checkpoint = &cycle.checkpoint;
    if input.tenant.as_ref() != Some(job.scope.tenant())
        || input.intent_id != format!("intent-{}", job.job.id.as_str())
        || cycle.schema_version != CYCLE_RECORD_SCHEMA
        || cycle.work_id != job.job.id
        || cycle.cycle_id != input.cycle_id
        || cycle.in_flight.is_some()
        || checkpoint.fence.epoch != job.lease_epoch
    {
        return None;
    }
    let plan = input.spec.plan(&input.intent_id).ok()?;
    let verified_criteria = plan.verified_criteria_at_completion(checkpoint)?;
    let JobOutcome::Succeeded {
        result: mut expected,
    } = job_outcome(
        &cycle.cycle_id,
        Ok(CycleRunOutcome::Terminal {
            terminal: CycleTerminal::CompletionProposed,
            checkpoint: checkpoint.clone(),
        }),
    )
    else {
        return None;
    };
    let JobOutcome::Succeeded { result: actual } = &job.completion.as_ref()?.outcome else {
        return None;
    };
    let digest = if actual == &expected {
        Some(serde_json::from_value(expected.as_object_mut()?.remove("checkpoint_digest")?).ok()?)
    } else {
        // Older completions can still show their lifecycle, but lack an exact
        // checkpoint commitment and cannot authorize a verified result.
        expected.as_object_mut()?.remove("checkpoint_digest")?;
        if actual != &expected {
            return None;
        }
        None
    };
    Some((
        AssistantCycleResult {
            attempt_epoch: NonZeroU64::new(job.lease_epoch)?,
            sequence: NonZeroU64::new(checkpoint.fence.sequence)?,
            verified_criteria,
            requires_owner_acceptance: true,
        },
        digest,
    ))
}

/// Called under the exact local owner's membership and catalog guards for
/// both preview and confirmation. No submission, transcript or artifact text
/// is carried to the selected model by this operation.
pub(crate) fn fact_body(
    home: &Path,
    target: &Target,
    trigger: &WorkId,
    work: &WorkId,
) -> Result<String, HostError> {
    Ok(reviewed_cycle(home, target, trigger, work)?.0)
}

/// Return the counts and the authenticated text from the same fenced read.
/// Neither callers nor reflection candidates get to supply verified counts.
pub(crate) fn reviewed_cycle(
    home: &Path,
    target: &Target,
    trigger: &WorkId,
    work: &WorkId,
) -> Result<(String, AssistantCycleResult), HostError> {
    crate::personal_uia_cycle::require_local_writer(target)?;
    let profile = harw_home::profile_dir(home, target.profile_name()).map_err(|_| unavailable())?;
    let directory = target.instance_dir();
    let approvals = ApprovalStore::new(&directory);
    let triggers = TriggerAdmissionStore::new(&directory);
    let jobs = JobStore::new(&profile);
    let cycles = PersonalTriggerCycles::new(&approvals, &triggers, &jobs);
    let key = trigger_key(target.record(), trigger.clone())?;
    let status = recover_owner_status(home, &cycles, &triggers, &jobs, &key, work)?;
    let (result, checkpoint_digest) =
        verified_checkpoint(&jobs, &status)?.ok_or_else(unavailable)?;
    let reference = cycle_reference(
        target.record(),
        trigger,
        work,
        status.revision,
        checkpoint_digest,
        result,
    )?;
    Ok((report(reference, result), result))
}

/// Commits to one exact verified result. Never change the field order.
fn cycle_reference(
    record: &PersonalUiaRecord,
    trigger: &WorkId,
    work: &WorkId,
    revision: u64,
    checkpoint: ContentDigest,
    result: AssistantCycleResult,
) -> Result<ContentDigest, HostError> {
    digest(&(
        "harw.personal-uia.reviewed-result/v1",
        &record.instance,
        &record.canonical_session,
        trigger,
        work,
        revision,
        checkpoint,
        result,
    ))
}

fn digest(value: &impl Serialize) -> Result<ContentDigest, HostError> {
    serde_json::to_vec(value)
        .map(|bytes| ContentDigest::of(&bytes))
        .map_err(|_| unavailable())
}

// Only internal rendering and its cross-module disclosure regression test use this.
pub(crate) fn report(reference: ContentDigest, result: AssistantCycleResult) -> String {
    format!(
        "Read-only cycle receipt {reference}.\nAttempt epoch {}, checkpoint {}. \
         All {} acceptance checks were independently verified at the recorded checkpoint. \
         The worker proposed completion. Owner acceptance remains outstanding.\n",
        result.attempt_epoch, result.sequence, result.verified_criteria,
    )
}

/// One verified result that the owner can decide on.
pub(crate) struct Decidable {
    pub(crate) target: AssistantResultTarget,
    pub(crate) reference: AssistantResultReference,
    /// None if the text cannot be shown. The result stays decidable.
    pub(crate) content: Option<AssistantResultContent>,
    pub(crate) updated_at: Option<Timestamp>,
}

/// `Ok(None)` means that there is no verified result. A source that cannot be
/// read is an error, never an absent result. For a result from another server
/// the caller has proven the owner's approving device, see [`peer_result`].
pub(crate) fn decidable(
    remote_dir: &Path,
    instance_dir: &Path,
    jobs: &JobStore,
    record: &PersonalUiaRecord,
    target: &AssistantResultTarget,
) -> Result<Option<Decidable>, HostError> {
    match target {
        AssistantResultTarget::Cycle { trigger, work } => {
            decidable_cycle(instance_dir, jobs, record, trigger, work)
        }
        AssistantResultTarget::Contribution { work } => {
            decidable_contribution(remote_dir, record, work)
        }
        AssistantResultTarget::Peer { work } => Ok(peer_result(remote_dir, record, work)?.ok()),
    }
}

fn decidable_cycle(
    instance_dir: &Path,
    jobs: &JobStore,
    record: &PersonalUiaRecord,
    trigger: &WorkId,
    work: &WorkId,
) -> Result<Option<Decidable>, HostError> {
    let triggers = TriggerAdmissionStore::new(instance_dir);
    let key = trigger_key(record, trigger.clone())?;
    let Some(schedule) = triggers.get(&key).map_err(|_| unavailable())? else {
        return Ok(None);
    };
    if schedule.occurrence_id().as_ref() != Some(work) {
        return Ok(None);
    }
    let job = match jobs.get(work) {
        Ok(job) => job,
        Err(SessionStoreError::JobNotFound { .. }) => return Ok(None),
        Err(_) => return Err(unavailable()),
    };
    let kind = JobKind::Custom(INTENT_CYCLE_JOB_KIND.to_owned());
    if job.scope.tenant() != &key.tenant
        || job.job.kind != kind
        || !matches!(job.scope.submitter(), ApprovalActor::Operator { id } if !id.trim().is_empty())
    {
        return Ok(None);
    }
    let read = if needs_personal_launcher(&job) {
        TriggerAdmissionStore::read_existing_single_attempt_job
    } else {
        TriggerAdmissionStore::read_existing_job
    };
    let Some(status) =
        read(&triggers, &schedule, &job.scope, &kind, work, jobs).map_err(|_| unavailable())?
    else {
        return Ok(None);
    };
    // An older completion without a checkpoint commitment has no result.
    let Some((result, checkpoint)) = verified_checkpoint(jobs, &status)? else {
        return Ok(None);
    };
    if job.revision != status.revision {
        return Err(unavailable());
    }
    let reference = AssistantResultReference {
        digest: cycle_reference(record, trigger, work, status.revision, checkpoint, result)?,
        revision: NonZeroU64::new(status.revision).ok_or_else(unavailable)?,
    };
    let input = IntentCycleJobInput::from_job(&job).map_err(|_| unavailable())?;
    Ok(Some(Decidable {
        target: AssistantResultTarget::Cycle {
            trigger: trigger.clone(),
            work: work.clone(),
        },
        reference,
        content: cycle_content(
            &input.spec.objective,
            input.spec.acceptance.keys().map(String::as_str),
            result,
        ),
        updated_at: Some(status.updated_at),
    }))
}

/// Only the owner's objective and the names of the checks. Read targets,
/// expected values, claims and the workspace stay on the host.
fn cycle_content<'a>(
    objective: &str,
    criteria: impl Iterator<Item = &'a str>,
    result: AssistantCycleResult,
) -> Option<AssistantResultContent> {
    let mut names: Vec<String> = Vec::new();
    for name in criteria {
        let name = shown(name, 256, false)?;
        if names.len() == 32 || names.contains(&name) {
            return None;
        }
        names.push(name);
    }
    Some(AssistantResultContent::Cycle {
        objective: shown(objective, 8192, true)?,
        criteria: names,
        attempt_epoch: result.attempt_epoch,
        sequence: result.sequence,
        verified_criteria: result.verified_criteria,
    })
}

fn decidable_contribution(
    remote_dir: &Path,
    record: &PersonalUiaRecord,
    work: &WorkId,
) -> Result<Option<Decidable>, HostError> {
    let mut found = received_rows(remote_dir, record)?
        .into_iter()
        .filter(|row| row.work.as_ref() == Some(work));
    let Some(row) = found.next() else {
        return Ok(None);
    };
    if found.next().is_some() {
        return Err(unavailable());
    }
    contribution_result(record, &row, work)
}

fn contribution_result(
    record: &PersonalUiaRecord,
    row: &TeamContributionRow,
    work: &WorkId,
) -> Result<Option<Decidable>, HostError> {
    let ContributionStatus::Verified { evidence } = row.receipt.status else {
        return Ok(None);
    };
    let request = &row.receipt.request;
    let reference = AssistantResultReference {
        digest: digest(&(
            "harw.personal-uia.reviewed-contribution/v1",
            &record.instance,
            row.id,
            row.receipt.intent,
            evidence.digest,
            &row.output,
        ))?,
        revision: request.contribution_revision,
    };
    let from = request.recipient.instance.key.instance_id.clone();
    let content = match &row.output {
        None => Some(AssistantResultContent::Contribution { from, output: None }),
        Some(output) => shown_output(output).map(|output| AssistantResultContent::Contribution {
            from,
            output: Some(Box::new(output)),
        }),
    };
    Ok(Some(Decidable {
        target: AssistantResultTarget::Contribution { work: work.clone() },
        reference,
        content,
        updated_at: row.updated_at,
    }))
}

/// Contributions that this exact assistant requested. The ledger belongs to
/// the owner and also names their other assistants.
fn received_rows(
    remote_dir: &Path,
    record: &PersonalUiaRecord,
) -> Result<Vec<TeamContributionRow>, HostError> {
    let scope = &record.instance.scope;
    let owner = digest(&("harw.team.owner/v1", scope))?;
    let path = remote_dir
        .join("personal-uia-teams")
        .join(owner.to_string())
        .join("ledger");
    match open_private(&path) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(unavailable()),
    }
    let views = TeamContributionStore::open_existing(&path)
        .and_then(|store| store.ledgers(scope, Timestamp::now()))
        .map_err(|_| unavailable())?;
    Ok(views
        .into_iter()
        .flat_map(|view| view.contributions)
        .filter(|row| row.receipt.request.issuer.instance.key == record.instance)
        .collect())
}

/// Verified contributions received by this assistant.
pub(crate) struct Received {
    pub(crate) results: Vec<Decidable>,
    /// A verified contribution without a job cannot be named by a target.
    pub(crate) partial: bool,
}

/// All of them from one read of the ledger.
pub(crate) fn received(
    remote_dir: &Path,
    record: &PersonalUiaRecord,
) -> Result<Received, HostError> {
    let mut received = Received {
        results: Vec::new(),
        partial: false,
    };
    for row in received_rows(remote_dir, record)? {
        match &row.work {
            Some(work) => received
                .results
                .extend(contribution_result(record, &row, work)?),
            None => {
                received.partial |=
                    matches!(row.receipt.status, ContributionStatus::Verified { .. });
            }
        }
    }
    Ok(received)
}

fn unshowable(ch: char, multiline: bool) -> bool {
    (ch.is_control() && !(multiline && matches!(ch, '\n' | '\t')))
        || matches!(
            ch,
            '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{206f}'
        )
}

/// Plain bounded text without control or direction characters. None if
/// nothing readable is left.
pub(crate) fn shown(text: &str, max: usize, multiline: bool) -> Option<String> {
    const CUT: &str = "…";
    let mut clean: String = text
        .chars()
        .map(|ch| if unshowable(ch, multiline) { ' ' } else { ch })
        .collect();
    if clean.len() > max {
        let mut end = max.saturating_sub(CUT.len());
        while !clean.is_char_boundary(end) {
            end -= 1;
        }
        clean.truncate(end);
        clean.push_str(CUT);
    }
    (!clean.trim().is_empty()).then_some(clean)
}

fn shown_rows(rows: &[String], count: usize, max: usize) -> Option<Vec<String>> {
    if rows.len() > count {
        return None;
    }
    rows.iter().map(|row| shown(row, max, true)).collect()
}

/// The analysis or review that an assistant on another server did for this
/// one, or why it has no readable result. The caller has proven the owner's
/// approving device. Takes no lock and starts nothing.
#[cfg(feature = "onion-internal-probe")]
pub(crate) fn peer_result(
    remote_dir: &Path,
    record: &PersonalUiaRecord,
    work: &WorkId,
) -> Result<Result<Decidable, Gap>, HostError> {
    let mut found = requested_peers(remote_dir, &record.instance)?.filter(|row| row.work == *work);
    let Some(row) = found.next() else {
        return Ok(Err(Gap::Missing));
    };
    if found.next().is_some() {
        return Err(unavailable());
    }
    decidable_peer(&record.instance, &row)
}

/// This build cannot read the results of another build, so it never claims
/// that one is missing while there may be some.
#[cfg(not(feature = "onion-internal-probe"))]
pub(crate) fn peer_result(
    remote_dir: &Path,
    _record: &PersonalUiaRecord,
    _work: &WorkId,
) -> Result<Result<Decidable, Gap>, HostError> {
    require_no_peers(remote_dir)?;
    Ok(Err(Gap::Missing))
}

/// Refused if this profile has, or may have, work with other servers.
#[cfg(not(feature = "onion-internal-probe"))]
pub(crate) fn require_no_peers(remote_dir: &Path) -> Result<(), HostError> {
    for name in ["personal-uia-peer-v1", "personal-uia-peer-checkpoints-v1"] {
        match remote_dir.join(name).symlink_metadata() {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            _ => return Err(unavailable()),
        }
    }
    Ok(())
}

/// What exactly this assistant asked for. The journal belongs to the owner
/// and also names their other assistants.
#[cfg(feature = "onion-internal-probe")]
fn requested_peers(
    remote_dir: &Path,
    instance: &AssistantInstanceKey,
) -> Result<impl Iterator<Item = peer::PeerResult>, HostError> {
    Ok(peer::results(remote_dir, &instance.scope)?
        .into_iter()
        .filter(move |row| row.request.issuer.instance.key == *instance))
}

/// Commits to one exact result and its receipt, which is returned as well.
/// Nothing that can change after the completion is part of it.
#[cfg(feature = "onion-internal-probe")]
fn peer_reference(
    instance: &AssistantInstanceKey,
    row: &peer::PeerResult,
    output: &ContributionResult,
) -> Result<(AssistantResultReference, ContentDigest), HostError> {
    let receipt = row.receipt.ok_or_else(unavailable)?;
    let reference = AssistantResultReference {
        digest: digest(&(
            "harw.personal-uia.reviewed-peer-result/v1",
            instance,
            row.operation,
            receipt,
            output,
        ))?,
        revision: row.request.contribution_revision,
    };
    Ok((reference, receipt))
}

#[cfg(feature = "onion-internal-probe")]
fn decidable_peer(
    instance: &AssistantInstanceKey,
    row: &peer::PeerResult,
) -> Result<Result<Decidable, Gap>, HostError> {
    let output = match &row.result {
        Ok(output) => output,
        Err(gap) => return Ok(Err(*gap)),
    };
    let (reference, receipt) = peer_reference(instance, row, output)?;
    Ok(Ok(Decidable {
        target: AssistantResultTarget::Peer {
            work: row.work.clone(),
        },
        reference,
        content: Some(AssistantResultContent::Peer {
            from: row.from().clone(),
            server: row.server().clone(),
            work_kind: row.kind(),
            state: AssistantWorkState::Completed,
            receipt,
            untrusted_output: shown_output(output).map(Box::new),
        }),
        updated_at: row.updated_at,
    }))
}

/// Finished results from other servers for this assistant. Partial if a text
/// is missing or damaged. As with cycles, work without a result is not named.
/// The caller has proven the owner's approving device.
#[cfg(feature = "onion-internal-probe")]
pub(crate) fn received_peers(
    remote_dir: &Path,
    record: &PersonalUiaRecord,
) -> Result<Received, HostError> {
    let mut received = Received {
        results: Vec::new(),
        partial: false,
    };
    for row in requested_peers(remote_dir, &record.instance)? {
        match decidable_peer(&record.instance, &row)? {
            Ok(found) => received.results.push(found),
            Err(gap) => received.partial |= matches!(gap, Gap::Missing | Gap::Damaged),
        }
    }
    Ok(received)
}

#[cfg(not(feature = "onion-internal-probe"))]
pub(crate) fn received_peers(
    remote_dir: &Path,
    _record: &PersonalUiaRecord,
) -> Result<Received, HostError> {
    Ok(Received {
        results: Vec::new(),
        partial: require_no_peers(remote_dir).is_err(),
    })
}

/// One result from another server that the owner accepted.
#[cfg(feature = "onion-internal-probe")]
pub(crate) struct AcceptedPeer {
    pub(crate) reference: AssistantResultReference,
    pub(crate) receipt: ContentDigest,
    pub(crate) work: WorkId,
    pub(crate) from: AssistantInstanceId,
    /// Assistants on two servers can have the same ID.
    pub(crate) server: NodeId,
    pub(crate) kind: AssistantContributionKind,
    /// Measured use. None if unknown, which is not zero.
    pub(crate) tokens: Option<u64>,
    pub(crate) updated_at: Option<Timestamp>,
    /// Untrusted text of the other assistant.
    pub(crate) output: ContributionResult,
}

/// Results from other servers that the owner accepted exactly as they are,
/// newest first. A revoked grant ends this use. The caller has proven the
/// owner's approving device.
#[cfg(feature = "onion-internal-probe")]
pub(crate) fn accepted_peers(
    remote_dir: &Path,
    jobs: &JobStore,
    instance: &AssistantInstanceKey,
) -> Result<Vec<AcceptedPeer>, HostError> {
    let mut accepted = Vec::new();
    for row in requested_peers(remote_dir, instance)?.filter(|row| !row.revoked) {
        let Ok(output) = &row.result else {
            continue;
        };
        let (reference, receipt) = peer_reference(instance, &row, output)?;
        let target = AssistantResultTarget::Peer {
            work: row.work.clone(),
        };
        // A decision that cannot be read accepts nothing.
        let decided = Decisions::read_for(jobs, instance, &target)
            .and_then(|decisions| decisions.view(&reference))
            .is_ok_and(|(current, _)| {
                current.is_some_and(|record| record.decision == AssistantResultDecision::Accepted)
            });
        if decided {
            accepted.push(AcceptedPeer {
                reference,
                receipt,
                from: row.from().clone(),
                server: row.server().clone(),
                kind: row.kind(),
                tokens: row.used.and_then(|used| used.tokens),
                updated_at: row.updated_at,
                output: output.clone(),
                work: row.work,
            });
        }
    }
    // An unknown time sorts last.
    accepted.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    Ok(accepted)
}

/// Untrusted text of another assistant within the limits of the protocol.
pub(crate) fn shown_output(output: &ContributionResult) -> Option<ContributionResult> {
    let mut checks: Vec<AssistantContributionCheck> = Vec::new();
    for check in &output.checks {
        let criterion = shown(&check.criterion, 256, false)?;
        if checks.len() == 8 || checks.iter().any(|other| other.criterion == criterion) {
            return None;
        }
        let note = match &check.note {
            Some(note) => Some(shown(note, 256, true)?),
            None => None,
        };
        checks.push(AssistantContributionCheck {
            criterion,
            outcome: check.outcome,
            note,
        });
    }
    Some(ContributionResult {
        findings: shown_rows(&output.findings, 16, 1024)?,
        limitations: shown_rows(&output.limitations, 8, 512)?,
        open_questions: shown_rows(&output.open_questions, 8, 512)?,
        checks,
    })
}

fn decisions_unavailable() -> HostError {
    HostError::Storage("The decisions on this Personal UIA result are unavailable".into())
}

fn store_failure(error: StoreError) -> HostError {
    match error {
        StoreError::Contended { .. } => {
            HostError::Busy("Another decision on this result is being saved".into())
        }
        _ => decisions_unavailable(),
    }
}

fn decision_id(
    instance: &AssistantInstanceKey,
    target: &AssistantResultTarget,
) -> Result<String, HostError> {
    digest(&("harw.personal-uia.result-decision/v1", instance, target)).map(|id| id.to_string())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredDecisions {
    version: u32,
    instance: AssistantInstanceKey,
    target: AssistantResultTarget,
    /// Oldest first.
    records: Vec<AssistantDecisionRecord>,
}

fn receipt(
    instance: &AssistantInstanceKey,
    target: &AssistantResultTarget,
    record: &AssistantDecisionRecord,
) -> Result<ContentDigest, HostError> {
    digest(&(
        "harw.personal-uia.result-decision-receipt/v1",
        instance,
        target,
        record.revision,
        &record.result,
        record.decision,
        &record.note,
        record.decided_at,
    ))
}

fn note_valid(record: &AssistantDecisionRecord) -> bool {
    match record.note.as_deref() {
        Some(note) => {
            note.len() <= ASSISTANT_DECISION_NOTE_BYTES
                && !note.trim().is_empty()
                && !note.chars().any(|ch| unshowable(ch, true))
        }
        None => record.decision != AssistantResultDecision::ClarificationRequested,
    }
}

impl StoredDecisions {
    fn valid_for(
        &self,
        instance: &AssistantInstanceKey,
        target: &AssistantResultTarget,
    ) -> Result<bool, HostError> {
        if self.version != DECISIONS_VERSION
            || &self.instance != instance
            || &self.target != target
            || self.records.is_empty()
            || self.records.len() > MAX_DECISIONS
        {
            return Ok(false);
        }
        for pair in self.records.windows(2) {
            if pair[0].revision.checked_add(1) != Some(pair[1].revision)
                || pair[0].decided_at > pair[1].decided_at
            {
                return Ok(false);
            }
        }
        // The first kept record can only follow others that were dropped.
        if self.records.len() < MAX_DECISIONS && self.records[0].revision != NonZeroU64::MIN {
            return Ok(false);
        }
        for record in &self.records {
            if !note_valid(record) || receipt(instance, target, record)? != record.receipt {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// Every kept decision on one target, oldest first.
pub(crate) struct Decisions {
    records: Vec<AssistantDecisionRecord>,
}

impl Decisions {
    /// Creates nothing. A damaged, foreign or oversized file is an error and
    /// never reads as "no decision".
    pub(crate) fn read(
        jobs: &JobStore,
        record: &PersonalUiaRecord,
        target: &AssistantResultTarget,
    ) -> Result<Self, HostError> {
        Self::read_for(jobs, &record.instance, target)
    }

    fn read_for(
        jobs: &JobStore,
        instance: &AssistantInstanceKey,
        target: &AssistantResultTarget,
    ) -> Result<Self, HostError> {
        match RecordStore::<()>::open_existing_ambient(jobs.root()).map_err(store_failure)? {
            Some(store) => Self::load(&store, instance, target),
            None => Ok(Self {
                records: Vec::new(),
            }),
        }
    }

    fn load(
        store: &RecordStore<()>,
        instance: &AssistantInstanceKey,
        target: &AssistantResultTarget,
    ) -> Result<Self, HostError> {
        let id = decision_id(instance, target)?;
        let Some(bytes) = store.read_sidecar(DECISIONS, &id).map_err(store_failure)? else {
            return Ok(Self {
                records: Vec::new(),
            });
        };
        if bytes.len() > MAX_DECISIONS_BYTES {
            return Err(decisions_unavailable());
        }
        let stored: StoredDecisions =
            serde_json::from_slice(&bytes).map_err(|_| decisions_unavailable())?;
        if !stored.valid_for(instance, target)? {
            return Err(decisions_unavailable());
        }
        Ok(Self {
            records: stored.records,
        })
    }

    pub(crate) fn latest(&self) -> Option<&AssistantDecisionRecord> {
        self.records.last()
    }

    /// Zero means that there has never been a decision.
    pub(crate) fn revision(&self) -> u64 {
        self.latest().map_or(0, |record| record.revision.get())
    }

    /// The decision on exactly this result, and every other one newest first.
    pub(crate) fn view(
        &self,
        reference: &AssistantResultReference,
    ) -> Result<
        (
            Option<AssistantDecisionRecord>,
            Vec<AssistantDecisionRecord>,
        ),
        HostError,
    > {
        let current = self.latest().filter(|record| record.result == *reference);
        let older = &self.records[..self.records.len() - usize::from(current.is_some())];
        // A result that was replaced never comes back.
        if current.is_none() && older.iter().any(|record| record.result == *reference) {
            return Err(decisions_unavailable());
        }
        let history = older
            .iter()
            .rev()
            .take(ASSISTANT_DECISION_HISTORY)
            .cloned()
            .collect();
        Ok((current.cloned(), history))
    }

    /// The stored receipt if exactly this change was already applied.
    pub(crate) fn replay(
        &self,
        change: &AssistantResultDecisionChange,
    ) -> Option<AssistantDecisionRecord> {
        let revision = change.expected.checked_add(1)?;
        self.records
            .iter()
            .find(|record| {
                record.revision.get() == revision
                    && record.result == change.result
                    && record.decision == change.decision
                    && record.note == change.note
            })
            .cloned()
    }
}

pub(crate) enum Decided {
    Applied {
        record: AssistantDecisionRecord,
        current_revision: NonZeroU64,
        replay: bool,
    },
    /// Nothing was written.
    Conflict {
        result: Option<AssistantResultReference>,
        decision_revision: u64,
    },
}

/// Save one decision on the exact result, or return the receipt of the same
/// earlier one. The caller holds the shared guards of the current owner.
pub(crate) fn decide(
    remote_dir: &Path,
    instance_dir: &Path,
    jobs: &JobStore,
    record: &PersonalUiaRecord,
    change: &AssistantResultDecisionChange,
    live: &dyn Fn() -> bool,
) -> Result<Decided, HostError> {
    let present = || -> Result<Option<AssistantResultReference>, HostError> {
        let found = decidable(remote_dir, instance_dir, jobs, record, &change.target)?;
        Ok(found.map(|found| found.reference))
    };
    decide_on(jobs, &record.instance, change, &present, live)
}

enum Save {
    Store(StoreError),
    Refused(HostError),
}

impl From<StoreError> for Save {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

/// `present` reads the reference of the result as it is now.
fn decide_on(
    jobs: &JobStore,
    instance: &AssistantInstanceKey,
    change: &AssistantResultDecisionChange,
    present: &dyn Fn() -> Result<Option<AssistantResultReference>, HostError>,
    live: &dyn Fn() -> bool,
) -> Result<Decided, HostError> {
    change
        .validate()
        .map_err(|_| HostError::Protocol("invalid result decision".into()))?;
    let conflict = |result, decision_revision| {
        Ok(Decided::Conflict {
            result,
            decision_revision,
        })
    };
    // Without a job directory there is no decision to replay. A request for a
    // missing result must not create one.
    if RecordStore::<()>::open_existing_ambient(jobs.root())
        .map_err(store_failure)?
        .is_none()
    {
        let current = present()?;
        if current.as_ref() != Some(&change.result) {
            return conflict(current, 0);
        }
    }
    let store = RecordStore::<()>::create_ambient(jobs.root()).map_err(store_failure)?;
    let id = decision_id(instance, &change.target)?;
    let _lock = store.lock(&id).map_err(store_failure)?;
    let mut decisions = Decisions::load(&store, instance, &change.target)?;
    if let Some(record) = decisions.replay(change) {
        return Ok(Decided::Applied {
            record,
            current_revision: NonZeroU64::new(decisions.revision())
                .ok_or_else(decisions_unavailable)?,
            replay: true,
        });
    }
    let current = present()?;
    if current.as_ref() != Some(&change.result) || decisions.revision() != change.expected {
        return conflict(current, decisions.revision());
    }
    let decided_at = Timestamp::now();
    if decisions
        .latest()
        .is_some_and(|last| decided_at < last.decided_at)
    {
        return Err(decisions_unavailable());
    }
    let mut decided = AssistantDecisionRecord {
        revision: change
            .expected
            .checked_add(1)
            .and_then(NonZeroU64::new)
            .ok_or_else(decisions_unavailable)?,
        result: change.result.clone(),
        decision: change.decision,
        note: change.note.clone(),
        decided_at,
        receipt: ContentDigest::of(&[]),
    };
    decided.receipt = receipt(instance, &change.target, &decided)?;
    if decisions.records.len() == MAX_DECISIONS {
        decisions.records.remove(0);
    }
    decisions.records.push(decided.clone());
    // The same rules as for reading, so a saved file is always readable.
    decisions.view(&change.result)?;
    let stored = StoredDecisions {
        version: DECISIONS_VERSION,
        instance: instance.clone(),
        target: change.target.clone(),
        records: decisions.records,
    };
    let bytes = serde_json::to_vec(&stored).map_err(|_| decisions_unavailable())?;
    if bytes.len() > MAX_DECISIONS_BYTES || !stored.valid_for(instance, &change.target)? {
        return Err(decisions_unavailable());
    }
    store
        .write_sidecar_checked(DECISIONS, &id, &bytes, || {
            if !live() || present().map_err(Save::Refused)?.as_ref() != Some(&change.result) {
                return Err(Save::Refused(HostError::Revoked));
            }
            Ok(())
        })
        .map_err(|error| match error {
            Save::Store(error) => store_failure(error),
            Save::Refused(error) => error,
        })?;
    Ok(Decided::Applied {
        current_revision: decided.revision,
        record: decided,
        replay: false,
    })
}

#[cfg(test)]
#[path = "personal_uia_result/tests.rs"]
mod end_to_end_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestResult, ctx, some_or};

    #[test]
    fn unavailable_attempt_cannot_create_a_ledger_by_observation() -> TestResult {
        let home = tempfile::tempdir().map_err(ctx("temporary profile"))?;
        let jobs = JobStore::new(home.path());
        let mut status = TriggerJobStatus {
            work_id: WorkId::try_from_str("uia-read-only-result").map_err(ctx("work id"))?,
            revision: 3,
            updated_at: jiff::Timestamp::UNIX_EPOCH,
            state: TriggerJobState::Running,
            disposition: JobDisposition::Active,
        };
        assert!(
            verified(&jobs, &status)
                .map_err(ctx("running status"))?
                .is_none()
        );
        status.state = TriggerJobState::OutcomeUnknown;
        assert!(
            verified(&jobs, &status)
                .map_err(ctx("unknown outcome"))?
                .is_none()
        );
        status.state = TriggerJobState::Completed;
        assert!(verified(&jobs, &status).is_err());
        status.disposition = JobDisposition::Succeeded;
        assert!(verified(&jobs, &status).is_err());
        assert!(!jobs.root().exists());
        Ok(())
    }

    #[test]
    fn result_disclosure_contains_only_a_stable_receipt_and_typed_counts() -> TestResult {
        let private = b"private objective /tmp/work/example";
        let result = AssistantCycleResult {
            attempt_epoch: NonZeroU64::MIN,
            sequence: some_or(NonZeroU64::new(4), "sequence")?,
            verified_criteria: std::num::NonZeroU32::MIN,
            requires_owner_acceptance: true,
        };
        let text = report(ContentDigest::of(private), result);
        assert!(text.contains("Owner acceptance remains outstanding."));
        assert!(text.ends_with('\n'));
        assert!(!text.contains("private") && !text.contains("/tmp/"));
        assert_eq!(text, report(ContentDigest::of(private), result));
        Ok(())
    }

    /// One target of one assistant with a replaceable current result.
    pub(super) struct Fixture {
        pub(super) home: tempfile::TempDir,
        pub(super) jobs: JobStore,
        pub(super) record: PersonalUiaRecord,
        target: AssistantResultTarget,
    }

    pub(super) fn fixture() -> TestResult<Fixture> {
        let home = tempfile::tempdir().map_err(ctx("temporary profile"))?;
        let node = harw_types::NodeId::try_from_str("coordinator").map_err(ctx("node"))?;
        let record = PersonalUiaRecord {
            created_at: None,
            lifecycle: Default::default(),
            profile_policy: None,
            instance: AssistantInstanceKey {
                instance_id: harw_protocol::uia::AssistantInstanceId::parse("personal")
                    .map_err(ctx("instance"))?,
                scope: harw_protocol::uia::AssistantScope {
                    issuer: node.clone(),
                    issuer_key_fingerprint: [1; 32],
                    tenant: harw_types::TenantId::try_from_str("tenant").map_err(ctx("tenant"))?,
                    user_id: "owner".to_owned(),
                },
            },
            coordinator_node: node,
            coordinator_key: [1; 32],
            canonical_session: harw_types::SessionId::try_from_str("session")
                .map_err(ctx("session"))?,
            definition: harw_protocol::uia::DefinitionRef {
                id: "harwness.agent.fixture-uia@1".to_owned(),
                revision: NonZeroU64::MIN,
                digest: ContentDigest::of(b"definition"),
            },
            config_revision: NonZeroU64::MIN,
            model_route: None,
        };
        let jobs = JobStore::new(home.path());
        std::fs::create_dir_all(jobs.root()).map_err(ctx("job directory"))?;
        Ok(Fixture {
            jobs,
            home,
            record,
            target: AssistantResultTarget::Contribution {
                work: WorkId::try_from_str("received-work").map_err(ctx("work id"))?,
            },
        })
    }

    fn reference(content: &[u8]) -> AssistantResultReference {
        AssistantResultReference {
            digest: ContentDigest::of(content),
            revision: NonZeroU64::MIN,
        }
    }

    impl Fixture {
        fn change(
            &self,
            content: &[u8],
            expected: u64,
            decision: AssistantResultDecision,
            note: Option<&str>,
        ) -> AssistantResultDecisionChange {
            AssistantResultDecisionChange {
                target: self.target.clone(),
                result: reference(content),
                expected,
                decision,
                note: note.map(str::to_owned),
            }
        }

        fn decide(
            &self,
            change: &AssistantResultDecisionChange,
            present: Option<&[u8]>,
        ) -> Result<Decided, HostError> {
            decide_on(
                &self.jobs,
                &self.record.instance,
                change,
                &|| Ok(present.map(reference)),
                &|| true,
            )
        }

        fn read(&self) -> Result<Decisions, HostError> {
            Decisions::read(&self.jobs, &self.record, &self.target)
        }

        fn file(&self) -> TestResult<std::path::PathBuf> {
            let id = decision_id(&self.record.instance, &self.target).map_err(ctx("id"))?;
            Ok(self.jobs.root().join(DECISIONS).join(format!("{id}.json")))
        }
    }

    fn applied(decided: Decided) -> TestResult<(AssistantDecisionRecord, u64, bool)> {
        match decided {
            Decided::Applied {
                record,
                current_revision,
                replay,
            } => Ok((record, current_revision.get(), replay)),
            Decided::Conflict { .. } => Err(crate::test_support::TestError::Unexpected(
                "conflict".to_owned(),
            )),
        }
    }

    #[test]
    fn a_decision_is_replayed_once_and_superseded_with_its_receipt() -> TestResult {
        use AssistantResultDecision as D;
        let fixture = fixture()?;
        assert_eq!(fixture.read().map_err(ctx("first read"))?.revision(), 0);
        assert!(!fixture.file()?.exists());

        let accept = fixture.change(b"one", 0, D::Accepted, None);
        let (first, current, replay) = applied(
            fixture
                .decide(&accept, Some(b"one"))
                .map_err(ctx("accept"))?,
        )?;
        assert_eq!((first.revision.get(), current, replay), (1, 1, false));
        let bytes = std::fs::read(fixture.file()?).map_err(ctx("stored decision"))?;

        // The result may be gone by the time the lost answer is repeated.
        let (again, current, replay) =
            applied(fixture.decide(&accept, None).map_err(ctx("replay"))?)?;
        assert!(again == first && replay && current == 1);
        assert_eq!(
            std::fs::read(fixture.file()?).map_err(ctx("after replay"))?,
            bytes
        );

        let other = fixture.change(b"one", 0, D::Rejected, None);
        assert!(matches!(
            fixture.decide(&other, Some(b"one")),
            Ok(Decided::Conflict {
                decision_revision: 1,
                ..
            })
        ));
        let ask = fixture.change(b"one", 1, D::ClarificationRequested, Some("Which line?"));
        let (second, ..) = applied(fixture.decide(&ask, Some(b"one")).map_err(ctx("ask"))?)?;
        let (current, history) = fixture
            .read()
            .and_then(|decisions| decisions.view(&reference(b"one")))
            .map_err(ctx("view"))?;
        assert!(current.as_ref() == Some(&second) && history == vec![first.clone()]);

        let (late, current, replay) =
            applied(fixture.decide(&accept, Some(b"one")).map_err(ctx("late"))?)?;
        assert!(late == first && replay && current == 2);
        Ok(())
    }

    #[test]
    fn a_changed_or_missing_result_refuses_and_needs_a_new_decision() -> TestResult {
        use AssistantResultDecision as D;
        let fixture = fixture()?;
        let accept = fixture.change(b"one", 0, D::Accepted, None);
        for present in [Some(&b"two"[..]), None] {
            let Decided::Conflict {
                result,
                decision_revision,
            } = fixture.decide(&accept, present).map_err(ctx("changed"))?
            else {
                return Err(crate::test_support::TestError::Unexpected("saved".into()));
            };
            assert!(result == present.map(reference) && decision_revision == 0);
        }
        assert!(!fixture.file()?.exists());

        applied(
            fixture
                .decide(&accept, Some(b"one"))
                .map_err(ctx("accept"))?,
        )?;
        let decisions = fixture.read().map_err(ctx("read"))?;
        let (current, history) = decisions
            .view(&reference(b"two"))
            .map_err(ctx("changed view"))?;
        assert!(current.is_none() && history.len() == 1);
        let next = fixture.change(b"two", 1, D::Accepted, None);
        let (record, ..) = applied(fixture.decide(&next, Some(b"two")).map_err(ctx("next"))?)?;
        assert_eq!(record.revision.get(), 2);
        // The replaced result cannot come back.
        assert!(
            fixture
                .read()
                .and_then(|decisions| decisions.view(&reference(b"one")))
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn the_history_is_bounded_and_revisions_keep_rising() -> TestResult {
        use AssistantResultDecision as D;
        let fixture = fixture()?;
        let note = "\n".repeat(ASSISTANT_DECISION_NOTE_BYTES - 1) + "a";
        for expected in 0..12 {
            let decision = if expected % 2 == 0 {
                D::Accepted
            } else {
                D::Rejected
            };
            let change = fixture.change(b"one", expected, decision, Some(&note));
            applied(
                fixture
                    .decide(&change, Some(b"one"))
                    .map_err(ctx("decide"))?,
            )?;
        }
        let decisions = fixture.read().map_err(ctx("read"))?;
        assert_eq!(decisions.revision(), 12);
        assert_eq!(decisions.records.len(), MAX_DECISIONS);
        let (_, history) = decisions.view(&reference(b"one")).map_err(ctx("view"))?;
        let revisions: Vec<_> = history.iter().map(|row| row.revision.get()).collect();
        assert_eq!(revisions, (4..=11).rev().collect::<Vec<_>>());
        let dropped = fixture.change(b"one", 0, D::Accepted, Some(&note));
        assert!(matches!(
            fixture.decide(&dropped, Some(b"one")),
            Ok(Decided::Conflict {
                decision_revision: 12,
                ..
            })
        ));
        Ok(())
    }

    #[test]
    fn a_damaged_foreign_or_interrupted_file_never_reads_as_undecided() -> TestResult {
        use AssistantResultDecision as D;
        let fixture = fixture()?;
        let accept = fixture.change(b"one", 0, D::Accepted, None);
        applied(
            fixture
                .decide(&accept, Some(b"one"))
                .map_err(ctx("accept"))?,
        )?;
        let path = fixture.file()?;
        let bytes = std::fs::read(&path).map_err(ctx("stored decision"))?;
        let original: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(ctx("decode decision"))?;

        let reject = fixture.change(b"one", 1, D::Rejected, None);
        let stopped = decide_on(
            &fixture.jobs,
            &fixture.record.instance,
            &reject,
            &|| Ok(Some(reference(b"one"))),
            &|| false,
        );
        assert!(matches!(stopped, Err(HostError::Revoked)));
        assert_eq!(std::fs::read(&path).map_err(ctx("unchanged"))?, bytes);

        for (pointer, value) in [
            ("/version", serde_json::json!(2)),
            ("/instance/instance_id", serde_json::json!("other")),
            ("/target/work", serde_json::json!("other-work")),
            ("/records/0/decision", serde_json::json!("rejected")),
            ("/records/0/revision", serde_json::json!(2)),
            ("/records", serde_json::json!([])),
        ] {
            let mut changed = original.clone();
            *some_or(changed.pointer_mut(pointer), "stored field")? = value;
            std::fs::write(&path, changed.to_string()).map_err(ctx("change decision"))?;
            assert!(fixture.read().is_err(), "{pointer}");
            assert!(fixture.decide(&reject, Some(b"one")).is_err(), "{pointer}");
        }
        for damaged in [Vec::new(), vec![b' '; MAX_DECISIONS_BYTES + 1]] {
            std::fs::write(&path, damaged).map_err(ctx("damage decision"))?;
            assert!(fixture.read().is_err());
        }
        std::fs::write(&path, &bytes).map_err(ctx("restore decision"))?;
        assert_eq!(fixture.read().map_err(ctx("restored"))?.revision(), 1);
        Ok(())
    }

    #[test]
    fn reading_a_missing_result_creates_nothing() -> TestResult {
        let fixture = fixture()?;
        std::fs::remove_dir_all(fixture.jobs.root()).map_err(ctx("remove job directory"))?;
        let trigger = WorkId::try_from_str("daily").map_err(ctx("trigger"))?;
        let work = WorkId::try_from_str("daily-work").map_err(ctx("work"))?;
        let missing = [
            AssistantResultTarget::Peer { work: work.clone() },
            AssistantResultTarget::Cycle { trigger, work },
            fixture.target.clone(),
        ];
        let root = fixture.home.path();
        let instance_dir = root.join("instance");
        for target in &missing {
            let found = decidable(root, &instance_dir, &fixture.jobs, &fixture.record, target)
                .map_err(ctx("missing result"))?;
            assert!(found.is_none());
            let decisions = Decisions::read(&fixture.jobs, &fixture.record, target)
                .map_err(ctx("missing decision"))?;
            assert_eq!(decisions.revision(), 0);
        }
        let accept = fixture.change(b"one", 0, AssistantResultDecision::Accepted, None);
        assert!(matches!(
            fixture.decide(&accept, None),
            Ok(Decided::Conflict { result: None, .. })
        ));
        assert!(!fixture.jobs.root().exists() && !instance_dir.exists());
        assert!(!root.join("personal-uia-teams").exists());
        assert!(!root.join("personal-uia-peer-v1").exists());
        let peers = received_peers(root, &fixture.record).map_err(ctx("no peers"))?;
        assert!(peers.results.is_empty() && !peers.partial);
        Ok(())
    }

    #[cfg(not(feature = "onion-internal-probe"))]
    #[test]
    fn results_that_this_build_cannot_read_are_never_called_missing() -> TestResult {
        let fixture = fixture()?;
        let root = fixture.home.path();
        let work = WorkId::try_from_str("peer-work").map_err(ctx("work"))?;
        for name in ["personal-uia-peer-v1", "personal-uia-peer-checkpoints-v1"] {
            std::fs::create_dir(root.join(name)).map_err(ctx("peer directory"))?;
            assert!(peer_result(root, &fixture.record, &work).is_err());
            let peers = received_peers(root, &fixture.record).map_err(ctx("peers"))?;
            assert!(peers.results.is_empty() && peers.partial);
            std::fs::remove_dir(root.join(name)).map_err(ctx("remove directory"))?;
        }
        Ok(())
    }

    #[test]
    fn shown_content_is_plain_bounded_and_never_silently_empty() -> TestResult {
        assert_eq!(
            shown("a\u{202e}b\r\nc\u{7}", 64, true).as_deref(),
            Some("a b \nc ")
        );
        assert_eq!(shown("a\nb", 64, false).as_deref(), Some("a b"));
        assert_eq!(shown(" \u{200e}\n", 64, true), None);
        let cut = some_or(shown(&"ä".repeat(64), 64, true), "cut text")?;
        assert!(cut.len() <= 64 && cut.ends_with('…'));
        let result = AssistantCycleResult {
            attempt_epoch: NonZeroU64::MIN,
            sequence: NonZeroU64::MIN,
            verified_criteria: std::num::NonZeroU32::MIN,
            requires_owner_acceptance: true,
        };
        assert!(cycle_content("Read", ["a", "b"].into_iter(), result).is_some());
        assert!(cycle_content("Read", ["a\n", "a\t"].into_iter(), result).is_none());
        assert!(cycle_content(" ", ["a"].into_iter(), result).is_none());
        Ok(())
    }
}
