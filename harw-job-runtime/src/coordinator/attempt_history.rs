//! Independent internal-system observation of a durable local process job
//! and the actual coordinator attempt records. No inference of historical
//! state from a governance revision/epoch counter, command payload, or
//! completion prose. No raw attempts, IDs, timestamps, runner, nonce,
//! command, path, process identity or sandbox details in the model input.

use super::{AttemptRecord,runner::retry_attempt_id};
use harw_job_core::{CancellationCause,ExitOutcome,JobDisposition,JobScope,JobSpecEnvelope,JobState,
    LifecycleEvent,LifecycleState,StoredJob};
use harw_job_store::{FsJobRecordStore,attempt_observation::{AttemptSidecars,AttemptObservationRefusal as E,AttemptHistoryLimits}};
use harw_types::ContentDigest;

type R<T>=Result<T,E>;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct JobHistoryLimits {
    pub source:AttemptHistoryLimits,
    pub max_transitions_per_attempt:u8,
}
impl JobHistoryLimits {
    pub const fn valid(self)->bool {
        self.source.valid() && self.max_transitions_per_attempt>0 && self.max_transitions_per_attempt<=32
    }
}
/// Counts of actual recorded attempt sidecars only. Slot counts separately
/// describe an observation window over possible fence/retry positions;
/// they never imply that an attempt was actually issued or ran.
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct AttemptHistoryBand {
    pub observed:u16,
    /// LifecycleState::ALL declaration order.
    pub recorded_states:[u16;10],
    /// LifecycleEvent::ALL declaration order.
    pub recorded_events:[u16;11],
    /// No exit record, zero exit, nonzero exit, signaled, explicit Unknown.
    pub exit_observations:[u16;5],
    /// No cancellation record, User, Deadline, Budget, LeaseLost, Shutdown, Policy.
    pub cancellation_observations:[u16;7],
    pub spawn_recorded:u16,
    pub start_timestamp_present:u16,
    pub sandbox_report_present:u16,
    pub recovery_recorded:u16,
}
impl Default for AttemptHistoryBand {
    fn default()->Self { Self {observed:0,recorded_states:[0;10],recorded_events:[0;11],
        exit_observations:[0;5],cancellation_observations:[0;7],spawn_recorded:0,
        start_timestamp_present:0,sandbox_report_present:0,recovery_recorded:0} }
}
#[derive(Clone,Debug,PartialEq,Eq)]
pub struct JobHistoryFeatures {
    /// Pending, Ready, Running, Completed, Blocked, Failed, Cancelled.
    pub governance_state:u8,
    /// Present only if an actual JobCompletion is recorded. No inference
    /// from JobState; Active is never an outcome here.
    pub recorded_completion:Option<u8>,
    pub completion_state_disagrees:bool,
    pub lease_present:bool,
    /// Persisted failed-attempt counter, not total attempts or starts.
    pub recorded_failed_attempts:u32,
    pub attempt_directory_present:bool,
    pub possible_slots:u16,
    pub unobserved_slots:u16,
    pub epochs_with_observations:u16,
    /// This is the current record's fencing value, which need not be an
    /// issued claim (e.g. cancellation/reclaim advanced the fence).
    pub at_fence:AttemptHistoryBand,
    pub before_fence:AttemptHistoryBand,
    /// A recorded terminal attempt in the exact current fence agrees (or
    /// disagrees) with the actual job completion. None means unavailable;
    /// never imply that a cancelled job's earlier attempt already stopped.
    /// This is a local consistency relation, not authenticated runner proof.
    pub terminal_record_agrees:Option<bool>,
}
pub struct JobHistoryObservation {
    source_commitment:ContentDigest,
    features:JobHistoryFeatures,
}
impl JobHistoryObservation {
    /// Local host-only commitment to exact row and selected slot readback.
    pub fn source_commitment(&self)->ContentDigest { self.source_commitment }
    pub fn features(&self)->&JobHistoryFeatures { &self.features }
}
fn state_index(state:LifecycleState)->usize {
    match state {
        LifecycleState::Created=>0,LifecycleState::Queued=>1,LifecycleState::Claimed=>2,
        LifecycleState::Starting=>3,LifecycleState::Running=>4,LifecycleState::Succeeded=>5,
        LifecycleState::Failed=>6,LifecycleState::Cancelled=>7,LifecycleState::TimedOut=>8,LifecycleState::Lost=>9,
    }
}
fn event_index(event:LifecycleEvent)->usize {
    match event {
        LifecycleEvent::Enqueue=>0,LifecycleEvent::Claim=>1,LifecycleEvent::Release=>2,
        LifecycleEvent::Start=>3,LifecycleEvent::Spawned=>4,LifecycleEvent::Succeed=>5,
        LifecycleEvent::Fail=>6,LifecycleEvent::Cancel=>7,LifecycleEvent::TimeOut=>8,
        LifecycleEvent::LoseLease=>9,LifecycleEvent::Retry=>10,
    }
}
fn job_state(state:JobState)->u8 {
    match state { JobState::Pending=>0,JobState::Ready=>1,JobState::Running=>2,
        JobState::Completed=>3,JobState::Blocked=>4,JobState::Failed=>5,JobState::Cancelled=>6 }
}
fn disposition(disposition:JobDisposition)->u8 {
    match disposition { JobDisposition::Active=>0,JobDisposition::Succeeded=>1,JobDisposition::Failed=>2,
        JobDisposition::TimedOut=>3,JobDisposition::Cancelled=>4,JobDisposition::Blocked=>5 }
}
fn bump(count:&mut u16)->R<()> { *count=count.checked_add(1).ok_or(E::Budget)?;Ok(()) }

