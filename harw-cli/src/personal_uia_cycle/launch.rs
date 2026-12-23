//! One-use detached launch for an already admitted, unclaimed Personal cycle.

use std::{
    cell::Cell,
    collections::BTreeSet,
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

#[cfg(not(test))]
use harw_job_runtime::detached::spawn_local_intent_cycle;
use harw_job_runtime::{JobState, StoredJob, detached::LOCAL_CYCLE_TICKET};
use harw_job_store::{RecordStore, StoreError};
use harw_plan_bridge::cycle_job::IntentCycleJobInput;
use harw_session_host::{HostError, uia_catalog::PolicyScope};
use harw_session_store::{ClaimRequest, JobStore};
use harw_types::{ContentDigest, WorkId};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use super::{
    Target, as_host_error, digest,
    execution::{Prepared, source_withdrawn},
};
use crate::{
    job_worker::{
        JobRuntimeRoot, JobWorkerContext, LEASE_TTL_SECONDS, run_admitted_personal_cycle,
    },
    personal_uia_persona::learning::lessons,
    personal_uia_policy::{self, Budget, Demand, Refusal, Want},
};

const LAUNCHES: &str = "personal-cycle-launches";
const MAX_STATE_BYTES: usize = 2048;

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum LaunchOutcome {
    Requested,
    AlreadyRecorded,
    SpawnFailed,
    NotRequested,
    Uncertain,
    /// The job stays Ready, without a ticket or attempt.
    OwnerBudget,
    /// As for the budget, but the assistant policy does not allow the start.
    Policy,
    /// As for the budget, but a record named by this work was withdrawn.
    SourceWithdrawn,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state", deny_unknown_fields)]
enum Phase {
    Armed {
        ticket: ContentDigest,
    },
    Consumed,
    SpawnFailed,
    /// Only a note. The unclaimed job itself is unchanged.
    SourceWithdrawn,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LaunchState {
    source: ContentDigest,
    revision: u64,
    scope: ContentDigest,
    phase: Phase,
}

/// The source and observational selection have already been authenticated by
/// the caller. Revalidate existing job authority again under the launch lock.
pub(super) fn start(
    home: &Path,
    target: &Target,
    jobs: &JobStore,
    trigger: &WorkId,
    work: &WorkId,
    explicit_recovery: bool,
) -> Result<LaunchOutcome, HostError> {
    start_with_spawner(home, target, jobs, trigger, work, explicit_recovery, spawn)
}

pub(super) fn start_with_spawner(
    home: &Path,
    target: &Target,
    jobs: &JobStore,
    trigger: &WorkId,
    work: &WorkId,
    explicit_recovery: bool,
    spawn_worker: impl FnOnce(&Path, &str, &Path, &WorkId, ContentDigest) -> io::Result<()>,
) -> Result<LaunchOutcome, HostError> {
    let prepared = Prepared::read(jobs, work)?;
    if !prepared.is_for_trigger(trigger) {
        return Err(HostError::NotFound);
    }
    let record = jobs.get(work)?;
    let (source, workspace) = ready_scope(&record)?;
    if source != prepared.source() {
        return Err(HostError::Revoked);
    }
    let home = home.canonicalize()?;
    let cwd = workspace.canonicalize()?;
    let project = personal_uia_policy::project_id(&cwd);
    let policy = PolicyScope {
        project: Some(&project),
        session: Some(&target.record().canonical_session),
    };
    if let Some(reason) = policy_refusal(target, policy) {
        tracing::warn!(%reason, "Personal UIA cycle was not started because of its policy");
        return Ok(LaunchOutcome::Policy);
    }
    if let Err(reason) = crate::personal_uia_budget::preflight_in(
        target.remote_dir(),
        &target.record().instance,
        &record,
        policy,
    ) {
        tracing::warn!(%reason, "Personal UIA cycle was not started because of the owner budget");
        return Ok(LaunchOutcome::OwnerBudget);
    }
    let profile = target.profile_name();
    let scope = launch_scope(&home, profile, &cwd)?;
    let store = launch_store(jobs)?;
    let lock_id = lock_id(work);
    let mut nonce = [0; 32];
    getrandom::fill(&mut nonce).map_err(as_host_error)?;
    let ticket = ContentDigest::of(&nonce);
    let armed = LaunchState {
        source,
        revision: record.revision,
        scope,
        phase: Phase::Armed {
            ticket: ticket_digest(&ticket),
        },
    };
    {
        let _launch = store.lock(&lock_id).map_err(as_host_error)?;
        let previous = read_state(&store, work)?;
        if !can_arm(previous.as_ref(), &armed, explicit_recovery)? {
            return Ok(LaunchOutcome::AlreadyRecorded);
        }
        let reserved = prepared.with_current(&home, &cwd, jobs, target, &record, || {
            if jobs.get(work)? != record {
                return Err(HostError::Revoked);
            }
            save_state(&store, work, &armed)
        });
        if let Err(error) = reserved {
            if !source_withdrawn(&error) || !jobs.get(work).is_ok_and(|job| job == record) {
                return Err(error);
            }
            save_state(
                &store,
                work,
                &LaunchState {
                    phase: Phase::SourceWithdrawn,
                    ..armed
                },
            )?;
            return Ok(LaunchOutcome::SourceWithdrawn);
        }
    }

    // Do not hold membership, epoch, catalog or launch locks across spawn.
    // Only explicit launch can replace the ticket while the whole job is still
    // unclaimed. A delayed child must present the latest ticket under this lock.
    match spawn_worker(&home, profile, &cwd, work, ticket) {
        Ok(()) => Ok(LaunchOutcome::Requested),
        Err(_) => {
            // An OS spawn error means the child executable did not start. If
            // saving that fact is uncertain, keep the old Armed row conservative.
            let known_absent = (|| {
                let _launch = store.lock(&lock_id).map_err(as_host_error)?;
                if read_state(&store, work)?.as_ref() != Some(&armed) || jobs.get(work)? != record {
                    return Err(HostError::Revoked);
                }
                save_state(
                    &store,
                    work,
                    &LaunchState {
                        phase: Phase::SpawnFailed,
                        ..armed
                    },
                )
            })();
            Ok(if known_absent.is_ok() {
                LaunchOutcome::SpawnFailed
            } else {
                LaunchOutcome::Uncertain
            })
        }
    }
}

/// Why the assistant policy does not allow this start, whatever its budget.
/// The budget itself is checked together with the shared one.
fn policy_refusal(target: &Target, scope: PolicyScope<'_>) -> Option<Refusal> {
    let Ok(budget) = Budget::open(target.remote_dir(), &target.record().instance) else {
        return Some(Refusal::Unreadable);
    };
    budget
        .check(&Demand::default(), Want::Work(scope))
        .err()
        .filter(|refusal| refuses_start(*refusal))
}

const fn refuses_start(refusal: Refusal) -> bool {
    match refusal {
        Refusal::Paused | Refusal::Scope | Refusal::Mode | Refusal::Unreadable => true,
        Refusal::Busy | Refusal::Spent | Refusal::NeverFits | Refusal::PriceUnknown => false,
    }
}

/// Private child entry. A local command line alone proves no launch authority.
pub(crate) fn run_detached(home_override: Option<PathBuf>, raw_work: &str) -> Result<(), String> {
    let home = crate::home::resolve_home(home_override)?;
    let home = home.canonicalize().map_err(|error| error.to_string())?;
    let cwd = std::env::current_dir()
        .and_then(|path| path.canonicalize())
        .map_err(|error| error.to_string())?;
    let work = WorkId::try_from_str(raw_work).map_err(|_| "Invalid Personal UIA work ID.")?;
    let ticket = std::env::var(LOCAL_CYCLE_TICKET)
        .ok()
        .and_then(|value| value.parse::<ContentDigest>().ok())
        .ok_or("The exact Personal UIA launch ticket is absent.")?;
    run_detached_in_scope(home, cwd, work, ticket)
}

pub(super) fn run_detached_in_scope(
    home: PathBuf,
    cwd: PathBuf,
    work: WorkId,
    ticket: ContentDigest,
) -> Result<(), String> {
    let profile = harw_home::active_profile_name(&home);
    let profile_root =
        harw_home::profile_dir(&home, &profile).map_err(|error| error.to_string())?;
    let jobs = Arc::new(JobStore::new(&profile_root));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let prepared = Prepared::read(&jobs, &work).map_err(|error| error.to_string())?;
    let target = runtime
        .block_on(prepared.target(&home))
        .map_err(|error| error.to_string())?;
    let store = launch_store(&jobs).map_err(|error| error.to_string())?;
    let job = jobs.get(&work).map_err(|error| error.to_string())?;
    let (source, workspace) = ready_scope(&job).map_err(|error| error.to_string())?;
    if source != prepared.source() || workspace != cwd || target.profile_name() != profile {
        return Err("The launch does not match the authorized Personal UIA work scope.".into());
    }
    let scope = launch_scope(&home, &profile, &cwd).map_err(|error| error.to_string())?;
    let expected = LaunchState {
        source,
        revision: job.revision,
        scope,
        phase: Phase::Armed {
            ticket: ticket_digest(&ticket),
        },
    };
    let check_ticket = || {
        if read_state(&store, &work)
            .map_err(|error| error.to_string())?
            .as_ref()
            != Some(&expected)
        {
            return Err(
                "The exact Personal UIA launch ticket is unavailable or already consumed."
                    .to_owned(),
            );
        }
        Ok(())
    };
    // The three checks before the claim remember a withdrawn record.
    let withdrawn = Cell::new(false);
    let refused = |error: HostError| {
        if source_withdrawn(&error) {
            withdrawn.set(true);
        }
        error.to_string()
    };
    let check_current = || {
        check_ticket()?;
        prepared
            .with_current(&home, &cwd, &jobs, &target, &job, || Ok(()))
            .map_err(refused)
    };
    // Needs the launch lock, so no caller may still hold it.
    let note_refusal = || {
        if withdrawn.get() && note_withdrawal(&store, &jobs, &work, &expected, &job).is_err() {
            tracing::debug!("A stopped Personal UIA start was not noted.");
        }
    };
    // The shared owner budget comes before the profile lane, which holds the
    // profile-wide writer, and before the claim. It replaces none of the checks.
    let project = personal_uia_policy::project_id(&cwd);
    let budget = crate::personal_uia_budget::admit_in(
        target.remote_dir(),
        &target.record().instance,
        &jobs,
        &job,
        PolicyScope {
            project: Some(&project),
            session: Some(&target.record().canonical_session),
        },
        check_current,
    )
    .inspect_err(|_| note_refusal())?;
    let run = || -> Result<(), String> {
        // A withdrawn grant, replaced ticket or competing claim ends this
        // wait. No caller/launch locks and no credential resolution while idle.
        let admission = crate::job_worker::personal_admission(&home, &jobs, &job, check_current)?;
        let launch_lock = store
            .lock(&lock_id(&work))
            .map_err(|error| error.to_string())?;
        check_ticket()?;
        let ttl = SignedDuration::from_secs(LEASE_TTL_SECONDS);
        let claim = prepared
            .with_current(&home, &cwd, &jobs, &target, &job, || {
                save_state(
                    &store,
                    &work,
                    &LaunchState {
                        phase: Phase::Consumed,
                        ..expected.clone()
                    },
                )?;
                // CAS verifies the entire reviewed Ready record under its job lock.
                let claim = jobs.claim_exact(
                    &job,
                    &ClaimRequest {
                        worker_id: crate::job_worker::PERSONAL_CYCLE_WORKER_ID.to_owned(),
                        lease_ttl: ttl,
                        now: Timestamp::now(),
                    },
                )?;
                Ok(claim)
            })
            .map_err(refused)?;
        drop(launch_lock);
        let _permit = admission
            .activate(&claim)
            .map_err(|error| error.to_string())?;
        let transcript_root = jobs.root().join("transcripts");
        let context = Arc::new(JobWorkerContext {
            transcript_root,
            configured_submitters: Arc::new(BTreeSet::new()),
            runtime_root: Some(JobRuntimeRoot {
                home: home.clone(),
                cwd: cwd.clone(),
            }),
            knowledge: None,
            verify_runner: None,
        });
        // No provider is loaded outside the actual Personal execution. The
        // existing durable runner handles this one lease, including heartbeat,
        // cancellation, budget and final commit.
        runtime.block_on(run_admitted_personal_cycle(
            Arc::clone(&jobs),
            context,
            job.clone(),
            claim.token,
            ttl,
        ))
    };
    let result = run();
    if result.is_err() {
        note_refusal();
    }
    if let Some(permit) = budget {
        permit.settle(&jobs);
    }
    if result.is_ok() {
        propose_lessons(&home, &target, prepared.trigger(), &work);
    }
    result
}

/// Record why this start ended before its claim. A consumed or replaced ticket
/// and a changed job keep their state, and the job itself is never written.
fn note_withdrawal(
    store: &RecordStore<()>,
    jobs: &JobStore,
    work: &WorkId,
    expected: &LaunchState,
    job: &StoredJob,
) -> Result<(), HostError> {
    let _launch = store.lock(&lock_id(work)).map_err(as_host_error)?;
    if read_state(store, work)?.as_ref() != Some(expected) || jobs.get(work)? != *job {
        return Err(HostError::Revoked);
    }
    save_state(
        store,
        work,
        &LaunchState {
            phase: Phase::SourceWithdrawn,
            ..expected.clone()
        },
    )
}

/// Whether the last start of this still unclaimed job ended because a named
/// record was withdrawn. A later start, claim or cancellation voids the note.
pub(super) fn start_withdrawn(jobs: &JobStore, work: &WorkId) -> Result<bool, HostError> {
    let Some(state) = read_state(&launch_store(jobs)?, work)? else {
        return Ok(false);
    };
    if state.phase != Phase::SourceWithdrawn {
        return Ok(false);
    }
    let job = jobs.get(work)?;
    Ok(job.job.state == JobState::Ready && job.lease.is_none() && job.revision == state.revision)
}

/// A verified cycle can leave lessons for the owner's review. The job is
/// already stored and settled, so a failure here never changes its result.
fn propose_lessons(home: &Path, target: &Target, trigger: &WorkId, work: &WorkId) {
    let propose = || lessons::propose(home, target, trigger, work);
    let mut proposed = propose();
    // A repeated proposal of the same work stores nothing twice.
    for delay_ms in [100, 400] {
        if !matches!(proposed, Err(HostError::Busy(_))) {
            break;
        }
        std::thread::sleep(Duration::from_millis(delay_ms));
        proposed = propose();
    }
    if proposed.is_err() {
        tracing::debug!("No lesson was proposed from this Personal UIA cycle.");
    }
}

fn ready_scope(job: &StoredJob) -> Result<(ContentDigest, PathBuf), HostError> {
    if job.job.state != JobState::Ready
        || job.lease.is_some()
        || job.lease_epoch != 0
        || job.job.attempts != 0
        || job.completion.is_some()
        || job.cancellation.is_some()
        || job.not_before > Timestamp::now()
    {
        return Err(HostError::Revoked);
    }
    let typed = IntentCycleJobInput::from_job(job)?;
    let source = typed.personal_execution.ok_or(HostError::Revoked)?;
    let cwd = typed
        .workspace_root
        .filter(|path| path.is_absolute())
        .ok_or(HostError::Revoked)?;
    if typed.learning_root.is_some() {
        return Err(HostError::Revoked);
    }
    Ok((source, cwd))
}

fn can_arm(
    previous: Option<&LaunchState>,
    current: &LaunchState,
    explicit: bool,
) -> Result<bool, HostError> {
    match previous {
        None => Ok(true),
        Some(before)
            if before.source != current.source
                || before.revision != current.revision
                || before.scope != current.scope =>
        {
            Err(HostError::Revoked)
        }
        // An Armed ticket may belong to a delayed child. A Consumed ticket
        // may have been written just before a crash without the job claim.
        // The caller holds the child lock and compares the unchanged Ready
        // job before replacing either ticket. An old child cannot claim it.
        Some(_) => Ok(explicit),
    }
}

fn launch_scope(home: &Path, profile: &str, cwd: &Path) -> Result<ContentDigest, HostError> {
    digest(&("harw.personal-uia.detached-scope/v1", home, profile, cwd))
}

fn ticket_digest(ticket: &ContentDigest) -> ContentDigest {
    ContentDigest::of(ticket.as_bytes())
}

fn lock_id(work: &WorkId) -> String {
    format!(
        "personal-cycle-launch-{}",
        ContentDigest::of(work.as_str().as_bytes())
    )
}

fn launch_store(jobs: &JobStore) -> Result<RecordStore<()>, HostError> {
    RecordStore::open_existing_ambient(jobs.root())
        .map_err(as_host_error)?
        .ok_or(HostError::NotFound)
}

fn save_state(
    store: &RecordStore<()>,
    work: &WorkId,
    state: &LaunchState,
) -> Result<(), HostError> {
    let bytes = serde_json::to_vec(state).map_err(as_host_error)?;
    store
        .write_sidecar_checked(LAUNCHES, work.as_str(), &bytes, || Ok::<(), StoreError>(()))
        .map_err(as_host_error)
}

fn read_state(store: &RecordStore<()>, work: &WorkId) -> Result<Option<LaunchState>, HostError> {
    store
        .read_sidecar(LAUNCHES, work.as_str())
        .map_err(as_host_error)?
        .map(|bytes| {
            if bytes.len() > MAX_STATE_BYTES {
                return Err(HostError::Revoked);
            }
            serde_json::from_slice(&bytes).map_err(as_host_error)
        })
        .transpose()
}

#[cfg(test)]
mod test_support;
#[cfg(test)]
use test_support::spawn;
#[cfg(test)]
pub(crate) use test_support::{Fixture, fixture_enabled};

#[cfg(not(test))]
fn spawn(
    home: &Path,
    profile: &str,
    cwd: &Path,
    work: &WorkId,
    ticket: ContentDigest,
) -> io::Result<()> {
    let mut child = spawn_local_intent_cycle(home, profile, cwd, work, ticket)?;
    // The process remains detached if the caller exits. Reap it only while
    // this process remains alive; the JobStore is the result source.
    let _ = std::thread::Builder::new()
        .name("harw-personal-cycle-reaper".into())
        .spawn(move || {
            let _ = child.wait();
        });
    Ok(())
}

#[cfg(test)]
mod tests {
    use harw_job_runtime::{Budget, Job, JobKind, JobScope, RetryPolicy};
    use harw_plan_bridge::{INTENT_CYCLE_JOB_KIND, ReadOnlyCycleSpec};
    use harw_types::{ApprovalActor, TenantId, WorkspaceId};

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn detached_policy_uses_typed_marker_and_only_an_unclaimed_ready_row() -> TestResult {
        let now = Timestamp::UNIX_EPOCH;
        let mut job = Job::new(
            WorkId::from_str("trigger-existing-generic"),
            JobKind::Custom(INTENT_CYCLE_JOB_KIND.into()),
            Budget::unbounded(),
            RetryPolicy {
                max_attempts: 1,
                base_delay: SignedDuration::from_secs(1),
                factor: 1.0,
                max_delay: SignedDuration::from_secs(1),
                jitter: 0.0,
            },
            now,
        );
        job.mark_ready(now)?;
        let mut input = IntentCycleJobInput {
            schema_version: harw_plan_bridge::cycle_job::INTENT_CYCLE_INPUT_SCHEMA_VERSION,
            cycle_id: job.id.to_string(),
            intent_id: format!("intent-{}", job.id),
            spec: ReadOnlyCycleSpec::new(
                "read fixture".into(),
                Default::default(),
                Default::default(),
                None,
            ),
            requested_by: "owner".into(),
            tenant: Some(TenantId::from_str("test")),
            workspace_root: Some(PathBuf::from("/workspace")),
            learning_root: None,
            personal_execution: None,
        };
        let mut record = StoredJob {
            job,
            scope: JobScope::new(
                TenantId::from_str("test"),
                WorkspaceId::from_str("project"),
                ApprovalActor::Operator { id: "owner".into() },
            ),
            input: serde_json::to_value(&input)?,
            submitted_at: now,
            not_before: now,
            lease: None,
            lease_epoch: 0,
            completion: None,
            cancellation: None,
            revision: 0,
            trace: None,
        };
        assert!(!harw_plan_bridge::cycle_job::needs_personal_launcher(
            &record
        ));
        assert!(ready_scope(&record).is_err());
        let source = ContentDigest::of(b"review");
        input.personal_execution = Some(source);
        record.input = serde_json::to_value(&input)?;
        let (actual, scope) = ready_scope(&record)?;
        assert_eq!(actual, source);
        assert_eq!(scope, Path::new("/workspace"));
        assert!(harw_plan_bridge::cycle_job::needs_personal_launcher(
            &record
        ));
        record.job.attempts = 1;
        assert!(ready_scope(&record).is_err());
        record.job.attempts = 0;
        record.lease_epoch = 1;
        assert!(ready_scope(&record).is_err());
        Ok(())
    }

    #[test]
    fn a_budget_refusal_is_a_separate_launch_outcome() -> TestResult {
        assert_eq!(
            serde_json::to_value([
                LaunchOutcome::NotRequested,
                LaunchOutcome::OwnerBudget,
                LaunchOutcome::Policy,
                LaunchOutcome::SourceWithdrawn,
            ])?,
            serde_json::json!([
                "not_requested",
                "owner_budget",
                "policy",
                "source_withdrawn"
            ])
        );
        Ok(())
    }

    #[test]
    fn a_used_up_budget_is_not_reported_as_the_policy() {
        assert!(refuses_start(Refusal::Paused));
        assert!(refuses_start(Refusal::Scope));
        assert!(refuses_start(Refusal::Unreadable));
        assert!(!refuses_start(Refusal::Spent));
        assert!(!refuses_start(Refusal::NeverFits));
    }

    #[test]
    fn only_explicit_launch_can_replace_an_exact_durable_launch_reservation() -> TestResult {
        let armed = LaunchState {
            source: ContentDigest::of(b"source"),
            revision: 1,
            scope: launch_scope(Path::new("/home"), "owner", Path::new("/workspace"))?,
            phase: Phase::Armed {
                ticket: ticket_digest(&ContentDigest::of(b"one use")),
            },
        };
        assert!(can_arm(None, &armed, false)?);
        assert!(!can_arm(Some(&armed), &armed, false)?);
        assert!(can_arm(Some(&armed), &armed, true)?);
        let failed = LaunchState {
            phase: Phase::SpawnFailed,
            ..armed.clone()
        };
        assert!(!can_arm(Some(&failed), &armed, false)?);
        assert!(can_arm(Some(&failed), &armed, true)?);
        let consumed = LaunchState {
            phase: Phase::Consumed,
            ..armed.clone()
        };
        assert!(!can_arm(Some(&consumed), &armed, false)?);
        assert!(can_arm(Some(&consumed), &armed, true)?);
        let withdrawn = LaunchState {
            phase: Phase::SourceWithdrawn,
            ..armed.clone()
        };
        assert!(!can_arm(Some(&withdrawn), &armed, false)?);
        assert!(can_arm(Some(&withdrawn), &armed, true)?);
        let moved = LaunchState {
            scope: launch_scope(Path::new("/foreign-home"), "owner", Path::new("/workspace"))?,
            ..armed.clone()
        };
        assert!(can_arm(Some(&failed), &moved, true).is_err());
        Ok(())
    }
}

#[cfg(test)]
mod end_to_end_tests;
