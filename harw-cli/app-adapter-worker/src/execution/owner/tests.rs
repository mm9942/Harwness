use super::*;
use crate::review::tests::{fixture, inputs};
use harw_job_core::{Budget, Job, JobScope, RetryPolicy, StoredJob, WorkId};
use harw_secrets::{CryptoPolicy, LocalHpkeDekWrapper};
use harw_types::{ApprovalActor, TenantId, WorkspaceId};
use jiff::{SignedDuration, Timestamp};
use rusqlite::{Connection, TransactionBehavior};

pub(crate) fn fresh_claim() -> Result<JobClaim, Error> {
    let now = Timestamp::now();
    let mut job = Job::new(
        WorkId::new(), JobKind::Custom("app-adapter.private-translate.v1".into()),
        Budget { max_tokens: Some(64), max_tool_calls: Some(0),
            max_wall: Some(SignedDuration::from_secs(30)) },
        RetryPolicy::try_new(1, SignedDuration::ZERO, 1.0, SignedDuration::ZERO)
            .map_err(|_| Error::Invalid)?, now,
    );
    job.mark_ready(now).map_err(|_| Error::Invalid)?;
    let mut row = StoredJob {
        job,
        scope: JobScope::new(TenantId::from_str("tenant"), WorkspaceId::from_str("work"),
            ApprovalActor::Operator { id: "device:phone".into() }),
        input: serde_json::json!({}), submitted_at: now, not_before: now,
        lease: None, lease_epoch: 0, completion: None, cancellation: None,
        revision: 1, trace: None,
    };
    let claim = harw_job_store::mechanics::claim(
        &mut row, "worker", SignedDuration::from_secs(10), now, "one".into(),
    ).map_err(|_| Error::Invalid)?;
    Ok(claim)
}

pub(crate) fn assignment<'a>(stage: &'a Stage<'a>, claim: &'a JobClaim) -> Assignment<'a> {
    Assignment {
        stage, claim, binding: [1; 32], recipient: [2; 32],
        account: [3; 32], route: [4; 32], model: [5; 32],
    }
}

fn setup(a: &Assignment<'_>) -> Result<(Connection, LocalHpkeDekWrapper, Head), Error> {
    let limits = a.buckets().into_iter().map(|bucket| Limit {
        bucket, tokens: 100, micros: 40, admissions: 2,
    }).collect();
    setup_with_limits(a, limits)
}

fn setup_with_limits(
    a: &Assignment<'_>, limits: Vec<Limit>,
) -> Result<(Connection, LocalHpkeDekWrapper, Head), Error> {
    setup_on(a, limits, Connection::open_in_memory().map_err(|_| Error::Invalid)?)
}

pub(crate) fn setup_on(
    a: &Assignment<'_>, limits: Vec<Limit>, mut db: Connection,
) -> Result<(Connection, LocalHpkeDekWrapper, Head), Error> {
    let key = LocalHpkeDekWrapper::new("fixture/owner", 1, CryptoPolicy::strongest(),
        secrecy::SecretBox::new(vec![7; 32].into_boxed_slice())).map_err(|_| Error::Invalid)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| Error::Invalid)?;
    let ledger = ledger(&key);
    let head = ledger.provision(&tx, limits, || Ok(()))?;
    tx.commit().map_err(|_| Error::Unknown)?;
    assert!(ledger.readback(&mut db, a, |_| Ok(head), || Ok(1)).is_err());
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| Error::Invalid)?;
    let assigned = ledger.assign(&tx, head, a, || Ok(1))?;
    assert!(ledger.assign(&tx, assigned, a, || Ok(1)).is_err());
    tx.commit().map_err(|_| Error::Unknown)?;
    Ok((db, key, assigned))
}

pub(crate) fn ledger(key: &dyn DekWrapper) -> Ledger<'_> {
    Ledger { domain: Domain { owner: 1, incarnation: [42; 32], generation: 2 }, key }
}

