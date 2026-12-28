use super::*;
use harw_app_adapter::private_job::{
    Charge, PieceReceipt, Reservation, Role, StageRequest, State,
};
use harw_secrets::{SecretRecord, envelope};
use harw_translation_memory::native::{SeriesMemory, SeriesPartition, SeriesSelection};
use harw_translation_memory::review::{Approval, Confirmed, Settlement, SourceSlot};
use secrecy::ExposeSecret;

const RUN: &str = "灯 17 sibling synthetic-chapter-marker";
const PARTITION: [u8; 32] = [31; 32];
const SELECTED: SeriesSelection = SeriesSelection { instance: 20, project: 21, series: 4 };

fn journal(scope: &Scope) -> SeriesPartition<'_> {
    SeriesPartition { selection: SELECTED, scope, partition: PARTITION }
}

fn chapter_plan() -> JobPlan {
    let mut p = plan(6);
    p.role_resolutions.insert(Role::Translate, [5; 32]);
    let source = &mut p.ordered_piece_refs[1];
    source.utf8_range = (0, RUN.len() as u32);
    source.source_hash = Sha256::digest(RUN.as_bytes()).into();
    let target = &mut p.ordered_piece_refs[2];
    target.chapter_or_spine_occurrence = 2;
    target.paragraph = 1;
    p
}

fn settle(db: &mut rusqlite::Connection, key: &LocalHpkeDekWrapper, s: &Scope, p: &JobPlan) -> Head {
    let g = grant(p, s, 1);
    let age = Grant { sense: 10, ..grant(p, s, 1) };
    let family = Grant { sense: 11, ..grant(p, s, 1) };
    let request = StageRequest {
        job_ref: g.job, claim_epoch: 2, piece_ref: g.target,
        role: Role::Translate, operation_id: 11, input_digest: [3; 32],
        dependency_stamps: [4; 32], permit_ref: 1, deadline: 70,
        budget_reservation: Reservation {
            id: 1, role: Role::Translate, resolution: [5; 32], operation_id: 11,
            attempt: 1, capacity: [1; 5], price_verified: true,
        },
    };
    let receipt = PieceReceipt {
        job_ref: g.job, piece_ref: g.target, operation_id: 11,
        attempt_id: 1, claim_epoch: 2, dependency_digest: request.dependency_stamps,
        execution_digest: request.budget_reservation.resolution,
        projection_digest: [6; 32], result_digest: [7; 32], usage: Some(4),
        charge_state: Charge::Reported, state: State::Committed,
    };
    let slots = [SourceSlot { id: 77, span: g.target.utf8_range, source_hash: g.target.source_hash }];
    let approval = Approval {
        job: g.job, request: &request, projection: receipt.projection_digest,
        grant_epoch: 8, slots: &slots,
    };
    let live = Settlement {
        receipt: &receipt, claim_epoch: 2, grant_epoch: 8, result_digest: receipt.result_digest,
        live_slots: &slots, original_run: RUN,
    };
    let entries = || vec![
        Confirmed {
            grant: &g, approved_commitment: [11; 32], live_commitment: [11; 32],
            slot_id: 77, review: Review::UserCorrection,
            decision: Decision { piece: g.target, ..decision() },
        },
        Confirmed {
            grant: &age, approved_commitment: [12; 32], live_commitment: [12; 32],
            slot_id: 77, review: Review::Confirm,
            decision: Decision {
                piece: g.target, sense: 10, locked: false, span: (4, 6),
                fact: Fact::AgeAtEvent { years: 17, event: 12 }, ..decision()
            },
        },
        Confirmed {
            grant: &family, approved_commitment: [13; 32], live_commitment: [13; 32],
            slot_id: 77, review: Review::Confirm,
            decision: Decision {
                piece: g.target, sense: 11, locked: false, span: (7, 14),
                fact: Fact::Relation { kind: Relation::BiologicalSibling, other: 42, event: 12 },
                ..decision()
            },
        },
    ];
    let tx = db.transaction().unwrap();
    let mut store = SqliteCustody::attach(&tx, PARTITION, s.clone()).unwrap();
    let mut memory = Memory::new(&mut store, key, s.clone()).unwrap();
    let mut series = SeriesMemory::bind_selected(&mut memory, &journal(s), Some(SELECTED)).unwrap();

    let revoked = Settlement { grant_epoch: 9, ..live };
    assert_eq!(series.retain(Head::EMPTY, 1, &approval, &revoked, entries()), Err(Error::Denied));
    let mut swapped = entries();
    swapped[0].decision.sense = 10;
    assert_eq!(series.retain(Head::EMPTY, 1, &approval, &live, swapped), Err(Error::Denied));
    let head = series.retain(Head::EMPTY, 1, &approval, &live, entries()).unwrap();
    assert_eq!(head.revision, 1);
    tx.commit().unwrap();
    head
}

