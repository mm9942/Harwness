//! Server-only projection of curated translation facts into one authorized stage.
//! The owner opens the journal transaction and supplies the pinned head and
//! per-incarnation key. This library never starts a worker or opens a database.
#![forbid(unsafe_code)]

mod review;
pub mod series;
pub mod delivery;
pub mod page;
pub mod offer_custody;
pub mod translation;
pub use harw_translation_memory::Error as MemoryError;
pub mod execution;
pub use harw_app_adapter::Error as ExecutionError;
pub use harw_app_adapter_host::{Authority, Outcome};

use harw_app_adapter::private_job::{Digest, Frontier, JobRef, PieceRef, Purpose, Role};
use harw_app_adapter_host::Admission;
use harw_secrets::DekWrapper;
use harw_translation_memory::{
    Decision, Error, Grant, Head, Hint, Link, Memory, Result, Review, Scope, SqliteCustody,
};
use harw_translation_memory::review::{Approval, Confirmed, Settlement};
use rusqlite::Transaction;
use zeroize::Zeroizing;

/// One assertion from the owner's authenticated review journal. The frozen
/// commitment must come from that assertion's own review, never from the
/// live stage or a sibling assertion. Use Stage::fact_commitment when
/// the owner approves the exact assertion after settlement.
pub struct ReviewedFact<'a> {
    pub stage: &'a Stage<'a>,
    pub approved_commitment: Digest,
    pub slot_id: u64,
    pub review: Review,
    pub decision: Decision,
}

/// Live inputs from the authenticated worker, never deserialized from a request.
pub struct Stage<'a> {
    pub page: Option<&'a page::ReviewedPage>,
    pub admission: &'a Admission,
    pub grant: Grant<'a>,
    pub job: JobRef,
    pub claim_epoch: u64,
    pub scope: &'a Scope,
}

/// The owner must read the head independently of the encrypted payload.
/// An absent or revoked key must fail before constructing this value.
pub struct Vault<'a> {
    pub key: &'a dyn DekWrapper,
    pub partition: Digest,
    pub head: Head,
    pub scope: &'a Scope,
}

