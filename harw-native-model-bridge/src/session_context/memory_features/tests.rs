//! Synthetic data only. Exercise the actual mounted store, running session,
//! ledger and verified native lifecycle without loading an external model.
use super::*;
use harw_context_ledger::{FileLedger, LedgerEntry, LedgerKind, LedgerSink};
use harw_extension_api::ExtensionRegistryBuilder;
use harw_memory::{
    Fact, FactScope, FactStore,
    facts::{FactTerms, Sensitivity},
    project_part::{OriginLabel, ProjectId},
    routing::MemoryStorageScope,
};
use harw_native_model::Cancellation;
use harw_types::AgentRole;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering::SeqCst},
};
use time::OffsetDateTime;

const SOURCE: MemorySpaceRef<'static> = MemorySpaceRef {
    scope: MemoryStorageScope::LegacyFacts(FactScope::Project),
    owner: "fixture-owner",
    space: "fixture-space",
    storage_node: "fixture-node",
};
const WEIGHTS: &[u8] = b"synthetic feature fixture";

// Slot assignments are invented only for this test interface.
fn layout() -> Layout {
    let mut slots = [Signal::Unknown; WIDTH];
    slots[1] = Signal::FactKind;
    slots[4] = Signal::UpdatedUnixNanos;
    slots[7] = Signal::StoredConfidence;
    slots[8] = Signal::OfferedRecords;
    slots[10] = Signal::OmittedRecords;
    slots[25] = Signal::UsedRecords;
    Layout { role: Role::Memory, version: NonZeroU32::MIN, slots }
}

fn pin(layout: Layout) -> PackagePin {
    PackagePin {
        weights: ContentDigest::of(WEIGHTS),
        interface: ContentDigest::of(&layout.interface()),
    }
}

struct Probe {
    calls: Arc<AtomicUsize>,
    context: bool,
    stored_update: i128,
    drops: Arc<AtomicUsize>,
}
impl Drop for Probe {
    fn drop(&mut self) { self.drops.fetch_add(1, SeqCst); }
}

impl Engine for Probe {
    type Request = FeatureRow;
    type Response = ContextAdvice;

    fn infer(&self, row: FeatureRow, _: &Cancellation) -> Result<ContextAdvice, ModelError> {
        self.calls.fetch_add(1, SeqCst);
        assert_eq!(row.layout, layout());
        let mut expected = [Value::Missing; WIDTH];
        expected[1] = Value::Kind(FactType::Fact);
        expected[4] = Value::UnixNanos(self.stored_update);
        expected[7] = Value::Confidence(0.75);
        if self.context {
            expected[8] = Value::Records(1);
            expected[10] = Value::Records(0);
            expected[25] = Value::Records(0);
        }
        assert_eq!(row.values, expected);
        Ok(ContextAdvice::Abstain)
    }
}

