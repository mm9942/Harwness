//! Single-use local analysis of metadata or stored evidence. A durable
//! reservation precedes every submission. Recovery reads the original fenced
//! record, never starts a job, resumes the source target or retries an
//! ambiguous effect.

mod environment;
mod launch;
mod payload;

use std::fs::File;
use std::num::NonZeroU64;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use harw_job_runtime::{
    AttemptId, Coordinator, Executor as JobExecutor, JobHandle, JobResult, JobState,
    LifecycleState, Persistence, RunnerId, SandboxReport, StoredJob, SubmitOptions,
    coordinator::{ATTEMPTS_SIDECAR, AttemptRecord, attempt_id_for},
};
use harw_job_store::{FsJobRecordStore, RecordStore};
use harw_session_host::HostError;
use harw_types::{ContentDigest, WorkId};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    Action, DodEvidenceAction, DodOccurrence, DodReview, Evidence, Result, Session, commit,
    custody, denied, digest, show_end,
    state::{Locked, Principal, State, now},
};
use crate::personal_uia_grant::require_delegate_owner;
use crate::personal_uia_provision::open_private;
use environment::{Artifact, Environment};
pub(super) use environment::{discard_leftovers, trusted_tool};
pub(super) use payload::LogStructure;
use payload::{Input, Report};

const PARSER: &str = "/usr/bin/jq";
const RUNNER: &str = "dod-analysis";
const SCRATCH_BYTES: u64 = 4 << 20;
type AnalysisRunner = Coordinator<FsJobRecordStore, launch::Executor>;

