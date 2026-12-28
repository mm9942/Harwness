//! Owner-only UniFFI capability. No exported factory, approval callback,
//! raw source, provider handle or caller-selected issuer.
use super::{Arc, Digest, Disclosure, Handoff, Ordering, PageResult};
use std::sync::{Mutex, atomic::AtomicBool};

#[derive(uniffi::Record)]
pub struct ReviewedSeriesLiteral {
    pub id: u64,
    pub text: String,
}

#[derive(uniffi::Record)]
pub struct ReviewedSeriesPage {
    pub result: Vec<u8>,
    pub slots: Vec<ReviewedSeriesLiteral>,
}

#[derive(uniffi::Object)]
pub struct MobileSeriesResolve {
    handoff: Arc<Handoff>,
    reference: u64,
    correlation: String,
    sequence: u64,
    receipt: Digest,
    used: AtomicBool,
    released: Mutex<Option<Disclosure>>,
}

impl MobileSeriesResolve {
    /// Trusted installer only, after RESULT and separate RESOLVE approval.
    /// The same owner must still consume the InstallationChallenge at signing.
    pub(crate) fn arm(
        handoff: Arc<Handoff>, sequence: u64,
    ) -> Option<Arc<Self>> {
        if handoff.armed.swap(true, Ordering::AcqRel) { return None; }
        let mut retire = super::Retire(Some(handoff.read.clone()));
        let reference = handoff.reference;
        if reference == 0 || sequence == 0 || sequence > i64::MAX as u64
            || !handoff.current() || handoff.read.state.load(Ordering::Acquire) != super::TAKEN
        { return None; }
        let r = &handoff.read.review;
        let settled = handoff.read.owner.settled()?;
        let epoch = r.access.claim_epoch;
        let receipt = settled.receipt.digest;
        if !settled.matches(r, epoch, receipt)
            || !handoff.job.page_is_current(r.page.document, r.page.revision, epoch, receipt.to_vec())
            || !handoff.current()
        { return None; }
        // Same public rendezvous as prepare_reviewed_job. No binding leaves Rust.
        let mut h = blake3::Hasher::new_derive_key("harwness.paired.foreground-job.v1");
        h.update(&r.association);
        h.update(&r.access.session);
        h.update(&reference.to_be_bytes());
        retire.0 = None;
        Some(Arc::new(Self {
            handoff, reference, correlation: hex::encode(h.finalize().as_bytes()),
            sequence, receipt, used: AtomicBool::new(false), released: Mutex::new(None),
        }))
    }
}

#[uniffi::export]
impl MobileSeriesResolve {
    /// Arguments can only narrow the immutable native action.
    pub async fn resolve_once(
        &self, reference: u64, correlation: String, sequence: u64, document: u64,
        revision: u64, epoch: u64, receipt: Vec<u8>,
    ) -> Option<ReviewedSeriesPage> {
        if self.used.swap(true, Ordering::AcqRel) { return None; }
        let page = &self.handoff.read.review.page;
        if reference != self.reference || correlation != self.correlation || sequence != self.sequence
            || document != page.document || revision != page.revision
            || epoch != self.handoff.read.review.access.claim_epoch
            || receipt.as_slice() != self.receipt.as_slice()
        {
            self.retire_resolve();
            return None;
        }
        let mut guard = self.handoff.resolve(epoch, self.receipt).await?;
        let PageResult::Ready { slots, result_digest, .. } = guard.take_page()? else {
            return None;
        };
        let page = ReviewedSeriesPage {
            result: result_digest,
            slots: slots.into_iter().map(|s| ReviewedSeriesLiteral { id: s.id, text: s.text }).collect(),
        };
        *self.released.try_lock().ok()? = Some(guard);
        self.disclosure_current().then_some(page)
    }

    pub fn disclosure_current(&self) -> bool {
        let valid = self.released.try_lock().is_ok_and(|slot|
            slot.as_ref().is_some_and(Disclosure::current));
        if !valid { self.handoff.revoke(); }
        valid
    }

    pub fn retire_resolve(&self) {
        self.handoff.revoke();
        if let Ok(mut slot) = self.released.try_lock() { slot.take(); }
    }
}

impl Drop for MobileSeriesResolve {
    fn drop(&mut self) { self.retire_resolve(); }
}
