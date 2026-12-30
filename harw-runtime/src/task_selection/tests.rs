use super::*;
use crate::test_support::{TestError, TestResult, ctx};
use harw_extension_api::DelegationTargetInfo;
use harw_plan::{Assignment, testing::{base_node, base_plan}};

fn roster() -> TestResult<AgentRoster> {
    let home = tempfile::tempdir().map_err(ctx("tempdir"))?;
    let report = harw_home::ensure_home(home.path()).map_err(ctx("bundle"))?;
    let config = harw_config::discover_config(&[
        home.path().to_path_buf(), report.profile_dir.clone(),
    ]).map_err(ctx("discovery"))?;
    let agents = harw_registry_defaults::config_agents::ConfigAgents::from_config(&config)
        .map_err(ctx("lower"))?;
    let builtin = harw_registry_defaults::embedded_agents::builtin_agent_irs(
        time::OffsetDateTime::now_utc(),
    ).map_err(ctx("builtin"))?;
    AgentRoster::from_irs(&builtin, &agents).map_err(ctx("roster"))
}

fn instance(roster: &AgentRoster, name: &str) -> TestResult<Instance> {
    let ir = roster.definitions().get(name).ok_or(TestError::Missing("definition"))?;
    Ok(Instance {
        session: SessionId::new(), turn: TurnId::new(), name: name.to_owned(),
        handoff: harw_types::ToolCallId::new(),
        snapshot: ir.snapshot_id(),
    })
}

fn offered(name: &str, role: AgentRoleId) -> DelegationTargets {
    let mut info = DelegationTargetInfo::named(name.to_owned());
    info.role = role_label(role).to_owned();
    DelegationTargets { targets: vec![info], ..Default::default() }
}

#[test]
fn unknown_operations_symbols_and_unbound_scope_never_become_writes() {
    let mut p = base_plan();
    let tenant = TenantId::from_str("tenant-a");
    let binding = ContentDigest::of(b"project-a");
    p.tenant = Some(tenant.clone());
    let mut node = base_node("leaf");
    node.status = PlanNodeStatus::InProgress;
    let task = node.id.clone();
    p.nodes.push(node);
    let capture = |plan: &Plan, operation, path: &str| {
        TaskCapabilityRequirements::capture(&View {
            binding: &binding, tenant: &tenant, plan, meta: PlanMeta::default(), goal: None,
        }, &task, operation, &[path.to_owned()]).err()
    };
    assert_eq!(capture(&p, None, "src/leaf.rs"), Some(Reason::ClarifyOperation));
    for path in ["src/other.rs", "../src/leaf.rs", "src/*.rs"] {
        assert_eq!(capture(&p, Some(Operation::WriteFile), path), Some(Reason::ClarifyScope));
    }
    p.nodes[0].forbidden_scope = vec![PathOrSymbol::new("src")];
    assert_eq!(capture(&p, Some(Operation::EditFile), "src/leaf.rs"), Some(Reason::ClarifyScope));
    p.nodes[0].forbidden_scope.clear();
    p.nodes[0].write_scope = vec![PathOrSymbol::Symbol {
        path: "src/leaf.rs".into(), symbol: "part".into(),
    }];
    assert_eq!(capture(&p, Some(Operation::EditFile), "src/leaf.rs"), Some(Reason::ClarifyScope));
}

#[test]
fn pinned_goal_and_evidence_view_must_still_match() -> TestResult {
    let tenant = TenantId::from_str("tenant-a");
    let binding = ContentDigest::of(b"view-a");
    let mut p = base_plan();
    p.tenant = Some(tenant.clone());
    let mut g = Goal::draft(GoalId::new("goal"), "fixture".into(), Some(tenant.clone()));
    g.status = GoalStatus::Active;
    g.revision = 3;
    g.plan_id = Some(p.id.clone());
    g.plan_revision = Some(p.revision);
    p.goal_id = Some(g.id.as_str().to_owned());
    let mut node = base_node("leaf");
    node.status = PlanNodeStatus::InProgress;
    p.nodes.push(node);
    let view = View { binding: &binding, tenant: &tenant, plan: &p,
        meta: PlanMeta::default(), goal: Some(&g) };
    let task = TaskCapabilityRequirements::capture(&view, &TaskId::new("leaf"),
        Some(Operation::WriteFile), &["src/leaf.rs".to_owned()])
        .map_err(|e| TestError::Unexpected(format!("{e:?}")))?;
    let mut newer = g.clone();
    newer.revision += 1;
    assert_eq!(task.resolve(&View { goal: Some(&newer), ..view }).err(), Some(Reason::StaleGoal));
    let mut revised = p.clone();
    revised.nodes[0].objective = "changed".to_owned();
    assert_eq!(task.resolve(&View { plan: &revised, ..view }).err(), Some(Reason::StalePlan));
    let other = ContentDigest::of(b"view-b");
    assert_eq!(task.resolve(&View { binding: &other, ..view }).err(), Some(Reason::StalePlan));
    Ok(())
}

