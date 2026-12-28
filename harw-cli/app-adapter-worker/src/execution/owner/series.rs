//! Native owner for a single reviewed series operation. The caller retains
//! the policy guard and opens the IMMEDIATE transaction on the owner DB.
//! Neither a valid-looking receipt nor the contents of the memory DB grant
//! access. The independent checkpoint service must support series review.
use super::{Assignment, Digest, Domain, Head, Ledger, Status, managed::{Custody, Native}};
use crate::{Frontier, Link, Stage, Transaction, Vault, delivery, series::{SeriesOwner, private}};
pub use harw_app_adapter::private_job::{PieceReceipt, PieceRef};
pub use harw_app_adapter::private_job::Frontier as ReadFrontier;
pub use harw_translation_memory::Hint;
pub use harw_translation_memory::{Head as MemoryHead, review::SourceSlot};
use super::managed::Managed;
use crate::execution::settlement::Commit;
use harw_protocol::app_adapter::series::{Access, OwnerSelection};
use harw_translation_memory::{Error, Result, Scope, review::Settlement};

/// Immutable protected record. A change to any approval, sense, progress
/// or edition link must replace access.context and retire the old record.
pub struct ReviewRecord {
    pub access: Access,
    pub selected: Option<OwnerSelection>,
    pub book: Head,
    pub source: Scope,
    pub partition: Digest,
    pub memory_head: harw_translation_memory::Head,
    pub wrapping_pin: Digest,
    /// Approved Stage::review_commitment values, including the primary.
    pub stages: Vec<Digest>,
    /// Exact ordered Stage::fact_commitment values from the settled review.
    pub facts: Vec<Digest>,
    pub frontier: Frontier,
    pub prior: Option<Link>,
}

/// Protected gateway journal, keyed only by the authenticated assignment.
/// Must read live account, instance/project selection, revocation, occurrence
/// and progress under the same policy guard. No request-provided defaults.
pub trait SeriesCustody: Custody {
    fn series_review(&self, domain: Domain, binding: Digest) -> Option<ReviewRecord>;
}

pub struct Authenticated<'a, 's, N, C> {
    pub(crate) native: &'a N,
    pub(crate) custody: &'a C,
    pub(crate) ledger: &'a Ledger<'a>,
    pub(crate) settled: bool,
    pub(crate) assignment: &'a Assignment<'s>,
}

impl<N: Native, C: SeriesCustody> private::Sealed for Authenticated<'_, '_, N, C> {}

impl<N: Native, C: SeriesCustody> Authenticated<'_, '_, N, C> {
    pub(super) fn live(&self, stage: &Stage<'_>) -> Result<ReviewRecord> {
        let a = self.assignment;
        let domain = self.ledger.domain;
        let now = self.native.current(a).map_err(|_| Error::Denied)?;
        a.stage.check(now)?;
        stage.check(now)?;
        let record = self.custody.series_review(domain, a.binding).ok_or(Error::Denied)?;
        let access = &record.access;
        if !record.selected.is_some_and(|s| s.permits(access)) || access.session != a.binding
            || access.account != a.account || access.owner != domain.owner
            || self.custody.head(domain).ok() != Some(record.book)
            || stage.admission != a.stage.admission || stage.scope != a.stage.scope
            || stage.job != a.stage.job || stage.claim_epoch != a.stage.claim_epoch
            || stage.page.is_none() || stage.page != a.stage.page
            || record.stages.is_empty() || record.stages.len() > 9
            || !record.stages.contains(&a.stage.review_commitment()?)
            || !record.stages.contains(&stage.review_commitment()?)
        {
            return Err(Error::Denied);
        }
        Ok(record)
    }
}

pub(super) fn checked_book(
    tx: &Transaction<'_>, ledger: &Ledger<'_>, head: Head, a: &Assignment<'_>,
    receipt: Option<&PieceReceipt>,
) -> Result<()> {
    if tx.is_autocommit()
        || tx.query_row("PRAGMA read_uncommitted", [], |row| row.get::<_, i64>(0)).ok() != Some(0)
    {
        return Err(Error::Denied);
    }
    let book = ledger.load(tx, head).map_err(|_| Error::Denied)?;
    let index = book.position(a).map_err(|_| Error::Denied)?;
    let state = &book.rows[index].state;
    let Some(receipt) = receipt else {
        return match state {
            Status::Available | Status::Reserved | Status::Settled(_) => Ok(()),
            Status::Unknown => Err(Error::Denied),
        };
    };
    let Status::Settled(batch) = state else { return Err(Error::Denied); };
    // Reconstruct invariant fields only from the authenticated assignment.
    // Validate the payload digest, cost and both variable receipt fields.
    let actual = batch.open(a.stage).map_err(|_| Error::Denied)?.receipt;
    delivery::check_receipt(a.stage.admission, &actual)?;
    delivery::check_receipt(a.stage.admission, receipt)?;
    if actual.result_digest != receipt.result_digest || actual.usage != receipt.usage {
        return Err(Error::Denied);
    }
    Ok(())
}