impl Stage<'_> {
    fn check(&self, now: u64) -> Result<()> {
        if !self.grant.opted_in || !self.grant.plan.retention.curated
            || self.grant.subject == 0 || self.grant.sense == 0
        {
            return Err(Error::Denied);
        }
        self.check_translation(now)
    }

    fn check_translation(&self, now: u64) -> Result<()> {
        if let Some(page) = self.page { page.check_scope(self.admission, self.scope)?; }
        let principal = &self.admission.principal;
        let request = &self.admission.request;
        let grant = &self.grant;
        if grant.plan.purpose != Purpose::TranslationOnly
            || grant.graph_revision != grant.plan.graph_revision
            || grant.scope.source_revision != request.piece_ref.source_revision
            || grant.scope.edition != request.piece_ref.edition_or_work
            || principal.owner != self.job.owner
            || grant.job != self.job || grant.target != request.piece_ref
            || grant.scope != self.scope || grant.scope.owner != principal.owner
            || grant.scope.device != principal.device || grant.scope.profile != principal.profile
            || principal.package.trim().is_empty() || principal.signing_lineage == [0; 32]
            || [principal.tenant, principal.workspace, principal.installation,
                principal.channel_epoch, self.admission.grant_epoch, principal.device, principal.profile]
                .contains(&0)
            || self.admission.projection == [0; 32] || self.admission.ceiling.tokens == 0
            || request.role != Role::Translate || grant.expires_at <= now
        {
            return Err(Error::Denied);
        }
        grant.plan.check_stage(request, self.job, self.claim_epoch, now, grant.evidence)
            .map_err(|_| Error::Stale)
    }

    /// An absent opt-in produces no hint and no custody access. A stale or
    /// unauthorized grant is an error, never a fallback to global memory.
    pub fn hint(
        &self,
        tx: &Transaction<'_>,
        vault: &Vault<'_>,
        now: u64,
        frontier: Frontier,
        link: Option<&Link>,
        original: impl FnOnce(PieceRef) -> Result<(PieceRef, Zeroizing<String>)>,
    ) -> Result<Option<Hint>> {
        if !self.grant.opted_in {
            return Ok(None);
        }
        self.check(now)?;
        if link.map_or(self.scope, |link| &link.source) != vault.scope {
            return Err(Error::Denied);
        }
        let mut custody = SqliteCustody::attach(tx, vault.partition, vault.scope.clone())?;
        let memory = Memory::new(&mut custody, vault.key, vault.scope.clone())?;
        let hint = memory.lookup(
            &self.grant, vault.head, now, self.grant.target, self.grant.subject,
            self.grant.sense, frontier, link,
        )?;
        if let Some(found) = &hint {
            let (current, run) = original(found.evidence)?;
            found.verify_source(current, &run)?;
        }
        Ok(hint)
    }

    fn check_fact_stage(&self, stage: &Stage<'_>, now: u64) -> Result<()> {
        stage.check(now)?;
        // Facts have distinct subject, sense and expiry approvals. They
        // must still refer to the settled piece's exact source history.
        if stage.page != self.page || stage.admission != self.admission || stage.scope != self.scope
            || stage.job != self.job || stage.claim_epoch != self.claim_epoch
            || stage.grant.graph_revision != self.grant.graph_revision
            || stage.grant.plan.ordered_piece_refs != self.grant.plan.ordered_piece_refs
        {
            return Err(Error::Denied);
        }
        Ok(())
    }

    /// One settled piece, one owner transaction. The owner supplies the
    /// approval manifest and independently opens the settled receipt and
    /// current source. Only a live, reviewed projection can write page facts.
    /// The owner rechecks visit and grant in publish before committing the
    /// receipt and head. A failed receipt or head CAS rolls everything back.
    pub fn confirm_reviewed(
        &self,
        mut tx: Transaction<'_>,
        vault: &Vault<'_>,
        now: u64,
        approval: &Approval<'_>,
        settled: &Settlement<'_>,
        current: &page::LivePage<'_>,
        facts: Vec<ReviewedFact<'_>>,
        publish: impl FnOnce(&Transaction<'_>, &Admission, Head, Head) -> Result<()>,
    ) -> Result<Head> {
        tx.set_drop_behavior(rusqlite::DropBehavior::Rollback);
        self.check(now)?;
        if facts.is_empty() || facts.len() > 8 {
            return Err(Error::Limit);
        }
        if self.scope != vault.scope || approval.job != self.job
            || approval.request != &self.admission.request
            || approval.grant_epoch != self.admission.grant_epoch
            || approval.projection != self.admission.projection
            || settled.claim_epoch != self.claim_epoch
        {
            return Err(Error::Denied);
        }
        let page = self.page.ok_or(Error::Denied)?;
        if approval.slots.len() > 64 || approval.slots != settled.live_slots {
            return Err(Error::Stale);
        }
        page.check_memory_source(current, approval.slots, settled.original_run)?;
        delivery::check_receipt(self.admission, settled.receipt)?;
        let mut entries = Vec::with_capacity(facts.len());
        for fact in facts {
            let stage = fact.stage;
            self.check_fact_stage(stage, now)?;
            let slot = approval.slots.iter().find(|slot| slot.id == fact.slot_id)
                .ok_or(Error::Denied)?;
            let live_commitment = stage.fact_commitment(
                settled.receipt, slot, &fact.review, &fact.decision,
            )?;
            if live_commitment != fact.approved_commitment {
                return Err(Error::Denied);
            }
            entries.push(Confirmed {
                grant: &stage.grant,
                approved_commitment: fact.approved_commitment,
                live_commitment,
                slot_id: fact.slot_id,
                review: fact.review,
                decision: fact.decision,
            });
        }
        let next = {
            let mut custody = SqliteCustody::attach(&tx, vault.partition, vault.scope.clone())?;
            let mut memory = Memory::new(&mut custody, vault.key, vault.scope.clone())?;
            memory.confirm_reviewed(vault.head, now, approval, settled, entries)?
        };
        publish(&tx, self.admission, vault.head, next)?;
        tx.commit().map_err(|_| Error::Custody)?;
        Ok(next)
    }
}

/// Proof of possession for separately reviewed installation enrollment.
pub mod installation_proof;