#[test]
fn real_roster_distinguishes_delegation_from_execution_and_authorization() -> TestResult {
    let roster = roster()?;
    let route = Route {
        root: SessionId::new(),
        leader: instance(&roster, "implementation-orchestrator")?,
        worker: instance(&roster, "rust-implementer")?,
        work: WorkId::new(), attempt: 2, job_attempt: 4, epoch: 7,
    };
    let leaders = offered(&route.leader.name, AgentRoleId::ChildOrchestrator);
    let workers = offered(&route.worker.name, AgentRoleId::Worker);
    let tenant = TenantId::from_str("tenant-a");
    let binding = ContentDigest::of(b"view-a");
    let mut p = base_plan();
    p.tenant = Some(tenant.clone());
    let mut node = base_node("leaf");
    node.status = PlanNodeStatus::InProgress;
    node.assignment = Some(Assignment {
        worker: route.worker.session.as_str().to_owned(),
        attempt: route.attempt, job: Some(route.work.as_str().to_owned()),
    });
    p.nodes.push(node);
    let view = View { binding: &binding, tenant: &tenant, plan: &p,
        meta: PlanMeta::default(), goal: None };
    let task = TaskCapabilityRequirements::capture(&view, &TaskId::new("leaf"),
        Some(Operation::WriteFile), &["src/leaf.rs".to_owned()])
        .map_err(|e| TestError::Unexpected(format!("{e:?}")))?;
    let mut current = Current {
        view, roster: &roster, route: &route, leaders: &leaders, workers: &workers,
        group: TargetGroup::Orchestrator, choice: Choice::Named("implementation-orchestrator"),
        now: Timestamp::from_second(10).map_err(ctx("time"))?,
    };
    let available = BTreeSet::from([Operation::WriteFile]);
    let none = BTreeSet::new();
    let permissions = PermissionSet::from_policy([Permission::WriteWorkspace]);
    let mut grant = GrantObservation {
        requirements: &task, audience: &route,
        expires: Timestamp::from_second(20).map_err(ctx("expiry"))?, revoked: false,
        delegable: &available, authorized: &available, permissions: &permissions, files: &task.files, network: None,
    };
    assert_eq!(eligible(&task, &current, None), Err(Reason::MissingGrant));
    let result = eligible(&task, &current, Some(&grant))
        .map_err(|e| TestError::Unexpected(format!("{e:?}")))?;
    let [ceiling] = result.as_slice() else { return Err(TestError::Missing("one ceiling")); };
    assert!(ceiling.delegable && ceiling.authorized && ceiling.worker_own);
    assert!(!ceiling.leader_own && !ceiling.effective && !ceiling.enforced);
    current.group = TargetGroup::Worker;
    assert_eq!(eligible(&task, &current, Some(&grant)), Err(Reason::WrongRole));
    current.group = TargetGroup::Orchestrator;
    current.choice = Choice::Continued(&route.worker);
    assert_eq!(eligible(&task, &current, Some(&grant)), Err(Reason::WrongAssignment));
    current.choice = Choice::Named("coding-orchestrator");
    assert_eq!(eligible(&task, &current, Some(&grant)), Err(Reason::WrongAssignment));
    current.choice = Choice::Continued(&route.leader);
    grant.revoked = true;
    assert_eq!(eligible(&task, &current, Some(&grant)), Err(Reason::Revoked));
    grant.revoked = false;
    grant.authorized = &none;
    assert_eq!(eligible(&task, &current, Some(&grant)), Err(Reason::NotAuthorized));
    grant.authorized = &available;
    grant.delegable = &none;
    assert_eq!(eligible(&task, &current, Some(&grant)), Err(Reason::NotDelegable));
    grant.delegable = &available;
    let mut stale = route.clone();
    stale.epoch += 1;
    grant.audience = &stale;
    assert_eq!(eligible(&task, &current, Some(&grant)), Err(Reason::WrongAudience));
    let mut recycled = route.clone();
    recycled.worker.turn = TurnId::new();
    grant.audience = &recycled;
    assert_eq!(eligible(&task, &current, Some(&grant)), Err(Reason::WrongAudience));
    let mut restarted = route.clone();
    restarted.job_attempt += 1;
    grant.audience = &restarted;
    assert_eq!(eligible(&task, &current, Some(&grant)), Err(Reason::WrongAudience));
    grant.audience = &route;
    let wider = FileWriteScope::workspace();
    grant.files = &wider;
    assert_eq!(eligible(&task, &current, Some(&grant)), Err(Reason::NotAuthorized));
    grant.files = &task.files;
    let denied = PermissionSet::empty();
    grant.permissions = &denied;
    assert_eq!(eligible(&task, &current, Some(&grant)), Err(Reason::NotAuthorized));
    grant.permissions = &permissions;
    let hidden = DelegationTargets::default();
    current.workers = &hidden;
    assert_eq!(eligible(&task, &current, Some(&grant)), Err(Reason::NotVisible));
    current.workers = &workers;
    current.now = grant.expires;
    assert_eq!(eligible(&task, &current, Some(&grant)), Err(Reason::Expired));
    current.choice = Choice::Assigned;
    let mut wrong = route.clone();
    wrong.attempt += 1;
    current.route = &wrong;
    assert_eq!(eligible(&task, &current, Some(&grant)), Err(Reason::WrongAttempt));
    let mut unknown = route.clone();
    unknown.worker.name = "unknown-host-risk".to_owned();
    current.route = &unknown;
    assert_eq!(eligible(&task, &current, Some(&grant)), Err(Reason::WrongAssignment));
    let mut changed = route.clone();
    changed.worker.snapshot = route.leader.snapshot.clone();
    current.route = &changed;
    assert_eq!(eligible(&task, &current, Some(&grant)), Err(Reason::WrongSnapshot));
    let mut unassigned = route.clone();
    unassigned.leader = instance(&roster, "coding-orchestrator")?;
    let coding = offered(&unassigned.leader.name, AgentRoleId::ChildOrchestrator);
    current.route = &unassigned;
    current.leaders = &coding;
    assert_eq!(eligible(&task, &current, Some(&grant)), Err(Reason::NotDeclared));
    Ok(())
}

