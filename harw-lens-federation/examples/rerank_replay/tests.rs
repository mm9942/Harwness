//! Exercise integration and owner boundaries with synthetic data only.
use super::*;
use harw_lens_federation::rerank::{Failure, Head, Profile};

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Fault {
    Scope,
    Stale,
    Ticket,
    WrongProfile,
    Missing,
    OutOfRange,
    Unknown,
}

struct Probe {
    fault: Fault,
    claims: usize,
    completions: Vec<Outcome>,
}

impl Probe {
    fn new(fault: Fault) -> Self {
        Self {
            fault,
            claims: 0,
            completions: Vec::new(),
        }
    }
}

impl Owner for Probe {
    type Scorer = Fault;

    fn allows(&self, _: &Request<'_>) -> bool {
        self.fault != Fault::Scope
    }

    fn authorize(&mut self, _: &Request<'_>) -> Option<(Ticket, Fault)> {
        self.claims += 1;
        Some((Ticket(1), self.fault))
    }

    fn finish(&mut self, _: &Request<'_>, _: Ticket, outcome: Outcome) -> bool {
        self.completions.push(outcome);
        self.fault != Fault::Stale
    }
}

impl LocalScorer for Fault {
    fn score(&mut self, batch: Batch<'_>) -> Option<Reply> {
        let mut reply = Replay.score(batch)?;
        match *self {
            Fault::Ticket => reply.ticket = Ticket(2),
            Fault::WrongProfile => reply.profile = Profile::Qwen3SmallV1,
            Fault::Missing => reply.scores.truncate(2),
            Fault::OutOfRange => reply.scores[0].1 = 1.5,
            Fault::Unknown => return None,
            Fault::Stale | Fault::Scope => {}
        }
        Some(reply)
    }
}

#[test]
fn scope_and_duplicate_identity_fail_before_dispatch() -> TestResult {
    let hits = pool()?;
    let mut items = candidates(&hits).ok_or("fixture")?;
    let mut denied = Probe::new(Fault::Scope);
    let req = request(&items).ok_or("fixture")?;
    assert!(matches!(select(&mut denied, &req), Err(Failure::Denied)));
    assert_eq!(denied.claims, 0);
    assert!(denied.completions.is_empty());

    items[1].witness = items[0].witness;
    let req = request(&items).ok_or("fixture")?;
    let mut owner = Probe::new(Fault::Stale);
    assert!(matches!(select(&mut owner, &req), Err(Failure::Input)));
    assert_eq!(owner.claims, 0);
    Ok(())
}

#[test]
fn invalid_responses_release_nothing_and_settle_once() -> TestResult {
    let hits = pool()?;
    let items = candidates(&hits).ok_or("fixture")?;
    let req = request(&items).ok_or("fixture")?;
    for fault in [
        Fault::Ticket,
        Fault::WrongProfile,
        Fault::Missing,
        Fault::OutOfRange,
    ] {
        let mut owner = Probe::new(fault);
        assert!(matches!(select(&mut owner, &req), Err(Failure::InvalidReply)));
        assert_eq!(owner.claims, 1);
        assert_eq!(owner.completions, vec![Outcome::Invalid]);
    }
    Ok(())
}

#[test]
fn revocation_and_unknown_never_release_a_result() -> TestResult {
    let hits = pool()?;
    let items = candidates(&hits).ok_or("fixture")?;
    let req = request(&items).ok_or("fixture")?;
    let cases = [(Fault::Stale, Outcome::Valid), (Fault::Unknown, Outcome::Unknown)];
    for (fault, expected) in cases {
        let mut owner = Probe::new(fault);
        assert!(matches!(select(&mut owner, &req), Err(Failure::Unsettled)));
        assert_eq!(owner.claims, 1);
        assert_eq!(owner.completions, vec![expected]);
    }
    Ok(())
}

#[test]
fn replay_preserves_evidence_and_rejects_reuse() -> TestResult {
    let hits = pool()?;
    let items = candidates(&hits).ok_or("fixture")?;
    let req = request(&items).ok_or("fixture")?;
    let mut owner = FixtureOwner::default();
    let selected = select(&mut owner, &req).map_err(|_| "fixture")?;
    assert_eq!(selected.spec, PROFILE.spec());
    assert_eq!(selected.snapshot, req.snapshot);
    assert_eq!(selected.rows.len(), 3);
    for (row, key) in selected.rows.iter().zip([2, 1, 3]) {
        assert_eq!(row.candidate.witness.occurrence.get(), key);
        assert!(std::ptr::eq(row.candidate.hit, &hits[row.input_slot]));
    }
    assert!(matches!(select(&mut owner, &req), Err(Failure::Denied)));
    Ok(())
}

#[test]
fn compare_packed_baseline_and_replay() -> TestResult {
    super::main()
}

#[test]
fn score_heads_are_pinned_and_do_not_mix_scales() {
    let qwen = Profile::Qwen3SmallV1;
    let bge = Profile::BgeM3V1;
    assert_eq!(qwen.interpret(Head::YesNo { yes: 1.0, no: 1.0 }), Some(0.5));
    assert_eq!(qwen.interpret(Head::Single(0.5)), None);
    assert_eq!(bge.interpret(Head::Single(-8.0)), Some(-8.0));
    assert_eq!(bge.interpret(Head::Single(f32::NAN)), None);
    assert_eq!(bge.interpret(Head::YesNo { yes: 1.0, no: 1.0 }), None);
    assert_eq!(PROFILE.interpret(Head::Single(0.1)), None);
}
