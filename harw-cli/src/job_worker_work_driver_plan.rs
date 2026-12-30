//! Plan-only work uses the admitted graph and the parent job's durable state.

use super::*;
use harw_ops::work_driver::work_driver_plan_only_ready_nodes;
use harw_plan::PathOrSymbol;
use harw_plan_bridge::WorkScope;

fn admitted_plan(input: &WorkDriverPlanJobInput, ports: &DrivePorts<'_>) -> Result<Plan, String> {
    let plan = ports
        .goals
        .plan(Some(&input.target.plan_id))?
        .ok_or("work-driver: admitted plan unavailable")?;
    input.validate_snapshot(&plan)?;
    ports.goals.require_plan_unbound(&plan)?;
    let ids: BTreeSet<_> = plan.nodes.iter().map(|node| &node.id).collect();
    if ids.len() != plan.nodes.len() {
        return Err("work-driver: admitted plan has duplicate node IDs".into());
    }
    Ok(plan)
}

fn covers_path(scope: &PathOrSymbol, target: &str) -> bool {
    let path = match scope {
        PathOrSymbol::Path(path) | PathOrSymbol::Symbol { path, .. } => path,
    };
    target == path.as_str()
        || target
            .strip_prefix(path.as_str())
            .is_some_and(|tail| tail.starts_with('/'))
}

fn node_scope(plan: &Plan, node: &PlanNode) -> Result<WorkScope, String> {
    for denied in &node.forbidden_scope {
        harw_plan_bridge::source_collection::validate_source_path(denied.as_str())
            .map_err(|_| "the candidate broker cannot enforce this forbidden scope".to_owned())?;
    }
    let mut owned_paths = BTreeSet::new();
    for scope in &node.write_scope {
        let PathOrSymbol::Path(path) = scope else {
            return Err("symbol writes cannot be represented by the candidate broker".into());
        };
        harw_plan_bridge::source_collection::validate_source_path(path)?;
        if node
            .forbidden_scope
            .iter()
            .any(|entry| covers_path(entry, path))
        {
            return Err("a candidate path overlaps a forbidden plan scope".into());
        }
        if !node.read_scope.is_empty()
            && !node
                .read_scope
                .iter()
                .any(|entry| matches!(entry, PathOrSymbol::Path(_)) && covers_path(entry, path))
        {
            return Err("a candidate path is outside the plan node's declared read scope".into());
        }
        owned_paths.insert(path.clone());
    }
    if owned_paths.is_empty() {
        return Err("a plan writer requires an explicit candidate path".into());
    }
    let owned_paths: Vec<_> = owned_paths.into_iter().collect();
    harw_authority::FileWriteScope::exact_files(owned_paths.iter().cloned())
        .map_err(|error| error.to_string())?;
    Ok(WorkScope {
        id: format!("plan:{}:{}", plan.revision, node.id),
        summary: node.objective.clone(),
        owned_paths,
        criteria: (0..node.acceptance_criteria.len()).collect(),
    })
}

fn task_text(plan: &Plan, node: &PlanNode) -> String {
    let mut text = format!(
        "## Admitted plan\n{}\n\n## Plan node {}\n{}",
        plan.goal_statement, node.id, node.objective
    );
    for (index, criterion) in node.acceptance_criteria.iter().enumerate() {
        text.push_str(&format!("\n[{index}] {}", criterion.description));
    }
    text
}

fn complete(node: &PlanNode, verified: &BTreeSet<TaskId>) -> bool {
    verified.contains(&node.id)
}

fn worker_issue(worker: &WorkerState) -> Option<&str> {
    match &worker.last_result.as_ref()?.outcome {
        WorkerOutcome::Blocked { reason } | WorkerOutcome::Failed { reason } => Some(reason),
        _ => None,
    }
}

