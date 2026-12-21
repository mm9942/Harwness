//! Single-use local metadata analysis. A durable reservation precedes every
//! submission. Recovery reads the original fenced record, never starts a job,
//! resumes the source target or retries an ambiguous effect.

mod environment;
mod payload;

use std::num::NonZeroU64;
use std::time::Duration;

use harw_job_runtime::{
    AttemptId, Coordinator, JobHandle, JobResult, LifecycleState, LinuxExecutor, Persistence,
    SandboxReport, StoredJob, SubmitOptions,
};
use harw_job_store::{FsJobRecordStore, RecordStore};
use harw_session_host::HostError;
use harw_types::{ContentDigest, WorkId};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    DodOccurrence, DodReview, Evidence, Result, Session, commit, denied, digest,
    state::{Locked, State, now},
};
use crate::personal_uia_grant::require_delegate_owner;
use crate::personal_uia_provision::open_private;
use environment::{Artifact, Environment};
use payload::Input;

const PARSER: &str = "/usr/bin/jq";
const SCRATCH_BYTES: u64 = 4 << 20;
type AnalysisRunner = Coordinator<FsJobRecordStore, LinuxExecutor>;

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
        open_private(&path)?;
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
        if original.scope != environment::scope(session, self.plan)?
            || match &self.status {
                Status::Reserved => false,
                Status::Submitted { job, .. } | Status::Finished { job, .. } => {
                    *job != original.job.id
                }
            }
        {
            return Err(failure());
        }
        Ok(json!({
            "job":original.job.id, "job_state":original.job.state,
            "lease_epoch":original.lease_epoch, "completion_recorded":original.completion.is_some(),
            "automatic_retry":false,
        }))
    }
}

struct Pending {
    coordinator: AnalysisRunner,
    artifact: Artifact,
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
    let input = Input::from_evidence(&evidence)?;
    let environment = Environment::inspect(session)?;
    let (view, pending) = session.locked(|mut locked| {
        let assignment = session.require(&locked, &state)?;
        frame.revalidate(&assignment.source)?;
        require_delegate_owner(session.target.remote_dir(), session.target.member())?;
        let grant = assignment.grant.as_ref().ok_or(HostError::Revoked)?;
        if grant.expires_unix <= now().saturating_add(12)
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
        let spec = payload::spec(scope)?;
        let plan = digest(&(
            "harw.dod.analysis.v1",
            scope,
            &environment.platform,
            &spec,
            SCRATCH_BYTES,
            payload::MAX_OUTPUT,
        ))?;
        let mut reserved = state.clone();
        reserved.revision = reserved.next_revision()?.get();
        reserved.edit(&locked.principal)?.execution = Some(Execution {
            plan,
            record: evidence.record,
            grant: grant.revision,
            status: Status::Reserved,
        });
        let details = json!({
            "plan":plan, "scope":scope, "occurrence":evidence.position,
            "finding_id":evidence.finding, "record_digest":evidence.record,
            "source":assignment.source, "grant_revision":grant.revision,
            "input":input, "input_digest":digest(&input)?, "processor":PARSER,
            "platform":environment.platform, "spec_digest":digest(&spec)?,
            "sandbox":"required_bwrap_trampoline", "network":"denied",
            "workspace":"readonly_single_document", "max_attempts":1,
            "resources":spec.spec.resources, "scratch_bytes":SCRATCH_BYTES,
            "output_limit_per_stream":payload::MAX_OUTPUT,
            "approval_expires_unix":grant.expires_unix,
            "retention":"private_job_metadata_and_digest_only",
        });
        let view = commit(
            &locked,
            reserved.clone(),
            "analyze_metadata",
            review,
            details,
        )?;
        if review.confirm.is_none() {
            return Ok((view, None));
        }

        // A crash from here on leaves a consumed approval. Do not repair
        // uncertainty by submitting a new work id.
        let artifact = Artifact::create(session, locked.remote, plan, &input)?;
        let current = Environment::inspect(session)?;
        if current.platform != environment.platform {
            return Err(failure());
        }
        let coordinator = current.coordinator(session, &artifact.directory, plan)?;
        artifact.verify(&input)?;
        frame.revalidate(&assignment.source)?;
        assignment.authorize(&locked.principal, &session.args.action, now())?;
        let options = SubmitOptions {
            persistence: Persistence::MetadataOnly,
            ..SubmitOptions::default()
        };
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
        Ok((
            view,
            Some(Pending {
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
    finish(session, occurrence, input, pending)
}

fn finish(
    session: &Session<'_>,
    occurrence: &DodOccurrence,
    input: Input,
    pending: Pending,
) -> Result<Value> {
    let Pending {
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
    let Some(report) = input.verify(&outcome) else {
        session.locked(|locked| {
            session.require(&locked, &expected)?;
            update(&locked, status(None))
        })?;
        return Err(failure());
    };
    // Never release a result to a changed profile, expired grant or moved
    // target. Reacquire both the dispatcher and descriptor-checked evidence.
    let (current, frame, evidence) = session.acquire(occurrence)?;
    if expected != current || Input::from_evidence(&evidence)? != input {
        return Err(failure());
    }
    session.locked(|locked| {
        let assignment = session.require(&locked, &expected)?;
        require_delegate_owner(session.target.remote_dir(), session.target.member())?;
        frame.revalidate(&assignment.source)?;
        let receipt = status(Some(digest(&report)?));
        update(&locked, receipt.clone())?;
        Ok(json!({
            "state":"analysis_verified", "record_digest":evidence.record,
            "source":assignment.source, "receipt":receipt, "result":report,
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
}
