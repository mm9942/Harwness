use super::*;
use harw_app_adapter::{Error, private_job::*};
use harw_app_adapter_host::*;
use harw_job_core::{Budget, Job, JobKind, JobScope, RetryPolicy, StoredJob, WorkId};
use harw_job_store::{ClaimTerms, FsJobRecordStore};
use harw_types::{ApprovalActor, TenantId, WorkspaceId};
use jiff::{SignedDuration, Timestamp};
use std::{cell::Cell, rc::Rc};

mod recovery;

struct Peer;
struct Permit;
struct Fixture {
    claim: JobClaim,
    peer: Principal,
    a: Admission,
    calls: Rc<Cell<u32>>,
    fault: u8,
    reservations: usize,
    commits: usize,
    ledger: Option<transaction::Readback>,
}
impl Authority for Fixture {
    type Caller = Peer;
    type Grant = Permit;
    fn bind(&mut self, _: &Peer) -> Result<(Principal, JobRef, Cost), Error> {
        Ok((
            self.peer.clone(),
            self.a.request.job_ref,
            Cost {
                tokens: 10,
                micros: 5,
            },
        ))
    }
    fn now(&self) -> u64 {
        if self.fault == 9 { 20 } else { 1 }
    }
    fn authorize(&mut self, _: &Peer, _: &Permit) -> Result<Admission, Error> {
        if self.fault == 1 {
            return Err(Error::Denied);
        }
        if self.fault == 2 && self.calls.get() > 0 {
            return Err(Error::Revoked);
        }
        Ok(self.a.clone())
    }
    fn reserve(&mut self, _: &Admission) -> Result<(), Error> {
        assert!(self.fault >= 10);
        self.reservations += 1;
        if self.fault == 12 {
            self.a.grant_epoch += 1;
        }
        Ok(())
    }
    fn invoke_once(&mut self, a: &Admission) -> Result<VerifiedOutput, Error> {
        assert_eq!(self.reservations, 1);
        self.calls.set(self.calls.get() + 1);
        let mut output = verified_pair(a).1;
        match self.fault {
            11 => output.result.actual_resolution_stamp = Some([3; 32]),
            13 => self.fault = 2,
            14 => return Err(Error::Unknown),
            15 => output.actual.micros = 6,
            _ => {}
        }
        Ok(output)
    }
    fn settle(&mut self, _: &Admission, _: &PieceReceipt, _: &VerifiedOutput) -> Result<(), Error> {
        assert_eq!(self.fault, 10);
        self.commits += 1;
        Ok(())
    }
}
impl RunnerAuthority for Fixture {
    fn plan_for_claim(
        &mut self,
        _: &Peer,
        _: &JobClaim,
    ) -> Result<(JobPlan, Evidence), Error> {
        let plan = JobPlan {
            owner: 1,
            purpose: Purpose::TranslationOnly,
            manifest_digest: [1; 32],
            ordered_piece_refs: vec![fixture_admission(1).request.piece_ref],
            graph_revision: 1,
            role_resolutions: [(Role::Translate, [1; 32])].into(),
            limits: [1; 32],
            permissions: Access::VerifiedImport,
            retention: Retention {
                curated: false,
                sidecar: false,
            },
            expires_at: 100,
        };
        Ok((plan, Evidence {
            host_jobs: true,
            encrypted_store: true,
            key_lifecycle: self.fault != 3,
            approved: true,
        }))
    }

    fn resolve_claim(
        &mut self,
        _: &Peer,
        _: &Admission,
    ) -> Result<(PermissionTier, RunnerId, JobClaim), Error> {
        Ok((
            PermissionTier::Operator,
            RunnerId::new("worker").unwrap(),
            self.claim.clone(),
        ))
    }
}
impl dispatch::ManagedWorker for Fixture {
    fn check_assignment(&mut self, pin: &dispatch::Assignment<'_>) -> Result<(), Error> {
        pin.check(&self.a, &self.claim)
    }

    fn owner_settlement(&mut self, pin: &dispatch::Assignment<'_>) -> Result<journal::Status, Error> {
        pin.check(&self.a, &self.claim)?;
        if self.commits != 1 {
            return Err(Error::Unknown);
        }
        Ok(journal::Status::Settled {
            result: [2; 32],
            batch_ref: if self.fault == 16 { 74 } else { 73 },
            tokens: 4,
            micros: 1,
            unused_tokens: 6,
            unused_micros: 4,
        })
    }
}