fn check_limits(
    spec: &WorkDriverSpec,
    state: &WorkDriverState,
    memory: &RunMemory,
    now: Timestamp,
) -> Option<RoundEnd> {
    let limits = limits_from_spec(spec);
    let elapsed = offset_from_timestamp(now) - offset_from_timestamp(memory.started_at);
    let reason = if state.iteration >= limits.max_iterations {
        GiveUpReason::IterationLimit
    } else if state.usage.tokens_used >= limits.token_budget {
        GiveUpReason::TokenBudget
    } else if elapsed >= limits.wall_budget {
        GiveUpReason::WallBudget
    } else if state.usage.iterations_without_progress >= limits.stall_iterations {
        GiveUpReason::Stalled
    } else {
        return None;
    };
    if matches!(reason, GiveUpReason::TokenBudget | GiveUpReason::WallBudget) {
        return Some(RoundEnd::Finish(needs_input(&format!(
            "Approved {} exhausted. A new admission is required.", give_up_label(reason)
        ))));
    }
    Some(RoundEnd::Finish(JobOutcome::Failed {
        reason: format!("work-driver plan run gave up ({})", give_up_label(reason)),
    }))
}

fn verification_steps_for_node(
    spec: &WorkDriverSpec,
    node: &PlanNode,
) -> Result<Vec<VerificationStep>, String> {
    if node.acceptance_criteria.is_empty() {
        return Err(format!("Plan node '{}' has no acceptance criteria.", node.id));
    }
    let mut steps = steps_from_commands(&spec.verify);
    for criterion in &node.acceptance_criteria {
        if criterion.verification.is_empty()
            || criterion.verification.iter().any(|check| {
                !matches!(
                    check,
                    VerificationStep::Command { .. } | VerificationStep::Artifact { .. }
                )
            })
        {
            return Err(format!(
                "Plan node '{}' needs review of criterion '{}'.",
                node.id, criterion.description
            ));
        }
        steps.extend(criterion.verification.iter().cloned());
    }
    if steps.is_empty() {
        return Err(format!(
            "Plan node '{}' has no central verification steps.",
            node.id
        ));
    }
    Ok(steps)
}

fn exact_step_receipts(steps: &[VerificationStep], receipts: &[EvidenceRef]) -> bool {
    !steps.is_empty() && steps.len() == receipts.len()
        && harw_plan::goal::coherent_command_expectations(steps)
        && steps.iter().zip(receipts).all(|(step, receipt)| {
            if receipt.actor != DRIVER_ACTOR || receipt.digest.is_none() {
                return false;
            }
            match step {
                VerificationStep::Command { cmd, expect_exit } => {
                    matches!(receipt.kind, harw_plan::EvidenceKind::CargoTest
                        | harw_plan::EvidenceKind::Clippy | harw_plan::EvidenceKind::VerifiedCommand)
                        && receipt.locator == harw_plan::goal::command_receipt_locator(cmd, *expect_exit)
                }
                VerificationStep::Artifact { path } => receipt.kind == harw_plan::EvidenceKind::Diff
                    && receipt.locator == *path && !path.trim().is_empty(),
                _ => false,
            }
        })
}

async fn verify_node(
    input: &WorkDriverPlanJobInput,
    node: &PlanNode,
    state: &mut WorkDriverState,
    ports: &DrivePorts<'_>,
) -> RoundEnd {
    let steps = match verification_steps_for_node(&input.spec, node) {
        Ok(steps) => steps,
        Err(reason) => return RoundEnd::Finish(needs_input(&reason)),
    };
    let report = ports.verifier.verify_obligations(&steps, Some(&node.id), state.iteration).await;
    if let Err(reason) = admitted_plan(input, ports) {
        return RoundEnd::Finish(needs_input(&reason));
    }
    match report.verdict {
        VerifyVerdict::Passed if exact_step_receipts(&steps, &report.evidence) => {
            if let Some(progress) = state.plan_progress.as_mut() {
                progress.verified_nodes.insert(node.id.clone());
            }
            state.verification = VerificationState::Passed;
            state.last_rationale = vec![format!(
                "Central verification passed for plan node '{}'",
                node.id
            )];
            state.usage.iterations_without_progress = 0;
            state.iteration = state.iteration.saturating_add(1);
            RoundEnd::Next
        }
        VerifyVerdict::Busy => {
            ports.pacer.pause(VERIFY_BUSY_RETRY).await;
            RoundEnd::Repeat
        }
        _ => RoundEnd::Finish(needs_input(&format!(
            "Central verification for plan node '{}' is unconfirmed: {} {}",
            node.id,
            report.failing.join("; "),
            report.unverifiable.join("; "),
        ))),
    }
}

