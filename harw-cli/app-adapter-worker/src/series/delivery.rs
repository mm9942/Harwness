//! Private series publication. No IPC constructor. The sealed SeriesOwner
//! checks the live grant in the same transaction as the assignment ledger.
use super::{LivePage, SeriesLease, Stage, Transaction, Vault};
use crate::{
    ExecutionError, delivery::{SealedDelivery, check_receipt},
    execution::{owner::{Domain, Head, Reopened}, settlement::Commit},
};
use harw_job_core::JobClaim;
use harw_job_store::FsJobRecordStore;
use harw_protocol::app_adapter::SealedReceipt;
use harw_protocol::app_adapter::series::delivery::Review;
use harw_secrets::DekWrapper;
use harw_translation_memory::{Error, Result};

/// Single-use link to the actual committed bridge attempt. No Clone or serde.
pub struct ReviewedSettlement {
    review: Review,
    stage: [u8; 32],
    commit: Commit,
}

impl Stage<'_> {
    /// Inside Managed::with_series after settlement, before owner.reopen().
    /// The protected execution journal must supply the exact record of the
    /// hints used by this invocation. No observation or app request can stand
    /// in for this journal. The receiver independently requires that same proof.
    pub fn admit_reviewed_page(
        &self, tx: &Transaction<'_>, vault: &Vault<'_>, lease: &SeriesLease<'_>,
        live: &LivePage<'_>, review: Review, commit: Commit,
    ) -> Result<ReviewedSettlement> {
        self.check(lease.owner.now()?)?;
        lease.check(tx, self, vault)?;
        self.page.ok_or(Error::Denied)?.check_live(live)?;
        check_receipt(self.admission, commit.receipt())?;
        if !review.valid() || review.access != lease.approved
            || &review.page != live.projection || review.reader != live.reader
            || commit.receipt().claim_epoch != self.claim_epoch
        {
            return Err(Error::Denied);
        }
        let stage = self.review_commitment()?;
        lease.check(tx, self, vault)?;
        Ok(ReviewedSettlement { review, stage, commit })
    }
}

/// The issuer must commit under its existing membership and grant fences.
/// Keep the exact receipt available to the protected execution journal only
/// after the job store acknowledged the same envelope.
pub struct PendingPage<'a> {
    sealed: SealedDelivery<'a>,
    review: Review,
    result: [u8; 32],
}

pub struct Published {
    review: Review,
    receipt: SealedReceipt,
    result: [u8; 32],
}

impl PendingPage<'_> {
    pub fn commit(
        self, store: &FsJobRecordStore, current: impl FnOnce() -> Result<u64>,
    ) -> Result<Published> {
        let receipt = self.sealed.receipt()?;
        self.sealed.commit(store, current)?;
        Ok(Published { review: self.review, receipt, result: self.result })
    }
}

impl Published {
    #[must_use]
    pub fn into_parts(self) -> (Review, SealedReceipt, [u8; 32]) {
        (self.review, self.receipt, self.result)
    }
}

impl ReviewedSettlement {
    /// Consume the protected readback and original Commit together. Run only
    /// inside the issuer's membership/claim publication path. The callback
    /// must pin the returned checkpoint and recheck the live approval in
    /// PendingPage::commit, including the visit and execution journal.
    pub fn deliver(
        self, row: Reopened, stage: &Stage<'_>, claim: &JobClaim,
        wrapper: &dyn DekWrapper, now: u64,
        publish: impl FnOnce(PendingPage<'_>, Domain, Head) -> std::result::Result<Published, ExecutionError>,
    ) -> std::result::Result<Published, ExecutionError> {
        let Self { review, stage: expected, commit } = self;
        if stage.review_commitment().ok() != Some(expected) || claim.job.id != review.job {
            return Err(ExecutionError::Stale);
        }
        let result = commit.receipt().result_digest;
        row.deliver(commit, stage, claim, review.access.session, review.recipient,
            |output, domain, head| {
                let sealed = stage.seal_for(output, wrapper, now, Some(&review))
                    .map_err(|_| ExecutionError::Denied)?;
                let digest = sealed.receipt().map_err(|_| ExecutionError::Denied)?.digest;
                let published = publish(PendingPage { sealed, review, result }, domain, head)?;
                if published.receipt.digest != digest { return Err(ExecutionError::Stale); }
                Ok(published)
            })
    }
}
