//! Optional, explicit owner for the process-history source. The policy
//! belongs to the actual Coordinator and all its clones, not to an arbitrary
//! store path, runner name, agent request or model. No model dependency.
use super::{Coordinator,CoordinatorStore,Executor,JobScope,JobState,StoredJob};
use crate::coordinator::attempt_history::{JobHistoryLimits,JobHistoryObservation};
use harw_job_store::{FsJobRecordStore,attempt_observation::AttemptObservationRefusal as E};
use harw_types::{ApprovalActor,ContentDigest};
use std::{collections::BTreeMap,sync::{Arc,Mutex,atomic::{AtomicBool,Ordering}},time::{Duration,Instant}};
use tokio::sync::{OwnedSemaphorePermit,Semaphore,watch};

type R<T>=Result<T,E>;
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct JobHistoryProductPin {
    pub owner:ContentDigest,
    pub partition:ContentDigest,
    pub release:ContentDigest,
}
impl JobHistoryProductPin {
    fn valid(self)->bool {
        [self.owner,self.partition,self.release].into_iter().all(|d|d.as_bytes()!=&[0;32])
    }
}
/// Reviewed and runtime resource ceilings. Runtime may only narrow.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct JobHistoryBudget {
    slots:u16,wall:Duration,limits:JobHistoryLimits,
}
impl JobHistoryBudget {
    pub fn new(slots:u16,max_millis:u32,limits:JobHistoryLimits)->Option<Self> {
        let wall=Duration::from_millis(u64::from(max_millis));
        ((1..=256).contains(&slots) && !wall.is_zero()
            && Instant::now().checked_add(wall).is_some() && limits.valid())
            .then_some(Self {slots,wall,limits})
    }
    pub fn within(self,reviewed:Self)->bool {
        let (a,b)=(self.limits.source,reviewed.limits.source);
        self.slots<=reviewed.slots && self.wall<=reviewed.wall
            && a.max_slots<=b.max_slots && a.max_record_bytes<=b.max_record_bytes
            && a.max_attempt_bytes<=b.max_attempt_bytes && a.max_total_bytes<=b.max_total_bytes
            && self.limits.max_transitions_per_attempt<=reviewed.limits.max_transitions_per_attempt
    }
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum JobHistoryMode {Running,Terminal,Both}
impl JobHistoryMode {
    fn permits(self,state:JobState)->bool {
        match state {
            JobState::Running=>matches!(self,Self::Running|Self::Both),
            JobState::Completed|JobState::Failed|JobState::Cancelled=>matches!(self,Self::Terminal|Self::Both),
            _=>false,
        }
    }
}
pub(super) struct Policy {
    scope:JobScope,pin:JobHistoryProductPin,budget:JobHistoryBudget,mode:JobHistoryMode,
    revoked:AtomicBool,slots:Arc<Semaphore>,
    spent:Mutex<BTreeMap<String,u64>>,max_seen:usize,
}
/// Non-cloneable custody. Holds one physical resource slot until the caller
/// finishes both observations and model cleanup. No job authority is exposed.
pub struct JobHistoryReservation {
    _permit:OwnedSemaphorePermit,
    policy:Arc<Policy>,
    expected:StoredJob,
    active:Option<Arc<watch::Sender<bool>>>,
    deadline:Instant,
    reads:u8,
    spent:bool,
    first_verified:bool,
}
impl JobHistoryReservation {
    pub fn deadline(&self)->Instant {self.deadline}
    /// Monotonic, cooperative model abort. No source bytes or claim
    /// credentials are captured; exact registry/readback are checked again
    /// by the actual Coordinator outside inference.
    pub fn abort_probe(&self)->impl Fn()->bool+Send+Sync+'static {
        let policy=Arc::clone(&self.policy);
        let deadline=self.deadline;
        let expires=self.expected.lease.as_ref().map(|lease|lease.expires_at);
        let active=self.active.clone();
        move || policy.revoked.load(Ordering::Acquire) || Instant::now()>=deadline
            || expires.is_some_and(|at|jiff::Timestamp::now()>=at)
            || active.as_ref().is_some_and(|sender|*sender.borrow())
    }
}
impl<Backend:Executor> Coordinator<FsJobRecordStore,Backend> {
    /// Explicit install by the authorized local host. The original source
    /// scope and product release cannot be replaced on this Coordinator,
    /// even after revocation. No default installs it.
    pub fn install_local_job_history(&self,scope:JobScope,pin:JobHistoryProductPin,
        budget:JobHistoryBudget,mode:JobHistoryMode)->R<()> {
        if scope!=self.config().scope || !pin.valid()
            || !matches!(scope.submitter(),ApprovalActor::Operator{..}) {
            return Err(E::Denied);
        }
        let policy=Policy {scope,pin,budget,mode,revoked:AtomicBool::new(false),
            slots:Arc::new(Semaphore::new(usize::from(budget.slots))),
            spent:Mutex::new(BTreeMap::new()),max_seen:self.config().namespace_capacity.get().min(4096)};
        self.inner.history.set(Arc::new(policy)).map_err(|_|E::Busy)
    }

    /// Does not release slots held by real operations or admit a replacement.
    pub fn revoke_local_job_history(&self)->bool {
        self.inner.history.get().is_some_and(|p|!p.revoked.swap(true,Ordering::AcqRel))
    }

