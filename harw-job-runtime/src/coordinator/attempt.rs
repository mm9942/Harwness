//! Durable attempt record (Job-Runtime-Doc §6, §15).
//!
//! The job record in `harw-job-store` carries the governance state
//! ([`harw_job_core::JobState`]). The finer attempt lifecycle
//! ([`LifecycleState`]), the recovery identity and the enforcement report
//! live in one sidecar per attempt: `attempts/<attempt-id>.json`
//! ([`ATTEMPTS_SIDECAR`]).
//!
//! The attempt id is derived from the job id and the store-issued fencing
//! epoch ([`attempt_id_for`]), so it is unique per claim, and every attempt
//! only ever writes its own sidecar: a runner that lost its lease can record
//! its own `Lost` outcome without touching the successor's attempt.

use harw_job_core::{
    AttemptId, CancellationCause, Deadline, ExitOutcome, LifecycleEvent, LifecycleState,
    LifecycleTransition, RunnerId, SandboxReport,
};
use harw_types::WorkId;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::error::RuntimeError;

/// Sidecar kind of attempt records in the job store.
pub const ATTEMPTS_SIDECAR: &str = "attempts";

/// Current schema version of [`AttemptRecord`].
pub const ATTEMPT_RECORD_VERSION: u16 = 1;

/// The attempt id of the claim with fencing `epoch` on `job`:
/// `<job-id>-e<epoch>`.
///
/// # Errors
/// [`RuntimeError::AttemptRecord`] if the job id is not a valid attempt id
/// component (it is always a valid store id, which is stricter).
pub fn attempt_id_for(job: &WorkId, epoch: u64) -> Result<AttemptId, RuntimeError> {
    let raw = format!("{}-e{epoch}", job.as_str());
    AttemptId::new(raw.clone()).map_err(|error| RuntimeError::AttemptRecord {
        attempt: raw,
        detail: error.to_string(),
    })
}

/// The attempt named by a job cgroup path, its last component without the
/// `harw-job-` prefix. A name with replaced characters finds no record.
#[must_use]
pub fn attempt_of_cgroup(path: &str) -> Option<&str> {
    path.rsplit('/')
        .next()?
        .strip_prefix("harw-job-")
        .filter(|attempt| !attempt.is_empty())
}

/// The launch of an attempt whose primary still runs in its job cgroup.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningLaunch {
    /// The job.
    pub job: WorkId,
    /// Fencing epoch of the claim.
    pub epoch: u64,
    /// When the body was spawned.
    pub started_at: Timestamp,
    /// Enforcement reported by the launch itself.
    pub sandbox: SandboxReport,
}

/// Persisted state of one attempt, generic over the executor's identity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(bound(
    serialize = "I: Serialize",
    deserialize = "I: serde::de::DeserializeOwned"
))]
#[serde(deny_unknown_fields)]
pub struct AttemptRecord<I> {
    /// Schema version ([`ATTEMPT_RECORD_VERSION`]).
    pub version: u16,
    /// The job.
    pub job_id: WorkId,
    /// The attempt.
    pub attempt_id: AttemptId,
    /// Runner holding the lease of this attempt.
    pub runner_id: RunnerId,
    /// Fencing epoch of the claim.
    pub epoch: u64,
    /// Present only on the exact sealed, reviewed Python attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub python_commitment: Option<harw_types::ContentDigest>,
    /// Current lifecycle state.
    pub state: LifecycleState,
    /// Every validated transition, in order.
    pub transitions: Vec<LifecycleTransition>,
    /// Recovery identity of the primary process, once spawned.
    #[serde(default)]
    pub identity: Option<I>,
    /// Diagnostic PID of the primary.
    #[serde(default)]
    pub pid: Option<u32>,
    /// Achieved enforcement, once known.
    #[serde(default)]
    pub sandbox: Option<SandboxReport>,
    /// When the body was spawned.
    #[serde(default)]
    pub started_at: Option<Timestamp>,
    /// Wall-clock deadline of the attempt.
    #[serde(default)]
    pub deadline: Option<Deadline>,
    /// How the primary ended, if observed.
    #[serde(default)]
    pub exit: Option<ExitOutcome>,
    /// Why the attempt was cancelled, if it was.
    #[serde(default)]
    pub cancellation: Option<CancellationCause>,
    /// Human-readable reason of a non-success terminal state.
    #[serde(default)]
    pub reason: Option<String>,
    /// Whether the attempt was resumed by a restarted coordinator.
    #[serde(default)]
    pub recovered: bool,
    /// Last update.
    pub updated_at: Timestamp,
}

