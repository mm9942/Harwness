use super::*;
use crate::review::tests::{fixture, inputs};
use harw_job_core::{Budget, Job, JobScope, RetryPolicy, StoredJob, WorkId};
use harw_secrets::{CryptoPolicy, LocalHpkeDekWrapper};
use harw_types::{ApprovalActor, TenantId, WorkspaceId};
use jiff::{SignedDuration, Timestamp};
use rusqlite::{Connection, TransactionBehavior};

fn fresh_claim() -> Result<JobClaim, Error> {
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

fn assignment<'a>(stage: &'a Stage<'a>, claim: &'a JobClaim) -> Assignment<'a> {
    Assignment {
        stage, claim, binding: [1; 32], recipient: [2; 32],
        account: [3; 32], route: [4; 32], model: [5; 32],
    }
}

fn setup(a: &Assignment<'_>) -> Result<(Connection, LocalHpkeDekWrapper, Head), Error> {
    let key = LocalHpkeDekWrapper::new("fixture/owner", 1, CryptoPolicy::strongest(),
        secrecy::SecretBox::new(vec![7; 32].into_boxed_slice())).map_err(|_| Error::Invalid)?;
    let mut db = Connection::open_in_memory().map_err(|_| Error::Invalid)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| Error::Invalid)?;
    let ledger = ledger(&key);
    let limits = a.buckets().into_iter().map(|bucket| Limit {
        bucket, tokens: 100, micros: 40, admissions: 2,
    }).collect();
    let head = ledger.provision(&tx, limits, || Ok(()))?;
    assert!(ledger.readback(&tx, head, a, || Ok(1)).is_err());
    let assigned = ledger.assign(&tx, head, a, || Ok(1))?;
    assert!(ledger.assign(&tx, assigned, a, || Ok(1)).is_err());
    tx.commit().map_err(|_| Error::Unknown)?;
    Ok((db, key, assigned))
}

fn ledger(key: &dyn DekWrapper) -> Ledger<'_> {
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
    assert!(ledger.compare_exchange(&tx, head, &a, Change::Reserve,
        || Err(Error::Revoked)).is_err());
    assert!(ledger.compare_exchange(&tx, head, &a, Change::Reserve, || Ok(50)).is_err());
    let held = ledger.compare_exchange(&tx, head, &a, Change::Reserve, || Ok(1))?;
    assert!(ledger.compare_exchange(&tx, head, &a, Change::Reserve, || Ok(1)).is_err());
    assert!(ledger.compare_exchange(&tx, held, &a, Change::Reserve, || Ok(1)).is_err());
    a.recipient[0] ^= 1;
    assert!(ledger.readback(&tx, held, &a, || Ok(1)).is_err());
    a.recipient[0] ^= 1;
    let unknown = ledger.compare_exchange(&tx, held, &a, Change::Unknown, || Ok(2))?;
    tx.commit().map_err(|_| Error::Unknown)?;
    let tx = db.transaction().map_err(|_| Error::Invalid)?;
    assert!(ledger.reopen(&tx, unknown, &a, || Ok(3)).is_err());
    assert!(matches!(ledger.readback(&tx, unknown, &a, || Ok(3))?, Allocation::Unknown));
    assert!(ledger.compare_exchange(&tx, unknown, &a, Change::Reserve, || Ok(3)).is_err());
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
    assert!(book.transition(&a, Change::Reserve).is_err());
    assert!(book.balances.iter().all(|b| b.tokens == 100 && b.admissions == 2));
    assert!(matches!(&book.rows[book.position(&a)?].state, Status::Available));
    Ok(())
}

#[test]
fn settlement_and_refund_are_one_commit_and_only_the_exact_result_reopens() -> Result<(), Error> {
    let (admission, plan, scope) = inputs();
    let stage = fixture(&admission, &plan, &scope, false);
    let claim = fresh_claim()?;
    let a = assignment(&stage, &claim);
    let (mut db, key, head) = setup(&a)?;
    let ledger = ledger(&key);
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| Error::Invalid)?;
    let held = ledger.compare_exchange(&tx, head, &a, Change::Reserve, || Ok(1))?;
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
    assert!(ledger.compare_exchange(&tx, held, &a, settle("other"), || Ok(2)).is_err());
    let aborted = ledger.compare_exchange(&tx, held, &a, settle("fixture literal"), || Ok(2))?;
    tx.rollback().map_err(|_| Error::Unknown)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| Error::Invalid)?;
    assert!(ledger.readback(&tx, aborted, &a, || Ok(2)).is_err());
    assert!(matches!(ledger.readback(&tx, held, &a, || Ok(2))?, Allocation::Reserved));
    let done = ledger.compare_exchange(&tx, held, &a, settle("fixture literal"), || Ok(2))?;
    tx.commit().map_err(|_| Error::Unknown)?;
    let tx = db.transaction().map_err(|_| Error::Invalid)?;
    assert!(ledger.compare_exchange(&tx, done, &a, settle("fixture literal"), || Ok(3)).is_err());
    let book = ledger.load(&tx, done)?;
    assert!(book.balances.iter().all(|b| (b.tokens, b.micros, b.admissions) == (98, 39, 1)));
    let sealed = ledger.reopen(&tx, done, &a, || Ok(3))?;
    assert!(sealed.matches(&stage, &claim, a.binding, a.recipient));
    assert!(!sealed.matches(&stage, &claim, [9; 32], a.recipient));
    assert!(!sealed.matches(&stage, &claim, a.binding, [9; 32]));
    assert!(!sealed.matches(&stage, &fresh_claim()?, a.binding, a.recipient));
    let Allocation::Settled(row) = ledger.readback(&tx, done, &a, || Ok(3))? else {
        return Err(Error::Stale);
    };
    assert!(row.output.actual == output.actual && row.receipt.result_digest == output.digest);
    assert!(matches!(&row.value, Opened::Literal(text) if text.as_str() == "fixture literal"));
    Ok(())
}