fn fixture_runner() -> (tempfile::TempDir, FsJobRecordStore, Fixture) {
    let dir = tempfile::tempdir().unwrap();
    let store = FsJobRecordStore::create_ambient(dir.path()).unwrap();
    let now = Timestamp::now();
    let mut work = Job::new(
        WorkId::from_str("work-1"),
        JobKind::Worker,
        Budget::unbounded(),
        RetryPolicy {
            max_attempts: 2,
            base_delay: SignedDuration::from_secs(1),
            factor: 2.,
            max_delay: SignedDuration::from_secs(10),
            jitter: 0.,
        },
        now,
    );
    work.mark_ready(now).unwrap();
    let id = work.id.clone();
    store
        .create_job(StoredJob {
            job: work,
            scope: JobScope::new(
                TenantId::from_str("tenant"),
                WorkspaceId::from_str("workspace"),
                ApprovalActor::Operator { id: "owner".into() },
            ),
            input: serde_json::json!({}),
            submitted_at: now,
            not_before: now,
            lease: None,
            lease_epoch: 0,
            completion: None,
            cancellation: None,
            revision: 0,
            trace: None,
        })
        .unwrap();
    let claim = store
        .claim_job(
            &id,
            &RunnerId::new("worker").unwrap(),
            ClaimTerms {
                now,
                lease_ttl: SignedDuration::from_secs(60),
            },
        )
        .unwrap();
    (dir, store, worker(claim))
}

fn worker(claim: JobClaim) -> Fixture {
    let mut a = fixture_admission(claim.token.epoch);
    a.request.budget_reservation.attempt = u64::from(claim.job.attempts) + 1;
    let peer = a.principal.clone();
    Fixture {
        peer,
        a,
        claim,
        calls: Rc::new(Cell::new(0)),
        fault: 0,
        reservations: 0,
        commits: 0,
        ledger: None,
    }
}

#[test]
fn fenced_entrypoint() {
    let (_dir, store, mut host) = fixture_runner();
    let id = host.claim.job.id.clone();
    assert_eq!(
        translate(&mut host, &store, &Peer, &Permit),
        Err(Error::Unsupported)
    );
    let private = tempfile::tempdir().unwrap();
    let wrapper = harw_secrets::LocalHpkeDekWrapper::new(
        "fixture/operation",
        1,
        harw_secrets::CryptoPolicy::strongest(),
        secrecy::SecretBox::new(vec![7; 32].into_boxed_slice()),
    )
    .unwrap();
    journal::Journal::provision_fixture(&private.path().join("v3"), &wrapper).unwrap();
    let journal = journal::Journal::open(&private.path().join("v3"), &wrapper).unwrap();
    host.fault = 3;
    assert_eq!(
        journal.record(&mut host, &store, &Peer, &Permit, journal::Mutation::Reserve),
        Err(Error::Unsupported)
    );
    host.fault = 0;
    host.a.request.budget_reservation.resolution = [2; 32];
    assert_eq!(translate(&mut host, &store, &Peer, &Permit), Err(Error::Denied));
    host.a.request.budget_reservation.resolution = [1; 32];
    host.a.request.budget_reservation.capacity[4] = 0;
    assert_eq!(translate(&mut host, &store, &Peer, &Permit), Err(Error::Busy));
    host.a.request.budget_reservation.capacity[4] = 1;
    host.a.request.piece_ref.source_revision += 1;
    assert_eq!(translate(&mut host, &store, &Peer, &Permit), Err(Error::Stale));
    host.a.request.piece_ref.source_revision -= 1;
    let held = store.records().lock(id.as_str()).unwrap();
    assert_eq!(
        journal.record(
            &mut host,
            &store,
            &Peer,
            &Permit,
            journal::Mutation::Reserve
        ),
        Err(Error::Busy)
    );
    held.release().unwrap();
    assert_eq!(
        journal.record(
            &mut host,
            &store,
            &Peer,
            &Permit,
            journal::Mutation::Reserve
        ),
        Ok(())
    );
    drop(journal);
    let journal = journal::Journal::open(&private.path().join("v3"), &wrapper).unwrap();
    assert!(matches!(
        journal.recover(&mut host, &store, &Peer, &Permit),
        Err(Error::Unsupported)
    ));
    assert_eq!(
        journal.record(
            &mut host,
            &store,
            &Peer,
            &Permit,
            journal::Mutation::Reserve
        ),
        Err(Error::Conflict)
    );
    assert_eq!(
        journal.record(
            &mut host,
            &store,
            &Peer,
            &Permit,
            journal::Mutation::AckUnknown
        ),
        Ok(())
    );
    assert_eq!(
        journal.record(
            &mut host,
            &store,
            &Peer,
            &Permit,
            journal::Mutation::Reserve
        ),
        Err(Error::Conflict)
    );
    // A second logical operation settles only through the authenticated runner.
    host.a.request.operation_id = 2;
    host.a.request.budget_reservation.operation_id = 2;
    host.a.request.budget_reservation.id = 2;
    let (receipt, output) = verified_pair(&host.a);
    assert_eq!(
        journal.record(&mut host, &store, &Peer, &Permit, journal::Mutation::Reserve),
        Ok(())
    );
    let settle = || journal::Mutation::Settle {
        receipt: &receipt,
        output: &output,
    };
    assert_eq!(journal.record(&mut host, &store, &Peer, &Permit, settle()), Ok(()));
    assert_eq!(
        journal.record(&mut host, &store, &Peer, &Permit, settle()),
        Err(Error::Conflict)
    );
    assert!(matches!(
        journal.recover(&mut host, &store, &Peer, &Permit),
        Err(Error::Unsupported)
    ));
    host.claim.token.nonce.push('x');
    assert_eq!(
        translate(&mut host, &store, &Peer, &Permit),
        Err(Error::Stale)
    );
    host.fault = 1;
    assert_eq!(
        translate(&mut host, &store, &Peer, &Permit),
        Err(Error::Denied)
    );
}

