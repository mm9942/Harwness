//! Optional explicit local CPU resource budget for this hosted purpose.
//! The pool belongs to the actual CoreTurnDriver, not a model or request;
//! acquiring a permit never authorizes a claim, evidence read or inference.
use super::CoreTurnDriver;
use harw_core::session::{AgentSession, TurnHandle};
use harw_core::turn_loop::work_turn::WorkTurn;
use harw_types::hosted_work_review::HostedReview;
use std::{num::NonZeroUsize, sync::Arc, time::{Duration, Instant}};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct CommandEvidenceBudget {
    slots:NonZeroUsize,
    wall:Duration,
}
impl CommandEvidenceBudget {
    /// Explicit local runtime choice. No default, unlimited or zero budget.
    pub fn new(slots:NonZeroUsize,wall:Duration)->Option<Self> {
        (slots.get()<=256 && !wall.is_zero() && Instant::now().checked_add(wall).is_some())
            .then_some(Self { slots,wall })
    }
}

pub(super) struct Pool {
    slots:Arc<Semaphore>,
    budget:CommandEvidenceBudget,
}
impl Pool {
    pub(super) fn new(budget:CommandEvidenceBudget)->Self {
        Self { slots:Arc::new(Semaphore::new(budget.slots.get())),budget }
    }
    fn hold(&self,reviewed:CommandEvidenceBudget,remaining:Duration)->Result<CommandEvidenceReservation,ReservationRefusal> {
        if self.budget.slots>reviewed.slots || self.budget.wall>reviewed.wall {
            return Err(ReservationRefusal::Disabled);
        }
        let start=Instant::now();
        let allowed=self.budget.wall.min(remaining);
        if allowed.is_zero() { return Err(ReservationRefusal::Stale); }
        let deadline=start.checked_add(allowed).ok_or(ReservationRefusal::Stale)?;
        let permit=Arc::clone(&self.slots).try_acquire_owned().map_err(|_|ReservationRefusal::Busy)?;
        Ok(CommandEvidenceReservation { _permit:permit,deadline })
    }
}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum ReservationRefusal { Disabled, Busy, Stale }

/// Non-cloneable permit. It remains occupied even after its deadline until
/// the actual holder finishes all cleanup and drops it.
pub struct CommandEvidenceReservation {
    _permit:OwnedSemaphorePermit,
    deadline:Instant,
}
impl CommandEvidenceReservation {
    pub fn deadline(&self)->Instant { self.deadline }
}

impl CoreTurnDriver {
    /// Opt in at runtime composition, never from a model argument. No
    /// production default enables this resource pool.
    #[must_use]
    pub fn with_command_evidence_budget(mut self,budget:CommandEvidenceBudget)->Self {
        self.command_evidence=Some(Pool::new(budget));
        self
    }

    /// Take a real bounded local CPU permit only on the originating hosted
    /// turn and its exact encoding request. The caller must independently
    /// verify the direct job claim, selected product, source and remaining
    /// job/lease budget before execution. No new job or permission here.
    pub fn reserve_command_evidence(&self,session:&AgentSession,handle:&TurnHandle,
        expected:&Arc<WorkTurn>,asset:&[u8;32],release:&[u8;32],partition:&[u8;32],
        revision:u64,reviewed:CommandEvidenceBudget)->Result<CommandEvidenceReservation,ReservationRefusal> {
        let pool=self.command_evidence.as_ref().ok_or(ReservationRefusal::Disabled)?;
        let read=|| {
            let start=Instant::now();
            let control=self.controls.try_lock().ok()?.get(session.id())?.control.clone();
            let live=control.current_work(session,handle)?;
            if !Arc::ptr_eq(expected,&live) { return None; }
            let grant:HostedReview=serde_json::from_value(live.operator_review()?.clone()).ok()?;
            if !grant.permits_encoding(asset,release,partition,revision) { return None; }
            Some((start,control.native_work_remaining_wall()?))
        };
        let (start,remaining)=read().ok_or(ReservationRefusal::Stale)?;
        let mut reservation=pool.hold(reviewed,remaining)?;
        reservation.deadline=reservation.deadline.min(start.checked_add(remaining).unwrap_or(reservation.deadline));
        // Re-read after acquiring; never extend the original reservation.
        let (start,remaining)=read().ok_or(ReservationRefusal::Stale)?;
        let after=start.checked_add(remaining).unwrap_or(reservation.deadline);
        reservation.deadline=reservation.deadline.min(after);
        if Instant::now()>=reservation.deadline { return Err(ReservationRefusal::Stale); }
        Ok(reservation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn actual_pool_never_replaces_busy_or_expired_holder() {
        let budget=CommandEvidenceBudget::new(NonZeroUsize::MIN,Duration::from_secs(2)).unwrap();
        let pool=Pool::new(budget);
        let mut permit=pool.hold(budget,Duration::from_secs(1)).unwrap();
        assert!(permit.deadline()<=Instant::now()+Duration::from_secs(1));
        // Deterministic expiry without a sleep or releasing the physical slot.
        permit.deadline=Instant::now();
        assert!(matches!(pool.hold(budget,Duration::from_secs(1)),Err(ReservationRefusal::Busy)));
        assert!(matches!(pool.hold(budget,Duration::ZERO),Err(ReservationRefusal::Stale)));
        drop(permit);
        assert!(pool.hold(budget,Duration::from_secs(1)).is_ok());
        assert!(CommandEvidenceBudget::new(NonZeroUsize::MIN,Duration::ZERO).is_none());
        assert!(CommandEvidenceBudget::new(NonZeroUsize::new(257).unwrap(),Duration::from_secs(1)).is_none());
        let narrower=CommandEvidenceBudget::new(NonZeroUsize::MIN,Duration::from_secs(1)).unwrap();
        assert!(matches!(pool.hold(narrower,Duration::from_secs(1)),Err(ReservationRefusal::Disabled)));
        let smaller=Pool::new(narrower);
        assert!(smaller.hold(budget,Duration::from_secs(1)).is_ok());
        let wider=Pool::new(CommandEvidenceBudget::new(NonZeroUsize::new(2).unwrap(),Duration::from_secs(1)).unwrap());
        assert!(matches!(wider.hold(budget,Duration::from_secs(1)),Err(ReservationRefusal::Disabled)));
    }
}
