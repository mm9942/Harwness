//! Synthetic records only. No real grant, job submission or worker.
use super::*;
use crate::{Binding, Draft, ExecutionBounds, bind, check};
use harw_job_core::{
    Budget, CancellationCause, EnforcementState, Job, JobScope, JobState,
    Lease, LifecycleState, RetryPolicy, RunnerId,
};
use harw_python_core::{
    AdapterIdentity, GraphBounds, NetworkScope, PyPlan, ResolvedEnv, ResourceBounds,
    TargetState, col, sum,
};
use harw_types::{SessionId, TenantId, ToolCallId, TurnId, WorkspaceId};
use std::num::{NonZeroU32, NonZeroU64};

fn review(replace: bool) -> Review {
    let limits = ExecutionBounds {
        graph: GraphBounds::STANDARD,
        resources: ResourceBounds {
            wall_time_ms: NonZeroU64::MIN, cpu_time_ms: NonZeroU64::MIN,
            memory_bytes: NonZeroU64::MIN, output_bytes: NonZeroU64::MIN,
            max_processes: NonZeroU32::MIN, max_parallel_steps: NonZeroU32::MIN,
        },
    };
    let env = ResolvedEnv {
        revision: "csv@rev3".parse().unwrap(), manifest: ContentDigest::of(b"manifest"),
    };
    let mut draft = PyPlan::builder(env.revision.clone(), limits.resources)
        .dataset("input.csv".parse().unwrap())
        .filter(col("status").eq("paid"))
        .group_by(["customer"])
        .aggregate(sum("amount"))
        .export_csv("result.csv".parse().unwrap()).build().unwrap();
    draft.outputs[0].replace_existing = replace;
    let checked = check(Draft::Typed(draft), &limits, &env).unwrap();
    let adapters = checked.contracts().keys().map(|id| (id.clone(), AdapterIdentity {
        id: "csv@1".parse().unwrap(), digest: ContentDigest::of(b"adapter"),
    })).collect();
    let bindings = ResolvedBindings {
        env: env.clone(), worker: ContentDigest::of(b"worker"), adapters,
        files: BTreeMap::from([("input.csv".parse().unwrap(), ResolvedFile {
            digest: ContentDigest::of(b"abc"), size_bytes: 3,
        })]),
        outputs: BTreeMap::from([("result.csv".parse().unwrap(), TargetState::Absent)]),
        network: NetworkScope::Denied,
    };
    let reviewer = harw_types::Principal::trusted_ingress(
        harw_types::PrincipalKind::Human, "local-tui", harw_types::IngressSurface::Tui,
        harw_types::PermissionTier::Operator,
    );
    Review {
        stop: Some(harw_types::cancel::CancelToken::new()),
        binding: Binding {
            actor: reviewer.child_of("python-planner"), reviewer, agent_snapshot: "agent-a".into(),
            approval_root: "/approvals".into(),
            write_scope: harw_authority::FileWriteScope::exact_files(["result.csv"]).unwrap(),
            scope: JobScope::new(TenantId::from_str("tenant-a"), WorkspaceId::from_str("ws-a"),
                ApprovalActor::Operator { id: "local-tui".into() }),
            session: SessionId::from_str("session-a"), turn: TurnId::from_str("turn-a"),
            call: ToolCallId::from_str("call-a"), store_root: "/store".into(),
            workspace_root: "/workspace".into(), projection: ContentDigest::of(b"view"),
            environment: env.clone(), limits,
        },
        plan: bind(checked, &env, bindings).unwrap(),
    }
}

fn refs() -> References {
    References {
        request: ItemId::try_from_str("review-a").unwrap(),
        reviewer: ApprovalActor::Operator { id: "local-tui".into() },
        decision: ContentDigest::of(b"decision"), process: ContentDigest::of(b"mandate"),
    }
}

fn payload() -> Payload {
    Payload::pack(review(false), WorkId::from_str("job-a"), refs()).unwrap()
}

#[test]
fn checked_dag_lowers_to_typed_steps_and_refuses_replace() {
    let program = program::lower(&review(false).plan).unwrap();
    assert!(matches!(program.steps.as_slice(), [
        (_, Operation::LoadCsv { .. }), (_, Operation::Filter { .. }),
        (_, Operation::GroupSum { .. }), (_, Operation::ExportCsv { .. }),
    ]));
    assert!(matches!(program::lower(&review(true).plan), Err(Reject::Unsupported)));
}

