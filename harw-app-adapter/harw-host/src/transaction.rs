//! Non-invoking guard for the existing managed worker. Only the worker's
//! Bridge calls the provider. No job creation, queue or retry lives here.
//! The local encrypted journal is a replay fence, never a budget authority.
use super::{
    dispatch::Assignment,
    journal::{self, Journal, JournalDomain, Mutation, Status},
    preflight, Admission, Error, JobClaim, RunnerAuthority,
};
use harw_app_adapter::private_job::{Charge, Digest, PieceReceipt};
use harw_app_adapter_host::{Cost, VerifiedOutput};
use harw_job_store::FsJobRecordStore;

/// Native owner records only. No wire representation or bearer authorization.
#[derive(Clone)]
pub enum Allocation {
    Available,
    Reserved,
    AckUnknown,
    Settled { receipt: PieceReceipt, batch: u64, actual: Cost },
}

#[derive(Clone)]
pub struct Readback {
    pub domain: JournalDomain,
    pub binding: Digest,
    pub admission: Admission,
    pub claim: JobClaim,
    pub revision: u64,
    pub allocation: Allocation,
}

pub enum Change<'a> {
    Reserve,
    Unknown,
    Settle { receipt: &'a PieceReceipt, output: &'a VerifiedOutput },
}

/// Implement on the authenticated owner, never the client or an RPC payload.
/// Reads are authoritative and linearizable. Each successful CAS advances the
/// allocation revision and returns that new revision, checking the exact job,
/// claim, principal, journal domain, binding, allocation, grant, route, stage and prior state
/// at commit time. Reserve atomically holds all five limits with the unique
/// operation intent. Settle atomically stores output, receipt, usage and refund.
/// Unknown never releases the hold. The owner must reject reused operation
/// and allocation IDs, stale checkpoints and unprovisioned journal custody.
/// No implementation for arbitrary RunnerAuthority. Never call the provider
/// or re-enter a worker from either method.
pub trait OwnerLedger: RunnerAuthority {
    fn readback(&mut self, caller: &Self::Caller, grant: &Self::Grant,
        claim: &JobClaim, admission: &Admission) -> Result<Readback, Error>;
    fn compare_exchange(&mut self, caller: &Self::Caller, grant: &Self::Grant,
        previous: &Readback, change: Change<'_>) -> Result<u64, Error>;
}

#[derive(Clone, Copy)]
enum Phase { Initial, Reserved(u64), InFlight(u64), Closed }

/// Keep one guard per existing ManagedClaim. It cannot be cloned, reopened
/// or used to obtain a provider, plaintext, batch reference or grant.
pub struct Transaction<'a> {
    pin: Assignment<'a>,
    binding: Digest,
    jobs: &'a FsJobRecordStore,
    journal: &'a Journal<'a>,
    phase: Phase,
}

impl<'a> Transaction<'a> {
    pub fn new(jobs: &'a FsJobRecordStore, journal: &'a Journal<'a>,
        claim: &'a JobClaim, admission: &'a Admission, binding: Digest) -> Result<Self, Error> {
        if binding == [0; 32] || admission.ceiling.tokens > 4000
            || journal.domain.map(|d| d.owner) != Some(admission.principal.owner)
        {
            return Err(Error::Denied);
        }
        Ok(Self { pin: Assignment { admission, claim }, binding, jobs, journal, phase: Phase::Initial })
    }

    fn read<A: OwnerLedger>(&self, owner: &mut A, caller: &A::Caller, grant: &A::Grant)
        -> Result<Readback, Error> {
        let (a, claim) = preflight(owner, self.jobs, caller, grant)?;
        self.pin.check(&a, &claim)?;
        let row = owner.readback(caller, grant, self.pin.claim, self.pin.admission)?;
        self.pin.check(&row.admission, &row.claim)?;
        if Some(row.domain) != self.journal.domain || row.binding != self.binding || row.revision == 0 {
            return Err(Error::Stale);
        }
        let (fresh, live) = preflight(owner, self.jobs, caller, grant)?;
        self.pin.check(&fresh, &live)?;
        Ok(row)
    }

