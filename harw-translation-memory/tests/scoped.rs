use harw_app_adapter::private_job::{Access, Evidence, Frontier, JobPlan, JobRef, PieceRef,
                                    Purpose, Retention};
use harw_secrets::{CryptoPolicy, LocalHpkeDekWrapper};
use harw_translation_memory::*;
use sha2::{Digest as _, Sha256};

fn scope() -> Scope {
    Scope { owner:1, device:2, profile:3, series:Some(4), work:5, edition:6,
        source_revision:1, incarnation:1, source_locale:"ja".into(), target_locale:"de".into() }
}
fn piece(edition: u64, paragraph: u64) -> PieceRef {
    PieceRef { source_revision:1, edition_or_work:edition, chapter_or_spine_occurrence:1,
        paragraph, utf8_range:(0,3), protected_group_digest:[9;32],
        source_hash:Sha256::digest("灯".as_bytes()).into(), chunker_version:1 }
}
fn plan(edition: u64) -> JobPlan {
    JobPlan { owner:1, purpose:Purpose::TranslationOnly, manifest_digest:[1;32],
        ordered_piece_refs:(1..=3).map(|i|piece(edition,i)).collect(), graph_revision:7,
        role_resolutions:Default::default(), limits:[2;32], permissions:Access::VerifiedImport,
        retention:Retention { curated:true, sidecar:false }, expires_at:100 }
}
fn grant<'a>(plan:&'a JobPlan, s:&'a Scope, i:usize) -> Grant<'a> {
    Grant { plan, scope:s, job:JobRef {owner:1,job:42,manifest:[1;32]},
        evidence:Evidence {host_jobs:true, encrypted_store:true,key_lifecycle:true,approved:true},
        opted_in:true, subject:8, sense:9, target:plan.ordered_piece_refs[i],
        graph_revision:7, expires_at:90 }
}
fn decision() -> Decision {
    Decision { subject:8, sense:9, piece:piece(6,2), span:(0,3), expires_at:50, locked:true,
        fact:Fact::Term { surface:"灯".into(), rendering:"Akari".into() } }
}
fn wrapper() -> LocalHpkeDekWrapper {
    LocalHpkeDekWrapper::new("fixture/translation",1,CryptoPolicy::strongest(),
        secrecy::SecretBox::new(vec![7;32].into_boxed_slice())).unwrap()
}

#[test]
fn exact_utf8_cas_spoilers_and_purge() {
    let s=scope();
    let p=plan(6);
    let db=rusqlite::Connection::open_in_memory().unwrap();
    let key=wrapper();
    let mut store=SqliteCustody::attach(&db,[3;32],s.clone()).unwrap();
    let mut m=Memory::new(&mut store,&key,s.clone()).unwrap();
    let g=grant(&p,&s,1);
    let mut bad=decision();
    bad.span=(0,1);
    assert_eq!(m.confirm(&g,Head::EMPTY,1,Review::UserCorrection,bad,"灯"),Err(Error::Invalid));
    let h=m.confirm(&g,Head::EMPTY,1,Review::UserCorrection,decision(),"灯").unwrap();
    assert_eq!(m.confirm(&g,Head::EMPTY,1,Review::UserCorrection,decision(),"灯"),Err(Error::Conflict));
    let mut changed=decision();
    changed.locked=false;
    changed.fact=Fact::AgeAtEvent { years:17,event:2 };
    assert_eq!(m.confirm(&g,h,1,Review::Confirm,changed,"灯"),Err(Error::Conflict));
    let dest=grant(&p,&s,2);
    let read=|m:&Memory<'_,SqliteCustody<'_>>, n, t| {
        m.lookup(&dest,h,t,dest.target,8,9,Frontier::Reader{confirmed:n},None)
    };
    assert!(read(&m,1,1).unwrap().is_none());
    assert!(read(&m,2,1).unwrap().unwrap().locked);
    assert!(read(&m,2,50).unwrap().is_none());
    assert!(m.lookup(&g,h,1,g.target,8,9,Frontier::Reader{confirmed:3},None).unwrap().is_none());
    assert!(m.lookup(&dest,h,1,dest.target,8,9,
        Frontier::Job{validated:2,granted:false},None).is_err());
    let h2=m.purge(h,51).unwrap();
    assert_eq!(h2.revision,2);
    let tomb=m.forget(h2).unwrap();
    assert!(matches!(m.confirm(&g,tomb,52,Review::UserCorrection,
        Decision { expires_at:70,..decision() },"灯"),Err(Error::Stale)));
    assert!(store.load(&s).unwrap().1.is_none());
}