fn never_reopen(_: PieceRef) -> Result<(PieceRef, String)> {
    panic!("an unavailable hint must not access source text")
}

#[test]
fn reviewed_term_reopens_only_at_the_approved_chapter_frontier() {
    let (s, p, key) = (scope(), chapter_plan(), wrapper());
    let mut db = rusqlite::Connection::open_in_memory().unwrap();
    let head = settle(&mut db, &key, &s, &p);
    let mut store = SqliteCustody::attach(&db, PARTITION, s.clone()).unwrap();
    let bytes = store.load(&s).unwrap().1.unwrap();
    assert!(!bytes.windows(5).any(|b| b == b"Akari"));
    let record: SecretRecord = serde_json::from_slice(&bytes).unwrap();
    let plain = envelope::open_v3(&key, &record).unwrap();
    let json = std::str::from_utf8(plain.expose_secret()).unwrap();
    assert!(json.contains("Akari"));
    assert!(!json.contains("synthetic-chapter-marker"));

    let mut memory = Memory::new(&mut store, &key, s.clone()).unwrap();
    let series = SeriesMemory::bind_selected(&mut memory, &journal(&s), Some(SELECTED)).unwrap();
    let g = grant(&p, &s, 2);
    let frontier = || Frontier::Reader { confirmed: 2 };
    assert!(series.hint(&g, head, 2, Frontier::Reader { confirmed: 1 }, None, never_reopen)
        .unwrap().is_none());
    assert!(matches!(series.hint(&g, head, 2, Frontier::Job { validated: 2, granted: false },
        None, never_reopen), Err(Error::Denied)));
    let hint = series.hint(&g, head, 2, frontier(), None, |piece| {
        assert!(piece == p.ordered_piece_refs[1]);
        Ok((piece, RUN.into()))
    }).unwrap().unwrap();
    assert!(hint.fact == decision().fact && hint.locked);
    assert_eq!(hint.span, (0, 3));
    let at_event = |sense| {
        let query = Grant { sense, ..grant(&p, &s, 2) };
        series.hint(&query, head, 2, Frontier::Job { validated: 2, granted: true },
            None, |piece| Ok((piece, RUN.into()))).unwrap().unwrap().fact
    };
    assert!(matches!(at_event(10), Fact::AgeAtEvent { years: 17, event: 12 }));
    assert!(matches!(at_event(11), Fact::Relation {
        kind: Relation::BiologicalSibling, other: 42, event: 12,
    }));
    assert!(matches!(series.hint(&g, head, 2, frontier(), None,
        |piece| Ok((piece, RUN.replace("灯", "花")))), Err(Error::Stale)));
    let stale = Head { digest: [0; 32], ..head };
    assert!(matches!(series.hint(&g, stale, 2, frontier(), None, never_reopen), Err(Error::Conflict)));
    assert!(series.hint(&g, head, 50, frontier(), None, never_reopen).unwrap().is_none());
}

