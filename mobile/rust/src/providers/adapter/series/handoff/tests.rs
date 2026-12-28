use super::*;
use harw_app_paired_ffi::DeliveredLiteral;
use harw_protocol::app_adapter::series::Document;
use std::sync::Mutex;

fn term(slot: u64) -> SeriesValue {
    SeriesValue::Term { slot, source: "花".into(), rendering: "Hana".into() }
}

fn approved() -> Review {
    let selection = OwnerSelection {
        binding: [1; 32], account: [2; 32], owner: 1, device: 2, profile: 3, tenant: 4,
        workspace: 5, installation: 6, channel_epoch: 7, instance: 8, project: 9,
        series: 10, work: 11, edition: 12, incarnation: 13, grant_epoch: 14,
        opted_in: true, allow_retention: false,
    };
    let access = Access {
        document: Document { review_id: 1, source: [3; 32], roles: [4; 32], recipient: [5; 32] },
        session: selection.binding, account: selection.account, owner: 1, device: 2, profile: 3,
        tenant: 4, workspace: 5, installation: 6, channel_epoch: 7, instance: 8, project: 9,
        series: 10, work: 11, edition: 12, incarnation: 13, grant_epoch: 14,
        job: 15, operation: 16, claim_epoch: 17, permit_ref: 18, source_revision: 19,
        graph_revision: 20, manifest: [6; 32], projection: [7; 32], execution: [8; 32],
        context: [9; 32], read_reviewed: true, retain_reviewed: false,
    };
    let page = PageProjection {
        document: 21, revision: 19, slot_ids: vec![5, 6], originals: [10; 32],
        source_hash: [11; 32], protected_group: [12; 32], input: [13; 32],
        manifest: access.manifest, projection: access.projection, route: access.execution,
    };
    Review {
        selection, access, association: [14; 32], login_epoch: 1, visit: [15; 32],
        job: WorkId::new(), recipient: [16; 32], hints: commitment(&page, &[term(5)]).unwrap(),
        page, reader: None,
    }
}

fn committed(review: &Review) -> Settlement {
    Settlement {
        review: review.clone(), result: [18; 32],
        receipt: SealedReceipt {
            job: review.job.clone(), binding: review.access.session,
            epoch: review.access.claim_epoch, digest: [17; 32],
        },
    }
}

struct Fixture {
    live: Mutex<Option<Review>>,
    evidence: Mutex<Option<(Review, Vec<SeriesValue>)>>,
    receipt: Mutex<Option<Settlement>>,
}

impl ProtectedReview for Fixture {
    fn current(&self) -> Option<Review> { self.live.try_lock().ok()?.clone() }
    fn take(&self) -> Option<(Review, Vec<SeriesValue>)> { self.evidence.try_lock().ok()?.take() }
    fn settled(&self) -> Option<Settlement> {
        let saved = self.receipt.try_lock().ok()?;
        let s = saved.as_ref()?;
        Some(Settlement { review: s.review.clone(), receipt: SealedReceipt {
            job: s.receipt.job.clone(), binding: s.receipt.binding,
            epoch: s.receipt.epoch, digest: s.receipt.digest,
        }, result: s.result })
    }
}

fn fixture(r: &Review) -> Arc<Fixture> {
    Arc::new(Fixture {
        live: Mutex::new(Some(r.clone())),
        evidence: Mutex::new(Some((r.clone(), vec![term(5)]))),
        receipt: Mutex::new(None),
    })
}

#[test]
fn no_implicit_opt_in_or_retention_and_no_reader_substitution() {
    let r = approved();
    let mut invalid = vec![r.clone(); 5];
    invalid[0].selection.opted_in = false;
    invalid[1].access.read_reviewed = false;
    invalid[2].selection.allow_retention = true;
    invalid[3].access.work += 1;
    invalid[4].reader = Some(ReaderPiece {
        series: 10, work: 11, edition: 99, spine_occurrence: 0, paragraph: 0,
        utf8_range: (0, 3), chunker_version: 1,
    });
    for bad in invalid { assert!(Read::open(bad.clone(), fixture(&bad)).is_none()); }
    let owner = fixture(&r);
    *owner.live.lock().unwrap() = None;
    assert!(Read::open(r, owner).is_none());
}

#[test]
fn withdrawn_or_changed_authority_never_revives() {
    let r = approved();
    let mut changes = vec![r.clone(); 10];
    changes[0].login_epoch += 1;
    changes[1].association = [21; 32];
    changes[2].access.grant_epoch += 1;
    changes[3].visit = [22; 32];
    changes[4].access.context = [23; 32];
    changes[5].access.document.roles = [24; 32];
    changes[6].access.document.recipient = [25; 32];
    changes[7].page.originals = [26; 32];
    changes[8].selection.opted_in = false;
    changes[9].recipient = [27; 32];
    for live in changes.into_iter().map(Some).chain([None]) {
        let owner = fixture(&r);
        let handoff = Read::open(r.clone(), owner.clone()).unwrap();
        *owner.live.lock().unwrap() = live;
        assert!(handoff.read_once().is_none());
        *owner.live.lock().unwrap() = Some(r.clone());
        assert!(!handoff.current());
        assert!(owner.evidence.lock().unwrap().is_some());
    }
}