fn fixture_admission(epoch: u64) -> Admission {
    let peer = Principal {
        package: "fixture".into(),
        signing_lineage: [1; 32],
        uid: 42,
        tenant: 1,
        workspace: 1,
        device: 1,
        installation: 1,
        profile: 1,
        owner: 1,
        channel_epoch: 1,
    };
    let job = JobRef {
        owner: 1,
        job: 1,
        manifest: [1; 32],
    };
    let request = StageRequest {
        job_ref: job,
        claim_epoch: epoch,
        piece_ref: PieceRef {
            source_revision: 1,
            edition_or_work: 7,
            chapter_or_spine_occurrence: 1,
            paragraph: 1,
            utf8_range: (0, 4),
            protected_group_digest: [1; 32],
            source_hash: [1; 32],
            chunker_version: 1,
        },
        role: Role::Translate,
        operation_id: 1,
        input_digest: [1; 32],
        dependency_stamps: [1; 32],
        permit_ref: 2,
        budget_reservation: Reservation {
            id: 1,
            role: Role::Translate,
            resolution: [1; 32],
            operation_id: 1,
            attempt: 1,
            capacity: [1; 5],
            price_verified: true,
        },
        deadline: 20,
    };
    Admission {
        principal: peer,
        request,
        projection: [1; 32],
        grant_epoch: 1,
        ceiling: Cost {
            tokens: 10,
            micros: 5,
        },
    }
}
#[test]
fn journal_fences_duplicates_and_ambiguous_delivery() {
    use crate::journal::{Failure, Journal, Status};
    use harw_secrets::{CryptoPolicy, LocalHpkeDekWrapper};
    let wrapper = LocalHpkeDekWrapper::new(
        "tests/private-operation",
        1,
        CryptoPolicy::strongest(),
        secrecy::SecretBox::new(vec![0xa5; 32].into_boxed_slice()),
    )
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("v3");
    let path = root.as_path();
    Journal::provision_fixture(path, &wrapper).unwrap();
    let id = "op-work-1-0000000000000001";
    let a = fixture_admission(1);
    let barrier = std::sync::Barrier::new(2);
    let reserve = || {
        barrier.wait();
        let j = Journal::open(path, &wrapper).unwrap();
        j.reserve(id, &a)
    };
    std::thread::scope(|scope| {
        let first = scope.spawn(reserve);
        let second = scope.spawn(reserve);
        let results = [first.join().unwrap(), second.join().unwrap()];
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        assert!(results.contains(&Err(Failure::Occupied)));
    });
    let j = Journal::open(path, &wrapper).unwrap();
    let (r, output) = verified_pair(&a);
    let mut wrong = verified_pair(&a).1;
    wrong.result.actual_resolution_stamp = Some([3; 32]);
    assert_eq!(j.settle(id, &a, &r, &wrong, || Ok(())), Err(Failure::Invalid));
    wrong.result.actual_resolution_stamp = Some([1; 32]);
    wrong.actual.tokens += 1;
    assert_eq!(j.settle(id, &a, &r, &wrong, || Ok(())), Err(Failure::Invalid));
    wrong.actual.tokens -= 1;
    wrong.digest = [3; 32];
    assert_eq!(j.settle(id, &a, &r, &wrong, || Ok(())), Err(Failure::Invalid));
    assert_eq!(
        j.settle(id, &a, &r, &output, || Err(Failure::Invalid)),
        Err(Failure::Invalid)
    );
    assert!(matches!(j.status(id, &a), Ok(Status::Reserved)));
    let settle = || {
        barrier.wait();
        let other = Journal::open(path, &wrapper).unwrap();
        other.settle(id, &a, &r, &output, || Ok(()))
    };
    std::thread::scope(|scope| {
        let first = scope.spawn(settle);
        let second = scope.spawn(settle);
        let results = [first.join().unwrap(), second.join().unwrap()];
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        assert!(results.contains(&Err(Failure::Occupied)));
    });
    let j = Journal::open(path, &wrapper).unwrap();
    assert!(matches!(
        j.status(id, &a),
        Ok(Status::Settled {
            tokens: 4,
            micros: 1,
            ..
        })
    ));
    let mut other = a.clone();
    other.principal.installation += 1;
    assert!(matches!(j.status(id, &other), Err(Failure::Invalid)));
    let unknown = "op-work-1-0000000000000002";
    other.request.operation_id = 2;
    other.request.budget_reservation.operation_id = 2;
    other.request.budget_reservation.id = 2;
    j.reserve(unknown, &other).unwrap();
    j.unknown(unknown, &other).unwrap();
    assert_eq!(j.reserve(unknown, &other), Err(Failure::Occupied));
    assert!(matches!(j.status(unknown, &other), Ok(Status::AckUnknown)));

    // Exercise the real store's quarantine path against a disposable fixture.
    let mutable = path.join("records").join(format!("{unknown}.json"));
    std::fs::write(&mutable, b"{").unwrap();
    assert_eq!(j.unknown(unknown, &other), Err(Failure::Uncertain));
    assert!(!mutable.exists());
    drop(j);
    let reopened = Journal::open(path, &wrapper).unwrap();
    assert_eq!(reopened.reserve(unknown, &other), Err(Failure::Occupied));
    assert!(matches!(reopened.status(unknown, &other), Err(Failure::Uncertain)));
}


