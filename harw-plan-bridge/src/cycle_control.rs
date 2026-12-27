//! Pure structural preflight. Does not authorize, mutate, or acquire a lease.
use harw_job_core::JobState;
use harw_types::{ContentDigest, WorkId};

pub mod visit;

use crate::intent_cycle::CheckpointFence;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CycleRunRefV1 {
    pub work_id: WorkId,
    pub definition_digest: ContentDigest,
    pub definition_revision: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CycleCursorV1 {
    pub job_revision: u64,
    pub lease_epoch: u64,
    pub fence: CheckpointFence,
    pub control_revision: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    Pause,
    Resume,
    Step,
    Replace,
    Cancel,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mode {
    Open,
    Draining,
    Parked,
    OneStep,
}

/// Private server view reconstructed under the Job and cycle locks.
/// Parked requires an exact cycle pause receipt, never just a Pending row.
#[derive(Clone, Debug)]
pub struct CycleRun {
    pub identity: CycleRunRefV1,
    pub cursor: CycleCursorV1,
    pub state: JobState,
    pub mode: Mode,
    pub leased: bool,
    pub in_flight: bool,
    pub terminal: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Intent {
    Park,
    RequestDrain,
    RequestReady,
    RequestOne { stop_after: u64 },
    ReviewReplacement,
    RequestCancellation,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refusal {
    Conflict,
    Exhausted,
    State,
}

impl CycleRun {
    /// Compare the whole observation. Call only after scoped lookup and
    /// request deduplication. Recheck under lock before durable publication.
    ///
    /// # Errors
    /// Rejects stale snapshots, exhausted counters and illegal control pairs.
    /// No return value serves as a permission or proof of a Job transition.
    pub fn preview(
        &self,
        expected: &CycleRunRefV1,
        cursor: &CycleCursorV1,
        action: Action,
    ) -> Result<Intent, Refusal> {
        if &self.identity != expected || &self.cursor != cursor {
            return Err(Refusal::Conflict);
        }
        if self.terminal || expected.definition_revision == 0
            || cursor.fence.epoch > cursor.lease_epoch
            || (self.leased && cursor.fence.epoch != cursor.lease_epoch)
        {
            return Err(Refusal::State);
        }
        if cursor.job_revision == u64::MAX || cursor.control_revision == u64::MAX
            || cursor.lease_epoch == u64::MAX || cursor.fence.epoch == u64::MAX
            || (action == Action::Replace && expected.definition_revision == u64::MAX)
            || (matches!(action, Action::Step | Action::Resume)
                && cursor.fence.sequence == u64::MAX)
        {
            return Err(Refusal::Exhausted);
        }
        match (self.state, self.mode, self.leased, self.in_flight, action) {
            (JobState::Ready, Mode::Open, false, false, Action::Pause) => Ok(Intent::Park),
            (JobState::Running, Mode::Open, true, _, Action::Pause) => Ok(Intent::RequestDrain),
            (JobState::Pending, Mode::Parked, false, false, Action::Resume) =>
                Ok(Intent::RequestReady),
            (JobState::Pending, Mode::Parked, false, false, Action::Step) =>
                Ok(Intent::RequestOne {
                    stop_after: cursor.fence.sequence.checked_add(1).ok_or(Refusal::Exhausted)?,
                }),
            (JobState::Pending, Mode::Parked, false, false, Action::Replace) =>
                Ok(Intent::ReviewReplacement),
            (JobState::Running, Mode::Open | Mode::Draining | Mode::OneStep,
                true, _, Action::Cancel)
            | (JobState::Ready, Mode::Open | Mode::OneStep, false, _, Action::Cancel)
            | (JobState::Pending, Mode::Parked, false, false, Action::Cancel) =>
                Ok(Intent::RequestCancellation),
            _ => Err(Refusal::State),
        }
    }
}

use harw_protocol::cycle_control::{Change, CommandV1, RunState, SnapshotV1};

impl CycleRun {
    /// # Errors
    /// Reject an invalid request or stale run. Caller retains the original
    /// command and its commitment for authority, idempotency and replacement.
    pub fn preview_command(&self, c: &CommandV1) -> Result<Intent, Refusal> {
        c.validate().map_err(|_| Refusal::State)?;
        self.preview(
            &CycleRunRefV1 {
                work_id: c.work_id.clone(),
                definition_digest: c.definition_digest,
                definition_revision: c.definition_revision,
            },
            &CycleCursorV1 {
                job_revision: c.job_revision,
                lease_epoch: c.lease_epoch,
                fence: CheckpointFence { epoch: c.checkpoint_epoch, sequence: c.sequence },
                control_revision: c.control_revision,
            },
            match c.action {
                Change::Pause {} => Action::Pause,
                Change::Resume {} => Action::Resume,
                Change::Cancel {} => Action::Cancel,
                Change::Step {} => Action::Step,
                Change::Replace { .. } => Action::Replace,
            },
        )
    }

    /// Use only after authenticated, scoped, coherent lookup. No objective,
    /// criterion text, locators, journal keys, raw evidence or lease tokens.
    ///
    /// # Errors
    /// Reject mismatched or unsupported records. Only compiled v1 bindings
    /// whose definition is the checkpoint intent are supported here.
    pub fn project(
        &self, record: &crate::cycle_runtime::CycleRecord,
    ) -> Result<SnapshotV1, Refusal> {
        use crate::intent_cycle::{CYCLE_CHECKPOINT_SCHEMA, EvidenceSourceKind, EvidenceTrust};
        let check = &record.checkpoint;
        if record.schema_version != crate::cycle_runtime::CYCLE_RECORD_SCHEMA
            || check.schema_version != CYCLE_CHECKPOINT_SCHEMA
            || self.identity.work_id != record.work_id
            || record.cycle_id != record.work_id.as_str()
            || check.intent_id != format!("intent-{}", record.work_id.as_str())
            || self.identity.definition_digest != check.intent_digest
            || self.identity.definition_revision != check.intent_revision
            || check.intent_revision != 1
            || self.cursor.fence != check.fence
            || self.cursor.lease_epoch < check.fence.epoch
            || self.in_flight != record.in_flight.is_some()
            || self.terminal != check.terminal.is_some()
        {
            return Err(Refusal::Conflict);
        }
        let state = match (self.state, self.mode, self.leased) {
            (JobState::Pending, Mode::Parked, false) if !self.in_flight => RunState::Parked,
            (JobState::Pending, Mode::Open, false) => RunState::Pending,
            (JobState::Ready, Mode::Open, false) => RunState::Ready,
            (JobState::Running, Mode::Open, true) => RunState::Running,
            (JobState::Running, Mode::Draining, true) => RunState::Draining,
            (JobState::Running, Mode::OneStep, true)
            | (JobState::Ready, Mode::OneStep, false) => RunState::Stepping,
            (JobState::Blocked, _, false) => RunState::Blocked,
            (JobState::Completed, _, false) if matches!(
                check.terminal, Some(crate::intent_cycle::CycleTerminal::CompletionProposed)
            ) => RunState::Completed,
            (JobState::Cancelled, _, false) => RunState::Cancelled,
            (JobState::Failed, _, false) => RunState::Failed,
            _ => return Err(Refusal::State),
        };
        let verified = check.criteria_met.values().filter(|id| {
            check.evidence.get(*id).is_some_and(|e| {
                e.id == **id && e.trust == EvidenceTrust::Verified
                    && e.source == EvidenceSourceKind::Verification
            })
        }).count();
        Ok(SnapshotV1 {
            work_id: record.work_id.clone(),
            definition_digest: check.intent_digest,
            definition_revision: check.intent_revision,
            job_revision: self.cursor.job_revision,
            lease_epoch: self.cursor.lease_epoch,
            checkpoint_epoch: check.fence.epoch,
            sequence: check.fence.sequence,
            control_revision: self.cursor.control_revision,
            state,
            in_flight: self.in_flight,
            transitions_used: check.transitions_used,
            verified_criteria: u32::try_from(verified).map_err(|_| Refusal::Exhausted)?,
        })
    }
}

/// Decision at a worker safe point. The Job owner still validates the actual
/// claim, scope, cancellation and resource reservation under its own lock.
#[derive(Debug, Eq, PartialEq)]
pub enum Boundary {
    ReconcileOnly,
    ParkAfterSettlement,
    Terminal,
    ProposeOne,
}

/// Opaque comparison state for a single-step command, never a bearer token.
/// Reconstruct from the exact durable acceptance and the reviewed parked
/// image on each claim. Never recompute a target from current progress.
pub struct StepFence {
    identity: CycleRunRefV1,
    first_epoch: u64,
    start: u64,
    stop: u64,
    revision: u64,
    commitment: ContentDigest,
}

impl StepFence {
    /// # Errors
    /// Fails on a changed command, invalid preimage or non-adjacent release.
    /// Caller validates custody of the durable receipt and its scope.
    pub fn from_committed(
        parked: &CycleRun,
        command: &CommandV1,
        commitment: ContentDigest,
        committed_revision: u64,
    ) -> Result<Self, Refusal> {
        if command.commitment().map_err(|_| Refusal::State)? != commitment
            || parked.cursor.control_revision.checked_add(1) != Some(committed_revision)
        {
            return Err(Refusal::Conflict);
        }
        let Intent::RequestOne { stop_after } = parked.preview_command(command)? else {
            return Err(Refusal::State);
        };
        Ok(Self {
            identity: parked.identity.clone(),
            first_epoch: parked.cursor.lease_epoch.checked_add(1).ok_or(Refusal::Exhausted)?,
            start: parked.cursor.fence.sequence,
            stop: stop_after,
            revision: committed_revision,
            commitment,
        })
    }

    /// # Errors
    /// A takeover must rebind before inspection. The caller must compare the
    /// current durable control commitment, preserve the same attempt and redo
    /// this check inside locked begin_step. A renewed Job revision is normal.
    pub fn inspect(
        &self,
        live: &CycleRun,
        current_commitment: ContentDigest,
    ) -> Result<Boundary, Refusal> {
        if live.identity != self.identity || current_commitment != self.commitment
            || live.cursor.control_revision != self.revision
            || live.cursor.lease_epoch < self.first_epoch
            || live.cursor.fence.epoch != live.cursor.lease_epoch
        {
            return Err(Refusal::Conflict);
        }
        if live.state != JobState::Running || !live.leased || live.mode != Mode::OneStep {
            return Err(Refusal::State);
        }
        let sequence = live.cursor.fence.sequence;
        if sequence == self.stop && !live.in_flight {
            return Ok(if live.terminal { Boundary::Terminal } else { Boundary::ParkAfterSettlement });
        }
        if sequence != self.start || live.terminal {
            return Err(Refusal::Conflict);
        }
        Ok(if live.in_flight { Boundary::ReconcileOnly } else { Boundary::ProposeOne })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parked() -> CycleRun {
        CycleRun {
            identity: CycleRunRefV1 {
                work_id: WorkId::from_str("job-cycle-control"),
                definition_digest: ContentDigest::of(b"reviewed"),
                definition_revision: 1,
            },
            cursor: CycleCursorV1 {
                job_revision: 8,
                lease_epoch: 2,
                fence: CheckpointFence { epoch: 2, sequence: 4 },
                control_revision: 3,
            },
            state: JobState::Pending,
            mode: Mode::Parked,
            leased: false,
            in_flight: false,
            terminal: false,
        }
    }

    fn release(r: &CycleRun) -> Result<(StepFence, ContentDigest, CycleRun), Refusal> {
        let c = CommandV1 {
            request_id: [1; 16],
            work_id: r.identity.work_id.clone(),
            definition_digest: r.identity.definition_digest,
            definition_revision: r.identity.definition_revision,
            job_revision: r.cursor.job_revision,
            lease_epoch: r.cursor.lease_epoch,
            checkpoint_epoch: r.cursor.fence.epoch,
            sequence: r.cursor.fence.sequence,
            control_revision: r.cursor.control_revision,
            action: Change::Step {},
        };
        let seal = c.commitment().map_err(|_| Refusal::State)?;
        let fence = StepFence::from_committed(r, &c, seal, 4)?;
        let mut live = r.clone();
        live.mode = Mode::OneStep;
        live.leased = true;
        live.state = JobState::Running;
        live.cursor.control_revision = 4;
        live.cursor.job_revision = 10;
        live.cursor.lease_epoch = 3;
        live.cursor.fence.epoch = 3;
        Ok((fence, seal, live))
    }

    #[test]
    fn step_recovery_uses_the_original_absolute_target() -> Result<(), Refusal> {
        let (fence, seal, mut run) = release(&parked())?;
        assert_eq!(fence.inspect(&run, seal)?, Boundary::ProposeOne);
        run.in_flight = true;
        run.cursor.job_revision += 1;
        assert_eq!(fence.inspect(&run, seal)?, Boundary::ReconcileOnly);
        run.in_flight = false;
        run.cursor.fence.sequence += 1;
        run.cursor.lease_epoch += 1;
        assert_eq!(fence.inspect(&run, seal), Err(Refusal::Conflict));
        run.cursor.fence.epoch = run.cursor.lease_epoch;
        assert_eq!(fence.inspect(&run, seal)?, Boundary::ParkAfterSettlement);
        run.terminal = true;
        assert_eq!(fence.inspect(&run, seal)?, Boundary::Terminal);
        Ok(())
    }

    #[test]
    fn step_refuses_changed_control_or_wrong_epoch() -> Result<(), Refusal> {
        let (fence, seal, mut run) = release(&parked())?;
        assert_eq!(fence.inspect(&run, ContentDigest::of(b"other")), Err(Refusal::Conflict));
        run.cursor.lease_epoch = 2;
        run.cursor.fence.epoch = 2;
        assert_eq!(fence.inspect(&run, seal), Err(Refusal::Conflict));
        run.cursor.lease_epoch = 3;
        run.cursor.fence.epoch = 3;
        run.cursor.control_revision += 1;
        assert_eq!(fence.inspect(&run, seal), Err(Refusal::Conflict));
        Ok(())
    }

    #[test]
    fn exact_parked_step_only() {
        let mut r = parked();
        assert_eq!(r.preview(&r.identity, &r.cursor, Action::Step), Ok(Intent::RequestOne { stop_after: 5 }));
        r.in_flight = true;
        assert_eq!(r.preview(&r.identity, &r.cursor, Action::Step), Err(Refusal::State));
        r.in_flight = false;
        r.mode = Mode::Open;
        assert_eq!(r.preview(&r.identity, &r.cursor, Action::Resume), Err(Refusal::State));
    }

    #[test]
    fn stale_identity_or_fence_conflicts() {
        let r = parked();
        let mut old = r.cursor.clone();
        old.fence.epoch -= 1;
        assert_eq!(r.preview(&r.identity, &old, Action::Cancel), Err(Refusal::Conflict));
        let mut other = r.identity.clone();
        other.definition_digest = ContentDigest::of(b"another");
        assert_eq!(r.preview(&other, &r.cursor, Action::Replace), Err(Refusal::Conflict));
    }

    #[test]
    fn running_pause_only_requests_drain() {
        let mut r = parked();
        r.state = JobState::Running;
        r.mode = Mode::Open;
        r.leased = true;
        r.in_flight = true;
        assert_eq!(r.preview(&r.identity, &r.cursor, Action::Pause), Ok(Intent::RequestDrain));
        assert_eq!(r.preview(&r.identity, &r.cursor, Action::Replace), Err(Refusal::State));
        r.terminal = true;
        assert_eq!(r.preview(&r.identity, &r.cursor, Action::Resume), Err(Refusal::State));
    }

    #[test]
    fn exhausted_revision_never_wraps() {
        let mut r = parked();
        r.cursor.control_revision = u64::MAX;
        assert_eq!(r.preview(&r.identity, &r.cursor, Action::Resume), Err(Refusal::Exhausted));
    }
}
