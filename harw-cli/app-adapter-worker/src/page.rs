//! Adapter projection for one approved Browser or Reader piece. No URL, DOM
//! selector, markup or app-selected target enters model output.
use harw_app_adapter::{Dialect, Snapshot, SourceRef, TextSlot, private_job::{Charge, Role, Value}, translation::Scope};
use harw_app_adapter_host::{Admission, VerifiedOutput};
use harw_protocol::app_adapter::page::{Digest, Literal, PageBatch, PageProjection, ReaderPiece, offer::BrowserSourceOffer};
use zeroize::Zeroize;
use harw_translation_memory::{Error, Result};

/// Fresh compiler state supplied by the trusted owner on the current visit.
/// Never populate this from the settled batch or a caller-supplied manifest.
pub struct LivePage<'a> {
    pub snapshot: &'a Snapshot,
    pub projection: &'a PageProjection,
    pub reader: Option<ReaderPiece>,
}

#[derive(PartialEq, Eq)]
struct BrowserOfferPin { commitment:Digest,target_locale:String }

#[derive(PartialEq, Eq)]
pub struct ReviewedPage(PageProjection, Option<ReaderPiece>, Option<BrowserOfferPin>);

struct PrivateSnapshot(Snapshot);
impl Drop for PrivateSnapshot {
    fn drop(&mut self){for slot in &mut self.0.slots{slot.text.zeroize();}}
}

/// One owner-local intake of an already authenticated recipient-decrypted
/// Browser offer. The expected commitment, scope and projection must come
/// from the independent owner review; never synthesize them from the offer.
/// This does not authenticate transport or grant a model/job/URL.
pub struct ReviewedBrowserSource {
    source:PrivateSnapshot,
    page:ReviewedPage,
}

impl ReviewedBrowserSource {
    pub fn capture(
        offer:BrowserSourceOffer,expected:Digest,scope:&harw_translation_memory::Scope,
        admission:&Admission,approved:&PageProjection,
    )->Result<Self>{
        let commitment=offer.commitment();
        let target_locale=offer.target_locale().to_owned();
        let source=PrivateSnapshot(Snapshot{
            source:SourceRef{dialect:Dialect::Browser,document:offer.document(),revision:offer.revision()},
            slots:offer.into_slots().into_iter().map(|slot|TextSlot{id:slot.id,text:slot.text}).collect(),
        });
        let p=&admission.principal;
        if expected==[0;32]||expected!=commitment||!scope.valid()||scope.source_locale!="und"
            || scope.target_locale!=target_locale||scope.source_revision!=source.0.source.revision
            || scope.owner!=p.owner||scope.device!=p.device||scope.profile!=p.profile
            || scope.edition!=admission.request.piece_ref.edition_or_work{
            return Err(Error::Denied);
        }
        let mut page=ReviewedPage::capture(&source.0,admission,approved)?;
        page.2=Some(BrowserOfferPin{commitment,target_locale});
        page.check_scope(admission,scope)?;
        Ok(Self{source,page})
    }

    /// The caller still verifies the actual live foreground visit and
    /// independent owner authorization before stage dispatch/application.
    pub fn snapshot(&self)->&Snapshot{&self.source.0}
    pub fn reviewed_page(&self)->&ReviewedPage{&self.page}
}

impl ReviewedPage {
    /// The owner supplies the independently frozen compiler projection.
    /// Never infer approval by pairing arbitrary current text with a request.
    pub fn capture(
        snapshot: &Snapshot, admission: &Admission, approved: &PageProjection,
    ) -> Result<Self> {
        let source = snapshot.source;
        if source.dialect != Dialect::Browser
            || !approved.matches_source(source.document, source.revision,
                snapshot.slots.iter().map(|s| (s.id, s.text.as_str())))
        {
            return Err(Error::Denied);
        }
        let page = Self(approved.clone(), None, None);
        page.check(admission)?;
        Ok(page)
    }

    /// The owner freezes the native Reader projection independently. The
    /// reviewed admission identifies the exact imported piece, not a DOM node.
    pub fn capture_reader(
        snapshot: &Snapshot, admission: &Admission, approved: &PageProjection, scope: Scope,
    ) -> Result<Self> {
        let Scope::Reader { series, work, edition } = scope else { return Err(Error::Denied); };
        let source = snapshot.source;
        let r = admission.request.piece_ref;
        let piece = ReaderPiece {
            series, work, edition, spine_occurrence: r.chapter_or_spine_occurrence,
            paragraph: r.paragraph, utf8_range: r.utf8_range, chunker_version: r.chunker_version,
        };
        if source.dialect != Dialect::Reader
            || !approved.matches_reader_source(&piece, source.document, source.revision,
                snapshot.slots.iter().map(|s| (s.id, s.text.as_str())))
        {
            return Err(Error::Denied);
        }
        let page = Self(approved.clone(), Some(piece), None);
        page.check(admission)?;
        Ok(page)
    }

