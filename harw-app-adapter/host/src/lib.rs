#![forbid(unsafe_code)]
//! Trusted host composition only. No IPC exports or runtime implementation.
use harw_app_adapter::{Error, private_job::*};
use std::collections::BTreeMap;

pub const PRODUCTION: Result<(), Error> = Err(Error::Unsupported);
#[derive(Clone, PartialEq, Eq)]
pub struct Principal {
    pub package: String,
    pub signing_lineage: Digest,
    pub uid: u32,
    pub tenant: u64,
    pub workspace: u64,
    pub device: u64,
    pub installation: u64,
    pub profile: u64,
    pub owner: u64,
    pub channel_epoch: u64,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Cost {
    pub tokens: u64,
    pub micros: u64,
}
impl Cost {
    fn debit(self, c: Cost) -> Result<Self, Error> {
        Ok(Self {
            tokens: self.tokens.checked_sub(c.tokens).ok_or(Error::Busy)?,
            micros: self.micros.checked_sub(c.micros).ok_or(Error::Busy)?,
        })
    }
}
/// Produced by the trusted owner from a current claim and reviewed operation.
/// Never accept this structure from an app, model or serialized manifest.
#[derive(Clone, PartialEq, Eq)]
pub struct Admission {
    pub principal: Principal,
    pub request: StageRequest,
    pub projection: Digest,
    pub grant_epoch: u64,
    pub ceiling: Cost,
}
pub struct VerifiedOutput {
    pub result: StageResult,
    pub digest: Digest,
    pub actual: Cost,
}
/// Host implementation must independently verify peer, claim, rights, permit,
/// limits and deadline at each boundary. reserve must atomically persist encrypted
/// intent and deduct all five budget scopes before returning success.
/// settle must check current fences and CAS the output, links, usage and receipt.
/// No fallible transport may retry on behalf of this bridge.
pub trait Authority {
    type Caller;
    type Grant;
    /// Resolve live authenticated platform/session facts, never request data.
    fn bind(&mut self, caller: &Self::Caller) -> Result<(Principal, JobRef, Cost), Error>;
    fn now(&self) -> u64;
    fn authorize(&mut self, caller: &Self::Caller, grant: &Self::Grant)
    -> Result<Admission, Error>;
    fn reserve(&mut self, a: &Admission) -> Result<(), Error>;
    fn invoke_once(&mut self, a: &Admission) -> Result<VerifiedOutput, Error>;
    fn settle(
        &mut self,
        a: &Admission,
        receipt: &PieceReceipt,
        output: &VerifiedOutput,
    ) -> Result<(), Error>;
}
#[derive(Clone, Copy)]
pub enum Outcome {
    Committed(PieceReceipt),
    AckUnknown,
}
struct Entry {
    admission: Admission,
    outcome: Outcome,
}
/// One instance per native authenticated channel and existing job. The local
/// ledger is a bounded second check, never a durable replay or quota authority.
pub struct Bridge<A> {
    authority: A,
    peer: Principal,
    job: JobRef,
    remaining: Cost,
    entries: BTreeMap<u64, Entry>,
    revoked: bool,
}
impl<A: Authority> Bridge<A> {
    pub fn attach(mut authority: A, caller: &A::Caller) -> Result<Self, Error> {
        let (peer, job, limit) = authority.bind(caller)?;
        if peer.package.trim().is_empty()
            || peer.signing_lineage == [0; 32]
            || peer.owner != job.owner
            || [
                peer.tenant,
                peer.workspace,
                peer.device,
                peer.installation,
                peer.profile,
                peer.owner,
                peer.channel_epoch,
                job.job,
            ]
            .contains(&0)
            || job.manifest == [0; 32]
        {
            return Err(Error::Denied);
        }
        Ok(Self {
            authority,
            peer,
            job,
            remaining: limit,
            entries: BTreeMap::new(),
            revoked: false,
        })
    }
    pub fn revoke(&mut self) {
        self.revoked = true;
        self.entries.clear()
    }
    fn resolve(&mut self, c: &A::Caller, g: &A::Grant) -> Result<Admission, Error> {
        if self.revoked {
            return Err(Error::Revoked);
        }
        let (live, job, _) = self.authority.bind(c)?;
        if live != self.peer || job != self.job {
            return Err(Error::Denied);
        }
        let a = self.authority.authorize(c, g)?;
        if self.authority.now() >= a.request.deadline {
            return Err(Error::Stale);
        }
        let r = a.request;
        let b = r.budget_reservation;
        if a.principal != self.peer
            || r.job_ref != self.job
            || a.grant_epoch == 0
            || r.permit_ref == 0
            || r.claim_epoch == 0
            || r.operation_id == 0
            || a.projection == [0; 32]
            || r.input_digest == [0; 32]
            || r.dependency_stamps == [0; 32]
            || b.operation_id != r.operation_id
            || b.role != r.role
            || b.attempt == 0
            || b.id == 0
            || b.resolution == [0; 32]
            || a.ceiling.tokens == 0
        {
            return Err(Error::Denied);
        }
        if r.role != Role::Translate {
            return Err(Error::Unsupported);
        }
        Ok(a)
    }
    /// Executes only the exact owner-selected Translate operation. Every failure
    /// after reserving stays ambiguous until owner reconciliation.
    pub fn translate(&mut self, c: &A::Caller, g: &A::Grant) -> Result<Outcome, Error> {
        let a = self.resolve(c, g)?;
        let r = a.request;
        let op = r.operation_id;
        if let Some(e) = self.entries.get(&op) {
            return if e.admission == a {
                Ok(e.outcome)
            } else {
                Err(Error::Conflict)
            };
        }
        if self.entries.len() >= 128
            || r.budget_reservation.capacity.contains(&0)
            || !r.budget_reservation.price_verified
        {
            return Err(Error::Busy);
        }
        let next = self.remaining.debit(a.ceiling)?;
        self.remaining = next;
        self.entries.insert(
            op,
            Entry {
                admission: a.clone(),
                outcome: Outcome::AckUnknown,
            },
        );
        if self.authority.reserve(&a).is_err() {
            return Ok(Outcome::AckUnknown);
        }
        if self.resolve(c, g).as_ref() != Ok(&a) {
            return Ok(Outcome::AckUnknown);
        }
        let Ok(output) = self.authority.invoke_once(&a) else {
            return Ok(Outcome::AckUnknown);
        };
        if output.result.validate(&r).is_err()
            || output.result.charge_state != Charge::Reported
            || output.result.usage != Some(output.actual.tokens)
            || output.digest == [0; 32]
            || a.ceiling.debit(output.actual).is_err()
            || self.resolve(c, g).as_ref() != Ok(&a)
        {
            return Ok(Outcome::AckUnknown);
        }
        let receipt = PieceReceipt {
            job_ref: self.job,
            piece_ref: r.piece_ref,
            operation_id: op,
            attempt_id: r.budget_reservation.attempt,
            claim_epoch: r.claim_epoch,
            dependency_digest: r.dependency_stamps,
            execution_digest: r.budget_reservation.resolution,
            projection_digest: a.projection,
            result_digest: output.digest,
            usage: output.result.usage,
            charge_state: Charge::Reported,
            state: State::Committed,
        };
        receipt.check_commit(&r, a.projection)?;
        if self.authority.settle(&a, &receipt, &output).is_err() {
            return Ok(Outcome::AckUnknown);
        }
        let unspent = a.ceiling.debit(output.actual)?;
        self.remaining.tokens += unspent.tokens;
        self.remaining.micros += unspent.micros;
        self.entries.get_mut(&op).ok_or(Error::Unknown)?.outcome = Outcome::Committed(receipt);
        if self.resolve(c, g).as_ref() != Ok(&a) {
            return Err(Error::Revoked);
        }
        Ok(Outcome::Committed(receipt))
    }
}
