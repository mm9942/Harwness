//! Optional, bounded local observation event emitted by the actual responding
//! turn, after a current response observer runs and model usage is metered.
//! No prompt, fact body, model result, authority, job, or model is in the event.
use crate::{AgentSession,TurnHandle,cancel::CancelToken};
use harw_context_ledger::{LedgerSink,TurnActivity};
use harw_types::{ItemId,SessionId,TurnId};
use std::{num::NonZeroU64,sync::{Arc,Weak,OnceLock,atomic::{AtomicBool,AtomicU32,AtomicU64,Ordering}},time::{Duration,Instant}};
use tokio::sync::mpsc;

const MAX_OFFERS:u32=32;
const MAX_TIME:Duration=Duration::from_secs(60);

#[derive(Clone,Copy,Debug,Eq,PartialEq)]
pub enum OfferStatus { Enqueued,NotEligible,Busy,Budget,Stale,Closed }

struct Hold(Arc<AtomicBool>);
impl Drop for Hold {
    fn drop(&mut self) { self.0.store(false,Ordering::Release); }
}

/// Read-only physical drain witness retained by the original root owner.
/// It neither keeps an abandoned mailbox alive nor allows an observer to
/// allocate, release, or fabricate an AcceptedContextWork ticket.
pub struct AcceptedContextDrain(Arc<AtomicBool>);
impl AcceptedContextDrain {
    pub fn occupied(&self)->bool { self.0.load(Ordering::Acquire) }
}

/// Independently installed host mailbox. It is intentionally not a session
/// service or model-facing function. One physical outstanding ticket even
/// when a round becomes stale; no automatic retries or backlog.
pub struct AcceptedContextPort {
    session:SessionId,
    turn:OnceLock<TurnId>,
    epoch:Arc<AtomicU64>,
    last_offered:AtomicU64,
    attempts:AtomicU32,
    max_offers:u32,
    timeout:Duration,
    retired:Arc<AtomicBool>,
    occupied:Arc<AtomicBool>,
    sender:mpsc::Sender<AcceptedContextWork>,
}
impl AcceptedContextPort {
    pub fn new(session:SessionId,timeout:Duration,max_offers:u32)
        ->Option<(Self,mpsc::Receiver<AcceptedContextWork>)> {
        if timeout.is_zero() || timeout>MAX_TIME || max_offers==0 || max_offers>MAX_OFFERS { return None; }
        let (sender,receiver)=mpsc::channel(1);
        Some((Self { session,turn:OnceLock::new(),epoch:Arc::new(AtomicU64::new(0)),
            last_offered:AtomicU64::new(0),attempts:AtomicU32::new(0),max_offers,timeout,
            retired:Arc::new(AtomicBool::new(false)),occupied:Arc::new(AtomicBool::new(false)),sender },receiver))
    }

    /// Correlate an owned ticket to this exact installed mailbox, not just
    /// a matching SessionId. This is custody, not source access authority.
    pub fn owns(&self,work:&AcceptedContextWork)->bool {
        self.session==work.session && Arc::ptr_eq(&self.epoch,&work.clock)
            && Arc::ptr_eq(&self.retired,&work.retired)
    }

    /// Retire the existing observation on next dispatch or suspension
    /// without releasing a physically held worker ticket.
    pub(crate) fn invalidate(&self)->Option<u64> {
        if self.retired.load(Ordering::Acquire) { return None; }
        match self.epoch.fetch_update(Ordering::AcqRel,Ordering::Acquire,|n|n.checked_add(1)) {
            Ok(old)=>Some(old+1),
            Err(_)=>{ self.retire(); None }
        }
    }

    pub(crate) fn retire(&self) {
        self.retired.store(true,Ordering::Release);
    }
    /// The independently installed host may close this exact mailbox.
    /// No new turn or source authority is created by doing so.
    pub fn close(&self) { self.retire(); }

    pub fn is_retired(&self)->bool { self.retired.load(Ordering::Acquire) }

    /// The original root retains this witness even if the last mailbox
    /// handle goes away before a blocking CPU worker drops its held event.
    pub fn drain_witness(&self)->AcceptedContextDrain {
        AcceptedContextDrain(Arc::clone(&self.occupied))
    }


    pub(crate) fn begin(&self,session:&AgentSession,handle:&TurnHandle,cancel:&CancelToken)->Option<u64> {
        if session.id()!=&self.session || session.current_turn()!=Some(&handle.turn_id)
            || session.id()!=&handle.session_id || cancel.is_cancelled()
            || self.turn.get_or_init(||handle.turn_id.clone())!=&handle.turn_id { return None; }
        self.invalidate()
    }