    pub(super) fn check_scope(
        &self, admission: &Admission, scope: &harw_translation_memory::Scope,
    ) -> Result<()> {
        self.check(admission)?;
        if let Some(offer)=&self.2 {
            if scope.source_locale!="und"||scope.target_locale!=offer.target_locale||
                scope.source_revision!=self.0.revision{return Err(Error::Stale);}
        }
        // Work-only memory remains work-only. A series association, when
        // granted separately, must agree with the approved Reader scope.
        if let Some(piece) = self.1 {
            if scope.work != piece.work || scope.edition != piece.edition
                || scope.source_revision != self.0.revision
                || scope.series.is_some_and(|id| id != piece.series)
            {
                return Err(Error::Stale);
            }
        }
        Ok(())
    }

    #[must_use]
    pub fn projection(&self) -> &PageProjection { &self.0 }

    pub(super) fn offer_commitment(&self)->Option<Digest>{self.2.as_ref().map(|pin|pin.commitment)}


    pub(super) fn check(&self, admission: &Admission) -> Result<()> {
        let p = &self.0;
        let r = &admission.request;
        if let Some(piece) = self.1 {
            let current = r.piece_ref;
            if piece.edition != current.edition_or_work
                || piece.spine_occurrence != current.chapter_or_spine_occurrence
                || piece.paragraph != current.paragraph || piece.utf8_range != current.utf8_range
                || piece.chunker_version != current.chunker_version
            {
                return Err(Error::Stale);
            }
        }
        if !p.valid() || r.role != Role::Translate || p.revision != r.piece_ref.source_revision
            || p.manifest != r.job_ref.manifest || p.source_hash != r.piece_ref.source_hash
            || p.protected_group != r.piece_ref.protected_group_digest
            || p.input != r.input_digest || p.projection != admission.projection
            || p.route != r.budget_reservation.resolution
        {
            return Err(Error::Stale);
        }
        Ok(())
    }

    /// Revalidate the exact source before issuing model input or accepting
    /// any result. Browser and Reader share this path, but not their digests.
    pub(super) fn check_live(&self, current: &LivePage<'_>) -> Result<()> {
        let snapshot = current.snapshot;
        let source = snapshot.source;
        if current.projection != &self.0 || current.reader != self.1 {
            return Err(Error::Stale);
        }
        let values = snapshot.slots.iter().map(|s| (s.id, s.text.as_str()));
        let matches = match (source.dialect, self.1) {
            (Dialect::Browser, None) =>
                self.0.matches_source(source.document, source.revision, values),
            (Dialect::Reader, Some(piece)) =>
                self.0.matches_reader_source(&piece, source.document, source.revision, values),
            _ => false,
        };
        if !matches { return Err(Error::Stale); }
        Ok(())
    }

    /// Tie the memory owner's absolute source ranges to the native projection.
    /// Memory independently verifies contiguous coverage and SHA-256 hashes
    /// of the original piece and each slot in the same transaction.
    pub(super) fn check_memory_source(
        &self, current: &LivePage<'_>, slots: &[harw_translation_memory::review::SourceSlot],
        original_run: &str,
    ) -> Result<()> {
        self.check_live(current)?;
        let snapshot = current.snapshot;
        if slots.len() != self.0.slot_ids.len() || snapshot.slots.len() != slots.len() {
            return Err(Error::Stale);
        }
        if !slots.iter().zip(&snapshot.slots).all(|(slot, captured)| {
            let (start, end) = slot.span;
            slot.id == captured.id
                && original_run.get(start as usize..end as usize) == Some(captured.text.as_str())
        }) {
            return Err(Error::Stale);
        }
        Ok(())
    }

    /// Assign IDs from the review only. The provider supplies literal values
    /// in order, never IDs. The owner commits batch.digest() before publication.
    pub fn bind_literals(&self, values: Vec<String>) -> Result<PageBatch> {
        if self.0.slot_ids.len() != values.len() { return Err(Error::Invalid); }
        let batch = PageBatch {
            page: self.0.clone(),
            slots: self.0.slot_ids.iter().copied().zip(values)
                .map(|(id, text)| Literal { id, text }).collect(),
        };
        batch.digest().ok_or(Error::Invalid)?;
        Ok(batch)
    }

    /// Resolve the exact settled ValidatedBatchRef under owner custody. Do
    /// this before taking job locks. The owner must still recheck at commit.
    pub fn open_settled(
        &self, admission: &Admission, output: &VerifiedOutput,
        open: impl FnOnce(u64) -> Result<PageBatch>,
    ) -> Result<SettledPage> {
        self.check(admission)?;
        output.result.validate(&admission.request).map_err(|_| Error::Denied)?;
        let Value::ValidatedBatchRef(id) = &output.result.bounded_value else {
            return Err(Error::Denied);
        };
        if *id == 0 || output.result.charge_state != Charge::Reported
            || output.result.usage != Some(output.actual.tokens)
            || output.actual.tokens > admission.ceiling.tokens
            || output.actual.micros > admission.ceiling.micros
        {
            return Err(Error::Denied);
        }
        let batch = open(*id)?;
        if batch.page != self.0 || batch.digest() != Some(output.digest) {
            return Err(Error::Stale);
        }
        Ok(SettledPage { batch, tokens: output.actual.tokens })
    }
}

pub struct SettledPage {
    pub(super) batch: PageBatch,
    pub(super) tokens: u64,
}
