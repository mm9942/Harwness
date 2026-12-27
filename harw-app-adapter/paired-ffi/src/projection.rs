//! Authenticated page delivery. The compiler owns the active capture and
//! protected structure. No selector, URL or write capability crosses FFI.
use super::*;
use harw_app_adapter::{Dialect, Snapshot};
use harw_protocol::app_adapter::page::{PageDelivery, PageProjection};
use secrecy::ExposeSecret;

pub type ObservePage = Box<dyn Fn() -> Option<(PageProjection, Snapshot)> + Send + Sync>;

/// Native package supplies a fresh projection and source from the same visit,
/// including the live reviewed route, group and context. No Kotlin constructor.
pub struct PageApproval {
    pub(super) binding: [u8; 32],
    pub(super) reviewed: PageProjection,
    observe: ObservePage,
}

impl PageApproval {
    /// Use only the page from authenticated owner issuance. Never derive the
    /// expected page from the delivered result or a caller-supplied page.
    pub fn from_issued(binding: [u8; 32], reviewed: PageProjection,
        observe: impl Fn() -> Option<(PageProjection, Snapshot)> + Send + Sync + 'static,
    ) -> Option<Self> {
        if binding == [0; 32] || !reviewed.valid() { return None; }
        let approval = Self { binding, reviewed, observe: Box::new(observe) };
        approval.current().then_some(approval)
    }

    pub(super) fn current(&self) -> bool {
        let Some((live, capture)) = (self.observe)() else { return false; };
        let source = capture.source;
        source.dialect == Dialect::Browser && live == self.reviewed
            && self.reviewed.matches_source(source.document, source.revision,
                capture.slots.iter().map(|s| (s.id, s.text.as_str())))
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

#[uniffi::export]
impl PairedJob {
    /// One whole validated batch. The receiving compiler must still recheck
    /// its private live node bindings on its own commit thread.
    pub async fn resolve_page(&self) -> PageResult {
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
        let Ok(body) = serde_json::from_slice::<PageDelivery>(clear.expose_secret())
            else { return PageResult::Invalid; };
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
}