fn failure() -> HostError {
    denied("Analyse nicht bestätigt. Nur den ursprünglichen Job prüfen, nicht erneut einreichen.")
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Execution {
    plan: ContentDigest,
    record: ContentDigest,
    grant: NonZeroU64,
    status: Status,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
enum Status {
    Reserved,
    Submitted {
        job: WorkId,
        attempt: AttemptId,
    },
    Finished {
        job: WorkId,
        attempt: AttemptId,
        lifecycle: LifecycleState,
        sandbox: Option<SandboxReport>,
        report_digest: Option<ContentDigest>,
    },
}

impl Execution {
    fn blocks(&self, grant: NonZeroU64) -> bool {
        self.grant == grant
            || !matches!(
                self.status,
                Status::Finished {
                    lifecycle: LifecycleState::Succeeded
                        | LifecycleState::Failed
                        | LifecycleState::Cancelled
                        | LifecycleState::TimedOut,
                    ..
                }
            )
    }

    /// Does not open a coordinator, claim a lease or signal any process.
    /// The one-job store remains usable even after a crash between admission
    /// and writing the work id back into the owner record.
    pub fn reconcile(&self, session: &Session<'_>) -> Result<Value> {
        let path = session
            .target
            .remote_dir()
            .join(environment::name(self.plan))
            .join("jobs");
        let directory = open_private(&path)?;
        if path.canonicalize()? != path {
            return Err(failure());
        }
        let store = RecordStore::<StoredJob>::open_existing_ambient(&path)
            .map_err(|_| failure())?
            .ok_or_else(failure)?;
        let mut page = store.list(None, 2, |_| true).map_err(|_| failure())?;
        if page.records.len() != 1 || page.next_cursor.is_some() {
            return Err(failure());
        }
        let original = page.records.pop().ok_or_else(failure)?;
        let scope = environment::scope(session, self.plan)?;
        let attempt =
            attempt_id_for(&original.job.id, original.lease_epoch).map_err(|_| failure())?;
        if original.scope != scope
            || match &self.status {
                Status::Reserved => false,
                Status::Submitted {
                    job,
                    attempt: expected,
                }
                | Status::Finished {
                    job,
                    attempt: expected,
                    ..
                } => *job != original.job.id || expected != &attempt || original.lease_epoch == 0,
            }
        {
            return Err(failure());
        }
        let completion = if original.completion.is_some() {
            let bytes = store
                .read_sidecar(ATTEMPTS_SIDECAR, attempt.as_str())
                .map_err(|_| failure())?
                .ok_or_else(failure)?;
            type Identity = <launch::Executor as JobExecutor>::Identity;
            let record = AttemptRecord::<Identity>::from_bytes(attempt.as_str(), &bytes)
                .map_err(|_| failure())?;
            let runner = RunnerId::new(RUNNER).map_err(|_| failure())?;
            if !record.matches_completion(&original, &scope, &runner, &attempt)
                || record.recovered
                || matches!(&self.status, Status::Finished { lifecycle, sandbox, .. }
                    if *lifecycle != record.state || *sandbox != record.sandbox)
            {
                return Err(failure());
            }
            Some(json!({
                "attempt":record.attempt_id, "lifecycle":record.state,
                "sandbox":record.sandbox, "launcher_started":record.started_at.is_some(),
            }))
        } else {
            if matches!(self.status, Status::Finished { .. })
                || !matches!(
                    original.job.state,
                    JobState::Pending | JobState::Ready | JobState::Running
                )
            {
                return Err(failure());
            }
            None
        };
        if store
            .load(original.job.id.as_str())
            .map_err(|_| failure())?
            != original
            || !environment::same_identity(&directory, &open_private(&path)?)?
        {
            return Err(failure());
        }
        Ok(json!({
            "job":original.job.id, "job_state":original.job.state,
            "lease_epoch":original.lease_epoch, "completion_recorded":original.completion.is_some(),
            "completion":completion, "automatic_retry":false, "output_recovered":false,
        }))
    }
}

/// The one document of a command. Snapshots come from the owner's store, and
/// only those which belong to this exact finding.
fn input_for(
    action: &Action,
    remote: &File,
    principal: &Principal,
    evidence: &Evidence,
) -> Result<Input> {
    match action {
        Action::Evidence {
            action: DodEvidenceAction::Examine { ids, .. },
        } => Input::from_snapshots(custody::opened(remote, principal, evidence, ids)?),
        _ => Input::from_evidence(evidence),
    }
}

struct Pending {
    input: Input,
    coordinator: AnalysisRunner,
    artifact: Arc<Artifact>,
    handle: JobHandle,
    expected: State,
    expires_unix: i64,
}

fn update(locked: &Locked<'_>, status: Status) -> Result<State> {
    let mut next = locked.current.clone();
    next.revision = next.next_revision()?.get();
    let execution = next
        .edit(&locked.principal)?
        .execution
        .as_mut()
        .ok_or_else(failure)?;
    execution.status = status;
    locked.store(&next)?;
    Ok(next)
}

fn recheck(session: &Session<'_>, state: &State) -> Result<()> {
    session.locked(|locked| {
        session.require(&locked, state)?;
        require_delegate_owner(session.target.remote_dir(), session.target.member())
    })
}

pub(super) fn run(
    session: &Session<'_>,
    occurrence: &DodOccurrence,
    review: &DodReview,
) -> Result<Value> {
    let (state, frame, evidence) = session.acquire(occurrence)?;
    recheck(session, &state)?;
    let environment = Environment::inspect(session)?;
    let (view, pending) = session.locked(|mut locked| {
        let assignment = session.require(&locked, &state)?;
        frame.revalidate(&assignment.source)?;
        require_delegate_owner(session.target.remote_dir(), session.target.member())?;
        let action = &session.args.action;
        let input = input_for(action, locked.remote, &locked.principal, &evidence)?;
        let grant = assignment.grant.as_ref().ok_or(HostError::Revoked)?;
        if grant.expires_unix <= now().saturating_add(payload::WALL_SECONDS + 2)
            || assignment
                .execution
                .as_ref()
                .is_some_and(|job| job.blocks(grant.revision))
        {
            return Err(denied(
                "Pro Freigabe ist nur eine Analyse erlaubt. Ablauf und Originalbeleg prüfen.",
            ));
        }
        let scope = digest(&(
            "harw.dod.analysis.scope.v1",
            &locked.principal,
            &assignment.source,
            assignment.revision,
            grant.revision,
            &input,
        ))?;
        let spec = payload::spec(scope, &input)?;
        let plan = digest(&(
            "harw.dod.analysis.v1",
            scope,
            &environment.platform,
            &spec,
            SCRATCH_BYTES,
            input.max_output(),
        ))?;
        let mut reserved = state.clone();
        reserved.revision = reserved.next_revision()?.get();
        reserved.edit(&locked.principal)?.execution = Some(Execution {
            plan,
            record: evidence.record,
            grant: grant.revision,
            status: Status::Reserved,
        });
        let mut details = json!({
            "plan":plan, "scope":scope, "occurrence":evidence.position,
            "finding_id":evidence.finding, "record_digest":evidence.record,
            "source":assignment.source, "grant_revision":grant.revision,
            "input":input.described(), "input_digest":digest(&input)?, "processor":PARSER,
            "platform":environment.platform, "spec_digest":digest(&spec)?,
            "sandbox":"required_bwrap_trampoline", "network":"denied",
            "workspace":"readonly_single_document", "max_attempts":1,
            "resources":spec.spec.resources, "scratch_bytes":SCRATCH_BYTES,
            "wall_seconds":payload::WALL_SECONDS,
            "output_limit_per_stream":input.max_output(),
            "retention":input.retention(),
        });
        show_end(&mut details, "approval_expires_unix", grant.expires_unix);
        // The preview stays available. A confirmation would admit a new job.
        if review.confirm.is_some() {
            session.target.require_new_work()?;
        }
        let view = commit(&locked, reserved.clone(), input.purpose(), review, details)?;
        if review.confirm.is_none() {
            return Ok((view, None));
        }

        // A crash from here on leaves a consumed approval. Do not repair
        // uncertainty by submitting a new work id.
        let artifact = Arc::new(Artifact::create(session, locked.remote, plan, &input)?);
        let current = Environment::inspect(session)?;
        if current.platform != environment.platform {
            return Err(failure());
        }
        let gate = Arc::new(OnceLock::new());
        let coordinator = current.coordinator(
            session,
            &artifact.directory,
            plan,
            input.max_output(),
            Arc::clone(&gate),
        )?;
        artifact.verify(&input)?;
        frame.revalidate(&assignment.source)?;
        custody::entitled(assignment, &locked.principal, action, now())?;
        let options = SubmitOptions {
            persistence: Persistence::MetadataOnly,
            ..SubmitOptions::default()
        };
        let command = spec.spec.clone();
        let (handle, _) = session
            .runtime
            .block_on(coordinator.submit_with(spec, options))
            .map_err(|_| failure())?;
        let status = Status::Submitted {
            job: handle.id().clone(),
            attempt: handle.attempt_id().clone(),
        };
        let expires_unix = grant.expires_unix;
        locked.current = reserved;
        let expected = match update(&locked, status) {
            Ok(state) => state,
            Err(error) => {
                handle.cancel();
                let _ = session.runtime.block_on(handle.wait());
                return Err(error);
            }
        };
        // The current-thread runtime cannot release the Linux executor until
        // the owner record durably names this exact attempt. A premature or
        // repeated launch observes a closed gate and fails before spawn.
        let release = launch::Release::new(session, &expected, frame, &artifact, &input, command);
        if gate.set(release).is_err() {
            handle.cancel();
            let _ = session.runtime.block_on(handle.wait());
            return Err(failure());
        }
        Ok((
            view,
            Some(Pending {
                input,
                coordinator,
                artifact,
                handle,
                expected,
                expires_unix,
            }),
        ))
    })?;
    let Some(pending) = pending else {
        return Ok(view);
    };
    finish(session, occurrence, pending)
}

fn finish(session: &Session<'_>, occurrence: &DodOccurrence, pending: Pending) -> Result<Value> {
    let Pending {
        input,
        coordinator,
        handle,
        artifact,
        expected,
        expires_unix,
    } = pending;
    let job = handle.id().clone();
    let attempt = handle.attempt_id().clone();
    let outcome = session
        .runtime
        .block_on(async {
            let wait = handle.wait();
            tokio::pin!(wait);
            let revoked = async {
                loop {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    if now() >= expires_unix || recheck(session, &expected).is_err() {
                        break;
                    }
                }
            };
            tokio::select! {
                result = &mut wait => result,
                _ = revoked => {
                    coordinator.cancel(&job);
                    wait.await
                }
                _ = tokio::signal::ctrl_c() => {
                    coordinator.cancel(&job);
                    wait.await
                }
            }
        })
        .map_err(|_| failure())?;
    let original = coordinator
        .finalized_attempt(&job, &attempt)
        .map_err(|_| failure())?
        .ok_or_else(failure)?;
    if !same_outcome(&outcome, &original) || outcome.job_id != job || outcome.attempt_id != attempt
    {
        return Err(failure());
    }
    artifact.verify(&input)?;
    drop(artifact);
    let status = |report_digest| Status::Finished {
        job: job.clone(),
        attempt: attempt.clone(),
        lifecycle: outcome.state,
        sandbox: outcome.sandbox,
        report_digest,
    };
    let examined = input.examined();
    let Some(report) = input.verify(&outcome) else {
        return session.locked(|locked| {
            let assignment = session.require(&locked, &expected)?;
            let execution = assignment.execution.as_ref().ok_or_else(failure)?;
            let receipt = status(None);
            update(&locked, receipt.clone())?;
            // A parser which gives up on hostile content is a finding itself.
            let Some(ids) = examined.filter(|_| payload::confined(&outcome)) else {
                return Err(failure());
            };
            custody::examined(&locked, &ids, execution.plan, None)?;
            Ok(json!({
                "state":"parser_failed", "finding":"parser_failure_or_truncation",
                "record_digest":execution.record, "plan":execution.plan,
                "grant_revision":execution.grant, "input_digest":digest(&input)?,
                "evidence":ids, "receipt":receipt, "automatic_retry":false,
                "defense_authority":false, "source_target_changed":false,
            }))
        });
    };
    // Never release a result to a changed profile, expired grant or moved
    // target. Reacquire both the dispatcher and descriptor-checked evidence.
    let (current, frame, evidence) = session.acquire(occurrence)?;
    if expected != current {
        return Err(failure());
    }
    session.locked(|locked| {
        let assignment = session.require(&locked, &expected)?;
        let action = &session.args.action;
        if input_for(action, locked.remote, &locked.principal, &evidence)? != input {
            return Err(failure());
        }
        require_delegate_owner(session.target.remote_dir(), session.target.member())?;
        frame.revalidate(&assignment.source)?;
        let receipt = status(Some(digest(&report)?));
        let execution = assignment.execution.as_ref().ok_or_else(failure)?;
        update(&locked, receipt.clone())?;
        let (state, result) = match (&report, &examined) {
            (Report::Snapshots(report), Some(ids)) => {
                let rows = report.structures();
                let snapshots = custody::examined(&locked, ids, execution.plan, Some(&rows))?;
                let items: Vec<_> = snapshots
                    .iter()
                    .zip(&rows)
                    .map(|(snapshot, row)| {
                        json!({
                            "id":snapshot.id, "structure":row, "findings":snapshot.gaps,
                            "untrusted_content":true,
                        })
                    })
                    .collect();
                ("evidence_examined", json!({"items":items}))
            }
            _ => ("analysis_verified", json!(report)),
        };
        Ok(json!({
            "state":state, "record_digest":evidence.record,
            "plan":execution.plan, "grant_revision":execution.grant, "input_digest":digest(&input)?,
            "source":assignment.source, "receipt":receipt, "result":result,
            "defense_authority":false, "source_target_changed":false,
        }))
    })
}

fn same_outcome(live: &JobResult, durable: &JobResult) -> bool {
    live.job_id == durable.job_id
        && live.attempt_id == durable.attempt_id
        && live.state == durable.state
        && live.sandbox == durable.sandbox
        && live.exit == durable.exit
        && live.cancellation == durable.cancellation
        && live.recovered == durable.recovered
}
