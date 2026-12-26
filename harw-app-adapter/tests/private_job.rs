use harw_app_adapter::{Error, private_job::*};
fn piece(n: u64) -> PieceRef {
    PieceRef {
        source_revision: 1,
        edition_or_work: 7,
        chapter_or_spine_occurrence: n,
        paragraph: 1,
        utf8_range: (0, 30),
        protected_group_digest: [1; 32],
        source_hash: [n as u8; 32],
        chunker_version: 1,
    }
}
fn job() -> JobRef {
    JobRef {
        owner: 1,
        job: 2,
        manifest: [1; 32],
    }
}
fn evidence() -> Evidence {
    Evidence {
        host_jobs: true,
        encrypted_store: true,
        key_lifecycle: true,
        approved: true,
    }
}
fn plan() -> JobPlan {
    JobPlan {
        owner: 1,
        purpose: Purpose::TranslationOnly,
        manifest_digest: [1; 32],
        ordered_piece_refs: (1..=3).map(piece).collect(),
        graph_revision: 1,
        role_resolutions: [
            (Role::Translate, [1; 32]),
            (Role::ExtractRelations, [2; 32]),
        ]
        .into(),
        limits: [1; 32],
        permissions: Access::VerifiedImport,
        retention: Retention {
            curated: true,
            sidecar: true,
        },
        expires_at: 100,
    }
}
fn request(n: u64) -> StageRequest {
    StageRequest {
        job_ref: job(),
        claim_epoch: 1,
        piece_ref: piece(n),
        role: Role::Translate,
        operation_id: n,
        input_digest: [1; 32],
        dependency_stamps: [1; 32],
        permit_ref: 1,
        budget_reservation: Reservation {
            id: n,
            role: Role::Translate,
            resolution: [1; 32],
            operation_id: n,
            attempt: 1,
            capacity: [1; 5],
            price_verified: true,
        },
        deadline: 90,
    }
}
fn receipt(n: u64) -> PieceReceipt {
    PieceReceipt {
        job_ref: job(),
        piece_ref: piece(n),
        operation_id: n,
        attempt_id: 1,
        claim_epoch: 1,
        dependency_digest: [1; 32],
        execution_digest: [1; 32],
        projection_digest: [1; 32],
        result_digest: [2; 32],
        usage: Some(2),
        charge_state: Charge::Reported,
        state: State::Committed,
    }
}
#[test]
fn j1() {
    let mut p = plan();
    let pages = |count: usize| {
        (0..count)
            .map(|i| piece(1 + 3 * i as u64 / count as u64))
            .collect::<std::collections::BTreeSet<_>>()
    };
    assert!(pages(10) == pages(17));
    p.ordered_piece_refs[1].source_hash = [9; 32];
    assert_eq!(
        p.check_stage(&request(2), job(), 1, 1, evidence()),
        Err(Error::Stale)
    );
    assert!(p.check_stage(&request(1), job(), 1, 1, evidence()).is_ok());
    assert_eq!(
        p.check_stage(&request(1), job(), 2, 1, evidence()),
        Err(Error::Stale)
    );
}
#[test]
fn j2() {
    let p = plan();
    let mut r = request(3);
    r.role = Role::ExtractRelations;
    r.budget_reservation.role = r.role;
    r.budget_reservation.resolution = [2; 32];
    let result = |n| StageResult {
        operation_id: 3,
        status: State::Verified,
        bounded_value: Value::Relations(
            (0..n)
                .map(|i| Candidate {
                    kind: if i == 0 {
                        Relation::AgeAtEvent(17)
                    } else {
                        Relation::AdoptiveSibling
                    },
                    span: (0, 2),
                    subject: 1,
                    event: 2,
                })
                .collect(),
        ),
        witnesses: vec![piece(3)],
        actual_resolution_stamp: Some([2; 32]),
        usage: None,
        charge_state: Charge::Reported,
    };
    assert!(result(2).validate(&r).is_ok());
    assert_eq!(result(9).validate(&r), Err(Error::Invalid));
    assert!(!p.permits_prior(
        Purpose::TranslationOnly,
        &piece(3),
        &piece(2),
        Frontier::Job {
            validated: 3,
            granted: true
        }
    ));
    assert!(p.permits_prior(
        Purpose::TranslationOnly,
        &piece(1),
        &piece(2),
        Frontier::Job {
            validated: 3,
            granted: true
        }
    ));
    assert!(!p.permits_prior(
        Purpose::TranslationOnly,
        &piece(1),
        &piece(2),
        Frontier::Reader { confirmed: 0 }
    ));
    for purpose in [Purpose::Chat, Purpose::Generation] {
        assert!(!p.permits_prior(
            purpose,
            &piece(1),
            &piece(2),
            Frontier::Reader { confirmed: 3 }
        ));
    }
}
#[test]
fn j3() {
    let mut r = request(1);
    r.budget_reservation.capacity[4] = 0;
    assert_eq!(
        plan().check_stage(&r, job(), 1, 1, evidence()),
        Err(Error::Busy)
    );
    assert_eq!(
        retry_delay(Delivery::UnprocessedTransient, true, 0, 90, 1, 100),
        None
    );
    assert_eq!(
        retry_delay(Delivery::UnprocessedTransient, true, 1, 20, 1, 100),
        Some(20)
    );
    assert_eq!(
        retry_delay(Delivery::UnprocessedTransient, true, 2, 0, 1, 100),
        None
    );
    assert_eq!(retry_delay(Delivery::AckUnknown, true, 0, 0, 1, 100), None);
}
#[test]
fn j4() {
    let p = plan();
    let valid = |r: &PieceReceipt| r.check_commit(&request(r.operation_id), [1; 32]).is_ok();
    assert_eq!(p.watermark(job(), &[receipt(1), receipt(3)], valid), 1);
    let mut rows = [receipt(1), receipt(2), receipt(3)];
    assert_eq!(p.watermark(job(), &rows, valid), 3);
    rows[1].dependency_digest = [9; 32];
    assert_eq!(p.watermark(job(), &rows, valid), 1);
    assert_eq!(p.watermark(JobRef { owner: 9, ..job() }, &rows, valid), 0);
}
#[test]
fn j5() {
    let p = plan();
    for cause in [End::Cancel, End::Expiry, End::Complete] {
        let c = p.retention.cleanup(cause, true).unwrap();
        assert!(c.revoke_working && c.keep_curated && c.keep_sidecar);
    }
    let c = p.retention.cleanup(End::Forget, false).unwrap();
    assert!(c.purge_views && !c.keep_curated && !c.keep_sidecar);
    assert!(p.retention.cleanup(End::Complete, false).is_err());
    assert!(p.admit(job(), 100, evidence()).is_err());
}
#[test]
fn j6() {
    let mut p = plan();
    p.permissions = Access::Denied;
    assert_eq!(p.admit(job(), 1, evidence()), Err(Error::Denied));
    p.permissions = Access::AuthorizedSnapshot;
    assert_eq!(
        p.admit(
            job(),
            1,
            Evidence {
                host_jobs: false,
                ..evidence()
            }
        ),
        Err(Error::Unsupported)
    );
    assert_eq!(
        p.admit(
            job(),
            1,
            Evidence {
                encrypted_store: false,
                ..evidence()
            }
        ),
        Err(Error::Unsupported)
    );
    assert!(p.check_stage(&request(2), job(), 1, 1, evidence()).is_ok());
    assert!(p.check_stage(&request(4), job(), 1, 1, evidence()).is_err());
    assert!(!p.permits_prior(
        Purpose::TranslationOnly,
        &piece(4),
        &piece(3),
        Frontier::Job {
            validated: 4,
            granted: true
        }
    ));
}

#[test]
fn sparse_reader_coverage_is_independent_of_batch_completion() {
    let mut p = plan();
    p.ordered_piece_refs.push(piece(4));
    let receipts = [receipt(1), receipt(2), receipt(3)];
    for labels in [vec![], vec![1], vec![1, 3]] {
        // Simulate exact authenticated PieceRef membership, never a client cursor.
        let confirmed: std::collections::BTreeSet<_> = labels.iter().copied().map(piece).collect();
        let prefix = p
            .ordered_piece_refs
            .iter()
            .take_while(|f| confirmed.contains(*f))
            .count();
        for validated in [0, p.watermark(job(), &receipts, |_| true)] {
            for i in 1..=3 {
                let allowed = |frontier| {
                    p.permits_prior(Purpose::TranslationOnly, &piece(i), &piece(4), frontier)
                };
                assert_eq!(
                    allowed(Frontier::Reader { confirmed: prefix }),
                    i == 1 && !labels.is_empty()
                );
                assert_eq!(
                    allowed(Frontier::Job {
                        validated,
                        granted: true
                    }),
                    validated == 3
                );
            }
        }
    }
}