#[test]
fn unknown_keeps_every_hold_and_a_changed_assignment_cannot_resume() -> Result<(), Error> {
    let (admission, plan, scope) = inputs();
    let stage = fixture(&admission, &plan, &scope, false);
    let claim = fresh_claim()?;
    let mut a = assignment(&stage, &claim);
    let (mut db, key, head) = setup(&a)?;
    let ledger = ledger(&key);
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| Error::Invalid)?;
    let mut replacement = admission.clone();
    replacement.request.operation_id += 1;
    replacement.request.budget_reservation.operation_id += 1;
    replacement.request.budget_reservation.id += 1;
    let other = fixture(&replacement, &plan, &scope, false);
    assert!(matches!(ledger.assign(&tx, head, &assignment(&other, &claim), || Ok(1)),
        Err(Error::Conflict)));
    assert!(ledger.compare_exchange(&tx, head, &a, head.revision, Change::Reserve,
        || Err(Error::Revoked)).is_err());
    assert!(ledger.compare_exchange(&tx, head, &a, head.revision, Change::Reserve, || Ok(50)).is_err());
    let held = ledger.compare_exchange(&tx, head, &a, head.revision, Change::Reserve, || Ok(1))?;
    assert!(ledger.compare_exchange(&tx, head, &a, head.revision, Change::Reserve, || Ok(1)).is_err());
    assert!(ledger.compare_exchange(&tx, held, &a, held.revision, Change::Reserve, || Ok(1)).is_err());
    tx.commit().map_err(|_| Error::Unknown)?;
    a.recipient[0] ^= 1;
    assert!(ledger.readback(&mut db, &a, |_| Ok(held), || Ok(1)).is_err());
    a.recipient[0] ^= 1;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| Error::Invalid)?;
    let unknown = ledger.compare_exchange(&tx, held, &a, held.revision, Change::Unknown, || Ok(2))?;
    tx.commit().map_err(|_| Error::Unknown)?;
    assert!(ledger.reopen(&mut db, &a, |_| Ok(unknown), || Ok(3)).is_err());
    assert!(matches!(ledger.readback(&mut db, &a, |_| Ok(unknown), || Ok(3))?.allocation, Allocation::Unknown));
    let tx = db.transaction().map_err(|_| Error::Invalid)?;
    assert!(ledger.compare_exchange(&tx, unknown, &a, unknown.revision, Change::Reserve, || Ok(3)).is_err());
    let book = ledger.load(&tx, unknown)?;
    assert!(book.balances.iter().all(|b| (b.tokens, b.micros, b.admissions) == (36, 30, 1)));
    Ok(())
}

#[test]
fn the_last_exhausted_limit_prevents_all_debits() -> Result<(), Error> {
    let (admission, plan, scope) = inputs();
    let stage = fixture(&admission, &plan, &scope, false);
    let claim = fresh_claim()?;
    let a = assignment(&stage, &claim);
    let (mut db, key, head) = setup(&a)?;
    let tx = db.transaction().map_err(|_| Error::Invalid)?;
    let mut book = ledger(&key).load(&tx, head)?;
    book.balances.last_mut().ok_or(Error::Invalid)?.micros = 9;
    assert!(book.transition(&a, head.revision, Change::Reserve).is_err());
    assert!(book.balances.iter().all(|b| b.tokens == 100 && b.admissions == 2));
    assert!(matches!(&book.rows[book.position(&a)?].state, Status::Available));
    Ok(())
}