#[test]
fn reference_commits_review_context_and_contains_no_executable_input() {
    let p = payload();
    let spec = p.spec();
    assert_eq!(spec.commitment(), p.commitment());
    let wire = serde_json::to_value(spec).unwrap();
    assert_eq!(wire.as_object().unwrap().len(), 2);
    assert!(wire.get("commitment").is_some() && wire.get("resources").is_some());
    assert_eq!(p.budget(), Budget { max_tokens: Some(0), max_tool_calls: Some(0),
        max_wall: Some(SignedDuration::from_millis(1)) });
    assert!(spec.resources().require_rlimits);
    let repack = |r, pins| Payload::pack(r, p.job.clone(), pins).unwrap().commitment;
    assert_eq!(p.commitment, repack(review(false), refs()));
    let mut changed = review(false);
    changed.binding.projection = ContentDigest::of(b"revised");
    assert_ne!(p.commitment, repack(changed, refs()));
    let mut changed = review(false);
    changed.binding.actor = changed.binding.reviewer.child_of("other");
    assert_ne!(p.commitment, repack(changed, refs()));
    let mut changed = review(false);
    changed.binding.agent_snapshot = "revised".into();
    assert_ne!(p.commitment, repack(changed, refs()));
    let mut changed = review(false);
    changed.binding.turn = TurnId::new();
    assert_ne!(p.commitment, repack(changed, refs()));
    let mut other = refs();
    other.process = ContentDigest::of(b"another mandate");
    assert_ne!(p.commitment, repack(review(false), other));
    let mut other = refs();
    other.decision = ContentDigest::of(b"another decision");
    assert_ne!(p.commitment, repack(review(false), other));
}

#[test]
fn preview_rejects_new_image_environment_input_or_output() {
    let r = review(false);
    let current = r.plan.bindings();
    let mut changed = current.clone();
    changed.env.manifest = ContentDigest::of(b"replaced");
    assert!(r.compare_bindings(&changed).is_err());
    changed = current.clone();
    changed.worker = ContentDigest::of(b"replaced");
    assert!(r.compare_bindings(&changed).is_err());
    changed = current.clone();
    changed.files.values_mut().next().unwrap().digest = ContentDigest::of(b"replaced");
    assert!(r.compare_bindings(&changed).is_err());
    changed = current.clone();
    changed.outputs.clear();
    assert!(r.compare_bindings(&changed).is_err());
}

#[test]
fn registration_binds_reviewer_workspace_retry_and_cancellation() {
    let p = payload();
    let now = Timestamp::UNIX_EPOCH;
    let mut job = Job::new(p.job.clone(), JobKind::Custom(JobKind::PYTHON_REVIEWED.into()), p.budget(),
        RetryPolicy::try_new(1, SignedDuration::ZERO, 1.0, SignedDuration::ZERO).unwrap(), now);
    job.state = JobState::Ready;
    let mut row = StoredJob {
        job, scope: p.review.binding.scope.clone(), input: serde_json::to_value(p.spec()).unwrap(),
        submitted_at: now, not_before: now, lease_epoch: 0, lease: None,
        completion: None, cancellation: None, revision: 0, trace: None,
    };
    let mut config = CoordinatorConfig::new(RunnerId::new("runner").unwrap(),
        p.review.binding.workspace_root.clone());
    config.scope = row.scope.clone();
    config.retry = row.job.retry.clone();
    let human = &p.review.binding.reviewer;
    assert!(p.admits_registration(human, &row, &config));
    assert!(!p.admits_registration(&p.review.binding.actor, &row, &config));
    let mut other = config.clone();
    other.workspace_root = "/other".into();
    assert!(!p.admits_registration(human, &row, &other));
    other = config.clone();
    other.retry.max_attempts = 2;
    assert!(!p.admits_registration(human, &row, &other));
    row.input["program"] = serde_json::json!("untrusted");
    assert!(!p.admits_registration(human, &row, &config));
    row.input = serde_json::to_value(p.spec()).unwrap();
    p.review.stop.as_ref().unwrap().cancel(harw_types::cancel::CancelReason::User);
    assert!(!p.admits_registration(human, &row, &config));
}