impl<I> AttemptRecord<I> {
    /// A freshly claimed attempt: `Queued → Claimed`.
    ///
    /// # Errors
    /// Never in practice; the transition is part of the table.
    pub fn claimed(
        job_id: WorkId,
        attempt_id: AttemptId,
        runner_id: RunnerId,
        epoch: u64,
        now: Timestamp,
    ) -> Result<Self, RuntimeError> {
        let claim = LifecycleTransition::apply(LifecycleState::Queued, LifecycleEvent::Claim)?;
        Ok(Self {
            version: ATTEMPT_RECORD_VERSION,
            job_id,
            attempt_id,
            runner_id,
            epoch,
            python_commitment: None,
            state: claim.target_state(),
            transitions: vec![claim],
            identity: None,
            pid: None,
            sandbox: None,
            started_at: None,
            deadline: None,
            exit: None,
            cancellation: None,
            reason: None,
            recovered: false,
            updated_at: now,
        })
    }

    /// Applies `event` through the lifecycle table.
    ///
    /// # Errors
    /// [`RuntimeError::Transition`] if the table rejects it (nothing
    /// changes).
    pub fn apply(&mut self, event: LifecycleEvent, now: Timestamp) -> Result<(), RuntimeError> {
        let transition = LifecycleTransition::apply(self.state, event)?;
        self.state = transition.target_state();
        self.transitions.push(transition);
        self.updated_at = now;
        Ok(())
    }

    /// Whether the attempt has reached a terminal state.
    #[must_use]
    pub fn is_terminal(&self) -> bool {
        self.state.is_terminal()
    }
}

impl<I: Serialize> AttemptRecord<I> {
    /// Encodes the record as sidecar bytes.
    ///
    /// # Errors
    /// [`RuntimeError::AttemptRecord`] on an encoder failure.
    pub fn to_bytes(&self) -> Result<Vec<u8>, RuntimeError> {
        serde_json::to_vec_pretty(self).map_err(|error| RuntimeError::AttemptRecord {
            attempt: self.attempt_id.to_string(),
            detail: error.to_string(),
        })
    }
}

impl<I: serde::de::DeserializeOwned> AttemptRecord<I> {
    /// Decodes and version-checks a sidecar.
    ///
    /// # Errors
    /// [`RuntimeError::AttemptRecord`] for undecodable bytes or an unknown
    /// version.
    pub fn from_bytes(attempt: &str, bytes: &[u8]) -> Result<Self, RuntimeError> {
        let record: Self =
            serde_json::from_slice(bytes).map_err(|error| RuntimeError::AttemptRecord {
                attempt: attempt.to_owned(),
                detail: error.to_string(),
            })?;
        if record.version != ATTEMPT_RECORD_VERSION {
            return Err(RuntimeError::AttemptRecord {
                attempt: attempt.to_owned(),
                detail: format!(
                    "version {} is not supported (this build reads {ATTEMPT_RECORD_VERSION})",
                    record.version
                ),
            });
        }
        if record.attempt_id.as_str() != attempt {
            return Err(RuntimeError::AttemptRecord {
                attempt: attempt.to_owned(),
                detail: format!("record is keyed to attempt '{}'", record.attempt_id),
            });
        }
        Ok(record)
    }
}

#[cfg(target_os = "linux")]
impl AttemptRecord<harw_job_linux::LinuxRecoveryIdentity> {
    /// What the record alone says about a launch in `cgroup`.
    fn launch_in(&self, cgroup: &str) -> Option<RunningLaunch> {
        let identity = self.identity.as_ref()?;
        if self.state != LifecycleState::Running
            || attempt_of_cgroup(cgroup) != Some(self.attempt_id.as_str())
            || identity.attempt_id != self.attempt_id
            || identity.cgroup_path.as_deref() != Some(cgroup)
        {
            return None;
        }
        Some(RunningLaunch {
            job: self.job_id.clone(),
            epoch: self.epoch,
            started_at: self.started_at?,
            sandbox: self.sandbox?,
        })
    }

    /// The launch of this attempt while its primary runs in `cgroup`, a path as
    /// in `/proc/<pid>/cgroup`. The record holds neither boot nor kernel id, so
    /// the caller pins both around this call. Reads only and signals nothing.
    /// None means unknown, also while a trampoline has not reported yet.
    #[must_use]
    pub fn running_launch(&self, cgroup: &str) -> Option<RunningLaunch> {
        let launch = self.launch_in(cgroup)?;
        let identity = self.identity.as_ref()?;
        // `verify` alone accepts a process whose cgroup is not readable.
        let observed = harw_job_linux::proc::snapshot(identity.pid).ok()?;
        (observed.cgroup_v2_path.as_deref() == Some(cgroup)
            && matches!(identity.verify(), Ok(harw_job_linux::IdentityCheck::Alive)))
        .then_some(launch)
    }
}

#[cfg(test)]
mod tests {
    use super::{AttemptRecord, attempt_id_for, attempt_of_cgroup};
    use crate::test_support::{TestResult, ctx};
    use harw_job_core::{LifecycleEvent, LifecycleState, RunnerId};
    use harw_types::WorkId;
    use jiff::Timestamp;

    fn record() -> TestResult<AttemptRecord<u32>> {
        let job = WorkId::from_str("job-1");
        let attempt = attempt_id_for(&job, 3).map_err(ctx("attempt id"))?;
        assert_eq!(attempt.as_str(), "job-1-e3");
        AttemptRecord::claimed(
            job,
            attempt,
            RunnerId::new("runner-a").map_err(ctx("runner"))?,
            3,
            Timestamp::UNIX_EPOCH,
        )
        .map_err(ctx("claimed"))
    }

