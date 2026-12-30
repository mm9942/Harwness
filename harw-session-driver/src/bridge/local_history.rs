//! Optional explicit resource owners for two distinct hosted history
//! encoders. A permit is neither source access nor model authorization.
use super::{CoreTurnDriver,ReservationRefusal};
use harw_core::session::{AgentSession,TurnHandle};
use harw_core::turn_loop::work_turn::WorkTurn;
use harw_types::hosted_work_review::HostedReview;
use std::{sync::Arc,time::{Duration,Instant}};
use tokio::sync::{OwnedSemaphorePermit,Semaphore};

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
struct Budget {
    slots:u16,wall:Duration,max_events:u16,max_entries:u16,max_bytes:u32,
}
impl Budget {
    fn new(slots:u16,max_millis:u32,max_events:u16,max_entries:u16,max_bytes:u32)->Option<Self> {
        let wall=Duration::from_millis(u64::from(max_millis));
        ((1..=256).contains(&slots) && !wall.is_zero() && Instant::now().checked_add(wall).is_some()
            && (1..=512).contains(&max_events) && (1..=2048).contains(&max_entries)
            && (1..=67_108_864).contains(&max_bytes))
            .then_some(Self {slots,wall,max_events,max_entries,max_bytes})
    }
    fn within(self,reviewed:Self)->bool {
        self.slots<=reviewed.slots && self.wall<=reviewed.wall
            && self.max_events<=reviewed.max_events && self.max_entries<=reviewed.max_entries
            && self.max_bytes<=reviewed.max_bytes
    }
}
/// Reviewed Goal ceilings, not a Plan budget.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct GoalHistoryBudget(Budget);
impl GoalHistoryBudget {
    pub fn new(slots:u16,max_millis:u32,max_events:u16,max_entries:u16,max_bytes:u32)->Option<Self> {
        Budget::new(slots,max_millis,max_events,max_entries,max_bytes).map(Self)
    }
}
/// Reviewed Plan ceilings, not a Goal budget.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct PlanHistoryBudget(Budget);
impl PlanHistoryBudget {
    pub fn new(slots:u16,max_millis:u32,max_events:u16,max_entries:u16,max_bytes:u32)->Option<Self> {
        Budget::new(slots,max_millis,max_events,max_entries,max_bytes).map(Self)
    }
}
pub(super) struct Pool {
    slots:Arc<Semaphore>,
    budget:Budget,
}
impl Pool {
    fn new(budget:Budget)->Self {
        Self {slots:Arc::new(Semaphore::new(usize::from(budget.slots))),budget}
    }
    fn hold(&self,reviewed:Budget,remaining:Duration)->Result<Reservation,ReservationRefusal> {
        if !self.budget.within(reviewed) {return Err(ReservationRefusal::Disabled);}
        let allowed=self.budget.wall.min(remaining);
        if allowed.is_zero() {return Err(ReservationRefusal::Stale);}
        let deadline=Instant::now().checked_add(allowed).ok_or(ReservationRefusal::Stale)?;
        let permit=Arc::clone(&self.slots).try_acquire_owned().map_err(|_|ReservationRefusal::Busy)?;
        Ok(Reservation {_permit:permit,deadline,budget:self.budget})
    }
}
struct Reservation {
    _permit:OwnedSemaphorePermit,deadline:Instant,budget:Budget,
}
// Non-cloneable and distinct even though both stores use the same integer
// limits. An expired holder retains its physical slot until actual cleanup.
pub struct GoalHistoryReservation(Reservation);
impl GoalHistoryReservation {
    pub fn deadline(&self)->Instant {self.0.deadline}
    pub fn source_limits(&self)->(u16,u16,u32) {
        (self.0.budget.max_events,self.0.budget.max_entries,self.0.budget.max_bytes)
    }
}
pub struct PlanHistoryReservation(Reservation);
impl PlanHistoryReservation {
    pub fn deadline(&self)->Instant {self.0.deadline}
    pub fn source_limits(&self)->(u16,u16,u32) {
        (self.0.budget.max_events,self.0.budget.max_entries,self.0.budget.max_bytes)
    }
}
type GrantCheck=fn(&HostedReview,&[u8;32],&[u8;32],&[u8;32],u64)->bool;
impl CoreTurnDriver {
    /// Explicit install by the host, never from model arguments.
    #[must_use]
    pub fn with_goal_history_budget(mut self,budget:GoalHistoryBudget)->Self {
        self.goal_history=Some(Pool::new(budget.0));self
    }
    #[must_use]
    pub fn with_plan_history_budget(mut self,budget:PlanHistoryBudget)->Self {
        self.plan_history=Some(Pool::new(budget.0));self
    }
    pub fn reserve_goal_history(&self,session:&AgentSession,handle:&TurnHandle,
        expected:&Arc<WorkTurn>,asset:&[u8;32],release:&[u8;32],partition:&[u8;32],
        revision:u64,reviewed:GoalHistoryBudget)->Result<GoalHistoryReservation,ReservationRefusal> {
        self.reserve_local_history(self.goal_history.as_ref(),session,handle,expected,asset,release,
            partition,revision,reviewed.0,HostedReview::permits_goal_history).map(GoalHistoryReservation)
    }
    pub fn reserve_plan_history(&self,session:&AgentSession,handle:&TurnHandle,
        expected:&Arc<WorkTurn>,asset:&[u8;32],release:&[u8;32],partition:&[u8;32],
        revision:u64,reviewed:PlanHistoryBudget)->Result<PlanHistoryReservation,ReservationRefusal> {
        self.reserve_local_history(self.plan_history.as_ref(),session,handle,expected,asset,release,
            partition,revision,reviewed.0,HostedReview::permits_plan_history).map(PlanHistoryReservation)
    }
    // Private common mechanics, not a generic grant that the caller can
    // select. Public entrypoints have their own budget, pool and predicate.
    fn reserve_local_history(&self,pool:Option<&Pool>,session:&AgentSession,handle:&TurnHandle,
        expected:&Arc<WorkTurn>,asset:&[u8;32],release:&[u8;32],partition:&[u8;32],
        revision:u64,reviewed:Budget,permits:GrantCheck)->Result<Reservation,ReservationRefusal> {
        let pool=pool.ok_or(ReservationRefusal::Disabled)?;
        let read=|| {
            let start=Instant::now();
            let control=self.controls.try_lock().ok()?.get(session.id())?.control.clone();
            let current=control.current_work(session,handle)?;
            if !Arc::ptr_eq(expected,&current) {return None;}
            let grant:HostedReview=serde_json::from_value(current.operator_review()?.clone()).ok()?;
            if !permits(&grant,asset,release,partition,revision) {return None;}
            Some((start,control.native_work_remaining_wall()?))
        };
        let (start,remaining)=read().ok_or(ReservationRefusal::Stale)?;
        let mut reservation=pool.hold(reviewed,remaining)?;
        reservation.deadline=reservation.deadline.min(start.checked_add(remaining).unwrap_or(reservation.deadline));
        let (start,remaining)=read().ok_or(ReservationRefusal::Stale)?;
        reservation.deadline=reservation.deadline.min(start.checked_add(remaining).unwrap_or(reservation.deadline));
        if Instant::now()>=reservation.deadline {return Err(ReservationRefusal::Stale);}
        Ok(reservation)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn history_pools_are_independent_and_all_resource_dimensions_only_narrow() {
        let reviewed=Budget::new(1,1000,64,128,65536).unwrap();
        let goal=Pool::new(reviewed);
        let plan=Pool::new(reviewed);
        let mut held=goal.hold(reviewed,Duration::from_millis(100)).unwrap();
        held.deadline=Instant::now();
        assert!(matches!(goal.hold(reviewed,Duration::from_secs(1)),Err(ReservationRefusal::Busy)));
        assert!(plan.hold(reviewed,Duration::from_secs(1)).is_ok());
        drop(held);
        assert!(goal.hold(reviewed,Duration::from_secs(1)).is_ok());
        for narrow in [Budget {slots:1,wall:Duration::from_millis(999),..reviewed},
            Budget {max_events:63,..reviewed},Budget {max_entries:127,..reviewed},Budget {max_bytes:65535,..reviewed}] {
            assert!(matches!(goal.hold(narrow,Duration::from_secs(1)),Err(ReservationRefusal::Disabled)));
            assert!(Pool::new(narrow).hold(reviewed,Duration::from_secs(1)).is_ok());
        }
        assert!(matches!(Pool::new(Budget {slots:2,..reviewed}).hold(reviewed,Duration::from_secs(1)),Err(ReservationRefusal::Disabled)));
        assert!(GoalHistoryBudget::new(1,1,0,1,1).is_none());
        assert!(PlanHistoryBudget::new(1,1,1,1,67_108_865).is_none());
    }
}