use super::scoped::{Action, AssignedPair, Branch, PlanDemand, Preflight};
use harw_plan::{Criterion, VerificationStep};

fn pair(roster: &AgentRoster, worker: &str) -> TestResult<AssignedPair> {
    Ok(AssignedPair {
        leader: "coding-orchestrator".to_owned(),
        leader_snapshot: instance(roster, "coding-orchestrator")?.snapshot,
        worker: worker.to_owned(),
        worker_snapshot: instance(roster, worker)?.snapshot,
    })
}

fn ready(tenant: &TenantId) -> Plan {
    let mut plan = base_plan();
    plan.tenant = Some(tenant.clone());
    let mut node = base_node("unit");
    node.status = PlanNodeStatus::Ready;
    node.read_scope = vec![PathOrSymbol::new("src/unit.rs")];
    plan.nodes.push(node);
    plan
}

fn alternatives(
    plan: &Plan, branches: Option<&[Branch]>,
) -> Result<Vec<TaskCapabilityRequirements>, Reason> {
    let tenant = TenantId::from_str("tenant-a");
    let binding = ContentDigest::of(b"release");
    let view = View { binding: &binding, tenant: &tenant, plan,
        meta: PlanMeta::default(), goal: None };
    match TaskCapabilityRequirements::from_plan_task(&view, &TaskId::new("unit"), branches)? {
        PlanDemand::Alternatives(tasks) => Ok(tasks),
        PlanDemand::Collection(_) => Err(Reason::UnsupportedMinimum),
    }
}

