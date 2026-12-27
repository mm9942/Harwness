use harw_app_adapter::{Error, private_job::*};
use harw_app_adapter_host::*;
use std::{cell::Cell, rc::Rc};
struct Peer;
struct Permit;
struct Fixture {
    peer: Principal,
    a: Admission,
    calls: Rc<Cell<u32>>,
    fault: u8,
    stored: Option<PieceReceipt>,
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
        if self.fault == 3 {
            Err(Error::Unknown)
        } else {
            Ok(())
        }
    }
    fn invoke_once(&mut self, a: &Admission) -> Result<VerifiedOutput, Error> {
        self.calls.set(self.calls.get() + 1);
        if self.fault == 4 {
            return Err(Error::Unknown);
        }
        Ok(VerifiedOutput {
            result: StageResult {
                operation_id: 1,
                status: State::Verified,
                bounded_value: Value::ValidatedBatchRef(1),
                witnesses: vec![a.request.piece_ref],
                actual_resolution_stamp: Some(if self.fault == 5 { [2; 32] } else { [1; 32] }),
                usage: Some(3),
                charge_state: Charge::Reported,
            },
            digest: [9; 32],
            actual: Cost {
                tokens: 3,
                micros: 4,
            },
        })
    }
    fn settle(&mut self, _: &Admission, r: &PieceReceipt, _: &VerifiedOutput) -> Result<(), Error> {
        assert!(self.stored.is_none());
        self.stored = Some(*r);
        if self.fault == 6 {
            Err(Error::Unknown)
        } else {
            Ok(())
        }
    }
}
fn setup(fault: u8) -> (Bridge<Fixture>, Rc<Cell<u32>>) {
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
        claim_epoch: 2,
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
            attempt: 3,
            capacity: [1; 5],
            price_verified: true,
        },
        deadline: 20,
    };
    let mut a = Admission {
        principal: peer.clone(),
        request,
        projection: [1; 32],
        grant_epoch: 1,
        ceiling: Cost {
            tokens: 10,
            micros: 5,
        },
    };
    if fault == 7 {
        a.principal.installation += 1
    }
    if fault == 8 {
        a.ceiling.micros += 1
    }
    let calls = Rc::new(Cell::new(0));
    (
        Bridge::attach(
            Fixture {
                peer,
                a,
                calls: calls.clone(),
                fault,
                stored: None,
            },
            &Peer,
        )
        .unwrap(),
        calls,
    )
}
#[test]
fn receipt_and_replay() {
    let (mut host, calls) = setup(0);
    for _ in 0..2 {
        let Outcome::Committed(r) = host.translate(&Peer, &Permit).unwrap() else {
            panic!()
        };
        assert_eq!(
            (r.operation_id, r.claim_epoch, r.attempt_id, r.usage),
            (1, 2, 3, Some(3))
        );
    }
    assert_eq!(calls.get(), 1);
    host.revoke();
    assert!(matches!(
        host.translate(&Peer, &Permit),
        Err(Error::Revoked)
    ));
}
#[test]
fn denial_before_send() {
    assert_eq!(PRODUCTION, Err(Error::Unsupported));
    for f in [1, 7, 8, 9] {
        let (mut h, c) = setup(f);
        assert!(h.translate(&Peer, &Permit).is_err());
        assert_eq!(c.get(), 0);
    }
}
#[test]
fn no_unknown_replay() {
    for f in [2, 3, 4, 5, 6] {
        let (mut h, c) = setup(f);
        assert!(matches!(
            h.translate(&Peer, &Permit),
            Ok(Outcome::AckUnknown)
        ));
        assert!(!matches!(
            h.translate(&Peer, &Permit),
            Ok(Outcome::Committed(_))
        ));
        assert_eq!(c.get(), if f == 3 { 0 } else { 1 });
    }
}