pub(super) async fn drive_round(
    input: &WorkDriverPlanJobInput,
    state: &mut WorkDriverState,
    memory: &mut RunMemory,
    ports: &DrivePorts<'_>,
    now: Timestamp,
) -> RoundEnd {
    let plan = match admitted_plan(input, ports) {
        Ok(plan) => plan,
        Err(reason) => return RoundEnd::Finish(needs_input(&reason)),
    };
    let Some(progress) = state.plan_progress.as_ref() else {
        return RoundEnd::Finish(JobOutcome::Failed {
            reason: "work-driver plan progress unavailable".into(),
        });
    };
    let active: Vec<_> = plan
        .nodes
        .iter()
        .filter(|node| node.status != PlanNodeStatus::Superseded)
        .collect();
    // Historical node status alone does not prove a dependency. Revalidate
    // against this claim before scheduling work or proposing completion.
    if let Some(node) = active.iter().find(|node| {
        node.status == PlanNodeStatus::Completed && !complete(node, &progress.verified_nodes)
    }) {
        if let Some(end) = check_limits(&input.spec, state, memory, now) {
            return end;
        }
        return verify_node(input, node, state, ports).await;
    }
    if !active.is_empty()
        && active
            .iter()
            .all(|node| complete(node, &progress.verified_nodes))
    {
        // A later wave can invalidate earlier nodes. Verify one ordered
        // complete set at acceptance, under the same live revision fence.
        let mut final_steps = Vec::new();
        let mut distinct = BTreeSet::new();
        for node in &active {
            match verification_steps_for_node(&input.spec, node) {
                Ok(steps) => {
                    for step in steps {
                        let key = match &step {
                            VerificationStep::Command { cmd, expect_exit } => (cmd.clone(), Some(*expect_exit)),
                            VerificationStep::Artifact { path } => (path.clone(), None),
                            _ => return RoundEnd::Finish(needs_input("Unsupported acceptance check.")),
                        };
                        if distinct.insert(key) {
                            final_steps.push(step);
                        }
                    }
                }
                Err(reason) => return RoundEnd::Finish(needs_input(&reason)),
            }
        }
        let final_report = ports.verifier.verify_obligations(&final_steps, None, state.iteration).await;
        if final_report.verdict != VerifyVerdict::Passed
            || final_report.evidence.len() != final_steps.len()
            || !exact_step_receipts(&final_steps, &final_report.evidence)
            || admitted_plan(input, ports).is_err()
        {
            return RoundEnd::Finish(needs_input("Final plan verification is incomplete or stale."));
        }
        return RoundEnd::Finish(JobOutcome::Succeeded {
            result: serde_json::json!({
                "source": "work-driver",
                "job_id": state.work_id,
                "plan_id": input.target.plan_id,
                "plan_revision": input.target.plan_revision,
                "checks": final_steps,
                "receipts": final_report.evidence,
                "proposal": { "status": "completed", "verified_nodes": progress.verified_nodes },
                "summary": "The admitted plan has verified nodes. Review the evidence and confirm completion in the plan.",
            }),
        });
    }
    let issues: Vec<_> = state.workers.iter().filter_map(worker_issue).collect();
    if !issues.is_empty() {
        return RoundEnd::Finish(needs_input(&issues.join(" / ")));
    }
    if let Some(end) = check_limits(&input.spec, state, memory, now) {
        return end;
    }

    // In-job verification satisfies a later node's dependency without editing
    // the shared plan or changing its admitted snapshot.
    let mut scheduled = plan.clone();
    for node in &mut scheduled.nodes {
        if complete(node, &progress.verified_nodes) {
            node.status = PlanNodeStatus::Completed;
        } else if node.status == PlanNodeStatus::Completed {
            node.status = PlanNodeStatus::Blocked;
        }
    }
    let ready = work_driver_plan_only_ready_nodes(&scheduled);
    let mut candidates = Vec::new();
    let mut paths = BTreeSet::new();
    for node in ready {
        let scope = match node_scope(&scheduled, node) {
            Ok(scope) => scope,
            Err(reason) => {
                return RoundEnd::Finish(needs_input(&format!(
                    "Plan node '{}': {reason}",
                    node.id
                )));
            }
        };
        if let Some(worker) = state
            .workers
            .iter()
            .find(|worker| worker.scope.id == scope.id)
        {
            if worker.scope != scope {
                return RoundEnd::Finish(needs_input(
                    "The stored worker scope differs from the admitted plan.",
                ));
            }
            if worker
                .last_result
                .as_ref()
                .is_some_and(|report| report.outcome == WorkerOutcome::Done)
            {
                return verify_node(input, node, state, ports).await;
            }
        }
        if state.workers.iter().any(|worker| worker.scope.id == scope.id) {
            return RoundEnd::Finish(needs_input(
                "The prior candidate turn has no verified result. Review its output before retrying.",
            ));
        }
        if candidates.len() < memory.parallel_now()
            && scope.owned_paths.iter().all(|path| !paths.contains(path))
        {
            paths.extend(scope.owned_paths.iter().cloned());
            candidates.push((node, scope));
        }
    }
    if candidates.is_empty() {
        return RoundEnd::Finish(needs_input(
            "The admitted plan has no eligible ready nodes. Review its dependencies and approvals.",
        ));
    }
    let role = worker_role_of(&input.spec);
    if !ports.workers.admits_candidate_writer(&role) {
        return RoundEnd::Finish(needs_input(
            "The admitted plan needs a candidate writer role.",
        ));
    }
    let mut wave = Vec::with_capacity(candidates.len());
    for (node, scope) in candidates {
        let worker_id = allocate_worker_id(state, memory);
        state.workers.push(WorkerState {
            worker_id: worker_id.clone(),
            scope: scope.clone(),
            attempts: 0,
            last_result: None,
            context_tokens_used: 0,
            cache_hit_ratio: None,
        });
        wave.push(WorkerRequest {
            worker_id,
            role: role.clone(),
            owned_paths: scope.owned_paths,
            text: first_task_text(&task_text(&scheduled, node), &input.spec.verify),
            continuation: false,
            criteria_total: scope.criteria.len(),
        });
    }
    state.last_rationale = vec![format!(
        "Running admitted plan candidate wave at revision {}",
        plan.revision
    )];
    let wave_ids: BTreeSet<_> = wave
        .iter()
        .map(|request| request.worker_id.clone())
        .collect();
    let end = execute_wave(state, memory, ports, wave).await;
    state.effective_parallel = memory.published_parallel(spec_parallel(&input.spec));
    if let Some(end) = end {
        return end;
    }
    if let Err(reason) = admitted_plan(input, ports) {
        return RoundEnd::Finish(needs_input(&reason));
    }
    state.iteration = state.iteration.saturating_add(1);
    let issues: Vec<_> = state
        .workers
        .iter()
        .filter(|worker| wave_ids.contains(&worker.worker_id))
        .filter_map(worker_issue)
        .collect();
    if !issues.is_empty() {
        // Candidate publication remains an explicit review step, even when
        // the just-executed wave used the final available round.
        return RoundEnd::Finish(needs_input(&issues.join(" / ")));
    }
    state.usage.iterations_without_progress =
        state.usage.iterations_without_progress.saturating_add(1);
    RoundEnd::Next
}