#[test]
fn collection_remains_a_broker_contract_and_never_becomes_a_workspace_tool() -> TestResult {
    let tenant = TenantId::from_str("tenant-a");
    let mut plan = ready(&tenant);
    let node = &mut plan.nodes[0];
    node.kind = PlanNodeKind::Explore;
    node.write_scope.clear();
    node.acceptance_criteria.push(Criterion {
        description: "fixture".into(),
        verification: vec![VerificationStep::CollectSources {
            sources: vec!["src/unit.rs".into()],
        }],
    });
    let binding = ContentDigest::of(b"release");
    let view = View { binding: &binding, tenant: &tenant, plan: &plan,
        meta: PlanMeta::default(), goal: None };
    let demand = declaration::prepare(&view, &TaskId::new("unit"), None, None)
        .map_err(|e| TestError::Unexpected(format!("{e:?}")))?;
    let PlanDemand::Collection(contract) = demand else {
        return Err(TestError::Missing("collection contract"));
    };
    assert_eq!(contract.required_sources(), vec!["src/unit.rs".to_owned()]);
    plan.nodes[0].read_scope.clear();
    assert_eq!(alternatives(&plan, None).err(), Some(Reason::ClarifyScope));
    Ok(())
}

#[test]
fn ready_task_requires_all_tools_and_only_explicit_alternatives() -> TestResult {
    let roster = roster()?;
    let tenant = TenantId::from_str("tenant-a");
    let binding = ContentDigest::of(b"release");
    let plan = ready(&tenant);
    let mut branch = Branch {
        when: Some(PlanNodeKind::Coding),
        all: vec![Action::ReadFile("src/unit.rs".into()), Action::WriteFile("src/unit.rs".into())],
        assigned: pair(&roster, "explorer")?,
        request: ContentDigest::of(b"two-actions"),
    };
    let leaders = offered("coding-orchestrator", AgentRoleId::ChildOrchestrator);
    let workers = offered("explorer", AgentRoleId::Worker);
    let view = View { binding: &binding, tenant: &tenant, plan: &plan,
        meta: PlanMeta::default(), goal: None };
    use harw_extension_api::empty_extension_registry;
    use harw_registry_defaults::profile::SandboxPlacedToolProvider;
    use std::sync::Arc;
    let assignment = branch.assigned.clone();
    let mut registry = empty_extension_registry();
    // This fixture supplies explicit placement metadata. Never invoke a tool.
    registry.add_tool_provider(Arc::new(SandboxPlacedToolProvider::new(
        Arc::new(harw_tool_fs::FsToolProvider::default()),
    )));
    let offers = [scoped::WorkerOffer {
        pair: &assignment, visible: &workers, registry: &registry,
    }];
    let mut input = Preflight { view: &view, roster: &roster, leader_offers: &leaders,
        worker_offers: &offers, group: TargetGroup::Orchestrator, named_leader: None };
    let capture = |branches: &[Branch]| alternatives(&plan, Some(branches))
        .map_err(|e| TestError::Unexpected(format!("{e:?}")));
    assert_eq!(alternatives(&plan, None).err(), Some(Reason::ClarifyOperation));
    let mut blocked = plan.clone();
    blocked.nodes[0].dependencies.push(TaskId::new("missing"));
    assert_eq!(alternatives(&blocked, Some(&[branch.clone()])).err(), Some(Reason::StalePlan));
    let mut unsupported = plan.clone();
    unsupported.nodes[0].kind = PlanNodeKind::Research;
    assert_eq!(alternatives(&unsupported, Some(&[branch.clone()])).err(), Some(Reason::Unavailable));
    let unmet = capture(&[branch.clone()])?;
    assert_eq!(scoped::select(&input, &unmet).err(), Some(Reason::Unavailable));
    let rejected = branch.clone();
    branch.all.pop();
    branch.request = ContentDigest::of(b"read-only");
    let tasks = capture(&[rejected, branch.clone()])?;
    let selected = scoped::select(&input, &tasks)
        .map_err(|e| TestError::Unexpected(format!("{e:?}")))?;
    assert!(selected.task().selected_branch() == Some(&branch));
    let id = TaskId::new("unit");
    let call = OwnerCall { assigned: &assignment, request: &branch.request };
    let bytes = declaration::declare(&view, &id, &call, &[Need::ReadFile { read: 0 }])
        .map_err(|e| TestError::Unexpected(format!("{e:?}")))?;
    let restored_read = restored(&view, &id, &bytes, &call)
        .map_err(|e| TestError::Unexpected(format!("{e:?}")))?;
    let candidates = [restored_read];
    let declared = scoped::select(&input, &candidates)
        .map_err(|e| TestError::Unexpected(format!("{e:?}")))?;
    assert!(declared.task().declaration.is_some());
    assert!(declared.task().selected_branch() == Some(&branch));
    let write_request = ContentDigest::of(b"explicit-write");
    let write = OwnerCall { assigned: &assignment, request: &write_request };
    let bytes = declaration::declare(&view, &id, &write, &[Need::EditFile { write: 0 }])
        .map_err(|e| TestError::Unexpected(format!("{e:?}")))?;
    let denied = restored(&view, &id, &bytes, &write)
        .map_err(|e| TestError::Unexpected(format!("{e:?}")))?;
    assert_eq!(scoped::select(&input, &[denied]).err(), Some(Reason::Unavailable));
    let mut other = assignment.clone();
    other.leader = "other-leader".into();
    let empty = empty_extension_registry();
    for (pair, registry, reason) in [
        (&other, &registry, Reason::NotVisible),
        (&assignment, &empty, Reason::Unavailable),
    ] {
        let offers = [scoped::WorkerOffer { pair, visible: &workers, registry }];
        let wrong = Preflight { worker_offers: &offers, ..input };
        assert_eq!(scoped::select(&wrong, &tasks).err(), Some(reason));
    }
    let mut revised = plan.clone();
    revised.nodes[0].objective = "revision".into();
    let mut mixed = tasks.clone();
    mixed.extend(alternatives(&revised, Some(&[branch.clone()]))
        .map_err(|e| TestError::Unexpected(format!("{e:?}")))?);
    assert_eq!(scoped::select(&input, &mixed).err(), Some(Reason::StalePlan));
    input.named_leader = Some("implementation-orchestrator");
    assert_eq!(scoped::select(&input, &tasks).err(), Some(Reason::WrongAssignment));
    input.named_leader = None;
    branch.assigned.worker_snapshot = branch.assigned.leader_snapshot.clone();
    let stale = capture(&[branch.clone()])?;
    assert_eq!(scoped::select(&input, &stale).err(), Some(Reason::WrongSnapshot));
    branch.when = Some(PlanNodeKind::Research);
    assert_eq!(alternatives(&plan, Some(&[branch])).err(), Some(Reason::ClarifyOperation));
    Ok(())
}