fn validate_chain(record:&AttemptRecord<serde_json::Value>,number:u32,
    preceding:Option<LifecycleState>,cap:u8)->R<()> {
    if record.transitions.is_empty() { return Err(E::Inconsistent); }
    if record.transitions.len()>usize::from(cap) { return Err(E::Budget); }
    let mut index=0;
    let mut state=LifecycleState::Queued;
    if number>1 {
        let previous=preceding.ok_or(E::Inconsistent)?;
        let retry=record.transitions[0];
        if retry.event()!=LifecycleEvent::Retry || retry.source_state()!=previous
            || retry.target_state()!=LifecycleState::Queued || !previous.is_retryable() {
            return Err(E::Inconsistent);
        }
        index=1;
    }
    let claim=record.transitions.get(index).ok_or(E::Inconsistent)?;
    if claim.source_state()!=state || claim.event()!=LifecycleEvent::Claim { return Err(E::Inconsistent); }
    for (offset,transition) in record.transitions[index..].iter().enumerate() {
        if transition.source_state()!=state
            || (offset>0 && matches!(transition.event(),LifecycleEvent::Claim|LifecycleEvent::Retry|LifecycleEvent::Enqueue)) {
            return Err(E::Inconsistent);
        }
        state=transition.target_state();
    }
    // Individual transition deserialization verifies the table; this
    // verifies ordering, same-record continuity and the final state.
    if state!=record.state { return Err(E::Inconsistent); }
    Ok(())
}
fn account(record:&AttemptRecord<serde_json::Value>,band:&mut AttemptHistoryBand)->R<()> {
    bump(&mut band.observed)?;
    bump(&mut band.recorded_states[state_index(record.state)])?;
    for transition in &record.transitions { bump(&mut band.recorded_events[event_index(transition.event())])?; }
    let exit=match record.exit {
        None=>0,Some(ExitOutcome::Exited(0))=>1,Some(ExitOutcome::Exited(_))=>2,
        Some(ExitOutcome::Signaled{..})=>3,Some(ExitOutcome::Unknown)=>4,
    };
    bump(&mut band.exit_observations[exit])?;
    let cancel=match &record.cancellation {
        None=>0,Some(CancellationCause::User)=>1,Some(CancellationCause::Deadline)=>2,
        Some(CancellationCause::Budget)=>3,Some(CancellationCause::LeaseLost)=>4,
        Some(CancellationCause::Shutdown)=>5,Some(CancellationCause::Policy(_))=>6,
    };
    bump(&mut band.cancellation_observations[cancel])?;
    if record.transitions.iter().any(|t|t.event()==LifecycleEvent::Spawned) { bump(&mut band.spawn_recorded)?; }
    if record.started_at.is_some() { bump(&mut band.start_timestamp_present)?; }
    if record.sandbox.is_some() { bump(&mut band.sandbox_report_present)?; }
    if record.recovered { bump(&mut band.recovery_recorded)?; }
    Ok(())
}

