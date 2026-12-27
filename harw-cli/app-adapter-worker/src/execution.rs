//! One existing coordinator claim, one host bridge call. No queue or retry.
use super::Stage;
use harw_app_adapter::{Error, private_job::{JobRef, PieceReceipt}};
use harw_app_adapter_host::{Admission, Authority, Bridge, Cost, Outcome, Principal, VerifiedOutput};
use harw_job_core::JobClaim;
use jiff::Timestamp;

/// The caller must check owner, lease and grant on both paths. Only the
/// settlement of an already invoked operation may outlive a visit.
#[derive(Clone, Copy)]
pub enum Boundary {
    Dispatch,
    Settlement,
}

/// The underlying owner retains atomic reservation, provider custody and
/// settlement. The extra guard pins every boundary to the same reviewed stage.
struct Pinned<'a, 's, A, F> {
    owner: &'a mut A,
    stage: &'a Stage<'s>,
    claim: &'a JobClaim,
    live: F,
}

impl<A: Authority, F: FnMut(Boundary) -> Result<Timestamp, Error>> Pinned<'_, '_, A, F> {
    fn check(&mut self, admission: &Admission, boundary: Boundary) -> Result<(), Error> {
        if admission != self.stage.admission || self.claim.token.epoch != self.stage.claim_epoch
            || !self.claim.lease.matches_token(&self.claim.token)
        {
            return Err(Error::Revoked);
        }
        self.stage.check_translation(self.owner.now()).map_err(|_| Error::Denied)?;
        let until = (self.live)(boundary)?;
        if Timestamp::now() >= until { return Err(Error::Revoked); }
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
        self.check(&admission, Boundary::Dispatch)?;
        Ok(admission)
    }

    fn reserve(&mut self, a: &Admission) -> Result<(), Error> {
        self.check(a, Boundary::Dispatch)?;
        self.owner.reserve(a)
    }

    fn invoke_once(&mut self, a: &Admission) -> Result<VerifiedOutput, Error> {
        self.check(a, Boundary::Dispatch)?;
        self.owner.invoke_once(a)
    }

    fn settle(&mut self, a: &Admission, r: &PieceReceipt, v: &VerifiedOutput) -> Result<(), Error> {
        self.check(a, Boundary::Settlement)?;
        self.owner.settle(a, r, v)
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
        let pinned = Pinned { owner, stage: self, claim, live };
        Bridge::attach(pinned, caller)?.translate(caller, grant)
    }
}