#[test]
fn process_need_is_a_typed_step_and_never_inferred_from_text() -> TestResult {
    let roster = roster()?;
    let mut plan = ready(&TenantId::from_str("tenant-a"));
    plan.nodes[0].objective = "run a command".to_owned();
    let branch = Branch {
        when: None,
        all: vec![Action::VerifyCommand { criterion: 0, step: 0 }],
        assigned: pair(&roster, "executor")?,
        request: ContentDigest::of(b"command-receipt"),
    };
    let branches = [branch];
    assert_eq!(alternatives(&plan, Some(&branches)).err(), Some(Reason::ClarifyOperation));
    plan.nodes[0].acceptance_criteria.push(Criterion {
        description: "fixture".into(),
        verification: vec![VerificationStep::Command { cmd: "fixture-only".into(), expect_exit: 0 }],
    });
    let tasks = alternatives(&plan, Some(&branches))
        .map_err(|e| TestError::Unexpected(format!("{e:?}")))?;
    assert_eq!(tasks[0].required(), BTreeSet::from([Operation::ExecuteProcess]));
    assert_eq!(scoped::descriptor(Operation::ExecuteProcess).map(|row| row.1),
        Ok(Permission::ExecuteProcess));
    assert!(!tasks[0].required().contains(&Operation::WriteFile));
    Ok(())
}

#[test]
fn host_is_exact_and_never_a_dns_suffix_or_an_execution_grant() -> TestResult {
    let roster = roster()?;
    let plan = ready(&TenantId::from_str("tenant-a"));
    let mut branch = Branch {
        when: None, all: vec![Action::FetchHost("docs.example.org".into())],
        assigned: pair(&roster, "explorer")?,
        request: ContentDigest::of(b"fetch-fixture"),
    };
    let tasks = alternatives(&plan, Some(&[branch.clone()]))
        .map_err(|e| TestError::Unexpected(format!("{e:?}")))?;
    assert!(tasks[0].network().allows("docs.example.org"));
    assert!(!tasks[0].network().allows("other.docs.example.org"));
    assert!(!tasks[0].network().allows("example.org"));
    for invalid in ["", "127.0.0.1", "*.example.org", "docs.example.org:123", "localhost"] {
        branch.all = vec![Action::FetchHost(invalid.into())];
        assert_eq!(alternatives(&plan, Some(&[branch.clone()])).err(), Some(Reason::ClarifyScope));
    }
    branch.all = vec![Action::ReadFile("src/other.rs".into())];
    assert_eq!(alternatives(&plan, Some(&[branch])).err(), Some(Reason::ClarifyScope));
    Ok(())
}

