//! Installed gateway composition only. Nothing here is a transport or
//! model capability. All journal projections originate in the independent
//! protected owner, including the per-work choice and the memory floor.
pub(in crate::session_serve_remote) mod approval;
use super::{Arc, Assignment, Authorization, Custody, Digest, Domain, ExecutionError,
    Head, HostError, Installed, Ledger, Managed, Native, OwnerConnection, Stage, Timestamp, Write};
use harw_app_adapter_worker::{execution::{
    owner::series::{Hint, MemoryHead, PieceReceipt, PieceRef, Publication, ReviewRecord, SeriesCustody},
    settlement::Commit,
}, page::LivePage};
use harw_protocol::app_adapter::series::{Access, OwnerSelection};
use harw_secrets::DekWrapper;

/// Independent live grant for this installation and exact Workbench decision.
/// Rotate login_epoch even if a user signs back into the same named account.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::session_serve_remote) struct Stamp {
    pub selection: OwnerSelection,
    pub association: Digest,
    pub authorization: Authorization,
    pub stage: Digest,
    /// Frozen recipient, role partitions and source commitments from
    /// the separate protected presentation approval.
    pub document: harw_protocol::app_adapter::series::Document,
    pub login_epoch: u64,
}

type Inspect = dyn Fn() -> Option<Stamp> + Send + Sync;

#[derive(Clone)]
pub(super) struct Gate {
    stamp: Stamp,
    inspect: Arc<Inspect>,
}

impl Gate {
    pub(super) fn live(&self) -> bool {
        self.stamp.login_epoch != 0 && self.stamp.selection.opted_in
            && (self.inspect)() == Some(self.stamp)
    }
}

/// Protected, local-only review transaction. No approval can be synthesized
/// from a submitted page. A fresh issued job alone has no series rights.
/// Hold the policy guard for settlement. Reads must fail on contention.
/// The owner supplies its independently pinned memory/checkpoint record.
/// The source borrow in publication ends with the call, before delivery.
trait ProtectedReview {
    fn record(&self) -> Option<ReviewRecord>;
    /// Local storage only, restricted to the occurrence chosen by the
    /// authenticated memory lookup. An absent original denies disclosure.
    fn reopen_source(&self, piece: PieceRef) -> Option<(PieceRef, String)>;
    /// Synchronous review handoff. No provider or network access. The
    /// approved scope and context revision must still be current.
    fn observe(&self, access: &Access, hint: Option<&Hint>) -> bool;
    fn publication<'a>(&'a self, stage: &'a Stage<'a>, receipt: &PieceReceipt)
        -> Option<Publication<'a>>;
    /// CAS the independent sealed-memory floor only after SQL committed.
    /// Exact acknowledged replay is a no-op. Ambiguity must fence the
    /// partition until reconciliation. Never discover a floor from SQL.
    fn advance(&self, access: &Access, receipt: &PieceReceipt,
        prior: MemoryHead, next: MemoryHead) -> bool;
}

pub(in crate::session_serve_remote) struct Review<'a> {
    inspect: Arc<Inspect>,
    journal: &'a dyn ProtectedReview,
    key: &'a dyn DekWrapper,
}

/// One instance for one execution. Checkpoint is still the sole authority
/// for the assignment ledger, even when there is no memory selection.
pub(super) struct Bound<'a> {
    installed: &'a Installed,
    live: &'a LivePage<'a>,
    memory: Option<(Gate, Review<'a>)>,
}

