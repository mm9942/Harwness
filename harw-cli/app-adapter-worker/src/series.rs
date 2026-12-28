//! Trusted owner adapter for a single authenticated translation stage.
//! No caller-provided grant, replay of a delivery or new database connection.
use super::{Admission, Error, Frontier, Head, Hint, Link, PieceRef, Result, ReviewedFact,
    Stage, Transaction, Vault, page::LivePage};
use harw_protocol::app_adapter::series::Access;
use harw_translation_memory::{
    Memory, SqliteCustody, native::{SeriesMemory, SeriesPartition, SeriesSelection},
    review::{Approval, Settlement},
};

pub mod delivery;

// Only the owner ledger can attest a settlement. In particular a bridge
// cannot implement an always-true receipt validator in a downstream crate.
pub(crate) mod private { pub trait Sealed {} }

/// Resolve from the live owner and the independent approval journal inside
/// this transaction. The context head is the trusted pre-publication head.
/// Return None on expiry, changed foreground, revoked rights or missing proof.
pub trait SeriesOwner: private::Sealed {
    fn now(&self) -> Result<u64>;
    fn authenticate(
        &self, tx: &Transaction<'_>, stage: &Stage<'_>, access: &Access,
        settled: &Settlement<'_>, commitments: &[[u8; 32]],
    ) -> Result<()>;

    /// Check the supplied vault against the independently pinned source
    /// partition, key incarnation and head. Verify the exact requested sense.
    fn current(&self, tx: &Transaction<'_>, stage: &Stage<'_>, vault: &Vault<'_>)
        -> Result<Option<Access>>;

    /// Resolve the current frontier and any earlier-edition link from
    /// owner progress for this context. Never infer order from a work ID.
    fn disclosure(&self, _tx: &Transaction<'_>, _stage: &Stage<'_>, _access: &Access)
        -> Result<(Frontier, Option<Link>)>
    {
        Err(Error::Denied)
    }
}

pub struct SeriesLease<'a> {
    pub owner: &'a dyn SeriesOwner,
    pub approved: Access,
    pub journal: SeriesPartition<'a>,
}

impl SeriesLease<'_> {
    fn check(
        &self, tx: &Transaction<'_>, stage: &Stage<'_>, vault: &Vault<'_>,
    ) -> Result<SeriesSelection> {
        let pin = &self.approved;
        let admission = stage.admission;
        let p = &admission.principal;
        let scope = stage.scope;
        let selection = SeriesSelection {
            instance: pin.instance, project: pin.project, series: pin.series,
        };
        let live = self.owner.current(tx, stage, vault)?.ok_or(Error::Denied)?;
        if !live.matches(&pin.document) || live != *pin
            || pin.owner != p.owner || pin.device != p.device || pin.profile != p.profile
            || pin.tenant != p.tenant || pin.workspace != p.workspace
            || pin.installation != p.installation || pin.channel_epoch != p.channel_epoch
            || pin.grant_epoch != admission.grant_epoch || pin.job != stage.job.job
            || pin.operation != admission.request.operation_id
            || pin.claim_epoch != stage.claim_epoch || pin.manifest != stage.job.manifest
            || pin.permit_ref != admission.request.permit_ref
            || pin.projection != admission.projection
            || pin.execution != admission.request.budget_reservation.resolution
            || Some(pin.series) != scope.series || pin.work != scope.work
            || pin.edition != scope.edition || pin.incarnation != scope.incarnation
            || pin.source_revision != scope.source_revision
            || pin.graph_revision != stage.grant.graph_revision
            || self.journal.selection != selection || self.journal.scope != vault.scope
            || self.journal.partition != vault.partition
        {
            return Err(Error::Denied);
        }
        Ok(selection)
    }
}

