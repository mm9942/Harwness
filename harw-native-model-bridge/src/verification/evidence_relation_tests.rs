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
        subject: SubjectPin {
            identity: ContentDigest::of(b"report identity"),
            revision: ContentDigest::of(b"report revision"),
        },
        claim: RecordPin {
            record: ContentDigest::of(b"claim record"),
            revision: ContentDigest::of(b"claim revision"),
            producer: ContentDigest::of(b"claim producer"),
            origin: ContentDigest::of(b"claim origin"),
        },
        evidence: RecordPin {
            record: ContentDigest::of(b"evidence record"),
            revision: ContentDigest::of(b"source revision"),
            producer: ContentDigest::of(b"checker producer"),
            origin: ContentDigest::of(b"checker origin"),
        },
        claim_content: ContentDigest::of(CLAIM.as_bytes()),
        evidence_content: ContentDigest::of(SOURCE.as_bytes()),
    }
}

fn pair(binding: Binding) -> LivePair {
    LivePair { binding, evidence_subject: binding.subject, claim: CLAIM.into(), evidence: SOURCE.into() }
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

#[test]
fn same_subject_revision_allows_distinct_independent_records() {
    let b = binding(Purpose::WorkReview);
    // A record revision need not be globally unique; origin and record identity
    // are distinct from the version of the subject both producers examined.
    let b = Binding { evidence: RecordPin { revision: b.claim.revision, ..b.evidence }, ..b };
    let (m, pin, count) = started(b, RelationAdvice::Contradicts);
    let result = review(&m, pin, b, || Some(pair(b))).unwrap().unwrap();
    assert_eq!(result.advice(), RelationAdvice::Contradicts);
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[test]
fn reversioned_echo_wrong_subject_and_same_producer_are_not_independent() {
    let b = binding(Purpose::MemoryReview);
    let (m, pin, count) = started(b, RelationAdvice::Supports);
    for evidence in [
        RecordPin { record: b.claim.record, ..b.evidence },
        RecordPin { origin: b.claim.origin, ..b.evidence },
        RecordPin { producer: b.claim.producer, ..b.evidence },
    ] {
        let wrong = Binding { evidence, ..b };
        assert!(matches!(review(&m, pin, wrong, || Some(pair(wrong))), Err(Refusal::Denied)));
    }
    assert!(matches!(review(&m, pin, b, || {
        let mut p = pair(b);
        p.evidence_subject.revision = ContentDigest::of(b"older report revision");
        Some(p)
    }), Err(Refusal::Stale)));
    assert_eq!(count.load(Ordering::SeqCst), 0);
}

#[test]
fn changed_source_origin_after_inference_invalidates_advice() {
    let b = binding(Purpose::DreamReview);
    let (m, pin, count) = started(b, RelationAdvice::Supports);
    let reads = Cell::new(0);
    let result = review(&m, pin, b, || {
        reads.set(reads.get() + 1);
        let evidence = if reads.get() == 1 { b.evidence } else {
            RecordPin { origin: ContentDigest::of(b"replacement origin"), ..b.evidence }
        };
        Some(pair(Binding { evidence, ..b }))
    });
    assert!(matches!(result, Err(Refusal::Stale)));
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[test]
fn memory_claim_adapter_binds_actual_record_and_refuses_other_purposes() {
    use harw_memory::{Fact, FactScope, FactStore, FactType};
    use harw_memory::facts::{FactTerms, Sensitivity};
    use harw_memory::project_part::{OriginLabel, ProjectId};
    use harw_memory::routing::{MemorySpaceRef, MemoryStorageScope};
    use harw_memory::routing::mounted_facts::{CurrentFactAccess, MountedFactSource, NativeClaimSelection};
    let root = tempfile::tempdir().unwrap();
    let store = FactStore::open(root.path(), FactScope::Project).unwrap()
        .with_origin(OriginLabel::Project(ProjectId::parse(&"a".repeat(32)).unwrap()));
    store.write_with_terms(&Fact {
        name: "claim".into(), description: "claim metadata".into(),
        fact_type: FactType::Decision, scope: FactScope::Project,
        created: time::OffsetDateTime::UNIX_EPOCH, updated: time::OffsetDateTime::UNIX_EPOCH,
        confidence: 1.0, sources: vec![], tags: vec![], body: CLAIM.into(),
    }, FactTerms { sensitivity: Sensitivity::Normal, valid_until: None }).unwrap();
    let source = MemorySpaceRef { scope: MemoryStorageScope::LegacyFacts(FactScope::Project),
        owner: "owner", space: "project", storage_node: "node" };
    let mount = MountedFactSource::from_verified_mount(source, &store).unwrap();
    let mut b = binding(Purpose::MemoryReview);
    b.claim.revision = mount.read_native_metadata("claim", "node", |_, _|
        Some(CurrentFactAccess { processor: None })).unwrap().unwrap().revision;
    // Set up the trusted-owner fixture separately from the adapter. The
    // real mount returns the logical record identity, not its producer or
    // independent evidence. These latter pins remain fixtures in this test.
    b.claim.record = mount.read_native_claim("claim", "node", NativeClaimSelection {
        revision: b.claim.revision, start: 0, end: CLAIM.len(), content: b.claim_content,
    }, |check| check.source == source && check.name == "claim").unwrap().record();
    let allowed = |binding: &Binding, check: &harw_memory::routing::mounted_facts::NativeClaimCheck<'_>|
        *binding == b && check.source == source && check.record == b.claim.record;
    let result = read_mounted_memory_claim(&mount, "claim", "node", 0..CLAIM.len(), b, allowed).unwrap();
    assert_eq!(result.literal(), CLAIM);
    for purpose in [Purpose::DreamReview, Purpose::WorkReview] {
        assert!(matches!(read_mounted_memory_claim(&mount, "claim", "node", 0..CLAIM.len(),
            Binding { purpose, ..b }, |_, _| panic!("wrong purpose must not read")), Err(Refusal::Denied)));
    }
    let echo = Binding { evidence: RecordPin { record: b.claim.record, ..b.evidence }, ..b };
    assert!(matches!(read_mounted_memory_claim(&mount, "claim", "node", 0..CLAIM.len(),
        echo, |_, _| panic!("same record is not independent")), Err(Refusal::Denied)));
    let different = Binding { claim: RecordPin { record: ContentDigest::of(b"unrelated"), ..b.claim }, ..b };
    assert!(matches!(read_mounted_memory_claim(&mount, "claim", "node", 0..CLAIM.len(),
        different, |_, _| panic!("wrong record must not read")), Err(Refusal::Denied)));
    assert!(matches!(read_mounted_memory_claim(&mount, "claim", "node", 0..CLAIM.len(), b,
        |_, _| false), Err(Refusal::Denied)));
}