impl<'a> Bound<'a> {
    pub(super) fn attach(installed: &'a Installed, stage: &Stage<'_>, review: Option<Review<'a>>,
        live: &'a LivePage<'a>)
        -> Result<Self, HostError>
    {
        let Some(review) = review else { return Ok(Self { installed, live, memory: None }); };
        let stamp = (review.inspect)().ok_or(HostError::Revoked)?;
        let gate = Gate { stamp, inspect: review.inspect.clone() };
        let r = &installed.registration;
        let p = &stage.admission.principal;
        let s = stamp.selection;
        let scope = stage.scope;
        if !gate.live() || stamp.association == [0;32] || r.association != Some(stamp.association)
            || !r.first_issue || !r.resolve || !r.result || r.single_literal_slot.is_some()
            || r.page.is_none() || r.page.as_ref() != stage.page.map(|page| page.projection())
            || Timestamp::now() >= r.expires || (installed.inspect)() != Some(installed.auth)
            || stamp.stage != installed.stage || stamp.authorization != installed.auth
            || s.binding != r.binding || s.account != installed.auth.account
            || s.owner != p.owner || s.device != p.device || s.profile != p.profile
            || s.tenant != p.tenant || s.workspace != p.workspace || s.installation != p.installation
            || s.channel_epoch != p.channel_epoch || s.grant_epoch != stage.admission.grant_epoch
            || s.instance == 0 || s.project == 0 || s.series == 0 || Some(s.series) != scope.series
            || s.work != scope.work || s.edition != scope.edition || s.incarnation != scope.incarnation
            || !stage.grant.opted_in || !stage.grant.plan.retention.curated
            || review.key.public_wrap_pin().is_none_or(|pin| pin == [0;32])
        {
            return Err(HostError::Revoked);
        }
        let bound = Self { installed, live, memory: Some((gate, review)) };
        // Refuse before claiming or reserving if the native review or
        // independent floor cannot be read for this exact operation.
        let record = bound.series_review(installed.auth.domain, r.binding)
            .ok_or(HostError::Revoked)?;
        let a = record.access;
        let request = &stage.admission.request;
        if a.job != stage.job.job || a.operation != request.operation_id
            || a.claim_epoch != stage.claim_epoch || a.permit_ref != request.permit_ref
            || a.manifest != stage.job.manifest || a.projection != stage.admission.projection
            || a.execution != request.budget_reservation.resolution
            || a.source_revision != scope.source_revision || a.graph_revision != stage.grant.graph_revision
            || !record.facts.is_empty()
        {
            return Err(HostError::Revoked);
        }
        Ok(bound)
    }

    pub(super) fn gate(&self) -> Option<Gate> {
        self.memory.as_ref().map(|(gate, _)| gate.clone())
    }

    pub(super) fn settle<N: Native>(
        &self, managed: &mut Managed<'_, '_, N, Self>, stage: &Stage<'_>,
        commit: &Commit, current: impl Fn() -> bool,
    ) -> Result<(), ExecutionError> {
        let Some((gate, review)) = &self.memory else { return Ok(()); };
        if !gate.live() || !current() { return Err(ExecutionError::Revoked); }
        let receipt = commit.receipt();
        let record = self.series_review(self.installed.auth.domain, gate.stamp.selection.binding)
            .ok_or(ExecutionError::Denied)?;
        if !record.access.retain_reviewed {
            return if record.facts.is_empty() { Ok(()) } else { Err(ExecutionError::Denied) };
        }
        if record.facts.is_empty() { return Ok(()); }
        let reviewed = review.journal.publication(stage, receipt).ok_or(ExecutionError::Denied)?;
        let (access, prior, next) = managed.retain_series(review.key, commit, self.live, reviewed,
            |a, before, _| {
                // Do not re-enter host or job locks inside an IMMEDIATE transaction.
                *a == record.access && before == record.memory_head && gate.live()
                    && (self.installed.inspect)() == Some(self.installed.auth)
            }).map_err(|_| ExecutionError::Unknown)?;
        if !gate.live() || !current() || !review.journal.advance(&access, receipt, prior, next)
            || !gate.live() || !review.journal.record().is_some_and(|published|
                published.selected == record.selected && published.source == record.source
                    && published.partition == record.partition && published.wrapping_pin == record.wrapping_pin
                    && published.memory_head == next)
        {
            return Err(ExecutionError::Unknown);
        }
        Ok(())
    }
}

