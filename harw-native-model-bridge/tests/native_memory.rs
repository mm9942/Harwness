use harw_digest::ContentDigest;
use harw_memory::{
    Fact, FactScope, FactStore, FactType,
    facts::{FactTerms, Sensitivity},
    project_part::{OriginLabel, ProjectId},
    routing::{
        MemorySpaceRef, MemoryStorageScope,
        mounted_facts::{
            CurrentFactAccess, MountedFactSource, NativeEvidenceVerdict, NativeFactRevalidation,
            NativeRecallMetadata, NativeReviewRefusal,
        },
    },
};
use harw_native_model::{Cancellation, Engine, Error, NativeModel, PackagePin};
use harw_native_model_bridge::{BridgeError, NativeMemoryAdvice, NativeMemoryBridge};
use std::sync::{
    Arc, Barrier,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use time::OffsetDateTime;
const SOURCE: MemorySpaceRef<'static> = MemorySpaceRef {
    scope: MemoryStorageScope::LegacyFacts(FactScope::Project),
    owner: "synthetic-owner",
    space: "synthetic-project",
    storage_node: "node-a",
};
fn allow<'a>(source: MemorySpaceRef<'a>, name: &str) -> Option<CurrentFactAccess<'a>> {
    (source == SOURCE && name == "lesson").then_some(CurrentFactAccess { processor: None })
}
struct FixtureEngine {
    pause: Arc<AtomicBool>,
    entered: Arc<Barrier>,
    release: Arc<Barrier>,
    calls: Arc<AtomicUsize>,
}
impl Engine for FixtureEngine {
    type Request = NativeRecallMetadata;
    type Response = NativeMemoryAdvice;
    fn infer(
        &self,
        m: NativeRecallMetadata,
        c: &Cancellation,
    ) -> Result<NativeMemoryAdvice, Error> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.pause.load(Ordering::Acquire) {
            self.entered.wait();
            self.release.wait();
        }
        if c.requested() {
            return Err(Error::Cancelled);
        }
        Ok(NativeMemoryAdvice::ProposeReview {
            revision: m.revision,
        })
    }
}
#[test]
fn one_compiled_engine_uses_real_store_and_late_results_cannot_override_new_experience() {
    let dir = tempfile::tempdir().unwrap();
    let origin = OriginLabel::Project(ProjectId::parse(&"a".repeat(32)).unwrap());
    let store = FactStore::open(dir.path(), FactScope::Project)
        .unwrap()
        .with_origin(origin.clone());
    let mut fact = Fact {
        name: "lesson".into(),
        description: "synthetic hypothesis".into(),
        fact_type: FactType::Fact,
        scope: FactScope::Project,
        created: OffsetDateTime::UNIX_EPOCH,
        updated: OffsetDateTime::UNIX_EPOCH,
        confidence: 0.99,
        sources: vec!["synthetic-source".into()],
        tags: vec![],
        body: "A".into(),
    };
    let terms = FactTerms {
        sensitivity: Sensitivity::Normal,
        valid_until: None,
    };
    store.write_with_terms(&fact, terms).unwrap();
    let mount = MountedFactSource::from_verified_mount(SOURCE, &store).unwrap();
    let model = NativeModel::<FixtureEngine>::default();
    let scope = ContentDigest::of(b"synthetic-live-host-scope");
    let weights = b"immutable-fixture-model";
    let interface = b"native-observation/v1";
    let pin = PackagePin {
        weights: ContentDigest::of(weights),
        interface: ContentDigest::of(interface),
    };
    let pause = Arc::new(AtomicBool::new(false));
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let calls = Arc::new(AtomicUsize::new(0));
    model
        .start(pin, interface, weights, scope, |_| {
            Ok(FixtureEngine {
                pause: pause.clone(),
                entered: entered.clone(),
                release: release.clone(),
                calls: calls.clone(),
            })
        })
        .unwrap();
    let bridge = NativeMemoryBridge::new(&model, &mount, scope, SOURCE.storage_node);
    let proof = ContentDigest::of(b"synthetic independent result");
    let candidate = bridge
        .review("lesson", allow, |m| NativeFactRevalidation::Corroborated {
            revision: m.revision,
            evidence: proof,
        })
        .unwrap()
        .unwrap();
    let a = candidate.revision();
    assert_eq!(
        candidate.observation().verdict(),
        NativeEvidenceVerdict::Corroborated
    );
    assert!(candidate.observation().matches_source(SOURCE, "lesson"));
    assert_eq!(candidate.observation().evidence(), proof);
    assert!(!candidate.observation().matches_source(SOURCE, "other"));
    for source in [
        MemorySpaceRef { owner: "other", ..SOURCE },
        MemorySpaceRef { space: "other", ..SOURCE },
        MemorySpaceRef { storage_node: "other", ..SOURCE },
        MemorySpaceRef { scope: MemoryStorageScope::PrivateLocal, ..SOURCE },
    ] {
        assert!(!candidate.observation().matches_source(source, "lesson"));
    }
    let debug = format!("{candidate:?}");
    for private in [SOURCE.owner, SOURCE.space, SOURCE.storage_node, "lesson", "synthetic-source"] {
        assert!(!debug.contains(private));
    }
    assert_eq!(
        bridge.review("lesson", allow, |m| NativeFactRevalidation::Contradicted {
            revision: m.revision,
            evidence: proof
        }),
        Err(BridgeError::Review(NativeReviewRefusal::Contradicted))
    );
    pause.store(true, Ordering::Release);
    std::thread::scope(|s| {
        let h = s.spawn(|| {
            bridge.review("lesson", allow, |_| {
                panic!("revision A stale before verifier")
            })
        });
        entered.wait();
        fact.body = "B".into();
        let changed = store.write_with_terms(&fact, terms);
        release.wait();
        changed.unwrap();
        assert_eq!(
            h.join().unwrap(),
            Err(BridgeError::Review(NativeReviewRefusal::Stale))
        );
    });
    pause.store(false, Ordering::Release);
    let live = AtomicBool::new(true);
    assert_eq!(
        bridge.review(
            "lesson",
            |source, name| if live.load(Ordering::Acquire) {
                allow(source, name)
            } else {
                None
            },
            |m| {
                live.store(false, Ordering::Release);
                NativeFactRevalidation::Corroborated {
                    revision: m.revision,
                    evidence: proof,
                }
            }
        ),
        Err(BridgeError::Review(NativeReviewRefusal::Unreadable))
    );
    drop(bridge);
    drop(mount);
    drop(store);
    let store = FactStore::open_existing(dir.path(), FactScope::Project)
        .unwrap()
        .with_origin(origin);
    let mount = MountedFactSource::from_verified_mount(SOURCE, &store).unwrap();
    let bridge = NativeMemoryBridge::new(&model, &mount, scope, SOURCE.storage_node);
    let next = bridge
        .review("lesson", allow, |m| NativeFactRevalidation::Corroborated {
            revision: m.revision,
            evidence: proof,
        })
        .unwrap()
        .unwrap();
    assert_ne!(next.revision(), a);
    assert_eq!(candidate.revision(), a);
    assert_eq!(calls.load(Ordering::SeqCst), 5);
    model.stop().unwrap();
}

