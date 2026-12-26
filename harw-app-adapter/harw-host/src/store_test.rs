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
        panic!("must not reserve")
    }
    fn invoke_once(&mut self, _: &Admission) -> Result<VerifiedOutput, Error> {
        panic!("must not invoke")
    }
    fn settle(&mut self, _: &Admission, _: &PieceReceipt, _: &VerifiedOutput) -> Result<(), Error> {
        panic!("must not settle")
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
fn claimed_worker(store: &FsJobRecordStore) -> Fixture {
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
    worker(claim)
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
    }
}

#[test]
fn fenced_entrypoint() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsJobRecordStore::create_ambient(dir.path()).unwrap();
    let mut host = claimed_worker(&store);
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
    let journal = journal::Journal::open(private.path(), &wrapper).unwrap();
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
    let journal = journal::Journal::open(private.path(), &wrapper).unwrap();
    assert!(matches!(
        journal.recover(&mut host, &store, &Peer, &Permit),
        Ok(journal::Status::AckUnknown)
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
    let a = Admission {
        principal: peer.clone(),
        request,
        projection: [1; 32],
        grant_epoch: 1,
        ceiling: Cost {
            tokens: 10,
            micros: 5,
        },
    };
    a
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
    let path = dir.path();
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
    let r = PieceReceipt {
        job_ref: a.request.job_ref,
        piece_ref: a.request.piece_ref,
        operation_id: 1,
        attempt_id: 1,
        claim_epoch: 1,
        dependency_digest: [1; 32],
        execution_digest: [1; 32],
        projection_digest: [1; 32],
        result_digest: [2; 32],
        usage: Some(4),
        charge_state: Charge::Reported,
        state: State::Committed,
    };
    assert_eq!(
        j.settle(id, &a, &r, 1, || Err(Failure::Invalid)),
        Err(Failure::Invalid)
    );
    assert!(matches!(j.status(id, &a), Ok(Status::Reserved)));
    let settle = || {
        barrier.wait();
        let other = Journal::open(path, &wrapper).unwrap();
        other.settle(id, &a, &r, 1, || Ok(()))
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