#[test]
fn encrypted_reopen_exact_link_and_tamper_rejection() {
    let s=scope();
    let p=plan(6);
    let db=rusqlite::Connection::open_in_memory().unwrap();
    let key=wrapper();
    let mut store=SqliteCustody::attach(&db,[3;32],s.clone()).unwrap();
    let h=Memory::new(&mut store,&key,s.clone()).unwrap().confirm(
        &grant(&p,&s,1),Head::EMPTY,1,Review::UserCorrection,decision(),"灯").unwrap();
    let payload=store.load(&s).unwrap().1.unwrap();
    assert!(!payload.windows(5).any(|w|w==b"Akari"));
    let mut reopened=SqliteCustody::attach(&db,[3;32],s.clone()).unwrap();
    let m=Memory::new(&mut reopened,&key,s.clone()).unwrap();
    let t=Scope {work:50,edition:60,..s.clone()};
    let next=plan(60);
    let g=grant(&next,&t,0);
    let mut link=Link {source:s.clone(),target:t.clone(),witness:piece(6,2),
        approved_revision:1,destination:g.target,graph_revision:7,approved_prior:true,
        source_opted_in:true,expires_at:30,operation:g.job,confirmed_read:true};
    let lookup=|l:&Link| m.lookup(&g,h,2,g.target,8,9,Frontier::Reader{confirmed:0},Some(l));
    assert!(lookup(&link).unwrap().is_some());
    link.source_opted_in=false;
    assert!(matches!(lookup(&link),Err(Error::Denied)));
    link.source_opted_in=true;
    link.target.series=Some(999);
    assert!(lookup(&link).is_err());
    link.target=t.clone();
    db.execute("UPDATE translation_sealed_v1 SET payload=x'00'",[]).unwrap();
    assert!(matches!(lookup(&link),Err(Error::Custody)));
}

