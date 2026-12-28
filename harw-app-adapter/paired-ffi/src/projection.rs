//! Authenticated page delivery. The compiler owns the active capture and
//! protected structure. No selector, URL or write capability crosses FFI.
use super::*;
use harw_app_adapter::{Dialect, Snapshot};
use harw_protocol::app_adapter::page::{PageDelivery, PageProjection, ReaderPiece};
use harw_protocol::app_adapter::{SealedReceipt, series::delivery::{Review, ReviewedPage}};
use secrecy::ExposeSecret;

/// Native observations only. Reader coordinates are frozen before approval
/// and re-read from the current import, never inferred from returned text.
pub enum ObservePage {
    Browser(Box<dyn Fn() -> Option<(PageProjection, Snapshot)> + Send + Sync>),
    Reader {
        approved: ReaderPiece,
        capture: Box<dyn Fn() -> Option<(PageProjection, ReaderPiece, Snapshot)> + Send + Sync>,
    },
}

/// Native package supplies a fresh projection and source from the same visit,
/// including the live reviewed route, group and context. No Kotlin constructor.
pub struct PageApproval {
    pub(super) binding: [u8; 32],
    pub(super) reviewed: PageProjection,
    observe: ObservePage,
    retired: AtomicBool,
}

impl PageApproval {
    /// Use only the page from authenticated owner issuance. Never derive the
    /// expected page from the delivered result or a caller-supplied page.
    pub fn from_issued(binding: [u8; 32], reviewed: PageProjection,
        observe: impl Fn() -> Option<(PageProjection, Snapshot)> + Send + Sync + 'static,
    ) -> Option<Self> {
        Self::from_observer(binding, reviewed, ObservePage::Browser(Box::new(observe)))
    }

    pub fn from_observer(binding: [u8; 32], reviewed: PageProjection,
                         observe: ObservePage) -> Option<Self> {
        if binding == [0; 32] || !reviewed.valid() { return None; }
        let approval = Self { binding, reviewed, observe, retired: AtomicBool::new(false) };
        approval.current().then_some(approval)
    }

    pub(super) fn current(&self) -> bool {
        if self.retired.load(Ordering::Acquire) { return false; }
        let valid = match &self.observe {
            ObservePage::Browser(capture) => capture().is_some_and(|(live, snapshot)| {
                let s = snapshot.source;
                s.dialect == Dialect::Browser && live == self.reviewed
                    && self.reviewed.matches_source(s.document, s.revision,
                        snapshot.slots.iter().map(|slot| (slot.id, slot.text.as_str())))
            }),
            ObservePage::Reader { approved, capture } =>
                capture().is_some_and(|(live, piece, snapshot)| {
                    let s = snapshot.source;
                    s.dialect == Dialect::Reader && &piece == approved && live == self.reviewed
                        && self.reviewed.matches_reader_source(&piece, s.document, s.revision,
                            snapshot.slots.iter().map(|slot| (slot.id, slot.text.as_str())))
                }),
        };
        if !valid { self.retired.store(true, Ordering::Release); }
        valid && !self.retired.load(Ordering::Acquire)
    }
}

#[derive(uniffi::Record)]
pub struct DeliveredLiteral {
    pub id: u64,
    pub text: String,
}

#[derive(uniffi::Enum)]
pub enum PageResult {
    Ready {
        document: u64, revision: u64, epoch: u64,
        receipt_digest: Vec<u8>, result_digest: Vec<u8>,
        slots: Vec<DeliveredLiteral>,
    },
    Denied, Revoked, Stale, Invalid, Unavailable,
}

