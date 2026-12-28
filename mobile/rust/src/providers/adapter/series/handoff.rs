//! Native-only adapter between one reviewed evidence reader and one protected
//! page result. No grant creation, hint RPC or alternate translation route.
use super::{SeriesValue, plain};
use harw_app_paired_ffi::{PageResult, PairedJob, lookup_registered_app};
use harw_protocol::app_adapter::{
    SealedReceipt,
    page::{Digest, PageProjection},
    series::{Access, delivery::Review},
};
#[cfg(test)]
use harw_protocol::app_adapter::{page::ReaderPiece, series::OwnerSelection};
#[cfg(test)]
use harw_types::WorkId;
use std::sync::{Arc, atomic::{AtomicU8, Ordering}};

pub(crate) mod resolve;

/// Keep this commitment in the protected journal only. Include local slot
/// IDs explicitly since the provider serializer intentionally omits them.
pub(crate) fn commitment(page: &PageProjection, values: &[SeriesValue]) -> Option<Digest> {
    if !page.valid() || !(1..=8).contains(&values.len()) { return None; }
    let label = |s: &str| s.len() <= 128 && s.trim() == s && plain(s);
    let mut hash = blake3::Hasher::new_derive_key("harwness.series.reviewed-page-hints.v1");
    hash.update(&page.originals);
    for value in values {
        let (first, second) = match value {
            SeriesValue::Term { slot, source, rendering } if label(source) && label(rendering) =>
                (*slot, None),
            SeriesValue::Relation { slot, subject, other_slot, other, .. }
                if subject != other && label(subject) && label(other) => (*slot, Some(*other_slot)),
            SeriesValue::AgeAtEvent { slot, subject, .. } if label(subject) => (*slot, None),
            _ => return None,
        };
        if !page.slot_ids.contains(&first) || second.is_some_and(|id| !page.slot_ids.contains(&id)) {
            return None;
        }
        hash.update(&first.to_be_bytes());
        hash.update(&second.unwrap_or_default().to_be_bytes());
        serde_json::to_writer(&mut hash, value).ok()?;
    }
    Some(*hash.finalize().as_bytes())
}

pub(crate) struct Settlement {
    pub review: Review,
    pub receipt: SealedReceipt,
    pub result: Digest,
}

impl Settlement {
    fn matches(&self, review: &Review, epoch: u64, digest: Digest) -> bool {
        self.review == *review && self.receipt.job == review.job
            && self.receipt.binding == review.access.session && epoch == review.access.claim_epoch
            && self.receipt.epoch == epoch && digest != [0; 32] && self.receipt.digest == digest
            && self.result != [0; 32]
    }

    fn accepts(&self, value: &PageResult) -> bool {
        let PageResult::Ready { document, revision, epoch, receipt_digest, result_digest, slots }
            = value else { return false; };
        let page = &self.review.page;
        *document == page.document && *revision == page.revision && *epoch == self.receipt.epoch
            && receipt_digest.as_slice() == self.receipt.digest.as_slice()
            && result_digest.as_slice() == self.result.as_slice()
            && slots.iter().map(|s| s.id).eq(page.slot_ids.iter().copied())
    }
}

/// Local, nonblocking projections of the protected owner. No lookup key,
/// requested scope or expected answer is passed to the implementation.
pub(crate) trait ProtectedReview: Send + Sync {
    /// Only while the original visit, opt-in, one-time consent, exact source,
    /// permission, account and role fences are live. Fail closed on contention.
    fn current(&self) -> Option<Review>;
    /// Consume the owner's one-use witnessed evidence atomically, including
    /// across repeated construction. Never return unreviewed analysis output.
    fn take(&self) -> Option<(Review, Vec<SeriesValue>)>;
    /// Independently attest the committed execution that actually used these
    /// hints. An observed RESULT, local candidate or spent intent is insufficient.
    fn settled(&self) -> Option<Settlement>;
}

const FRESH: u8 = 0;
const READING: u8 = 1;
const TAKEN: u8 = 2;
const RESOLVING: u8 = 3;
const CLOSED: u8 = 4;

pub(crate) struct Handoff {
    reference: u64,
    armed: std::sync::atomic::AtomicBool,
    job: Arc<PairedJob>,
    read: Arc<Read>,
}

struct Read {
    review: Review,
    owner: Arc<dyn ProtectedReview>,
    state: AtomicU8,
}

impl Read {
    fn open(expected: Review, owner: Arc<dyn ProtectedReview>) -> Option<Arc<Self>> {
        if !expected.valid() || owner.current()? != expected { return None; }
        Some(Arc::new(Self { review: expected, owner, state: AtomicU8::new(FRESH) }))
    }

    fn revoke(&self) { self.state.store(CLOSED, Ordering::Release); }