#[test]
fn reviewed_slots_share_one_cas_and_roll_back_with_owner() {
    use harw_app_adapter::private_job::{Charge, PieceReceipt, Reservation, Role, StageRequest, State};
    use harw_translation_memory::review::{Approval, Confirmed, Settlement, SourceSlot};

    let s = scope();
    let mut p = plan(6);
    p.role_resolutions.insert(Role::Translate, [5; 32]);
    let run = "x灯灯";
    p.ordered_piece_refs[1].utf8_range = (1, 7);
    p.ordered_piece_refs[1].source_hash = Sha256::digest(&run.as_bytes()[1..]).into();
    let first = grant(&p, &s, 1);
    let second = Grant { sense: 10, ..grant(&p, &s, 1) };
    let req = StageRequest {
        job_ref: first.job, claim_epoch: 2, piece_ref: first.target,
        role: Role::Translate, operation_id: 11, input_digest: [3; 32],
        dependency_stamps: [4; 32], permit_ref: 1, deadline: 70,
        budget_reservation: Reservation {
            id: 1, role: Role::Translate, resolution: [5; 32], operation_id: 11,
            attempt: 1, capacity: [1; 5], price_verified: true,
        },
    };
    let receipt = PieceReceipt {
        job_ref: req.job_ref, piece_ref: req.piece_ref, operation_id: 11,
        attempt_id: 1, claim_epoch: 2, dependency_digest: req.dependency_stamps,
        execution_digest: req.budget_reservation.resolution,
        projection_digest: [6; 32], result_digest: [7; 32], usage: Some(4),
        charge_state: Charge::Reported, state: State::Committed,
    };
    let hash = piece(6, 2).source_hash;
    let slots = [
        SourceSlot { id: 101, span: (1, 4), source_hash: hash },
        SourceSlot { id: 102, span: (4, 7), source_hash: hash },
    ];
    let approval = Approval {
        job: first.job, request: &req, projection: [6; 32], grant_epoch: 8, slots: &slots,
    };
    let source = harw_app_adapter::SourceRef {
        dialect: harw_app_adapter::Dialect::Reader, document: 31, revision: 1,
    };
    let current = harw_app_adapter::Snapshot {
        source,
        slots: vec![
            harw_app_adapter::TextSlot { id: 101, text: "灯".into() },
            harw_app_adapter::TextSlot { id: 102, text: "灯".into() },
        ],
    };
    let mapped = SourceSlot::from_snapshot(first.target, source, &[101, 102], &current, run)
        .unwrap();
    let live = Settlement {
        receipt: &receipt, claim_epoch: 2, grant_epoch: 8, result_digest: [7; 32],
        live_slots: &mapped, original_run: run,
    };
    let facts = || vec![
        Confirmed {
            approved_commitment: [11; 32], live_commitment: [11; 32],
            grant: &first, slot_id: 101, review: Review::UserCorrection,
            decision: Decision { piece: first.target, span: (1, 4), ..decision() },
        },
        Confirmed {
            approved_commitment: [12; 32], live_commitment: [12; 32],
            grant: &second, slot_id: 102, review: Review::Confirm,
            decision: Decision {
                piece: second.target, span: (4, 7), sense: 10, locked: false,
                fact: Fact::AgeAtEvent { years: 17, event: 12 }, ..decision()
            },
        },
    ];
    let mut db = rusqlite::Connection::open_in_memory().unwrap();
    let key = wrapper();
    let attach = |db: &rusqlite::Connection| {
        SqliteCustody::attach(db, [3; 32], s.clone()).unwrap().load(&s).unwrap().0
    };
    assert_eq!(attach(&db), Head::EMPTY);
    {
        let tx = db.transaction().unwrap();
        let mut store = SqliteCustody::attach(&tx, [3; 32], s.clone()).unwrap();
        let mut m = Memory::new(&mut store, &key, s.clone()).unwrap();
        let mut bad = facts();
        bad[1].slot_id = 101;
        assert_eq!(m.confirm_reviewed(Head::EMPTY, 1, &approval, &live, bad), Err(Error::Invalid));
        let mut swapped = facts();
        swapped[1].live_commitment = [11; 32];
        assert_eq!(m.confirm_reviewed(Head::EMPTY, 1, &approval, &live, swapped), Err(Error::Denied));
        let mut reused = facts();
        reused[1].approved_commitment = [11; 32];
        reused[1].live_commitment = [11; 32];
        assert_eq!(m.confirm_reviewed(Head::EMPTY, 1, &approval, &live, reused), Err(Error::Denied));
        let reversed = [slots[1], slots[0]];
        let wrong = Settlement { live_slots: &reversed, ..live };
        assert_eq!(m.confirm_reviewed(Head::EMPTY, 1, &approval, &wrong, facts()), Err(Error::Invalid));
        let expired = Settlement { grant_epoch: 9, ..live };
        assert_eq!(m.confirm_reviewed(Head::EMPTY, 1, &approval, &expired, facts()), Err(Error::Denied));
        let unknown = PieceReceipt { charge_state: Charge::AckUnknown, ..receipt };
        let ambiguous = Settlement { receipt: &unknown, ..live };
        assert_eq!(m.confirm_reviewed(Head::EMPTY, 1, &approval, &ambiguous, facts()), Err(Error::Denied));
        let other = PieceReceipt { operation_id: 12, ..receipt };
        let mismatch = Settlement { receipt: &other, ..live };
        assert_eq!(m.confirm_reviewed(Head::EMPTY, 1, &approval, &mismatch, facts()), Err(Error::Stale));
        assert_eq!(m.confirm_reviewed(Head::EMPTY, 1, &approval, &live, facts()).unwrap().revision, 1);
        // The host did not publish its independent receipt.
        tx.rollback().unwrap();
    }
    assert_eq!(attach(&db), Head::EMPTY);
    let tx = db.transaction().unwrap();
    let mut store = SqliteCustody::attach(&tx, [3; 32], s.clone()).unwrap();
    let mut m = Memory::new(&mut store, &key, s.clone()).unwrap();
    let h = m.confirm_reviewed(Head::EMPTY, 2, &approval, &live, facts()).unwrap();
    assert_eq!(h.revision, 1);
    assert_eq!(m.confirm_reviewed(h, 2, &approval, &live, facts()), Ok(h));
    assert_eq!(m.confirm_reviewed(Head::EMPTY, 2, &approval, &live, facts()), Err(Error::Conflict));
    tx.commit().unwrap();
    assert_eq!(attach(&db), h);

    let mut store = SqliteCustody::attach(&db, [3; 32], s.clone()).unwrap();
    let m = Memory::new(&mut store, &key, s.clone()).unwrap();
    for (sense, span) in [(9, (1, 4)), (10, (4, 7))] {
        let g = Grant { sense, ..grant(&p, &s, 2) };
        let hint = m.lookup(&g, h, 3, g.target, 8, sense, Frontier::Reader { confirmed: 2 }, None)
            .unwrap().unwrap();
        assert_eq!(hint.span, span);
        assert_eq!(hint.revision, 1);
        hint.verify_source(first.target, run).unwrap();
        assert_eq!(hint.verify_source(first.target, "x灯花"), Err(Error::Stale));
    }
}