impl<N: Native, C: SeriesCustody> SeriesOwner for Authenticated<'_, '_, N, C> {
    fn now(&self) -> Result<u64> {
        self.native.current(self.assignment).map_err(|_| Error::Denied)
    }

    fn current(&self, tx: &Transaction<'_>, stage: &Stage<'_>, vault: &Vault<'_>)
        -> Result<Option<Access>>
    {
        let record = self.live(stage)?;
        if &record.source != vault.scope || record.partition != vault.partition
            || record.memory_head != vault.head || record.wrapping_pin == [0; 32]
            || vault.key.public_wrap_pin() != Some(record.wrapping_pin)
            || self.ledger.key.public_wrap_pin().is_none_or(|pin|
                pin == [0; 32] || pin == record.wrapping_pin)
        {
            return Err(Error::Denied);
        }
        checked_book(tx, self.ledger, record.book, self.assignment, None)?;
        let after = self.live(stage)?;
        if after.access != record.access || after.book != record.book {
            return Err(Error::Denied);
        }
        Ok(Some(record.access))
    }

    fn disclosure(&self, _: &Transaction<'_>, stage: &Stage<'_>, access: &Access)
        -> Result<(Frontier, Option<Link>)>
    {
        let record = self.live(stage)?;
        if &record.access != access { return Err(Error::Denied); }
        Ok((record.frontier, record.prior))
    }

    fn authenticate(
        &self, tx: &Transaction<'_>, stage: &Stage<'_>, access: &Access,
        settled: &Settlement<'_>, commitments: &[Digest],
    ) -> Result<()> {
        let record = self.live(stage)?;
        let sync: i64 = tx.query_row("PRAGMA main.synchronous", [], |row| row.get(0))
            .map_err(|_| Error::Denied)?;
        let mode: String = tx.query_row("PRAGMA main.journal_mode", [], |row| row.get(0))
            .map_err(|_| Error::Denied)?;
        if !self.settled || sync < 2 || !matches!(mode.as_str(), "delete" | "truncate" | "persist" | "wal")
            || !access.retain_reviewed || &record.access != access || record.prior.is_some()
            || stage.review_commitment()? != self.assignment.stage.review_commitment()?
            || settled.result_digest != settled.receipt.result_digest
            || commitments.is_empty() || record.facts.as_slice() != commitments
        {
            return Err(Error::Denied);
        }
        checked_book(tx, self.ledger, record.book, self.assignment, Some(settled.receipt))?;
        let after = self.live(stage)?;
        if after.access != record.access || after.book != record.book || after.facts != record.facts {
            return Err(Error::Denied);
        }
        Ok(())
    }
}

/// One synchronous owner review, borrowed only for the settlement call.
/// original_run is the existing native source view. Never journal or
/// transport it. Each assertion retains its own independent stage grant.
pub struct Publication<'a> {
    pub original_run: &'a str,
    pub slots: &'a [SourceSlot],
    pub facts: Vec<crate::ReviewedFact<'a>>,
}

impl<N: Native, C: SeriesCustody> Managed<'_, '_, N, C> {
    /// Invoked by the installed gateway after Dispatch::Committed and
    /// before one-shot reopen. A provider cannot construct a Commit.
    pub fn retain_series(
        &mut self, key: &dyn harw_secrets::DekWrapper, commit: &Commit,
        page: &crate::page::LivePage<'_>, review: Publication<'_>,
        current: impl FnOnce(&Access, MemoryHead, MemoryHead) -> bool,
    ) -> Result<(Access, MemoryHead, MemoryHead)> {
        let receipt = commit.receipt();
        self.with_series(key, |tx, stage, vault, lease| {
            let access = lease.approved;
            let admission = stage.admission;
            let slots = review.slots;
            let approval = harw_translation_memory::review::Approval {
                job: stage.job, request: &admission.request, projection: admission.projection,
                grant_epoch: admission.grant_epoch, slots,
            };
            let settled = Settlement {
                receipt, claim_epoch: stage.claim_epoch, grant_epoch: admission.grant_epoch,
                result_digest: receipt.result_digest, live_slots: slots,
                original_run: review.original_run,
            };
            let next = stage.confirm_series_reviewed(
                tx, vault, lease, lease.owner.now()?, &approval, &settled, page, review.facts,
                |_, _, before, after| {
                    if current(&access, before, after) { Ok(()) } else { Err(Error::Denied) }
                },
            )?;
            Ok((access, vault.head, next))
        })
    }
}