impl Custody for Bound<'_> {
    fn assigned<N: Native>(&self, owner: &mut Managed<'_, '_, N, Self>)
        -> Result<(), ExecutionError>
    {
        let Some((gate, review)) = &self.memory else { return Ok(()); };
        if !gate.live() { return Err(ExecutionError::Revoked); }
        let (access, hint) = owner.with_series(review.key, |tx, stage, vault, lease| {
            let hint = stage.series_hint(&tx, vault, lease, lease.owner.now()?, self.live,
                |piece| review.journal.reopen_source(piece)
                    .ok_or(harw_app_adapter_worker::MemoryError::Denied))?;
            Ok((lease.approved, hint))
        }).map_err(|_| ExecutionError::Denied)?;
        // No SQL lock, model or remote destination in this callback.
        let fresh = || self.series_review(self.installed.auth.domain, access.session)
            .is_some_and(|r| r.access == access);
        if !fresh() || !review.journal.observe(&access, hint.as_ref()) || !fresh() {
            return Err(ExecutionError::Revoked);
        }
        Ok(())
    }

    fn head(&self, domain: Domain) -> Result<Head, ExecutionError> {
        self.installed.retained.current(domain)
    }

    fn advance_book(
        &self, ledger: &Ledger<'_>, db: &mut OwnerConnection, assignment: &Assignment<'_>,
        write: Write<'_>, current: impl FnMut() -> Result<u64, ExecutionError>,
    ) -> Result<Head, ExecutionError> {
        self.installed.retained.commit(ledger, db, assignment, write, current)
    }
}

impl SeriesCustody for Bound<'_> {
    fn series_review(&self, domain: Domain, binding: Digest) -> Option<ReviewRecord> {
        let (gate, review) = self.memory.as_ref()?;
        let installed = self.installed;
        if domain != installed.auth.domain || binding != installed.registration.binding
            || Timestamp::now() >= installed.registration.expires || !gate.live()
            || (installed.inspect)()? != installed.auth { return None; }
        let record = review.journal.record()?;
        if record.selected != Some(gate.stamp.selection)
            || !record.access.matches(&gate.stamp.document)
            || !gate.stamp.selection.permits(&record.access)
            || record.book != self.head(domain).ok()?
            || review.key.public_wrap_pin()? != record.wrapping_pin
            || !record.stages.contains(&installed.stage) || !gate.live()
            || (installed.inspect)()? != installed.auth
        {
            return None;
        }
        Some(record)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn series_gate_rechecks_account_revocation_and_repair_before_dispatch() {
        let stamp = Stamp {
            authorization: Authorization {
                domain: Domain { owner: 1, incarnation: [2;32], generation: 1 },
                approval: [3;32], decision: [4;32], account: [5;32],
                route: [6;32], model: [7;32], tariff: [8;32],
            },
            association: [9;32], stage: [10;32], login_epoch: 1,
            document: harw_protocol::app_adapter::series::Document {
                review_id: 1, source: [21;32], roles: [22;32], recipient: [23;32],
            },
            selection: OwnerSelection {
                binding: [11;32], account: [5;32], owner: 1, device: 2, profile: 3,
                tenant: 4, workspace: 5, installation: 6, channel_epoch: 1,
                instance: 7, project: 8, series: 9, work: 10, edition: 11,
                incarnation: 1, grant_epoch: 1, opted_in: true, allow_retention: true,
            },
        };
        let live = Arc::new(Mutex::new(Some(stamp)));
        let source = live.clone();
        let gate = Gate { stamp, inspect: Arc::new(move || *source.try_lock().ok()?) };
        assert!(gate.live());
        for replacement in [
            None, Some(Stamp { login_epoch: 2, ..stamp }),
            Some(Stamp { association: [12;32], ..stamp }),
            Some(Stamp { authorization: Authorization { account: [13;32], ..stamp.authorization }, ..stamp }),
            Some(Stamp { selection: OwnerSelection { opted_in: false, ..stamp.selection }, ..stamp }),
            Some(Stamp { selection: OwnerSelection { device: 5, ..stamp.selection }, ..stamp }),
            Some(Stamp { selection: OwnerSelection { project: 6, ..stamp.selection }, ..stamp }),
        ] {
            *live.lock().unwrap() = replacement;
            assert!(!gate.live());
        }
    }
}