#[test]
fn wrong_scope_cannot_erase_and_expired_permissions_do_not_disclose() {
    let s = scope();
    let mut p = plan(6);
    let key = wrapper();
    let db = rusqlite::Connection::open_in_memory().unwrap();
    let mut store = SqliteCustody::attach(&db, [3; 32], s.clone()).unwrap();
    let mut m = Memory::new(&mut store, &key, s.clone()).unwrap();
    let too_long = Decision { expires_at: 91, ..decision() };
    assert_eq!(m.confirm(&grant(&p, &s, 1), Head::EMPTY, 1, Review::UserCorrection,
                         too_long, "灯"), Err(Error::Denied));
    let h = m.confirm(&grant(&p, &s, 1), Head::EMPTY, 1, Review::UserCorrection,
                      decision(), "灯").unwrap();
    p.retention.curated = false;
    let g = grant(&p, &s, 2);
    assert!(matches!(m.lookup(&g, h, 2, g.target, 8, 9, Frontier::Reader { confirmed: 2 }, None),
                     Err(Error::Denied)));
    let other = Scope { device: 123, ..s.clone() };
    let mut wrong = SqliteCustody::attach(&db, [3; 32], other.clone()).unwrap();
    assert_eq!(Memory::new(&mut wrong, &key, other).unwrap().forget(h), Err(Error::Stale));
    assert_eq!(store.load(&s).unwrap().0, h);
}

#[test]
fn page_source_is_exact_and_dialect_bound() {
    use harw_app_adapter::{Dialect, Snapshot, SourceRef, TextSlot};
    use harw_translation_memory::review::SourceSlot;

    let source = SourceRef { dialect: Dialect::Browser, document: 3, revision: 1 };
    let mut snapshot = Snapshot {
        source,
        slots: vec![
            TextSlot { id: 72, text: "章".into() },
            TextSlot { id: 19, text: "😀".into() },
        ],
    };
    let run = "前章😀後";
    let mut p = piece(6, 2);
    p.utf8_range = (3, 10);
    p.source_hash = Sha256::digest("章😀".as_bytes()).into();
    let ids = [72, 19];
    let slots = SourceSlot::from_snapshot(p, source, &ids, &snapshot, run).unwrap();
    assert_eq!(slots[0].span, (3, 6));
    assert_eq!(slots[1].span, (6, 10));
    assert_eq!(slots[1].source_hash, <[u8; 32]>::from(Sha256::digest("😀".as_bytes())));

    for other in [
        SourceRef { dialect: Dialect::Reader, ..source },
        SourceRef { document: 4, ..source },
        SourceRef { revision: 2, ..source },
    ] {
        assert!(matches!(SourceSlot::from_snapshot(p, other, &ids, &snapshot, run),
                         Err(Error::Stale)));
    }
    assert!(SourceSlot::from_snapshot(p, source, &[19, 72], &snapshot, run).is_err());
    assert!(SourceSlot::from_snapshot(p, source, &[72], &snapshot, run).is_err());
    assert!(SourceSlot::from_snapshot(p, source, &ids, &snapshot, "前章😁後").is_err());
    snapshot.slots[1].id = 72;
    assert!(SourceSlot::from_snapshot(p, source, &[72, 72], &snapshot, run).is_err());
    snapshot.slots[1].id = 19;
    snapshot.slots[1].text = "字".into();
    assert!(SourceSlot::from_snapshot(p, source, &ids, &snapshot, run).is_err());

    // The first literal alone is a valid prefix but cannot cover the piece.
    snapshot.slots.truncate(1);
    assert!(SourceSlot::from_snapshot(p, source, &[72], &snapshot, run).is_err());
    snapshot.slots[0].text = "a".repeat(4097);
    assert!(matches!(SourceSlot::from_snapshot(p, source, &[72], &snapshot, run),
                     Err(Error::Limit)));
}
