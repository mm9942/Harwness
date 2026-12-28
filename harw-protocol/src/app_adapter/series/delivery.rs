//! Distinct inner payload of the existing recipient-sealed Resolve envelope.
//! Only the private commitment crosses the wire with the translated page.
//! A digest alone conveys no authority and says nothing about provider use.
use super::{Access, OwnerSelection};
use crate::app_adapter::{SealedReceipt, page::{Digest, PageDelivery, PageProjection, ReaderPiece}};
use harw_types::WorkId;
use serde::{Deserialize, Serialize};

/// Independently approved on the native owner. The provider recipient in
/// Access.document and the installation wrapping pin are distinct.
#[derive(Clone, PartialEq, Eq)]
pub struct Review {
    pub selection: OwnerSelection,
    pub access: Access,
    pub association: Digest,
    pub login_epoch: u64,
    pub visit: Digest,
    pub job: WorkId,
    pub recipient: Digest,
    pub page: PageProjection,
    pub reader: Option<ReaderPiece>,
    pub hints: Digest,
}

impl Review {
    #[must_use]
    pub fn valid(&self) -> bool {
        let a = self.access;
        !self.job.as_str().trim().is_empty()
            && self.selection.permits(&a) && !self.selection.allow_retention && !a.retain_reviewed
            && self.login_epoch != 0 && ![self.association, self.visit, self.recipient, self.hints]
                .contains(&[0; 32])
            && self.page.valid() && a.manifest == self.page.manifest
            && a.source_revision == self.page.revision && a.projection == self.page.projection
            && a.execution == self.page.route
            && self.reader.is_none_or(|p| p.series == a.series && p.work == a.work
                && p.edition == a.edition && p.utf8_range.0 < p.utf8_range.1 && p.chunker_version != 0)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewedPage {
    reviewed_series_v1: Digest,
    page: PageDelivery,
}

impl Review {
    fn key(&self, page: &PageDelivery) -> Option<Digest> {
        let a = self.access;
        if !self.valid() || page.version != 2 || page.job != self.job
            || page.binding != a.session || page.epoch != a.claim_epoch
            || page.batch.page != self.page || page.result_digest == [0; 32]
            || page.batch.digest()? != page.result_digest
        {
            return None;
        }
        // Selection mirrors Access exactly after permits(). The batch digest
        // commits to the complete projection, slot order and rendered values.
        let mut hash = blake3::Hasher::new_derive_key("harwness.series.sealed-page.v1");
        for id in [
            self.login_epoch, a.owner, a.device, a.profile, a.tenant, a.workspace,
            a.installation, a.channel_epoch, a.instance, a.project, a.series, a.work,
            a.edition, a.incarnation, a.source_revision, a.graph_revision, a.grant_epoch,
            a.job, a.operation, a.claim_epoch, a.permit_ref, a.document.review_id,
        ] { hash.update(&id.to_be_bytes()); }
        for pin in [
            self.visit, self.association, self.recipient, self.hints, a.session, a.account,
            a.manifest, a.projection, a.execution, a.context, a.document.source,
            a.document.roles, a.document.recipient, page.result_digest,
        ] { hash.update(&pin); }
        hash.update(&[u8::from(self.reader.is_some())]);
        if let Some(piece) = self.reader {
            hash.update(&piece.spine_occurrence.to_be_bytes());
            hash.update(&piece.paragraph.to_be_bytes());
            hash.update(&piece.utf8_range.0.to_be_bytes());
            hash.update(&piece.utf8_range.1.to_be_bytes());
            hash.update(&piece.chunker_version.to_be_bytes());
        }
        hash.update(self.job.as_str().as_bytes());
        Some(*hash.finalize().as_bytes())
    }

    /// Build only inside the authenticated settlement publisher.
    #[must_use]
    pub fn bind(&self, page: PageDelivery) -> Option<ReviewedPage> {
        Some(ReviewedPage { reviewed_series_v1: self.key(&page)?, page })
    }

    /// Call only after validating the recipient envelope and saved receipt.
    /// Never try the ordinary page decoder on failure.
    #[must_use]
    pub fn open(&self, sealed: ReviewedPage, receipt: &SealedReceipt) -> Option<PageDelivery> {
        if !sealed.page.matches(receipt, &self.page)
            || self.key(&sealed.page)? != sealed.reviewed_series_v1 { return None; }
        Some(sealed.page)
    }
}