#[test]
fn series_settlement_and_refund_are_one_commit_and_only_the_exact_result_reopens() -> Result<(), Error> {
    let (admission, plan, scope) = inputs();
    let stage = fixture(&admission, &plan, &scope, false);
    let claim = fresh_claim()?;
    let a = assignment(&stage, &claim);
    let (mut db, key, head) = setup(&a)?;
    let ledger = ledger(&key);
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| Error::Invalid)?;
    let held = ledger.compare_exchange(&tx, head, &a, head.revision, Change::Reserve, || Ok(1))?;
    tx.commit().map_err(|_| Error::Unknown)?;
    let r = &admission.request;
    let output = VerifiedOutput {
        digest: *blake3::hash(b"fixture literal").as_bytes(),
        actual: Cost { tokens: 2, micros: 1 },
        result: StageResult {
            operation_id: r.operation_id, status: State::Verified,
            bounded_value: Value::ValidatedBatchRef(10),
            witnesses: vec![r.piece_ref],
            actual_resolution_stamp: Some(r.budget_reservation.resolution),
            usage: Some(2), charge_state: Charge::Reported,
        },
    };
    let receipt = PieceReceipt {
        job_ref: r.job_ref, piece_ref: r.piece_ref, operation_id: r.operation_id,
        attempt_id: r.budget_reservation.attempt, claim_epoch: r.claim_epoch,
        dependency_digest: r.dependency_stamps, execution_digest: r.budget_reservation.resolution,
        projection_digest: admission.projection, result_digest: output.digest,
        usage: Some(2), charge_state: Charge::Reported, state: State::Committed,
    };
    let settle = |text: &str| Change::Settle(&receipt, &output,
        Opened::Literal(Zeroizing::new(text.to_owned())));
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| Error::Invalid)?;
    assert!(ledger.compare_exchange(&tx, held, &a, held.revision, settle("other"), || Ok(2)).is_err());
    let aborted = ledger.compare_exchange(&tx, held, &a, held.revision, settle("fixture literal"), || Ok(2))?;
    tx.rollback().map_err(|_| Error::Unknown)?;
    assert!(ledger.readback(&mut db, &a, |_| Ok(aborted), || Ok(2)).is_err());
    assert!(matches!(ledger.readback(&mut db, &a, |_| Ok(held), || Ok(2))?.allocation, Allocation::Reserved));
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| Error::Invalid)?;
    let done = ledger.compare_exchange(&tx, held, &a, held.revision, settle("fixture literal"), || Ok(2))?;
    tx.commit().map_err(|_| Error::Unknown)?;
    let tx = db.transaction().map_err(|_| Error::Invalid)?;
    assert!(ledger.compare_exchange(&tx, done, &a, done.revision, settle("fixture literal"), || Ok(3)).is_err());
    // Reopen inside the *same* transaction as a series publication. A
    // structurally valid receipt alone cannot establish charge or output.
    let verify = |head, receipt: &PieceReceipt| {
        super::series::checked_book(&tx, &ledger, head, &a, Some(receipt))
    };
    assert!(verify(done, &receipt).is_ok());
    assert!(verify(held, &receipt).is_err());
    let mut changed = receipt;
    changed.result_digest[0] ^= 1;
    assert!(verify(done, &changed).is_err());
    changed = receipt;
    changed.usage = Some(1);
    assert!(verify(done, &changed).is_err());
    changed = receipt;
    changed.claim_epoch += 1;
    assert!(verify(done, &changed).is_err());
    let mut wrong_account = assignment(&stage, &claim);
    wrong_account.account[0] ^= 1;
    assert!(super::series::checked_book(&tx, &ledger, done, &wrong_account, Some(&receipt)).is_err());
    let book = ledger.load(&tx, done)?;
    assert!(book.balances.iter().all(|b| (b.tokens, b.micros, b.admissions) == (98, 39, 1)));
    drop(tx);

    // A transaction started outside rusqlite's Transaction wrapper must
    // also be refused, even if the supplied head matches the visible row.
    db.execute_batch("BEGIN IMMEDIATE").map_err(|_| Error::Invalid)?;
    assert!(matches!(ledger.reopen(&mut db, &a, |_| Ok(done), || Ok(3)), Err(Error::Stale)));
    assert!(!db.is_autocommit());
    db.execute_batch("ROLLBACK").map_err(|_| Error::Invalid)?;
    db.execute_batch("PRAGMA read_uncommitted=ON").map_err(|_| Error::Invalid)?;
    assert!(matches!(ledger.reopen(&mut db, &a, |_| Ok(done), || Ok(3)), Err(Error::Stale)));
    db.execute_batch("PRAGMA read_uncommitted=OFF").map_err(|_| Error::Invalid)?;
    let mut reads = 0;
    let changed = ledger.reopen(&mut db, &a, |domain| {
        assert!(domain == ledger.domain);
        reads += 1;
        Ok(if reads == 1 { done } else { held })
    }, || Ok(3));
    assert!(matches!(changed, Err(Error::Stale)));
    assert_eq!(reads, 2);
    let sealed = ledger.reopen(&mut db, &a, |_| Ok(done), || Ok(3))?;
    assert!(sealed.matches(&stage, &claim, a.binding, a.recipient));
    assert!(!sealed.matches(&stage, &claim, [9; 32], a.recipient));
    assert!(!sealed.matches(&stage, &claim, a.binding, [9; 32]));
    assert!(!sealed.matches(&stage, &fresh_claim()?, a.binding, a.recipient));
    let Allocation::Settled(row) = ledger.readback(&mut db, &a, |_| Ok(done), || Ok(3))?.allocation else {
        return Err(Error::Stale);
    };
    assert!(row.output.actual == output.actual && row.receipt.result_digest == output.digest);
    assert!(matches!(&row.value, Opened::Literal(text) if text.as_str() == "fixture literal"));
    Ok(())
}

