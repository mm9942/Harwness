//! Synthetic values only. No authority, approval, filesystem, command or job.
use super::*;
use std::collections::{BTreeMap, BTreeSet};
use std::num::{NonZeroU32, NonZeroU64};

use harw_python_core::{
    AdapterIdentity, GraphBounds, PyPlan, ResolvedFile, ResourceBounds, TargetState,
};
use harw_types::{TenantId, WorkspaceId};

fn limits() -> ExecutionBounds {
    ExecutionBounds {
        graph: GraphBounds::STANDARD,
        resources: ResourceBounds {
            wall_time_ms: NonZeroU64::MIN,
            cpu_time_ms: NonZeroU64::MIN,
            memory_bytes: NonZeroU64::MIN,
            output_bytes: NonZeroU64::MIN,
            max_processes: NonZeroU32::MIN,
            max_parallel_steps: NonZeroU32::MIN,
        },
    }
}

fn environment() -> ResolvedEnv {
    ResolvedEnv {
        revision: "example@rev3".parse().unwrap(),
        manifest: ContentDigest::of(b"manifest"),
    }
}

fn draft() -> PyPlanDraft {
    PyPlan::builder(environment().revision, limits().resources)
        .dataset("input.csv".parse().unwrap())
        .export_csv("result.csv".parse().unwrap())
        .build()
        .unwrap()
}

fn checked() -> CheckedDraft {
    check(Draft::Typed(draft()), &limits(), &environment()).unwrap()
}

fn resolved() -> ResolvedBindings {
    let adapter = AdapterIdentity {
        id: "csv@1".parse().unwrap(),
        digest: ContentDigest::of(b"adapter"),
    };
    ResolvedBindings {
        env: environment(),
        worker: ContentDigest::of(b"worker"),
        adapters: BTreeMap::from([
            ("dataset.load_csv@1".parse().unwrap(), adapter.clone()),
            ("dataset.export_csv@1".parse().unwrap(), adapter),
        ]),
        files: BTreeMap::from([(
            "input.csv".parse().unwrap(),
            ResolvedFile {
                digest: ContentDigest::of(b"abc"),
                size_bytes: 3,
            },
        )]),
        outputs: BTreeMap::from([("result.csv".parse().unwrap(), TargetState::Absent)]),
        network: NetworkScope::Denied,
    }
}

// Identity metadata only. No SandboxSpec, approval or executable capability.
fn identity() -> Binding {
    Binding {
        scope: JobScope::new(
            TenantId::from_str("tenant-a"),
            WorkspaceId::from_str("workspace-a"),
            ApprovalActor::Operator { id: "actor-a".into() },
        ),
        session: SessionId::from_str("session-a"),
        turn: TurnId::from_str("turn-a"),
        call: ToolCallId::from_str("call-a"),
        store_root: "store-a".into(),
        workspace_root: "workspace-a".into(),
        projection: ContentDigest::of(b"manifest and hypotheses"),
        environment: environment(),
        limits: limits(),
    }
}

#[test]
fn generated_catalog_preserves_typed_and_wire_effects() {
    let bytes = serde_json::to_vec(&draft()).unwrap();
    let wire = check(Draft::Wire(&bytes), &limits(), &environment()).unwrap();
    let typed = checked();
    assert_eq!(typed, wire);
    let descriptors = catalog().unwrap();
    assert_eq!(descriptors.iter().count(), 4);
    assert_eq!(typed.contracts().len(), 2);
    let mut effects = BTreeSet::new();
    for (id, contract) in typed.contracts() {
        let descriptor = descriptors.get(id).unwrap();
        assert_eq!(descriptor.contract(), contract);
        assert_eq!(
            descriptor.step_schema()["properties"]["operation"]["const"],
            id.to_string()
        );
        effects.extend(contract.effects().iter());
    }
    assert_eq!(
        effects,
        BTreeSet::from([
            EffectKind::ReadFile,
            EffectKind::ReadArtifact,
            EffectKind::WriteArtifact,
        ])
    );
    assert_eq!(
        bind(typed, &environment(), resolved()).unwrap().digest(),
        bind(wire, &environment(), resolved()).unwrap().digest()
    );
}