    fn current(&self) -> bool {
        if self.state.load(Ordering::Acquire) == CLOSED { return false; }
        if self.owner.current().as_ref() != Some(&self.review) { self.revoke(); }
        self.state.load(Ordering::Acquire) != CLOSED
    }

    fn read_once(self: &Arc<Self>) -> Option<(Access, Vec<SeriesValue>)> {
        self.state.compare_exchange(FRESH, READING, Ordering::AcqRel, Ordering::Acquire).ok()?;
        let mut guard = Retire(Some(self.clone()));
        if !self.current() { return None; }
        let (stamp, values) = self.owner.take()?;
        if stamp != self.review || commitment(&stamp.page, &values)? != stamp.hints
            || !self.current() { return None; }
        self.state.compare_exchange(READING, TAKEN, Ordering::AcqRel, Ordering::Acquire).ok()?;
        guard.0 = None;
        Some((stamp.access, values))
    }

    fn begin(self: &Arc<Self>, epoch: u64, digest: Digest) -> Option<(Retire, Settlement)> {
        self.state.compare_exchange(TAKEN, RESOLVING, Ordering::AcqRel, Ordering::Acquire).ok()?;
        let guard = Retire(Some(self.clone()));
        if !self.current() { return None; }
        let settled = self.owner.settled()?;
        (settled.matches(&self.review, epoch, digest) && self.current()).then_some((guard, settled))
    }
}

impl Handoff {
    /// The installer retains the original native reference after OPEN.
    /// This is neither a Binder argument nor a restored registration.
    pub(crate) fn open(
        expected: Review, owner: Arc<dyn ProtectedReview>, reference: u64,
    ) -> Option<Arc<Self>> {
        let read = Read::open(expected, owner)?;
        let job = lookup_registered_app(reference)?.job()?;
        let active = Arc::new(Self { reference, armed: false.into(), job, read });
        active.current().then_some(active)
    }

    pub(crate) fn revoke(&self) { self.read.revoke(); }

    pub(crate) fn current(&self) -> bool {
        let r = &self.read.review;
        if !self.read.current() || !self.job.matches_series_review(&r.job, r.access.session,
            &r.page, r.reader, r.recipient)
        {
            self.revoke();
            return false;
        }
        self.read.current()
    }

    /// Install only as the accepted visit's Snapshot.evidence. The existing
    /// series_inputs path still checks exact source anchors and analysis roles.
    pub(crate) fn evidence(self: &Arc<Self>)
        -> Arc<dyn Fn() -> Option<(Access, Vec<SeriesValue>)> + Send + Sync>
    {
        let this = self.clone();
        Arc::new(move || {
            if !this.current() { return None; }
            let values = this.read.read_once()?;
            this.current().then_some(values)
        })
    }

    /// Call inside the independently armed RESOLVE action, after RESULT has
    /// populated this job's encrypted vault. Cancellation after begin burns the try.
    async fn resolve(
        self: &Arc<Self>, epoch: u64, digest: Digest,
    ) -> Option<Disclosure> {
        let (guard, settled) = self.read.begin(epoch, digest)?;
        let page = &self.read.review.page;
        if !self.current() || !self.job.page_is_current(page.document, page.revision, epoch,
            digest.to_vec()) || !self.current() { return None; }
        let value = self.job.resolve_reviewed_page(
            &self.read.review, &settled.receipt, settled.result,
        ).await;
        if !settled.accepts(&value) { return None; }
        let disclosure = Disclosure { _guard: guard, active: self.clone(), settled, value: Some(value) };
        disclosure.current().then_some(disclosure)
    }
}

struct Retire(Option<Arc<Read>>);
impl Drop for Retire {
    fn drop(&mut self) {
        if let Some(active) = &self.0 { active.revoke(); }
    }
}

/// Keep the guard through the last owner disclosure check. Only the original
/// translated page can be moved into the existing Binder reply encoder.
pub(crate) struct Disclosure {
    _guard: Retire,
    active: Arc<Handoff>,
    settled: Settlement,
    value: Option<PageResult>,
}

impl Disclosure {
    pub(crate) fn current(&self) -> bool {
        let active = &self.active;
        let r = &active.read.review;
        let receipt = &self.settled.receipt;
        if !active.current() || !active.job.page_is_current(r.page.document, r.page.revision,
            receipt.epoch, receipt.digest.to_vec())
            || !active.read.owner.settled().is_some_and(|live|
                live.matches(r, receipt.epoch, receipt.digest) && live.result == self.settled.result)
        {
            active.revoke();
            return false;
        }
        active.current()
    }

    pub(crate) fn take_page(&mut self) -> Option<PageResult> {
        if !self.current() { return None; }
        self.value.take()
    }
}

#[cfg(test)]
mod tests;
