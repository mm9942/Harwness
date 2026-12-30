//! Optional bounded owner mailbox at the real model-dispatch boundary.
//! Foreground dispatch never waits for a review, and a delayed model response
//! is not a tool invocation. The host supplies a purpose-approved literal
//! intent projection; no transcript or prompt is copied into this mailbox.
use super::{Candidate,Choice,SuggestionRound,stale};
use crate::{AgentSession,CoreResult,cancel::CancelToken};
use harw_protocol::TurnItem;
use harw_tools::ToolSpec;
use harw_types::{ContentDigest,ItemId,SessionId,TurnId};
use std::sync::{Arc,OnceLock,atomic::{AtomicBool,AtomicU32,Ordering}};
use std::time::{Duration,Instant};
use tokio::sync::mpsc;

const MAX_INTENT_BYTES:usize=2048;
const MAX_OFFERS_PER_TURN:u32=32;
const MAX_REVIEW_TIME:Duration=Duration::from_secs(60);

#[derive(Clone,Copy,Debug,Eq,PartialEq)]
pub enum OfferStatus { Enqueued,NotEligible,Busy,Budget,Stale,Closed }

/// A single outstanding worker ticket for this admitted local owner. The
/// owner must retain the ticket through actual engine teardown, not only
/// until a deadline/cancel notification. Dropping the ticket acknowledges
/// resource release. No reservation is a tool-call or OS permission.
struct Reservation(Arc<AtomicBool>);
impl Drop for Reservation {
    fn drop(&mut self) { self.0.store(false,Ordering::Release); }
}
#[derive(Clone,Debug,PartialEq,Eq)]
struct IntentSource { item:ItemId,digest:ContentDigest }
fn source(session:&AgentSession)->Option<IntentSource> {
    let item=session.history().items().iter().rev().find(|i|matches!(i,TurnItem::UserMessage(_)))?;
    let text=session.history().last_user_text()?;
    Some(IntentSource { item:item.id().clone(),digest:ContentDigest::of(text.as_bytes()) })
}

/// The host installs one port for one actual turn, even if its controller is
/// cloned. A fresh turn cannot silently reuse the same admitted projection.
pub struct SuggestionPort {
    session:SessionId,source_digest:ContentDigest,intent:String,timeout:Duration,max_offers:u32,
    turn:OnceLock<TurnId>,last_round:AtomicU32,offered:AtomicU32,
    busy:Arc<AtomicBool>,retired:Arc<AtomicBool>,sender:mpsc::Sender<Work>,
}
impl SuggestionPort {
    /// These are independently admitted local-owner inputs, never a self-grant
    /// from a model. The exact literal source is checked at each actual offer.
    /// The caller must enforce appropriate source access and execution scope.
    pub fn new(session:SessionId,source_digest:ContentDigest,intent:String,timeout:Duration,max_offers:u32)
        ->Option<(Self,mpsc::Receiver<Work>)> {
        if source_digest.as_bytes()==&[0;32] || intent.trim().is_empty() || intent.len()>MAX_INTENT_BYTES
            || timeout.is_zero() || timeout>MAX_REVIEW_TIME || max_offers==0 || max_offers>MAX_OFFERS_PER_TURN {
            return None;
        }
        let (sender,receiver)=mpsc::channel(1);
        Some((Self { session,source_digest,intent,timeout,max_offers,
            turn:OnceLock::new(),last_round:AtomicU32::new(0),offered:AtomicU32::new(0),
            busy:Arc::new(AtomicBool::new(false)),retired:Arc::new(AtomicBool::new(false)),sender },receiver))
    }
    /// End this actual turn's advisory path without pretending an in-flight
    /// worker has already released its reservation.
    pub(crate) fn retire(&self) {
        self.retired.store(true, Ordering::Release);
    }
    pub(crate) fn try_offer(&self,session:&AgentSession,tools:&[ToolSpec],round_number:u32,token:&CancelToken)
        ->OfferStatus {
        self.try_offer_at(session,tools,round_number,token,Instant::now())
    }
    pub(super) fn try_offer_at(&self,session:&AgentSession,tools:&[ToolSpec],round_number:u32,
        token:&CancelToken,now:Instant)->OfferStatus {
        if self.retired.load(Ordering::Acquire) { return OfferStatus::Closed; }
        if token.reason().is_some() || session.id()!=&self.session { return OfferStatus::Stale; }
        let Some(turn)=session.current_turn() else { return OfferStatus::NotEligible };
        let Some(source)=source(session).filter(|s|s.digest==self.source_digest) else { return OfferStatus::Stale };
        if self.turn.get().is_some_and(|t|t!=turn) { return OfferStatus::Stale; }
        if round_number==0 || round_number<=self.last_round.load(Ordering::Acquire) { return OfferStatus::Stale; }
        if self.offered.load(Ordering::Acquire)>=self.max_offers { return OfferStatus::Budget; }
        if self.sender.is_closed() { return OfferStatus::Closed; }
        if self.busy.compare_exchange(false,true,Ordering::AcqRel,Ordering::Acquire).is_err() {
            return OfferStatus::Busy;
        }
        let reservation=Reservation(self.busy.clone());
        // All counters guarded by the one reservation. No wait on the owner,
        // no tool charge, and no work if the final catalog is narrowed/stale.
        if self.offered.load(Ordering::Acquire)>=self.max_offers { return OfferStatus::Budget; }
        if round_number<=self.last_round.load(Ordering::Acquire) { return OfferStatus::Stale; }
        let round=match SuggestionRound::capture_for_request(session,tools) {
            Ok(Some(round))=>round,Ok(None)=>return OfferStatus::NotEligible,
            Err(_)=>return OfferStatus::Stale,
        };
        if self.turn.get_or_init(||turn.clone())!=turn || token.reason().is_some()
            || self.retired.load(Ordering::Acquire) {
            return OfferStatus::Stale;
        }
        let Some(deadline)=now.checked_add(self.timeout) else { return OfferStatus::Budget };
        let work=Work { session:self.session.clone(),turn:turn.clone(),source,
            round_number,round,intent:self.intent.clone(),deadline,cancel:token.clone(),retired:self.retired.clone(),_reservation:reservation };
        // Charge the bounded submission attempt before publishing the ticket;
        // a fast receiver may drop it immediately after try_send succeeds.
        self.last_round.store(round_number,Ordering::Release);
        self.offered.fetch_add(1,Ordering::AcqRel);
        match self.sender.try_send(work) {
            Ok(())=>OfferStatus::Enqueued,
            Err(mpsc::error::TrySendError::Full(_))=>OfferStatus::Busy,
            Err(mpsc::error::TrySendError::Closed(_))=>OfferStatus::Closed,
        }
    }
}