#[test]
fn role_version_and_slot_order_are_bound_before_load() {
    let original = layout();
    let mut reordered = original;
    reordered.slots.swap(1, 7);
    for changed in [
        Layout { role: Role::Dream, ..original },
        Layout { version: NonZeroU32::new(2).unwrap(), ..original },
        reordered,
    ] {
        let result = Advisor::<Probe>::start(
            changed,
            ContentDigest::of(b"fixture"),
            pin(original),
            WEIGHTS,
            |_| panic!("interface mismatch must fail before loading"),
        );
        assert!(matches!(result, Err(ModelError::PackageMismatch)));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scenario {
    WithLedger,
    WithoutRevision,
    AllMissing,
    Denied,
    WrongOwner,
    WrongFact,
    WrongCounts,
    UnboundCounts,
    Revoke,
    RevokeDuringLoad,
    AbortBeforeLoad,
    AbortDuringLoad,
    AbortDuringInference,
    AbortDuringCleanup,
    Regrant,
    NewContextRevision,
    ReplayedCounts,
    NewFact,
}

fn exercise(scenario: Scenario) -> (Result<Option<ContextAdvice>, ContextRefusal>, usize) {
    let (result, calls, _) = exercise_mode(scenario, false);
    (result, calls)
}

fn exercise_mode(scenario: Scenario, one_shot: bool) -> (Result<Option<ContextAdvice>, ContextRefusal>, usize, usize) {
    let dir = tempfile::tempdir().unwrap();
    let store = FactStore::open(dir.path(), FactScope::Project)
        .unwrap()
        .with_origin(OriginLabel::Project(ProjectId::parse(&"a".repeat(32)).unwrap()));
    let mut fact = Fact {
        name: "fixture".into(),
        description: "synthetic observation".into(),
        fact_type: FactType::Fact,
        scope: FactScope::Project,
        created: OffsetDateTime::UNIX_EPOCH,
        updated: OffsetDateTime::UNIX_EPOCH,
        confidence: 0.75,
        sources: vec!["synthetic".into()],
        tags: vec![],
        body: "synthetic A".into(),
    };
    let write = |fact: &Fact| {
        store.write_with_terms(
            fact,
            FactTerms { sensitivity: Sensitivity::Normal, valid_until: None },
        ).unwrap();
    };
    write(&fact);
    let mount = MountedFactSource::from_verified_mount(SOURCE, &store).unwrap();
    let metadata = mount.read_native_metadata("fixture", SOURCE.storage_node, |_, _| {
        Some(CurrentFactAccess { processor: None })
    }).unwrap().unwrap();

    let ledger_dir = tempfile::tempdir().unwrap();
    let ledger = Arc::new(FileLedger::open(ledger_dir.path(), 4096).unwrap());
    let (events, _) = tokio::sync::mpsc::unbounded_channel();
    let mut session = AgentSession::new(
        AgentRole::Assistant,
        None,
        ExtensionRegistryBuilder::default().build(),
        events,
    ).with_context_ledger(Some(ledger.clone()));
    let handle = session.try_start_turn().unwrap();
    ledger.record(&[LedgerEntry::new(
        session.id().as_str(),
        handle.turn_id.as_str(),
        LedgerKind::Offered,
        "synthetic label",
    )]);
    let scope = ContentDigest::of(b"synthetic scope");
    let admission = ContextAdmission::new(scope, &session, &handle).unwrap();
    let context = !matches!(scenario, Scenario::WithoutRevision | Scenario::AllMissing | Scenario::UnboundCounts);
    let expected = Revisions {
        owner_generation: NonZeroU64::MIN,
        fact: if scenario == Scenario::WrongFact {
            ContentDigest::of(b"different bytes")
        } else {
            metadata.revision
        },
        context: context.then(|| ContentDigest::of(b"ledger generation A")),
    };
    let selection = Selection {
        session: &session,
        handle: &handle,
        admission: &admission,
        mount: &mount,
        source: if scenario == Scenario::WrongOwner {
            MemorySpaceRef { owner: "other", ..SOURCE }
        } else {
            SOURCE
        },
        name: "fixture",
        execution_node: SOURCE.storage_node,
        expected,
    };
    let mut spec = layout();
    if scenario == Scenario::AllMissing {
        spec.slots = [Signal::Unknown; WIDTH];
        spec.slots[0] = Signal::UsedRecords;
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let loads = AtomicUsize::new(0);
    let drops = Arc::new(AtomicUsize::new(0));
    let load = |_: VerifiedPackage<'_>| {
        loads.fetch_add(1, SeqCst);
        Ok(Probe {
            calls: calls.clone(),
            context,
            // FactStore stamps the write. Use the independent mounted read.
            stored_update: metadata.updated.unix_timestamp_nanos(),
            drops: drops.clone(),
        })
    };
    let mut changed = false;
    let current = |binding: &ContextAdmission, source: MemorySpaceRef<'_>, name: &str, requested: &Layout| {
        assert_eq!(binding, &admission);
        assert_eq!(source, SOURCE);
        assert_eq!(name, "fixture");
        assert_eq!(requested, &spec);
        if scenario == Scenario::Denied || (scenario == Scenario::RevokeDuringLoad && loads.load(SeqCst) > 0) {
            return None;
        }
        let mut revisions = expected;
        if calls.load(SeqCst) > 0 {
            match scenario {
                Scenario::Revoke => return None,
                Scenario::Regrant => revisions.owner_generation = NonZeroU64::new(2).unwrap(),
                Scenario::NewContextRevision => {
                    revisions.context = Some(ContentDigest::of(b"ledger generation B"));
                }
                Scenario::ReplayedCounts if !changed => {
                    changed = true;
                    for i in 0..harw_context_ledger::MAX_OBSERVED_TURNS {
                        ledger.record(&[LedgerEntry::new(
                            "other", &format!("other-{i}"), LedgerKind::Used, "synthetic",
                        )]);
                    }
                    ledger.record(&[LedgerEntry::new(
                        session.id().as_str(), handle.turn_id.as_str(),
                        LedgerKind::Offered, "synthetic label",
                    )]);
                }
                Scenario::NewFact if !changed => {
                    changed = true;
                    fact.body = "synthetic B".into();
                    write(&fact);
                }
                _ => {}
            }
        }
        Some(Grant {
            access: CurrentFactAccess { processor: None },
            revisions,
            activity: (context || scenario == Scenario::UnboundCounts).then_some(TurnActivity {
                offered_records: if scenario == Scenario::WrongCounts { 2 } else { 1 },
                omitted_records: 0,
                used_records: 0,
            }),
        })
    };
    let outcome = if one_shot {
        let abort_calls = calls.clone();
        let abort_drops = drops.clone();
        let aborted = Arc::new(std::sync::atomic::AtomicBool::new(scenario == Scenario::AbortBeforeLoad));
        let load_flag = aborted.clone();
        let load_with_flag = |package: VerifiedPackage<'_>| {
            let engine = load(package)?;
            if scenario == Scenario::AbortDuringLoad { load_flag.store(true, SeqCst); }
            Ok(engine)
        };
        Advisor::<Probe>::review_selected_cancellable(spec, pin(spec), WEIGHTS, &selection,
            current, load_with_flag, move || aborted.load(SeqCst)
                || (scenario == Scenario::AbortDuringInference && abort_calls.load(SeqCst) > 0)
                || (scenario == Scenario::AbortDuringCleanup && abort_drops.load(SeqCst) > 0))
    } else {
        let advisor = Advisor::start(spec, scope, pin(spec), WEIGHTS, load).unwrap();
        advisor.infer(&selection, current)
    };
    (outcome, calls.load(SeqCst), loads.load(SeqCst))
}