#[test]
fn assigned_read_cannot_replay_another_request_or_job_attempt() -> TestResult {
    let roster = roster()?;
    let tenant = TenantId::from_str("tenant-a");
    let binding = ContentDigest::of(b"release");
    let route = Route {
        root: SessionId::new(), leader: instance(&roster, "coding-orchestrator")?,
        worker: instance(&roster, "explorer")?, work: WorkId::new(),
        attempt: 2, job_attempt: 4, epoch: 8,
    };
    let leaders = offered(&route.leader.name, AgentRoleId::ChildOrchestrator);
    let workers = offered(&route.worker.name, AgentRoleId::Worker);
    let mut plan = ready(&tenant);
    plan.nodes[0].status = PlanNodeStatus::InProgress;
    plan.nodes[0].assignment = Some(Assignment {
        worker: route.worker.session.as_str().to_owned(), attempt: route.attempt,
        job: Some(route.work.as_str().to_owned()),
    });
    let branch = Branch {
        when: None, all: vec![Action::ReadFile("src/unit.rs".into())],
        assigned: pair(&roster, "explorer")?, request: ContentDigest::of(b"first"),
    };
    let second = Branch { request: ContentDigest::of(b"second"), ..branch.clone() };
    let tasks = alternatives(&plan, Some(&[branch, second]))
        .map_err(|e| TestError::Unexpected(format!("{e:?}")))?;
    let [first, second] = tasks.as_slice() else { return Err(TestError::Missing("two calls")); };
    let current = Current {
        view: View { binding: &binding, tenant: &tenant, plan: &plan,
            meta: PlanMeta::default(), goal: None },
        roster: &roster, route: &route, leaders: &leaders, workers: &workers,
        group: TargetGroup::Orchestrator, choice: Choice::Continued(&route.leader),
        now: Timestamp::from_second(10).map_err(ctx("time"))?,
    };
    let operations = BTreeSet::from([Operation::ReadFile]);
    let permissions = PermissionSet::from_policy([Permission::ReadWorkspace]);
    let mut grant = GrantObservation {
        requirements: first, audience: &route,
        expires: Timestamp::from_second(11).map_err(ctx("expiry"))?, revoked: false,
        delegable: &operations, authorized: &operations, permissions: &permissions,
        files: &first.files, network: None,
    };
    assert_eq!(eligible(first, &current, None), Err(Reason::MissingGrant));
    let ceilings = eligible(first, &current, Some(&grant))
        .map_err(|e| TestError::Unexpected(format!("{e:?}")))?;
    let [read] = ceilings.as_slice() else { return Err(TestError::Missing("read")); };
    assert!(read.authorized && !read.effective && !read.enforced);
    assert_eq!(eligible(second, &current, Some(&grant)), Err(Reason::WrongAudience));
    let replay = Route { job_attempt: 3, ..route.clone() };
    grant.audience = &replay;
    assert_eq!(eligible(first, &current, Some(&grant)), Err(Reason::WrongAudience));
    grant.audience = &route;
    grant.revoked = true;
    assert_eq!(eligible(first, &current, Some(&grant)), Err(Reason::Revoked));
    grant.revoked = false;
    grant.expires = current.now;
    assert_eq!(eligible(first, &current, Some(&grant)), Err(Reason::Expired));
    Ok(())
}

#[test]
fn hosted_failure_count_is_not_the_one_based_claim_or_plan_attempt() {
    assert_eq!(scoped::live_attempt(0), Ok(1));
    assert_eq!(scoped::live_attempt(4), Ok(5));
    assert_eq!(scoped::live_attempt(u32::MAX), Err(Reason::WrongAttempt));
}

use super::declaration::{Need, OwnerCall, Stored};