    fn write<A: OwnerLedger>(&self, owner: &mut A, caller: &A::Caller, grant: &A::Grant,
        old: &Readback, change: Change<'_>) -> Result<Readback, Error> {
        // No JobRecordStore or local journal lock spans this CAS.
        let revision = owner.compare_exchange(caller, grant, old, change).map_err(|_| Error::Unknown)?;
        let new = self.read(owner, caller, grant).map_err(|_| Error::Unknown)?;
        if revision <= old.revision || new.revision != revision { return Err(Error::Unknown); }
        Ok(new)
    }

    fn record<A: OwnerLedger>(&self, owner: &mut A, caller: &A::Caller, grant: &A::Grant,
        mutation: Mutation<'_>) -> Result<(), Error> {
        self.journal.record_for(owner, self.jobs, caller, grant, mutation, Some(&self.pin))
    }

    fn local(&self) -> Result<Status, Error> {
        self.journal.status(&journal::operation_key(self.pin.claim, self.pin.admission),
            self.pin.admission).map_err(|_| Error::Unknown)
    }

    /// Called by Authority::reserve. Any interrupted write consumes this
    /// guard. Existing markers never issue a fresh dispatch, even after restart.
    pub fn reserve<A: OwnerLedger>(&mut self, owner: &mut A, caller: &A::Caller,
        grant: &A::Grant) -> Result<(), Error> {
        if !matches!(std::mem::replace(&mut self.phase, Phase::Closed), Phase::Initial) {
            return Err(Error::Conflict);
        }
        let old = self.read(owner, caller, grant)?;
        if !matches!(&old.allocation, Allocation::Available) { return Err(Error::Unknown); }
        self.record(owner, caller, grant, Mutation::Reserve).map_err(|_| Error::Unknown)?;
        let new = self.write(owner, caller, grant, &old, Change::Reserve)?;
        if !matches!(new.allocation, Allocation::Reserved) || self.local()? != Status::Reserved {
            return Err(Error::Unknown);
        }
        self.phase = Phase::Reserved(new.revision);
        Ok(())
    }

    fn held<A: OwnerLedger>(&self, owner: &mut A, caller: &A::Caller, grant: &A::Grant,
        revision: u64) -> Result<Readback, Error> {
        if self.local()? != Status::Reserved { return Err(Error::Unknown); }
        let row = self.read(owner, caller, grant)?;
        if row.revision != revision || !matches!(&row.allocation, Allocation::Reserved) {
            return Err(Error::Unknown);
        }
        Ok(row)
    }

    /// Exactly once, inside the owner's invoke_once immediately before the
    /// existing send fence. This check never sends or authorizes by itself.
    pub fn begin<A: OwnerLedger>(&mut self, owner: &mut A, caller: &A::Caller,
        grant: &A::Grant) -> Result<(), Error> {
        let Phase::Reserved(revision) = std::mem::replace(&mut self.phase, Phase::Closed)
            else { return Err(Error::Conflict); };
        self.held(owner, caller, grant, revision)?;
        self.phase = Phase::InFlight(revision);
        Ok(())
    }

    /// An ambiguous call can only consume the hold. A failed transition
    /// leaves the existing reservation in force and never permits a retry.
    pub fn unknown<A: OwnerLedger>(&mut self, owner: &mut A, caller: &A::Caller,
        grant: &A::Grant) -> Result<(), Error> {
        let revision = match std::mem::replace(&mut self.phase, Phase::Closed) {
            Phase::InFlight(r) | Phase::Reserved(r) => r,
            _ => return Err(Error::Conflict),
        };
        let old = self.held(owner, caller, grant, revision)?;
        let row = self.write(owner, caller, grant, &old, Change::Unknown)?;
        if !matches!(row.allocation, Allocation::AckUnknown) { return Err(Error::Unknown); }
        self.record(owner, caller, grant, Mutation::AckUnknown).map_err(|_| Error::Unknown)
    }

