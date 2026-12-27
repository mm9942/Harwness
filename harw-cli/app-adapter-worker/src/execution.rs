//! One existing coordinator claim, one host bridge call. No queue or retry.
use super::Stage;
use harw_app_adapter::{Error, private_job::{JobRef, PieceReceipt}};
use harw_app_adapter_host::{Admission, Authority, Bridge, Cost, Outcome, Principal, VerifiedOutput};
use harw_job_core::JobClaim;
use jiff::Timestamp;

pub mod owner;
pub mod settlement;
use settlement::{Attempt, Dispatch};

/// The caller must check owner, lease and grant on both paths. Only the
/// settlement of an already invoked operation may outlive a visit.
#[derive(Clone, Copy)]
pub enum Boundary {
    Dispatch,
    Settlement,
}

// Bridge re-authorizes after invoke and after settlement. Once a verified
// output exists those lookups are accounting checks, never new dispatches.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Initial,
    Reserved,
    Uncertain,
    Returned,
    Settled,
}

/// The underlying owner retains atomic reservation, provider custody and
/// settlement. The extra guard pins every boundary to the same reviewed stage.
struct Pinned<'a, 's, A, F> {
    owner: &'a mut A,
    stage: &'a Stage<'s>,
    claim: &'a JobClaim,
    live: F,
    phase: Phase,
    last_tick: u64,
    attempt: &'a mut Attempt,
}

impl<A: Authority, F: FnMut(Boundary) -> Result<Timestamp, Error>> Pinned<'_, '_, A, F> {
    fn check(&mut self, admission: &Admission, boundary: Boundary) -> Result<(), Error> {
        if admission != self.stage.admission || self.claim.token.epoch != self.stage.claim_epoch
            || !self.claim.lease.matches_token(&self.claim.token)
        {
            return Err(Error::Revoked);
        }
        let opened = self.owner.now();
        if opened < self.last_tick { return Err(Error::Revoked); }
        self.stage.check_translation(opened).map_err(|_| Error::Denied)?;
        let until = (self.live)(boundary)?;
        // Membership and lease validation may wait on storage. Their wall
        // deadline cannot extend the owner's independent translation grant.
        let checked = self.owner.now();
        if !self.stage.owner_window(opened).contains(&checked) || Timestamp::now() >= until {
            return Err(Error::Revoked);
        }
        self.last_tick = checked;
        Ok(())
    }
}

impl<A: Authority, F: FnMut(Boundary) -> Result<Timestamp, Error>> Authority for Pinned<'_, '_, A, F> {
    type Caller = A::Caller;
    type Grant = A::Grant;

    fn now(&self) -> u64 { self.owner.now() }

    fn bind(&mut self, caller: &A::Caller) -> Result<(Principal, JobRef, Cost), Error> {
        let bound = self.owner.bind(caller)?;
        if bound.0 != self.stage.admission.principal || bound.1 != self.stage.job {
            return Err(Error::Denied);
        }
        Ok(bound)
    }

    fn authorize(&mut self, caller: &A::Caller, grant: &A::Grant) -> Result<Admission, Error> {
        let admission = self.owner.authorize(caller, grant)?;
        let boundary = match self.phase {
            Phase::Initial | Phase::Reserved => Boundary::Dispatch,
            Phase::Returned | Phase::Settled => Boundary::Settlement,
            Phase::Uncertain => return Err(Error::Unknown),
        };
        self.check(&admission, boundary)?;
        Ok(admission)
    }

    fn reserve(&mut self, a: &Admission) -> Result<(), Error> {
        if self.phase != Phase::Initial { return Err(Error::Conflict); }
        self.check(a, Boundary::Dispatch)?;
        self.phase = Phase::Uncertain;
        // The call itself may lose its acknowledgement. Set the flag
        // before crossing the first potentially durable owner boundary.
        self.attempt.entered = true;
        self.owner.reserve(a)?;
        self.phase = Phase::Reserved;
        Ok(())
    }

    fn invoke_once(&mut self, a: &Admission) -> Result<VerifiedOutput, Error> {
        if self.phase != Phase::Reserved { return Err(Error::Conflict); }
        self.check(a, Boundary::Dispatch)?;
        self.phase = Phase::Uncertain;
        let output = self.owner.invoke_once(a)?;
        self.phase = Phase::Returned;
        Ok(output)
    }

    fn settle(&mut self, a: &Admission, r: &PieceReceipt, v: &VerifiedOutput) -> Result<(), Error> {
        if self.phase != Phase::Returned { return Err(Error::Conflict); }
        self.check(a, Boundary::Settlement)?;
        self.phase = Phase::Uncertain;
        self.owner.settle(a, r, v)?;
        self.attempt.record(self.claim, a, v)?;
        self.phase = Phase::Settled;
        Ok(())
    }
}

impl Stage<'_> {
    /// The caller rechecks the exact approval binding, current membership and
    /// stored claim in live(), returning the current bounded expiry. Never hold those locks over model invocation.
    /// AckUnknown requires owner journal reconciliation, never another call.
    pub fn execute_claim<A: Authority>(
        &self, claim: &JobClaim, owner: &mut A, caller: &A::Caller, grant: &A::Grant,
        live: impl FnMut(Boundary) -> Result<Timestamp, Error>,
    ) -> Result<Outcome, Error> {
        self.dispatch(claim, owner, caller, grant, live, &mut Attempt::default())
    }

    /// Classify the same single bridge invocation for a managed runner. Only
    /// a refusal before entering owner.reserve is known to be uncharged.
    pub fn execute_managed<A: Authority>(
        &self, claim: &JobClaim, owner: &mut A, caller: &A::Caller, grant: &A::Grant,
        live: impl FnMut(Boundary) -> Result<Timestamp, Error>,
    ) -> Dispatch {
        let mut attempt = Attempt::default();
        let result = self.dispatch(claim, owner, caller, grant, live, &mut attempt);
        attempt.finish(result)
    }

    fn dispatch<A: Authority>(
        &self, claim: &JobClaim, owner: &mut A, caller: &A::Caller, grant: &A::Grant,
        live: impl FnMut(Boundary) -> Result<Timestamp, Error>, attempt: &mut Attempt,
    ) -> Result<Outcome, Error> {
        let pinned = Pinned {
            owner, stage: self, claim, live, phase: Phase::Initial, last_tick: 0, attempt,
        };
        Bridge::attach(pinned, caller)?.translate(caller, grant)
    }
}