impl Stage<'_> {
    /// Reopen only a permitted local occurrence. Resolve target display
    /// names separately under their own authorized senses and frontier.
    pub fn series_hint(
        &self, tx: &Transaction<'_>, vault: &Vault<'_>, lease: &SeriesLease<'_>,
        now: u64, current: &LivePage<'_>,
        reopen: impl FnOnce(PieceRef) -> Result<(PieceRef, String)>,
    ) -> Result<Option<Hint>> {
        let now = now.max(lease.owner.now()?);
        self.check(now)?;
        self.page.ok_or(Error::Denied)?.check_live(current)?;
        let selected = lease.check(tx, self, vault)?;
        let (frontier, prior) = lease.owner.disclosure(tx, self, &lease.approved)?;
        let link = prior.as_ref();
        if link.map_or(self.scope, |l| &l.source) != vault.scope {
            return Err(Error::Denied);
        }
        let mut custody = SqliteCustody::attach(tx, vault.partition, vault.scope.clone())?;
        let mut memory = Memory::new(&mut custody, vault.key, vault.scope.clone())?;
        let series = SeriesMemory::bind_selected(&mut memory, &lease.journal, Some(selected))?;
        let hint = series.hint(&self.grant, vault.head, now.max(lease.owner.now()?), frontier, link, reopen)?;
        lease.check(tx, self, vault)?;
        Ok(hint)
    }

    /// Only the authenticated owner may provide approval and settlement.
    /// The ordinary delivery check, live slots, fact commitments, CAS and
    /// journal publication are all handled by the existing transaction.
    pub fn confirm_series_reviewed(
        &self, mut tx: Transaction<'_>, vault: &Vault<'_>, lease: &SeriesLease<'_>,
        now: u64, approval: &Approval<'_>, settled: &Settlement<'_>,
        current: &LivePage<'_>, facts: Vec<ReviewedFact<'_>>,
        publish: impl FnOnce(&Transaction<'_>, &Admission, Head, Head) -> Result<()>,
    ) -> Result<Head> {
        tx.set_drop_behavior(rusqlite::DropBehavior::Rollback);
        if !lease.approved.retain_reviewed || vault.scope != self.scope {
            return Err(Error::Denied);
        }
        if facts.is_empty() || facts.len() > 8 { return Err(Error::Limit); }
        let commitments: Vec<_> = facts.iter().map(|f| f.approved_commitment).collect();
        let additional: Vec<_> = facts.iter().map(|fact| fact.stage)
            .filter(|s| !std::ptr::eq(*s, self))
            .collect();
        let recheck = |tx: &Transaction<'_>| -> Result<()> {
            lease.check(tx, self, vault)?;
            for stage in &additional { lease.check(tx, stage, vault)?; }
            lease.owner.authenticate(tx, self, &lease.approved, settled, &commitments)
        };
        recheck(&tx)?;
        self.confirm_reviewed(tx, vault, now.max(lease.owner.now()?), approval, settled, current, facts,
            |tx, admission, before, after| {
                recheck(tx)?;
                publish(tx, admission, before, after)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::tests::{fixture, inputs};
    use crate::page::ReviewedPage;
    use harw_app_adapter::{Dialect, Snapshot, SourceRef, TextSlot,
        private_job::{Charge, PieceReceipt, State}};
    use harw_protocol::app_adapter::{page::{PageProjection, source_digest}, series::Document};
    use harw_secrets::{CryptoPolicy, LocalHpkeDekWrapper};
    use harw_translation_memory::{Custody, Decision, Fact, Review, review::SourceSlot};
    use std::cell::Cell;

    use crate::execution::{owner::{self, managed::Custody as BookCustody,
        series::{Authenticated, ReviewRecord, SeriesCustody}}, settlement::Opened};
    use harw_app_adapter::{Error as JobError, private_job::{StageResult, Value}};
    use harw_app_adapter_host::{Cost, VerifiedOutput};
    use harw_protocol::app_adapter::{page::{Literal, PageBatch}, series::OwnerSelection};
    use harw_secrets::DekWrapper;

    struct Journal<'a> {
        record: &'a dyn Fn() -> Option<ReviewRecord>,
        book: owner::Head,
    }

    impl BookCustody for Journal<'_> {
        fn head(&self, _: owner::Domain) -> std::result::Result<owner::Head, JobError> {
            Ok(self.book)
        }
        fn advance_book(
            &self, _: &owner::Ledger<'_>, _: &mut owner::OwnerConnection,
            _: &owner::Assignment<'_>, _: owner::Write<'_>,
            _: impl FnMut() -> std::result::Result<u64, JobError>,
        ) -> std::result::Result<owner::Head, JobError> {
            Err(JobError::Denied)
        }
    }

    impl SeriesCustody for Journal<'_> {
        fn series_review(&self, _: owner::Domain, binding: [u8;32]) -> Option<ReviewRecord> {
            if binding != [1;32] { return None; }
            (self.record)()
        }
    }

    #[test]
    fn series_settlement_requires_receipt_and_live_grant_at_publication() -> Result<()> {
        let (mut admission, mut plan, mut scope) = inputs();
        scope.series = Some(17);
        // SHA-256 of the synthetic three-byte original "abc".
        let hash = [
            0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae, 0x22, 0x23,
            0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61, 0xf2, 0x00, 0x15, 0xad,
        ];
        admission.request.piece_ref.utf8_range = (0, 3);
        admission.request.piece_ref.source_hash = hash;
        plan.ordered_piece_refs[0] = admission.request.piece_ref;
        let r = &admission.request;
        let snapshot = Snapshot {
            source: SourceRef { dialect: Dialect::Browser, document: 7, revision: 4 },
            slots: vec![TextSlot { id: 77, text: "abc".into() }],
        };
        let projection = PageProjection {
            document: 7, revision: 4, slot_ids: vec![77],
            originals: source_digest(7, 4, [(77, "abc")]).ok_or(Error::Invalid)?,
            manifest: r.job_ref.manifest, source_hash: hash,
            protected_group: r.piece_ref.protected_group_digest, input: r.input_digest,
            projection: admission.projection, route: r.budget_reservation.resolution,
        };
        let page = ReviewedPage::capture(&snapshot, &admission, &projection)?;
        let current = LivePage { snapshot: &snapshot, projection: &projection, reader: None };
        let mut stage = fixture(&admission, &plan, &scope, true);
        stage.page = Some(&page);
        let slots = [SourceSlot { id: 77, span: (0, 3), source_hash: hash }];
        let batch = PageBatch {
            page: projection.clone(), slots: vec![Literal { id: 77, text: "ABC".into() }],
        };
        let receipt = PieceReceipt {
            job_ref: r.job_ref, piece_ref: r.piece_ref, operation_id: r.operation_id,
            attempt_id: r.budget_reservation.attempt, claim_epoch: r.claim_epoch,
            dependency_digest: r.dependency_stamps, execution_digest: r.budget_reservation.resolution,
            projection_digest: admission.projection, result_digest: batch.digest().ok_or(Error::Invalid)?,
            usage: Some(1), charge_state: Charge::Reported, state: State::Committed,
        };
        let approval = Approval {
            job: stage.job, request: r, projection: admission.projection,
            grant_epoch: admission.grant_epoch, slots: &slots,
        };
        let access = Access {
            document: Document { review_id: 1, source: [1;32], roles: [2;32], recipient: [3;32] },
            session: [1;32], account: [3;32], owner: 1, device: 8, profile: 9, tenant: 1,
            workspace: 1, installation: 1, channel_epoch: 1, instance: 20, project: 21,
            series: 17, work: 10, edition: 5, incarnation: 1, source_revision: 4,
            graph_revision: 1, grant_epoch: 1, job: 2, operation: 1, claim_epoch: 1,
            permit_ref: 1, manifest: r.job_ref.manifest, projection: admission.projection,
            execution: r.budget_reservation.resolution, context: [6;32], read_reviewed: true, retain_reviewed: true,
        };
        let key = LocalHpkeDekWrapper::new("fixture/series", 1, CryptoPolicy::strongest(),
            secrecy::SecretBox::new(vec![8;32].into_boxed_slice())).map_err(|_| Error::Custody)?;
        let claim = owner::tests::fresh_claim().map_err(|_| Error::Invalid)?;
        let task = owner::tests::assignment(&stage, &claim);
        let dir = tempfile::tempdir().map_err(|_| Error::Custody)?;
        let db = rusqlite::Connection::open(dir.path().join("series.sqlite"))
            .map_err(|_| Error::Custody)?;
        db.execute_batch("PRAGMA synchronous=FULL").map_err(|_| Error::Custody)?;
        use owner::Bucket;
        let limits = [Bucket::Job(stage.job.job), Bucket::Account(task.account),
            Bucket::Route(task.route), Bucket::Model(task.model), Bucket::Translate]
            .into_iter().map(|bucket| owner::Limit {
                bucket, tokens: 100, micros: 40, admissions: 2,
            }).collect();
        let (mut db, book_key, assigned) = owner::tests::setup_on(&task, limits, db)
            .map_err(|_| Error::Custody)?;
        let ledger = owner::tests::ledger(&book_key);
        let native = owner::managed::series_native(&admission);
        let output = VerifiedOutput {
            digest: receipt.result_digest, actual: Cost { tokens: 1, micros: 1 },
            result: StageResult {
                operation_id: r.operation_id, status: State::Verified,
                bounded_value: Value::ValidatedBatchRef(10), witnesses: vec![r.piece_ref],
                actual_resolution_stamp: Some(r.budget_reservation.resolution),
                usage: receipt.usage, charge_state: Charge::Reported,
            },
        };
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|_| Error::Custody)?;
        let reserved = ledger.compare_exchange(&tx, assigned, &task, assigned.revision,
            owner::Change::Reserve, || Ok(1)).map_err(|_| Error::Invalid)?;
        let book = ledger.compare_exchange(&tx, reserved, &task, reserved.revision,
            owner::Change::Settle(&receipt, &output, Opened::Page(batch)), || Ok(2))
            .map_err(|_| Error::Invalid)?;
        tx.commit().map_err(|_| Error::Custody)?;
        let stage_pin = stage.review_commitment()?;
        let wrapping_pin = key.public_wrap_pin().ok_or(Error::Custody)?;
        let mut acknowledged = Head::EMPTY;
        for case in 0..10 {
            // Simulate an exact reconciliation from the independently
            // acknowledged head. Never run a second reserve or invocation.
            let vault = Vault { key: &key, partition: [9;32], head: acknowledged, scope: &scope };
            let access = if case == 9 { Access { context: [7;32], ..access } } else { access };
            let decision = Decision { subject: 1, sense: 1, piece: r.piece_ref, span: (0, 3),
                fact: Fact::Alias { name: "abc".into() }, expires_at: 40, locked: false };
            let approved_commitment = stage.fact_commitment(&receipt, &slots[0], &Review::Confirm, &decision)?;
            let checks = Cell::new(0);
            let journal = Journal { book, record: &|| {
                checks.set(checks.get() + 1);
                // First two pairs surround the initial book and receipt
                // reads. Revoke just before the pre-publication recheck.
                if case == 3 && checks.get() > 4 { return None; }
                Some(ReviewRecord {
                    access, book, source: scope.clone(), partition: vault.partition,
                    memory_head: vault.head, wrapping_pin, stages: vec![stage_pin],
                    selected: Some(OwnerSelection {
                        binding: [1;32], account: [3;32], owner: 1, device: 8, profile: 9,
                        tenant: 1, workspace: 1, installation: 1, channel_epoch: 1, instance: 20,
                        project: 21, series: 17, work: 10, edition: 5, incarnation: 1,
                        grant_epoch: 1, opted_in: case != 5, allow_retention: true,
                    }),
                    facts: vec![if case == 6 { [42;32] } else { approved_commitment }],
                    frontier: Frontier::Reader { confirmed: 1 }, prior: None,
                })
            }};
            let owner = Authenticated { settled: true, native: &native, custody: &journal, ledger: &ledger,
                assignment: &task };
            let mut lease = SeriesLease {
                owner: &owner, approved: access, journal: SeriesPartition {
                    selection: SeriesSelection { instance: 20, project: 21, series: 17 },
                    scope: &scope, partition: vault.partition,
                },
            };
            let mut delivered = receipt;
            match case {
                0 => lease.approved.retain_reviewed = false,
                1 => lease.journal.selection.project += 1,
                2 => delivered.charge_state = Charge::AckUnknown,
                4 => delivered.usage = Some(2),
                7 => delivered.result_digest[0] ^= 1,
                _ => {}
            }
            let settled = Settlement { receipt: &delivered, claim_epoch: 1, grant_epoch: 1,
                result_digest: delivered.result_digest, live_slots: &slots, original_run: "abc" };
            let facts = vec![ReviewedFact { stage: &stage, approved_commitment,
                slot_id: 77, review: Review::Confirm, decision }];
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|_| Error::Custody)?;
            let result = stage.confirm_series_reviewed(tx, &vault, &lease, 1, &approval, &settled,
                &current, facts, |_, _, before, after| {
                    assert!(case >= 8);
                    if case == 9 { assert_eq!(before, after); }
                    Ok(())
                });
            let head = SqliteCustody::attach(&db, vault.partition, scope.clone())?.load(&scope)?.0;
            if case >= 8 {
                assert_eq!(result?, head);
                if case == 9 { assert_eq!(head, acknowledged); }
                acknowledged = head;
                assert_eq!(head.revision, 1);
            } else {
                assert_eq!(result, Err(Error::Denied));
                assert_eq!(head, Head::EMPTY);
            }
            if case == 3 { assert_eq!(checks.get(), 5); }
        }
        Ok(())
    }
}