#[test]
fn live_attempt_requires_the_exact_lease_and_durable_envelope() {
    let p = payload();
    let now = Timestamp::UNIX_EPOCH;
    let lease = Lease::acquire_fenced(p.job.clone(), "runner", now,
        SignedDuration::from_secs(5), 1, "synthetic").unwrap();
    let proof = lease.token().endpoint_commitment();
    let mut job = Job::new(p.job.clone(), JobKind::Custom(JobKind::PYTHON_REVIEWED.into()), p.budget(),
        RetryPolicy::try_new(1, SignedDuration::ZERO, 1.0, SignedDuration::ZERO).unwrap(), now);
    job.state = JobState::Running;
    let ctx = AttemptContext {
        job_id: p.job.clone(), attempt_id: attempt_id_for(&p.job, 1).unwrap(),
        runner_id: RunnerId::new("runner").unwrap(), lease_epoch: 1,
        workspace_root: "/workspace".into(), output_files: None, stdio_handoff: None,
    };
    let mut stored = StoredJob {
        job, scope: p.review.binding.scope.clone(), input: serde_json::to_value(p.spec()).unwrap(),
        submitted_at: now, not_before: now, lease_epoch: 1, lease: Some(lease.clone()),
        completion: None, cancellation: None, revision: 1, trace: None,
    };
    assert_eq!(verify_attempt(&p, &ctx, &stored, proof, now), Ok(()));
    let wall_end = now.checked_add(SignedDuration::from_millis(1)).unwrap();
    assert!(wall_end < lease.expires_at);
    assert!(verify_attempt(&p, &ctx, &stored, proof, wall_end).is_err());
    assert!(verify_attempt(&p, &ctx, &stored, proof, lease.expires_at).is_err());
    assert!(verify_attempt(&p, &ctx, &stored, ContentDigest::of(b"other"), now).is_err());
    stored.job.budget = Budget::unbounded();
    assert!(verify_attempt(&p, &ctx, &stored, proof, now).is_err());
    stored.job.budget = p.budget();
    stored.job.kind = JobKind::Custom("process".into());
    assert!(verify_attempt(&p, &ctx, &stored, proof, now).is_err());
    stored.job.kind = JobKind::Custom(JobKind::PYTHON_REVIEWED.into());
    stored.input["program"] = serde_json::json!("changed");
    assert!(verify_attempt(&p, &ctx, &stored, proof, now).is_err());
}

#[test]
fn terminal_state_without_clean_exit_and_enforcement_is_insufficient() {
    let p = payload();
    let attempt = attempt_id_for(&p.job, 1).unwrap();
    let mut result = JobResult {
        job_id: p.job.clone(), attempt_id: attempt.clone(), state: LifecycleState::Succeeded,
        exit: Some(ExitOutcome::Exited(0)), cancellation: None, reason: None,
        sandbox: Some(SandboxReport::uniform(EnforcementState::Enforced)), recovered: false,
        stdout: vec![], stderr: vec![], stdout_omitted: 0, stderr_omitted: 0,
        output_truncated: false, output_capture: Default::default(),
    };
    let check = |result: &JobResult| successful(&p.job, &attempt, result);
    assert_eq!(check(&result), Ok(()));
    result.cancellation = Some(CancellationCause::LeaseLost);
    assert_eq!(check(&result), Err(Reject::Cancelled));
    result.cancellation = None;
    result.exit = Some(ExitOutcome::Unknown);
    assert_eq!(check(&result), Err(Reject::Exit));
    result.exit = Some(ExitOutcome::Exited(0));
    result.sandbox = None;
    assert_eq!(check(&result), Err(Reject::Exit));
}

#[test]
fn stage_cannot_escape_the_exact_attempt_target_or_byte_ceiling() {
    let p = payload();
    let attempt = attempt_id_for(&p.job, 1).unwrap();
    let mut stage = Stage {
        job: p.job.clone(), attempt: attempt.clone(), commitment: p.commitment,
        plan: p.review.digest(), files: BTreeMap::from([("result.csv".parse().unwrap(),
            ResolvedFile { digest: ContentDigest::of(b"x"), size_bytes: 1 })]),
    };
    assert_eq!(check_stage(&p, &attempt, &stage), Ok(()));
    assert!(check_stage(&p, &attempt_id_for(&p.job, 2).unwrap(), &stage).is_err());
    stage.files.values_mut().next().unwrap().size_bytes = 2;
    assert!(check_stage(&p, &attempt, &stage).is_err());
    stage.files.clear();
    assert!(check_stage(&p, &attempt, &stage).is_err());
}

#[test]
fn data_only_dispatch_checks_bytes_and_cancellation_before_entering_adapter() {
    use harw_python_core::{ColumnName, Expr};

    struct Synthetic(u8);
    impl CsvAdapter for Synthetic {
        type Dataset = u8;
        fn load_csv(&mut self, _: &[u8]) -> Result<u8, Reject> {
            self.0 += 1;
            Ok(1)
        }
        fn filter(&mut self, data: &u8, _: &Expr) -> Result<u8, Reject> { Ok(*data + 1) }
        fn group_sum(&mut self, data: &u8, _: &[ColumnName], _: &ColumnName)
            -> Result<u8, Reject> { Ok(*data + 1) }
        fn export_csv(&mut self, data: &u8, _: u64) -> Result<Vec<u8>, Reject> { Ok(vec![*data]) }
    }
    let plan = || program::lower(&review(false).plan).unwrap();
    let mut adapter = Synthetic(0);
    let mut inputs = BTreeMap::from([("input.csv".parse().unwrap(), b"bad".to_vec())]);
    assert_eq!(plan().dispatch(&mut adapter, &inputs, || false), Err(Reject::Mismatch));
    *inputs.values_mut().next().unwrap() = b"abc".to_vec();
    assert_eq!(plan().dispatch(&mut adapter, &inputs, || true), Err(Reject::Cancelled));
    assert_eq!(adapter.0, 0);
    let out = plan().dispatch(&mut adapter, &inputs, || false).unwrap();
    assert_eq!(out, BTreeMap::from([("result.csv".parse().unwrap(), vec![3_u8])]));
    assert_eq!(adapter.0, 1);
}