fn restored(
    view: &View<'_>, task: &TaskId, bytes: &[u8], call: &OwnerCall<'_>,
) -> Result<TaskCapabilityRequirements, Reason> {
    // Synthetic owner record. Production must obtain the commitment
    // separately from its authenticated record.
    let expected = ContentDigest::of(bytes);
    let record = Stored { bytes, expected: &expected };
    match declaration::prepare(view, task, Some(record), Some(call))? {
        PlanDemand::Alternatives(mut tasks) if tasks.len() == 1 =>
            tasks.pop().ok_or(Reason::ClarifyOperation),
        _ => Err(Reason::ClarifyOperation),
    }
}

#[test]
fn explicit_owner_projects_only_selected_scope_entries_and_command_indices() -> TestResult {
    let roster = roster()?;
    let tenant = TenantId::from_str("tenant-a");
    let binding = ContentDigest::of(b"owner");
    let mut plan = ready(&tenant);
    let node = &mut plan.nodes[0];
    node.objective = "unrelated text".into();
    node.read_scope.push(PathOrSymbol::new("src/also.rs"));
    node.acceptance_criteria.push(Criterion {
        description: "criterion".into(),
        verification: vec![VerificationStep::Command { cmd: "fixture-command".into(), expect_exit: 0 }],
    });
    let view = View { binding: &binding, tenant: &tenant, plan: &plan,
        meta: PlanMeta::default(), goal: None };
    let task = TaskId::new("unit");
    let assignment = pair(&roster, "executor")?;
    let digest = ContentDigest::of(b"call-one");
    let call = OwnerCall { assigned: &assignment, request: &digest };
    let bytes = declaration::declare(&view, &task, &call, &[
        Need::ReadFile { read: 1 }, Need::VerifyCommand { criterion: 0, step: 0 },
    ]).map_err(|e| TestError::Unexpected(format!("{e:?}")))?;
    let stored = String::from_utf8_lossy(&bytes);
    assert!(!stored.contains("fixture-command") && !stored.contains("unrelated text"));
    let result = restored(&view, &task, &bytes, &call)
        .map_err(|e| TestError::Unexpected(format!("{e:?}")))?;
    let branch = result.selected_branch().ok_or(TestError::Missing("one branch"))?;
    assert!(branch.all == vec![Action::ReadFile("src/also.rs".into()),
        Action::VerifyCommand { criterion: 0, step: 0 }]);
    let empty = FileWriteScope::exact_files(Vec::<String>::new()).map_err(ctx("scope"))?;
    assert!(result.files == empty && result.declaration.is_some());
    assert_eq!(declaration::declare(&view, &task, &call, &[]).err(), Some(Reason::ClarifyOperation));
    assert_eq!(declaration::declare(&view, &task, &call, &[Need::EditFile { write: 2 }]).err(),
        Some(Reason::ClarifyScope));
    assert_eq!(declaration::declare(&view, &task, &call, &[
        Need::VerifyCommand { criterion: 0, step: 1 }]).err(), Some(Reason::ClarifyOperation));
    Ok(())
}

#[test]
fn legacy_missing_future_version_or_changed_record_never_implies_rights() -> TestResult {
    let roster = roster()?;
    let tenant = TenantId::from_str("tenant-a");
    let binding = ContentDigest::of(b"owner");
    let plan = ready(&tenant);
    let view = View { binding: &binding, tenant: &tenant, plan: &plan,
        meta: PlanMeta::default(), goal: None };
    let task = TaskId::new("unit");
    let assignment = pair(&roster, "explorer")?;
    let digest = ContentDigest::of(b"read");
    let call = OwnerCall { assigned: &assignment, request: &digest };
    assert_eq!(declaration::prepare(&view, &task, None, None).err(), Some(Reason::MissingDeclaration));
    let bytes = declaration::declare(&view, &task, &call, &[Need::ReadFile { read: 0 }])
        .map_err(|e| TestError::Unexpected(format!("{e:?}")))?;
    let wrong = Stored { bytes: &bytes, expected: &digest };
    assert_eq!(declaration::prepare(&view, &task, Some(wrong), Some(&call)).err(),
        Some(Reason::InvalidDeclaration));
    let expected = ContentDigest::of(&bytes);
    let sealed = Stored { bytes: &bytes, expected: &expected };
    assert_eq!(declaration::prepare(&view, &task, Some(sealed), None).err(),
        Some(Reason::WrongAssignment));
    let text = String::from_utf8_lossy(&bytes);
    for bad in [
        text.replace("\"version\":1", "\"version\":2"),
        text.replace("\"version\":1", "\"version\":1,\"grant\":true"),
        text.replace("\"read_file\"", "\"unknown\""),
        "{}".to_owned(),
    ] {
        assert_eq!(restored(&view, &task, bad.as_bytes(), &call).err(),
            Some(Reason::InvalidDeclaration));
    }
    Ok(())
}