#[test]
fn another_assignment_moves_the_book_but_does_not_invalidate_a_hold() -> Result<(), Error> {
    let (admission, plan, scope) = inputs();
    let stage = fixture(&admission, &plan, &scope, false);
    let claim = fresh_claim()?;
    let first = assignment(&stage, &claim);
    let (mut db, key, head) = setup(&first)?;
    let ledger = ledger(&key);
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| Error::Invalid)?;
    let held = ledger.compare_exchange(
        &tx, head, &first, head.revision, Change::Reserve, || Ok(1),
    )?;
    tx.commit().map_err(|_| Error::Unknown)?;

    let mut second = admission.clone();
    second.request.operation_id += 1;
    second.request.budget_reservation.operation_id += 1;
    second.request.budget_reservation.id += 1;
    let other_stage = fixture(&second, &plan, &scope, false);
    let other_claim = fresh_claim()?;
    let mut other = assignment(&other_stage, &other_claim);
    other.binding = [7; 32];
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| Error::Invalid)?;
    let advanced = ledger.assign(&tx, held, &other, || Ok(2))?;
    tx.commit().map_err(|_| Error::Unknown)?;

    assert!(ledger.readback(&mut db, &first, |_| Ok(held), || Ok(3)).is_err());
    let observed = ledger.readback(&mut db, &first, |_| Ok(advanced), || Ok(3))?;
    assert!(matches!(observed.allocation, Allocation::Reserved));
    assert_eq!(observed.revision, held.revision);
    assert!(observed.revision < advanced.revision);
    assert!(observed.head == advanced);
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| Error::Invalid)?;
    // A later book checkpoint cannot stand in for the first row's revision.
    assert!(matches!(ledger.compare_exchange(
        &tx, advanced, &first, advanced.revision, Change::Unknown, || Ok(3),
    ), Err(Error::Stale)));
    // Both jobs draw from the same 100-token balance. Only 36 remain.
    assert!(matches!(ledger.compare_exchange(
        &tx, advanced, &other, advanced.revision, Change::Reserve, || Ok(3),
    ), Err(Error::Busy)));
    let done = ledger.compare_exchange(
        &tx, advanced, &first, observed.revision, Change::Unknown, || Ok(3),
    )?;
    tx.commit().map_err(|_| Error::Unknown)?;
    let old = ledger.readback(&mut db, &first, |_| Ok(done), || Ok(3))?;
    assert!(matches!(old.allocation, Allocation::Unknown));
    assert_eq!(old.revision, done.revision);
    let untouched = ledger.readback(&mut db, &other, |_| Ok(done), || Ok(3))?;
    assert!(matches!(untouched.allocation, Allocation::Available));
    assert_eq!(untouched.revision, advanced.revision);
    Ok(())
}

