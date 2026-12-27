//! Private one-piece adapter for an existing managed worker. No job creation,
//! loop, retry, provider selection or generic operation dispatch.
use super::*;
#[cfg(test)]
use harw_app_adapter::private_job::{Charge, PieceReceipt, State};
#[cfg(test)]
use harw_job_store::FsJobRecordStore;
#[cfg(test)]
use journal::{Journal, Mutation, Status};

pub(super) struct Assignment<'a> {
    pub admission: &'a Admission,
    pub claim: &'a JobClaim,
}

impl Assignment<'_> {
    pub fn check(&self, a: &Admission, live: &JobClaim) -> Result<(), Error> {
        if self.admission != a
            || self.claim.job.id != live.job.id
            || self.claim.job.attempts != live.job.attempts
            || self.claim.scope != live.scope
            || self.claim.token != live.token
            || self.claim.lease.holder != live.lease.holder
            || !self.claim.lease.matches_token(&self.claim.token)
            || !live.lease.matches_token(&live.token)
        {
            return Err(Error::Stale);
        }
        Ok(())
    }
}

// The owner must bind Authority to this worker's exact lease. Its reserve,
// send and settlement implementations must enforce the fence at their own
// linearization points. No blanket implementation for arbitrary runners.
#[cfg(test)]
pub(super) trait ManagedWorker: RunnerAuthority {
    fn check_assignment(&mut self, assignment: &Assignment<'_>) -> Result<(), Error>;

    /// Read the authenticated owner's committed allocation and result under
    /// the current lease. Never reconstruct this from the local journal.
    fn owner_settlement(&mut self, assignment: &Assignment<'_>) -> Result<Status, Error>;
}

#[cfg(test)]
pub(super) fn run_one<A: ManagedWorker>(
    host: &mut A,
    store: &FsJobRecordStore,
    journal: &Journal<'_>,
    caller: &A::Caller,
    grant: &A::Grant,
    assigned: &JobClaim,
) -> Result<Status, Error> {
    let (a, live) = preflight(host, store, caller, grant)?;
    let pin = Assignment { admission: &a, claim: assigned };
    pin.check(&a, &live)?;
    host.check_assignment(&pin)?;
    let req = &a.request;
    if a.ceiling.tokens > 4000 {
        return Err(Error::Busy);
    }
    let read = |host: &mut A| journal.recover_for(host, store, caller, grant, &pin);
    match journal.record_for(host, store, caller, grant, Mutation::Reserve, Some(&pin)) {
        Ok(()) => {}
        Err(Error::Conflict) => return match read(host) {
            // A marker alone can survive a crash before the row is created.
            Err(Error::Unknown) => Ok(Status::AckUnknown),
            other => other,
        },
        Err(Error::Unknown) => return Ok(Status::AckUnknown),
        Err(e) => return Err(e),
    }
    // From here a durable marker forbids replay even on power loss. Provider
    // work never holds a store lock. A failed second ledger write requires
    // reconciliation with the owner's CAS, never another model invocation.
    let refresh = |host: &mut A| {
        let (fresh, claim) = preflight(host, store, caller, grant)?;
        pin.check(&fresh, &claim)?;
        host.check_assignment(&pin)
    };
    let mut execute = || -> Result<(), Error> {
        refresh(host)?;
        host.reserve(&a)?;
        refresh(host)?;
        let output = host.invoke_once(&a)?;
        let receipt = PieceReceipt {
            job_ref: req.job_ref,
            piece_ref: req.piece_ref,
            operation_id: req.operation_id,
            attempt_id: req.budget_reservation.attempt,
            claim_epoch: req.claim_epoch,
            dependency_digest: req.dependency_stamps,
            execution_digest: req.budget_reservation.resolution,
            projection_digest: a.projection,
            result_digest: output.digest,
            usage: output.result.usage,
            charge_state: Charge::Reported,
            state: State::Committed,
        };
        let expected = Journal::validated_status(&a, &receipt, &output).map_err(|_| Error::Denied)?;
        refresh(host)?;
        host.settle(&a, &receipt, &output)?;
        if host.owner_settlement(&pin)? != expected {
            return Err(Error::Stale);
        }
        journal.record_for(host, store, caller, grant,
            Mutation::Settle { receipt: &receipt, output: &output }, Some(&pin))
    };
    if execute().is_err() {
        return Ok(Status::AckUnknown);
    }
    read(host)
}