#[test]
fn owner_record_binds_goal_task_branch_pair_and_snapshot() -> TestResult {
    let roster = roster()?;
    let tenant = TenantId::from_str("tenant-a");
    let binding = ContentDigest::of(b"owner");
    let mut plan = ready(&tenant);
    let mut other = base_node("other");
    other.status = PlanNodeStatus::Ready;
    plan.nodes.push(other);
    let mut goal = Goal::draft(GoalId::new("goal"), "fixture".into(), Some(tenant.clone()));
    goal.status = GoalStatus::Active;
    goal.revision = 2;
    goal.plan_id = Some(plan.id.clone());
    goal.plan_revision = Some(plan.revision);
    plan.goal_id = Some(goal.id.as_str().to_owned());
    let view = View { binding: &binding, tenant: &tenant, plan: &plan,
        meta: PlanMeta::default(), goal: Some(&goal) };
    let task = TaskId::new("unit");
    let assignment = pair(&roster, "explorer")?;
    let digest = ContentDigest::of(b"read");
    let call = OwnerCall { assigned: &assignment, request: &digest };
    let bytes = declaration::declare(&view, &task, &call, &[Need::ReadFile { read: 0 }])
        .map_err(|e| TestError::Unexpected(format!("{e:?}")))?;
    let mut newer = goal.clone();
    newer.revision += 1;
    assert_eq!(restored(&View { goal: Some(&newer), ..view }, &task, &bytes, &call).err(),
        Some(Reason::StalePlan));
    newer.revision = goal.revision;
    newer.statement = "changed".into();
    assert_eq!(restored(&View { goal: Some(&newer), ..view }, &task, &bytes, &call).err(),
        Some(Reason::StalePlan));
    assert_eq!(restored(&view, &TaskId::new("other"), &bytes, &call).err(), Some(Reason::StalePlan));
    let mut changed = plan.clone();
    changed.nodes[0].read_scope = vec![PathOrSymbol::new("src/replaced.rs")];
    assert_eq!(restored(&View { plan: &changed, ..view }, &task, &bytes, &call).err(),
        Some(Reason::StalePlan));
    let other = ContentDigest::of(b"other-call");
    assert_eq!(restored(&view, &task, &bytes, &OwnerCall { request: &other, ..call }).err(),
        Some(Reason::WrongAudience));
    let mut wrong = assignment.clone();
    wrong.worker_snapshot = assignment.leader_snapshot.clone();
    assert_eq!(restored(&view, &task, &bytes, &OwnerCall { assigned: &wrong, ..call }).err(),
        Some(Reason::WrongSnapshot));
    wrong.worker = "executor".into();
    assert_eq!(restored(&view, &task, &bytes, &OwnerCall { assigned: &wrong, ..call }).err(),
        Some(Reason::WrongAssignment));
    Ok(())
}

#[test]
fn controller_must_confirm_the_current_executor_even_on_reuse() -> TestResult {
    let roster = roster()?;
    let route = Route {
        root: SessionId::new(), leader: instance(&roster, "coding-orchestrator")?,
        worker: instance(&roster, "explorer")?, work: WorkId::new(),
        attempt: 0, job_attempt: 2, epoch: 6,
    };
    assert_eq!(declaration::check_executor(&route, None), Err(Reason::MissingExecutor));
    assert_eq!(declaration::check_executor(&route, Some(&route.leader)), Err(Reason::WrongAssignment));
    let stale = Instance { handoff: harw_types::ToolCallId::new(), ..route.worker.clone() };
    assert_eq!(declaration::check_executor(&route, Some(&stale)), Err(Reason::WrongAssignment));
    assert_eq!(declaration::check_executor(&route, Some(&route.worker)), Ok(()));
    Ok(())
}