fn project(expected:&StoredJob,scope:&JobScope,limits:JobHistoryLimits,
    source:&AttemptSidecars<'_>,live:&mut dyn FnMut()->bool)->R<JobHistoryObservation> {
    let completion=expected.completion.as_ref().map(|row|row.outcome.disposition());
    let disagrees=completion.is_some_and(|disposition|match disposition {
        JobDisposition::Succeeded=>expected.job.state!=JobState::Completed,
        JobDisposition::Failed|JobDisposition::TimedOut=>expected.job.state!=JobState::Failed,
        JobDisposition::Cancelled=>expected.job.state!=JobState::Cancelled,
        JobDisposition::Blocked=>expected.job.state!=JobState::Blocked,
        JobDisposition::Active=>true,
    });
    let mut features=JobHistoryFeatures {
        governance_state:job_state(expected.job.state),recorded_completion:completion.map(disposition),
        completion_state_disagrees:disagrees,lease_present:expected.lease.is_some(),
        recorded_failed_attempts:expected.job.attempts,attempt_directory_present:source.directory_present(),
        possible_slots:0,unobserved_slots:0,epochs_with_observations:0,
        at_fence:AttemptHistoryBand::default(),before_fence:AttemptHistoryBand::default(),
        terminal_record_agrees:None,
    };
    let mut commitments=Vec::new();
    let mut epoch=0_u64;
    let mut preceding=None;
    let mut epoch_seen=false;
    let mut last_fence_attempt=None;
    for slot in source.slots() {
        if !live() { return Err(E::Denied); }
        bump(&mut features.possible_slots)?;
        if epoch!=slot.epoch { epoch=slot.epoch;preceding=None;epoch_seen=false; }
        let Some(bytes)=slot.bytes else {
            bump(&mut features.unobserved_slots)?;
            preceding=None;
            commitments.push((slot.epoch,slot.number,None));
            continue;
        };
        let attempt=retry_attempt_id(&expected.job.id,slot.epoch,slot.number).map_err(|_|E::Inconsistent)?;
        let record=AttemptRecord::<serde_json::Value>::from_bytes(attempt.as_str(),bytes).map_err(|_|E::Inconsistent)?;
        if record.job_id!=expected.job.id || record.epoch!=slot.epoch || record.python_commitment.is_some()
            || (expected.lease.as_ref().is_some_and(|lease|lease.epoch==slot.epoch
                && lease.holder!=record.runner_id.as_str())) {
            return Err(E::Inconsistent);
        }
        validate_chain(&record,slot.number,preceding,limits.max_transitions_per_attempt)?;
        preceding=Some(record.state);
        if !epoch_seen { bump(&mut features.epochs_with_observations)?;epoch_seen=true; }
        let band=if slot.epoch==expected.lease_epoch {&mut features.at_fence} else {&mut features.before_fence};
        account(&record,band)?;
        commitments.push((slot.epoch,slot.number,Some(ContentDigest::of(bytes))));
        if slot.epoch==expected.lease_epoch { last_fence_attempt=Some(record); }
    }
    if expected.completion.is_some() && let Some(record)=last_fence_attempt {
        if record.is_terminal() {
            // The existing coordinator comparison verifies consistency with
            // the stored outcome. The runner is the recorded runner; there
            // is no independent historical runner identity attestation.
            features.terminal_record_agrees=Some(record.matches_completion(expected,scope,&record.runner_id,&record.attempt_id));
        }
    }
    if !live() { return Err(E::Denied); }
    let commitment=ContentDigest::of_domain_stream("harw.job.attempt-history/v1",|writer|
        serde_json::to_writer(writer,&(expected,source.custody(),source.directory_present(),commitments))).map_err(|_|E::Inconsistent)?;
    Ok(JobHistoryObservation {source_commitment:commitment,features})
}

