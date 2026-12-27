use harw_app_adapter::*;
fn source() -> SourceRef {
    SourceRef {
        dialect: Dialect::Browser,
        document: 1,
        revision: 2,
    }
}
fn snap() -> Snapshot {
    Snapshot {
        source: source(),
        slots: vec![TextSlot {
            id: 5,
            text: "A".into(),
        }],
    }
}
fn open(
    major: u16,
    required: Operation,
    approved: bool,
) -> Result<(AppAdapterHost, AppAdapterClient), Error> {
    AppAdapterHost::builder(source()).register_local(
        Manifest {
            major,
            dialect: Dialect::Browser,
            required,
        },
        approved,
    )
}
#[test]
fn admission() {
    assert!(matches!(
        open(2, Operation::Preview, true),
        Err(Error::Version)
    ));
    assert!(matches!(
        open(1, Operation::Preview, false),
        Err(Error::Denied)
    ));
    for op in [
        Operation::TranslationJob,
        Operation::Translate,
        Operation::Context,
        Operation::Chat,
        Operation::Execute,
    ] {
        assert!(matches!(open(1, op, true), Err(Error::Unsupported)));
    }
}
#[test]
fn isolation() {
    let (h, c) = open(1, Operation::Preview, true).unwrap();
    let mut s = snap();
    s.source.dialect = Dialect::Reader;
    assert_eq!(c.start(1, s), Err(Error::Stale));
    c.start(1, snap()).unwrap();
    assert_eq!(
        h.review(
            1,
            SourceRef {
                revision: 3,
                ..source()
            }
        ),
        Err(Error::Stale)
    );
    h.revoke();
    assert_eq!(c.cancel(1), Err(Error::Revoked));
    let (_h2, c2) = open(1, Operation::Preview, true).unwrap();
    assert_eq!(c2.observe(1), Err(Error::Unknown));
}
#[test]
fn backpressure() {
    let (h, c) = open(1, Operation::Preview, true).unwrap();
    let r = c.start(1, snap()).unwrap();
    assert_eq!(c.start(1, snap()), Ok(r));
    let mut other = snap();
    other.slots[0].text = "B".into();
    assert_eq!(c.start(1, other), Err(Error::Conflict));
    assert_eq!(c.start(2, snap()), Err(Error::Busy));
    c.cancel(1).unwrap();
    assert_eq!(h.review(1, source()), Err(Error::Conflict));
    assert_eq!(c.start(1, snap()), Err(Error::Conflict));
    c.start(2, snap()).unwrap();
    assert_eq!(h.preview(2).unwrap()[0].text, "A");
    h.review(2, source()).unwrap();
    assert_eq!(c.observe(2).unwrap().status, Status::Reviewed);
    drop(h);
    assert_eq!(c.observe(2), Err(Error::Revoked));
}
#[test]
fn bounded() {
    let (_host, c) = open(1, Operation::Preview, true).unwrap();
    let mut dup = snap();
    dup.slots.push(TextSlot {
        id: 5,
        text: "B".into(),
    });
    assert_eq!(c.start(1, dup), Err(Error::Invalid));
    let mut big = snap();
    big.slots[0].text = "ä".repeat(2049);
    assert_eq!(c.start(1, big), Err(Error::Invalid));
    for id in 1..=128 {
        c.start(id, snap()).unwrap();
        c.cancel(id).unwrap();
    }
    assert_eq!(c.start(129, snap()), Err(Error::Busy));
}
#[test]
fn job_boundary() {
    use harw_app_adapter::translation::*;
    let request = FunctionRequest {
        job: 1,
        attempt: 2,
        piece: Piece {
            source: source(),
            scope: Scope::Browser {
                work: 1,
                edition: 2,
                approved_chapters: 3,
            },
            structural_id: 4,
            cutoff_revision: 1,
            memory_revision: 0,
            projection_permit_ref: 1,
            resolution_revision: 1,
        },
        stage: Stage::Verify,
        budget: Budget {
            max_tokens: 10,
            max_cost_micros: 0,
            deadline_ms: 100,
        },
    };
    let mut r = JobReceipt {
        request,
        sequence: 2,
        state: JobState::Unknown,
        completed_pieces: 0,
        total_pieces: 1,
        usage_tokens: None,
        result_ref: None,
    };
    assert_eq!(r.check(&request, 1), Ok(()));
    assert!(r.permits_control(Control::Reconcile));
    assert!(!r.permits_control(Control::Resume));
    assert_eq!(r.check(&request, 2), Err(Error::Stale));
    r.state = JobState::Committed;
    assert_eq!(r.check(&request, 1), Err(Error::Invalid));
    r.result_ref = Some(1);
    r.completed_pieces = 1;
    assert_eq!(r.check(&request, 1), Ok(()));
    r.request.piece.source.dialect = Dialect::Reader;
    assert_eq!(r.request.validate(), Err(Error::Invalid));
    assert_eq!(r.check(&request, 1), Err(Error::Stale));
}
