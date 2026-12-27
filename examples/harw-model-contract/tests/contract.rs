use harw_model_contract::{
    Binding, Document, Error, Gate, Hit, Input, LocalBackend, LocalEncoder, LocalReranker,
    Logits, Mode, rerank, shortlist,
    profiles::{Encoder, E5_SMALL, QWEN_EMBED, QWEN_RERANK},
};
use std::cell::Cell;

struct Probe {
    id: Binding,
    calls: Cell<usize>,
    count: usize,
    bad: bool,
}

impl Probe {
    fn new(source: harw_model_contract::profiles::Model) -> Self {
        Self { id: Binding { source, artifact_set: [5; 32], mode: Mode::SyntheticLocal },
            calls: Cell::new(0), count: 12, bad: false }
    }
    fn gate(&self) -> Gate<'_> { Gate { expected: self.id, current: &|| true } }
}

impl LocalBackend for Probe {
    fn binding(&self) -> Binding { self.id }
    fn tokens(&self, _: Input<'_>) -> Result<usize, Error> { Ok(self.count) }
}
impl LocalEncoder for Probe {
    fn pooled(&self, p: Encoder, _: &str) -> Result<Vec<f32>, Error> {
        self.calls.set(self.calls.get() + 1);
        let mut v = vec![1.0; p.full_width()];
        if self.bad { *v.last_mut().ok_or(Error::Backend)? = f32::NAN; }
        Ok(v)
    }
}
impl LocalReranker for Probe {
    fn pair_logits(&self, _: &str, _: &str, _: &str) -> Result<Logits, Error> {
        self.calls.set(self.calls.get() + 1);
        Ok(Logits { yes: if self.bad { f64::INFINITY } else { 0.0 }, no: 0.0 })
    }
}

const DOCS: [Document<'static>; 1] = [Document { id: 1, text: "synthetic" }];

#[test]
fn top_twenty_and_exact_tie_break() -> Result<(), Error> {
    let enc = Probe::new(E5_SMALL);
    let rank = Probe::new(QWEN_RERANK);
    let docs: Vec<_> = (1..=21).rev().map(|id| Document { id, text: "item" }).collect();
    let first = shortlist(&enc.gate(), &enc, Encoder::E5Small, "q", &docs)?;
    assert_eq!(first.len(), 20);
    let second = rerank(&rank.gate(), &rank, "q", &docs, &first)?;
    assert_eq!(rank.calls.get(), 20);
    for (i, h) in second.iter().enumerate() {
        assert_eq!(usize::from(h.id), i + 1);
        assert_eq!(h.score.to_bits(), 0.5f64.to_bits());
    }
    assert_eq!(second.len(), first.len());
    Ok(())
}

#[test]
fn refuse_real_remote_overlength_and_wrong_model() {
    let mut b = Probe::new(E5_SMALL);
    for mode in [Mode::RealLocal, Mode::Remote] {
        b.id.mode = mode;
        assert_eq!(shortlist(&b.gate(), &b, Encoder::E5Small, "q", &DOCS), Err(Error::Disabled));
    }
    b.id.mode = Mode::SyntheticLocal;
    b.count = 513;
    assert_eq!(shortlist(&b.gate(), &b, Encoder::E5Small, "q", &DOCS), Err(Error::TokenLimit));
    assert_eq!(shortlist(&b.gate(), &b, Encoder::Qwen06Full, "q", &DOCS), Err(Error::Profile));
    assert_eq!(b.calls.get(), 0);
}

#[test]
fn whole_vector_checked_before_mrl_and_revocation_after_invoke() {
    let mut b = Probe::new(QWEN_EMBED);
    b.bad = true;
    assert_eq!(shortlist(&b.gate(), &b, Encoder::Qwen06At512, "q", &DOCS), Err(Error::InvalidVector));
    b.bad = false;
    b.calls.set(0);
    let gate = Gate { expected: b.id, current: &|| b.calls.get() == 0 };
    assert_eq!(shortlist(&gate, &b, Encoder::Qwen06At512, "q", &DOCS), Err(Error::Stale));
    assert_eq!(b.calls.get(), 1);
}

#[test]
fn no_implicit_candidates_or_nonfinite_logits() {
    let mut b = Probe::new(QWEN_RERANK);
    let hit = Hit { id: 1, score: 0.25 };
    let foreign = Hit { id: 2, score: 0.0 };
    for list in [vec![hit, hit], vec![hit, foreign], vec![Hit { id: 1, score: f64::NAN }]] {
        assert_eq!(rerank(&b.gate(), &b, "q", &DOCS, &list), Err(Error::InvalidInput));
    }
    assert_eq!(rerank(&b.gate(), &b, "q", &DOCS, &[]), Ok(vec![]));
    assert_eq!(b.calls.get(), 0);
    b.bad = true;
    assert_eq!(rerank(&b.gate(), &b, "q", &DOCS, &[hit]), Err(Error::InvalidScore));
}
