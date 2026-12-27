//! Adapter projection for one approved browser page piece. No URL, DOM
//! selector, markup or app-selected target enters model output.
use harw_app_adapter::{Dialect, Snapshot, private_job::{Charge, Role, Value}};
use harw_app_adapter_host::{Admission, VerifiedOutput};
use harw_protocol::app_adapter::page::{Literal, PageBatch, PageProjection};
use harw_translation_memory::{Error, Result};

#[derive(PartialEq, Eq)]
pub struct ReviewedPage(PageProjection);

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
        let page = Self(approved.clone());
        page.check(admission)?;
        Ok(page)
    }

    #[must_use]
    pub fn projection(&self) -> &PageProjection { &self.0 }

    pub(super) fn check(&self, admission: &Admission) -> Result<()> {
        let p = &self.0;
        let r = &admission.request;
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