#[test]
fn labels_and_slot_commitments_are_bounded_and_consumed_once() {
    let r = approved();
    assert!(commitment(&r.page, &[]).is_none());
    assert!(commitment(&r.page, &[term(7)]).is_none());
    assert!(commitment(&r.page, &(0..9).map(|_| term(5)).collect::<Vec<_>>()).is_none());
    for rendering in ["https://example.invalid", "Bearer value", "a\nb"] {
        let bad = SeriesValue::Term { slot: 5, source: "花".into(), rendering: rendering.into() };
        assert!(commitment(&r.page, &[bad]).is_none());
    }
    let owner = fixture(&r);
    let h = Read::open(r.clone(), owner.clone()).unwrap();
    *owner.evidence.lock().unwrap() = Some((r.clone(), vec![term(6)]));
    assert!(h.read_once().is_none());
    assert!(!h.current());
    let owner = fixture(&r);
    let first = Read::open(r.clone(), owner.clone()).unwrap();
    let duplicate = Read::open(r.clone(), owner).unwrap();
    let evidence = || first.read_once();
    let (a, values) = evidence().unwrap();
    assert!(a == r.access && values.len() == 1);
    assert!(evidence().is_none() && duplicate.read_once().is_none());
}

#[test]
fn consumption_alone_is_not_settlement_and_failed_resolve_is_terminal() {
    let r = approved();
    for case in 0..6 {
        let owner = fixture(&r);
        let h = Read::open(r.clone(), owner.clone()).unwrap();
        assert!(h.begin(17, [17; 32]).is_none());
        assert!(h.read_once().is_some());
        let mut s = committed(&r);
        match case {
            1 => s.receipt.job = WorkId::new(),
            2 => s.receipt.binding = [19; 32],
            3 => s.receipt.epoch += 1,
            4 => s.receipt.digest = [20; 32],
            5 => s.review.hints = [21; 32],
            _ => {}
        }
        if case != 0 { *owner.receipt.lock().unwrap() = Some(s); }
        assert!(h.begin(17, [17; 32]).is_none());
        *owner.receipt.lock().unwrap() = Some(committed(&r));
        assert!(!h.current() && h.begin(17, [17; 32]).is_none());
    }
}

#[test]
fn only_original_ordered_result_and_cancellation_retires_the_visit_attempt() {
    let r = approved();
    let owner = fixture(&r);
    let h = Read::open(r.clone(), owner.clone()).unwrap();
    assert!(h.read_once().is_some());
    *owner.receipt.lock().unwrap() = Some(committed(&r));
    let (guard, s) = h.begin(17, [17; 32]).unwrap();
    assert!(h.begin(17, [17; 32]).is_none());
    let page = |ids: [u64; 2], result| PageResult::Ready {
        document: 21, revision: 19, epoch: 17, receipt_digest: vec![17; 32],
        result_digest: vec![result; 32],
        slots: ids.into_iter().map(|id| DeliveredLiteral { id, text: "Hana".into() }).collect(),
    };
    assert!(s.accepts(&page([5, 6], 18)));
    assert!(!s.accepts(&page([6, 5], 18)));
    assert!(!s.accepts(&page([5, 6], 19)));
    assert!(!s.accepts(&PageResult::Denied));
    drop(guard);
    assert!(!h.current());
}

#[test]
fn protected_page_rejects_downgrade_wrong_visit_and_swapped_proof() {
    use harw_protocol::app_adapter::{
        page::{Literal, PageBatch, PageDelivery}, series::delivery::ReviewedPage,
    };
    let r = approved();
    let receipt = committed(&r).receipt;
    let page = || {
        let batch = PageBatch {
            page: r.page.clone(),
            slots: vec![Literal { id: 5, text: "A".into() }, Literal { id: 6, text: "B".into() }],
        };
        PageDelivery {
            version: 2, job: r.job.clone(), binding: r.access.session,
            epoch: r.access.claim_epoch, result_digest: batch.digest().unwrap(), batch,
        }
    };
    let ordinary = serde_json::to_vec(&page()).unwrap();
    assert!(serde_json::from_slice::<ReviewedPage>(&ordinary).is_err());
    let bytes = serde_json::to_vec(&r.bind(page()).unwrap()).unwrap();
    assert!(serde_json::from_slice::<PageDelivery>(&bytes).is_err());
    let decode = || serde_json::from_slice::<ReviewedPage>(&bytes).unwrap();
    assert!(r.open(decode(), &receipt).is_some());
    let mut changes = vec![r.clone(); 9];
    changes[0].visit = [22; 32];
    changes[1].hints = [23; 32];
    changes[2].association = [24; 32];
    changes[3].login_epoch += 1;
    changes[4].access.document.recipient = [25; 32];
    changes[5].access.context = [26; 32];
    changes[6].access.operation += 1;
    changes[7].access.grant_epoch += 1;
    changes[7].selection.grant_epoch += 1;
    changes[8].recipient = [27; 32];
    for other in changes {
        assert!(other.valid());
        assert!(other.open(decode(), &receipt).is_none());
    }
    let mut wrong = committed(&r).receipt;
    wrong.epoch += 1;
    assert!(r.open(decode(), &wrong).is_none());
    let mut edited: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    edited["page"]["batch"]["slots"][0]["text"] = "changed".into();
    assert!(r.open(serde_json::from_value(edited).unwrap(), &receipt).is_none());
}

#[test]
fn receipt_never_releases_a_page_after_owner_revocation() {
    let r = approved();
    let owner = fixture(&r);
    let read = Read::open(r.clone(), owner.clone()).unwrap();
    assert!(read.read_once().is_some());
    *owner.receipt.lock().unwrap() = Some(committed(&r));
    *owner.live.lock().unwrap() = None;
    assert!(read.begin(17, [17; 32]).is_none());
    *owner.live.lock().unwrap() = Some(r);
    assert!(!read.current());
}