/// Explicit optional local owner. Neither a job id nor its history is a
/// grant to execute, resume, infer process liveness, observe other scopes,
/// or export information. Redacted, released-source, personal and reviewed
/// non-process inputs are not reinterpreted as ordinary process envelopes.
pub fn observe_job_history(store:&FsJobRecordStore,expected:&StoredJob,scope:&JobScope,
    limits:JobHistoryLimits,mut live:impl FnMut()->bool)->R<JobHistoryObservation> {
    if !limits.valid() || &expected.scope!=scope || !live()
        || !matches!(scope.submitter(),harw_types::ApprovalActor::Operator{..}) {
        return Err(E::Denied);
    }
    // Only the actual direct, durable typed process envelope. Metadata-only
    // or other admission formats retain their original privacy boundary.
    if !matches!(&expected.job.kind,harw_job_core::JobKind::Custom(name) if name=="process")
        || serde_json::from_value::<JobSpecEnvelope>(expected.input.clone()).ok()
            .and_then(|envelope|envelope.into_spec().ok()).is_none() {
        return Err(E::Denied);
    }
    if (expected.job.state==JobState::Running)!=expected.lease.is_some()
        || expected.lease.as_ref().is_some_and(|lease|lease.work_id!=expected.job.id
            || lease.epoch!=expected.lease_epoch || lease.epoch==0) {
        return Err(E::Inconsistent);
    }
    store.observe_local_process_attempts(expected,scope,limits.source,live,
        |source,gate|project(expected,scope,limits,source,gate))
}