    #[test]
    fn lifecycle_is_validated_and_recorded() -> TestResult {
        let mut record = record()?;
        assert_eq!(record.state, LifecycleState::Claimed);
        record
            .apply(LifecycleEvent::Start, Timestamp::UNIX_EPOCH)
            .map_err(ctx("start"))?;
        record
            .apply(LifecycleEvent::Spawned, Timestamp::UNIX_EPOCH)
            .map_err(ctx("spawned"))?;
        assert!(
            record
                .apply(LifecycleEvent::Claim, Timestamp::UNIX_EPOCH)
                .is_err()
        );
        assert_eq!(record.state, LifecycleState::Running);
        record
            .apply(LifecycleEvent::Succeed, Timestamp::UNIX_EPOCH)
            .map_err(ctx("succeed"))?;
        assert!(record.is_terminal());
        assert_eq!(record.transitions.len(), 4);
        Ok(())
    }

    #[test]
    fn sidecar_round_trips_and_rejects_foreign_keys() -> TestResult {
        let mut record = record()?;
        record.identity = Some(42);
        let bytes = record.to_bytes().map_err(ctx("encode"))?;
        let back = AttemptRecord::<u32>::from_bytes("job-1-e3", &bytes).map_err(ctx("decode"))?;
        assert_eq!(back, record);
        assert!(AttemptRecord::<u32>::from_bytes("job-1-e4", &bytes).is_err());
        let mut future = record;
        future.version = 99;
        let bytes = future.to_bytes().map_err(ctx("encode"))?;
        assert!(AttemptRecord::<u32>::from_bytes("job-1-e3", &bytes).is_err());
        Ok(())
    }

    #[test]
    fn a_job_cgroup_names_its_attempt() {
        assert_eq!(
            attempt_of_cgroup("/harw.slice/harw-job-job-1-e3"),
            Some("job-1-e3")
        );
        for path in [
            "",
            "/harw.slice/harw-job-",
            "/harw.slice/job-1-e3",
            "/harw.slice/harw-job-job-1-e3/",
            "/harw.slice/harw-job-job-1-e3/child",
        ] {
            assert_eq!(attempt_of_cgroup(path), None, "{path}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_launch_counts_only_for_its_running_attempt_in_its_cgroup() -> TestResult {
        use harw_job_core::{EnforcementState, SandboxReport};
        use harw_job_linux::LinuxRecoveryIdentity;

        use crate::test_support::TestError;

        const CGROUP: &str = "/harw.slice/harw-job-job-1-e3";
        let sandbox = SandboxReport::uniform(EnforcementState::Partial);
        let job = WorkId::from_str("job-1");
        let attempt = attempt_id_for(&job, 3).map_err(ctx("attempt id"))?;
        let runner = RunnerId::new("runner-a").map_err(ctx("runner"))?;
        let mut record =
            AttemptRecord::claimed(job, attempt.clone(), runner.clone(), 3, Timestamp::UNIX_EPOCH)
                .map_err(ctx("claimed"))?;
        record.identity = Some(LinuxRecoveryIdentity {
            pid: u32::MAX,
            process_start_time: Some(1),
            cgroup_path: Some(CGROUP.to_owned()),
            executable: None,
            runner_id: runner,
            attempt_id: attempt,
        });
        record.sandbox = Some(sandbox);
        record.started_at = Some(Timestamp::UNIX_EPOCH);
        assert_eq!(record.launch_in(CGROUP), None, "not running yet");
        for event in [LifecycleEvent::Start, LifecycleEvent::Spawned] {
            record
                .apply(event, Timestamp::UNIX_EPOCH)
                .map_err(ctx("running"))?;
        }
        let launch = record
            .launch_in(CGROUP)
            .ok_or(TestError::Missing("running launch"))?;
        assert_eq!((launch.epoch, launch.sandbox), (3, sandbox));
        // The record alone is no proof that the process still runs.
        assert_eq!(record.running_launch(CGROUP), None);
        for other in [
            "/other.slice/harw-job-job-1-e3",
            "/harw.slice/harw-job-job-1-e4",
            "/harw.slice",
        ] {
            assert_eq!(record.launch_in(other), None, "{other}");
        }
        let mut foreign = record.clone();
        if let Some(identity) = &mut foreign.identity {
            identity.attempt_id =
                attempt_id_for(&WorkId::from_str("job-1"), 4).map_err(ctx("other attempt"))?;
        }
        assert_eq!(foreign.launch_in(CGROUP), None);
        let mut silent = record.clone();
        silent.sandbox = None;
        assert_eq!(silent.launch_in(CGROUP), None);
        record
            .apply(LifecycleEvent::Succeed, Timestamp::UNIX_EPOCH)
            .map_err(ctx("succeed"))?;
        assert_eq!(record.launch_in(CGROUP), None);
        Ok(())
    }
}
