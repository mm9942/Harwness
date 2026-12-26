use super::*;
use harw_app_adapter::{Error, private_job::*};
use harw_app_adapter_host::*;
use harw_job_core::{Budget, Job, JobKind, JobScope, RetryPolicy, StoredJob, WorkId};
use harw_job_store::{ClaimTerms, FsJobRecordStore};
use harw_types::{ApprovalActor, TenantId, WorkspaceId};
use jiff::{SignedDuration, Timestamp};
use std::{cell::Cell, rc::Rc};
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
#[test]
fn fenced_entrypoint() {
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
        claim_epoch: claim.token.epoch,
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
    let mut host = Fixture {
        peer,
        a,
        claim,
        calls: Rc::new(Cell::new(0)),
        fault: 0,
    };
    assert_eq!(
        translate(&mut host, &store, &Peer, &Permit),
        Err(Error::Unsupported)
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