/// The process coordinator's actual store and configured scope are the
/// source authority boundary; do not reopen by path or accept a caller's
/// substitute store. The external gate must be the independently installed
/// observation policy/reservation, never a model argument. It must not
/// re-enter the job's physical record lock.
impl<Backend:super::Executor> super::Coordinator<FsJobRecordStore,Backend> {
    pub fn observe_local_job_history(&self,expected:&StoredJob,limits:JobHistoryLimits,
        mut live:impl FnMut()->bool)->R<JobHistoryObservation> {
        let config=self.config();
        if !limits.valid() || expected.scope!=config.scope || !live() {
            return Err(E::Denied);
        }
        let current_lease=|| {
            let now=jiff::Timestamp::now();
            expected.lease.as_ref().is_none_or(|lease|
                lease.holder==config.runner_id.as_str()
                && lease.acquired_at<=now && lease.heartbeat_at<=now && now<lease.expires_at)
        };
        if !current_lease() {return Err(E::Stale);}
        // Exact record and attempt-sidecar readback are enforced under the
        // physical store lock; the callback checks the original policy and
        // the pinned lease wall window without locking the record again.
        let observation=observe_job_history(self.store(),expected,&config.scope,limits,
            ||live() && current_lease())?;
        if !live() || !current_lease() {return Err(E::Stale);}
        Ok(observation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{CoordinatorStore,attempt_id_for};
    use harw_job_core::{Budget,Job,JobCancellation,JobKind,JobOutcome,JobSpec,JobSpecEnvelope,LifecycleTransition,RetryPolicy,RunnerId};
    use harw_job_store::{ClaimTerms,JobRecordStore,JobTransition};
    use harw_types::{ApprovalActor,TenantId,WorkspaceId,WorkId};
    use jiff::{SignedDuration,Timestamp};

    const LIMITS:JobHistoryLimits=JobHistoryLimits {
        source:AttemptHistoryLimits {max_slots:16,max_record_bytes:65536,max_attempt_bytes:65536,max_total_bytes:1048576},
        max_transitions_per_attempt:16,
    };
    fn scope()->JobScope {
        JobScope::new(TenantId::from_str("fixture"),WorkspaceId::from_str("fixture"),
            ApprovalActor::Operator {id:"fixture".into()})
    }
    fn create(store:&FsJobRecordStore,now:Timestamp)->Result<StoredJob,Box<dyn std::error::Error>> {
        let retry=RetryPolicy::try_new(2,SignedDuration::from_secs(1),2.0,SignedDuration::from_secs(5))?;
        let mut job=Job::new(WorkId::new(),JobKind::Custom("process".into()),Budget::unbounded(),retry,now);
        job.mark_ready(now)?;
        let spec=JobSpec::command("/bin/true").build()?;
        let row=StoredJob {job,scope:scope(),input:serde_json::to_value(JobSpecEnvelope::new(spec)?)?,
            submitted_at:now,not_before:now,lease:None,lease_epoch:0,completion:None,cancellation:None,
            revision:0,trace:None};
        Ok(store.create_job(row)?)
    }
    fn observe(store:&FsJobRecordStore,row:&StoredJob)->R<JobHistoryObservation> {
        observe_job_history(store,row,&row.scope,LIMITS,||true)
    }

    #[test]
    fn actual_store_retry_same_fence_and_completion_are_distinct()->Result<(),Box<dyn std::error::Error>> {
        let temp=tempfile::tempdir()?;
        let store=FsJobRecordStore::create_ambient(temp.path())?;
        let now=Timestamp::now();
        let initial=create(&store,now)?;
        let absent=observe(&store,&initial).map_err(|why|format!("{why:?}"))?;
        assert_eq!(absent.features().possible_slots,0);
        assert!(!absent.features().attempt_directory_present);
        let runner=RunnerId::new("runner-fixture")?;
        let claim=store.claim_job(&initial.job.id,&runner,ClaimTerms {now,lease_ttl:SignedDuration::from_secs(60)})?;
        let row=store.load(&initial.job.id)?;
        let missing=observe(&store,&row).map_err(|why|format!("{why:?}"))?;
        assert_eq!(missing.features().unobserved_slots,2);
        let one=attempt_id_for(&row.job.id,claim.lease.epoch)?;
        let mut failed=AttemptRecord::<String>::claimed(row.job.id.clone(),one.clone(),runner.clone(),claim.lease.epoch,now)?;
        failed.apply(LifecycleEvent::Start,now)?;
        failed.started_at=Some(now);
        failed.apply(LifecycleEvent::Spawned,now)?;
        failed.exit=Some(ExitOutcome::Exited(7));
        failed.apply(LifecycleEvent::Fail,now)?;
        store.write_attempt(one.as_str(),&failed.to_bytes()?)?;
        let two=retry_attempt_id(&row.job.id,claim.lease.epoch,2)?;
        let mut succeeded=AttemptRecord::<String>::claimed(row.job.id.clone(),two.clone(),runner,claim.lease.epoch,now)?;
        // Same contract as the real coordinator's next_attempt.
        succeeded.transitions.insert(0,LifecycleTransition::apply(LifecycleState::Failed,LifecycleEvent::Retry)?);
        succeeded.apply(LifecycleEvent::Start,now)?;
        succeeded.started_at=Some(now);
        succeeded.apply(LifecycleEvent::Spawned,now)?;
        succeeded.exit=Some(ExitOutcome::Exited(0));
        succeeded.apply(LifecycleEvent::Succeed,now)?;
        store.write_attempt(two.as_str(),&succeeded.to_bytes()?)?;
        let active=observe(&store,&row).map_err(|why|format!("{why:?}"))?;
        assert_eq!(active.features().at_fence.observed,2);
        assert_eq!(active.features().at_fence.recorded_events[event_index(LifecycleEvent::Retry)],1);
        assert_eq!(active.features().at_fence.exit_observations,[0,1,1,0,0]);
        assert_eq!(active.features().terminal_record_agrees,None);
        assert_eq!(active.features().recorded_failed_attempts,row.job.attempts);
        let complete=store.transition(&claim,JobTransition::Complete {completed_at:now,
            outcome:JobOutcome::Succeeded {result:serde_json::json!({"attempt_id":two.to_string(),
                "exit":"exited with status 0"})}})?;
        assert_eq!(observe(&store,&row).err(),Some(E::Stale));
        let done=observe(&store,&complete).map_err(|why|format!("{why:?}"))?;
        assert_eq!(done.features().recorded_completion,Some(1));
        assert_eq!(done.features().terminal_record_agrees,Some(true));
        assert_eq!(done.features().before_fence.observed,0);
        assert!(!done.features().lease_present);
        assert_ne!(done.source_commitment(),active.source_commitment());
        let alien=JobScope::new(TenantId::from_str("other"),WorkspaceId::from_str("fixture"),
            ApprovalActor::Operator {id:"fixture".into()});
        assert_eq!(observe_job_history(&store,&complete,&alien,LIMITS,||true).err(),Some(E::Denied));

        // Segment-wise valid records must also form one continuous chain.
        succeeded.transitions.insert(0,LifecycleTransition::apply(LifecycleState::Queued,LifecycleEvent::Claim)?);
        store.write_attempt(two.as_str(),&succeeded.to_bytes()?)?;
        assert_eq!(observe(&store,&complete).err(),Some(E::Inconsistent));
        Ok(())
    }

    #[test]
    fn cancellation_fence_is_not_a_synthetic_attempt_or_stop_receipt()->Result<(),Box<dyn std::error::Error>> {
        let temp=tempfile::tempdir()?;
        let store=FsJobRecordStore::create_ambient(temp.path())?;
        let now=Timestamp::now();
        let initial=create(&store,now)?;
        let runner=RunnerId::new("runner-fixture")?;
        let claim=store.claim_job(&initial.job.id,&runner,ClaimTerms {now,lease_ttl:SignedDuration::from_secs(60)})?;
        let id=attempt_id_for(&initial.job.id,claim.lease.epoch)?;
        let mut record=AttemptRecord::<String>::claimed(initial.job.id.clone(),id.clone(),runner,claim.lease.epoch,now)?;
        record.apply(LifecycleEvent::Start,now)?;
        record.started_at=Some(now);
        record.apply(LifecycleEvent::Spawned,now)?;
        store.write_attempt(id.as_str(),&record.to_bytes()?)?;
        store.cancel_job(&initial.job.id,JobCancellation {cancelled_at:now,
            cancelled_by:initial.scope.submitter().clone(),reason:"synthetic cancellation".into()})?;
        let row=store.load(&initial.job.id)?;
        let observed=observe(&store,&row).map_err(|why|format!("{why:?}"))?;
        assert_eq!(observed.features().before_fence.recorded_states[state_index(LifecycleState::Running)],1);
        assert_eq!(observed.features().at_fence.observed,0);
        assert_eq!(observed.features().recorded_completion,Some(4));
        assert_eq!(observed.features().terminal_record_agrees,None);
        assert!(observed.features().unobserved_slots>0);

        // A competing legitimate sidecar writer is not serialized by the
        // job lock. Exact readback must veto a stale projection.
        let result=store.observe_local_process_attempts(&row,&row.scope,LIMITS.source,||true,
            |_,_| {
                record.apply(LifecycleEvent::LoseLease,now).map_err(|_|E::Inconsistent)?;
                store.write_attempt(id.as_str(),&record.to_bytes().map_err(|_|E::Inconsistent)?)
                    .map_err(|_|E::Unavailable)?;
                Ok(())
            });
        assert_eq!(result,Err(E::Stale));
        assert_eq!(observe_job_history(&store,&row,&row.scope,LIMITS,||false).err(),Some(E::Denied));
        Ok(())
    }
}