    fn corroborate(&self, row: &Readback, expected: &Status) -> Result<(), Error> {
        let Allocation::Settled { receipt, batch, actual } = &row.allocation
            else { return Err(Error::Unknown); };
        receipt.check_commit(&self.pin.admission.request, self.pin.admission.projection)
            .map_err(|_| Error::Unknown)?;
        let Status::Settled { result, batch_ref, tokens, micros, .. } = expected
            else { return Err(Error::Unknown); };
        if receipt.charge_state != Charge::Reported || receipt.result_digest != *result
            || receipt.usage != Some(*tokens) || batch != batch_ref
            || actual.tokens != *tokens || actual.micros != *micros {
            return Err(Error::Unknown);
        }
        Ok(())
    }

    /// Authority::settle calls this once after the existing Bridge validates
    /// the output. Never publish on error, even after a successful owner CAS.
    pub fn settle<A: OwnerLedger>(&mut self, owner: &mut A, caller: &A::Caller, grant: &A::Grant,
        receipt: &PieceReceipt, output: &VerifiedOutput) -> Result<(), Error> {
        let Phase::InFlight(revision) = std::mem::replace(&mut self.phase, Phase::Closed)
            else { return Err(Error::Conflict); };
        let expected = Journal::validated_status(self.pin.admission, receipt, output)
            .map_err(|_| Error::Unknown)?;
        let old = self.held(owner, caller, grant, revision)?;
        let row = self.write(owner, caller, grant, &old, Change::Settle { receipt, output })?;
        self.corroborate(&row, &expected)?;
        self.record(owner, caller, grant, Mutation::Settle { receipt, output })
            .map_err(|_| Error::Unknown)?;
        self.verify(owner, caller, grant, receipt, output)
    }

    /// Recover only a lost mirror write after the owner has already settled.
    /// Caller must supply the owner's exact approved output and receipt. Both
    /// immutable markers and the original reservation must still be present.
    /// No CAS, refund, provider call, unknown reversal or new row is allowed.
    pub fn reconcile<A: OwnerLedger>(&mut self, owner: &mut A, caller: &A::Caller,
        grant: &A::Grant, receipt: &PieceReceipt, output: &VerifiedOutput) -> Result<(), Error> {
        if !matches!(self.phase, Phase::Initial | Phase::Closed) {
            return Err(Error::Conflict);
        }
        self.phase = Phase::Closed;
        let expected = Journal::validated_status(self.pin.admission, receipt, output)
            .map_err(|_| Error::Unknown)?;
        let row = self.read(owner, caller, grant)?;
        self.corroborate(&row, &expected)?;
        match self.local()? {
            Status::Reserved => {
                let fresh = self.read(owner, caller, grant)?;
                if fresh.revision != row.revision { return Err(Error::Unknown); }
                self.corroborate(&fresh, &expected)?;
                self.record(owner, caller, grant, Mutation::Settle { receipt, output })
                    .map_err(|_| Error::Unknown)?;
            }
            settled if settled == expected => {}
            _ => return Err(Error::Unknown),
        }
        self.verify(owner, caller, grant, receipt, output)
    }

    /// Read-only after restart. Caller must already hold the owner-validated
    /// receipt and output. A missing or inconsistent mirror needs owner
    /// reconciliation. Never reconstruct either from local status.
    pub fn verify<A: OwnerLedger>(&self, owner: &mut A, caller: &A::Caller, grant: &A::Grant,
        receipt: &PieceReceipt, output: &VerifiedOutput) -> Result<(), Error> {
        let expected = Journal::validated_status(self.pin.admission, receipt, output)
            .map_err(|_| Error::Unknown)?;
        let row = self.read(owner, caller, grant)?;
        self.corroborate(&row, &expected)?;
        if self.local()? != expected { return Err(Error::Unknown); }
        let fresh = self.read(owner, caller, grant)?;
        if fresh.revision != row.revision { return Err(Error::Unknown); }
        self.corroborate(&fresh, &expected)
    }
}