#[test]
fn hosted_once_binds_actual_wire_actor_turn_agent_job_and_mandate() {
    use harw_session_store::approval::HostedApprovalResponse;
    crate::tests::with_review(|host, review, record, current| {
        let job = WorkId::new();
        let process = ContentDigest::of(b"isolated mandate");
        let request = review_request(&review, &host, &current, &job, &record, process).unwrap();
        assert_eq!(request.kind.turn_id(), host.context.turn_id());
        assert_eq!(request.work_id.as_str(), host.call.as_str());
        let payload = serde_json::to_value(request).unwrap();
        host.approvals.mark_hosted_turn(&record.session, &record.request).unwrap();
        host.approvals.bind_pending_payload(&record.session, &record.request, &payload).unwrap();
        assert!(decision(&review, &host, &current, &job, &record, process).is_err());
        host.approvals.resolve_hosted_human(&record.session, &record.request,
            ReviewDecision::ApprovedOnce, None,
            HostedApprovalResponse { actor: &record.actor, payload: &payload },
            &SystemClock, host.reviewer, host.job.tenant()).unwrap();
        assert!(decision(&review, &host, &current, &WorkId::new(), &record, process).is_err());
        assert!(decision(&review, &host, &current, &job, &record, ContentDigest::of(b"other")).is_err());
        let accepted = Payload::reviewed(review, &host, &current, job, process, &record).unwrap();
        assert_eq!(accepted.verify_live(&host, &current), Ok(()));
        let other = host.reviewer.child_of("other");
        assert!(accepted.verify_live(&Host { actor: &other, ..host }, &current).is_err());
        assert!(accepted.verify_live(&Host { agent_snapshot: "changed", ..host }, &current).is_err());
        assert!(accepted.verify_live(&Host { agent_snapshot: "", ..host }, &current).is_err());
        assert!(accepted.verify_live(&Host { reviewer: &other, ..host }, &current).is_err());
        let call = ToolCallId::new();
        assert!(accepted.verify_live(&Host { call: &call, ..host }, &current).is_err());
        let switched = harw_tools::ToolExecutionContext::new(
            record.session.clone(), TurnId::new(), host.context.sandbox().clone(),
        ).with_cancel(harw_types::cancel::CancelToken::new());
        assert!(accepted.verify_live(&Host { context: &switched, ..host }, &current).is_err());
    });
}

#[test]
fn another_wire_operation_and_unwitnessed_yes_never_admit_python() {
    use harw_session_store::approval::HostedApprovalResponse;
    for other_operation in [false, true] {
        crate::tests::with_review(|host, review, record, current| {
            let job = WorkId::new();
            let process = ContentDigest::of(b"isolated mandate");
            let mut request = review_request(&review, &host, &current, &job, &record, process).unwrap();
            if other_operation {
                let ApprovalKind::DynamicTool { tool_name, .. } = &mut request.kind else {
                    unreachable!("review_request always uses a dynamic tool")
                };
                *tool_name = "py3.plan".into();
            }
            let payload = serde_json::to_value(request).unwrap();
            host.approvals.mark_hosted_turn(&record.session, &record.request).unwrap();
            host.approvals.bind_pending_payload(&record.session, &record.request, &payload).unwrap();
            let approval = HostedApprovalResponse { actor: &record.actor, payload: &payload };
            if other_operation {
                host.approvals.resolve_hosted_human(&record.session, &record.request,
                    ReviewDecision::ApprovedOnce, None, approval, &SystemClock,
                    host.reviewer, host.job.tenant()).unwrap();
            } else {
                host.approvals.resolve_hosted_response(&record.session, &record.request,
                    ReviewDecision::ApprovedOnce, None, approval, &SystemClock).unwrap();
            }
            assert!(matches!(Payload::reviewed(review, &host, &current, job, process, &record),
                Err(Reject::Review)));
        });
    }
}
