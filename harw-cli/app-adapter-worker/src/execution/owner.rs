//! Atomic storage for the native owner's existing transaction. The caller
//! holds the owner policy guard and an IMMEDIATE SQLite transaction, checks
//! the independent checkpoint, and advances it before acknowledging a write.
//! No SQL row, checkpoint or worker result authorizes a provider invocation.
use super::settlement::{Opened, Readback};
use crate::Stage;
use harw_app_adapter::{Error, private_job::{Charge, Digest, PieceReceipt, StageResult, State, Value}};
use harw_app_adapter_host::{Cost, VerifiedOutput};
use harw_job_core::{JobClaim, JobKind, JobState};
use harw_secrets::DekWrapper;
use rusqlite::Transaction;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

mod store;
mod commit;
pub mod managed;
pub mod series;
pub use commit::{CommittedAdvance, OwnerConnection, Write};
mod result;
#[cfg(test)]
pub(crate) mod tests;

/// Supplied by the owner checkpoint service. Never discover these from SQLite.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Domain {
    pub owner: u64,
    pub incarnation: Digest,
    pub generation: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Head {
    pub revision: u64,
    pub digest: Digest,
}

/// Opaque keys for the five independent owner quotas. Reuse account, route,
/// model and role keys across jobs sharing that limit. No app-supplied IDs.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Bucket {
    Job(u64),
    Account(Digest),
    Route(Digest),
    Model(Digest),
    Translate,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct Limit {
    pub bucket: Bucket,
    pub tokens: u64,
    pub micros: u64,
    pub admissions: u32,
}

pub struct Ledger<'a> {
    pub domain: Domain,
    pub key: &'a dyn DekWrapper,
}

/// The live, already reviewed assignment. Retain the original claim snapshot
/// across heartbeats and validate its token against the live lease.
/// No client request is decoded into this structure.
pub struct Assignment<'a> {
    pub stage: &'a Stage<'a>,
    pub claim: &'a JobClaim,
    pub binding: Digest,
    pub recipient: Digest,
    pub account: Digest,
    pub route: Digest,
    pub model: Digest,
}

pub enum Change<'a> {
    Reserve,
    Unknown,
    Settle(&'a PieceReceipt, &'a VerifiedOutput, Opened),
}

/// SDK OwnerLedger::readback uses this assignment's last write revision.
/// The independent Head still fences the entire balance book on every call.
pub struct Snapshot {
    /// Committed book checkpoint, distinct from the assignment revision.
    pub head: Head,
    pub revision: u64,
    pub allocation: Allocation,
}

pub enum Allocation {
    Available,
    Reserved,
    Unknown,
    Settled(Box<Readback>),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Book {
    domain: Domain,
    revision: u64,
    balances: Vec<Limit>,
    rows: Vec<Row>,
}

#[derive(Serialize, Deserialize)]
struct Row {
    revision: u64,
    job: Digest,
    operation: u64,
    reservation: u64,
    assignment: Digest,
    state: Status,
}

#[derive(Serialize, Deserialize)]
enum Status {
    Available,
    Reserved,
    Unknown,
    Settled(result::Batch),
}

impl Assignment<'_> {
    // The private store accepts one immutable permit and one operation
    // per WorkId. A replacement lease or changed IDs cannot reopen it.
    fn job_key(&self) -> Digest {
        blake3::derive_key("harwness.paired.owner.work-id.v1", self.claim.job.id.as_str().as_bytes())
    }

    fn buckets(&self) -> [Bucket; 5] {
        [Bucket::Job(self.stage.job.job), Bucket::Account(self.account),
            Bucket::Route(self.route), Bucket::Model(self.model), Bucket::Translate]
    }

    fn pin(&self, domain: Domain) -> Result<Digest, Error> {
        let stage = self.stage;
        let claim = self.claim;
        let a = stage.admission;
        if domain.owner != stage.job.owner || stage.claim_epoch != claim.token.epoch
            || claim.job.state != JobState::Running || claim.job.attempts != 0
            || claim.job.budget.max_wall != Some(jiff::SignedDuration::from_secs(30))
            || a.request.claim_epoch != stage.claim_epoch
            || claim.job.id != claim.token.work_id || !claim.lease.matches_token(&claim.token)
            || claim.job.kind != JobKind::Custom("app-adapter.private-translate.v1".into())
            || claim.job.budget.max_tokens != Some(a.ceiling.tokens)
            || claim.job.budget.max_tool_calls != Some(0)
            || a.ceiling.tokens > 4000 || a.ceiling.tokens == 0
            || [self.binding, self.recipient, self.account, self.route, self.model].contains(&[0; 32])
        {
            return Err(Error::Denied);
        }
        let stage_id = stage.review_commitment().map_err(|_| Error::Denied)?;
        let data = Zeroizing::new(serde_json::to_vec(&(
            domain, stage_id, self.binding, self.recipient, self.buckets(), claim,
        )).map_err(|_| Error::Invalid)?);
        Ok(blake3::derive_key("harwness.paired.owner.assignment.v1", &data))
    }
}