impl PairedJob {
    /// Native-only comparison for a first-issue page. No new lookup,
    /// grant, signing action or plaintext projection.
    #[must_use]
    pub fn matches_series_review(
        &self, job: &WorkId, binding: [u8; 32],
        expected: &PageProjection, reader: Option<ReaderPiece>, recipient: [u8; 32],
    ) -> bool {
        let Some(page) = &self.rights.page else { return false; };
        let same_capture = match &page.observe {
            ObservePage::Browser(_) => reader.is_none(),
            ObservePage::Reader { approved, .. } => reader == Some(*approved),
        };
        same_capture && &page.reviewed == expected && job == &self.job
            && binding == self.binding && binding == page.binding
            && recipient != [0; 32] && self.rights.recipient_pin == Some(recipient)
            && self.rights.literal_slot.is_none() && self.vault.slot().is_none()
            && self.rights.submit.is_some() && self.allowed(&self.rights.result)
            && self.vault.page() == Some(expected) && page.current()
            && self.allowed(&self.rights.resolve)
    }
}

#[uniffi::export]
impl PairedJob {
    /// Recheck on the same job after an asynchronous UI handoff. Retain the
    /// original Ready object. This cannot validate caller-edited literals or
    /// replace the app's atomic check of its private node/anchor bindings.
    pub fn page_is_current(&self, document: u64, revision: u64, epoch: u64,
                           receipt_digest: Vec<u8>) -> bool {
        let Some(page) = &self.rights.page else { return false; };
        if document != page.reviewed.document || revision != page.reviewed.revision
            || epoch == 0 || receipt_digest.len() != 32 || page.binding != self.binding
            || self.vault.page() != Some(&page.reviewed) || !self.allowed(&self.rights.resolve)
        { return false; }
        let Some((saved, digest)) = self.vault.read().and_then(|s| s.commitment)
            else { return false; };
        saved == epoch && digest.as_slice() == receipt_digest.as_slice()
            && page.current() && self.allowed(&self.rights.resolve)
    }

    /// One whole validated batch. The receiving compiler must still recheck
    /// its private live node bindings on its own commit thread.
    pub async fn resolve_page(&self) -> PageResult {
        self.open_page(None).await
    }
}

impl PairedJob {
    /// Native only. The protected owner supplies its independent readback.
    /// The ordinary UniFFI page method cannot decode this purpose.
    pub async fn resolve_reviewed_page(
        &self, review: &Review, receipt: &SealedReceipt, result: [u8; 32],
    ) -> PageResult {
        if !review.valid() || result == [0; 32] || receipt.digest == [0; 32]
            || receipt.job != review.job || receipt.binding != review.access.session
            || receipt.epoch != review.access.claim_epoch
            || !self.matches_series_review(&review.job, review.access.session,
                &review.page, review.reader, review.recipient)
            || !self.page_is_current(review.page.document, review.page.revision,
                receipt.epoch, receipt.digest.to_vec())
        {
            return PageResult::Denied;
        }
        self.open_page(Some((review, receipt, result))).await
    }