fn verified_pair(a: &Admission) -> (PieceReceipt, VerifiedOutput) {
    let r = PieceReceipt {
        job_ref: a.request.job_ref,
        piece_ref: a.request.piece_ref,
        operation_id: a.request.operation_id,
        attempt_id: 1,
        claim_epoch: a.request.claim_epoch,
        dependency_digest: [1; 32],
        execution_digest: [1; 32],
        projection_digest: [1; 32],
        result_digest: [2; 32],
        usage: Some(4),
        charge_state: Charge::Reported,
        state: State::Committed,
    };
    let output = VerifiedOutput {
        result: StageResult {
            operation_id: r.operation_id,
            status: State::Verified,
            bounded_value: Value::ValidatedBatchRef(73),
            witnesses: vec![r.piece_ref],
            actual_resolution_stamp: Some(r.execution_digest),
            usage: r.usage,
            charge_state: Charge::Reported,
        },
        digest: r.result_digest,
        actual: Cost { tokens: 4, micros: 1 },
    };
    (r, output)
}

#[test]
fn managed_dispatch_is_fenced_and_never_replayed() {
    use journal::{Journal, Status};
    let wrapper = harw_secrets::LocalHpkeDekWrapper::new(
        "fixture/operation", 1, harw_secrets::CryptoPolicy::strongest(),
        secrecy::SecretBox::new(vec![7; 32].into_boxed_slice()),
    ).unwrap();
    for fault in 10..=15 {
        let (_dir, store, mut host) = fixture_runner();
        let private = tempfile::tempdir().unwrap();
        journal::Journal::provision_fixture(&private.path().join("v3"), &wrapper).unwrap();
        let assigned = host.claim.clone();
        let run = |host: &mut Fixture, claim: &JobClaim| {
            let journal = Journal::open(&private.path().join("v3"), &wrapper).unwrap();
            dispatch::run_one(host, &store, &journal, &Peer, &Permit, claim)
        };
        let mut stale = assigned.clone();
        stale.token.nonce.push('x');
        host.fault = fault;
        assert!(matches!(run(&mut host, &stale), Err(Error::Stale)));
        assert_eq!(host.reservations, 0);
        let original = host.a.clone();
        for _ in 0..2 {
            let result = run(&mut host, &assigned);
            if fault == 10 {
                assert!(matches!(result, Ok(Status::Settled {
                    batch_ref: 73, tokens: 4, micros: 1, ..
                })));
            } else {
                assert!(matches!(result, Ok(Status::AckUnknown)));
            }
            // Restore the original authorization only for reading after restart.
            host.a = original.clone();
            host.fault = fault;
        }
        host.a.request.budget_reservation.capacity[0] += 1;
        assert!(matches!(run(&mut host, &assigned), Ok(Status::AckUnknown)));
        assert_eq!(host.reservations, 1);
        assert_eq!(host.calls.get(), if fault == 12 { 0 } else { 1 });
        assert_eq!(host.commits, if fault == 10 { 1 } else { 0 });
    }
}


