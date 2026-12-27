//! Server-only projection of curated translation facts into one authorized stage.
//! The owner opens the journal transaction and supplies the pinned head and
//! per-incarnation key. This library never starts a worker or opens a database.
#![forbid(unsafe_code)]

mod review;
pub mod delivery;
pub use harw_translation_memory::Error as MemoryError;
pub mod execution;
pub use harw_app_adapter::Error as ExecutionError;
pub use harw_app_adapter_host::{Authority, Outcome};

use harw_app_adapter::private_job::{Digest, Frontier, JobRef, Purpose, Role};
use harw_app_adapter_host::Admission;
use harw_secrets::DekWrapper;
use harw_translation_memory::{
    Decision, Error, Grant, Head, Hint, Link, Memory, Result, Review, Scope, SqliteCustody,
};
use rusqlite::Transaction;

/// Live inputs from the authenticated worker, never deserialized from a request.
pub struct Stage<'a> {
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
        memory.lookup(
            &self.grant, vault.head, now, self.grant.target, self.grant.subject,
            self.grant.sense, frontier, link,
        )
    }

    /// Called only by the explicit owner-review path. Consume the transaction
    /// so any failed source check, receipt write or CAS rolls back the change.
    /// The owner callback revalidates the live assignment and advances the
    /// independent journal head with its receipt in this same transaction.
    pub fn confirm(
        &self,
        mut tx: Transaction<'_>,
        vault: &Vault<'_>,
        now: u64,
        review: Review,
        decision: Decision,
        original: &str,
        publish: impl FnOnce(&Transaction<'_>, &Admission, Head, Head) -> Result<()>,
    ) -> Result<Head> {
        tx.set_drop_behavior(rusqlite::DropBehavior::Rollback);
        self.check(now)?;
        if self.scope != vault.scope || decision.expires_at > self.grant.expires_at {
            return Err(Error::Denied);
        }
        let next = {
            let mut custody = SqliteCustody::attach(&tx, vault.partition, vault.scope.clone())?;
            let mut memory = Memory::new(&mut custody, vault.key, vault.scope.clone())?;
            memory.confirm(&self.grant, vault.head, now, review, decision, original)?
        };
        publish(&tx, self.admission, vault.head, next)?;
        tx.commit().map_err(|_| Error::Custody)?;
        Ok(next)
    }
}