    pub(crate) fn try_offer(&self,session:&AgentSession,handle:&TurnHandle,round:&ItemId,epoch:u64,
        cancel:&CancelToken,started:Instant,remaining:Duration)->OfferStatus {
        if self.retired.load(Ordering::Acquire) || self.sender.is_closed() { return OfferStatus::Closed; }
        let live=|| self.epoch.load(Ordering::Acquire)==epoch && epoch!=0
            && self.turn.get()==Some(&handle.turn_id) && session.id()==&self.session
            && session.id()==&handle.session_id && session.current_turn()==Some(&handle.turn_id)
            && !cancel.is_cancelled() && !self.retired.load(Ordering::Acquire);
        if !live() || self.last_offered.load(Ordering::Acquire)>=epoch { return OfferStatus::Stale; }
        if remaining.is_zero() || self.attempts.load(Ordering::Acquire)>=self.max_offers { return OfferStatus::Budget; }
        if self.occupied.compare_exchange(false,true,Ordering::AcqRel,Ordering::Acquire).is_err() {
            return OfferStatus::Busy;
        }
        let hold=Hold(Arc::clone(&self.occupied));
        if !live() || self.last_offered.load(Ordering::Acquire)>=epoch { return OfferStatus::Stale; }
        if self.attempts.load(Ordering::Acquire)>=self.max_offers { return OfferStatus::Budget; }
        let Some(ledger)=session.context_ledger() else { return OfferStatus::NotEligible; };
        let Some(snapshot)=session.native_context_snapshot(handle) else { return OfferStatus::NotEligible; };
        // Cap before adding: an unlimited foreground Duration::MAX must
        // not overflow Instant or extend the independently bounded timeout.
        let Some(deadline)=started.checked_add(self.timeout.min(remaining)) else { return OfferStatus::Budget; };
        if Instant::now()>=deadline || !live() { return OfferStatus::Stale; }
        let work=AcceptedContextWork {
            session:self.session.clone(),turn:handle.turn_id.clone(),round:round.clone(),
            epoch,clock:Arc::clone(&self.epoch),retired:Arc::clone(&self.retired),cancel:cancel.clone(),observed_at:started,deadline,
            ledger:Arc::downgrade(ledger),snapshot,_hold:hold,
        };
        // At most one offer attempt per actual dispatch generation.
        self.last_offered.store(epoch,Ordering::Release);
        self.attempts.fetch_add(1,Ordering::AcqRel);
        match self.sender.try_send(work) {
            Ok(())=>OfferStatus::Enqueued,
            Err(mpsc::error::TrySendError::Full(_))=>OfferStatus::Busy,
            Err(mpsc::error::TrySendError::Closed(_))=>OfferStatus::Closed,
        }
    }
}

impl Drop for AcceptedContextPort {
    fn drop(&mut self) { self.retire(); }
}

/// Owned source observation, not a transfer grant. Only the exact original
/// ledger can attest the snapshot, and that observation must still be live.
/// Retain the ticket through any actual model cleanup.
pub struct AcceptedContextWork {
    session:SessionId,
    turn:TurnId,
    round:ItemId,
    epoch:u64,
    clock:Arc<AtomicU64>,
    retired:Arc<AtomicBool>,
    cancel:CancelToken,
    observed_at:Instant,
    deadline:Instant,
    ledger:Weak<dyn LedgerSink>,
    snapshot:(TurnActivity,NonZeroU64),
    _hold:Hold,
}
impl AcceptedContextWork {
    pub fn session_id(&self)->&SessionId { &self.session }
    pub fn turn_id(&self)->&TurnId { &self.turn }
    pub fn round_id(&self)->&ItemId { &self.round }
    pub fn deadline(&self)->Instant { self.deadline }
    /// A shared mailbox may be open for the longest independently admitted
    /// lane. Each lane still has its own wall window measured from the
    /// original accepted response, not from a later worker launch/retry.
    pub fn deadline_within(&self,window:Duration)->Option<Instant> {
        if window.is_zero() || !self.is_live() { return None; }
        let deadline=self.observed_at.checked_add(window.min(MAX_TIME))?.min(self.deadline);
        (Instant::now()<deadline && self.is_live()).then_some(deadline)
    }
    pub fn is_live(&self)->bool {
        !self.retired.load(Ordering::Acquire) && self.clock.load(Ordering::Acquire)==self.epoch
            && !self.cancel.is_cancelled() && Instant::now()<self.deadline
    }

    /// Minimal owned non-blocking cancellation probe, without a reservation
    /// or any source identifiers/data. It becomes invalid on next dispatch,
    /// pause, terminal result, cancel or original turn deadline.
    pub fn abort_probe(&self)->impl Fn()->bool+Send+Sync+'static {
        let clock=Arc::clone(&self.clock);
        let epoch=self.epoch;
        let retired=Arc::clone(&self.retired);
        let cancel=self.cancel.clone();
        let deadline=self.deadline;
        move || retired.load(Ordering::Acquire) || clock.load(Ordering::Acquire)!=epoch
            || cancel.is_cancelled() || Instant::now()>=deadline
    }

    /// A matching SessionId alone is not enough. Compare the same physical
    /// sink instance and the same atomic counts+sequence, before and after
    /// the host's additional source/permission checks.
    pub fn snapshot_for(&self,ledger:&Arc<dyn LedgerSink>)->Option<(TurnActivity,NonZeroU64)> {
        if !self.is_live() || !Arc::ptr_eq(&self.ledger.upgrade()?,ledger) { return None; }
        let current=ledger.observed_turn_snapshot(self.session.as_str(),self.turn.as_str())?;
        (self.is_live() && current==self.snapshot).then_some(current)
    }
}