#[test]
fn shared_capacity_snapshot_allows_two_jobs_but_never_a_third() -> Result<(), Error> {
    let (base, plan, scope) = inputs();
    let admissions = [0_u64, 1, 2].map(|i| {
        let mut a = base.clone();
        let r = &mut a.request;
        r.job_ref.job += i;
        r.operation_id += i;
        r.permit_ref += i;
        r.budget_reservation.operation_id = r.operation_id;
        r.budget_reservation.id += i;
        r.budget_reservation.capacity = [1, 2, 2, 2, 2];
        a
    });
    let stages = admissions.each_ref().map(|a| fixture(a, &plan, &scope, false));
    let claims = [fresh_claim()?, fresh_claim()?, fresh_claim()?];
    let jobs = [0_usize, 1, 2].map(|i| {
        let mut a = assignment(&stages[i], &claims[i]);
        a.binding = [i as u8 + 1; 32];
        a
    });
    // Independent jobs share account, route, model and role. Tokens and
    // micros would cover all three calls. Only admissions can run out.
    let limits = jobs.iter().map(|a| Limit {
        bucket: Bucket::Job(a.stage.job.job), tokens: 64, micros: 10, admissions: 1,
    }).chain(jobs[0].buckets().into_iter().skip(1).map(|bucket| Limit {
        bucket, tokens: 256, micros: 40, admissions: 2,
    })).collect();
    let (mut db, key, first) = setup_with_limits(&jobs[0], limits)?;
    let ledger = ledger(&key);
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| Error::Invalid)?;
    let second = ledger.assign(&tx, first, &jobs[1], || Ok(1))?;
    let third = ledger.assign(&tx, second, &jobs[2], || Ok(1))?;
    tx.commit().map_err(|_| Error::Unknown)?;

    let mut head = third;
    for (i, prior) in [first, second].into_iter().enumerate() {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| Error::Invalid)?;
        head = ledger.compare_exchange(
            &tx, head, &jobs[i], prior.revision, Change::Reserve, || Ok(2),
        )?;
        let book = ledger.load(&tx, head)?;
        for b in &book.balances {
            if !matches!(b.bucket, Bucket::Job(_)) {
                assert_eq!(b.admissions, 1 - i as u32);
            }
        }
        tx.commit().map_err(|_| Error::Unknown)?;
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| Error::Invalid)?;
    assert!(matches!(ledger.compare_exchange(
        &tx, head, &jobs[2], third.revision, Change::Reserve, || Ok(3),
    ), Err(Error::Busy)));
    tx.commit().map_err(|_| Error::Unknown)?;

    // Commit the refusal as well. No partial third debit may persist.
    let tx = db.transaction().map_err(|_| Error::Invalid)?;
    let book = ledger.load(&tx, head)?;
    for b in &book.balances {
        let expected = match b.bucket {
            Bucket::Job(id) if id == jobs[2].stage.job.job => (64, 10, 1),
            Bucket::Job(_) => (0, 0, 0),
            _ => (128, 20, 0),
        };
        assert_eq!((b.tokens, b.micros, b.admissions), expected);
    }
    for a in &jobs[..2] {
        assert!(matches!(&book.rows[book.position(a)?].state, Status::Reserved));
    }
    assert!(matches!(&book.rows[book.position(&jobs[2])?].state, Status::Available));
    Ok(())
}

#[test]
fn only_a_durable_owner_transition_can_advance_the_checkpoint() -> Result<(), Error> {
    let (admission, plan, scope) = inputs();
    let stage = fixture(&admission, &plan, &scope, false);
    let claim = fresh_claim()?;
    let a = assignment(&stage, &claim);
    let (mut memory, key, head) = setup(&a)?;
    let ledger = ledger(&key);
    let reserve = || Write::Change { allocation_revision: head.revision, change: Change::Reserve };
    assert!(ledger.commit(&mut memory, head, &a, reserve(), || Ok(1)).is_err());
    let root = tempfile::tempdir().map_err(|_| Error::Invalid)?;
    let path = root.path().join("book.db");
    memory.execute("VACUUM INTO ?1", [path.to_str().ok_or(Error::Invalid)?])
        .map_err(|_| Error::Invalid)?;
    let mut db = Connection::open(&path).map_err(|_| Error::Invalid)?;
    db.execute_batch("PRAGMA synchronous=FULL; BEGIN").map_err(|_| Error::Invalid)?;
    assert!(ledger.commit(&mut db, head, &a, reserve(), || Ok(1)).is_err());
    db.execute_batch("ROLLBACK").map_err(|_| Error::Invalid)?;
    let mut times = [1, 2, 1].into_iter();
    assert!(ledger.commit(&mut db, head, &a, reserve(), || times.next().ok_or(Error::Denied)).is_err());
    let proof = ledger.commit(&mut db, head, &a, reserve(), || Ok(2))?;
    assert!(db.is_autocommit());
    let next = proof.successor(ledger.domain, head)?;
    assert_eq!(next.revision, head.revision + 1);
    // SQL ahead of retained head: no retry, no stale read, no synthesized ACK.
    assert!(ledger.commit(&mut db, head, &a, reserve(), || Ok(3)).is_err());
    assert!(ledger.readback(&mut db, &a, |_| Ok(head), || Ok(3)).is_err());
    let row = ledger.readback(&mut db, &a, |_| Ok(next), || Ok(3))?;
    assert!(matches!(row.allocation, Allocation::Reserved));
    let mut samples = [3, 3, 3].into_iter();
    let unknown = Write::Change { allocation_revision: row.revision, change: Change::Unknown };
    assert!(matches!(ledger.commit(&mut db, next, &a, unknown, || samples.next().ok_or(Error::Revoked)),
        Err(Error::Unknown)));
    assert!(ledger.readback(&mut db, &a, |_| Ok(next), || Ok(4)).is_err());
    Ok(())
}