#[test]
fn refuses_notes_unknown_operations_and_model_supplied_scope() {
    let mut plan = draft();
    plan.nodes[0].operation = "dataset.other@1".parse().unwrap();
    assert!(matches!(
        check(Draft::Typed(plan), &limits(), &environment()),
        Err(Refusal::Plan(PyError::UnknownOperation { .. }))
    ));
    let mut wire = serde_json::to_value(draft()).unwrap();
    wire["session"] = serde_json::json!("session-b");
    let bytes = serde_json::to_vec(&wire).unwrap();
    for input in [bytes.as_slice(), &b"# pretend this is a plan"[..]] {
        assert!(check(Draft::Wire(input), &limits(), &environment()).is_err());
    }
}

#[test]
fn binding_includes_host_scope_call_and_projection() {
    let old = identity();
    assert!(old.ensure_current(&identity()).is_ok());
    let changes: [fn(&mut Binding); 6] = [
        |b| b.session = SessionId::from_str("session-b"),
        |b| b.turn = TurnId::from_str("turn-b"),
        |b| b.call = ToolCallId::from_str("call-b"),
        |b| b.store_root = "store-b".into(),
        |b| b.projection = ContentDigest::of(b"changed"),
        |b| b.scope = JobScope::new(
            TenantId::from_str("tenant-b"),
            b.scope.workspace().clone(),
            b.scope.submitter().clone(),
        ),
    ];
    for change in changes {
        let mut current = identity();
        change(&mut current);
        assert!(matches!(old.ensure_current(&current), Err(Refusal::StaleReview)));
    }
}

#[test]
fn refuses_unpinned_environment_and_network() {
    let mut different = environment();
    different.revision = "example@rev4".parse().unwrap();
    assert!(matches!(
        check(Draft::Typed(draft()), &limits(), &different),
        Err(Refusal::EnvironmentChanged)
    ));
    let mut rebound = resolved();
    rebound.env.manifest = ContentDigest::of(b"changed under same revision");
    assert!(matches!(
        bind(checked(), &environment(), rebound),
        Err(Refusal::EnvironmentChanged)
    ));
    let mut network = resolved();
    network.network = NetworkScope::Egress(BTreeSet::new());
    assert!(matches!(
        bind(checked(), &environment(), network),
        Err(Refusal::UnsupportedEffect)
    ));
}

#[test]
fn refuses_unknown_or_existing_output_for_create_only_plan() {
    let mut missing = resolved();
    missing.outputs.clear();
    assert!(matches!(
        bind(checked(), &environment(), missing),
        Err(Refusal::Plan(PyError::MissingTargetState { .. }))
    ));
    let mut exists = resolved();
    *exists.outputs.values_mut().next().unwrap() = TargetState::Existing(ResolvedFile {
        digest: ContentDigest::of(b"old"),
        size_bytes: 3,
    });
    assert!(matches!(
        bind(checked(), &environment(), exists),
        Err(Refusal::Plan(PyError::ReplaceNotRequested { .. }))
    ));
}

#[test]
fn current_bindings_must_match_the_frozen_review() {
    let review = Review {
        binding: identity(),
        plan: bind(checked(), &environment(), resolved()).unwrap(),
    };
    assert!(review.compare_bindings(&resolved()).is_ok());
    let changes: [fn(&mut ResolvedBindings); 5] = [
        |r| r.worker = ContentDigest::of(b"worker-b"),
        |r| r.env.manifest = ContentDigest::of(b"manifest-b"),
        |r| r.adapters.clear(),
        |r| r.files.values_mut().next().unwrap().digest = ContentDigest::of(b"xyz"),
        |r| r.outputs.clear(),
    ];
    for change in changes {
        let mut current = resolved();
        change(&mut current);
        assert!(matches!(
            review.compare_bindings(&current),
            Err(Refusal::StaleReview)
        ));
    }
}

#[test]
fn output_requests_cannot_escape_the_current_file_ceiling() {
    let plan = checked();
    let allowed = FileWriteScope::exact_files(["result.csv"]).unwrap();
    let other = FileWriteScope::exact_files(["other.csv"]).unwrap();
    assert!(check_writes(&allowed, &plan).is_ok());
    assert!(matches!(
        check_writes(&other, &plan),
        Err(Refusal::WriteOutsideScope)
    ));
}