    async fn open_page(&self, purpose: Option<(&Review, &SealedReceipt, [u8; 32])>) -> PageResult {
        let Some(page) = &self.rights.page else { return PageResult::Denied; };
        if self.rights.literal_slot.is_some() || self.vault.slot().is_some()
            || self.vault.page() != Some(&page.reviewed) || self.binding != page.binding
            || !self.allowed(&self.rights.resolve) { return PageResult::Denied; }
        if !page.current() { return PageResult::Stale; }
        let (receipt, clear) = match self.open_delivery().await {
            Ok(pair) => pair,
            Err(SlotProjection::Stale) => return PageResult::Stale,
            Err(SlotProjection::Denied) => return PageResult::Denied,
            Err(SlotProjection::Revoked) => return PageResult::Revoked,
            Err(SlotProjection::Unavailable) => return PageResult::Unavailable,
            Err(_) => return PageResult::Invalid,
        };
        let body = match purpose {
            None => serde_json::from_slice::<PageDelivery>(clear.expose_secret()).ok(),
            Some((review, expected, result)) => {
                if receipt.digest != expected.digest || receipt.epoch != expected.epoch
                    || !self.matches_series_review(&review.job, review.access.session,
                        &review.page, review.reader, review.recipient)
                { return PageResult::Stale; }
                serde_json::from_slice::<ReviewedPage>(clear.expose_secret()).ok()
                    .and_then(|sealed| review.open(sealed, &receipt))
                    .filter(|page| page.result_digest == result)
            }
        };
        let Some(body) = body else { return PageResult::Invalid; };
        if !body.matches(&receipt, &page.reviewed) { return PageResult::Invalid; }
        let slots = body.batch.slots.into_iter()
            .map(|s| DeliveredLiteral { id: s.id, text: s.text }).collect();
        if self.vault.read().and_then(|s| s.commitment) != Some((receipt.epoch, receipt.digest))
            || !page.current() { return PageResult::Stale; }
        if !self.allowed(&self.rights.resolve) { return PageResult::Revoked; }
        PageResult::Ready {
            document: page.reviewed.document, revision: page.reviewed.revision,
            epoch: receipt.epoch, receipt_digest: receipt.digest.to_vec(),
            result_digest: body.result_digest.to_vec(), slots,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_app_adapter::{SourceRef, TextSlot};
    use harw_protocol::app_adapter::page::source_digest;

    #[test]
    fn page_requires_the_original_live_browser_group() {
        let page = PageProjection {
            document: 4, revision: 8, slot_ids: vec![9, 2],
            originals: source_digest(4, 8, [(9, "A"), (2, "A")]).unwrap(),
            manifest: [1; 32], source_hash: [2; 32], protected_group: [3; 32],
            input: [4; 32], projection: [5; 32], route: [6; 32],
        };
        let check = |dialect, route, ids: [u64; 2]| {
            let mut live = page.clone();
            live.route = route;
            PageApproval::from_issued([7; 32], page.clone(), move || Some((live.clone(), Snapshot {
                source: SourceRef { dialect, document: 4, revision: 8 },
                slots: ids.iter().map(|id| TextSlot { id: *id, text: "A".into() }).collect(),
            }))).is_some()
        };
        assert!(check(Dialect::Browser, page.route, [9, 2]));
        assert!(!check(Dialect::Browser, page.route, [2, 9]));
        assert!(!check(Dialect::Browser, [8; 32], [9, 2]));
        assert!(!check(Dialect::Reader, page.route, [9, 2]));
    }

    #[test]
    fn reader_checks_occurrence_and_never_revives_an_expired_capture() {
        use harw_protocol::app_adapter::page::reader_source_digest;
        let approved = ReaderPiece {
            series: 1, work: 2, edition: 3, spine_occurrence: 0, paragraph: 0,
            utf8_range: (0, 4), chunker_version: 1,
        };
        let originals = reader_source_digest(&approved, 4, 8, [(9, "é"), (2, "é")]).unwrap();
        let page = PageProjection {
            document: 4, revision: 8, slot_ids: vec![9, 2], originals,
            manifest: [1; 32], source_hash: [2; 32], protected_group: [3; 32],
            input: [4; 32], projection: [5; 32], route: [6; 32],
        };
        let changed = Arc::new(AtomicBool::new(false));
        let flag = changed.clone();
        let live = page.clone();
        let observe = ObservePage::Reader { approved, capture: Box::new(move || {
            let mut current = approved;
            if flag.load(Ordering::Acquire) { current.spine_occurrence = 1; }
            Some((live.clone(), current, Snapshot {
                source: SourceRef { dialect: Dialect::Reader, document: 4, revision: 8 },
                slots: [9, 2].into_iter().map(|id| TextSlot { id, text: "é".into() }).collect(),
            }))
        }) };
        let grant = PageApproval::from_observer([7; 32], page.clone(), observe).unwrap();
        assert!(grant.current());
        changed.store(true, Ordering::Release);
        assert!(!grant.current());
        changed.store(false, Ordering::Release);
        assert!(!grant.current());
        let live = page.clone();
        assert!(PageApproval::from_issued([7; 32], page, move || Some((live.clone(), Snapshot {
            source: SourceRef { dialect: Dialect::Browser, document: 4, revision: 8 },
            slots: [9, 2].into_iter().map(|id| TextSlot { id, text: "é".into() }).collect(),
        }))).is_none());
    }
}
