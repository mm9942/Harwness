//! Match the original committed bridge outcome to a freshly opened owner row.
//! These values are local correlation only. They grant no custody or access.
use super::{Admission, Cost, Error, Outcome, PieceReceipt, Stage, VerifiedOutput};
use crate::delivery::{Delivery, Payload, check_receipt};
use harw_app_adapter::private_job::{Charge, Value};
use harw_job_core::JobClaim;
use harw_protocol::app_adapter::page::PageBatch;
use zeroize::Zeroizing;

#[derive(Default)]
pub(super) struct Attempt {
    pub(super) entered: bool,
    settled: Option<(u64, Cost, JobClaim, Admission)>,
}

impl Attempt {
    pub(super) fn record(&mut self, claim: &JobClaim, admission: &Admission, output: &VerifiedOutput) -> Result<(), Error> {
        let Value::ValidatedBatchRef(id) = &output.result.bounded_value else {
            return Err(Error::Unknown);
        };
        if *id == 0 || self.settled.is_some() || !self.entered {
            return Err(Error::Unknown);
        }
        self.settled = Some((*id, output.actual, claim.clone(), admission.clone()));
        Ok(())
    }

    pub(super) fn finish(self, result: Result<Outcome, Error>) -> Dispatch {
        match (self.entered, self.settled, result) {
            // A fresh Bridge reports AckUnknown even when our own guard
            // refuses reserve before crossing into the owner. Only this
            // attempt's entry flag can distinguish that local refusal.
            (false, None, Err(_) | Ok(Outcome::AckUnknown)) => Dispatch::Refused,
            (true, Some((batch, actual, claim, admission)), Ok(Outcome::Committed(receipt))) => {
                Dispatch::Committed(Box::new(Commit { batch, actual, receipt, claim, admission }))
            }
            // Includes an owner write followed by lost final authorization.
            // Do not infer success from the earlier settlement callback.
            _ => Dispatch::Reconcile,
        }
    }
}

#[must_use]
pub enum Dispatch {
    Refused,
    Reconcile,
    Committed(Box<Commit>),
}

pub struct Commit {
    claim: JobClaim,
    admission: Admission,
    batch: u64,
    actual: Cost,
    receipt: PieceReceipt,
}

/// From the authenticated owner transaction after verifying the assignment,
/// journal incarnation, exact allocation and revision. Never deserialize this
/// from an app, a provider or a status response.
pub struct Readback {
    pub receipt: PieceReceipt,
    pub output: VerifiedOutput,
    pub value: Opened,
}

pub enum Opened {
    Literal(Zeroizing<String>),
    Page(PageBatch),
}

impl Commit {
    #[must_use]
    pub fn receipt(&self) -> &PieceReceipt { &self.receipt }

    #[must_use]
    pub fn batch(&self) -> u64 { self.batch }

    fn check(&self, stage: &Stage<'_>, row: &Readback) -> Result<(), Error> {
        let admission = stage.admission;
        if &self.admission != admission { return Err(Error::Stale); }
        // check_commit pins all operation, claim, projection, attempt,
        // dependency and execution fields. Check the variable result too.
        for receipt in [&self.receipt, &row.receipt] {
            check_receipt(admission, receipt).map_err(|_| Error::Stale)?;
            if receipt.result_digest != row.output.digest || receipt.usage != Some(self.actual.tokens) {
                return Err(Error::Stale);
            }
        }
        let value = &row.output.result;
        value.validate(&admission.request)?;
        if value.charge_state != Charge::Reported || value.usage != Some(self.actual.tokens)
            || row.output.actual != self.actual || self.actual.micros > admission.ceiling.micros
            || !matches!(&value.bounded_value, Value::ValidatedBatchRef(id) if *id == self.batch)
        {
            return Err(Error::Stale);
        }
        Ok(())
    }

    /// Open only this batch. The publisher still checks the live job, owner
    /// fence, approved binding, recipient, digest, claim and wall deadline.
    pub fn deliver<T>(
        self, stage: &Stage<'_>, claim: &JobClaim, binding: [u8; 32], recipient: [u8; 32],
        row: Readback, publish: impl FnOnce(Delivery<'_>) -> Result<T, Error>,
    ) -> Result<T, Error> {
        self.check(stage, &row)?;
        if &self.claim != claim || claim.token.epoch != self.receipt.claim_epoch || claim.token.epoch != stage.claim_epoch
            || claim.job.id != claim.token.work_id || !claim.lease.matches_token(&claim.token)
            || binding == [0; 32] || recipient == [0; 32]
        {
            return Err(Error::Stale);
        }
        let payload = match row.value {
            Opened::Literal(ref text) if stage.page.is_none() => {
                if text.len() > 8192 || *blake3::hash(text.as_bytes()).as_bytes() != row.output.digest {
                    return Err(Error::Stale);
                }
                Payload::Single(text.as_str())
            }
            Opened::Page(batch) => {
                let page = stage.page.ok_or(Error::Stale)?;
                let settled = page.open_settled(stage.admission, &row.output, |id| {
                    if id != self.batch { return Err(crate::MemoryError::Denied); }
                    Ok(batch)
                }).map_err(|_| Error::Stale)?;
                Payload::Page(settled)
            }
            _ => return Err(Error::Stale),
        };
        publish(Delivery { claim, binding, recipient, receipt: &self.receipt, payload })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_refusal_is_ambiguous_after_entering_reserve() {
        assert!(matches!(Attempt::default().finish(Err(Error::Denied)), Dispatch::Refused));
        assert!(matches!(Attempt::default().finish(Ok(Outcome::AckUnknown)), Dispatch::Refused));
        let entered = Attempt { entered: true, settled: None };
        assert!(matches!(entered.finish(Err(Error::Denied)), Dispatch::Reconcile));
        let ambiguous = Attempt { entered: true, settled: None };
        assert!(matches!(ambiguous.finish(Ok(Outcome::AckUnknown)), Dispatch::Reconcile));
    }
}