#[test]
fn native_review_keeps_identical_bytes_scoped_and_rejects_stale_or_unknown_relations() {
    let dir = tempfile::tempdir().unwrap();
    let store = FactStore::open(dir.path(), FactScope::Project)
        .unwrap()
        .with_origin(OriginLabel::Project(ProjectId::parse(&"b".repeat(32)).unwrap()));
    let fact = Fact {
        name: "lesson".into(),
        description: "synthetic claim".into(),
        fact_type: FactType::Fact,
        scope: FactScope::Project,
        created: OffsetDateTime::UNIX_EPOCH,
        updated: OffsetDateTime::UNIX_EPOCH,
        confidence: 1.0,
        sources: vec!["evidence:claimed".into()],
        tags: vec!["corroborated".into()],
        body: "untrusted claim".into(),
    };
    let terms = FactTerms {
        sensitivity: Sensitivity::Normal,
        valid_until: None,
    };
    store.write_with_terms(&fact, terms).unwrap();
    let mount = MountedFactSource::from_verified_mount(SOURCE, &store).unwrap();
    let read = || {
        mount
            .read_native_metadata("lesson", SOURCE.storage_node, allow)
            .unwrap()
            .unwrap()
            .revision
    };
    let revision = read();
    let proof = ContentDigest::of(b"independent outcome");
    let corroborated = |revision, evidence| NativeFactRevalidation::Corroborated {
        revision,
        evidence,
    };
    let contradicted = |revision, evidence| NativeFactRevalidation::Contradicted {
        revision,
        evidence,
    };
    let review = |outcome| {
        mount.review_native_observation("lesson", SOURCE.storage_node, revision, allow, |_| outcome)
    };
    let first = review(corroborated(revision, proof)).unwrap();
    let other = MemorySpaceRef {
        owner: "second-owner",
        ..SOURCE
    };
    let second_mount = MountedFactSource::from_verified_mount(other, &store).unwrap();
    assert_eq!(
        second_mount.review_native_observation(
            "lesson", other.storage_node, revision, allow, |_| panic!("foreign grant"),
        ),
        Err(NativeReviewRefusal::Unreadable)
    );
    let second = second_mount
        .review_native_observation(
            "lesson",
            other.storage_node,
            revision,
            |source, name| {
                (source == other && name == "lesson")
                    .then_some(CurrentFactAccess { processor: None })
            },
            |_| corroborated(revision, proof),
        )
        .unwrap();
    assert_eq!(first.revision(), second.revision());
    assert_eq!(first.evidence(), second.evidence());
    assert_ne!(first, second);
    let old = ContentDigest::of(b"older revision");
    let zero: ContentDigest = "0".repeat(64).parse().unwrap();
    use NativeReviewRefusal::{Contradicted, Stale, Unverified};
    for (result, refusal) in [
        (NativeFactRevalidation::Unverified, Unverified),
        (corroborated(old, proof), Stale),
        (contradicted(old, proof), Stale),
        (contradicted(revision, proof), Contradicted),
        (contradicted(revision, zero), Unverified),
        (corroborated(revision, zero), Unverified),
    ] {
        assert_eq!(review(result), Err(refusal));
    }
    assert_eq!(read(), revision);
}
