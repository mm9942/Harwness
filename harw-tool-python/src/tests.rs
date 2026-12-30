//! Synthetic plan identities and isolated temporary stores. No commands or jobs.
mod planning_cases;
use super::*;
use std::collections::{BTreeMap, BTreeSet};
use std::num::{NonZeroU32, NonZeroU64};

use harw_python_core::{
    AdapterIdentity, GraphBounds, PyPlan, ResolvedFile, ResourceBounds, TargetState,
};
use harw_types::{TenantId, WorkspaceId};

#[test]
fn gateway_reviewer_binds_operator_identity_without_a_surface_alias() {
    use harw_types::IngressSurface::{Gateway, Tui};
    let principal = |id: &str, surface, tier| Principal::trusted_ingress(
        PrincipalKind::Human, id, surface, tier,
    );
    let actor = ApprovalActor::Operator { id: "device:reviewer".into() };
    let human = principal("device:reviewer", Gateway, PermissionTier::Owner);
    assert_eq!(human.approval_actor(), None);
    assert!(reviewer_matches(&human, &actor));
    assert!(!reviewer_matches(&human.child_of("python"), &actor));
    assert!(!reviewer_matches(&principal("device:other", Gateway, PermissionTier::Owner), &actor));
    assert!(!reviewer_matches(&principal("device:reviewer", Gateway, PermissionTier::Operator), &actor));
    let local = principal("uid:7", Tui, PermissionTier::Owner);
    assert!(!reviewer_matches(&local, &ApprovalActor::Operator { id: "local-tui".into() }));
    assert!(reviewer_matches(&local, &ApprovalActor::Operator { id: "uid:7".into() }));
    let malformed = principal("uid:07", Tui, PermissionTier::Owner);
    assert!(!reviewer_matches(&malformed, &ApprovalActor::Operator { id: "uid:07".into() }));
}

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
    let reviewer = Principal::trusted_ingress(PrincipalKind::Human, "local-tui",
        harw_types::IngressSurface::Tui, PermissionTier::Operator);
    Binding {
        actor: reviewer.child_of("python-planner"), reviewer,
        agent_snapshot: "agent-a".into(),
        scope: JobScope::new(
            TenantId::from_str("tenant-a"),
            WorkspaceId::from_str("workspace-a"),
            ApprovalActor::Operator { id: "local-tui".into() },
        ),
        session: SessionId::from_str("session-a"),
        turn: TurnId::from_str("turn-a"),
        call: ToolCallId::from_str("call-a"),
        store_root: "store-a".into(),
        approval_root: "approvals-a".into(),
        write_scope: FileWriteScope::workspace(),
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
    let changes: [fn(&mut Binding); 11] = [
        |b| b.actor = b.reviewer.child_of("other"),
        |b| b.reviewer = Principal::trusted_ingress(PrincipalKind::Human, "local-tui",
            harw_types::IngressSurface::Tui, PermissionTier::Owner),
        |b| b.agent_snapshot = "revised".into(),
        |b| b.session = SessionId::from_str("session-b"),
        |b| b.turn = TurnId::from_str("turn-b"),
        |b| b.call = ToolCallId::from_str("call-b"),
        |b| b.store_root = "store-b".into(),
        |b| b.approval_root = "approvals-b".into(),
        |b| b.write_scope = FileWriteScope::exact_files(["result.csv"]).unwrap(),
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
        stop: None,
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

struct CsvReview(AdapterIdentity);

impl ReviewAdapterFor<LoadCsv> for CsvReview {
    fn identity(&self, _: LoadCsv) -> AdapterIdentity { self.0.clone() }
}

impl ReviewAdapterFor<ExportCsv> for CsvReview {
    fn identity(&self, _: ExportCsv) -> AdapterIdentity { self.0.clone() }
}

impl ReviewAdapterFor<Filter> for CsvReview {
    fn identity(&self, _: Filter) -> AdapterIdentity { self.0.clone() }
}

impl ReviewAdapterFor<GroupSum> for CsvReview {
    fn identity(&self, _: GroupSum) -> AdapterIdentity { self.0.clone() }
}

#[test]
fn review_requires_exact_registered_operation_worker_and_adapter() {
    let current = resolved();
    let mut owner = CsvReview(current.adapters.values().next().unwrap().clone());
    let load = LoadCsv::register_adapter(&owner).unwrap();
    let export = ExportCsv::register_adapter(&owner).unwrap();
    let registry = ReviewAdapters::assemble(current.worker, [load.clone(), export.clone()]).unwrap();
    let plan = checked();
    assert!(registry.verify(&plan, &current).is_ok());
    let partial = ReviewAdapters::assemble(current.worker, [load.clone()]).unwrap();
    assert!(matches!(partial.verify(&plan, &current),
        Err(Refusal::Plan(PyError::MissingAdapter { .. }))));
    assert!(matches!(ReviewAdapters::assemble(current.worker, [load.clone(), load.clone()]),
        Err(Refusal::Plan(PyError::DuplicateOperation { .. }))));
    owner.0.digest = ContentDigest::of(b"changed");
    let conflicting = ExportCsv::register_adapter(&owner).unwrap();
    assert!(matches!(ReviewAdapters::assemble(current.worker, [load, conflicting]),
        Err(Refusal::AdapterChanged)));

    let mut changed = resolved();
    changed.worker = ContentDigest::of(b"replacement");
    assert!(matches!(registry.verify(&plan, &changed), Err(Refusal::WorkerChanged)));
    let mut changed = resolved();
    changed.adapters.values_mut().next().unwrap().digest = ContentDigest::of(b"replacement");
    assert!(matches!(registry.verify(&plan, &changed), Err(Refusal::AdapterChanged)));
}

#[test]
fn full_profile_pins_only_demanded_adapters_before_resolution() {
    let current = resolved();
    let owner = CsvReview(current.adapters.values().next().unwrap().clone());
    let full = ReviewAdapters::first_party(current.worker, &owner).unwrap();
    let plan = checked();
    assert_eq!(full.identities.len(), catalog().unwrap().iter().count());
    let pinned = full.for_plan(&plan).unwrap();
    assert_eq!(pinned.identities, current.adapters);
    assert!(pinned.verify(&plan, &current).is_ok());

    let partial = ReviewAdapters::assemble(current.worker, [
        LoadCsv::register_adapter(&owner).unwrap(),
    ]).unwrap();
    assert!(matches!(partial.for_plan(&plan),
        Err(Refusal::Plan(PyError::MissingAdapter { operation }))
        if operation == *ExportCsv::descriptor().unwrap().contract().id()));
}

#[test]
fn replacing_both_registry_and_resolver_cannot_rebind_pending_plan() {
    let mut current = resolved();
    let mut owner = CsvReview(current.adapters.values().next().unwrap().clone());
    let plan = checked();
    let pinned = ReviewAdapters::first_party(current.worker, &owner)
        .unwrap().for_plan(&plan).unwrap();
    owner.0.digest = ContentDigest::of(b"replacement");
    current.adapters.values_mut().for_each(|a| *a = owner.0.clone());
    let live = ReviewAdapters::first_party(current.worker, &owner).unwrap();
    assert!(live.verify(&plan, &current).is_ok());
    assert!(matches!(pinned.verify(&plan, &current), Err(Refusal::AdapterChanged)));
    current.worker = ContentDigest::of(b"other-worker");
    assert!(matches!(pinned.verify(&plan, &current), Err(Refusal::WorkerChanged)));
}

#[test]
fn duplicate_wire_contract_cannot_substitute_for_the_declared_marker() {
    struct Lookalike;
    impl harw_python_core::ReviewOperation for Lookalike {
        fn review_descriptor(&self) -> Result<harw_python_core::OperationDescriptor, PyError> {
            LoadCsv::descriptor()
        }
    }
    impl ReviewAdapterFor<Lookalike> for CsvReview {
        fn identity(&self, _: Lookalike) -> AdapterIdentity { self.0.clone() }
    }

    let current = resolved();
    let owner = CsvReview(current.adapters.values().next().unwrap().clone());
    let forged = AdapterRegistration::bind(Lookalike, &owner).unwrap();
    assert!(matches!(
        ReviewAdapters::assemble(current.worker, [forged]),
        Err(Refusal::AdapterChanged)
    ));
}

struct PrivateHome(PathBuf);

impl Drop for PrivateHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(super) fn with_review(run: impl FnOnce(Host<'_>, Review, ApprovalRecord, ResolvedBindings)) {
    use harw_authority::{
        PermissionSet, SandboxSpec, WorkspaceRegistration, WorkspaceRegistry,
    };
    let path = std::env::temp_dir().join(format!("harw-review-{}", SessionId::new()));
    std::fs::create_dir(&path).unwrap();
    let home = PrivateHome(path);
    std::fs::create_dir(home.0.join("workspace")).unwrap();
    let store = KnowledgeStore::new(&home.0.join("knowledge"));
    let approvals = ApprovalStore::new(&home.0);
    let binding = identity();
    let registry = WorkspaceRegistry::build(&home.0, [WorkspaceRegistration {
        tenant: binding.scope.tenant().clone(),
        workspace: binding.scope.workspace().clone(),
        root: "workspace".into(),
    }]).unwrap();
    let workspace = registry.resolve(binding.scope.tenant(), binding.scope.workspace()).unwrap();
    let sandbox = SandboxSpec::from_resolved(workspace, PermissionSet::from_policy([
        Permission::ReadWorkspace, Permission::WriteWorkspace, Permission::ExecuteProcess,
    ]));
    let context = ToolExecutionContext::new(binding.session.clone(), binding.turn, sandbox)
        .with_cancel(CancelToken::new());
    let current = resolved();
    let owner = CsvReview(current.adapters.values().next().unwrap().clone());
    let adapters = ReviewAdapters::first_party(current.worker, &owner).unwrap();
    let host = Host {
        actor: &binding.actor, reviewer: &binding.reviewer, agent_snapshot: &binding.agent_snapshot,
        store: &store,
        approvals: &approvals,
        context: &context,
        call: &binding.call,
        job: &binding.scope,
        environment: &binding.environment,
        adapters: &adapters,
        limits: limits(),
    };
    let review = prepare(&host, Draft::Typed(draft())).unwrap()
        .freeze_for_review(&host, current.clone()).unwrap();
    let request = ApprovalRecord {
        request: ItemId::new(),
        session: binding.session,
        call_id: binding.call.clone(),
        actor: binding.scope.submitter().clone(),
        tenant: Some(binding.scope.tenant().clone()),
        issued_at: SystemClock.now(),
    };
    approvals.issue(&request).unwrap();
    run(host, review, request, current);
}

fn selected<'a>(review: &Review, record: &'a ApprovalRecord) -> ReleaseRequest<'a> {
    ReleaseRequest {
        request: &record.request,
        reviewer: &record.actor,
        digest: review.digest(),
    }
}

#[test]
fn matching_review_does_not_authorize_release() {
    with_review(|host, review, record, current| {
        for _ in 0..2 {
            assert!(matches!(review.release(&host, &current, selected(&review, &record)),
                Err(Refusal::ExecutionUnavailable)));
            assert_eq!(host.approvals.pending(&record.session, &record.request).unwrap(), record);
            assert!(host.approvals.resolution(&record.session, &record.request).unwrap().is_none());
        }
        host.approvals.resolve(&record.session, &record.request, ReviewDecision::Rejected,
            None, &record.actor, &SystemClock).unwrap();
        assert!(matches!(review.release(&host, &current, selected(&review, &record)),
            Err(Refusal::RequestDenied)));
    });
}

#[test]
fn release_rejects_mismatched_actor_plan_authority_and_previous_consent() {
    with_review(|host, review, record, current| {
        let stranger = ApprovalActor::Operator { id: "stranger".into() };
        let request = ReleaseRequest { reviewer: &stranger, ..selected(&review, &record) };
        assert!(matches!(review.release(&host, &current, request), Err(Refusal::WrongRequest)));
        let mut changed = current.clone();
        changed.worker = ContentDigest::of(b"other-worker");
        let digest = bind(checked(), &environment(), changed).unwrap().digest();
        let request = ReleaseRequest { digest, ..selected(&review, &record) };
        assert!(matches!(review.release(&host, &current, request), Err(Refusal::StaleReview)));
        let other = JobScope::new(host.job.tenant().clone(), host.job.workspace().clone(), stranger);
        let other_host = Host { job: &other, ..host };
        assert!(matches!(review.release(&other_host, &current, selected(&review, &record)),
            Err(Refusal::StaleReview)));
        host.approvals.resolve(&record.session, &record.request, ReviewDecision::ApprovedOnce,
            None, &record.actor, &SystemClock).unwrap();
        assert!(matches!(review.release(&host, &current, selected(&review, &record)),
            Err(Refusal::RequestAlreadyResolved)));
    });
}

#[test]
fn release_rechecks_process_authority_and_original_turn_cancellation() {
    with_review(|host, review, record, current| {
        let rebuilt = |sandbox| ToolExecutionContext::new(
            host.context.session_id().clone(), host.context.turn_id().clone(), sandbox,
        );
        let dropped = rebuilt(host.context.sandbox().clone());
        let missing = Host { context: &dropped, ..host };
        assert!(matches!(review.release(&missing, &current, selected(&review, &record)),
            Err(Refusal::StopUnavailable)));
        let restricted = host.context.sandbox().restrict(
            &harw_authority::PermissionRequest::from_permissions([
                Permission::ReadWorkspace, Permission::WriteWorkspace,
            ]),
        );
        let denied = rebuilt(restricted).with_cancel(CancelToken::new());
        let revoked = Host { context: &denied, ..host };
        assert!(matches!(review.release(&revoked, &current, selected(&review, &record)),
            Err(Refusal::PermissionMissing(Permission::ExecuteProcess))));
        host.context.cancel().unwrap().cancel(harw_types::cancel::CancelReason::User);
        let fresh = dropped.with_cancel(CancelToken::new());
        let new_host = Host { context: &fresh, ..host };
        assert!(matches!(review.release(&new_host, &current, selected(&review, &record)),
            Err(Refusal::Cancelled)));
        assert!(host.approvals.resolution(&record.session, &record.request).unwrap().is_none());
    });
}

#[test]
fn release_rejects_expiry_tenantless_request_and_revised_workbench() {
    with_review(|host, review, record, current| {
        let mut stale = record.clone();
        stale.request = ItemId::new();
        stale.issued_at = "2000-01-01T00:00:00Z".parse().unwrap();
        host.approvals.issue(&stale).unwrap();
        assert!(matches!(review.release(&host, &current, selected(&review, &stale)),
            Err(Refusal::RequestExpired)));
        let mut legacy = record.clone();
        legacy.request = ItemId::new();
        legacy.tenant = None;
        host.approvals.issue(&legacy).unwrap();
        assert!(matches!(review.release(&host, &current, selected(&review, &legacy)),
            Err(Refusal::WrongRequest)));
        harw_knowledge::workbench::add_hypothesis(
            host.store,
            &WorkbenchScope::Session(record.session.as_str().to_owned()),
            &harw_knowledge::AgentId::new("agent-a"),
            "an independent change",
            SystemClock.now(),
        ).unwrap();
        assert!(matches!(review.release(&host, &current, selected(&review, &record)),
            Err(Refusal::StaleReview)));
        for original in [stale, legacy, record] {
            assert!(host.approvals.resolution(&original.session, &original.request).unwrap().is_none());
        }
    });
}
