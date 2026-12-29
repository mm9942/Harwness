use super::*;
use harw_native_model::Cancellation;
use std::cell::Cell;
use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};

const CLAIM: &str = "The current report contains all entries.";
const SOURCE: &str = "Current readback found two missing entries.";
const WEIGHTS: &[u8] = b"synthetic-relation-model";

fn binding(purpose: Purpose) -> Binding {
    Binding {
        purpose,
        owner_scope: ContentDigest::of(b"owner"),
        admission: ContentDigest::of(b"live owner approval"),
        owner_generation: NonZeroU64::new(1).unwrap(),
        claim_revision: ContentDigest::of(b"claim revision"),
        evidence_revision: ContentDigest::of(b"source revision"),
        claim_content: ContentDigest::of(CLAIM.as_bytes()),
        evidence_content: ContentDigest::of(SOURCE.as_bytes()),
    }
}

fn pair(binding: Binding) -> LivePair {
    LivePair { binding, claim: CLAIM.into(), evidence: SOURCE.into() }
}

struct Fake {
    calls: Arc<AtomicUsize>,
    advice: RelationAdvice,
}

impl Engine for Fake {
    type Request = Observation;
    type Response = RelationAdvice;
    fn infer(&self, input: Observation, _: &Cancellation) -> Result<RelationAdvice, ModelError> {
        assert_eq!(input.claim(), CLAIM);
        assert_eq!(input.evidence(), SOURCE);
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.advice)
    }
}

fn started(binding: Binding, advice: RelationAdvice) -> (NativeModel<Fake>, PackagePin, Arc<AtomicUsize>) {
    let model = NativeModel::default();
    let calls = Arc::new(AtomicUsize::new(0));
    let pin = PackagePin {
        weights: ContentDigest::of(WEIGHTS),
        interface: ContentDigest::of(interface(binding.purpose)),
    };
    model.start(pin, interface(binding.purpose), WEIGHTS, binding.owner_scope, |_| {
        Ok(Fake { calls: calls.clone(), advice })
    }).unwrap();
    (model, pin, calls)
}

#[test]
fn independent_relation_and_abstention_are_distinct_and_not_authority() {
    let b = binding(Purpose::DreamReview);
    for advice in [RelationAdvice::Supports, RelationAdvice::Contradicts,
                   RelationAdvice::NotEnoughInformation, RelationAdvice::Abstain] {
        let (m, pin, count) = started(b, advice);
        let got = review(&m, pin, b, || Some(pair(b))).unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_eq!(got.map(|c| (c.binding(), c.advice())),
                   if advice == RelationAdvice::Abstain { None } else { Some((b, advice)) });
    }
}
#[test]
fn denies_before_inference_on_wrong_source_or_purpose() {
    let b = binding(Purpose::DreamReview);
    let (m, pin, count) = started(b, RelationAdvice::Supports);
    assert!(matches!(review(&m, pin, b, || None), Err(Refusal::Denied)));
    let wrong = Binding { purpose: Purpose::MemoryReview, ..b };
    assert!(matches!(review(&m, pin, wrong, || Some(pair(wrong))),
                     Err(Refusal::InterfaceMismatch)));
    assert!(matches!(review(&m, pin, b, || {
        let mut p = pair(b);
        p.evidence = "unreviewed substitute".into();
        Some(p)
    }), Err(Refusal::InvalidObservation)));
    assert_eq!(count.load(Ordering::SeqCst), 0);
}
#[test]
fn rechecks_owner_generation_and_text_after_inference() {
    let b = binding(Purpose::WorkReview);
    let (m, pin, count) = started(b, RelationAdvice::Contradicts);
    let reads = Cell::new(0);
    let got = review(&m, pin, b, || {
        reads.set(reads.get() + 1);
        Some(pair(if reads.get() == 1 { b } else {
            Binding { owner_generation: NonZeroU64::new(2).unwrap(), ..b }
        }))
    });
    assert!(matches!(got, Err(Refusal::Stale)));
    assert_eq!(reads.get(), 2);
    assert_eq!(count.load(Ordering::SeqCst), 1);
}