    /// Independently reviewed product must match the installed policy. The
    /// caller still supplies a live authorization and original exact record.
    /// No history source is read before a physical permit is acquired.
    pub fn reserve_local_job_history(&self,pin:JobHistoryProductPin,reviewed:JobHistoryBudget,
        expected:&StoredJob,mut live:impl FnMut()->bool)->R<JobHistoryReservation> {
        let policy=self.inner.history.get().ok_or(E::Denied)?;
        if policy.revoked.load(Ordering::Acquire) || pin!=policy.pin || !policy.budget.within(reviewed)
            || expected.scope!=policy.scope || !policy.mode.permits(expected.job.state)
            || !matches!(&expected.job.kind,harw_job_core::JobKind::Custom(name) if name=="process")
            || policy.budget.limits.source.max_total_bytes<2 || !live() {
            return Err(E::Denied);
        }
        {
            let spent=policy.spent.try_lock().map_err(|_|E::Busy)?;
            if spent.get(expected.job.id.as_str()).is_some_and(|r|*r>=expected.revision) {
                return Err(E::Denied);
            }
        }
        let mut deadline=Instant::now().checked_add(policy.budget.wall).ok_or(E::Budget)?;
        if let Some(lease)=&expected.lease {
            let wall_start=Instant::now();
            let now=jiff::Timestamp::now();
            let remaining=Duration::try_from(lease.expires_at.duration_since(now)).map_err(|_|E::Stale)?;
            if remaining.is_zero() {return Err(E::Stale);}
            deadline=deadline.min(wall_start.checked_add(remaining).ok_or(E::Stale)?);
        }
        let permit=Arc::clone(&policy.slots).try_acquire_owned().map_err(|_|E::Busy)?;
        let active={
            let active=self.inner.active.try_lock().map_err(|_|E::Busy)?;
            active.get(expected.job.id.as_str()).cloned()
        };
        let held=JobHistoryReservation {_permit:permit,policy:Arc::clone(policy),
            expected:expected.clone(),active,deadline,reads:0,spent:false,first_verified:false};
        if !self.local_job_history_current(&held) || !live()
            || self.store().load_job(&expected.job.id).ok().as_ref()!=Some(expected)
            || !self.local_job_history_current(&held) || !live() {return Err(E::Stale);}
        Ok(held)
    }

    /// Cheap fence suitable for callbacks while the job record lock is held.
    /// It does NOT prove the source row is current; the descriptor-bound
    /// projection independently checks the exact row before/after each read.
    pub fn local_job_history_current(&self,held:&JobHistoryReservation)->bool {
        let Some(policy)=self.inner.history.get() else {return false;};
        if !Arc::ptr_eq(policy,&held.policy) || policy.revoked.load(Ordering::Acquire)
            || Instant::now()>=held.deadline || held.expected.scope!=self.config().scope {
            return false;
        }
        let Ok(active)=self.inner.active.try_lock() else {return false;};
        let running=active.get(held.expected.job.id.as_str());
        if held.expected.job.state==JobState::Running {
            let Some(lease)=&held.expected.lease else {return false;};
            let now=jiff::Timestamp::now();
            lease.holder==self.config().runner_id.as_str()
                && lease.acquired_at<=now && lease.heartbeat_at<=now && now<lease.expires_at
                && held.active.as_ref().zip(running).is_some_and(|(a,b)|Arc::ptr_eq(a,b)&&!*a.borrow())
        } else {
            // Terminal observation begins only after this coordinator's
            // active registration is gone. That is not proof of OS death.
            held.active.is_none() && running.is_none() && held.expected.lease.is_none()
        }
    }

    /// One local encoding attempt per observed job revision and installed
    /// release. A failed model load does not refund it. The bounded registry
    /// never evicts an entry and thereby silently enables duplicate work.
    pub fn take_local_job_history_encoding(&self,held:&mut JobHistoryReservation)->R<()> {
        if held.spent || !held.first_verified || held.reads!=1 || !self.local_job_history_current(held) {
            return Err(E::Denied);
        }
        let mut spent=held.policy.spent.try_lock().map_err(|_|E::Busy)?;
        let key=held.expected.job.id.as_str();
        let revision=held.expected.revision;
        if spent.get(key).is_some_and(|previous|*previous>=revision) {
            return Err(E::Denied);
        }
        if !spent.contains_key(key) && spent.len()>=held.policy.max_seen {return Err(E::Budget);}
        if !self.local_job_history_current(held) {return Err(E::Stale);}
        spent.insert(key.to_owned(),revision);
        drop(spent);
        held.spent=true;
        Ok(())
    }

    /// Two bounded reads at most, sharing one byte/deadline budget. A
    /// failed read consumes its pass. The result remains local observation
    /// only, never permission or a completion decision.
    pub fn observe_reserved_job_history(&self,held:&mut JobHistoryReservation,mut live:impl FnMut()->bool)
        ->R<JobHistoryObservation> {
        if held.reads>=2 || (held.reads==1&&!held.spent) || !live() || !self.local_job_history_current(held) {
            return Err(E::Denied);
        }
        held.reads+=1;
        let mut limits=held.policy.budget.limits;
        limits.source.max_total_bytes/=2;
        let result=self.observe_local_job_history(&held.expected,limits,
            ||live() && self.local_job_history_current(held))?;
        if !live() || !self.local_job_history_current(held) {return Err(E::Stale);}
        if held.reads==1 {held.first_verified=true;}
        Ok(result)
    }
}