#[test]
fn selected_vault_and_current_grant_are_both_required() {
    let (s, p, key) = (scope(), chapter_plan(), wrapper());
    let mut db = rusqlite::Connection::open_in_memory().unwrap();
    let head = settle(&mut db, &key, &s, &p);
    let mut store = SqliteCustody::attach(&db, PARTITION, s.clone()).unwrap();
    let mut memory = Memory::new(&mut store, &key, s.clone()).unwrap();
    for live in [
        None,
        Some(SeriesSelection { instance: 99, ..SELECTED }),
        Some(SeriesSelection { project: 99, ..SELECTED }),
        Some(SeriesSelection { series: 99, ..SELECTED }),
    ] {
        assert!(matches!(SeriesMemory::bind_selected(&mut memory, &journal(&s), live),
            Err(Error::Denied)));
    }
    let other = SeriesPartition { partition: [32; 32], ..journal(&s) };
    assert!(matches!(SeriesMemory::bind_selected(&mut memory, &other, Some(SELECTED)),
        Err(Error::Denied)));
    assert!(matches!(SeriesMemory::bind(&mut memory, None), Err(Error::Denied)));
    let series = SeriesMemory::bind_selected(&mut memory, &journal(&s), Some(SELECTED)).unwrap();
    let read = |g: &Grant<'_>| series.hint(
        g, head, 2, Frontier::Reader { confirmed: 2 }, None, never_reopen,
    );
    for foreign in [
        Scope { owner: 99, ..s.clone() },
        Scope { device: 99, ..s.clone() },
        Scope { profile: 99, ..s.clone() },
        Scope { series: Some(99), ..s.clone() },
        Scope { series: None, ..s.clone() },
    ] {
        assert!(matches!(read(&grant(&p, &foreign, 2)), Err(Error::Denied)));
    }
    let mut g = grant(&p, &s, 2);
    g.sense = 99;
    assert!(read(&g).unwrap().is_none());
    g.sense = 9;
    g.opted_in = false;
    assert!(matches!(read(&g), Err(Error::Denied)));
    g.opted_in = true;
    g.evidence.approved = false;
    assert!(matches!(read(&g), Err(Error::Denied)));
}

#[test]
fn linked_volume_uses_only_the_confirmed_source_edition_and_revision() {
    let (s, p, key) = (scope(), chapter_plan(), wrapper());
    let mut db = rusqlite::Connection::open_in_memory().unwrap();
    let head = settle(&mut db, &key, &s, &p);
    let mut store = SqliteCustody::attach(&db, PARTITION, s.clone()).unwrap();
    let mut memory = Memory::new(&mut store, &key, s.clone()).unwrap();
    let series = SeriesMemory::bind_selected(&mut memory, &journal(&s), Some(SELECTED)).unwrap();
    let next = Scope { work: 50, edition: 60, ..s.clone() };
    let next_plan = plan(60);
    let g = grant(&next_plan, &next, 0);
    let mut link = Link {
        source: s.clone(), target: next.clone(), witness: p.ordered_piece_refs[1],
        approved_revision: head.revision, destination: g.target, graph_revision: 7,
        approved_prior: true, source_opted_in: true, expires_at: 30,
        operation: g.job, confirmed_read: true,
    };
    // Progress for the destination volume starts at zero. Source progress is
    // independently attested by confirmed_read on this exact earlier occurrence.
    let start = || Frontier::Reader { confirmed: 0 };
    assert!(matches!(series.hint(&g, head, 2, start(), None, never_reopen), Err(Error::Denied)));
    let hint = series.hint(&g, head, 2, start(), Some(&link), |piece| {
        assert!(piece == link.witness && piece.edition_or_work == 6);
        Ok((piece, RUN.into()))
    }).unwrap().unwrap();
    assert!(hint.fact == decision().fact);
    assert!(matches!(series.hint(&g, head, 2, start(), Some(&link), |piece| {
        Ok((PieceRef { source_revision: 2, ..piece }, RUN.into()))
    }), Err(Error::Stale)));
    link.approved_revision += 1;
    assert!(matches!(series.hint(&g, head, 2, start(), Some(&link), never_reopen), Err(Error::Stale)));
    link.approved_revision = head.revision;
    link.confirmed_read = false;
    assert!(matches!(series.hint(&g, head, 2, start(), Some(&link), never_reopen), Err(Error::Denied)));
    link.confirmed_read = true;
    link.source_opted_in = false;
    assert!(matches!(series.hint(&g, head, 2, start(), Some(&link), never_reopen), Err(Error::Denied)));
}

#[test]
fn native_lookup_skips_unsettled_legacy_rows() {
    let (s, p, key) = (scope(), plan(6), wrapper());
    let db = rusqlite::Connection::open_in_memory().unwrap();
    let mut store = SqliteCustody::attach(&db, PARTITION, s.clone()).unwrap();
    let mut memory = Memory::new(&mut store, &key, s.clone()).unwrap();
    let head = memory.confirm(&grant(&p, &s, 1), Head::EMPTY, 1, Review::UserCorrection,
        decision(), "灯").unwrap();
    let series = SeriesMemory::bind_selected(&mut memory, &journal(&s), Some(SELECTED)).unwrap();
    assert!(series.hint(&grant(&p, &s, 2), head, 2, Frontier::Reader { confirmed: 2 },
        None, never_reopen).unwrap().is_none());
}
