//! Private leaf for the checkpoint owner. All handles come from its sealed store.
pub(super) mod graph;
pub(super) mod hints;
pub(super) mod job;
pub(super) mod publication;
pub(super) mod slot;
pub(super) mod summary;

use harw_job_runtime::{JobClaim, JobOutcome, JobScope, StoredJob};
use harw_types::ContentDigest;
use jiff::Timestamp;
use job::{Handle, Staged};
use publication::{Base, Candidate};
use summary::{ClosedBlock, DerivedDataSummary};

pub(super) struct Work<'a> {
    pub(super) claim: &'a JobClaim,
    pub(super) expected: &'a JobScope,
    pub(super) request: Handle,
    // Both random handles are reserved privately before dispatch.
    // The receipt becomes resolvable only on successful sealed staging.
    pub(super) receipt: Handle,
    pub(super) base: Base,
    pub(super) graph: &'a graph::Graph,
    pub(super) spans: &'a [graph::ReleasedSpan],
    pub(super) bytes: usize,
    pub(super) tokens: usize,
}

pub(super) enum Stop {
    Refused,
    Summary(summary::Error),
    // Private owner reconciliation only. Never serialize in a general failure.
    Reconcile(Handle),
}

pub(super) enum StageWrite { Absent, Sealed, Uncertain }

fn after_write(
    receipt: Handle, write: StageWrite, current: impl FnOnce() -> bool,
) -> Result<(), Stop> {
    match write {
        StageWrite::Absent => Err(Stop::Refused),
        StageWrite::Sealed if current() => Ok(()),
        StageWrite::Sealed | StageWrite::Uncertain => Err(Stop::Reconcile(receipt)),
    }
}

// The caller holds a bounded release for the exact authorized input manifest.
// No queue, authority, store lock or claim is retained across an await here.
// Resolve the request in the original owner store at each check. The returned
// Base must come from that authenticated admission, never from this Work.
// Persist must recheck the release while atomically sealing this exact stage.
pub(super) fn prepare_stage(
    work: Work<'_>,
    blocks: &[ClosedBlock<'_>],
    refresh: impl Fn(Handle) -> Option<(StoredJob, Timestamp, Base)>,
    measure: impl Fn(&str) -> Option<usize>,
    cancelled: impl Fn() -> bool,
    persist: impl FnOnce(&Staged, &DerivedDataSummary) -> StageWrite,
) -> Result<JobOutcome, Stop> {
    let check = || {
        if cancelled() { return None; }
        let (record, now, admitted) = refresh(work.request)?;
        if admitted != work.base { return None; }
        job::running_attempt(&record, work.claim, work.expected, work.request, now)
    };
    let attempt = check().ok_or(Stop::Refused)?;
    let base = work.base;
    if work.graph.bind_prefix(base.scope, base.policy, base.prefix, base.covered,
                              work.spans, blocks) != Some(base.evidence)
    { return Err(Stop::Refused); }
    let result = summary::summarize(blocks, work.bytes, work.tokens, measure, &cancelled)
        .map_err(Stop::Summary)?;
    let input_bytes = blocks.iter().try_fold(0_usize, |n, b| n.checked_add(b.text.len()))
        .ok_or(Stop::Refused)?;
    if result.body.len() >= input_bytes || check() != Some(attempt)
        || work.base.covered <= work.base.previous_covered
    { return Err(Stop::Refused); }
    let stage = Staged {
        work: work.claim.job.id.clone(),
        scope: work.expected.clone(),
        epoch: work.claim.token.epoch,
        request: work.request,
        receipt: work.receipt,
        candidate: Candidate { base: work.base, attempt,
            body: ContentDigest::of(result.body.as_bytes()) },
    };
    let outcome = stage.outcome().ok_or(Stop::Refused)?;
    let write = persist(&stage, &result);
    after_write(stage.receipt, write, || check() == Some(attempt))?;
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_after_persist_keeps_exact_receipt_for_recovery() {
        let receipt = Handle([3; 32]);
        let stopped = after_write(receipt, StageWrite::Sealed, || false);
        assert!(matches!(stopped, Err(Stop::Reconcile(h)) if h == receipt));
        assert!(after_write(receipt, StageWrite::Sealed, || true).is_ok());
    }

    #[test]
    fn uncertain_write_never_reports_success() {
        let receipt = Handle([4; 32]);
        let unknown = after_write(receipt, StageWrite::Uncertain, || true);
        assert!(matches!(unknown, Err(Stop::Reconcile(h)) if h == receipt));
        let absent = after_write(receipt, StageWrite::Absent, || true);
        assert!(matches!(absent, Err(Stop::Refused)));
    }
}
