//! A committed receipt is stored as its pinned assignment plus the variable
//! fields. Reconstruct only after matching every invariant to the live stage.
use super::*;
use harw_protocol::app_adapter::page::PageBatch;
use zeroize::Zeroize;

#[derive(Serialize, Deserialize)]
pub(super) struct Batch {
    pub(super) id: u64,
    digest: Digest,
    tokens: u64,
    micros: u64,
    payload: String,
}

impl Drop for Batch {
    fn drop(&mut self) {
        self.payload.zeroize();
    }
}

impl Batch {
    pub(super) fn checked(
        stage: &Stage<'_>, receipt: &PieceReceipt, output: &VerifiedOutput, value: Opened,
    ) -> Result<Self, Error> {
        let a = stage.admission;
        crate::delivery::check_receipt(a, receipt).map_err(|_| Error::Denied)?;
        output.result.validate(&a.request)?;
        let Value::ValidatedBatchRef(id) = &output.result.bounded_value else {
            return Err(Error::Denied);
        };
        if receipt.result_digest != output.digest || receipt.usage != Some(output.actual.tokens)
            || output.result.usage != receipt.usage || output.result.charge_state != Charge::Reported
            || output.actual.micros > a.ceiling.micros
        {
            return Err(Error::Denied);
        }
        let payload = match (stage.page, value) {
            (None, Opened::Literal(text)) => {
                if text.trim().is_empty() || text.len() > 8192
                    || text.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
                    || *blake3::hash(text.as_bytes()).as_bytes() != output.digest
                {
                    return Err(Error::Denied);
                }
                text.as_str().to_owned()
            }
            (Some(page), Opened::Page(batch)) => {
                if &batch.page != page.projection() || batch.digest() != Some(output.digest) {
                    return Err(Error::Stale);
                }
                serde_json::to_string(&batch).map_err(|_| Error::Invalid)?
            }
            _ => return Err(Error::Denied),
        };
        Ok(Self {
            id: *id, digest: output.digest, tokens: output.actual.tokens,
            micros: output.actual.micros, payload,
        })
    }

    pub(super) fn open(&self, stage: &Stage<'_>) -> Result<Readback, Error> {
        let a = stage.admission;
        let r = &a.request;
        let receipt = PieceReceipt {
            job_ref: r.job_ref, piece_ref: r.piece_ref, operation_id: r.operation_id,
            attempt_id: r.budget_reservation.attempt, claim_epoch: r.claim_epoch,
            dependency_digest: r.dependency_stamps,
            execution_digest: r.budget_reservation.resolution,
            projection_digest: a.projection, result_digest: self.digest,
            usage: Some(self.tokens), charge_state: Charge::Reported, state: State::Committed,
        };
        crate::delivery::check_receipt(a, &receipt).map_err(|_| Error::Stale)?;
        if self.micros > a.ceiling.micros { return Err(Error::Stale); }
        let output = VerifiedOutput {
            digest: self.digest,
            actual: Cost { tokens: self.tokens, micros: self.micros },
            result: StageResult {
                operation_id: r.operation_id, status: State::Verified,
                bounded_value: Value::ValidatedBatchRef(self.id),
                witnesses: vec![r.piece_ref],
                actual_resolution_stamp: Some(r.budget_reservation.resolution),
                usage: receipt.usage, charge_state: Charge::Reported,
            },
        };
        output.result.validate(r)?;
        let value = if let Some(page) = stage.page {
            let batch: PageBatch = serde_json::from_str(&self.payload).map_err(|_| Error::Stale)?;
            if &batch.page != page.projection() || batch.digest() != Some(self.digest) {
                return Err(Error::Stale);
            }
            Opened::Page(batch)
        } else {
            if *blake3::hash(self.payload.as_bytes()).as_bytes() != self.digest {
                return Err(Error::Stale);
            }
            Opened::Literal(Zeroizing::new(self.payload.clone()))
        };
        Ok(Readback { receipt, output, value })
    }
}