impl Book {
    fn position(&self, a: &Assignment<'_>) -> Result<usize, Error> {
        let pin = a.pin(self.domain)?;
        let r = &a.stage.admission.request;
        let job = a.job_key();
        self.rows.iter().position(|row| row.job == job && row.operation == r.operation_id
            && row.reservation == r.budget_reservation.id && row.assignment == pin)
            .ok_or(Error::Stale)
    }

    // Work on a copy until every dimension succeeds. Failed operations
    // never leave a partial debit, even within the caller's transaction.
    fn charge(&mut self, a: &Assignment<'_>, refund: Option<Cost>) -> Result<(), Error> {
        let mut balances = self.balances.clone();
        let ceiling = a.stage.admission.ceiling;
        let capacity = a.stage.admission.request.budget_reservation.capacity;
        for (i, key) in a.buckets().into_iter().enumerate() {
            let b = balances.iter_mut().find(|b| b.bucket == key).ok_or(Error::Denied)?;
            if let Some(actual) = refund {
                let tokens = ceiling.tokens.checked_sub(actual.tokens).ok_or(Error::Denied)?;
                let micros = ceiling.micros.checked_sub(actual.micros).ok_or(Error::Denied)?;
                b.tokens = b.tokens.checked_add(tokens).ok_or(Error::Conflict)?;
                b.micros = b.micros.checked_add(micros).ok_or(Error::Conflict)?;
                // The invocation consumed its admission even when free.
            } else {
                // Reviewed capacity is a snapshot. Each invocation needs
                // one live admission, even if other jobs have spent the rest.
                if capacity[i] == 0 { return Err(Error::Busy); }
                b.admissions = b.admissions.checked_sub(1).ok_or(Error::Busy)?;
                b.tokens = b.tokens.checked_sub(ceiling.tokens).ok_or(Error::Busy)?;
                b.micros = b.micros.checked_sub(ceiling.micros).ok_or(Error::Busy)?;
            }
        }
        self.balances = balances;
        Ok(())
    }

    fn transition(
        &mut self, a: &Assignment<'_>, prior: u64, change: Change<'_>,
    ) -> Result<(), Error> {
        let i = self.position(a)?;
        if prior == 0 || prior > self.revision || self.rows[i].revision != prior {
            return Err(Error::Stale);
        }
        let next = self.revision.checked_add(1).ok_or(Error::Conflict)?;
        let status = match (&self.rows[i].state, change) {
            (Status::Available, Change::Reserve) => {
                self.charge(a, None)?;
                Status::Reserved
            }
            (Status::Reserved, Change::Unknown) => Status::Unknown,
            (Status::Reserved, Change::Settle(receipt, output, value)) => {
                let batch = result::Batch::checked(a.stage, receipt, output, value)?;
                if self.rows.iter().any(|row| matches!(&row.state,
                    Status::Settled(prior) if prior.id == batch.id))
                {
                    return Err(Error::Conflict);
                }
                self.charge(a, Some(output.actual))?;
                Status::Settled(batch)
            }
            _ => return Err(Error::Conflict),
        };
        self.rows[i].revision = next;
        self.rows[i].state = status;
        Ok(())
    }
}

/// One owner readback for an exact assignment. Only Ledger::reopen can
/// construct it. The final publication fence checks the same domain and head.
pub struct Reopened {
    domain: Domain,
    head: Head,
    claim: JobClaim,
    stage: Digest,
    binding: Digest,
    recipient: Digest,
    row: Box<Readback>,
}

impl Reopened {
    fn matches(
        &self, stage: &Stage<'_>, claim: &JobClaim, binding: Digest, recipient: Digest,
    ) -> bool {
        &self.claim == claim && self.binding == binding && self.recipient == recipient
            && stage.review_commitment().ok() == Some(self.stage)
    }

    /// Consume the verified owner row and the original bridge commit together.
    /// The host checks the live authority and checkpoint inside publication.
    pub fn deliver<T>(
        self, commit: super::settlement::Commit, stage: &Stage<'_>, claim: &JobClaim,
        binding: Digest, recipient: Digest,
        publish: impl FnOnce(crate::delivery::Delivery<'_>, Domain, Head) -> Result<T, Error>,
    ) -> Result<T, Error> {
        if !self.matches(stage, claim, binding, recipient) { return Err(Error::Stale); }
        let Self { domain, head, row, .. } = self;
        commit.deliver(stage, claim, binding, recipient, *row, |output| {
            publish(output, domain, head)
        })
    }
}