#[test]
fn allocation_cannot_fund_two_operations_or_disclose_a_divergent_receipt() {
    let (_dir, store, mut host) = fixture_runner();
    let private = tempfile::tempdir().unwrap();
    let wrapper = harw_secrets::LocalHpkeDekWrapper::new(
        "fixture/operation", 1, harw_secrets::CryptoPolicy::strongest(),
        secrecy::SecretBox::new(vec![7; 32].into_boxed_slice()),
    ).unwrap();
    journal::Journal::provision_fixture(&private.path().join("v3"), &wrapper).unwrap();
    let assigned = host.claim.clone();
    let run = |host: &mut Fixture| {
        let j = journal::Journal::open(&private.path().join("v3"), &wrapper).unwrap();
        dispatch::run_one(host, &store, &j, &Peer, &Permit, &assigned)
    };
    host.fault = 10;
    assert!(matches!(run(&mut host), Ok(journal::Status::Settled {
        unused_tokens: 6, unused_micros: 4, ..
    })));
    host.fault = 16;
    assert!(matches!(run(&mut host), Err(Error::Stale)));
    host.fault = 10;
    host.a.request.operation_id = 2;
    host.a.request.budget_reservation.operation_id = 2;
    assert!(matches!(run(&mut host), Ok(journal::Status::AckUnknown)));
    assert_eq!((host.reservations, host.calls.get(), host.commits), (1, 1, 1));
}