#[test]
fn one_shot_load_requires_current_nonempty_observation() {
    assert_eq!(exercise_mode(Scenario::Denied, true), (Err(ContextRefusal::Denied), 0, 0));
    assert_eq!(exercise_mode(Scenario::AllMissing, true), (Ok(None), 0, 0));
    assert_eq!(exercise_mode(Scenario::WithLedger, true), (Ok(Some(ContextAdvice::Abstain)), 1, 1));
    assert_eq!(exercise_mode(Scenario::Revoke, true), (Err(ContextRefusal::Denied), 1, 1));
    assert_eq!(exercise_mode(Scenario::RevokeDuringLoad, true), (Err(ContextRefusal::Denied), 0, 1));
    assert_eq!(exercise_mode(Scenario::NewFact, true), (Err(ContextRefusal::Stale), 1, 1));
    let cancelled = Err(ContextRefusal::Model(ModelError::Cancelled));
    assert_eq!(exercise_mode(Scenario::AbortBeforeLoad, true), (cancelled, 0, 0));
    assert_eq!(exercise_mode(Scenario::AbortDuringLoad, true), (cancelled, 0, 1));
    assert_eq!(exercise_mode(Scenario::AbortDuringInference, true), (cancelled, 1, 1));
    assert_eq!(exercise_mode(Scenario::AbortDuringCleanup, true), (cancelled, 1, 1));
}

#[test]
fn count_zero_requires_a_current_observation() {
    for scenario in [Scenario::WithLedger, Scenario::WithoutRevision] {
        assert_eq!(exercise(scenario), (Ok(Some(ContextAdvice::Abstain)), 1));
    }
    assert_eq!(exercise(Scenario::AllMissing), (Ok(None), 0));
}

#[test]
fn unapproved_or_stale_inputs_never_reach_the_engine() {
    for scenario in [Scenario::Denied, Scenario::WrongOwner, Scenario::UnboundCounts] {
        assert_eq!(exercise(scenario), (Err(ContextRefusal::Denied), 0));
    }
    for scenario in [Scenario::WrongFact, Scenario::WrongCounts] {
        assert_eq!(exercise(scenario), (Err(ContextRefusal::Stale), 0));
    }
}

#[test]
fn recheck_even_an_abstention_against_both_sources_and_owner() {
    assert_eq!(exercise(Scenario::Revoke), (Err(ContextRefusal::Denied), 1));
    for scenario in [Scenario::NewFact, Scenario::NewContextRevision, Scenario::Regrant] {
        assert_eq!(exercise(scenario), (Err(ContextRefusal::Stale), 1));
    }
}

#[test]
fn unchanged_grant_and_counts_do_not_validate_an_evicted_context() {
    assert_eq!(exercise(Scenario::WithLedger), (Ok(Some(ContextAdvice::Abstain)), 1));
    assert_eq!(exercise(Scenario::ReplayedCounts), (Err(ContextRefusal::Stale), 1));
}