/// Actual owned work ticket. It may be moved to a local worker. The worker
/// must hold this until it has actually stopped and released its engine;
/// expiration alone does not release the reserved slot.
pub struct Work {
    session:SessionId,turn:TurnId,source:IntentSource,round_number:u32,round:SuggestionRound,
    intent:String,deadline:Instant,cancel:CancelToken,retired:Arc<AtomicBool>,_reservation:Reservation,
}
impl Work {
    pub fn round(&self)->&SuggestionRound { &self.round }
    pub fn session_id(&self)->&SessionId { &self.session }
    pub fn turn_id(&self)->&TurnId { &self.turn }
    pub fn round_number(&self)->u32 { self.round_number }
    pub fn source_item(&self)->&ItemId { &self.source.item }
    pub fn source_digest(&self)->ContentDigest { self.source.digest }
    pub fn intent(&self)->&str { &self.intent }
    pub fn deadline(&self)->Instant { self.deadline }
    pub fn is_live(&self)->bool { self.live_at(Instant::now()) }
    pub(super) fn live_at(&self,now:Instant)->bool {
        now<self.deadline && self.cancel.reason().is_none() && !self.retired.load(Ordering::Acquire)
    }
    /// Minimal native-engine stop signal; no intent, tool catalog, source
    /// identifiers, permissions, or reservation are captured in this closure.
    pub fn abort_probe(&self) -> impl Fn() -> bool + Send + Sync + 'static {
        let deadline = self.deadline;
        let cancel = self.cancel.clone();
        let retired = self.retired.clone();
        move || Instant::now() >= deadline || cancel.reason().is_some() || retired.load(Ordering::Acquire)
    }
    /// Called only after actual cleanup has completed. Late/cancelled advice
    /// is refused; the ticket is consumed, so the reservation is released.
    pub fn complete(self,choice:Choice)->Option<Completed> { self.complete_at(choice,Instant::now()) }
    pub(super) fn complete_at(self,choice:Choice,now:Instant)->Option<Completed> {
        if !self.live_at(now) { return None; }
        Some(Completed { session:self.session,turn:self.turn,source:self.source,
            round_number:self.round_number,round:self.round,choice,deadline:self.deadline,cancel:self.cancel,retired:self.retired })
    }
}

/// Returned to the real owner only. Resolve against the actual same round
/// and exact final request; an ordinary foreground model never waits for it.
pub struct Completed {
    session:SessionId,turn:TurnId,source:IntentSource,round_number:u32,round:SuggestionRound,
    choice:Choice,deadline:Instant,cancel:CancelToken,retired:Arc<AtomicBool>,
}
impl Completed {
    pub fn resolve(&self,session:&AgentSession,tools:&[ToolSpec],round_number:u32)->CoreResult<Option<Candidate>> {
        self.resolve_at(session,tools,round_number,Instant::now())
    }
    pub(super) fn resolve_at(&self,session:&AgentSession,tools:&[ToolSpec],round_number:u32,now:Instant)
        ->CoreResult<Option<Candidate>> {
        if now>=self.deadline || self.cancel.reason().is_some() || self.retired.load(Ordering::Acquire)
            || session.id()!=&self.session
            || session.current_turn()!=Some(&self.turn) || round_number!=self.round_number
            || source(session).as_ref()!=Some(&self.source)
            || SuggestionRound::capture_for_request(session,tools)?.as_ref()!=Some(&self.round) {
            return Err(stale());
        }
        self.round.resolve(session,self.choice)
    }
}