#[test]
fn legacy_history_without_allocation_proof_is_preserved_and_blocked() {
    let dir = tempfile::tempdir().unwrap();
    let wrapper = harw_secrets::LocalHpkeDekWrapper::new(
        "fixture/legacy", 1, harw_secrets::CryptoPolicy::strongest(),
        secrecy::SecretBox::new(vec![7; 32].into_boxed_slice()),
    ).unwrap();
    let records = dir.path().join("records");
    std::fs::create_dir(&records).unwrap();
    let old = records.join("used-op-work-1-0000000000000001.json");
    let sentinel = b"legacy operation marker without allocation index";
    std::fs::write(&old, sentinel).unwrap();
    assert!(matches!(journal::Journal::open(dir.path(), &wrapper), Err(journal::Failure::Invalid)));
    assert!(journal::Journal::provision_fixture(dir.path(), &wrapper).is_err());
    assert_eq!(std::fs::read(old).unwrap().as_slice(), sentinel);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

fn owner_domain() -> journal::JournalDomain {
    journal::JournalDomain { owner: 1, incarnation: [7; 32], generation: 1 }
}

mod owner_fault {
    pub(super) const SUCCESS: u8 = 29;
    pub(super) const LOST_HOLD_ACK: u8 = 30;
    pub(super) const WRONG_BATCH: u8 = 31;
    pub(super) const WRONG_BINDING: u8 = 32;
    pub(super) const WRONG_CLAIM: u8 = 33;
    pub(super) const LOST_CAS: u8 = 34;
    pub(super) const GRANT_CHANGED: u8 = 35;
    pub(super) const AMBIGUOUS: u8 = 36;
    pub(super) const DOUBLE_BEGIN: u8 = 37;
    pub(super) const REVISION_CHANGED: u8 = 38;
    pub(super) const WRONG_DOMAIN: u8 = 39;
    pub(super) const LOST_SETTLEMENT_ACK: u8 = 40;
    pub(super) const BINDING_CHANGED_AT_CAS: u8 = 41;
}
use owner_fault::*;

// A faultable owner record for guard tests only. The existing Bridge remains
// the sole caller of Authority::invoke_once.
impl transaction::OwnerLedger for Fixture {
    fn readback(&mut self, _: &Peer, _: &Permit, _: &JobClaim, _: &Admission)
        -> Result<transaction::Readback, Error> {
        let mut row = self.ledger.clone().unwrap_or_else(|| transaction::Readback {
            domain: owner_domain(),
            binding: [8; 32],
            admission: self.a.clone(),
            claim: self.claim.clone(),
            revision: 1,
            allocation: transaction::Allocation::Available,
        });
        match self.fault {
            WRONG_BINDING => row.binding = [9; 32],
            WRONG_CLAIM => row.claim.token.nonce.push('x'),
            WRONG_DOMAIN => row.domain.generation += 1,
            _ => {}
        }
        Ok(row)
    }

    fn compare_exchange(&mut self, caller: &Peer, grant: &Permit, previous: &transaction::Readback,
        change: transaction::Change<'_>) -> Result<u64, Error> {
        use transaction::{Allocation, Change};
        let mut row = self.readback(caller, grant, &previous.claim, &previous.admission)?;
        // Change the approved binding at the same revision, between read and CAS.
        if self.fault == BINDING_CHANGED_AT_CAS { row.binding = [9; 32]; }
        let pin = dispatch::Assignment { claim: &previous.claim, admission: &previous.admission };
        if row.revision != previous.revision || self.fault == LOST_CAS
            || row.domain != previous.domain || row.binding != previous.binding
            || pin.check(&row.admission, &row.claim).is_err()
            || !matches!((&previous.allocation, &row.allocation),
                (Allocation::Available, Allocation::Available)
                | (Allocation::Reserved, Allocation::Reserved))
        {
            return Err(Error::Conflict);
        }
        row.allocation = match (&row.allocation, change) {
            (Allocation::Available, Change::Reserve) => {
                self.reservations += 1;
                Allocation::Reserved
            }
            (Allocation::Reserved, Change::Unknown) => Allocation::AckUnknown,
            (Allocation::Reserved, Change::Settle { receipt, output }) => {
                let Value::ValidatedBatchRef(batch) = &output.result.bounded_value
                    else { return Err(Error::Denied); };
                self.commits += 1;
                Allocation::Settled {
                    receipt: *receipt,
                    batch: if self.fault == WRONG_BATCH { 74 } else { *batch },
                    actual: output.actual,
                }
            }
            _ => return Err(Error::Conflict),
        };
        row.revision += 1;
        let revision = row.revision;
        self.ledger = Some(row);
        if self.fault == LOST_HOLD_ACK || (self.fault == LOST_SETTLEMENT_ACK && self.commits == 1) {
            return Err(Error::Unknown);
        }
        Ok(revision)
    }
}

#[test]
fn owner_guard_requires_both_records_and_never_dispatches() {
    use transaction::{Allocation, Transaction};
    let wrapper = harw_secrets::LocalHpkeDekWrapper::new(
        "fixture/operation", 1, harw_secrets::CryptoPolicy::strongest(),
        secrecy::SecretBox::new(vec![7; 32].into_boxed_slice()),
    ).unwrap();
    for fault in [SUCCESS, LOST_HOLD_ACK, WRONG_BATCH, WRONG_BINDING, WRONG_CLAIM,
        LOST_CAS, GRANT_CHANGED, AMBIGUOUS, DOUBLE_BEGIN, REVISION_CHANGED,
        WRONG_DOMAIN, LOST_SETTLEMENT_ACK, BINDING_CHANGED_AT_CAS] {
        let (_dir, store, mut host) = fixture_runner();
        let private = tempfile::tempdir().unwrap();
        let path = private.path().join("owner");
        journal::Journal::provision_owner(&path, &wrapper, owner_domain()).unwrap();
        let changed = journal::JournalDomain { generation: 2, ..owner_domain() };
        assert!(journal::Journal::provision_owner(&path, &wrapper, changed).is_err());
        assert!(journal::Journal::open_owner(&path, &wrapper, changed).is_err());
        let assigned = host.claim.clone();
        let a = host.a.clone();
        let (receipt, output) = verified_pair(&a);
        host.fault = fault;
        {
            let j = journal::Journal::open_owner(&path, &wrapper, owner_domain()).unwrap();
            let mut tx = Transaction::new(&store, &j, &assigned, &a, [8; 32]).unwrap();
            let reserved = tx.reserve(&mut host, &Peer, &Permit);
            match fault {
                LOST_HOLD_ACK | LOST_CAS | BINDING_CHANGED_AT_CAS => assert_eq!(reserved, Err(Error::Unknown)),
                WRONG_BINDING | WRONG_CLAIM | WRONG_DOMAIN => {
                    assert_eq!(reserved, Err(Error::Stale));
                    assert_eq!(host.reservations, 0);
                    // Initial identity failure must not have occupied either marker.
                    host.fault = 0;
                    let mut approved = Transaction::new(&store, &j, &assigned, &a, [8; 32]).unwrap();
                    approved.reserve(&mut host, &Peer, &Permit).unwrap();
                    approved.unknown(&mut host, &Peer, &Permit).unwrap();
                    assert_eq!(host.calls.get(), 0);
                    continue;
                }
                _ => {
                    reserved.unwrap();
                    if fault == GRANT_CHANGED {
                        host.a.grant_epoch += 1;
                        assert_eq!(tx.begin(&mut host, &Peer, &Permit), Err(Error::Stale));
                        host.a = a.clone();
                    } else {
                        tx.begin(&mut host, &Peer, &Permit).unwrap();
                        match fault {
                            AMBIGUOUS => {
                                tx.unknown(&mut host, &Peer, &Permit).unwrap();
                                assert!(matches!(&host.ledger.as_ref().unwrap().allocation,
                                    Allocation::AckUnknown));
                            }
                            DOUBLE_BEGIN => assert_eq!(tx.begin(&mut host, &Peer, &Permit), Err(Error::Conflict)),
                            REVISION_CHANGED => {
                                host.ledger.as_mut().unwrap().revision += 1;
                                assert_eq!(tx.settle(&mut host, &Peer, &Permit, &receipt, &output),
                                    Err(Error::Unknown));
                            }
                            _ => {
                                let settled = tx.settle(&mut host, &Peer, &Permit, &receipt, &output);
                                if matches!(fault, WRONG_BATCH | LOST_SETTLEMENT_ACK) { assert_eq!(settled, Err(Error::Unknown)); }
                                else { settled.unwrap(); }
                            }
                        }
                    }
                }
            }
            assert_eq!(tx.begin(&mut host, &Peer, &Permit), Err(Error::Conflict));
        }
        let j = journal::Journal::open_owner(&path, &wrapper, owner_domain()).unwrap();
        let mut restarted = Transaction::new(&store, &j, &assigned, &a, [8; 32]).unwrap();
        host.fault = 0;
        assert_eq!(restarted.reserve(&mut host, &Peer, &Permit), Err(Error::Unknown));
        let verified = restarted.verify(&mut host, &Peer, &Permit, &receipt, &output);
        if fault == SUCCESS {
            verified.unwrap();
            host.fault = 1;
            assert_eq!(restarted.verify(&mut host, &Peer, &Permit, &receipt, &output),
                Err(Error::Denied));
        } else if fault == LOST_SETTLEMENT_ACK {
            assert_eq!(verified, Err(Error::Unknown));
            let mut wrong = receipt;
            wrong.result_digest = [9; 32];
            assert!(restarted.reconcile(&mut host, &Peer, &Permit, &wrong, &output).is_err());
            for _ in 0..2 {
                restarted.reconcile(&mut host, &Peer, &Permit, &receipt, &output).unwrap();
                restarted.verify(&mut host, &Peer, &Permit, &receipt, &output).unwrap();
            }
        } else {
            assert!(verified.is_err());
            assert!(restarted.reconcile(&mut host, &Peer, &Permit, &receipt, &output).is_err());
        }
        assert_eq!(host.reservations, if matches!(fault, LOST_CAS | BINDING_CHANGED_AT_CAS) { 0 } else { 1 });
        assert_eq!(host.commits, if matches!(fault, SUCCESS | WRONG_BATCH | LOST_SETTLEMENT_ACK) { 1 } else { 0 });
        assert_eq!(host.calls.get(), 0);
    }
}
