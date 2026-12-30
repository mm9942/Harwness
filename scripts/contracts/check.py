"""Offline lexical Rust boundary checks. No parser, type checker or runtime proof."""
import argparse
import ast
import hashlib
from itertools import product
from graphlib import TopologicalSorter, CycleError
import json
from pathlib import Path
import re
import subprocess
import tomllib
from functools import lru_cache

ROOT = Path(__file__).resolve().parents[2]
BASE = "81932044db65158e8aaac69f57de45ba6e2a6fde"
PREVIOUS = "dfc4099654a3c49899ab32cd847f9baa0cb1800d"
MATRIX = Path(__file__).with_name("matrix.json")

# Independent acceptance catalogue. The matrix cannot relax these obligations.
# Each contract consists of a production call site, a required sequence within
# its exact body, and a test plus at least one assertion/observation in its body.
RULES = {}

def rule(key, path, symbol, ordered, test, expected, observation, tests=None):
    if key in RULES:
        raise ValueError(key)
    RULES[key] = dict(source=path, caller=symbol, guard=ordered.split(" ~ "),
                      test_source=tests or path, test=test, expected=expected,
                      observation=observation)

bundle = "harw-agent-artifact/src/bundle.rs"
dsl = "harw-agent-dsl/src/lower_v2.rs"
driver = "harw-cli/src/job_worker_work_driver.rs"
pack = "harw-agent-compiler/src/model_pack.rs"
entry = "harw-cli/src/native_work_model_entry.rs"
entry_tests = "harw-cli/tests/native_work_model_entry.rs"
frontend = "harw-frontend-ir/src/bundle/required.rs"
offline = "mobile/rust/src/offline_frontend.rs"
dream = "harw-ops/src/dream_run.rs"
grant = "harw-core/src/child_controller/delegation_rights.rs"
pytool = "harw-tool-python/src/lib.rs"
cycle = "harw-cli/src/job_worker_intent_cycle.rs"
rule("DSL-01", dsl, "lower_v2_indexed",
     "let program_ok = check_context_tables(&mut cx, &resolved.config, &own) ~ bind_program(&mut cx, &own, &mut config, sources.context_programs)",
     "context_binding_rejects_malformed_values_before_rewrite", "reject malformed before rewrite",
     "assert!(diagnostics.has_errors())", "harw-agent-dsl/tests/diagnostic_codes.rs")
rule("GRAPH-01", bundle, "from_artifact", "verify_closure(&header, &agents)? ~ Ok(Self",
     "rejects_invalid_explicit_links", "reject invalid indexed child", "is_err()")
rule("GRAPH-02", bundle, "verify_closure",
     "!agents.get(&link.id).is_some_and(|child| child.name == link.name) ~ return Err(BundleError::Entry ~ if visited != agents.len() ~ return Err(BundleError::Header",
     "accepts_shared_descendants", "accept acyclic diamond only", "assert_eq!")
rule("GRAPH-03", "harw-runtime/src/embedded.rs", "from_bundle",
     "Bundle::from_artifact(artifact) ~ if verified != bundle ~ return Err(RuntimeError::Config ~ verify_agent_bindings(&bundle, &agent_irs)?",
     "rejects_detached_bundle_and_missing_declared_child", "reject detached bundle", "is_err()")
rule("NATIVE-01", "harw-macros/src/agent.rs", "expand_agent",
     "required(args.digest, ~ if digest.value().len() != 64 ~ registration.launch(::core::include_bytes!(#artifact), || #body)",
     "expansion_binds_the_entrypoint_and_rejects_incomplete_declarations", "emit guarded entry and reject incomplete attribute", "is_err()")
rule("NATIVE-02", "harw-agent-artifact/src/lib.rs", "launch",
     "Bundle::from_artifact(&artifact) ~ if artifact.digest().to_hex() != self.digest || bundle.header.root != self.id ~ != Some(self.role) ~ != Some(self.version) ~ return std::process::ExitCode::FAILURE ~ entry()",
     "native_entry_refuses_substitution_before_calling_body", "reject native substitution before invocation", "assert_eq!(CALLED.load(Ordering::SeqCst), 0)", bundle)
rule("TOOLS-01", "harw-runtime/src/assembly.rs", "build",
     '!embedded.rights().tools.contains(name) ~ !activation.is_tool_enabled(&ToolName::new(name.as_str())) ~ return Err(RuntimeError::Config ~ verify_required_executors(embedded.root_ir(), &registry)?',
     "required_executor_rejects_empty_registry", "required executor missing", "verify_required_executors(&ir, &registry).is_err()")
rule("TOOLS-02", "harw-runtime/src/assembly.rs", "verify_required_executors",
     'harw_core::session::tool_binding(registry, tool) ~ if !matches!(binding, harw_tools::discovery::Binding::Bound | harw_tools::discovery::Binding::GeneratedPending) ~ return Err(RuntimeError::Config',
     "required_executor_rejects_empty_registry", "optional absence allowed", "verify_required_executors(&optional, &registry).is_ok()")
rule("HOST-01", "harw-agent-runner/src/admission.rs", "sandbox_finding",
     "RequirementLevel::Required => (matches!(state, EnforcementState::Enforced), ~ false) ~ if met ~ return None",
     "test_required_vs_partial_is_refused", "partial cannot meet required", "refused(check(&sandbox(RequirementLevel::Required), &host, allow))?")
rule("MODEL-01", pack, "compile",
     "if self.digest()? != expected ~ return Err(LinkError::Contract) ~ let link = pack.link(self.pack, target, compiled, weights)? ~ requirement.resolve(false, observed(present)).map_err ~ Ok(CompiledModel",
     "consumer_edges_are_total_and_pinned", "missing forbidden and substituted provider reject", "assert_eq!", "harw-agent-compiler/tests/model_pack.rs")
rule("MODEL-02", pack, "resolve",
     "(Self::Forbidden | Self::Optional, false, Availability::NotInstalled) => Ok(false) ~ (Self::Required | Self::Optional, _, Availability::Available) => Ok(true) ~ _ => Err(state)",
     "optional_absence_is_distinct_from_null_and_unavailable", "reject null and all unknowns", "assert_eq!(requirement.resolve(demand, state), Err(state))", "harw-agent-compiler/tests/model_pack.rs")
rule("MODEL-03", entry, "compile",
     "ir.compile(self.release, pack, self.target, &entries, Some((storage, weights)))? ~ registry.register(id, abi, entry.interface, entry.factory) ~ registry.discover(id, abi, interface) ~ registry.bind_work(evidence.pack(), expected, weights) ~ Ok(LinkedWorkProduct",
     "substituted_package_scope_or_unavailable_product_never_publishes", "pin factory to package", "assert_eq!", entry_tests)
rule("MODEL-04", entry, "load",
     "self.check_live()? ~ self.activation.activate(scope, ~ if model.ready_package(scope)? != self.expected ~ return Err(Error::PackageMismatch) ~ self.check_live()? ~ Ok(model)",
     "substituted_package_scope_or_unavailable_product_never_publishes", "reject substitution before publish", "assert_eq!", entry_tests)
rule("MODEL-05", entry, "run",
     "HostedTurnOwner::from_claim( ~ owner.step_linked(product, self.input, self.plan)",
     "release_substitution_refuses_bind_and_late_readback", "reject stale turn", "assert", entry_tests)
rule("UI-01", frontend, "compile_with_plan",
     "declared.ok_or(Error::MissingContract)? ~ if id != reviewed.contract.identity ~ return Err(Error::Identity) ~ check_slots(&plan, checks)? ~ pack(&plan, id.target, id.source_digest, id.policy) ~ if actual != reviewed.expected_payload ~ return Err(Error::Output)",
     "source_and_generated_bytes_are_checked_independently", "reject changed bytes", "Error::Output", "harw-frontend-ir/tests/required.rs")
rule("UI-02", offline, "render",
     "owner.approved().ok_or(Error::Unavailable)? ~ approval.checked(approval.review.original, Some(&approval.review.contract))? ~ if canonical.as_bytes() != envelope ~ return Err(Error::Artifact) ~ if !owner.render_if_current( ~ return Err(Error::Stale)",
     "exact_envelope_and_final_owner_are_mandatory", "reject detached or stale envelope", "Error::Stale")
rule("UI-03", "mobile/rust/src/providers/render.rs", "take",
     "std::mem::replace(&mut *state, State::Checking) ~ expected == revision && current() ~ std::mem::replace(&mut *state, State::Retired) ~ if valid && active { Ok(value) } else { Err(unavailable()) }",
     "result_revision_is_unique_one_shot_and_permit_bound", "consume once", "is_err()")
rule("GRANT-01", grant, "activate_grant",
     "take_prepared(giver, call_id, now) ~ checked_grant(giver, &prepared.call, now) ~ if !prepared.checked.covers(&checked) ~ return Err(Self::reject( ~ self.grants.activate(prepared, checked, approval, now)",
     "cancelled_intermediate_orchestrator_breaks_approval_path", "recheck after consent", "activate_grant(&tree.root, &call).is_err()", "harw-core/src/child_controller/tests/temporary_grants.rs")
rule("GRANT-02", grant, "checked_grant",
     "self.grant_path(giver, &running).ok_or_else(unknown)? ~ self.openable(&caller, role.organizational_role, name) ~ !root_sandbox.permissions().contains( ~ !root_sandbox.network_scope().allows(host)",
     "a_right_in_transit_is_visible_and_useless", "transit gives no execution", "assert!(!tree.offered", "harw-core/src/child_controller/tests/temporary_grants.rs")
rule("GOAL-01", "harw-plan/src/goal.rs", "validate_goal_action",
     "if new_goal.status == GoalStatus::Achieved ~ return Err(PlanError::GoalTransitionReserved ~ validate_status_transition( ~ if !completion_supported(current, &current.evidence) ~ return Err(PlanError::GoalTransitionReserved",
     "achievement_requires_human_and_bound_receipts", "refuse missing digest or model", "goal.evidence[0].digest = None")
rule("GOAL-02", "harw-plan/src/goal_store.rs", "apply_current_checked",
     "validate_goal_action(inner.goal.as_ref(), &action, actor)? ~ verify_current_receipts(goal, &events)? ~ Self::append_event(&inner.root, &event)",
     "achievement_requires_contiguous_actor_bound_events", "refuse stale and misattributed events", "store.apply(achieve.clone(),")
rule("WORK-01", driver, "verify_observed",
     "run_observed(steps, offset_from_timestamp(Timestamp::now()), observer) ~ VerifyRunOutcome::Completed(run) => { ~ let mut report = checked_run(steps, &run) ~ r.verified_command_terminal().is_none() ~ report.evidence.clear()",
     "test_report_from_run_uses_the_command_as_locator", "abstain without trace", "assert_eq!(checked_run(&admitted, &run).verdict, VerifyVerdict::Unverifiable)")
rule("WORK-02", driver, "checked_run",
     "steps.len() == run.steps.len() ~ if found.index != index ~ evidence.actor != DRIVER_ACTOR || evidence.digest.is_none() ~ cmd == actual && expect_exit == exit && found.native_command_observation().is_some() ~ report.evidence.clear() ~ report.verdict = VerifyVerdict::Unverifiable",
     "test_report_from_run_uses_the_command_as_locator", "reject empty or unobserved command", "assert!(checked_run(&[], &run).evidence.is_empty())")
rule("WORK-03", driver, "execute_steps",
     "memory.observed.as_ref() else ~ admitted != input ~ *revision != goal.revision ~ !harw_plan::goal::completion_supported(goal, receipts) ~ return RoundEnd::Finish(needs_input( ~ return RoundEnd::Finish(JobOutcome::Succeeded",
     "test_propose_achieved_succeeds_and_never_sets_the_goal_status", "proposal leaves active", "assert_eq!(goal.status, GoalStatus::Active)")
rule("WORK-04", driver, "run_turn",
     "match self.personal_worker.writes(&request) ~ return WorkerRun ~ writer::run_candidate_turn(",
     "named_worker_keeps_its_admitted_role_and_write_ceiling", "no worker substitution", "assert!(role.writes(&request).is_err())")
rule("WORK-05", driver, "parse_verdict",
     "let [object] = objects.as_slice() else ~ let advice: Advice = serde_json::from_str(object).ok()? ~ advice.passed && !advice.missing.is_empty() ~ return None ~ Some(JudgeVerdict",
     "test_parse_verdict_is_tolerant_and_fails_closed", "abstain on contradictory advice", "assert!(parse_verdict(invalid).is_none())")
rule("DIARY-01", "harw-knowledge/src/diary.rs", "read_day_entries",
     "read_day_raw(store, agent_id, date)? ~ if day_key(record.recorded_at) != date ~ canonical.push_str(&render_entry( ~ canonical.trim_end_matches( ~ == artifact.body.trim_end_matches(",
     "sidecar_count_does_not_authorize_replaced_text", "fall back to canonical text", "assert!(!day.structured)")
rule("DREAM-01", dream, "execute",
     "parse_dream_output(&first) ~ reasoner.may_write()? ~ parsed.ok_or_else( ~ Some(job) => job.with_current(maintain)? ~ reasoner.may_write()? ~ started.elapsed() >= request.settings.max_wall ~ return Err( ~ Ok(DreamRunOutcome",
     "invalid_repair_cannot_produce_a_successful_job", "abstain on failed repair", "Some(DreamRunStatus::Failed)")
rule("DREAM-02", dream, "run_dream",
     "LedgerJob::admit( ~ if let Err(message) = ledger.finish( ~ return Err(DreamRunError::Failed(message)) ~ finish_state(&request, &work_id, Ok(())",
     "a_structured_run_writes_report_sidecar_ledger_and_state", "ledger before success", "Some(DreamRunStatus::Succeeded)")
rule("DREAM-03", "harw-knowledge/src/dream.rs", "read_report_data",
     "serde_json::from_str(&content)? ~ validate_report_binding(&data, date, work_id)? ~ Ok(Some(data))",
     "report_rejects_replay_schema_and_duplicate_suggestions", "reject cross-run replay", "assert!(validate_report_binding(")
rule("PY-01", pytool, "freeze_for_review", "host.adapters.verify(&self.checked, &resolved)? ~ host.verify(&self.binding, plan.checked())?",
     "review_requires_exact_registered_operation_worker_and_adapter", "reject absent adapter", "assert", "harw-tool-python/src/tests.rs")
rule("PY-02", pytool, "release", "Err(Refusal::ExecutionUnavailable)",
     "matching_review_does_not_authorize_release", "blocked without transaction owner", "Refusal::ExecutionUnavailable", "harw-tool-python/src/tests.rs")
rule("CYCLE-01", cycle, "reviewed_outcome",
     "checkpoint.fence.epoch != claim.token.epoch ~ plan.verified_criteria_at_completion(checkpoint).is_none() ~ Execution::ScoredAdaptive ~ match assess_checkpoint( ~ Assessment::Abstained => return JobOutcome::Blocked ~ job_outcome(",
     "measured_checkpoint_requires_distinct_bound_causes_and_real_usage", "scored path abstains without evidence", "Assessment::Abstained", "harw-plan-bridge/src/cycle_verifier.rs")
rule("CYCLE-02", cycle, "execute_intent_cycle_claim",
     "CompiledRead::bind(graph, work_id.clone(), definition) ~ WorkerProposer::Compiled ~ CycleDriver::new( ~ reviewed_outcome(",
     "compiled_worker_binds_approval_and_never_asks_model", "compiled replay with no model call", "assert")
rule("ORG-01", "harw-ops/src/analyze.rs", "analyze",
     "research_assignment(clan, caller, record.as_ref().map(|r| r.role.as_str()))? ~ fanout_children( ~ if results.len() != batch.len() ~ return Err(",
     "research_assignment_checks_clan_leader_and_closed_worker_roles", "reject mismatched leader", "is_err()")
rule("ORG-02", "harw-plan-bridge/src/cells.rs", "batches_for_keyed",
     "if !cell.exact_partition() || cell.members.len() != keyed.len() ~ return None ~ if items.len() != keyed.len() ~ return None ~ items.get(id).copied()",
     "test_resolve_wave_rejects_partial_cover_and_mismatched_clans", "never widen partition", "batches.is_empty()")

ir = "harw-agent-dsl/src/ir_v2.rs"
children = "harw-agent-compiler/src/passes/children.rs"
backend = "harw-agent-runner/src/job_child_backend.rs"
embedded = "harw-runtime/src/embedded.rs"
cycle_verify = "harw-plan-bridge/src/cycle_verifier.rs"
manual = "harw-ops/src/goal.rs"
goal_store = "harw-plan/src/goal_store.rs"
assignment = "grandchild_requires_every_direct_assignment_and_inherited_ceiling"
manual_test = "manual_receipts_bind_criterion_and_invariant_before_achievement"
measurement = "measured_checkpoint_requires_distinct_bound_causes_and_real_usage"
rule("DSL-02", dsl, "check_context_tables",
     'for source in [resolved_config, own] ~ cx.check_keys(table, name, CONTEXT_KEYS) ~ &codes::SCHEMA_ALIAS_CONFLICT ~ cx.opt_str(table, name, key) ~ cx.opt_strings(table, name, key) ~ !cx.diagnostics.has_errors()',
     "context_binding_rejects_malformed_values_before_rewrite", "validate both forms before merging", "assert!(diagnostics.has_errors())", "harw-agent-dsl/tests/diagnostic_codes.rs")
rule("DSL-03", dsl, "bind_program",
     'crate::bind::context_program_name(own, config) ~ own.contains_key("context_program") ~ let Some(library) = library else ~ &codes::CTX_UNKNOWN_PROGRAM ~ return None ~ crate::bind::bind_context_program(own, config, library, OffsetDateTime::UNIX_EPOCH)',
     "context_alias_rejects_missing_library_and_unknown_binding", "refuse unresolved program", 'assert_eq!(error.path.as_deref(), Some("context_program.program"))' , "harw-agent-dsl/tests/diagnostic_codes.rs")
rule("GRAPH-04", children, "run",
     "self.resolver.compile_child(&name, unit.depth + 1, &stack) ~ &codes::UNKNOWN_CHILD ~ if !unit.ir.admits_child_binding(&name, &child.ir) ~ &codes::CHILD_EXCEEDS_PARENT ~ child_problems(&unit.ir, &parent_rights, &child.ir, levels) ~ unit.ir.requirements.union_child(&child.ir.requirements) ~ unit.features.extend(child.features)",
     "assigned_orchestrator_needs_exact_grant_and_bounded_pass_on", "reject unauthorized child at compilation", "assert!(!parent.admits_child_binding(")
rule("GRAPH-05", ir, "admits_child_binding",
     "!crate::roles::can_spawn(self.role, child.role) ~ if child.role == AgentRoleId::ChildOrchestrator ~ if !exact || name == ANY_CHILD_ORCHESTRATOR ~ GrantDistribution::transferable(tool) && self.spawn.pass_on_tools.contains(tool) ~ child.spawn.pass_on_tools.iter().all(may_relay) ~ may_relay(tool) || (GrantDistribution::transferable(tool) ~ self.permissions.tools.contains(tool)",
     "assigned_orchestrator_needs_exact_grant_and_bounded_pass_on", "no implicit suborchestrator delegation", "assert!(parent.permissions.tools.is_empty())", children)
rule("GRAPH-06", "harw-agent-compiler/src/artifact_out.rs", "agent_input",
     "!unit.ir.has_valid_binding(&unit.ir.id.to_string()) || !unit.ir.verify_snapshot() ~ return Err(CompileError::Other ~ ir: header_value(&unit.ir)?",
     "final_binding_rejects_rehashed_version_and_pruned_requirement", "refuse changed version or pruned requirement", "assert!(!worker.has_valid_binding(&id))", children)
rule("GRAPH-07", ir, "has_valid_binding",
     'u64::from(self.id.major) == self.version.0.major ~ !self.tools.forbidden.contains(tool) ~ self.permissions.tools.contains(tool) ~ tool.strip_prefix("transfer_to_") ~ target != ANY_CHILD_ORCHESTRATOR ~ .any(|name| name == target)',
     "required_handoff_must_have_a_named_direct_edge", "named edge mandatory", "assert!(!parent.has_valid_binding(&id))", children)
rule("GRAPH-08", backend, "run_job_managed",
     "match bind_assignment(parent, &mut spec) ~ Err(reason) => return failed_outcome(reason) ~ backend.spawner.command_for(&spec.agent_id) ~ .start_piped_launch_with_origin(",
     assignment, "parent selects before launch, test covers edge policy only", "assert!(agent.for_agent(&leaf).is_err())", embedded)
rule("GRAPH-09", backend, "bind_assignment",
     "matches.next().is_some() ~ parent.for_agent(&link.id) ~ if requires_isolated_launch(&selected.root_ir().requirements) ~ return Err( ~ live.write &= limit.write ~ requested.intersect(limit).budget ~ spec.agent_id.clone_from(&link.id)",
     assignment, "operator restrictions intersect, edge policy test", "assert!(!selected.rights().write)", embedded)
rule("GRAPH-10", backend, "drive_protocol",
     "verify_protocol(&protocol) ~ if expected.digest != digest || agent_id != spec.agent_id ~ return failed_outcome( ~ ParentToChild::Assignment ~ write_frame(stdin, &assignment).await.is_err()",
     "test_child_protocol_hello_rights_task_result", "wire ordering, child fixture", 'assert_eq!(result["status"], "completed"', "harw-agent-runner/tests/e2e_compiled_agent.rs")
rule("GRAPH-11", "harw-agent-runner/src/child.rs", "run_child_async",
     'Ok(ParentToChild::Assignment { digest, path, onward_write, onward_edit, onward_process, ~ digest != ctx.agent.digest().to_string() ~ ctx.agent.replay_assignment(&path, &agent_id) ~ if !agent.may_pass_tool(name) ~ effective_child_rights( ~ if let Some((agent, grants)) = assigned ~ !grants.is_empty() && !matches!(mode, harwness_sdk::Mode::Work) ~ "missing child assignment" ~ selected.with_assignment_tools(rights, &relay)',
     assignment, "replay path before rights, path test", "assert!(agent.replay_assignment(&path[..2], &leaf).is_err())", embedded)
rule("GRAPH-12", embedded, "replay_assignment",
     "path.len() > self.agent_irs.len() ~ path.last().map(String::as_str) != Some(id) ~ return Err(RuntimeError::Config ~ path.iter().skip(1).try_fold(self.clone(), |agent, next| agent.for_agent(next))",
     assignment, "revalidate each direct edge", "assert!(agent.replay_assignment(&path, &leaf)?.rights().write)")
rule("GOAL-03", manual, "goal",
     "crate::plan::require_actor(ctx, call.surface)? ~ record_manual_receipt(ctx, store, &actor, &id, revision, &target, &selector, &proof)?",
     "manual_receipts_are_unavailable_to_models_even_with_command_tokens", "reject model on manual surface", "super::goal(&op, GoalCall::from_model(args)).await, Err(OpError::NotAvailable(_))")
rule("GOAL-04", manual, "record_manual_receipt",
     "principal.kind() != harw_types::PrincipalKind::Human ~ goal.id.as_str() != id || goal.revision != revision ~ manual_note_count(&goal, note) != 1 ~ harw_types::ContentDigest::of_domain_stream( ~ serde_json::to_writer(writer, ~ store.apply_at_revision(Some(revision), GoalAction::AttachEvidence { evidence }, actor)",
     manual_test, "reject incomplete human proof", "assert!(run_command(&op, &invalid).await.is_err())")
rule("GOAL-05", goal_store, "verify_current_receipts",
     "event.revision != revision ~ event.actor != evidence.actor ~ evidence.digest != item.digest ~ if batch_seen ~ cursor.checked_sub(observation.count) ~ observation.marker(goal, items)? ~ item.digest != expected.digest ~ !crate::goal::completion_supported(goal, &proven)",
     "achievement_requires_contiguous_actor_bound_events", "no replay across revisions or batches", "assert_ne!(other.digest, marker.digest)")
rule("WORK-06", "harw-cli/src/job_worker_work_driver_plan.rs", "drive_round",
     "admitted_plan(input, ports) ~ !active.is_empty() ~ verification_steps_for_node(&input.spec, node) ~ ports.verifier.verify_obligations(&final_steps, None, state.iteration).await ~ final_report.evidence.len() != final_steps.len() ~ admitted_plan(input, ports).is_err() ~ return RoundEnd::Finish(needs_input( ~ return RoundEnd::Finish(JobOutcome::Succeeded",
     "plan_progress_is_not_an_acceptance_receipt", "reject progress without final observations", "assert_eq!(fakes.verifier.calls(), 1)", driver)
rule("WORK-07", driver, "attach_evidence",
     "row.scope != parent.scope || row.lease_epoch != parent.token.epoch ~ harw_plan::goal::verification_marker( ~ evidence.iter().chain(marker.iter()) ~ parent.jobs.hold_live_lease(&parent.token) ~ .apply_guarded( ~ goal.revision == current.revision ~ lease.still_live().is_err()",
     "achievement_requires_contiguous_actor_bound_events", "lease checked at publication, store test", "assert_ne!(other.digest, marker.digest)", goal_store)
rule("CYCLE-03", cycle_verify, "verified_criteria_at_completion",
     "checkpoint.intent_revision != intent.revision ~ checkpoint.intent_digest != intent.digest ~ checkpoint.criteria_met.len() != intent.acceptance.len() ~ self.checks.ensure_covers(&intent.acceptance).ok()? ~ self.completion_read_target(checkpoint, key, observation) == Some(check.target.as_str()) ~ verified_check(index, criterion, &locator, observation.digest) == *verified ~ return None",
     "completion_rejects_foreign_postdated_and_aliased_reads", "reject alias and postdated observations", "assert!(plan.verified_criteria_at_completion(&changed).is_none())")
rule("CYCLE-04", "harw-plan-bridge/src/cycle_benchmark.rs", "assess_checkpoint",
     "Execution::ScoredAdaptive { token_budget, minimum_sources } = spec.execution else ~ usage.tokens == 0 ~ usage.tokens > token_budget ~ plan.verified_criteria_at_completion(checkpoint).is_none() ~ plan.completion_read_target(checkpoint, key, row) ~ prior != row.digest ~ if !seen.insert(id) ~ paths.intersection(&required).count() as u64 ~ < minimum_sources ~ return Assessment::Abstained ~ score(&run, &truth)",
     measurement, "abstain for insufficient distinct sources", "assess_checkpoint(&stricter, &stricter_plan, &single, &work, &usage), Assessment::Abstained", cycle_verify)
rule("CYCLE-05", "harw-ops/src/intent_cycle.rs", "spec_from_args",
     "(args.execution, args.token_budget, args.minimum_sources) ~ (ExecutionArg::CompiledRead, None, None) ~ (ExecutionArg::ScoredAdaptive, Some(token_budget), Some(minimum_sources)) ~ if token_budget > 0 && minimum_sources > 0 ~ _ => return Err(invalid(",
     "execution_policy_requires_an_exact_budget_contract", "reject undeclared or zero threshold", 'args["minimum_sources"] = serde_json::Value::Null')
rule("PY-03", "harw-macros/src/py_operation.rs", "emit",
     "pub fn register_adapter( ~ owner: &impl #core::ReviewAdapterFor<Self> ~ #core::AdapterRegistration::bind(Self, owner) ~ pub fn descriptor() ~ #core::OperationContract::new(",
     "review_requires_exact_registered_operation_worker_and_adapter", "use generated descriptor, reject adapter replacement", "Err(Refusal::AdapterChanged)", "harw-tool-python/src/tests.rs")
rule("UI-04", frontend, "check_slots",
     "obligations.len() != plan.slots().len() ~ check.slot_key != slot.key.as_str() ~ check.value_span != span ~ parents.last() != Some(&check.parent) ~ check.case_ref == [0; 32] ~ prior.case_ref == check.case_ref ~ return Err(Error::Binding(i))",
     "agreement_cannot_make_a_bad_binding_valid", "reject unbound slots", "Some(Error::Binding(1))", "harw-frontend-ir/tests/required.rs")

rule("DREAM-04", dream, "with_current",
     "self.jobs.with_admitted_endpoint_attempt( ~ &self.work_id, 1, self.token.epoch, self.token.endpoint_commitment() ~ (current == &self.admitted).then(effect) ~ .flatten() ~ .ok_or_else(",
     "dream_effects_require_the_exact_live_admission", "changed or finished admission cannot publish", "assert_eq!(ran.get(), 1)")
rule("DREAM-05", dream, "run_dream",
     "publication::recover( ~ LedgerJob::admit( ~ publication::stage( ~ pending.outcome(&ledger.admitted) ~ reasoner.may_write() ~ if let Err(message) = ledger.finish( ~ return Err(DreamRunError::Failed(message)) ~ reasoner.may_write() ~ publication::publish( ~ finish_state(&request, &work_id, Ok(()) ~ publication::clear(",
     "a_structured_run_writes_report_sidecar_ledger_and_state", "check effects with locked job ownership", "assert_eq!(data, outcome.data)")
artifact_out = "harw-agent-compiler/src/artifact_out.rs"
diagnostics = "harw-agent-dsl/tests/diagnostic_codes.rs"
launch_test = "launch_contract_is_typed_and_cannot_reduce_inferred_limits"
assembly = "harw-runtime/src/assembly.rs"
launch_refusal = "mandatory_launch_isolation_refuses_unattested_assembly"
native = "harw-agent-compiler/src/backend/native.rs"
product_test = "generated_product_pins_host_and_requires_all_symbols"
onboarding = "mobile/rust/src/offline_frontend/onboarding.rs"
intro_test = "approved_intro_binds_exact_resource_and_both_build_pins"
android = "mobile/android/app/src/main/kotlin/dev/harw/mobile/"
rule("DSL-04", ir, "decode_artifact",
     "let ir: Self = serde_json::from_value(value.clone())? ~ if &serde_json::to_value(&ir)? != value ~ return Err(serde_json::Error::custom( ~ if !ir.verify_snapshot() || !ir.has_valid_binding(id) ~ return Err(serde_json::Error::custom(",
     "test_a_plain_header_has_none_of_the_new_keys", "optional null and omitted nullable field refused", "assert!(decode_ir(changed, &id,", artifact_out)
rule("DSL-05", embedded, "decode_ir",
     "AgentIr::decode_artifact(value, id).map_err(|error| RuntimeError::Config",
     "from_bundle_rejects_a_tampered_snapshot", "runtime replays typed header", "matches!(result, Err(RuntimeError::Config")
rule("HOST-02", dsl, "lower_launch_contract",
     'cx.section(config, &["requires"])? ~ cx.check_keys( ~ Some("best_effort") => RequirementLevel::BestEffort ~ Some("required") => RequirementLevel::Required ~ cx.report(&codes::PARSE_OUT_OF_RANGE ~ cx.opt_u64(table, prefix, "memory_max_bytes") ~ cx.opt_u64(table, prefix, "pids_max") ~ if !contract.valid() ~ return None',
     launch_test, "reject malformed, unknown, zero and negative demands", "assert!(run(&files)?.has_errors()", diagnostics)
rule("HOST-03", ir, "strengthen",
     "req.sandbox.strongest(self.sandbox) ~ min_option(req.resources.memory_max_bytes, self.memory_max_bytes) ~ min_option(req.resources.pids_max, self.pids_max) ~ if req.resources.needs_cgroup() ~ req.sandbox.resource_limits = RequirementLevel::Required ~ req.kernel.cgroup_v2 = true",
     launch_test, "stricter of numeric limits and strongest isolation", "assert_eq!(derived.resources.pids_max, Some(2))", diagnostics)
rule("HOST-04", "harw-agent-compiler/src/passes/requirements.rs", "run",
     "unit.ir.requirements = derive_requirements( ~ if let Some(contract) = unit.ir.launch_contract ~ contract.strengthen(&mut unit.ir.requirements) ~ unit.ir.requirements.local_broker =",
     launch_test, "compiler retains explicit limits, policy test", "assert!(!weakened.with_snapshot().has_valid_binding(TARGET))", diagnostics)
rule("HOST-05", assembly, "build",
     "agent_ir.iter().chain(uia_ir.iter()) ~ config_agents.agent_irs.get(&selected.id().to_string()) ~ contract.needs_enforced_launch() || !contract.valid() ~ return Err(RuntimeError::Trust ~ verify_required_executors(embedded.root_ir(), &registry)?",
     launch_refusal, "unverified process confinement blocks session", "assert!(matches!(result, Err(RuntimeError::Trust")
rule("HOST-06", "harw-registry-defaults/src/roster.rs", "build",
     "for (id, ir) in sorted ~ ir.launch_contract.is_some_and(|contract| contract.needs_enforced_launch()) ~ warnings.push(skipped(RosterSkipReason::LaunchContractUnavailable)) ~ continue ~ roster.insert(entry, true)",
     "mandatory_launch_does_not_fall_back_to_an_in_process_worker", "unavailable isolation removes worker", 'assert!(roster.entry("isolated").is_none())')
rule("HOST-07", "harw-agent-runner/src/lib.rs", "run",
     "EmbeddedAgent::from_bundle(bundle.clone(), &artifact) ~ verify::check_linked_tools(&agent) ~ agent.root_ir().launch_contract.is_some_and(|policy| policy.needs_enforced_launch()) ~ return report_error( ~ admission::check(&agent.root_ir().requirements, &host, args.allow_degraded)",
     launch_test, "no unverified mandatory launch, policy test", 'assert_eq!(policy.needs_enforced_launch(), value == "required")', diagnostics)
rule("HOST-08", "harw-cli/src/embedded_uia.rs", "run_with_embedded_uia",
     "verify_embedded(artifact) ~ embedded.ir.launch_contract.is_some_and(|policy| policy.needs_enforced_launch()) ~ return ExitCode::from(2) ~ selected_deployed_transport(embedded.transport)",
     launch_test, "block ordinary UIA transport before activation, policy test", 'assert_eq!(policy.needs_enforced_launch(), value == "required")', diagnostics)
rule("MODEL-06", native, "build",
     'self.selected_product(flavor, home_name, artifact, &bundle, &harw_src)? ~ find_cargo(self.env)? ~ product.build_identity( ~ cache_key(&identity, features, self.target, &harw_src) ~ native_crate_with_checks( ~ work.as_ref(), ~ write_if_changed(&crate_dir.join(path), bytes)?',
     product_test, "only named local hosted products are generated", "assert!(main.contains(required)")
rule("MODEL-07", native, "read",
     'product_file(&root, "model-ir.json", MAX_MODEL_IR_BYTES)? ~ product_file(&root, "model-pack.json", MAX_MODEL_PACK_BYTES)? ~ product_file(&root, "host.rs", MAX_MODEL_HOST_BYTES)? ~ product_file(&root, "weights.bin", MAX_MODEL_WEIGHTS_BYTES)? ~ assemble_hosted_product(release, owner, target, &ir, &pack, &host, &weights) ~ .map_err( ~ Ok(Self { release, target: target.to_owned(), ir, pack, host, weights, report })',
     product_test, "refuse substituted source or weights", "assert!(read().is_err())")
rule("MODEL-08", pack, "check_hosted_product",
     "self.digest()? != release || self.owner != owner ~ self.work_guard != WorkGuard::HostedTurnV1 ~ self.memory_review == Requirement::Required ~ self.context_review == Requirement::Required ~ pack.check_manifest(self.pack, target, Some((Storage::Embedded, weights)))? ~ let [entry] = pack.components.as_slice() else ~ entry.abi != ModelAbi::WorkStateV1 ~ entry.interface != ArtifactDigest::of(WORK_INTERFACE_V1) ~ entry.implementation != ArtifactDigest::of(source) ~ return Err(LinkError::Implementation)",
     product_test, "no downgrade to an unhosted consumer", "assert!(unsupported.check_hosted_product(", native)
rule("MODEL-09", entry, "run_compiled_work_product",
     "verify_embedded(artifact) ~ c.needs_enforced_launch() ~ admit_local_embedded_transport(embedded.transport, selected).is_err() ~ harw_agent_compiler::model_pack::assemble_hosted_product( ~ return denied ~ HomeChoice::Named(name) ~ build.compile(assembled.ir(), assembled.pack(), Storage::Embedded, assembled.weights()) ~ harw_home::set_named_home(name) ~ (input.host)(&embedded, &mut |round| ~ std::mem::replace(&mut attempted, true) ~ round.run(&embedded, product) ~ NativeWorkAdvice::Abstain ~ if reviewed { status } else { denied }",
     "compiled_entry_rejects_invalid_artifact_before_host", "invalid artifact never invokes host", "assert_eq!(code, std::process::ExitCode::from(2))", entry_tests)
rule("MODEL-10", "harw-cli/src/native_work_claim/turn/hosted.rs", "for_embedded",
     "ExecutableAgentIr::from(&embedded.ir).snapshot_id() ~ self.session.executable_snapshot_id() != Some(&snapshot) ~ existing.artifact.digest() != embedded.artifact.digest() ~ return None ~ self.embedded = Some(embedded.artifact.digest())",
     "release_substitution_refuses_bind_and_late_readback", "reject session switch, related turn test", "assert", entry_tests)
rule("MODEL-11", native, "harw_main_rs",
     'if let Some(product) = work ~ "native_work_claim::run_compiled_work_product", product.entry() ~ let registration = native_registration(spec) ~ format!(',
     product_test, "generate host-specific call", "assert!(main.contains(required)")
rule("UI-05", onboarding, "admission",
     "pin == app_pin ~ ContentDigest::of(manifest.as_bytes()).to_string() != pin ~ return Unavailable ~ serde_json::from_str::<Release>(manifest) ~ for (language, entry) in entries ~ !seen.insert(*entry.case_ref.as_bytes()) ~ verify_entry(&release, entry, language, text) != Verified ~ return Unavailable ~ selected = resource == text ~ if selected { Verified } else { Unavailable }",
     intro_test, "mismatched resource is unavailable", 'Some(&bytes), &pin, "en", "Changed"), Unavailable')
rule("UI-06", android+"FirstRunScreen.kt", "FirstRunScreen",
     "val intro = stringResource(R.string.onboarding_intro) ~ val pin = BuildConfig.ONBOARDING_RELEASE ~ checkOnboardingIntro(pin, locale, intro) ~ IntroAdmission.NOT_INSTALLED -> pin.isEmpty() ~ IntroAdmission.UNAVAILABLE -> false ~ IntroAdmission.VERIFIED -> pin.isNotEmpty() ~ if (allowed) Text(intro,",
     intro_test, "Compose guard, native policy test", "assert_eq!(admission(None, None, &pin,", onboarding)
rule("UI-07", android+"MainActivity.kt", "Workspace",
     "settingsRoute == null && cloudState.profile == null && !firstRunDone ~ else FirstRunScreen( ~ ready = ready,",
     intro_test, "onboarding caller, native policy test", "assert_eq!(admission(None, None, &pin,", onboarding)
rule("UI-08", onboarding, "check_onboarding_intro",
     "signed_admission(REVIEWED_PUBLIC_KEY, BUILD_SIGNATURE, BUILD_PIN, BUILD_MANIFEST, &app_pin, &locale, &resource)",
     intro_test, "bridge takes pins from build only", "assert_eq!(admission(Some(&pin), None,")
rule("WORK-08", "harw-plan-bridge/src/verify_exec.rs", "native_command_observation",
     "let trace = self.trace.as_ref()? ~ CommandExit::Exited(actual) = trace.exit ~ if actual == *expect_exit ~ let material = command_material( ~ material != trace.material ~ evidence.digest != Some(digest) ~ evidence.kind != infer_evidence_kind(cmd) ~ return None ~ step: native_command_step_digest(&self.step)?",
     "native_command_observation_requires_consistent_execution_and_digest", "reject inconsistent trace", "assert_ne!(g.evidence, f.evidence)")
rule("PY-04", pytool, "prepare",
     "check(input, &host.limits, host.environment)? ~ host.snapshot()? ~ host.adapters.for_plan(&checked)? ~ host.verify(&binding, &checked)? ~ Ok(Pending",
     "full_profile_pins_only_demanded_adapters_before_resolution", "reject partial registration", "assert!(matches!(partial.for_plan(", "harw-tool-python/src/tests.rs")
rule("PY-05", pytool, "freeze_for_review",
     "self.adapters.verify(&self.checked, &resolved)? ~ host.adapters.verify(&self.checked, &resolved)? ~ bind(self.checked, &self.binding.environment, resolved)? ~ host.verify(&self.binding, plan.checked())?",
     "replacing_both_registry_and_resolver_cannot_rebind_pending_plan", "reject substituted registry and resolver", "assert!(matches!(pinned.verify(&plan, &current), Err(Refusal::AdapterChanged)))", "harw-tool-python/src/tests.rs")

probe = "harw-agent-compiler/src/backend/runner.rs"
binding_test = "binding_needs_one_owner_target_version_and_protocol"
binding_obs = 'assert!(caps.binding_problem(true, true, "local").is_some())'
rule("HOST-09", probe, "binding_problem",
     "if !required ~ let owners = self.features.iter().filter( ~ label.as_str() == harw_agent_dsl::ir_v2::BOUND_AGENT_IR_CAPABILITY ~ owners != 1 || self.target != target || self.runner_version != HARW_VERSION ~ children && self.child_protocol.as_deref() != Some(CHILD_PROTOCOL)",
     binding_test, "refuse duplicate or stale bound runner", binding_obs)
rule("HOST-10", "harw-agent-compiler/src/backend/mod.rs", "build",
     "let bound = crate::artifact_out::requires_bound_runner(&bundle) ~ runner::probe_image(probe, &runner_bytes)? ~ problems.extend(capabilities.binding_problem( ~ if !problems.is_empty() ~ return Err(CompileError::RunnerIncompatible ~ append_to_executable(&runner_bytes, &compiled.artifact) ~ record.executable_digest = Some(harw_agent_artifact::ArtifactDigest::of(&bytes).to_hex()) ~ let make_current = executable && target == env.host_target ~ bin.install_package(&record, &bytes, executable, make_current, profile_to_install)?",
     binding_test, "incompatible runner must prevent linking", binding_obs, probe)
commands = "harw-agent-compiler/src/commands.rs"
rule("HOST-11", commands, "run_agent",
     "let bound = crate::artifact_out::requires_bound_runner(&bundle) ~ crate::backend::runner::probe_image(ctx.probe, &runner_bytes) ~ problems.extend(capabilities.binding_problem(bound, bundle.agents.len() > 1, &ctx.env.host_target)) ~ for id in bundle.agents.keys() ~ for tool in &ir.permissions.tools ~ if !problems.is_empty() ~ &CompileError::RunnerIncompatible ~ append_to_executable(&runner_bytes, &artifact) ~ command.status()",
     binding_test, "bare artifact requires compatible provider image", binding_obs, probe)
pin = "harw-agent-compiler/src/bin_dir.rs"
pin_test = "installed_binary_is_bound_to_the_full_image_and_target"
pin_obs = 'assert!(!bound(&built, b"swapped"))'
rule("HOST-12", pin, "matches_binary",
     "self.executable() ~ self.schema == BUILD_RECORD_SCHEMA ~ Some(local.file_blake3.as_str()) == self.executable_digest.as_deref() ~ self.schema == LEGACY_SCHEMA && self.local.is_none() ~ self.harw_version == crate::env::HARW_VERSION ~ self.target == target ~ self.definition_id == root ~ self.artifact_digest == artifact ~ self.executable_digest.as_deref() == Some(harw_agent_artifact::ArtifactDigest::of(bytes).to_hex().as_str())",
     pin_test, "reject image substitution", pin_obs)
rule("HOST-13", commands, "run_agent",
     'if bound || installed.as_ref().is_some_and( ~ if !installed.as_ref().is_some_and(|record| record.matches_binary( ~ &ctx.env.host_target, &bundle.header.root, &artifact.digest().to_hex(), &bytes ~ return CommandOutput::from_error(&CompileError::RunnerIncompatible ~ TempExecutable::create( ~ "harw-agent-bound", &bytes ~ std::process::Command::new(&executable)',
     pin_test, "execute only checked installed bytes when bound", pin_obs, pin)

rule("WORK-09", driver, "checked_run",
     "found.native_command_observation().is_some() ~ if bound ~ if matches!(step, VerificationStep::Command { .. }) ~ item.kind == harw_plan::EvidenceKind::Other ~ item.kind = harw_plan::EvidenceKind::VerifiedCommand ~ report.evidence.clear()",
     "generic_command_needs_a_verified_trace_and_expected_exit", "only verified commands promote Other", "assert_eq!(report.evidence[0].kind, EvidenceKind::VerifiedCommand)")
part = "harw-runtime/src/dream_run.rs"
rule("DREAM-06", part, "admit",
     "if trigger != DreamTrigger::Manual ~ knowledge_matches(context, &self.knowledge) ~ matches!(&origin, harw_knowledge::KnowledgeOrigin::Project(_)) ~ self.knowledge.write_origin() == &origin ~ self.jobs.as_ref().is_some_and(|jobs| ledger_matches(context, jobs)) ~ if !own_stores ~ return Err(refused(",
     "a_part_dream_runs_by_hand_only_and_stays_in_the_part", "no project reflection without own ledger and origin", "assert!(without_ledger.admit(DreamTrigger::Manual).is_err())")
rule("DREAM-07", dream, "run_dream",
     "let prompt = dream_prompt(request.trigger, request.transcript_context, ~ LedgerJob::admit(jobs, &work_id, &request, &prompt) ~ execute(reasoner, &request, &work_id, ledger.as_ref(), &prompt, started).await",
     "a_structured_run_writes_report_sidecar_ledger_and_state", "admit and reflect on one frozen prompt", "assert_eq!(data, outcome.data)")
rule("DREAM-08", dream, "admit",
     'ContentDigest::of_domain_stream("harw.dream.input.v2" ~ request.knowledge.root(), request.knowledge.write_origin(), jobs.root() ~ request.transcript_context, prompt, request.trigger.label(), now, work_id ~ settings.budget_tokens, settings.max_wall ~ "input_digest": input_digest',
     "dream_effects_require_the_exact_live_admission", "bind context and limits in admission", "assert!(job.with_current(effect).is_err())")
rule("DREAM-09", dream, "diary_section",
     "let filter = crate::diary::operator_origins(store) ~ diary::read_day_entries_from_origins(store, &agent, date, &filter) ~ for entry in day.entries ~ if entry.trigger == DiaryTrigger::DreamReflection ~ continue ~ lines.push(",
     "project_preview_omits_unlabelled_foreign_and_private_agent_entries", "exclude unknown, foreign and recursive inputs", 'assert!(!prompt.contains("foreign-entry"))')

rule("GRANT-03", "harw-core/src/child_controller.rs", "backend_rights",
     'parent_sandbox.workspace() == child_sandbox.workspace() ~ let live_workspace = workspace && !self.lineage_in_plan_mode(&manager, child) ~ context.organizational_role == harw_agent_dsl::roles::AgentRoleId::ChildOrchestrator ~ self.parent_rights(&manager, parent, false) ~ relay && session.pass_on_tools().contains(name) ~ delegable.is_tool_enabled(&tool) ~ scope.workspace() == child_sandbox.workspace() ~ scope.permissions().contains(permission) ~ let onward_write = may_relay("fs.write", Permission::WriteWorkspace) ~ let onward_edit = may_relay("fs.edit", Permission::WriteWorkspace) ~ let onward_process = child_sandbox.permissions().contains(Permission::ExecuteProcess) ~ may_relay("shell.exec", Permission::ExecuteProcess) ~ let write = live_workspace && granted(Permission::WriteWorkspace) ~ let shell = live_workspace && granted(Permission::ExecuteProcess) ~ write_workspace:',
     "backend_rights_follow_the_grants_of_the_worker", "worker grants never relay", "assert!(!rights.onward_write)", "harw-core/src/child_controller/tests/temporary_grants.rs")
rule("GRANT-04", embedded, "with_assignment_tools",
     'if self.assignment.len() > 1 ~ if grants.contains(name) && self.may_pass_tool(name) ~ relay.tools.insert(name.to_owned()) ~ self.assigned_process = true ~ relay.shell = true ~ relay.write = true ~ relay.tools.remove(name) ~ self.rights = self.rights.intersect(&rights).consistent_tools() ~ self.delegable = self.delegable.intersect(&relay).consistent_tools()',
     assignment, "assigned relay cannot execute the write", 'assert!(!relay.rights().tools.contains("fs.write"))')
rule("GRANT-05", assembly, "build",
     'let mut delegation_context = spawn_context.clone() ~ spec.entry == EntryKind::CompiledAgent ~ spec.child_backend.is_some() ~ sandbox.write_scope().is_workspace() ~ scope.permissions.contains(permission) && scope.write_scope.is_workspace() ~ embedded.may_pass_write() && !embedded.rights().write ~ permits(WriteWorkspace) ~ embedded.has_assigned_process() && !embedded.rights().shell ~ permits(ExecuteProcess) ~ delegation_context.sandbox = SandboxSpec::from_resolved_with_network( ~ sandbox.workspace().clone() ~ build_spawner( ~ spawn_context: &delegation_context',
     assignment, "separate ceiling in managed spawner, test covers inherited rights", "assert!(relay.may_pass_write())", embedded)
rule("GRANT-06", backend, "run_job_managed",
     "match bind_assignment(parent, &mut spec) ~ if assignment.is_some() ~ edge.onward_write ~ backend.workspace_root.is_none() || spec.rights.write_workspace != backend.workspace_root ~ return failed_outcome( ~ backend.spawner.command_for(&spec.agent_id)",
     assignment, "refuse unbound workspace before launch, test covers inherited rights", "assert!(!denied.may_pass_write())", embedded)

rule("GRANT-07", "harw-agent-runner/src/child.rs", "run_child_async",
     'if !wait_for_handoff && !mode_received ~ "Mode must precede assigned Task" ~ if mode_received ~ "duplicate Mode" ~ mode_received = true ~ selected.with_assignment_tools(rights, &relay)',
     "assigned_child_requires_one_explicit_mode", "reject missing or repeated mode", 'assert_eq!(error["type"], "error")', "harw-agent-runner/tests/e2e_compiled_agent.rs")
rule("GRANT-08", backend, "bind_assignment",
     'let selected = parent.for_agent(&link.id) ~ live.write &= limit.write ~ onward_write: spec.live_mode && live.onward_write && selected.may_pass_tool("fs.write") ~ onward_edit: spec.live_mode && live.onward_edit && selected.may_pass_tool("fs.edit") ~ onward_process: spec.live_mode && live.onward_process && selected.may_pass_tool("shell.exec")',
     assignment, "a write relay requires both admitted controllers", "assert!(!no_relay.may_pass_write())", embedded)

# P7. Inventory is not launch authority, activation must revalidate the lease.
claimed = "harw-native-model-bridge/src/work_state/claimed.rs"
revoked = "revoked_fence_after_hash_never_enters_constructor"
rule("FACTORY-01", claimed, "bind_work",
     "self.resolve(id, abi, expected.interface)? ~ self.registered_interface(id, abi)? ~ ContentDigest::of(weights) != expected.weights ~ return Err(RegistryError::InvalidPin) ~ Ok(WorkActivation",
     "substituted_package_scope_or_unavailable_product_never_publishes", "bind the installed interface and actual weights", "assert_eq!", entry_tests)
rule("FACTORY-02", claimed, "activate",
     "model.start(self.expected, self.interface, self.weights, scope, |package| ~ live()? ~ let engine = (self.factory)(package)? ~ live()? ~ Ok(engine) ~ model.ready_package(scope)? != self.expected ~ model.stop()? ~ return Err(Error::PackageMismatch)",
     "revoked_constructor_drops_engine_before_publication", "revoked constructor cannot publish", "assert_eq!(DROPS.load(Ordering::SeqCst), 1)", entry_tests)
rule("FACTORY-03", "harw-cli/src/native_work_claim.rs", "model_for",
     "Model::start_checked(input, plan, read, |scope, live| ~ self.product.load(scope, || ~ live().map_err ~ self.model.set(model) ~ self.check_open()?",
     revoked, "refuse stale admission after hash", "assert_eq!(result, Err(WorkRefusal::Stale))", entry_tests)
rule("FACTORY-04", entry, "run_compiled_work_product",
     "harw_agent_compiler::model_pack::assemble_hosted_product( ~ return denied ~ build.compile(assembled.ir(), assembled.pack(), Storage::Embedded, assembled.weights()) ~ harw_home::set_named_home(name) ~ (input.host)(&embedded, &mut |round| ~ std::mem::replace(&mut attempted, true) ~ round.run(&embedded, product) ~ NativeWorkAdvice::Abstain ~ if reviewed { status } else { denied }",
     "compiled_host_cannot_ignore_restarted_control", "host cannot assert success after refusal", "assert_eq!(code, std::process::ExitCode::from(2))", entry_tests)
discovery = "harw-core/src/child_backend/discovery.rs"
absent = "absent_service_is_not_denial_or_implicit_local_execution"
rule("ROUTE-01", assembly, "build",
     "spec.entry == EntryKind::CompiledAgent ~ !entry.children.is_empty() ~ resolve( ~ agent.root_ir().binary.child_execution ~ spawner_policy == SpawnerPolicy::BuiltinRoles ~ assignment: agent.assignment() ~ block.recovery() ~ build_spawner(",
     absent, "probe required children before assembly", "assert_eq!(resolve(Job, true, None, p), Err(Block::Absent))", discovery)
rule("ROUTE-02", discovery, "resolve",
     "if !enabled ~ return Err(Block::Disabled) ~ return Err(Block::Unknown) ~ (ChildExecution::InProcess, Some(_)) => Err(Block::Denied) ~ (ChildExecution::Job, None) => Err(Block::Absent) ~ backend.discover_job(parent)? ~ Ok(Route::Managed)",
     absent, "no implicit local fallback", "assert_eq!(error.recovery(), recovery)")
rule("ROUTE-03", backend, "discover_job",
     "self.parent.as_ref().ok_or(JobBlock::Unknown)? ~ expected.assignment != parent.assignment() ~ return Err(JobBlock::Denied) ~ self.job_manager.as_ref().ok_or(JobBlock::Unavailable)? ~ manager.check_capacity() ~ JobError::Capacity { max } ~ Err(JobBlock::Limit { max })",
     absent, "probe refusal retained by resolver", "assert_eq!(resolve(Job, true, Some(&Probe(Err(error))), p), Err(error))", discovery)
rule("ROUTE-04", backend, "run_job_managed",
     "start_piped_launch_with_origin( ~ Err(harw_tool_job::JobError::Capacity { max }) ~ return not_started(JobBlock::Limit { max })",
     "capacity_is_a_typed_non_result", "admission race never produces success", "assert!(!blocked.status.is_success())")
grant_call = "harw-core/src/delegation_grants.rs"
rule("GRANT-09", dsl, "lower_delegation",
     'cx.opt_str(table, name, "grant_distribution") ~ and_then(GrantDistribution::require_worker_only) ~ cx.report(&codes::PARSE_OUT_OF_RANGE ~ !GrantDistribution::transferable(tool) ~ cx.report(&codes::PARSE_OUT_OF_RANGE',
     "derived_grants_cannot_hide_inside_pass_on_tools", "reject unsupported grant distribution", "assert!(run(&files)?.has_errors()", "harw-agent-dsl/tests/diagnostic_codes.rs")
rule("GRANT-10", grant_call, "parse",
     "RawGrantCall::deserialize(arguments) ~ raw.distribution.require_worker_only()? ~ !GrantDistribution::transferable(tool) ~ return Err( ~ distribution: raw.distribution",
     "cannot_delegate_the_ability_to_grant", "reject administration, null and derived grants", "assert!(GrantCall::parse(&args).is_err())")
rule("GRANT-11", grant, "checked_grant",
     "call.distribution.require_worker_only()? ~ &receiver == giver ~ self.grant_path(giver, &running).ok_or_else(unknown)? ~ self.root_assistant_grants( ~ call.wanted(recorded.as_ref())? ~ .permission_of(tool)",
     "cannot_delegate_the_ability_to_grant", "recheck on both sides of approval, parser test", "assert!(GrantCall::parse(&valid).is_ok())", grant_call)
signed = "release_cannot_enroll_itself_or_swap_an_unselected_locale"
rule("UI-09", onboarding, "signed_admission",
     "signature.is_none() && app_pin.is_empty() ~ return NotInstalled ~ (root, signature, manifest, pin) ~ return Unavailable ~ expected != app_pin ~ ML_DSA_65_SIGNATURE_LEN ~ hex::decode(proof) ~ [DOMAIN, bytes.as_bytes()].concat() ~ UnparsedPublicKey::new(&ML_DSA_65, key.as_slice()).verify(&message, &proof).is_err() ~ return Unavailable ~ admission(pin, manifest, app_pin, locale, resource)",
     signed, "reject altered release even under a new package digest", "assert_eq!(check(None, Some(&proof), &original), Unavailable)")
rule("UI-10", onboarding, "verify_entry",
     'entry.source != source ~ entry.receipt.verdict != "accepted" ~ entry.receipt.checker != release.checker ~ publish(&owner, &source, Some(&declaration)).is_err() || render(&owner, &envelope).is_err() ~ return Unavailable ~ Verified',
     signed, "reject abstaining sibling locale", "assert_eq!(check(Some(&key), Some(&sign(&changed)), &changed), Unavailable)")
publication = "harw-ops/src/dream_run/publication.rs"
replay = "recovery_projects_only_committed_dreams_and_preserves_review"
rule("LEDGER-01", publication, "publish",
     "jobs.get( ~ pending.check_commit(store, jobs, &row)? ~ store.project_committed_dream( ~ read_report_data( ~ stored.as_ref().map(DreamReportData::original).as_ref() != Some(&pending.data) ~ return Err(",
     replay, "pending projections fail before commit", "assert!(publication::publish(&store, &jobs, &pending).is_err())", dream)
rule("LEDGER-02", publication, "check_commit",
     "self.check_identity(store, jobs, row)? ~ self.outcome(row)? ~ row.job.state != JobState::Completed ~ row.revision != 1 ~ row.lease_epoch != 1 ~ row.cancellation.is_some() ~ c.outcome == expected ~ c.completed_at == row.job.updated_at ~ return Err(",
     replay, "reject a mismatched completion", "assert!(publication::verify_review(&store, &jobs, &data).is_err())", dream)
rule("LEDGER-03", "harw-ops/src/dream.rs", "run_review_bound",
     'verify_review(store, jobs, &data) ~ preflight_review(store, env, &suggestion)? ~ begin_review(store, &data, &suggestion.id) ~ accept(env, &claim) ~ claim.finish(&note)',
     "changed_sidecar_cannot_reach_the_review_sink", "no promotion from altered report", "assert!(env.review(")
pyapproval = "harw-runtime/src/approval.rs"
pytest = "missing_python_owner_denies_before_mode_rules_or_classifier"
rule("PY-06", pyapproval, "review",
     'harw_tools::discovery::execution_owner_missing(name) ~ return Box::pin(async ~ ApprovalDecision::Deny( ~ self.0.review(call)',
     pytest, "no generic Python approval", "block_on(policy.review(&call(name)))?")
rule("PY-07", pyapproval, "handlers_with_default",
     "if with_default ~ handlers.push(Arc::new(RuntimeDefaultPolicy(Arc::clone(&self.default))))",
     pytest, "install on ordinary policy chain", "ApprovalDecision::Deny(_)")
rule("PY-08", pytool, "release",
     "self.stop.is_none() ~ self.preview(host, current)? ~ host.approvals.pending( ~ self.check_request_route( ~ host.approvals.resolution( ~ with_session_revision( ~ check_stop(self.stop.as_ref())? ~ check_stop(host.context.cancel())? ~ now >= expires ~ Err(Refusal::ExecutionUnavailable)",
     "release_rechecks_process_authority_and_original_turn_cancellation", "no approval consumption after cancellation", "assert!(host.approvals.resolution(&record.session, &record.request).unwrap().is_none())", "harw-tool-python/src/tests.rs")
wiring = "harw-runtime/src/job_wiring.rs"
chain = "job_control_requires_an_unbroken_chain_to_the_bound_root"
rule("STOP-01", wiring, "ancestors",
     "self.binding.get() ~ return Vec::new() ~ comms.verified_job_ancestors(session, root, MAX_LINEAGE_HOPS)",
     chain, "no inferred control root", "assert!(comms.verified_job_ancestors(&worker, &root, 1).is_empty())")
rule("STOP-02", "harw-core/src/child_comms.rs", "verified_job_ancestors",
     "let state = self.state() ~ for _ in 0..max_hops ~ if !seen.insert(cursor.as_str()) ~ state.journals.get(cursor.as_str()) ~ !journal.running ~ if &journal.parent == root ~ return chain ~ Vec::new()",
     chain, "reject partial job ancestry", "assert!(comms.verified_job_ancestors(&worker, &root, 1).is_empty())", wiring)
writer = "harw-tool-fs/src/write.rs"
stopped = "publication_rejects_stop_and_replaced_parent_or_target"
rule("STOP-03", writer, "publish_workspace_file",
     "check_file_publication(ctx, relative) ~ Workspace::open_strict( ~ (live.dev(), live.ino()) != (held.dev(), held.ino()) ~ identity(old) != identity(&now) ~ authorize() ~ verify()? ~ write_atomic_at_checked( ~ AtomicWriteOptions::with_mode(mode), verify, ~ AtomicWriteOutcome::DurabilityUncertain(error)",
     stopped, "recheck cancellation and identity before rename", "assert!(publish_workspace_file(&active, relative, &parent, Some(&current)")
rule("STOP-04", writer, "write_file", "match publish_workspace_file(",
     stopped, "write uses checked publication", "assert!(publish_workspace_file(&restarted, relative, &parent, Some(&current)")
rule("STOP-05", "harw-tool-fs/src/edit.rs", "edit_file", "if let Err(err) = publish_workspace_file(",
     stopped, "edit uses checked publication", "assert!(publish_workspace_file(&active, relative, &parent, Some(&before)", writer)

goal_op = "harw-ops/src/goal.rs"
no_job = "a_valid_driver_marker_without_terminal_job_cannot_close_the_goal"
no_job_assert = "assert!(super::require_driver_completion(&op, &goal).is_err())"
rule("LEDGER-04", goal_op, "require_driver_completion",
     "verified_batch(goal) ~ get_bound_workspace_job( ~ JobOutcome::Succeeded ~ row.job.state != JobState::Completed ~ row.lease_epoch != batch.epoch ~ batch.scope != ~ input.goal_id != goal.id.as_str() ~ !batch.matches_result( ~ return Err(refused())",
     no_job, "a marker cannot replace a completed job", no_job_assert)
rule("LEDGER-05", goal_op, "set_status",
     "require_driver_completion(ctx, &goal)? ~ apply_at(",
     no_job, "consumer checks job before goal transition", no_job_assert)
rule("LEDGER-06", driver, "execute_work_driver_claim",
     'run_target_rounds( ~ harw_plan::goal::verified_batch( ~ result["verification"] = marker ~ batch.matches_result( ~ ledger.finish(outcome).await',
     no_job, "producer checks marker before completion, consumer negative test", no_job_assert, goal_op)
rule("GRANT-12", "harw-core/src/turn_loop/mod.rs", "review_grant_call",
     "call.name.as_str() != AGENT_GRANT_TOOL ~ ApprovalDecision::Allow => ApprovalDecision::AskUser(harw_types::ItemId::new()) ~ DodTaintPolicy::ask_answerable( ~ spawner.review_grant(session.id(), &call.id, &call.arguments) ~ !crate::dod_taint::note_session_question(session, &call.id, question)",
     "full_mode_waits_for_the_exact_grant_answer", "no full-mode consent", "assert_eq!(awaited_call(&outcome), Some(&id))", "harw-core/src/turn_loop/tests/mod.rs")
rule("GRANT-13", grant, "activate_grant",
     "take_prepared(giver, call_id, now) ~ if prepared.approved { GrantApproval::User } else { return Err(Self::reject( ~ checked_grant(giver, &prepared.call, now) ~ !prepared.checked.covers(&checked) ~ self.grants.activate(",
     "full_mode_never_substitutes_for_approval_of_this_grant", "explicit one-shot approval", "refusal(activate(&review(None)?))?", "harw-core/src/child_controller/tests/temporary_grants.rs")
rule("ROUTE-05", "harw-cli/src/gateway/embedded/children.rs", "discover_job",
     "parent.image != self.image ~ parent.assignment != self.assignment.as_slice() ~ !self.selection.current() ~ return Err(Block::Denied) ~ Ok(())",
     "job_probe_rejects_reassigned_remote_owner", "remote selection must still own the exact route", "assert_eq!(backend.discover_job(parent), Err(Block::Denied))")
rule("GRANT-14", grant, "checked_grant",
     "let scope: Vec<String> = if rights.workers.is_empty() ~ startable(name) && self.detached_work_refusal(name).is_none() ~ if scope.is_empty() ~ return Err( ~ rights.workers = scope.into_iter().collect() ~ Ok(CheckedGrant",
     "a_worker_with_a_grant_never_starts_detached_work", "freeze all recipients before consent", 'assert!(!scope.contains("runner"))', "harw-core/src/child_controller/tests/temporary_grants.rs")
rule("GRANT-15", grant_call, "offers",
     "!self.ended ~ &self.receiver == facts.receiver ~ &self.giver == facts.root ~ self.uses_left != Some(0) ~ self.end.is_none_or(|end| now < end) ~ && self.rights.workers.contains(facts.worker)",
     "a_worker_with_a_grant_never_starts_detached_work", "worker cannot join after consent", 'assert!(scope.contains("builder"))', "harw-core/src/child_controller/tests/temporary_grants.rs")
rule("STOP-06", "harw-tools/src/sandbox_guard.rs", "check_file_publication",
     "ctx.cancel().is_some_and(|stop| stop.is_cancelled()) ~ Err(FileWriteRefusal::Cancelled) ~ !sandbox.permissions().contains(Permission::WriteWorkspace) ~ !scope.allows_path(relative_path) ~ Err(FileWriteRefusal::OutsideScope) ~ if !scope.is_workspace() ~ Err(FileWriteRefusal::IsolatedWriterUnavailable)",
     "publication_distinguishes_denial_unavailable_isolation_and_stop", "no fallback from exact scope", "assert_eq!(check_file_publication(&scoped, owned), Err(FileWriteRefusal::IsolatedWriterUnavailable))")
rule("LEDGER-07", "harw-ops/src/dream.rs", "run",
     "check_run(ctx, &*launcher)? ~ ctx.service::<Arc<JobStore>>() ~ scope.owns_ledger(jobs) ~ .launch(DreamTrigger::Manual) ~ project_memory::resolve_learnable(ctx)? ~ publication::verify_launch(&store, jobs, &outcome) ~ publish_knowledge(ctx, AREA_DREAM",
     "the_op_runs_via_the_launcher_and_publishes_a_knowledge_event", "event after bound launch", 'assert_eq!(data["run"]["suggestions"], 6)')
rule("LEDGER-08", publication, "recover",
     "load(store)? ~ jobs.get( ~ pending.check_identity(store, jobs, &row)? ~ !current ~ match row.job.state ~ JobState::Completed => ~ publish(store, jobs, &pending)? ~ update_scheduler_state( ~ clear(store)",
     replay, "locked recovery checks the same owner and terminal row", "publication::recover(&req)", dream)
rule("LEDGER-09", "harw-ops/src/project_memory.rs", "owns_ledger",
     'if self.is_isolated() ~ return self.layout().is_some_and(|layout| jobs.root() == layout.root.join("jobs")) ~ jobs.root() == self.home.profile_dir.join("jobs")',
     "an_isolated_run_needs_a_launcher_for_its_own_store", "refuse nested ledger before launch", "assert_eq!(launcher.launches.load(", "harw-ops/src/dream.rs")
rule("LEDGER-10", "harw-runtime/src/project_memory.rs", "ledger_matches",
     'job_store_root(context).is_some_and(|root| jobs.root() == root.join("jobs"))',
     "an_isolated_project_uses_only_its_own_stores", "runtime enforces exact store", 'assert!(!ledger_matches(&context, &JobStore::new(&part.join("knowledge"))))')
# P8. Trace the admission, dispatch and evidence boundaries independently.
session = "harw-core/src/session.rs"
discovery = "harw-core/src/turn_loop/discovery.rs"
inventory = "inventory_preserves_missing_required_optional_and_pass_only_edges"
described = "discovery_reveals_full_schema_only_after_success_and_only_when_requested"
turn_tests = "harw-core/src/turn_loop/tests/mod.rs"
rule("TOOLS-03", session, "tool_binding",
     "execution_owner_missing(tool) ~ Binding::Unavailable ~ registry.tool_providers() ~ provider.executor(&name).is_some() ~ !provider.tool_source_is_current() ~ Binding::Stale ~ if advertised == 0 ~ Binding::MissingDescriptor ~ advertised != 1 || owners != 0 ~ Binding::Ambiguous ~ if !executable ~ Binding::MissingExecutor ~ owners += 1 ~ if owners == 1 { Binding::Bound } else { Binding::NotRegistered }",
     inventory, "no registered owner is not an execution right", "assert_eq!(read.binding, Binding::NotRegistered)")
rule("TOOLS-04", session, "with_executable_agent_ir",
     "self.tool_requirements.clear() ~ executable.tool_surface().admitted() ~ Requirement::Optional ~ executable.selection().into_iter().flat_map(|s| &s.requires) ~ Requirement::Required ~ executable.tool_surface().forbidden() ~ Requirement::Forbidden ~ self.executable_snapshot_id = Some(executable.snapshot_id())",
     inventory, "retain obligations separately", "assert_eq!(read.requirement, Requirement::Required)")
rule("TOOLS-05", session, "capability_inventory",
     "self.tool_requirements.keys() ~ names.extend(self.pass_on_tools.iter().cloned()) ~ provider.tools() ~ tool_binding(self.registry(), &name) ~ Requirement::Forbidden ~ Gate::Excluded ~ self.invocation_gate(alias.unwrap_or(&name)) ~ self.delegation_gate(&tool, alias.is_some(), &ceiling) ~ issue_derived: Gate::MissingOwner",
     inventory, "no implicit supervisor grant", "assert_eq!(write.issue_derived, Gate::MissingOwner)")
rule("TOOLS-06", discovery, "prepare_model_catalog",
     "collect_callable_tool_catalog(session, session.compact_tool_schemas())? ~ for name in session.required_tools() ~ crate::session::tool_binding(session.registry(), name) ~ if binding == harw_tools::discovery::Binding::GeneratedPending ~ continue ~ !catalog.iter().any(|tool| tool.full.name() == name ~ tool.invocation(session) == harw_tools::discovery::Gate::CheckAtDispatch ~ binding != harw_tools::discovery::Binding::Bound ~ return Err(crate::CoreError::TurnRejected",
     "compiled_calls_keep_explicit_values_and_require_a_live_owner", "refuse missing required tool", 'assert!(super::discovery::prepare_model_catalog(&bound(&["fs.read"])).is_err())', turn_tests)
rule("TOOLS-07", discovery, "page",
     "catalog_revision(session, &catalog) ~ describe_matches(&pages) ~ capability(session, &catalog, revision, spec) ~ ToolDiscoveryResponse::Unavailable ~ ToolDiscoveryBatch { results, described_tools, capabilities, ~ ToolDiscoveryPage { tools: page.names(), next_cursor: page.next_cursor, described_tools, capabilities,",
     described, "same catalog as descriptions", 'assert_eq!(capability["name"], "fs.read")', turn_tests)
rule("TOOLS-08", discovery, "capability",
     "session.tool_requirement(name) ~ requirement == Requirement::Forbidden ~ !tool.source.tool_source_is_current() ~ tool.source.executor(&function.name).is_none() ~ tool_binding(session.registry(), name) ~ missing || binding != Binding::Bound ~ session.delegation_gate(&function.name, alias.is_some(), &session.delegable()) ~ let invocation = tool.invocation(session) ~ !matches!(invocation, Gate::CheckAtDispatch | Gate::Unknown) ~ session.executable_snapshot_id() ~ revision.to_string() ~ tool.descriptor_digest()? ~ issue_derived: Gate::MissingOwner ~ outcome: Observation::InventoryOnly",
     described, "no permit from discovery", 'assert_eq!(capability["outcome"], "inventory_only")', turn_tests)
rule("TOOLS-09", "harw-ops/src/tool_index_op.rs", "tool_discover",
     "ctx.service::<ToolDiscoveryResponse>() ~ serde_json::to_string(page) ~ serde_json::to_string(batch) ~ OpError::NotAvailable( ~ Ok(OpOutput",
     described, "wire serialization, page fixture", 'assert!(capability["catalog_revision"].is_string())', turn_tests)
rule("PY-09", "harw-tools/src/discovery.rs", "execution_owner_missing",
     'unbound_family(name).is_some()', pytest, "deny entire missing namespace", "block_on(policy.review(&call(name)))?", pyapproval)
root_budget = "harw-runtime/src/budget.rs"
cap = "embedded_tool_limit_is_not_a_round_multiplier"
rule("BUDGET-01", root_budget, "for_embedded",
     "max_tool_calls: match (base.max_tool_calls, budget.max_tool_calls) ~ max_model_rounds: budget.max_tool_calls",
     cap, "retain cap separately", "assert_eq!(root.max_tool_calls, Some(cap))")
rule("BUDGET-02", assembly, "from_root_budget",
     "budget.max_model_rounds.saturating_mul(TOOL_CALLS_PER_ROUND) ~ match budget.max_tool_calls ~ Some(cap) if cap < derived => cap ~ max_tool_calls: calls",
     cap, "one remains one", "assert_eq!(limits.max_tool_calls, cap)", root_budget)
rule("BUDGET-03", assembly, "new_root_session",
     "with_default_turn_limits(self.turn_limits.to_core()) ~ session.with_executable_agent_ir(ir)",
     cap, "session applies derived limits, budget fixture", "assert!(limits.max_tool_calls <= cap)", root_budget)
rule("LEDGER-11", "harw-knowledge/src/dream.rs", "transition",
     "KnowledgeLock::for_target(&path)? ~ read_report_data( ~ &data != expected ~ barrier.try_exists()? ~ write_atomic(&barrier, ~ persist_review(store, &data)?",
     "reservation_refuses_concurrent_rejection_and_rolled_back_sidecar", "no action after sidecar rollback", "assert!(read_report_data(&store, &date, id).is_err())")
rule("LEDGER-12", "harw-knowledge/src/diary.rs", "record_reviewed_reflection",
     "reflection_agent( ~ claim.source() ~ claim.take_diary_attempt()? ~ record_dream_reflection( ~ read_day_entries( ~ !day.structured ~ claim.confirm_diary()",
     "interrupted_diary_review_cannot_repeat_or_turn_into_rejection", "no automatic retry on uncertain effect", "assert_eq!(day.entries.len(), 1)", "harw-ops/src/dream.rs")
rule("LEDGER-13", "harw-plan/src/goal.rs", "completion_supported",
     "coherent_command_expectations( ~ command_receipt_locator(cmd, *expect_exit)",
     "a_command_receipt_cannot_prove_a_different_exit", "do not conflate expected exits", "assert!(!completion_supported(&goal, &goal.evidence))")
rule("LEDGER-14", "harw-plan-bridge/src/work_driver.rs", "decide_inner",
     "!harw_plan::goal::completion_supported(input.goal, &input.goal.evidence) ~ WorkDriveStep::Escalate ~ WorkDriveStep::ProposeAchieved",
     "a_green_projection_cannot_reuse_another_expected_exit", "escalate inconsistent completion", "assert!(matches!(only_step(&fx.decide())?, WorkDriveStep::Escalate")
rule("ROLE-01", driver, "resolve",
     'roster.entry(name) ~ entry.role == AgentRoleId::Worker ~ &entry.ir.permissions ~ granted_for_capabilities( ~ &entry.profile.required_permissions() ~ Some(&manifest.tools) ~ !rights.contains(ReadWorkspace) ~ entry.profile == RegistryProfile::WorkspaceEdit ~ admits("fs.write") ~ rights.contains(WriteWorkspace)',
     "shipped_worker_profile_is_bound_to_the_exact_approved_role", "exact writer assignment", "assert_eq!(writer.writes(&request), Ok(true))")
rule("ROLE-02", "harw-cli/src/job_worker_work_driver_plan.rs", "drive_round",
     "!ports.workers.admits_candidate_writer(&role) ~ execute_wave(",
     "plan_only_refuses_a_substituted_writer_before_dispatch", "reject substituted writer", "assert!(fakes.spawner.calls()?.is_empty())", driver)
rule("ROLE-03", "harw-cli/src/job_worker_work_driver_writer.rs", "run",
     "!spawner.admits_candidate_writer(&request.role) ~ !spawner.personal_worker.writes(request)? ~ restrict_collection_worker_paths( ~ ReadWorkspace",
     "isolated_model_stages_candidate_under_real_parent_permit_without_ambient_context", "staging only", 'assert_eq!(manifest["replacements"], 1)')
kanban = "harw-cli/src/job_worker_kanban.rs"
card = "kanban_risk_and_a_stale_task_never_authorize_writes"
rule("ROLE-04", kanban, "card_worker",
     "is_orchestrator_role(role) ~ profile_for_role(role)? ~ role_access(role) ~ RoleAccess::ReadOnly ~ RoleAccess::Write ~ RegistryProfile::WorkspaceEdit ~ _ => return None",
     card, "deny unknown and host", "assert!(card_worker(role).is_none()")
rule("ROLE-05", kanban, "execute_kanban_claim",
     "check_claim_fence(&claim) ~ card_worker(&card.role) ~ approval_matches(approval, &claim, &card, &card_notes) ~ assemble_job_turn( ~ approval_matches(&approval, &claim, &live, &notes) ~ job_store.get_approval(&work_id) ~ return blocked(BlockKind::AwaitingApproval)",
     card, "rebind task after assembly, changed card fixture", "assert_ne!(binding(&card, &notes)?, first)")
rule("ROLE-06", kanban, "approval_matches",
     "harw_ops::kanban::approval_binding( ~ approval.work_id == claim.token.work_id ~ card.record.work_id.as_ref() == Some(&approval.work_id) ~ approval.unblocked_lease_epoch.and_then(|n| n.checked_add(1)) == Some(claim.token.epoch) ~ claim.scope.submitter() == &approval.approved_by ~ binding == expected",
     card, "exact submitter and epoch, changed task fixture", "assert_ne!(binding(&card, &CardNotes::default())?, first)")
children = "harw-runtime/src/children.rs"
wave = "roster_wave_keeps_relay_separate_from_assigned_writer"
controller = "harw-core/src/child_controller.rs"
rule("WAVE-01", children, "wave_reducer_id",
     "custom_agents.get(role) ~ wiring.ir.specialization != role ~ wiring.ir.role == AgentRoleId::Worker && wiring.profile == RegistryProfile::WorkspaceEdit ~ AgentRoleId::ChildOrchestrator ~ wiring.ir.spawn.pass_on_tools ~ DelegateWavePolicy::ROSTER_REDUCER",
     wave, "recognize exact registered worker", "assert_eq!(wave_reducer_id(&factory.custom_agents, WORKER), marker)")
rule("WAVE-02", children, "wave_execution_ceiling",
     "wave_reducer_id(&self.custom_agents, role)? ~ self.executable_agent_ir(role)? ~ self.registry_profile_for(role)? ~ ExecutableAgentIr::from(wiring.ir.as_ref()).snapshot_id() != ir.snapshot_id() ~ return None ~ self.granted_for(role, profile) ~ supervisor && ir.tool_surface().admitted()",
     wave, "separate supervisor ceiling", "assert!(relay.permissions().contains(Permission::WriteWorkspace))")
rule("WAVE-03", "harw-core-bridge/src/delegate_wave.rs", "delegate_wave",
     "DelegateWavePolicy::ROSTER_REDUCER ~ spawner.wave_execution_ceiling(&target.name) ~ unsuitable.insert( ~ continue ~ wave_permission_refusal(target, &ceiling) ~ delegable.retain(",
     "roster_wave_marker_cannot_replace_a_registered_profile", "missing roster profile cannot dispatch", "assert!(tree.requests().is_empty())")
rule("WAVE-04", "harw-core-bridge/src/agent_tool.rs", "run_fanout_slot",
     "if shared.roster ~ shared.spawner.spawn_wave_child_guarded( ~ shared.spawner.spawn_child_guarded(",
     wave, "route to guarded child, controller fixture", "spawner.spawn_wave_child_guarded(LEAD, input, sandbox)", children)
rule("WAVE-05", controller, "admit_inner",
     "self.wave_execution_ceiling(role_name) ~ !self.lineage_in_plan_mode(&manager, &input.parent_session_id) ~ ir.spawn_contract().pass_on_tools() ~ relay.insert(permission) ~ clamp_roster_wave(&sandbox, ir, &execution, &parent_activation, &relay) ~ child_session.narrow_base_activation(&parent_activation) ~ self.uncallable_required_tool(role_name, child_session)",
     wave, "clamp on admission", "assert!(!session.activation().is_tool_enabled(", children)
rule("WAVE-06", controller, "clamp_roster_wave",
     "execution.iter().filter( ~ surface.admitted().iter().any( ~ !surface.forbidden().contains(name) ~ granted.is_tool_enabled( ~ own.chain(relay.iter().copied()) ~ sandbox.restrict(&request)",
     wave, "relay cannot activate parent execution", "assert!(!session.activation().is_tool_enabled(", children)
rule("WAVE-07", "harw-core/src/child_controller/delegation_rights.rs", "uncallable_required_tool",
     "self.target_requirements(target) ~ served_tools(child) ~ crate::session::tool_binding(child.registry(), tool) ~ Binding::GeneratedPending => false ~ Binding::Bound => !served.contains(tool) ~ _ => true ~ missing || !child.activation().is_tool_enabled(",
     wave, "live registry after admission, worker fixture", "assert!(relay.permissions().contains(Permission::WriteWorkspace))", children)
skill_test = "pinned_skill_requires_its_own_body_and_manifest"
rule("SKILL-01", embedded, "from_bundle",
     "if verified != bundle ~ let mut local_skills = BTreeMap::new() ~ bundle.resolve(artifact, file) ~ std::str::from_utf8(bytes).ok() ~ skill_files.get(path).is_some_and(|previous| previous != text) ~ local_skills.get(body.as_str()).is_none_or(|hash| hash.to_hex() != *expected) ~ !local_skills.contains_key(manifest.as_str()) ~ verify_skill_bindings(&skill_files, &agent_irs)?",
     skill_test, "require per-agent skill body and manifest", "assert_eq!(EmbeddedAgent::from_bundle(bundle, &artifact).is_ok(), accepted)")
rule("SKILL-02", embedded, "verify_skill_bindings",
     "harw_catalog::SkillIndex::build_with_bundle(&[], &refs) ~ index.get(&skill.name) ~ snapshot.name == skill.name ~ ArtifactDigest::of(snapshot.instructions.as_bytes()).to_hex() == *expected ~ return Err(RuntimeError::Config",
     skill_test, "reject changed instructions", "assert_eq!(EmbeddedAgent::from_bundle(bundle, &artifact).is_ok(), accepted)")
rule("GRAPH-14", "harw-agent-compiler/src/backend/mod.rs", "build_inputs",
     "crate::artifact_out::build_artifact(&compiled.unit)?.digest() != compiled.artifact.digest() ~ return Err(CompileError::Other( ~ crate::artifact_out::bundle_of(&compiled.artifact)? ~ bundle.header.transport != compiled.unit.transport",
     "a_changed_file_is_detected_even_when_the_root_snapshot_matches", "artifact and unit must match", "assert!(!env.bin_dir().exists())")
# P9. Do not conflate missing rights, an absent runtime and a delegated operation.
needs = "harw-registry-defaults/src/authority.rs"
compound = "missing_metadata_never_means_permission_free"
defaults = "harw-registry-defaults/src/compiler_defaults.rs"
unlinked = "a_missing_runtime_never_supplies_a_provider"
turn_loop = "harw-core/src/turn_loop/mod.rs"
fake = "unbound_runtimes_cannot_be_supplied_by_a_generic_executor"
rule("TOOLS-10", "harw-core/src/turn_loop/round_context/mod.rs", "assemble_round_request",
     "super::discovery::prepare_model_catalog(session)? ~ session_delegation_targets(session, plan_mode) ~ append_handoff_tools(session, &mut tools, &delegation.targets) ~ for required in session.required_tools() ~ is_generated_delegation_tool(&name) ~ tools.iter().filter(|spec| spec.name() == required).count() != 1 ~ !super::generated_delegation_tool_available(session, &name) ~ return Err(CoreError::TurnRejected(",
     "explicitly_disabled_handoff_tool_is_not_offered", "check exact generated name after offer, projection fixture", 'assert_eq!(names, vec![AGENTS_CATALOG_TOOL, "transfer_to_explorer"])', turn_tests)
rule("TOOLS-11", turn_loop, "normalize_null_string_arguments",
     "session.executable_snapshot_id().is_some() ~ return ~ strip_null_string_arguments(",
     "compiled_calls_keep_explicit_values_and_require_a_live_owner", "explicit values survive compiled input", "assert_eq!(calls[0].arguments, fields)", turn_tests)
rule("LANG-01", "harw-tools/src/discovery.rs", "unbound_family",
     '"py3" => Some(RuntimeFamily::Python) ~ "frontend" => Some(RuntimeFamily::Frontend) ~ "nodejs" | "node" => Some(RuntimeFamily::NodeJs) ~ _ => None',
     unlinked, "closed missing namespace boundaries", 'assert!(defaults.missing_owner("py30.exec").is_none())', defaults)
rule("LANG-02", "harw-agent-compiler/src/passes/reachable.rs", "collect_providers",
     "unit.effective_tools() ~ defaults.missing_owner(&tool).is_some() ~ unknown.push(tool) ~ continue ~ defaults.capability(&tool)",
     unlinked, "do not insert unlinked surface, registry fixture", "assert!(defaults.capability(tool).is_none())", defaults)
rule("LANG-03", turn_loop, "tool_enabled",
     "!execution_owner_missing(name.as_str()) ~ provider.tool_source_is_current() ~ provider.activation_name(name) ~ !execution_owner_missing(original) ~ session.scoped_tool_model_current()",
     fake, "name and canonical name blocked before execution", "assert!(find_executor(&session, &ToolName::new(*name)).is_none())", turn_tests)
rule("LANG-04", turn_loop, "find_executor",
     "matching_tool_providers( ~ tool_enabled(session, p.as_ref(), name) ~ then(|| p.executor(name))",
     fake, "generic provider cannot supply missing runtime", "assert!(find_executor(&session, &ToolName::new(*name)).is_none())", turn_tests)
rule("LANG-05", needs, "covered_by",
     "Self::Sandbox { all } => !all.is_empty() && all.iter().all(|p| granted.contains(*p)) ~ Self::OperationGuard => true ~ Self::Unavailable { .. } | Self::Unknown => false",
     compound, "every right is necessary", "assert!(!required.covered_by(&subset))")
rule("LANG-06", needs, "tool_needs",
     "runtime_gap(name) ~ gap.family == RuntimeFamily::Python ~ ToolNeeds::Unavailable ~ PYTHON_HOST_RIGHTS.to_vec() ~ output_scope_required: host ~ tool_permission(name) ~ ToolNeeds::Sandbox ~ lookup(name) ~ ToolNeeds::OperationGuard ~ _ => ToolNeeds::Unknown",
     compound, "unknown never grants", 'assert!(!tool_needs("extension.unknown").covered_by(&empty))')
rule("LANG-07", "harw-runtime/src/uia_capabilities.rs", "tool_inventory",
     "session.spawn_context() ~ session.capability_inventory() ~ tool_capabilities(session)? ~ entry.binding == Binding::Bound && entry.invocation == Gate::CheckAtDispatch ~ tool_permission_gate(&tool.canonical_name, &scope.sandbox) ~ == harw_tools::discovery::Gate::CheckAtDispatch ~ Capability::Direct ~ Capability::Delegated",
     compound, "check whole canonical requirement, policy fixture", 'assert!(!tool_needs("py3.exec").covered_by(&all))', needs)
rule("LANG-08", children, "child_callable_tools",
     "surface_admits( ~ tool_needs(name).covered_by(permissions) ~ names.dedup()",
     "child_callable_tools_applies_the_surface_and_the_parent_rights", "exclude unknown even with all rights", 'assert_eq!(child_callable_tools(&registered, None, &all), ["dod.status", "fsread.ls", "sys.ps", "web.fetch"]')
rule("LANG-09", "harw-cli/src/personal_uia_capabilities/routes.rs", "work_policy",
     "tool.canonical_name.clone() ~ registry_permission.keys() ~ capability_catalog::UNBOUND_SURFACES.iter().copied() ~ authority::tool_needs(name) ~ WorkPolicy { requirements,",
     compound, "show missing families and requirements, policy fixture", "assert!(crate::capability_catalog::lookup(name).is_none())", needs)
rule("LANG-10", pytool, "check",
     "decode_draft(bytes, &limits.graph)? ~ validate(draft, &catalog()?, limits)? ~ checked.draft().requested_env != environment.revision ~ EffectKind::Network => return Err(Refusal::UnsupportedEffect) ~ Ok(checked)",
     "generated_catalog_preserves_typed_and_wire_effects", "pure plan equivalence", "assert_eq!(typed, wire)", "harw-tool-python/src/tests.rs")
rule("LANG-11", pytool, "snapshot",
     "check_stop(self.context.cancel())? ~ workspace.tenant() != self.job.tenant() ~ for &permission in harw_tools::discovery::PYTHON_HOST_RIGHTS ~ !sandbox.permissions().contains(permission) ~ return Err(Refusal::PermissionMissing(permission)) ~ write_scope: sandbox.write_scope().clone()",
     "release_rechecks_process_authority_and_original_turn_cancellation", "host preparation and release need process authority", "assert!(host.approvals.resolution(&record.session, &record.request).unwrap().is_none())", "harw-tool-python/src/tests.rs")
rotation = "catalog_rejects_two_rotations_even_when_the_route_bytes_return"
providers = "mobile/rust/src/providers.rs"
rule("PROVIDER-01", providers, "refresh_catalog_with",
     "ROUTE_WRITES.lock() ~ read_route_snapshot( ~ CatalogCredential::watch(slot) ~ self.secrets.resolve_slot(slot) ~ discover(route_id, &provider, ~ drop(key) ~ ROUTE_WRITES.lock() ~ pin.revoked() ~ route_revision(&path).as_deref() != Some(before.as_str()) ~ return Ok(invalid_route( ~ let mut result = response? ~ merge_discovered_models( ~ write_private_atomic(",
     rotation, "ABA rotation revokes stale model list", "assert_stale_catalog(result)")
rule("PROVIDER-02", "mobile/rust/src/secrets.rs", "credential_changed",
     "slot.starts_with(ROUTE_SLOT_PREFIX) ~ CATALOG_CREDENTIALS.lock() ~ pin.slot == slot ~ pin.revoked.store(true, Ordering::Release)",
     rotation, "same-slot writes revoke watcher", 'assert!(!reader.model_file(id, "discovered").exists())', providers)
# P9. Authenticated handoffs. Missing execution and unmounted planning differ.
sel = "harw-core/src/turn_loop/delegation/mod.rs"
rule("SELECT-01", sel, "choose_target",
     '(Ok(record), None) ~ kind != MIXED_TASK_KIND ~ !targets.get(&record.agent).is_some_and( ~ target.origin == record.origin ~ TargetGroup::of_role_label(&target.role) == call.role ~ target.task_kinds.iter().any( ~ return Err(DelegationRefusal::new( ~ "task-kind-mismatch"',
     "automatic_handoff_checks_the_chosen_definitions_kind", "reject automatic task kind mismatch", 'assert!(message.contains("Aufgabenart")', turn_tests)
stream = "harw-tui/src/child_stream.rs"
roster_test = "stream_roles_use_only_registered_roster_entries"
rule("SELECT-02", stream, "from_roster",
     "roster_bound: true ~ for entry in roster.entries() ~ roles.insert(&entry.name, entry.role)",
     roster_test, "skipped names cannot override role", "assert!(!roles.is_orchestrator(role_names::EXECUTOR))")
rule("SELECT-03", "harw-tui/src/runtime_root.rs", "build_root_runtime",
     "crate::child_stream::OrchestratorRoles::from_roster(assembly.agent_roster())",
     roster_test, "runtime uses actual roster, stream fixture", "assert!(roles.is_orchestrator(role_names::CODING_ORCHESTRATOR))", stream)
tree = "harw-tui/src/agent_tree.rs"
row_test = "resumed_children_collapse_with_their_actual_parent"
rule("SELECT-04", tree, "order_by_parent",
     "row.parent.as_deref() ~ ids.contains(parent) ~ roots.into_iter().chain(0..source.len()) ~ !seen.insert(slot) ~ row.parent = None ~ row.depth = depth ~ children.remove(&row.id) ~ rows.push(row)",
     row_test, "stable connected preorder", "assert_eq!(visible(&tree)")
rule("SELECT-05", "harw-tui/src/app/session_overlays/mod.rs", "agent_tree_rows_scoped",
     "append_agent_tree_rows( ~ append_historic_agent_tree_rows( ~ crate::agent_tree::order_by_parent(&mut rows)",
     row_test, "merge live and historic without stop grant", 'assert!(rows.iter().filter(|r| r.status == "interrupted").all(|r| !r.can_stop))', tree)
panel = "harw-tui/src/app/hosted/agents.rs"
ticket = "graph_answers_are_specific_to_the_request_and_attachment"
rule("SELECT-06", panel, "poll_agents",
     "self.agents_target(&panel.session) ~ read.wants(now) ~ Action::AgentGraph(target.clone(), read.revision(), Arc::downgrade(&ticket)) ~ driver.send(&self.visit, action).is_ok() ~ read.pending = Some((target, ticket))",
     ticket, "replace ticket only after enqueue", "assert_eq!(panel.read.borrow().rows().len(), 1)")
rule("SELECT-07", panel, "receive_scoped_agents",
     "self.agents.upgrade() ~ self.agents_target(&panel.session) ~ &read.pending ~ target.same(issued) ~ ticket.ptr_eq(&Arc::downgrade(active)) ~ read.take(answer)",
     ticket, "reject stale or duplicate graph", "assert!(matches!(panel.read.borrow().shown, Shown::Loading))")
root_ui = "harw-tui/src/app/agent_tree_live_glue.rs"
rule("SELECT-08", root_ui, "admitted_root_label",
     "runtime.root_session_id().as_str() != session || self.session_id().as_str() != session ~ return None ~ runtime.spawn_context().organizational_role ~ admitted_label(role, spec.active_agent.as_deref(), uia)",
     "root_organization_is_independent_of_the_selected_name", "selected name never supplies role", 'admitted_label(AgentRoleId::Worker, Some("lead-orchestrator")')
planning = "harw-tool-python/src/planning.rs"
plan_cases = "harw-tool-python/src/tests/planning_cases.rs"
withdrawn = "withdrawal_between_checks_or_after_discovery_suppresses_the_response"
no_owner = "no_implicit_grant_for_optional_required_or_pass_through"
mount = "harw-runtime/src/python_plan.rs"
rule("PLAN-01", "harw-registry-defaults/src/authority.rs", "tool_permission",
     'tool == "py3.plan" ~ Some(Permission::ReadWorkspace)',
     "planning_is_an_exact_read_capability_without_execution_siblings", "plan only", 'assert_eq!(entry.class, CapabilityClass::Read)', "harw-registry-defaults/src/capability_catalog.rs")
rule("PLAN-02", mount, "mount",
     "surface.admitted() ~ surface.forbidden() ~ ir.selection() ~ decide(admitted, forbidden, required, resolver.is_some())? ~ resolver.ok_or(MountError::RequiredUnavailable)? ~ PlanProvider::mount( ~ registry.tool_provider(provider.clone())",
     no_owner, "missing resolver blocks required", "assert_eq!(decide(true, false, true, false), Err(MountError::RequiredUnavailable))")
rule("PLAN-03", assembly, "build",
     'spec.entry != EntryKind::CompiledAgent ~ !activation.is_tool_enabled(&ToolName::new("py3.plan")) ~ crate::python_plan::mount( ~ Arc::ptr_eq(&original, &provider) ~ python_plan_owner = Some(restricted.clone()) ~ rows != usize::from(executor) ~ Arc::ptr_eq(p, source) ~ source.activation_name(&name).is_some() ~ if found != expected ~ !p.tool_source_is_current()',
     no_owner, "only marked provider through restriction, admission fixture", "assert_eq!(decide(false, false, true, true), Err(MountError::Contradiction))", mount)
rule("PLAN-04", assembly, "new_root_session",
     'session.with_executable_agent_ir(ir) ~ session.set_mode(mode) ~ !owner.tool_source_is_current() ~ resolver.verify_session(&session, &principal) ~ session.with_python_plan_owner(Arc::clone(owner), ~ resolver.enter(session, &principal, ctx, call) ~ tool_capabilities(&session) ~ c.name.as_str() == "py3.plan" && c.canonical_name == "py3.plan" ~ return Err(RuntimeError::Registry',
     withdrawn, "unavailable after withdrawal, provider fixture", "assert!(!p.tool_source_is_current())", plan_cases)
rule("PLAN-05", session, "with_python_plan_owner",
     "self.parent_session_id().is_none() ~ self.tool_requirement(name.as_str()) ~ std::sync::Arc::ptr_eq(p, &owner) ~ owner.activation_name(&name).is_none() ~ owner.tool_source_is_current() ~ tool_binding(self.registry(), name.as_str()) == Binding::Bound ~ owner.executor(&name).is_some() ~ valid.then_some(owner) ~ valid.then_some(open)",
     fake, "no injection from generic executor", "assert!(find_executor(&session, &ToolName::new(*name)).is_none())", turn_tests)
rule("PLAN-06", turn_loop, "tool_enabled",
     'name.as_str() != "py3.plan" || session.current_plan_owner(provider) ~ provider.tool_source_is_current() ~ original != "py3.plan" && !execution_owner_missing(original)',
     fake, "enforce current provider and reject alias", "assert!(find_executor(&session, &ToolName::new(*name)).is_none())", turn_tests)
rule("PLAN-07", planning, "live",
     "guard(&self.view, ctx.session_id(), ctx.sandbox())? ~ ctx.cancel() ~ !self.owner.admits(&self.view, ctx, call) || !self.tool_source_is_current() ~ return Err(Refusal::StaleReview)",
     withdrawn, "withdrawal fences execution", "assert!(matches!(p.inspect(&ctx, &request(&p)), Err(Refusal::StaleReview)))", plan_cases)
rule("PLAN-08", planning, "inspect",
     "self.live(ctx, call)? ~ inspect(&self.view, &self.revision, call) ~ self.live(ctx, call)?",
     withdrawn, "check before and after", "assert!(fresh.inspect(&ctx, &request(&p)).is_err())", plan_cases)
rule("PLAN-09", planning, "inspect",
     'check(Draft::Wire(bytes), &view.limits, &view.environment)? ~ view.operations.get(id).is_none_or(|op| op.contract() != contract) ~ !checked.requested_files().is_subset(&view.inputs) ~ o.replace_existing || !view.targets.contains(&o.target) ~ return Err(Refusal::UnsupportedEffect) ~ "execution_available":false, "published":false',
     "readonly_discovery_and_validation_produce_no_artifact_or_job", "no job or artifact from a plan", '"execution_available":false,"published":false', plan_cases)
resolver = "harw-runtime/src/python_plan/resolver.rs"
actor_test = "cli_actor_alias_is_insufficient_for_identity"
window_test = "dispatch_window_never_matches_a_different_turn_call_name_or_body"
scope_test = "local_dispatch_scope_ends_on_drop_and_is_bound_to_one_active_turn"
rule("PLAN-10", assembly, "build",
     "python_plan.ok_or_else(plan_error)? ~ attachment.bind(&spec.principal, &root_session_id, ~ services.knowledge_store().ok_or_else(plan_error)? ~ tool_memory.clone().ok_or_else(plan_error)? ~ lifecycle_hooks.push(resolver.clone()) ~ plan_source = Some(resolver.clone()) ~ crate::python_plan::mount(registry_builder, ir, &root_session_id, &sandbox, Some(resolver))",
     actor_test, "bind authenticated owner before registration, identity fixture", "assert!(!same_principal(&a, &b))", resolver)
rule("PLAN-11", resolver, "bind",
     "!same_principal(&state.principal, principal) ~ embedded.digest() != &state.artifact ~ embedded.root_id() != principal.id() ~ !state.authorized() ~ view.agent_snapshot != snapshot ~ ws.tenant() != view.scope.tenant() ~ ws.workspace() != view.scope.workspace() ~ ws.canonical_root() != view.canonical_root.as_path() ~ !sandbox.permissions().contains(Permission::ReadWorkspace) ~ state.bound.swap(true, Ordering::AcqRel) ~ resolver.current().ok_or(MountError::InvalidBinding)?",
     actor_test, "actor alias alone insufficient", "assert!(!same_principal(&a, &b))")
rule("PLAN-12", resolver, "enter",
     "self.verify_session(session, principal)? ~ session.current_turn() != Some(ctx.turn_id()) ~ ctx.sandbox() != &self.sandbox ~ ctx.cancel().is_none_or(|c| c.is_cancelled()) ~ state.open(Invocation ~ arguments(call).ok_or(MountError::InvalidBinding)?",
     window_test, "different turn rejected", 'assert!(!active.matches(&TurnId::from_str("t2"), &call))')
rule("PLAN-13", resolver, "admits",
     "std::ptr::eq(state.view.as_ref(), view) ~ ctx.session_id() == &view.session ~ ctx.sandbox() == &self.sandbox ~ ctx.cancel().is_some_and(|t| !t.is_cancelled()) ~ state.matches_call(ctx.turn_id(), call)",
     window_test, "changed body rejected", 'call.arguments["action"] = json!("validate"); assert!(!active.matches(&turn, &call))')
rule("PLAN-14", session, "open_local_dispatch_scope",
     'call.name.as_str() != "py3.plan" ~ return Ok(None) ~ self.local_dispatch_scope.as_ref().ok_or_else( ~ CoreError::MissingToolExecutionContext ~ open(self, ctx, call).map(Some)',
     scope_test, "planning without dispatch scope denied", "assert!(session.open_local_dispatch_scope(&context, &call).is_err())")
for k, entry, call in [("15", "drive_turn", "call"), ("16", "resume_after_approval_with_store", "pending.call")]:
    rule("PLAN-" + k, turn_loop, entry,
         f"session.open_local_dispatch_scope(&ctx, &{call})? ~ Ok((execution_context, _dispatch_scope)) ~ executor.traced_execute_placed(&execution_context, &{call}",
         scope_test, "hold through execution, lifetime fixture", "assert!(ended.load(Ordering::Acquire))", session)
rule("PLAN-17", planning, "mount",
     "serde_json::to_vec( ~ &view.scope, &view.session, &view.inputs, &view.targets ~ ContentDigest::of(&bytes).to_string()",
     "changing_the_reference_ceiling_invalidates_the_old_descriptor", "reference change invalidates descriptor", "assert!(next.inspect(&ctx, &request(&first)).is_err())", plan_cases)
bench = "harw-registry-defaults/src/workbench_tools.rs"
bench_test = "project_memory_refuses_foreign_stores_and_released_knowledge"
rule("PLAN-18", bench, "checked_session_revision",
     "self.memory.as_ref()? ~ memory.check_knowledge_read(&self.store).ok()? ~ workbench::read_context_snapshot(&self.store, &scope).ok()? ~ memory.check_knowledge_read(&self.store).ok()? ~ Some(snapshot.revision())",
     bench_test, "missing memory blocks plan projection", "assert!(unbound.checked_session_revision(&session).is_none())")
rule("PLAN-19", resolver, "current",
     "state.closed.load(Ordering::Acquire) || state.active.is_poisoned() ~ self.workbench.checked_session_revision(&state.view.session) != Some(state.view.projection) ~ state.closed.store(true, Ordering::Release) ~ return None ~ !state.closed.load(Ordering::Acquire)",
     bench_test, "foreign projection withdraws generation, memory fixture", "assert_eq!(provider.checked_session_revision(&session).is_some(), !refused)", bench)
owner = "harw-tool-frontend/src/compiler_owner.rs"
envelope = "whole_envelope_and_identity_are_both_required"
rule("FRONT-01", owner, "guard",
     "let [node] = draft.nodes() ~ !self.0.available(d, needs(d.effect)) ~ self.0.require(ctx, call, draft, scope, needs(d.effect))? ~ format(binding.target, frame)?",
     "rights_do_not_collapse_to_read_or_build", "separate renderer permission, adapter fixture", "assert_eq!(needs(Effect::Render), &[Need::Read, Need::Render])")
rule("FRONT-02", owner, "review_and_submit_once",
     "self.guard(ctx, call, step.draft(), Some(step.binding()))? ~ pin.check(&s, None)? ~ pin.check(&s, Some(frame))? ~ self.0.renderer( ~ self.0.renderer_snapshot(&s)? ~ stamp.policy(pin.identity.target, frame)? != s.binding().execution_policy ~ witness.content != pin.complete.digest ~ self.0.bytes( ~ open(&pin, witness.content, frame, &bytes)? ~ renderer::verify_owner(self.0.as_ref(), &s, &input)? ~ self.guard(ctx, call, step.draft(), Some(step.binding()))? ~ self.0.submit_bound(ctx, call, bound)",
     envelope, "reject substituted build before bound submission, envelope fixture", "assert!(build.compile(source, None, &reviewed).is_err())")
rule("FRONT-03", owner, "open",
     "witness != pin.complete.digest ~ check_blob(&pin.complete, bytes, MAX_ENVELOPE)? ~ strip_prefix(&id.profile[..]) ~ strip_prefix(&id.scope[..]) ~ strip_prefix(&id.source_revision.to_be_bytes()[..]) ~ strip_prefix(&id.generated_revision.to_be_bytes()[..]) ~ bundle::payload(inner, id.target, &id.source_digest, &id.policy)",
     envelope, "reject equal-size altered envelope", "assert!(open(&build.pin, witness, Frame::Phone, &changed).is_err())")
rule("TARGET-01", ir, "from_triple",
     'rest.contains(&"android") || rest.contains(&"androideabi") ~ "android".to_owned() ~ rest.contains(&"linux")',
     "android_uses_the_os_reported_by_the_runtime", "Android precedes Linux", 'Some("android".to_owned())')
rule("TARGET-02", "harw-agent-runner/src/capabilities.rs", "target_triple",
     '"android" => format!("{arch}-linux-android") ~ "linux" => format!("{arch}-unknown-linux-gnu")',
     "android_uses_the_compilers_runner_directory_spelling", "Android directory spelling", 'assert_eq!(target_triple("aarch64", "android"), "aarch64-linux-android")')
content = "mobile/rust/src/providers/content.rs"
rule("FRONT-04", content, "consume",
     '.take().ok_or_else(|| internal("Content already consumed"))? ~ self.source != fresh.source || !result.matches(&current) || !(self.active)() ~ return Err(internal("Stale content after execution"))',
     "every_bound_anchor_is_checked_before_take", "single-use renderer claim", "assert!(c.take_bound_if_current(fresh).is_err())")
rule("FRONT-05", content, "bound_page",
     '!self.bound_only || !self.matches(&fresh.snapshot()) ~ Err(internal("Bound renderer projection mismatch")) ~ Ok(self.projection(ContentSource::Page))',
     "generated_projection_preserves_order_and_rejects_detached_or_foreign_take", "require pinned renderer", "assert!(issue().bound().bound_page(&frame).is_err())")
apk = "mobile/scripts/apk-provenance.py"
apk_cases = "mobile/scripts/tests/test_frontend_owner_identity.py"
rule("APK-01", apk, "record_apk",
     'if required: check_owner( ~ subprocess.check_output( ~ if required: check_signer(signers) ~ packaged_digest(archive, required) ~ packaged_hash != native["librarySha256"] ~ if required: check_owner( ~ if initial_hash != digest(apk) ~ write_json(',
     "test_single_owner_signer_and_elf", "reject changed packaged ELF", "self.assertEqual(identity.packaged_digest(archive, True)", apk_cases)
rule("APK-02", apk, "check_owner",
     'require_revision(native.get("source"), build_source, source(mobile.parent)) ~ native.get("abi") != "arm64-v8a" ~ native.get("cargoFeatures") != expected_features() ~ native.get("cargoLockSha256") != digest( ~ native.get("librarySha256") != digest(library) ~ digest(path) != native.get(key)',
     "test_native_source_cannot_diverge_or_be_unknown", "require native and application revision", "identity.require_revision(self.source, record)", apk_cases)

switch = "harw-agent-compiler/src/bin_dir/switch.rs"
installation = "harw-agent-compiler/tests/compile.rs"
staged = "staged_first_and_interrupted_switch_fail_closed"
rule("INSTALL-01", pin, "install_package",
     "!executable && (make_current || package.is_some()) ~ record.verify(bytes)? ~ self.lock(name)? ~ switch::sync_staged(staging.path(), &record)? ~ self.read_version(name, &dir_name)? ~ if make_current ~ self.promote(&installed)?",
     staged, "staging cannot select a missing executable", "assert!(bin.install(&missing_pin, &binary, true, true).is_err())", installation)
rule("INSTALL-02", switch, "promote",
     "check_transition(old.as_ref(), next)? ~ self.check_link(next, &pending)? ~ publish(&self.versions_dir(name), JOURNAL, &json)? ~ if self.pending_switch(name)?.as_ref() != Some(&intent) ~ fs::rename(pending, link) ~ self.finish(&intent, true)",
     "first_install_replay_never_activates_a_prepared_file", "prepared bytes cannot win by replay", "assert!(!pending.exists())", installation)
rule("INSTALL-03", switch, "finish",
     "self.observe(intent)? ~ if committed && !switched ~ return Err(invalid()) ~ if switched ~ publish(&root, CURRENT_MARKER, bytes.as_bytes())? ~ if self.steady_state(name)? != observed ~ return Err(invalid()) ~ fs::remove_file(root.join(JOURNAL))",
     "replay_rejects_unexplained_state_and_preserves_evidence", "retain ambiguous state", 'assert!(bin.current("ec").is_none()', installation)
renderer = "harw-tool-frontend/src/compiler_owner/renderer.rs"
rule("FRONT-06", frontend, "compile",
     "compile_with_plan(source, declared, reviewed).map(|(artifact, _)| artifact)",
     "source_and_generated_bytes_are_checked_independently", "public entry retains full contract", "Error::Output", "harw-frontend-ir/tests/required.rs")
rule("FRONT-07", owner, "prepare",
     "self.pin.identity != review.contract.identity ~ self.pin.identity.source_digest != *ContentDigest::of(source.as_bytes()).as_bytes() ~ required::compile_with_plan(source, declaration, review) ~ check_blob(&self.pin.complete, artifact.as_bytes(), MAX_ENVELOPE)? ~ Prepared {",
     envelope, "recover reviewed plan only after complete bytes match", "assert!(build.compile(source, None, &reviewed).is_err())")
rule("FRONT-08", renderer, "project",
     "plan.identity != input.identity || plan.digest != input.digest ~ input.frame == Frame::Terminal ~ ContentDigest::of(&input.envelope) != plan.digest ~ plan.plan.original() ~ Format::Html => view.html() ~ Format::ReactData => view.react_data() ~ bytes.as_bytes() != input.payload()",
     "stale_plan_and_equal_length_replacement_are_refused", "reject stale plan before return", "assert!(project(&plan, &input).is_err())")
rule("FRONT-09", renderer, "invoke",
     "self.authority()? ~ records.lock(id) ~ self.inspect_locked(&row)? ~ prior != Recovery::Unstarted ~ return Ok(Attempt::Existing(prior)) ~ self.live(&row)? ~ records.write_sidecar_checked::<Stop>(INTENT, id, &self.intent ~ self.live(&row)? ~ self.live(&current()?)? ~ project(plan, self.input)? ~ self.live(&current()?)? ~ Attempt::Staged(",
     "durable_intent_never_restarts_and_cancel_wins_before_commit", "uncertain intent prevents repeated production", "assert_eq!(running(Some(marker)), Recovery::Reconcile)")
rule("FRONT-10", renderer, "commit",
     "owner.live(row)? ~ marker.as_deref() != Some(owner.intent.as_slice()) ~ owner.binding.check_delivery( ~ update_locked_checked::<_, Stop, _, _>( ~ checked(row)? ~ mechanics::complete_projection(row, &owner.claim.token, c.clock.now() ~ checked(&c.jobs.load(&c.route.work)?) ~ Recovery::Committed(receipt) = owner.recover()",
     "replay_needs_matching_terminal_outcome_and_exact_marker", "reject orphaned terminal result, recovery fixture", "assert_eq!(read(None, &result), Recovery::Reconcile)")
claim_refusal = "claim_rejects_wrong_scope_review_deadline_or_consumed_attempt"
rule("FRONT-11", owner, "needs", "Effect::Diff => &[Read, Compare] ~ Effect::Render => &[Read, Render]",
     "compare_is_not_granted_by_read_build_patch_or_render", "comparison requires its own right", "assert!(!needs(Effect::Diff).contains(&Need::Render))")
rule("FRONT-12", renderer, "claim_projection",
     "self.check_registration(job, &expected, lease_ttl)? ~ end > self.route.deadline ~ self.jobs.claim_reviewed_projection(&expected, runner ~ review(row)? ~ self.authority(step, input).is_err() ~ binding.check_review( ~ self.ctx.cancel()",
     claim_refusal, "reviewed first claim only, no production host", "assert!(!ready(&other, &route, &row.input, now))")
rule("FRONT-13", renderer, "ready",
     "accepts_job_kind(&route.kind) ~ row.scope == route.scope ~ row.job.budget == route.budget ~ row.job.state == JobState::Ready ~ row.job.attempts == 0 ~ row.lease_epoch == 0 ~ row.cancellation.is_none() ~ now < route.deadline",
     "only_the_exact_projection_kind_can_be_claimed", "reject wrong job kind", "assert!(!ready(&row, &route, &row.input, now))")
selection = "harw-runtime/src/task_selection.rs"
scoped_selection = "harw-runtime/src/task_selection/scoped.rs"
sel_tests = "harw-runtime/src/task_selection/tests.rs"
assigned = "assigned_read_cannot_replay_another_request_or_job_attempt"
offered = "ready_task_requires_all_tools_and_only_explicit_alternatives"
rule("SCOPED-01", scoped_selection, "select",
     "input.group != TargetGroup::Orchestrator ~ r.pin != first.pin ~ task.resolve(input.view)? ~ offer.pair != pair ~ check_pair(task, leader, worker)? ~ provider(offer.registry, op)?",
     offered, "reject stale compiled pair, preflight adapter", "assert_eq!(scoped::select(&input, &stale).err(), Some(Reason::WrongSnapshot))", sel_tests)
rule("SCOPED-02", selection, "eligible",
     "check_choice(current)? ~ check_assignment(task, current)? ~ scoped::check_pair(task, leader, worker)? ~ grant.ok_or(Reason::MissingGrant)? ~ grant.audience != route || grant.requirements != task ~ grant.revoked ~ current.now >= grant.expires ~ grant.delegable.contains(&operation) ~ grant.authorized.contains(&operation)",
     assigned, "grant cannot follow another request", "assert_eq!(eligible(second, &current, Some(&grant)), Err(Reason::WrongAudience))", sel_tests)
rule("SCOPED-03", selection, "observe",
     "eligible(task, current, Some(grant))? ~ child.handoff_call_id != instance.handoff ~ child.lease_expires_at <= current.now ~ check_instance(worker ~ sandbox.ensure_child_of(parent) ~ scoped::check_runtime(task, current, evidence, sandbox)? ~ leader.capability_inventory() ~ worker.capability_inventory() ~ row.delegate_execution == Gate::CheckAtDispatch ~ !sandbox.write_scope().is_workspace() ~ scoped::provider(worker.registry(), ceiling.operation)?",
     "real_roster_distinguishes_delegation_from_execution_and_authorization", "observation adapter only, no trusted producer", "assert!(!ceiling.leader_own && !ceiling.effective && !ceiling.enforced)", sel_tests)
rule("SCOPED-04", scoped_selection, "provider",
     "harw_core::session::tool_binding(registry, op.tool()) ~ harw_tools::discovery::Binding::Bound ~ provider.tool_source_is_current() ~ provider.executor(&name).ok_or(Reason::Unavailable)? ~ Some(ExecutionPlacement::Sandbox)",
     offered, "reject incomplete offers", "assert_eq!(scoped::select(&input, &unmet).err(), Some(Reason::Unavailable))", sel_tests)
rule("SCOPED-05", scoped_selection, "from_plan_task",
     "TaskPin::capture( ~ view.meta.approval != PlanApproval::Confirmed ~ harw_plan::graph::ready_nodes(view.plan) ~ check_goal( ~ SourceCollectionContract::capture_all( ~ validate_branch(node, branch)?",
     "collection_remains_a_broker_contract_and_never_becomes_a_workspace_tool", "collection is separate", 'assert_eq!(contract.required_sources(), vec!["src/unit.rs".to_owned()])', sel_tests)
rule("SCOPED-06", scoped_selection, "validate_branch",
     "descriptor(action.operation())? ~ exact_path(node, path, false)? ~ exact_path(node, path, true)? ~ node.acceptance_criteria.get(*criterion) ~ c.verification.get(*step) ~ !is_public_dns_name(host)",
     "process_need_is_a_typed_step_and_never_inferred_from_text", "command step required", "assert_eq!(alternatives(&plan, Some(&branches)).err(), Some(Reason::ClarifyOperation))", sel_tests)
worker_main = "harw-cli/src/job_worker.rs"
poll = "test_poller_recovers_bound_pending_plan_job_after_publication_gap"
rule("DISPATCH-01", worker_main, "execute_plan_node_claim",
     "PlanJobBridge::execution_binding_revision( ~ match verify_plan_dispatch( ~ derive_plan_node_sandbox( ~ if requests_write ~ return JobOutcome::Blocked ~ assemble_job_turn_with( ~ if let Err(reason) = verify_plan_dispatch( ~ execute_turn( ~ ledger.finish(outcome).await ~ if let Err(reason) = verify_plan_dispatch( ~ report_plan_node_outcome(",
     poll, "legacy result alone cannot settle a plan", "assert!(current.nodes[0].evidence.is_empty())")
rule("DISPATCH-02", worker_main, "verify_plan_dispatch",
     "services.plan().current() ~ services.plan().plan_meta(&current.id) ~ meta.archived ~ current.goal_id.is_some() ~ jobs.get(&claim.job.id) ~ harw_runtime::task_selection::scoped::verify_worker_claim(",
     "test_plan_node_under_a_marked_parent_directory_binds_the_workspace_root", "handwritten assignment refused", "assert!(provider.recorded().is_empty())")
rule("DISPATCH-03", scoped_selection, "verify_worker_claim",
     "plan.revision != revision ~ PlanJobBridge::assigned_admission_id(node) ~ !PlanJobBridge::matches_admission(plan, node, record) ~ &record.input != input ~ plan.tenant.as_ref() != Some(claim.scope.tenant()) ~ claim.scope.workspace() != sandbox.workspace().workspace() ~ !record.admits_endpoint_attempt(live_attempt(claim.job.attempts)? ~ claim.token.epoch, claim.token.endpoint_commitment(), now",
     "real_bridge_claim_is_bound_to_plan_tenant_payload_and_live_epoch", "reject stale claim", "assert!(verify(&stale, &input).is_err())", worker_main)
rule("DISPATCH-04", worker_main, "report_plan_node_outcome",
     "JobOutcome::Succeeded { .. } => JobOutcome::Blocked ~ JobOutcome::Failed { reason } ~ report_plan_node_failure(",
     poll, "abstain without independent receipt", "assert_eq!(current.nodes[0].status, PlanNodeStatus::InProgress)")
rule("DISPATCH-05", worker_main, "derive_plan_node_sandbox",
     "let write_scope = if node_permissions.contains(Permission::WriteWorkspace) ~ PathRule::Exact(path) => Ok(path.clone()) ~ harw_authority::FileWriteScope::exact_files(paths) ~ !scope.is_subset_of(inherited.write_scope()) ~ .with_write_scope(write_scope)",
     "test_derive_plan_node_sandbox_reduces_to_read_and_write_only", "no legacy workspace widening", 'assert!(!derived.write_scope().allows_path(Path::new("Cargo.toml")))')
hosted_assignment = "harw-tui/src/app/hosted/agents/assignment.rs"
rule("HOSTED-01", "harw-tui/src/app/hosted/agents.rs", "receive_scoped_agents",
     "target.same(issued) ~ ticket.ptr_eq(&Arc::downgrade(active)) ~ assignment::project( ~ plan_attempt: receipt.route().attempt ~ claim_attempt: rows.job.attempts.checked_add(1)? ~ read.assigned = link",
     "same_chat_different_attachment_or_request_is_stale", "missing receipt yields no assigned overlay", "assert!(!same_read(&first, &next, &ticket, &current))", hosted_assignment)
rule("HOSTED-02", hosted_assignment, "project",
     "let fresh = fresh? ~ !same_read( ~ fresh != issued.receipt ~ now >= fresh.expires() ~ graph.revision != issued.revision ~ graph.validate( ~ leader.parent.as_deref() ~ worker.parent.as_deref() ~ worker.job_work_id.as_deref() ~ if jobs.next().is_some() ~ let expires = same_job(job, route.work.as_str(), route.job_attempt, route.root.as_str(), route.epoch, graph.checked_at, now)?",
     "a_reused_worker_session_does_not_identify_an_attempt", "no attempt identity from worker name", 'assert!(same_job(&job, "work", 3, "root", 7, now, now).is_none())')
rule("SCOPED-07", selection, "check_assignment",
     "task.resolve(&current.view)? ~ assignment.worker.as_str() != route.worker.session.as_str() ~ assignment.job.as_deref() != Some(route.work.as_str()) ~ assignment.attempt != route.attempt",
     "real_roster_distinguishes_delegation_from_execution_and_authorization", "plan attempt mismatch", "assert_eq!(eligible(&task, &current, Some(&grant)), Err(Reason::WrongAttempt))", sel_tests)
declaration = "harw-runtime/src/task_selection/declaration.rs"
rule("SCOPED-08", declaration, "prepare",
     "ready(view, task)? ~ record.ok_or(Reason::MissingDeclaration)? ~ ContentDigest::of(stored.bytes) ~ &id != stored.expected ~ data.version != 1 ~ data.ready != current ~ &data.request != call.request ~ data.worker_snapshot.confirm(&pair.worker_snapshot).is_none() ~ task.declaration = Some((id, current))",
     "legacy_missing_future_version_or_changed_record_never_implies_rights", "no fallback without trusted declaration", "assert_eq!(declaration::prepare(&view, &task, None, None).err(), Some(Reason::MissingDeclaration))", sel_tests)
rule("SCOPED-09", declaration, "assigned",
     "check_choice(current)? ~ input.declaration.as_ref().ok_or(Reason::MissingDeclaration)? ~ check_executor(current.route, executor)? ~ check_assignment(&task, current)? ~ admission.validate(&task, current)?",
     "controller_must_confirm_the_current_executor_even_on_reuse", "executor identity required", "assert_eq!(declaration::check_executor(&route, None), Err(Reason::MissingExecutor))", sel_tests)
rule("SCOPED-10", scoped_selection, "validate",
     "declaration::check_transition(selected, self.before, &current.view)? ~ selected.declaration != task.declaration ~ plan.parent_revision != Some(self.before.plan.revision) ~ selected.pin.resolve( ~ !PlanJobBridge::matches_admission(plan, running, record) ~ !record.admits_endpoint_attempt(",
     assigned, "check transition and lease, replay fixture", "assert_eq!(eligible(first, &current, Some(&grant)), Err(Reason::WrongAudience))", sel_tests)
rule("PLAN-20", resolver, "independent_approval",
     "agent.kind() == PrincipalKind::Model ~ agent.approval_actor().is_none() ~ human.kind() == PrincipalKind::Human ~ human.id() != agent.id() ~ human.approval_actor().as_ref() == Some(actor)",
     "embedding_is_not_an_operator_grant", "embedded human label never substitutes for agent", "assert!(!independent_approval(&operator, &operator, &actor))")
rule("PLAN-21", resolver, "authorized",
     "self.mandate.current_approval(&self.principal, &self.artifact, &self.view) ~ same_principal(&self.approver, &human) ~ independent_approval(&self.principal, &human, self.view.scope.submitter())",
     actor_test, "same approval actor cannot mask a changed principal", "assert!(!same_principal(&a, &b))")
rule("PLAN-22", resolver, "verify_session",
     "!same_principal(&state.principal, principal) ~ session.parent_session_id().is_some() ~ spawn.sandbox != self.sandbox ~ snapshot.to_string() != state.view.agent_snapshot ~ spawn.approval_actor.is_some() ~ self.current().is_none()",
     "embedding_is_not_an_operator_grant", "agent cannot answer for the human", "assert!(!independent_approval(&agent, &agent, &actor))")
rule("HOSTED-03", panel, "receive_agents", "self.receive_scoped_agents(ticket, answer, None, None)",
     ticket, "legacy wire attaches no grant", "assert!(matches!(panel.read.borrow().shown, Shown::Loading))")
rule("DISPATCH-06", scoped_selection, "live_attempt",
     "failures.checked_add(1).ok_or(Reason::WrongAttempt)",
     "hosted_failure_count_is_not_the_one_based_claim_or_plan_attempt", "overflow cannot authorize claim", "assert_eq!(scoped::live_attempt(u32::MAX), Err(Reason::WrongAttempt))", sel_tests)
rule("DISPATCH-07", worker_main, "verify_plan_dispatch",
     "services.plan().current() ~ services.plan().plan_meta(&current.id) ~ meta.archived ~ jobs.get(&claim.job.id) ~ &current, revision, &payload.task_id, payload.assignment_attempt ~ services.sandbox(), &record, claim, input, Timestamp::now()",
     "real_bridge_claim_is_bound_to_plan_tenant_payload_and_live_epoch", "refuse substituted objective", "assert!(verify(&claim, &edited).is_err())")
sdk_spec = "harwness-sdk/src/harwness.rs"
sdk_builder = "harwness-sdk/src/builder.rs"
sdk_test = "harwness-sdk/tests/embedded_session.rs"
runner_lib = "harw-agent-runner/src/lib.rs"
identity_test = "compiled_ingress_never_becomes_a_human_or_inherits_operator_permissions"
launch_test = "plan_launch_cannot_fall_back_to_inspection_child_or_unattended_approval"
rule("ACTOR-01", sdk_builder, "principal",
     "agent.assignment().len() > 1 => IngressSurface::Child ~ Principal::trusted_ingress( ~ PrincipalKind::Model, agent.root_id(), surface, PermissionTier::Observer",
     identity_test, "embedded assignment never provides approval", "assert!(principal.approval_actor().is_none())", sdk_test)
rule("ACTOR-02", sdk_builder, "validate",
     'agent.assignment().last().map(String::as_str) != Some(agent.root_id()) ~ agent.root_ir().id.to_string() != agent.root_id() ~ self.principal_id.as_deref().is_some_and(|id| id != agent.root_id()) ~ ApprovalPolicy::FullAccess) && !agent.rights().full_access ~ return Err(SdkError::invalid("approval_policy"',
     "compiled_identity_and_narrowed_approval_policy_cannot_be_overridden", "reject relabelling and automatic approval", 'assert!(matches!(automatic, Err(SdkError::InvalidInput { field: "approval_policy", .. })))', sdk_test)
rule("ACTOR-03", sdk_spec, "spec",
     "match &self.embedded ~ Some(agent) => (EntryKind::CompiledAgent, self.embedded_ingress.principal(agent)) ~ None => (EntryKind::Tui, Principal::trusted_ingress( ~ PrincipalKind::Human ~ RuntimeSpec { entry ~ principal,",
     "only_a_nonembedded_sdk_session_uses_the_local_operator", "preserve explicitly local entry", "assert!(local.principal.approval_actor().is_some())")
rule("ACTOR-04", "harw-agent-runner/src/context.rs", "compiled_ingress",
     "assignment.last().map(String::as_str) != Some(selected) ~ assignment.len() > 1 && child.is_none() ~ return Err(RunnerError::Usage( ~ return Ok(EmbeddedIngress::Child)",
     "compiled_ingress_preserves_transport_and_rejects_relabelled_children", "child cannot impersonate parent", 'assert!(compiled_ingress(Interface::Cli, Some("root"), &path, "root").is_err())')
rule("ACTOR-05", runner_lib, "run",
     "if planned && !local_plan_request(&args) ~ let (artifact, bundle) = match load() ~ EmbeddedAgent::from_bundle(bundle.clone(), &artifact) ~ verify::check_linked_tools(&agent) ~ Launch::Plan { session, attachment } ~ iface::cli::run_with_session(ctx, move |host| host.session_with_plan(&session, attachment))",
     launch_test, "refuse inspection or automatic approval", "assert!(!local_plan_request(&RunnerArgs::parse(args)?))")
rule("ACTOR-06", sdk_spec, "session_with_plan",
     'EmbeddedIngress::Cli | EmbeddedIngress::Tui ~ Some(ApprovalPolicy::FullAccess) ~ agent.assignment().len() == 1 && agent.rights().tools.contains("py3.plan") ~ self.open(SessionStart::Plan(id.to_core()?, attachment))',
     launch_test, "local single root, launcher refusal test", "assert!(!local_plan_request(&child))", runner_lib)
rule("ACTOR-07", sdk_spec, "open",
     "SessionStart::Plan(id, attachment) => builder.root_session_id(id).python_plan(attachment) ~ let assembly = builder.build() ~ .new_root_session(root_id, event_tx, turn_tx, None)",
     "required_plan_without_independent_host_owner_denies_sdk_session", "required owner absence blocks startup", "assert!(matches!(sdk.session(), Err(harwness_sdk::SdkError::Setup { detail })", sdk_test)
peer = "harw-session-host/src/identity.rs"
peer_test = "remote_agent_connection_cannot_carry_an_operator_or_a_wider_grant"
rule("ACTOR-08", "harw-session-host/src/host.rs", "connect_with_presence",
     "let identity = identity.bind_remote_tool_peer()? ~ identity.validate()? ~ self.connect_validated(identity, ordinary_presence)",
     peer_test, "strip agent-sourced operator before connection", 'id.actor_label() == "workspace-agent:peer-seven"', peer)
rule("ACTOR-09", peer, "bind_remote_tool_peer",
     'self.authenticated_node.as_ref().ok_or_else(denied)? ~ self.authenticated_key_fingerprint.is_none() ~ self.principal.kind() != PrincipalKind::Model ~ self.principal.tier() != PermissionTier::Observer ~ self.principal.id() != agent.id ~ agent.tools.names().any(|t| !matches!(t, "fs.read" | "fs.list")) ~ self.actor = ApprovalActor::ChannelPeer ~ PeerId::try_from_str(node.as_str())',
     peer_test, "unknown key, wrong role or wider registration denied", "assert!(unpinned.bind_remote_tool_peer().is_err())")

derived = "harw-core/src/child_controller/assigned_read.rs"
controller = "harw-core/src/child_controller.rs"
grants_test = "harw-core/src/child_controller/tests/temporary_grants.rs"
assignment_test = "assigned_read_consumes_exactly_one_turn_and_propagates_revocation"
powers_test = "appointing_an_agent_never_mints_onward_rights"
for num, path, caller, guards in [
    (1, assembly, "build", "spec.principal.kind() != harw_types::PrincipalKind::Human ~ assigned_reader.is_some() && (root_session_id.is_none() || !local_read_eligible) ~ build_spawner( ~ if let Some(owner) = assigned_reader ~ spawner.as_ref().ok_or_else(refuse)?.bind_assigned_reader( ~ spec.principal.clone(), actor, ir.snapshot_id()"),
    (2, derived, "bind_assigned_reader", "self.child_backend.is_none() ~ human.approval_actor().as_ref() == Some(&actor) ~ registered.snapshot.as_ref() == Some(&root_snapshot) ~ registered.spawn_context.approval_actor.as_ref() == Some(&actor) ~ self.assigned_reader.set(Binding"),
    (3, derived, "reader_route", "self.child_record(&input.parent_session_id) ~ self.child_record(&supervisor.parent) ~ issuer.parent != binding.root ~ handoff: input.handoff_call_id.clone() ~ !self.matches_reader(&route) ~ Ok(Some((binding, route)))"),
    (4, derived, "matches_reader", 'top.snapshot_id() != route.issuer.snapshot ~ leaf.snapshot_id() != route.worker_snapshot ~ sub.role() != AgentRoleId::ChildOrchestrator ~ !top.spawn_contract().child_orchestrators().contains(&route.supervisor.role) ~ !top.spawn_contract().pass_on_tools().iter().any(|t| t == "fs.read") ~ !sub.spawn_contract().delegation_targets() ~ leaf.tool_surface().admitted().iter().any(|t| t != "fs.read")'),
    (5, derived, "covers", "self.route == *route ~ !self.fence.revoked() ~ self.user_mandate.complete() && self.inherited.complete() ~ a.authority_epoch > 0 && a.revision > 0 ~ &a.family, &a.clan, &a.cell ~ self.expires > now ~ Duration::from_secs(60)"),
    (6, derived, "read_ceiling", "tools.is_tool_enabled(&read) ~ sandbox.ensure_child_of(&bound).is_ok() ~ self.external_root_parent.as_ref() ~ root_snapshot.as_ref() == Some(&route.root_snapshot) ~ current(&route.issuer) && current(&route.supervisor) ~ holds(&route.root) && holds(&route.issuer.session) ~ sandbox.network_scope().is_empty()"),
]:
    rule(f"DERIVE-{num:02d}", path, caller, guards, powers_test, "require all powers, unit test of authority cut only",
         "assert!(!Powers { issue_derived_read: false, ..all }.complete())", derived)
for num, path, caller, guards, observation in [
    (7, controller, "admit_inner", "self.assigned_read(role_name, &input)? ~ self.read_ceiling(&manager, &release.route, &sandbox) ~ self.grants.reserve_assigned(&facts, release ~ if assigned.is_some() && reservation.is_none() ~ !assigned_receipt::live_parents(release, &active, Timestamp::now()) ~ max_tool_calls: Some(1) ~ crate::session::tool_binding(child_session.registry(), \"fs.read\") ~ !reservation.attach(&child, Instant::now()) ~ release.fence.attach(&child_cancel)", "assert!(res.attach(&child, now))"),
    (8, grant_call, "reserve_assigned", 'state.spent.insert(id.clone()) ~ release.fence.revoked() || release.expires <= now ~ facts.worker != route.worker ~ facts.policy.permission_of("fs.read") != Some(Permission::ReadWorkspace) ~ facts.delegable.explicitly_denies_tool ~ state.grants.push(Grant ~ uses_left: Some(0)', 'assert!(book.reserve_assigned(&facts, &release, "inspect".into(), now).is_none())'),
    (9, controller, "run_child_with_approvals", "self.grants.claim_assigned_turn(child, &mut input, Instant::now()) ~ self.check_grant_in_force(child)? ~ self.mark_running(child)? ~ self.grants.worker_running(child)", "assert!(book.claim_assigned_turn(&child, &mut input, now).is_err())"),
    (10, grant_call, "claim_assigned_turn", "g.assigned.is_some() && g.started(child) ~ grant.assigned_task.as_ref() ~ text != task ~ !input.metadata.is_null() ~ input.user_text = grant.assigned_task.take()", 'assert!(book.claim_assigned_turn(&child, &mut TurnInput::user("replace"), now).is_err())'),
    (11, derived, "invalidate", "self.invalid.store(true ~ self.worker.get() ~ token.cancel(CancelReason::Parent)", "assert!(cancel.is_cancelled())"),
    (12, grant_call, "sweep", 'grant.assigned.as_ref().is_some_and(Revocation::revoked) ~ grant.finish("mandate_revoked") ~ grant.end.is_some_and(|end| end <= now)', "assert!(!book.worker_may_run(&child, now))"),
]:
    rule(f"DERIVE-{num:02d}", path, caller, guards, assignment_test, "one assigned turn, reservation fixture only", observation, grants_test)
rule("DERIVE-13", grant_call, "run_ended", '&grant.giver == session || grant.path.contains(session) ~ grant.finish("run") ~ workers.push(worker.child.clone())',
     "ending_an_intermediate_run_also_removes_transit_authority", "intermediate termination closes descendant grants", "assert!(tree.view(&tree.coding).rights.is_empty())", grants_test)
review = "harw-cli/src/job_worker_work_driver_writer.rs"
review_test = "isolated_model_stages_candidate_under_real_parent_permit_without_ambient_context"
rule("REVIEW-01", review, "run",
     "Arc::ptr_eq(&sink.store, &spawner.job_store) ~ spawn_blocking(move || authorize()) ~ candidate.manifest.owner = Some(owner_binding( ~ Arc::clone(&spawner.review_current) ~ store.hold_live_lease(&token) ~ current()? ~ guard.still_live() ~ state.persist(&check)? ~ state.publish_review(receipt, &view, &control, &check)?",
     review_test, "review edition only, no checkout write", 'assert_eq!(published, b"after")')
rule("REVIEW-02", review, "publish_review",
     "self.verify_sources(view)? ~ create_private(&dir ~ verify(&dir)? ~ self.verify_sources(view)? ~ let stop = control.cancellation.borrow() ~ harw_fsutil::rename_noreplace_at( ~ same_dir(&dir, &published)? ~ verify(&published)?",
     "review_edition_rejects_stale_preimage_stop_missing_owner_and_replay", "reject substitution and duplicate publication", "assert!(state.publish_review(receipt, &base, &control, &|| Ok(())).is_err())")
rule("REVIEW-03", "harw-tools/src/sandbox_guard.rs", "check_review_read",
     "ctx.session_id() != assigned_session ~ ctx.lifetime_guard().is_none() ~ !view.permissions().iter().eq([Permission::ReadWorkspace]) ~ !view.write_scope().allows_path(path) ~ return Err(",
     "review_read_requires_exact_metered_session_and_read_only_view", "only the metered assigned view", "assert!(check_review_read(&context, &SessionId::new(), &view, path).is_err())")
rule("REVIEW-04", "harw-tool-fs/src/read.rs", "read_file",
     "harw_tools::sandbox_guard::exact_worker_view(ctx) ~ !ctx.sandbox().write_scope().allows_path(path) ~ crate::tree::Workspace::open_strict( ~ root.open_any(path) ~ metadata.nlink() != 1 ~ after.ctime_nsec() == metadata.ctime_nsec()",
     "exact_worker_read_refuses_neighbor_alias_and_shared_inode", "deny neighboring files, shared inode and symlink", 'assert!(matches!(read("owned")?, ToolOutput::Error { .. }))')
bridge = "harw-plan-bridge/src/job_bridge.rs"
outbox = "harw-cli/src/job_worker/plan_receipt.rs"
committed = "committed_artifact_outbox_recovers_once_after_approval_and_independent_reread"
rule("RECEIPT-01", bridge, "artifact_spec",
     "let [criterion] = node.acceptance_criteria.as_slice() ~ [VerificationStep::Artifact { path }] ~ [PathOrSymbol::Path(allowed)] ~ strip_prefix(ARTIFACT_CONTRACT)? ~ path != allowed ~ validate_source_path(path)",
     "exact_artifact_refuses_ambiguous_mixed_unpinned_or_unsafe_contracts", "reject ambiguous input and wrong scope", "assert!(artifact_spec(&changed).is_none())")
rule("RECEIPT-02", bridge, "on_job_completed_checked",
     "assigned_callback_node(snapshot, task, work_id, assignment_attempt)? ~ if requires_criterion_receipt(snapshot, node) ~ return Err(callback_rejected(",
     "legacy_callback_excludes_criteria_verification_and_goal_bound_work", "ordinary summary cannot discharge criterion", "assert!(requires_criterion_receipt(&plan, &node))")
for num, path, caller, guards in [
    (3, bridge, "node_payload", 'if artifact_opt_in(node) ~ payload["artifact_contract"] = json!({ ~ "inputs": node.input_contracts ~ "outputs": node.output_contracts'),
    (4, worker_main, "execute_plan_node_claim", 'verify_plan_dispatch( ~ derive_plan_node_sandbox( ~ if requests_write ~ if input.get("artifact_contract").is_some() ~ return plan_receipt::verify('),
    (5, outbox, "verify", "check_claim_fence(&claim) ~ verify_plan_dispatch( ~ budget.charge_tool_call( ~ jobs.record_usage( ~ PlanJobBridge::verify_artifact_claim( ~ budget.charge_wall( ~ jobs.record_usage( ~ check()? ~ JobOutcome::Succeeded { result }"),
    (6, bridge, "verify_artifact_claim", "jobs.hold_live_lease(&claim.token) ~ jobs.get(&claim.job.id) ~ !record.admits_endpoint_attempt( ~ plan.apply_snapshot_checked( ~ confirmed_artifact(snapshot, meta, &receipt) ~ held.still_live() ~ observe_artifact(node, &record, sandbox) ~ held.still_live() ~ !receipt.matches(&current, node, &record)"),
    (7, bridge, "observe_artifact", "workspace_key(sandbox, record)? ~ artifact_spec(node) ~ Scope::new(sandbox.workspace().canonical_root()) ~ opened_artifact_base( ~ !sandbox.write_scope().allows_path( ~ read_pinned_artifact(&scope, path, expected, None)"),
    (8, worker_main, "run_one", 'let artifact = input.get("artifact_contract").is_some() ~ .run( ~ worker_id: WORKER_ID.to_owned() ~ Ok(_) => ~ plan_receipt::reconcile(plan, &self.store, Some(work_id.clone()), &self.context).await'),
    (9, worker_main, "poll_ready_jobs", "lane.assembles ~ plan_receipt::reconcile(plan, &services.store, None, &services.context).await ~ PlanJobBridge::recover_pending_admissions("),
    (10, outbox, "reconcile", "services.plan().current() ~ PlanNodeStatus::InProgress ~ PlanJobBridge::assigned_admission_id(node) ~ jobs.get(&work) ~ record.job.state == JobState::Completed ~ PlanJobBridge::publish_artifact_result("),
    (11, bridge, "publish_artifact_result", "ArtifactReceipt::from_terminal( ~ receipt.actor != actor || receipt.worker != worker ~ PlanAction::AttachEvidence ~ PlanAction::SetStatus ~ plan.apply_snapshot_checked( ~ confirmed_artifact( ~ observe_artifact(node, &record, sandbox)"),
    (12, bridge, "matches_admission", "node.status == PlanNodeStatus::Completed && requires_criterion_receipt(snapshot, node) ~ return Self::artifact_receipt(snapshot, node, record).is_some() ~ Self::matches_admission_input(snapshot, node, record)"),
    (13, bridge, "artifact_receipt", "ArtifactReceipt::from_terminal(plan, node, record)? ~ [evidence] = node.evidence.as_slice() ~ evidence.digest == Some(artifact_hash(record)?)"),
]:
    rule(f"RECEIPT-{num:02d}", path, caller, guards, committed, "exact observation with terminal outbox and Plan CAS, bridge fixture", "assert!(receipt(&fabricated).is_none())", bridge)
lease_test = "lease_display_requires_the_current_chat_read_and_live_incarnation"
lease_source = "harw-session-host/src/overview.rs"
local_jobs = "harw-tui/src/app/jobs_glue/plan_jobs.rs"
rule("DISPLAY-01", lease_source, "scan_session",
     "!visible(store, tenant, record) || !belongs_to(record, session) ~ row.session_id = Some(session.to_owned()) ~ row.lease = lease_observation(record, now)",
     "a_chat_gets_exactly_the_jobs_that_name_it", "keep holder off public job list", "assert!(listed.jobs.iter().all(|row| row.lease.is_none()))")
rule("DISPLAY-02", lease_source, "lease_observation", "active_lease(record, now)? ~ record_revision: record.revision ~ lease_epoch: lease.epoch ~ job_attempt: record.job.attempts.checked_add(1)? ~ claim.current_at(",
     "expired_claim_is_history_without_a_live_holder_or_running_duration", "expired claim has no live holder", "assert!(lease_observation(&before, claim.lease.expires_at).is_none())")
rule("DISPLAY-03", "harw-protocol/src/session_wire.rs", "current_at",
     "self.work_id == work ~ self.worker_id.bytes().all( ~ self.record_revision > 0 ~ failures.checked_add(1) == Some(self.job_attempt) ~ self.heartbeat_ms <= checked_ms ~ now_ms < self.expires_ms",
     lease_test, "deny expired observations", 'assert!(current_lease(&job, "chat", now, late).is_none())', panel)
rule("DISPLAY-04", hosted_assignment, "same_job", "super::current_lease(job, root, checked, now)? ~ job.attempts != attempt || sample.lease_epoch != epoch ~ expires.min(",
     "a_reused_worker_session_does_not_identify_an_attempt", "epoch belongs to job at root", 'assert!(same_job(&job, "work", 4, "root", 6, now, now).is_none())')
rule("DISPLAY-05", local_jobs, "snapshot", "record.scope.tenant() != workspace.tenant() ~ jobs.is_ordinary_profile_job(&record) ~ PlanJobBridge::matches_admission( ~ live_claim(&record, Timestamp::now()) ~ PlanJobBridge::artifact_receipt( ~ jobs.get(&record.job.id).ok()? != record ~ current.revision == plan.revision",
     committed, "derive historical row only from the bridge receipt", "assert!(receipt(&foreign).is_none())", bridge)
rule("DISPLAY-06", "harw-tui/src/app/render.rs", "draw_cards", "for sample in super::jobs_glue::plan_jobs::lines(app)",
     "local_sample_never_outlives_the_claim_or_read_window", "render time bounded samples", "assert!(!visible(&row, now, now + 2 * JOBS_REFRESH_INTERVAL, wall))", local_jobs)

jobs_cmd = "harw-cli/src/jobs_cmd.rs"
pin_test = "local_artifact_pin_rejects_another_operator_and_changes_with_revision"
admit_test = "exact_opt_in_rejects_stale_unconfirmed_and_foreign_work_without_admitting_siblings"
rule("ADMIT-01", jobs_cmd, "run",
     "JobsAction::ProposeArtifact ~ return verify_artifact( ~ JobsAction::VerifyArtifact ~ return verify_artifact( ~ operation_for(a)?",
     "jobs_verify_artifact_requires_an_explicit_project_task_and_revision", "no tenant override from CLI", "assert!(Cli::try_parse_from(impersonate).is_err())", "harw-cli/src/cli/tests.rs")
rule("ADMIT-02", jobs_cmd, "verify_artifact",
     "discovered.root != project ~ local_principal(IngressSurface::Cli) ~ principal.kind() != PrincipalKind::Human ~ spec.embedded.is_some() ~ LocalMemory::resolve( ~ ProjectMemoryState::Ordinary ~ root_sandbox(EntryKind::Tui, &project) ~ ScopedPlanStore::new( ~ local.check_session(None)? ~ !harw_runtime::ledger_matches(context, &jobs) ~ PlanJobBridge::propose_artifact( ~ crate::job_worker::local_artifact_base( ~ max_tokens: Some(0), max_tool_calls: Some(1) ~ PlanJobBridge::admit_artifact_verification(",
     pin_test, "local operator check, ordinary ledger and zero model tokens", 'assert!(pin("foreign", 1).is_err())', worker_main)
rule("ADMIT-03", bridge, "propose_artifact",
     "ApprovalActor::Operator ~ ContractRef::new( ~ VerificationStep::Artifact ~ artifact_spec(&node) ~ plans.create_proposed_for_tenant( ~ plans.switch_plan( ~ plans.apply_snapshot_checked( ~ meta.approval != harw_plan::PlanApproval::Proposed ~ !view.nodes.is_empty()",
     "proposal_cannot_approve_itself_or_replace_an_existing_plan", "proposal remains unapproved and unassigned", "assert!(current.nodes[0].assignment.is_none())")
rule("ADMIT-04", bridge, "admit_artifact_verification",
     "current.revision != expected ~ artifact_spec(node).is_none() ~ node.status == PlanNodeStatus::Ready ~ expected.value().checked_sub(2) ~ let template = make_template(source)? ~ current.tenant.as_ref() != Some(template.scope.tenant()) ~ record.job.state != JobState::Pending ~ record.scope != template.scope || record.input != input ~ meta.approval != harw_plan::PlanApproval::Confirmed ~ ensure_job_admitted( ~ pending()? ~ assignment_actions( ~ pending()? ~ plan.apply_snapshot_checked( ~ publish_bound_job(",
     "pending_artifact_requires_fresh_opt_in_matching_the_original_project_pin", "different project cannot resume", "assert!(resume(&other).is_err())")
rule("ADMIT-05", worker_main, "local_artifact_base",
     "scope.tenant() != workspace.tenant() ~ scope.submitter() ~ workspace.canonical_root() != root ~ PlanJobBridge::artifact_base(root, scope, plan, task, revision)",
     pin_test, "operator and filesystem identity bound", 'assert!(pin("foreign", 1).is_err())')
rule("ADMIT-06", worker_main, "execute_plan_node_claim",
     'PlanNodePayload::parse(&input) ~ input.get("artifact_contract").is_some() ~ plan_receipt::local_services(&services, &job_store, context, &claim.scope, &payload) ~ Err(reason) => return JobOutcome::Blocked { reason } ~ PlanJobBridge::execution_binding_revision( ~ verify_plan_dispatch( ~ return plan_receipt::verify(',
     admit_test, "no unbound read through generic lane", "assert!(offer(&id, source, &foreign).is_err())", bridge)
rule("ADMIT-07", outbox, "local_services",
     "local_artifact_base( ~ payload.contract.base_revision != pin ~ payload.read_scope.len() != 1 ~ !base.sandbox().permissions().contains(Permission::ReadWorkspace) ~ LocalMemory::resolve( ~ home.project.root != project ~ !harw_runtime::ledger_matches(home, jobs) ~ memory.check_session(None)? ~ FileWriteScope::exact_files( ~ !exact.is_subset_of(base.sandbox().write_scope()) ~ local.restrict(&PermissionRequest::from_permissions([Permission::ReadWorkspace]) ~ PlanNodeServices::new(",
     pin_test, "worker rebinds only one read in authenticated profile", 'assert!(pin("foreign", 1).is_err())', worker_main)
rule("ADMIT-08", outbox, "reconcile",
     "record.job.state == JobState::Completed ~ PlanNodePayload::parse(&record.input) ~ local_services(&services, &jobs, &context, &record.scope, &payload) ~ let Ok(bound) = local else ~ PlanJobBridge::publish_artifact_result( ~ bound.sandbox()",
     committed, "repeat project binding before outbox consumption", "assert!(receipt(&foreign).is_none())", bridge)
rule("REVIEW-05", driver, "execute_work_driver_claim",
     "revision::Gate::new( ~ gate.validate().await ~ let spawner = JobTurnSpawner ~ review_current: ~ project.check()? ~ gate.review_current()",
     "test_claim_revoked_during_round_cannot_publish_checkpoint", "recheck project plus live launch at review boundary", "assert_eq!(state_of(&harness)?, before)")
rule("REVIEW-06", "harw-cli/src/job_worker_work_driver_revision.rs", "review_current",
     "self.current()? ~ self.goals.parent.as_ref() ~ parent.jobs.get(&parent.token.work_id) ~ crate::chat_work_driver::require_active_binding(",
     "test_claim_revoked_during_round_cannot_publish_checkpoint", "require launch binding on review even for ordinary jobs", "assert_eq!(state_of(&harness)?, before)", driver)

rule("ADMIT-09", bridge, "opened_artifact_base",
     "opened.root_fd().try_clone_to_owned() ~ std::fs::File::from(fd).metadata() ~ !meta.is_dir() ~ opened.root(), meta.dev(), meta.ino(), scope, plan, task, revision ~ ContentDigest::of(&bytes)",
     pin_test, "bind actual root descriptor and original revision", 'assert!(pin("foreign", 1).is_err())', worker_main)
rule("ADMIT-10", worker_main, "poll_ready_jobs",
     'is_plan_node_kind(&kind) && record.input.get("artifact_contract").is_some() ~ PlanNodePayload::parse(&record.input) ~ local_artifact_base( ~ != Some(&payload.contract.base_revision) ~ continue ~ .run_one(record.job.id.clone(), record.input.clone(), kanban)',
     "pending_artifact_requires_fresh_opt_in_matching_the_original_project_pin", "skip foreign projects before claiming", "assert!(resume(&other).is_err())", bridge)
rule("ADMIT-11", bridge, "matches_admission_input",
     'record.input ~ if artifact_opt_in(node) ~ artifact_work_id(&snapshot.id, &node.id, revision, &contract.base_revision) ~ identity.as_ref().ok() != Some(&record.job.id) ~ node_payload(',
     "pending_artifact_requires_fresh_opt_in_matching_the_original_project_pin", "different projects cannot alias IDs", "assert_ne!(work, foreign)")
rule("ADMIT-12", bridge, "artifact_opt_in", "node.input_contracts.iter().any(|c| c.as_str().starts_with(ARTIFACT_CONTRACT))",
     committed, "generic admission cannot claim opt-in", 'assert!(PlanJobBridge::admit_ready_nodes(&plan, &jobs, &template, "owner").is_err())')
# The local issuer is deliberately narrower than ordinary delegation.
local_reader = "harw-runtime/src/assigned_read.rs"
child_ui = "harw-tui/src/app/child_approvals.rs"
child_receipt = "harw-core/src/child_controller/assigned_receipt.rs"
child_runtime = "harw-runtime/src/task_selection/assigned_child.rs"
ui_test = "full_access_never_answers_either_assigned_read_decision"
attach_test = "local_attachment_is_single_owner_and_drop_fences_consumed_reads"
replay_test = "cancelled_reviews_cannot_replay_or_reuse_an_epoch"
scope_test = "assigned_read_never_widens_a_path_or_ignores_a_forbidden_scope"
input_test = "release_input_pins_parent_handoff_text_and_even_empty_context_shape"
for n, src, fn, anchors, case, observation, expected in [
    (14, assembly, "build", "assigned_reader.is_none() && local_read_eligible && personal_work.is_none() ~ plan_services.as_ref(), uia_ir.as_ref() ~ crate::assigned_read::LocalReader::new( ~ spawner.bind_assigned_reader( ~ local_reader = Some(owner)", attach_test, "assert!(fence.revoked())", "bind one UI owner only"),
    (15, controller, "spawn_child", "self.prepare_assigned_read( ~ suggestions.is_some() ~ .await? ~ self.admit(role, input, sandbox, suggestions)", replay_test, 'assert!(book.reserve("read-1").is_err())', "no replay before admission"),
    (16, derived, "prepare_assigned_read", "self.reader_route(worker, input)? ~ tools.is_tool_enabled(&read) ~ tools.explicitly_denies_tool(&read) ~ !self.read_ceiling(&manager, &route, sandbox) ~ binding.owner.review(offer, input).await?", scope_test, "assert!(!workspace_read(&all, &[], &narrow))", "refuse broader scopes before asking"),
    (17, derived, "assigned_read", "self.reader_route(worker, input)? ~ binding.owner.consume(&route, input)? ~ !r.covers(&route, Instant::now())", input_test, "assert!(!same_input(&input, &bad))", "consume exact handoff"),
    (18, local_reader, "resolve", "human.kind() != PrincipalKind::Human ~ route.handoff != input.handoff_call_id ~ meta.approval != PlanApproval::Confirmed ~ goal.plan_revision != Some(plan.revision) ~ n.status == PlanNodeStatus::InProgress ~ !workspace_read( ~ assigned.job.is_some() ~ assigned_read::criterion(node)? ~ default_organization() ~ clan.leader.id.to_string() != definitions[1] ~ family.workers.iter() ~ current_goal.revision != goal.revision ~ current_plan.revision != plan.revision", scope_test, "assert!(workspace_read(&narrow, &[], &[]))", "no JobRoot or path narrowing without enforcement"),
    (19, local_reader, "review", ".reserve(&key)? ~ self.resolve( ~ self.ask(&offer, &assignment, input, APPOINT, expires).await? ~ self.resolve( ~ self.ask(&offer, &assignment, input, EXECUTE, expires).await? ~ offer.release( ~ book.pending.insert(", replay_test, 'assert!(book.reserve("read-1").is_err())', "separate single-use appointment and execution"),
    (20, local_reader, "consume", "book.pending.remove(key) ~ !same_input(&pending.input, input) ~ !release.covers(route, Instant::now()) ~ self.resolve( ~ book.closed ~ book.live.insert(", input_test, "assert!(!same_input(&input, &bad))", "reject changed handoff"),
    (21, local_reader, "revoke", "fence.invalidate() ~ spawner.revoke_grant(", attach_test, "assert!(fence.revoked())", "detach invalidates issued grants"),
    (22, child_ui, "approve_waiting_in_mode", "prompt.requires_explicit_operator() ~ if prompt.requires_explicit_operator() ~ queue.push_back(prompt)", ui_test, "assert!(!approve_waiting_in_mode(&mut app, Some(ApprovalMode::FullAccess)))", "mode never supplies appointment"),
    (23, child_ui, "decide", "prompt.requires_explicit_operator() ~ r.owns_assigned_read_ui(app.session_id(), attached) ~ matches!(choice, ApprovalChoice::Approve) ~ ChildApprovalAnswer::Reject", ui_test, "assert!(matches!(answer.try_recv(), Ok(ChildApprovalAnswer::Reject { .. })))", "reject automatic or detached decisions"),
    (24, child_ui, "attach", "runtime.attach_assigned_read_ui(app.session_id(), spawner, broker.clone())", attach_test, "assert!(fence.revoked())", "bind actual runtime and spawner"),
]:
    rule(f"DERIVE-{n}",src,fn,anchors,case,expected,observation,child_ui if case == ui_test else local_reader)
child_test = "child_receipt_requires_registration_attempt_handoffs_and_live_parent_leases"
for n, src, fn, guards, observation in [
    (1, controller, "admit_inner", "assigned_receipt::live_parents(release, &active, Timestamp::now()) ~ !reservation.attach(&child, Instant::now()) ~ AssignedChildReceipt::registered(release, &child, &active) ~ assigned_receipt,", "assert!(!tree.spawner.assigned_child_current(&receipt))"),
    (2, child_receipt, "live_parents", "a.attempt.parse::<u32>() ~ release.covers(r, Instant::now()) && release.live_in(active) ~ now < top.lease_expires_at && now < sub.lease_expires_at", "assert!(!receipt.current_chain(&active))"),
    (3, child_receipt, "chain", "!live_parents(release, active, now) ~ worker.parent != *supervisor ~ worker.handoff_call_id != r.handoff ~ lease(issuer)?, lease(supervisor)?, lease(child)?", "assert!(AssignedChildReceipt::registered(release(bad), &reader, &active).is_none())"),
    (4, child_receipt, "assigned_child_current", "self.active.try_lock() ~ self.cancellations.try_lock() ~ self.child_tasks.try_lock() ~ task.assigned_receipt.as_ref() ~ !token.is_cancelled() ~ receipt.current_chain(&active) ~ self.grants.assigned_worker_live(", "assert!(!tree.spawner.assigned_child_current(&receipt))"),
    (5, grant_call, "assigned_worker_live", 'self.state.try_lock() ~ g.id == release.id.to_string() ~ !f.revoked() ~ g.uses_left == Some(0) ~ g.giver == r.root ~ g.rights.tools.iter().map(String::as_str).eq(["fs.read"])', "assert!(!tree.spawner.assigned_child_current(&receipt))"),
]:
    rule(f"CHILD-{n:02d}",src,fn,guards,child_test,"require registered child and active parent leases",observation,grants_test)
for n, src, fn, guards in [
    (6,child_runtime,"assigned_child_for_plan","spawner.assigned_children(self.root_session_id()) ~ self.assigned_child_live(r) ~ matches_assignment( ~ matched.any( ~ services.plan.current() ~ services.goal.current() ~ matches_assignment( ~ self.assigned_child_live(&receipt)"),
    (7,child_runtime,"assigned_child_live","&route.root == self.root_session_id() ~ &route.human == self.principal() ~ &route.workspace == self.sandbox().workspace() ~ s.assigned_child_current(receipt)"),
    (8,"harw-tui/src/app/jobs_glue/plan_jobs.rs","snapshot","runtime.assigned_child_for_plan(&plan) ~ child.lease_expires_at() ~ sanitize_inline(child.child().as_str()), role, pin.attempt, task, pin.revision ~ child.route().supervisor.session.as_str() ~ sanitize_inline(&pin.clan) ~ pin.goal_revision ~ child: Some(child)"),
    (9,"harw-tui/src/app/jobs_glue/plan_jobs.rs","lines","line.child.as_ref().is_none_or(|child| runtime.assigned_child_live(child))"),
]:
    rule(f"CHILD-{n:02d}",src,fn,guards,"child_admission_rejects_reassignment_foreign_goal_and_job_alias","wrong assignment omitted from local sample","assert!(!valid(&plan, &goal))",child_runtime)
edition = "harw-cli/src/job_worker_work_driver_writer.rs"
for n,src,fn,guards in [
    (10,driver,"resolve","entry.origin.as_str() ~ entry.ir.as_ref() ~ definition: harw_types::ContentDigest::of(&bytes)"),
    (11,"harw-cli/src/job_worker_work_driver_revision.rs","review_current","let before = binding()? ~ require_active_binding( ~ if binding()? != before"),
    (12,edition,"execute",'(this.review_current)().map_err(|_| "candidate review unavailable")? != this.launch ~ state.replace('),
    (13,edition,"run","if current()? != launch ~ state.manifest.worker_definition != Some(definition) ~ state.publish_review("),
    (14,edition,"publish_review","let effect = verify(&published)? ~ if effect != prepared"),
]:
    rule(f"REVIEW-{n}",src,fn,guards,"isolated_model_stages_candidate_under_real_parent_permit_without_ambient_context","launch-bound review only",'assert!(!manifest["worker_definition"].is_null())',edition)
rule("REVIEW-15",edition,"verify_sources","view.write_scope() != &exact ~ self.manifest.worker_definition.is_none() ~ source.preimage != candidate.preimage ~ source.source_uid != candidate.source_uid ~ source.source_ctime != candidate.source_ctime","review_rejects_missing_launch_worker_scope_expansion_and_owner_drift","reject changed scope or preimage","assert!(state.verify_sources(&wider).is_err())")
wstore = "harw-session-store/src/approval.rs"
wtest = "only_a_current_independent_hosted_human_can_review_a_job"
wbackend = "harw-session-host/src/durable_approvals.rs"
for n, src, fn, anchors in [
    (1,"harw-session-host/src/host.rs","respond_sync","self.identity.agent.is_some() || self.identity.principal.kind() == harw_types::PrincipalKind::Model ~ self.require_transport_admission()? ~ self.host.with_approval_epoch( ~ self.host.approvals.resolve_at_ingress( ~ &self.identity ~ state.record.tenant.as_ref()"),
    (2,wbackend,"resolve_at_ingress","identity.agent.is_some() ~ identity.tenant.as_ref() == Some(*t) ~ identity.principal.kind() == harw_types::PrincipalKind::Human ~ id == identity.principal.id() ~ self.resolve_bound("),
    (3,wbackend,"resolve_bound","validate_response( ~ Some((principal, tenant)) => self.store.resolve_hosted_human( ~ None => self.store.resolve_hosted_response("),
    (4,wstore,"resolve_hosted_human","principal.kind() != PrincipalKind::Human ~ id == principal.id() ~ self.resolve_inner( ~ human: Some((principal, tenant))"),
    (5,wstore,"resolve_inner","self.payload(session, request)? ~ decision == ReviewDecision::ApprovedOnce ~ record.tenant.as_ref() == Some(*tenant) ~ self.is_hosted_turn(session, request)? ~ expires.min(*deadline) ~ HumanWitness::bind( ~ self.persist_resolution(&resolved_path, &resolution, witness)?"),
    (6,wstore,"verify_hosted_job_locked",'review.actor.kind() != PrincipalKind::Model ~ review.scope.submitter() != review.reviewer ~ review.reviewer_principal.tier() < harw_types::PermissionTier::Operator ~ serde_json::to_value(review.actor)? ~ serde_json::to_value(review.scope)? ~ response.decision != ReviewDecision::ApprovedOnce ~ now >= witness.expires ~ witness.human != serde_json::to_value(review.reviewer_principal)? ~ HumanWitness::bind( ~ witness.digest != bound.digest'),
    (7,"harw-tool-frontend/src/handoff.rs","check_review","self.job_input(wire)? ~ store.verify_hosted_job( ~ reviewer_principal: &self.route.reviewer_principal ~ saved != serde_json::to_value(wire) ~ record.issued_at != wire.requested_at ~ done.decision != ReviewDecision::ApprovedOnce"),
]:
    rule(f"WITNESS-{n:02d}",src,fn,anchors,wtest,"legacy yes, self-review and expired witness denied","assert_eq!(store.verify_hosted_job(&review, &clock).is_ok(), attested)",wstore)
mechanics = "harw-job-store/src/mechanics.rs"
routes = "harw-job-core/src/job.rs"
test_unmounted = "reserved_jobs_without_host_never_enter_prompt_or_claim"
test_store = "generic_claim_and_success_cannot_take_reviewed_jobs"
for n,src,fn,anchors in [
    (1,routes,"review_route",'name == Self::FRONTEND_PROJECTION ~ name == Self::PYTHON_REVIEWED ~ "frontend" | "py3" | "python" | "node" | "nodejs" ~ return ReviewRoute::MissingOwner'),
    (2,mechanics,"claim","record.job.kind.review_route() != harw_job_core::job::ReviewRoute::Ordinary ~ return Err(reserved(record)) ~ claim_inner("),
    (3,mechanics,"complete","record.job.kind.review_route() != harw_job_core::job::ReviewRoute::Ordinary ~ matches!(outcome, JobOutcome::Succeeded ~ return Err(reserved(record)) ~ complete_inner("),
    (4,mechanics,"renew_lapsed","record.job.kind.review_route() != harw_job_core::job::ReviewRoute::Ordinary ~ return Err(reserved(record)) ~ fenced_lease(record, token)?"),
]:
    rule(f"RESERVED-{n:02d}",src,fn,anchors,test_store,"reserved claims, success and lapsed revival refused","assert!(super::renew_lapsed(&mut ordinary, &held.token, now).is_err())" if n==4 else "assert_eq!(ordinary, original)" if n==3 else 'assert!(claim(&mut row, "generic", TTL, now, "nonce".into()).is_err())',mechanics)
rule("RESERVED-05",worker_main,"poll_ready_jobs","match record.job.kind.review_route() ~ ReviewRoute::FrontendProjection ~ slot.dispatch(services, record).await ~ continue ~ ReviewRoute::PythonReviewed ~ slot.dispatch(services, record).await ~ continue ~ ReviewRoute::MissingOwner => continue ~ !is_supported_kind(",test_unmounted,"no ambient worker fallback","assert!(provider.recorded().is_empty())")
fworker = "harw-tool-frontend/src/compiler_owner/renderer/worker.rs"
fslot = "harw-cli/src/job_worker/projection.rs"
for n,src,fn,anchors in [
    (14,fslot,"take","row.job.kind.review_route() != ReviewRoute::FrontendProjection ~ !Arc::ptr_eq(&host.store, store) ~ pending.take() ~ drop(pending) ~ taken.filter(|host| host.expected == *row)"),
    (15,fslot,"consume","!local(store, runtime, row) ~ context.reviewer != row.scope.submitter() ~ context.ctx.lifetime_guard().is_none() ~ ledger(store, context.jobs) ~ review(locked)? ~ worker::claim_one( ~ services.executions.register_guarded(claimed.token().clone(), control) ~ claimed.consume() ~ claimed.recover()"),
]:
    rule(f"FRONT-{n}",src,fn,anchors,"projection_offer_is_exact_one_shot_and_cannot_report_its_own_success","offer consumed once, no self-reported result","assert_eq!(calls.load(Ordering::SeqCst), 1)",worker_main)
rule("FRONT-16",fworker,"claim_one","assignment.ok_or(Diagnostic::Unavailable)? ~ !accepts_job_kind(&expected.job.kind) ~ preflight( ~ context.claim_projection( ~ !claim.lease.matches_token(&claim.token)","absent_assignment_cannot_claim_even_a_ready_record","no assignment cannot claim","assert!(matches!(claim_one(None, row, &runner, SignedDuration::from_secs(1))")
rule("FRONT-17",fworker,"consume","self.verify.take() ~ previous(self.recover()?) ~ owner.live(&row)? ~ check_window( ~ match owner.recover()? ~ owner.invoke(self.plan)? ~ live()? ~ verify(stage.manifest(), deadline)? ~ live()? ~ stage.commit(&peer)?","repeated_consume_never_returns_fresh_data","no second production after commitment","assert!(matches!(previous(state), Err(Diagnostic::Reconcile)))")
rule("FRONT-18","harw-job-store/src/job_record_store.rs","claim_reviewed_projection","self.records.update_locked_checked( ~ if &*row != expected ~ mechanics::claim_projection( ~ || review(expected)",claim_refusal,"locked snapshot must remain exact","assert!(!ready(&other, &route, &row.input, now))",renderer)
rule("FRONT-19",mechanics,"complete_projection","ReviewRoute::FrontendProjection ~ token.epoch != 1 ~ record.job.budget.check( ~ o.len() == 4 ~ is_some_and(is_digest) ~ complete_inner(","replay_needs_matching_terminal_outcome_and_exact_marker","completion restricted to one epoch and exact receipt shape","assert_eq!(read(None, &result), Recovery::Reconcile)",renderer)
pworker="harw-tool-python/src/supervised.rs"
pworker_tests="harw-tool-python/src/supervised/tests.rs"
pcli="harw-cli/src/job_worker/python.rs"
runner17="harw-job-runtime/src/coordinator/runner.rs"
coordinator17="harw-job-runtime/src/coordinator/runner/python.rs"
store17="harw-job-runtime/src/coordinator/store.rs"
for n,src,fn,anchors in [
    (1,pcli,"take","row.job.kind.review_route() != ReviewRoute::PythonReviewed ~ !Arc::ptr_eq(&offered.store, store) ~ pending.take() ~ drop(pending) ~ taken.filter(|offer| offer.expected == *row)"),
    (2,pcli,"dispatch","self.take(&services.store, &row) ~ (offer.dispatch)(services.clone(), self.shutdown.clone()).await"),
    (3,pcli,"for_owner","expected.job.kind.review_route() != ReviewRoute::PythonReviewed ~ &expected.job.id != payload.job() ~ ledger(&store, &jobs) ~ !payload.matches_roots( ~ !local( ~ !token.is_cancelled() ~ supervised::start(jobs, config, row, payload, Some(owner), active).await ~ shutdown.changed() ~ run.wait()"),
]:
    rule(f"SUPERVISE-{n:02d}",src,fn,anchors,test_unmounted,"default service has no backend, skip the job","assert!(!is_supported_kind(&record.job.kind))",worker_main)
for n,fn,anchors in [
    (4,"claim_python","ReviewRoute::PythonReviewed ~ record.lease_epoch != 0 ~ record.job.retry.max_attempts != 1 ~ !python_resources_match(record) ~ claim_inner("),
    (5,"python_resources_match",'input.len() != 2 ~ input.get("commitment").is_some_and(is_digest) ~ serde_json::from_value::<harw_job_core::ResourceRequest> ~ limits.validate().is_ok() ~ limits.wall_timeout == record.job.budget.max_wall'),
    (6,"complete_python","ReviewRoute::PythonReviewed ~ token.epoch != 1 ~ !python_resources_match(record) ~ harw_job_core::ExitOutcome::Exited(0).to_string() ~ completed_at >= lease.heartbeat_at ~ complete_inner("),
]:
    rule(f"SUPERVISE-{n:02d}",mechanics,fn,anchors,"python_claim_has_no_command_route_or_unbounded_retry","reject command, budget drift and foreign success","assert!(super::complete_python(&mut row, &held.token, now, succeeded()).is_err())" if n==6 else "assert!(take(&mut command).is_err())")
for n,src,fn,guards in [
    (7,coordinator17,"start_reviewed_existing","stored.lease_epoch != 0 ~ ReviewedPythonSpec::from_record(&stored)? ~ attempt_id_for(&job, 1)? ~ self.0.inner.python.set( ~ self.0.start_record("),
    (8,runner17,"start_record","python.is_some() != spec.process().is_none() ~ if reviewed ~ Some((record, Some(review))) = expected ~ return store.claim_python( ~ claim.job.id != job_id"),
    (9,store17,"claim_python","self.records().update_locked_checked( ~ if *record != expected ~ mechanics::claim_python( ~ window.set( ~ review(&expected)? ~ window.get().is_none_or("),
    (10,coordinator17,"launch","ctx.output_files.is_some() || ctx.stdio_handoff.is_some() || ctx.lease_epoch != 1 ~ driver.0.start(self, ctx)"),
    (11,runner17,"run_attempt","record.python_commitment = inner.python.get() ~ claim.lease.acquired_at ~ deadline.is_none_or( ~ spec.launch(&inner.executor, &ctx)"),
    (12,runner17,"supervise","let reviewed = inner.python.get().is_some() ~ if reviewed => ~ invalid_stream = true ~ run.cancel() ~ invalid_stream |= late_report != record.sandbox ~ if invalid_stream"),
    (13,runner17,"complete_record","inner.python.get() ~ !python::kind(&claim.job.kind) ~ store.complete_python("),
    (14,store17,"complete_python","self.records().update_locked_checked( ~ !spec.same_claim(record, claim) ~ mechanics::complete_python( ~ until.get().is_none_or("),
    (15,runner17,"matches_completion","self.python_commitment != Some(spec.commitment()) ~ self.recovered ~ self.exit != Some(ExitOutcome::Exited(0)) ~ deadline.is_expired(completed.completed_at) ~ LifecycleEvent::Spawned, LifecycleEvent::Succeed ~ job_outcome(self) == completion.outcome"),
]:
    rule(f"SUPERVISE-{n:02d}",src,fn,guards,"python_requires_locked_review_one_claim_and_matching_terminal_report","typed coordinator fixture only, deny missing review or altered terminal", 'assert!(c.finalized_attempt(&id, &attempt).map_err(ctx("tamper"))?.is_none())' if n>=13 else 'assert_eq!(result.is_success(), success)' if n>=10 else 'assert!(started.is_err())',coordinator17)
rule("SUPERVISE-16",coordinator17,"from_record","serde_json::from_value(stored.input.clone()) ~ stored.job.budget.max_wall != spec.resources.wall_timeout ~ serde_json::to_value(&spec)","reviewed_spec_rejects_program_unknowns_missing_limits_and_budget_drift","no command fallback","assert!(ReviewedPythonSpec::from_record(&bad).is_err())")
for n,fn,guards in [
    (17,"decision","review_request(review, host, current, job, record, process)? ~ host.approvals.verify_hosted_job( ~ reviewer_principal: host.reviewer"),
    (18,"reviewed","host.approvals.pending( ~ pinned != *record ~ decision(&review, host, current, &job, record, process)? ~ Self::pack("),
    (19,"start","owner.ok_or(Reject::MissingOwner)? ~ !payload.admits_registration(&payload.review.binding.reviewer, &stored, &config) ~ PythonCoordinator::new( ~ owner.review_locked( ~ live.process == payload.refs.process ~ payload.verify_live(&live.host, live.current).is_ok() && active() ~ coordinator.start_reviewed_existing(stored, review)"),
    (20,"launch","!(self.active)() ~ self.started.swap( ~ self.owner.reserve( ~ p.verify_live( ~ self.owner.paused( ~ report.satisfies(SandboxRequirement::Required) ~ with_session_revision( ~ p.verify_live( ~ worker.enforced_workspace_writes() != &empty ~ verify_attempt( ~ !active() ~ worker.release("),
]:
    rule(f"SUPERVISE-{n:02d}",pworker,fn,guards,"hosted_once_binds_actual_wire_actor_turn_agent_job_and_mandate","stale agent denied, approval fixture only",'assert!(accepted.verify_live(&Host { agent_snapshot: "changed", ..host }, &current).is_err())',pworker_tests)
rule("SUPERVISE-21",pworker,"verify_attempt","ctx.lease_epoch != 1 ~ !p.exact(stored) ~ !stored.admits_endpoint_attempt( ~ lease.holder == ctx.runner_id.as_str() ~ lease.acquired_at.checked_add(wall)","live_attempt_requires_the_exact_lease_and_durable_envelope","wall and lease checked separately","assert!(verify_attempt(&p, &ctx, &stored, proof, wall_end).is_err())",pworker_tests)
rule("SUPERVISE-22",pworker,"finish","successful(&p.job, attempt, &result)? ~ c.finalized_attempt( ~ successful(&p.job, attempt, &persisted)? ~ !p.exact(&stored) ~ adapter.owner.collect( ~ p.verify_live( ~ check_stage( ~ !(adapter.active)()","stage_cannot_escape_the_exact_attempt_target_or_byte_ceiling","staging only, no publication","assert!(check_stage(&p, &attempt, &stage).is_err())",pworker_tests)
rule("SUPERVISE-23","harw-tool-python/src/supervised/program.rs","dispatch","adapter.load_csv( ~ adapter.filter( ~ adapter.group_sum( ~ adapter.export_csv(","data_only_dispatch_checks_bytes_and_cancellation_before_entering_adapter","synthetic adapter and invalid source only","assert_eq!(adapter.0, 0)",pworker_tests)

for n,src,fn,anchors in [
    (6,"harw-cli/src/lib.rs","serve_mcp_with_owners","job_worker::run_job_worker_with_options( ~ job_worker::JobWorkerService { ~ reviewed, ~ checkout,"),
    (7,worker_main,"drive_worker_loop","let JobWorkerService { ~ reviewed.filter(|owners| owners.bound_to(services)) ~ checkout: checkout.map( ~ owners.python_slot(shutdown.clone()) ~ owners.projection_slot(shutdown.clone()) ~ let services = &mounted"),
    (8,worker_main,"open_part","services: WorkerServices { ~ python: None ~ projection: None ~ store: Arc::new(JobStore::new(&layout.root))"),
    (9,worker_main,"claimed_kind","claim.job.kind.review_route() != harw_job_runtime::job::ReviewRoute::Ordinary ~ return Err( ~ !is_released_source_kind("),
]:
    rule(f"RESERVED-{n:02d}",src,fn,anchors,test_unmounted,"no default, ambient or project-specific host", "assert!(provider.recorded().is_empty())",worker_main)

reader_registry = "harw-registry-defaults/src/embedded_agents.rs"
reader_wave = "harw-core-bridge/src/agent_tool.rs"
reader_test = "assigned_wave_binds_one_exact_task_and_rejects_context_injection"
reader_fs = "harw-tool-fs/src/read.rs"
reader_store = "harw-session-store/src/job_store.rs"
reader_job = "harw-plan-bridge/src/assigned_read.rs"
reader_cli = "harw-cli/src/jobs_cmd.rs"
reader_mechanics = "harw-job-store/src/mechanics.rs"
reader_test_job = "terminal_read_requires_exact_ledger_and_plan_acknowledgement"
for n,src,fn,guards in [
    (1,reader_registry,"builtin_agent_irs","validate_assigned_read_route(&roles, &default_organization()?, &builtin_family_definitions()?)?"),
    (2,reader_registry,"validate_assigned_read_route",'families.get(ASSIGNED_READ_FAMILY_NAME) ~ !root.spawn.pass_on_tools.iter().any(|tool| tool == "fs.read") ~ !root.admits_child_binding(LEAD, lead) ~ !lead.admits_child_binding(READER, reader) ~ lead.spawn.pass_on_tools != ["fs.read"] ~ reader.tools.admitted != ["fs.read"] ~ !reader.permissions.filesystem.read ~ cell.members_from_plan != clan.plan_scope'),
]:
    rule(f"READ-{n:02d}",src,fn,guards,"assigned_read_rejects_missing_pass_on_wildcards_and_ambient_execution",
         "reject a broken route or ambient execution","assert!(!accepts(&roles)")
for n,fn,guard in [(3,"compile_unit","self.front_end(entry)? ~ self.check_assigned_ancestry(entry, &unit, stack)? ~ self.run_passes(&mut unit, stack)"),
                   (4,"check_assigned_ancestry","defaults.assigned_ancestry(name) ~ entry.origin != Origin::BuiltIn ~ ir.compute_snapshot() == unit.ir.compute_snapshot() ~ stack.len() < chain.len() ~ self.front_end(parent) ~ ir.compute_snapshot() == lowered.ir.compute_snapshot()")]:
    rule(f"READ-{n:02d}","harw-agent-compiler/src/compiler.rs",fn,guard,
         "assigned_read_compiles_only_below_its_exact_builtin_parent_chain", "only below the exact builtin parent",
         'assert!(error.to_string().contains("exact built-in parent chain"))',"harw-registry-defaults/src/compiler_defaults.rs")
rule("READ-05","harw-agent-runner/src/lib.rs","run","require_standalone_role(agent.root_ir()) ~ require_standalone_role(selected)",
     "assigned_roles_require_live_owner_even_after_relabeling","deny standalone runner","assert!(require_standalone_role(&alias).is_err())")
rule("READ-06",children,"wave_reducer_id","role == role_names::ASSIGNED_READER ~ return Some(harw_core_bridge::DelegateWavePolicy::ROSTER_REDUCER)",
     "delegate_wave_is_offered_only_to_orchestrators","reserved worker requires registered ceiling","assert!(!role_gets_delegate_wave(role_names::ASSIGNED_READER))")
for n,src,fn,guards in [
    (7,"harw-core-bridge/src/delegate_wave.rs","delegate_wave",'target.role == "assigned-reader" ~ request.targets.len() != 1 ~ target.continue_from.is_some() ~ target.complexity.is_some() ~ target.payload(position, size) ~ fanout_children_with('),
    (8,reader_wave,"run_fanout_slot",'shared.role == "assigned-reader" ~ question["task"].as_str() ~ context: question.clone() ~ shared.spawner.spawn_assigned_wave_guarded( ~ .run_child_with_budget( ~ question["task"].as_str()'),
    (9,controller,"spawn_assigned_wave_guarded",'self.prepare_assigned_read("assigned-reader", &input, &current, false) ~ .await? ~ self.spawn_wave_child_guarded("assigned-reader", input, current)'),
    (10,local_reader,"resolve","!matching_context(input, node.id.as_str(), task) ~ !workspace_read( ~ assigned_read::selected_job(&plan, node, &scope)? ~ assigned_read::criterion(node)? ~ ASSIGNED_READ_FAMILY_NAME ~ path: path.clone()"),
    (11,controller,"admit_inner",'self.assigned_read(role_name, &input)? ~ role_name == "assigned-reader" && assigned.is_none() ~ self.grants.reserve_assigned( ~ binding.owner.executor()? ~ owner.begin_read(slot.get()?, call) ~ .assigned_read = Some((binding, executor)) ~ registration.set(receipt.clone())'),
]:
    rule(f"READ-{n:02d}",src,fn,guards,reader_test,"one live handoff, no injected arguments (context fixture)",
         'assert!(!matching_context(&input, "assigned-read-1", "review"))',local_reader)
for n,src,fn,guards in [
    (12,"harw-core/src/turn_loop/mod.rs","collect_tool_catalog","!tool_enabled( ~ &session.assigned_read ~ full: binding.spec(), projected: None ~ continue"),
    (13,"harw-core/src/turn_loop/mod.rs","find_executor",'&session.assigned_read ~ name.as_str() == "fs.read" ~ tool_enabled( ~ p.executor(name).is_some() ~ Arc::clone(executor)'),
    (14,"harw-core/src/turn_loop/mod.rs","tool_execution_context","ToolExecutionContext::new( ~ .with_assigned_read(session.assigned_read.as_ref() ~ .with_cancel(cancel.clone())"),
    (15,"harw-tools/src/executor.rs","begin",'ctx.session_id() != &self.session ~ self.path != path ~ call.name.as_str() != "fs.read" ~ stop.is_cancelled() ~ Permission::ReadWorkspace ~ self.claimed.swap(true ~ (self.begin)(&call.id)'),
    (16,reader_fs,"read_file","require_permission(ctx, Permission::ReadWorkspace ~ ctx.assigned_read() ~ self.assigned_file(ctx, call, binding, &args.path) ~ resolve_read_mode(&mut args)"),
    (17,reader_fs,"assigned_file","binding.begin(ctx, call, path)? ~ Workspace::open_strict( ~ root.open_any( ~ before.nlink() != 1 ~ read_to_end(&mut bytes) ~ before.ctime_nsec() != after.ctime_nsec() ~ ContentDigest::of(text.as_bytes()) ~ !finish(digest, &after) ~ Some(ToolOutput::text(text))"),
    (18,local_reader,"begin_read","runtime.assigned_child_live(r) ~ runtime.assigned_child_for_plan(&plan) ~ !current(&runtime, &receipt) ~ assigned_child::begin_read( ~ current(&runtime, &receipt) ~ attempt.finish(&runtime, &receipt, digest, observed)"),
]:
    rule(f"READ-{n:02d}",src,fn,guards,"assigned_reader_exposes_only_one_confirmed_whole_file",
         "only one approved literal, executor fixture", "assert!(matches!(read(&ctx.clone(), file)?, ToolOutput::Error",reader_fs)
for n,src,fn,guards in [
    (19,reader_cli,"run","JobsAction::AssignRead ~ return verify_artifact( ~ ArtifactRequest::Assign"),
    (20,reader_cli,"verify_artifact","principal.kind() != PrincipalKind::Human ~ !harw_runtime::ledger_matches(context, &jobs) ~ ArtifactRequest::Assign ~ assigned_read::assign_new_goal("),
    (21,reader_job,"assign_new_goal","!matches!(goals.current(), Err(PlanError::GoalNotFound)) ~ meta.approval != PlanApproval::Confirmed ~ planned_id( ~ PlanAction::BindGoal ~ PlanAction::SetStatus ~ PlanAction::UpdateNode ~ plans.apply_snapshot_checked( ~ next.assignment.as_ref() != Some(&assignment) ~ goals.apply_current_checked( ~ current.is_none() && next == 1 ~ selected.plan_revision != Some(current.revision)"),
]:
    rule(f"READ-{n:02d}",src,fn,guards,"assigned_read_requires_confirmed_plan_and_never_replaces_a_goal",
         "explicit assignment only, never overwrite a goal", "assert_eq!(goals.revision(), 1)",reader_job)
for n,src,fn,guards in [
    (22,child_runtime,"begin_read","owners(runtime, receipt)?.begin(receipt, call).map(ReadAttempt)"),
    (23,reader_job,"begin","self.current(r)? ~ route.human.approval_actor() ~ selected_job( ~ r.grant_id() ~ self.jobs.admit(&pending) ~ self.jobs.claim_assigned_read_exact( ~ attempt.charge(1)? ~ attempt.locked(self, 1"),
    (24,reader_store,"admit","ReviewRoute::AssignedRead ~ record.job.state != harw_job_core::JobState::Ready ~ record.lease.is_some() ~ self.store()?.create_once(record)"),
    (25,reader_store,"claim_assigned_read_exact","update_locked_checked( ~ &*record != expected ~ mechanics::claim_assigned_read( ~ self.publish("),
    (26,reader_mechanics,"claim_assigned_read","!read_contract(record, holder) ~ record.lease_epoch != 0 ~ record.job.usage != BudgetUsage::default() ~ claim_inner("),
    (27,reader_job,"locked","with_admitted_endpoint_attempt( ~ token.endpoint_commitment() ~ record.scope != self.pending.scope ~ lease.token() != *token ~ owners.current(&self.r)? ~ check(&plan)? ~ self.r.grant_current()"),
    (28,child_runtime,"finish","owners(runtime, receipt) ~ self.0.finish(&owners, receipt, digest, observed)"),
    (29,reader_job,"finish","self.charge(2)? ~ self.locked(owners, 2 ~ opened_artifact_base( ~ read_pinned_artifact(&scope, path, expected, Some(observed)) ~ self.charge(2)? ~ self.jobs.complete_assigned_read_checked( ~ r.grant_current() ~ terminal_result(&terminal)? ~ acknowledge(owners, &terminal, r)"),
    (30,reader_store,"complete_assigned_read_checked","update_locked_checked( ~ mechanics::complete_assigned_read( ~ !publish(deadline.get()) ~ Timestamp::now() >= deadline.get() ~ self.publish("),
    (31,reader_mechanics,"complete_assigned_read","!read_contract(record, &lease.holder) ~ token.epoch != 1 ~ completed_at >= lease.expires_at ~ record.assigned_read_binding() ~ record.job.usage.tool_calls != 2 ~ token.endpoint_commitment() ~ record.assigned_read_publication(completed_at, result) ~ complete_inner(&mut terminal ~ !terminal.verified_assigned_read_at(completed_at) ~ *record = terminal"),
    (32,reader_job,"acknowledge","terminal_result(record)?.child != r.child() ~ r.grant_id() ~ r.decision_receipts()? ~ pin.job.as_ref() != Some(&record.job.id) ~ publication::publish(owners.plans, owners.goals, owners.jobs, record"),
    (33,reader_job,"observation","terminal_result(record)? ~ same_node(plan, record)? ~ PlanNodeStatus::Completed ~ evidence.actor == ACTOR ~ evidence.digest == Some(hash(record)?)"),
    (34,"harw-tui/src/app/jobs_glue/plan_jobs.rs","snapshot","assigned_read::assigned_job(node) ~ jobs.verified_assigned_read(&work) ~ jobs.get(&work) ~ record.scope.tenant() ~ assigned_read::observation(&plan, &record) ~ proof.child.as_str()"),
]:
    rule(f"READ-{n:02d}",src,fn,guards,reader_test_job,"receipt and exact plan acknowledgement, storage fixture",
         "assert!(terminal_result(&record).is_none())",reader_job)
rule("READ-35",bridge,"read_pinned_artifact","scope.rel_readable(path) ~ scope.open_read(&relative) ~ before.nlink() != 1 ~ m.ino() != before.ino() ~ m.ctime_nsec() != before.ctime_nsec() ~ file.take(limit as u64 + 1) ~ after.ino() != before.ino() ~ digest != expected",
     "readback_requires_the_same_open_file_even_when_bytes_match","reject inode substitution","assert!(read(digest).is_err())",reader_job)
rule("REVIEW-18",driver,"run_target_rounds","writer::pending(&state) ~ ports.workers.recover_reviews(&state).await ~ if review_pause.is_some() ~ review_pause.take() ~ RoundEnd::Finish(needs_input(&reason))",
     "pause_answer_cannot_reclassify_an_unverified_review_as_partial","hold for verified review","assert!(memory.operator_notes.is_empty())")
for n,fn,guards in [
    (19,"recover","store.hold_live_lease(&token) ~ saved != checkpoint ~ release.unblocked_lease_epoch != resume.token.epoch.checked_sub(1) ~ resume.inspect(worker, reason)?"),
    (20,"inspect","read_manifest(&store, receipt)? ~ manifest.review_scope != Some(scope_binding( ~ state.verify_sources(&view)? ~ verify_edition(&edition, &bytes, &changed)? ~ reason != pause_message(receipt, &detail)"),
]:
    rule(f"REVIEW-{n}","harw-cli/src/job_worker_work_driver_writer/recovery.rs",fn,guards,
         "isolated_model_stages_candidate_under_real_parent_permit_without_ambient_context",
         "reject changed proposal or expired lease","assert!(recover(&resumed, &checkpoint).await.is_err())",edition)

rule("READ-36",reader_job,"selected_job","plan.revision.value().checked_sub(3)? ~ planned_id(scope, &plan.id, node, source, plan.goal_id.as_deref()?)? ~ assignment.attempt == 1 ~ assigned_job(node).as_ref() == Some(&id) ~ unique(plan, &id)?",
     "assigned_read_requires_confirmed_plan_and_never_replaces_a_goal","deny a different operator for this task","assert!(selected_job(&plan, node, &other).is_none())")
rule("READ-37","harw-runtime/src/assembly.rs","build","resolve_explicit_root_agent( ~ assigned_ancestry(ir.specialization()).is_some() ~ assigned_ancestry(&ir.id().name).is_some() ~ return Err(RuntimeError::Trust",
     "assigned_roles_require_live_owner_even_after_relabeling","deny reserved session roots, runner fixture","assert!(require_standalone_role(&alias).is_err())","harw-agent-runner/src/lib.rs")
# P19: release, effect publication and authenticated service injection.
cli19 = "harw-cli/src/lib.rs"
registry19 = "harw-cli/src/job_worker/reviewed.rs"
python19 = "harw-cli/src/job_worker/python.rs"
projection19 = "harw-cli/src/job_worker/projection.rs"
checkout19 = "harw-cli/src/job_worker_work_driver_writer/checkout.rs"
publication19 = "harw-plan-bridge/src/assigned_read/publication.rs"
stored19 = "harw-job-core/src/stored.rs"
for n,src,fn,guards in [
    (1,"harw-runtime/src/assigned_read.rs","ask","harw_types::ToolCallId::new() ~ &request.call ~ &route.human ~ .submit(request) ~ ChildApprovalAnswer::Approve ~ Instant::now() >= expires ~ harw_types::ContentDigest::of(&question)"),
    (2,"harw-runtime/src/assigned_read.rs","review","self.resolve( ~ APPOINT, expires).await? ~ self.resolve( ~ EXECUTE, expires).await? ~ offer.release(assignment, user, inherited, expires, [appointment, execution]) ~ !release.covers("),
    (3,"harw-core/src/child_controller/assigned_read.rs","covers","!self.fence.revoked() ~ self.decisions[0] != self.decisions[1] ~ self.user_mandate"),
    (4,"harw-core/src/child_controller/assigned_receipt.rs","decision_receipts","self.grant_current().then_some(self.0.release.decisions)"),
]:
    rule(f"ACK-{n:02d}",src,fn,guards,"child_receipt_requires_registration_attempt_handoffs_and_live_parent_leases",
         "two challenges, reject cloned decision in child fixture", "assert!(AssignedChildReceipt::registered(replayed, &reader, &active).is_none())",
         "harw-core/src/child_controller/tests/temporary_grants.rs")
for n,src,fn,guards in [
    (5,reader_mechanics,"read_contract",'v["child"] == holder ~ "authorization" ~ v["decisions"].as_array() ~ is_digest(a) && is_digest(b) && a != b'),
    (6,stored19,"assigned_read_publication","lease.token().endpoint_commitment() ~ !self.admits_endpoint_attempt(1, 1, commitment, completed_at) ~ lease.acquired_at != lease.heartbeat_at ~ revision: self.revision.checked_add(1)? ~ owner.wire(self, result)"),
    (7,stored19,"wire","record.assigned_read_binding()? ~ &record.job.usage ~ record.not_before ~ ContentDigest::of(&wire)"),
    (8,stored19,"verified_assigned_read_at","JobOutcome::Succeeded ~ serde_json::from_value::<ReadPublication> ~ decisions[0] == decisions[1] ~ owner.revision != self.revision ~ owner.completed > now ~ owner.acquired.checked_add(ttl) ~ owner.completed >= owner.deadline ~ self.job.budget.check( ~ owner.wire(self, &expected) ~ result == &complete"),
    (9,reader_store,"verified_assigned_read","self.get(id)? ~ record.job.id != *id ~ !record.verified_assigned_read_at(Timestamp::now()) ~ JobCompletionRefused ~ Ok(record)"),
]:
    rule(f"ACK-{n:02d}",src,fn,guards,"read_publication_requires_live_owner_and_survives_reopen",
         "reopen exact owner result, reject changed publication", "assert!(!changed.verified_assigned_read_at(now))",reader_mechanics)
for n,src,fn,guards in [
    (10,reader_job,"begin",'publication::current_goal( ~ r.decision_receipts()? ~ r.grant_id() ~ publication::authorization( ~ input["authorization"] = json!(authority) ~ self.jobs.admit('),
    (11,publication19,"authorization",'decisions[0] == decisions[1] ~ human.surface() != IngressSurface::Tui ~ input["authority_epoch"] ~ input["roles"] ~ input["organization"] ~ !distinct( ~ ReferencedSnapshotId::parse( ~ !reference.is_current_domain()'),
    (12,publication19,"acknowledge","self.operator.surface() != IngressSurface::Cli ~ self.operator.id() != self.historical_operator.id() ~ jobs.verified_assigned_read(self.job) ~ &record.scope != self.scope ~ publish(plans, goals, jobs, &record"),
    (13,publication19,"source_matches","meta.approval == PlanApproval::Confirmed ~ PlanNodeStatus::InProgress ~ node.evidence.is_empty() ~ selected_job( ~ same_node( ~ snapshot_digest(plan)"),
    (14,publication19,"actions","PlanAction::AttachEvidence ~ digest: Some(hash(record)?) ~ PlanAction::SetStatus ~ PlanNodeStatus::Completed"),
    (15,publication19,"publish","terminal_result(record)? ~ authorization(&input, &record.scope, human)? ~ completed_at >= expires ~ jobs.verified_assigned_read( ~ actions(record, task)? ~ source_matches( ~ plans.history(Some(source)) ~ goals.current() ~ current_goal( ~ plans.apply_snapshot_checked( ~ pinned(plan, meta, r) ~ r.grant_current() ~ verified_plan( ~ jobs.verified_assigned_read("),
    (16,publication19,"verified_plan","observation(&plan, record)? ~ plans.history(Some(source)) ~ assigned.revision != source ~ complete.revision != target ~ json!(attach.action) != json!(first) ~ plan.revision = source ~ source_matches( ~ goals.current() ~ current_goal( ~ plans.apply_snapshot_checked( ~ snapshot_digest(view)? != observed_digest"),
]:
    rule(f"ACK-{n:02d}",src,fn,guards,"reopened_owners_publish_only_the_original_completed_read_once",
         "single confirmed read across two reopenings, no new claim", "assert_eq!(verified, Some(RevisionId::new(source.value() + 2)))",publication19)
for n,fn,guards in [
    (17,"run","JobsAction::AcknowledgeRead ~ verify_artifact( ~ ArtifactRequest::Acknowledge"),
    (18,"verify_artifact","local.check_session(None)? ~ !harw_runtime::ledger_matches(context, &jobs) ~ ArtifactRequest::Acknowledge ~ FileGoalStore::open_existing( ~ local_principal(IngressSurface::Tui) ~ request.acknowledge(&plans, &goals, &jobs)"),
]:
    rule(f"ACK-{n:02d}",reader_cli,fn,guards,"acknowledge_read_is_local_only_and_requires_source_revision_and_job",
         "local CLI only, deny remote forwarding", "assert!(operation_for(action).is_err())")
for n,src,fn,guards in [
    (1,"harw-cli/src/job_worker_work_driver_writer/recovery.rs","recover","store.hold_live_lease( ~ guard.still_live() ~ edition.previous(&resume.token)? ~ checkpoint.workers.len() == 1 ~ edition.publish(mount, &store, &resume.token, &control, &check)?"),
    (2,checkout19,"publish","!Arc::ptr_eq(&registration.store, jobs) ~ registration.receipt != self.receipt ~ registration.owner.under_exclusive_custody( ~ self.commit("),
    (3,checkout19,"single","manifest.targets.len() != 1 ~ candidate.digest == candidate.preimage ~ candidate.source_uid != rustix::process::geteuid().as_raw() ~ candidate.source_mode & 0o7133 ~ validate_source_path("),
    (4,checkout19,"review_request",'ApprovalKind::DynamicTool ~ "source_epoch" ~ "source_task" ~ "source_launch" ~ "grant_revision" ~ "replacement": file.content ~ ReviewDecision::ApprovedOnce'),
    (5,checkout19,"decision","FileWriteScope::exact_files( ~ ctx.assigned_read().is_some() ~ sandbox.write_scope() != self.view.write_scope() ~ sandbox.write_scope() != &exact ~ Permission::WriteWorkspace ~ same_dir( ~ .review_request( ~ owner.approvals.verify_hosted_job("),
    (6,checkout19,"commit","row.lease_epoch != token.epoch ~ lease.token() != *token ~ self.decision(&owner, &row)? ~ self.state.verify_sources(&self.view)? ~ token.endpoint_commitment() ~ store_manifest(&self.store, &key, &intent, &authorize)? ~ harw_fsutil::stage_file_at( ~ authorize()? ~ same_file_at(directory.as_fd(), name, &original) ~ !(owner.live)() ~ harw_fsutil::rename_at( ~ directory.sync_all() ~ self.result(&intent)? ~ verify_private(&self.store, &done, &result)"),
    (7,checkout19,"previous","ensure_private_regular(&file) ~ intent.receipt != self.receipt ~ intent.epoch >= token.epoch ~ !present(&self.store, &done)? ~ self.result(&bytes)? ~ verify_private(&self.store, &done, &result)"),
]:
    rule(f"CHECKOUT-{n:02d}",src,fn,guards,"checkout_rejects_empty_effect_scope_expansion_and_privileged_metadata",
         "single-target restrictions fixture only, no exclusive host", "assert!(single(&state).is_err())",checkout19)
for n,fn,guards in [
    (1,"serve_mcp","serve_mcp_with_owners(layers, storage_root, home, WorkerBindings::default())"),
    (2,"serve_mcp_with_owners","owners.reviewed.map( ~ worker_context.runtime_root.is_none() ~ mount(Arc::clone(&store), Arc::clone(knowledge))? ~ !registry.matches_profile(&store, knowledge) ~ owners.checkout.map( ~ !Arc::ptr_eq(&registration.store, &store) ~ runtime.block_on( ~ job_worker::JobWorkerService { ~ reviewed, ~ checkout,"),
]:
    rule(f"MOUNT-{n:02d}",cli19,fn,guards,"ordinary_service_has_no_execution_owners",
         "default service unmounted", "assert!(bindings.reviewed.is_none())")
for n,src,fn,guards in [
    (3,registry19,"bind","directory(&store) ~ harw_home::knowledge_dir(p) == knowledge.root() ~ Arc::new(Bound ~ Arc::downgrade(&bound)"),
    (4,registry19,"matches_profile","Arc::ptr_eq(&self.0.store, store) ~ Arc::ptr_eq(&self.0.knowledge, knowledge) ~ directory(store) == Some(self.0.ledger)"),
    (5,registry19,"eligible","PrincipalKind::Human ~ reviewer.approval_actor().as_ref() == Some(row.scope.submitter()) ~ row.job.kind.review_route() == route ~ row.job.attempts == 0 ~ row.lease_epoch == 0 ~ row.job.budget.max_tool_calls == Some(0)"),
    (6,registry19,"current","self.0.upgrade()? ~ eligible(row, reviewer, route, Timestamp::now()) ~ directory(&bound.store) == Some(bound.ledger) ~ bound.store.get(&row.job.id).ok().as_ref() == Some(row)"),
    (7,registry19,"offer_projection","self.current(&expected, reviewer, ReviewRoute::FrontendProjection) ~ lease_ttl > wall ~ ctx.route.reviewer_principal != reviewer ~ pinned_directory(ctx.jobs) != Some(identity) ~ consume(assignment) ~ insert(&bound.projection, host)"),
    (8,projection19,"take","self.pending.lock() ~ !Arc::ptr_eq(&host.store, store) ~ pending.take() ~ drop(pending) ~ host.expected == *row"),
    (9,projection19,"dispatch","self.take(&services.store, &row) ~ spawn_blocking( ~ (host.offer)( ~ attempt.consume(assignment)"),
    (10,projection19,"consume","!local(store, runtime, row) ~ context.route.scope != row.scope ~ context.ctx.lifetime_guard().is_none() ~ worker::claim_one(Some(assignment), row.clone(), &self.runner, self.ttl)?"),
    (11,registry19,"withdraw","self.0.upgrade() ~ withdraw_matching(&bound.python ~ withdraw_matching(&bound.projection"),
]:
    rule(f"MOUNT-{n:02d}",src,fn,guards,"reviewed_registry_binds_boot_handles_reviewer_revision_and_shutdown",
         "refuse stale revision or unavailable host, registration fixture only","assert!(offer(&human, stale.clone()).is_err())",worker_main)
for n,src,fn,guards in [
    (12,registry19,"offer_python","self.current(&expected, reviewer, ReviewRoute::PythonReviewed) ~ !payload.admits_registration(reviewer, &expected, &config) ~ ledger(&bound.store, &jobs) != Some(bound.ledger) ~ Registration::for_owner( ~ insert(&bound.python, host)"),
    (13,python19,"take","self.pending.lock() ~ !Arc::ptr_eq(&offered.store, store) ~ pending.take() ~ drop(pending) ~ offer.expected == *row"),
    (14,python19,"dispatch","self.take(&services.store, &row) ~ (offer.dispatch)(services.clone(), self.shutdown.clone()).await"),
    (15,python19,"for_owner","jobs.load(payload.job()) ~ ledger(&store, &jobs) ~ payload.matches_roots( ~ !local( ~ reply.is_closed() ~ !token.is_cancelled() ~ supervised::start("),
    (16,"harw-tool-python/src/supervised.rs","admits_registration","reviewer == &self.review.binding.reviewer ~ !stop.is_cancelled() ~ self.exact(stored) ~ config.retry == stored.job.retry ~ config.workspace_root == self.review.binding.workspace_root"),
]:
    rule(f"MOUNT-{n:02d}",src,fn,guards,"registration_binds_reviewer_workspace_retry_and_cancellation",
         "reject substituted payload, reviewer or workspace, fixture only","assert!(!p.admits_registration(human, &row, &config))","harw-tool-python/src/supervised/tests.rs")
# P20. Registration may nominate a particular effect, never create a writer.
inbox20 = "harw-cli/src/job_worker/checkout_owner.rs"
issuer20 = "harw-session-host/src/host/patch_issuer.rs"
host20 = "harw-session-host/src/host.rs"
patch20 = "harw-session-store/src/approval/patch.rs"
issue_test20 = "only_the_original_attached_turn_can_approve_the_exact_patch_once"
approval_test20 = "hosted_patch_needs_live_continuation_and_can_be_spent_exactly_once"
checkout_test20 = "checkout_review_binds_next_epoch_and_interrupted_intent_never_replays"
for n,src,fn,guards in [
    (1,cli19,"serve_mcp_with_owners","owners.patch_reviews ~ parts.is_none() ~ worker_context.runtime_root.as_ref() ~ job_worker::checkout_owner::bind(Arc::clone(&store), &root.home, &root.cwd, attach)? ~ runtime.block_on( ~ job_worker::JobWorkerService { ~ checkout_review,"),
    (2,worker_main,"drive_worker_loop","let JobWorkerService { ~ checkout_review, ~ let mounted = WorkerServices { ~ review.start(&services.store, shutdown.clone()) ~ let services = &mounted"),
    (3,worker_main,"execution","self.checkout_review.filter( ~ review.targets(&claim.job.id) ~ checkout_review.is_none() && owner.work == claim.job.id ~ ClaimTask { ~ checkout_review,"),
    (4,worker_main,"execute_claim","let ClaimTask { ~ checkout_review, ~ work_driver_job::execute_work_driver_claim( ~ checkout_review,"),
    (5,"harw-cli/src/job_worker_work_driver.rs","execute_work_driver_claim","let spawner = JobTurnSpawner { ~ checkout_review, ~ review_current:"),
    (6,inbox20,"bind","approvals(home, &store).ok_or(CHANGED)? ~ cwd.canonicalize() ~ Arc::new(Review ~ attach(PatchReviews(Arc::downgrade(&owner)))?"),
    (7,inbox20,"register","self.0.upgrade() ~ connection.patch_issuer(context.session_id()) ~ store.get(work) ~ row.job.state != JobState::Blocked ~ row.scope.submitter() != issuer.actor() ~ store.work_driver_launch_digest(work) ~ store.read_work_driver_state(work) ~ store.work_driver_pause(&row) ~ !owner.live(&pending) ~ slot.is_some() ~ *slot = Some(pending)"),
    (8,inbox20,"live","self.running() ~ p.issuer.current() ~ p.issuer.session() == p.context.session_id() ~ p.issuer.turn() == p.context.turn_id() ~ p.issuer.tenant() == p.proposed.scope.tenant() ~ p.issuer.actor() == p.proposed.scope.submitter() ~ p.actor.kind() == PrincipalKind::Model ~ sandbox.workspace() == p.proposed.scope.workspace() ~ p.context.lifetime_guard().is_some() ~ !stop.is_cancelled()"),
    (9,inbox20,"withdraw","self.0.upgrade() ~ &p.request != request ~ slot.take() ~ drop(slot)"),
]:
    rule(f"CONSENT-{n:02d}",src,fn,guards,"ordinary_service_has_no_execution_owners" if n<6 else "detached_patch_inbox_cannot_withdraw_or_revive_a_request",
         "no implicit owner, detached handle denied","assert!(bindings.patch_reviews.is_none())" if n<6 else "assert!(!inbox.withdraw(&ItemId::new()))", cli19 if n<6 else inbox20)
for n,src,fn,guards in [
    (10,inbox20,"next_review","blocked > 0 ~ release == blocked ~ blocked.checked_add(1) == Some(held) ~ held.checked_add(1) == Some(publication)"),
    (11,inbox20,"offer","!Arc::ptr_eq(&review.store, store) ~ slot.take() ~ store.get_approval(work) ~ store.read_work_driver_state(work) ~ !review.live(&p) ~ patch.receipt() != p.receipt ~ row.input != before.input ~ release.approved_by != p.issuer.actor() ~ !next_review( ~ patch.publication_epoch()? ~ ContentDigest::of(&checkpoint) != p.checkpoint ~ patch.review_request(&context, Timestamp::now())? ~ p.issuer.issue_patch(&wire, &proof) ~ !review.live(&p) ~ p.issued.set(digest)"),
]:
    rule(f"CONSENT-{n:02d}",src,fn,guards,"only_the_two_adjacent_resumes_can_review_then_publish",
         "adjacent epochs, no generation skip or overflow", "assert!(!next_review(wrong.0, wrong.1, wrong.2, wrong.3))",inbox20)
for n,src,fn,guards in [
    (12,issuer20,"human","id.agent.is_some() ~ !id.caps.approve ~ id.tenant.is_none() ~ PrincipalKind::Human ~ AuthStrength::PeerCredential ~ AuthStrength::MutualTls ~ PermissionTier::Owner"),
    (13,issuer20,"membership","!human(id) ~ host.user_memberships.get() ~ resolver.resolve_current(id)? ~ !member.matches(id) ~ !resolver.user_members(&member)?"),
    (14,issuer20,"patch_issuer","self.granted()? ~ !granted.approve ~ self.check_session_memory(session)? ~ membership(&self.host, &self.identity)? ~ self.host.slot(session)? ~ Need::Approve ~ Arc::downgrade(&self.app_visit) ~ state.ring.active_turn() ~ issuer.check(&self.host, &state)"),
    (15,issuer20,"check","host.is_draining() ~ host.is_revoked(&self.identity) ~ self.connection.upgrade() ~ r.host_epoch != host.epoch ~ r.generation != self.generation ~ r.tenant.as_ref() ~ !r.fresh_human_origin ~ state.ring.active_turn() ~ e.queue.same_attachment(&self.queue) ~ r.revalidate_creator_execution( ~ membership(host, &self.identity)?"),
    (16,issuer20,"matches",'turn_id == self.turn() ~ !wire.is_expired(now) ~ wire.risk == RiskLevel::High ~ ReviewDecision::ApprovedOnce ~ review.scope.tenant() == self.tenant() ~ review.reviewer == self.actor() ~ a["publication_epoch"] ~ ContentDigest::of(replacement.as_bytes()).to_string() == after'),
    (17,issuer20,"issue_patch","host.human_decision.try_lock() ~ slot.state.try_lock() ~ self.check(&host, &state)? ~ !self.matches(wire, review) ~ self.used.swap(true, Ordering::AcqRel) ~ host.with_approval_epoch( ~ ledger(&host)?.issue_hosted_patch(review) ~ self.queue.push(envelope) ~ state.patch_review = Some(Waiting"),
    (18,host20,"respond_sync","self.host.approvals.session_of(&params.request_id)? ~ self.check_session_memory(&session)? ~ Need::Approve ~ state.patch_review.as_ref() ~ patch_issuer::respond(self, &mut state, params)? ~ return Ok((result, None))"),
    (19,issuer20,"respond","!wait.issuer.connection.ptr_eq( ~ id.principal != *wait.issuer.reviewer() ~ wait.id() != &params.request_id ~ validate_response( ~ connection.host.with_approval_epoch( ~ wait.issuer.check( ~ wait.continuation.resolve( ~ params.decision == ReviewDecision::ApprovedOnce ~ wait.issuer.approved.set( ~ state.patch_review = None"),
    (20,issuer20,"approved_patch","self.approved.get() ~ self.current() ~ self.matches(&wire, review) ~ store.verify_hosted_job(review, &SystemClock) ~ ContentDigest::of(&v) == *expected ~ self.current()"),
    (21,inbox20,"approved","self.owner.upgrade() ~ self.issued.get() ~ review.request == &self.request ~ self.context.cancel() ~ owner.running() ~ ContentDigest::of(&bytes) == *digest ~ self.issuer.approved_patch(review)"),
    (22,"harw-session-host/src/durable_approvals.rs","read_pending",'self.read_payload(session, id) ~ payload["kind"]["tool_name"] == "coding.publish-reviewed.v1" ~ replay.requests.push(request)'),
]:
    rule(f"CONSENT-{n:02d}",src,fn,guards,issue_test20 if n>13 else "patch_channel_rejects_uid_labels_agents_and_missing_transport_facts",
         "original attached reviewer only, unexecuted host fixture", "assert!(other.respond(answer.clone()).await.is_err())" if n>13 else "assert!(!human(&agent))",
         "harw-session-host/src/host/tests.rs" if n>13 else issuer20)
for n,src,fn,guards in [
    (23,patch20,"issue_hosted_patch",'!is_patch(wire) ~ args["call"] ~ args["scope"] ~ review.scope.submitter() != review.reviewer ~ principal.kind() != PrincipalKind::Human ~ review.actor.kind() != PrincipalKind::Model ~ self.issue_with_payload(&record, wire)? ~ self.mark_hosted_turn('),
    (24,patch20,"resolve","human != &self.principal ~ ReviewDecision::ApprovedOnce | ReviewDecision::Rejected ~ store.resolve_inner( ~ patch: Some(self)"),
    (25,wstore,"resolve_inner","patch::is_patch(expected.payload) ~ patch.is_none_or(|p| !p.matches(self, &record, expected.payload)) ~ return Err(SessionStoreError::ApprovalActorMismatch ~ decision == ReviewDecision::ApprovedOnce"),
    (26,wstore,"verify_hosted_job","self.lock_session(review.session)? ~ self.verify_hosted_job_locked(review, clock)"),
    (27,patch20,"spend_hosted_patch","self.lock_session(review.session)? ~ !is_patch(review.payload) ~ self.verify_hosted_job_locked(review, clock)? != expected ~ .create_new(true) ~ file.sync_all()? ~ sync_parent_directory(parent)?"),
]:
    rule(f"CONSENT-{n:02d}",src,fn,guards,approval_test20,"unattested response and duplicate spend rejected",
         "assert!(reopened.spend_hosted_patch(&review, witness, &clock).is_err())",wstore)
for n,src,fn,guards in [
    (28,"harw-cli/src/job_worker_work_driver_writer/recovery.rs","recover","checkout::Previous::Interrupted ~ checkpoint.workers.len() == 1 ~ checkout.is_some() ~ checkout::Patch::for_review(&row, edition)? ~ check()? ~ checkout_owner::offer(review, &patch, &store)? ~ check()? ~ return Ok(result)"),
    (29,checkout19,"for_review","manifest.parent_work_id != row.job.id.as_str() ~ lease.is_expired(Timestamp::now()) ~ attempted(&edition.store, edition.receipt)? ~ edition.state.verify_sources(&edition.view)? ~ next_publication_epoch(manifest.parent_epoch, row.lease_epoch)?"),
    (30,checkout19,"review_request",'self.publication_epoch()? ~ review_parties( ~ owner.grant_revision == 0 ~ binding.canonical_root() != self.root() ~ row.scope.tenant() != binding.tenant() ~ issued_at < row.submitted_at ~ "publication_epoch": epoch ~ "role": self.role() ~ "invocation": self.invocation() ~ "policy": owner.policy ~ "replacement": file.content'),
    (31,checkout19,"decision","owner.ticket.approvals_root() != owner.approvals.root() ~ !owner.ticket.approved(&review) ~ owner.approvals.verify_hosted_job(&review, &SystemClock)"),
    (32,checkout19,"commit","self.decision(&owner, &row)? ~ owner.ticket.approvals_root() != owner.approvals.root() ~ !owner.ticket.approved(&review) ~ owner.approvals.spend_hosted_patch(&review, decision.digest, &SystemClock) ~ store_manifest(&self.store, &key, &intent, &authorize)? ~ harw_fsutil::stage_file_at( ~ harw_fsutil::rename_at("),
    (33,checkout19,"previous","verify_private(&self.store, &key, &bytes)? ~ !present(&self.store, &done)? ~ Previous::Interrupted ~ preimage_verified: self.state.verify_sources(&self.view).is_ok() ~ Previous::Committed"),
]:
    rule(f"CONSENT-{n:02d}",src,fn,guards,checkout_test20,"stale request or incomplete attempt must not replay",
         "assert!(stale.review_request(&owner, issued).is_err())",checkout19)
rule("CONSENT-34",checkout19,"review_parties","reviewer.kind() != harw_types::PrincipalKind::Human ~ actor.kind() != harw_types::PrincipalKind::Model ~ actor.id() == invocation ~ session.as_str() == invocation",
     "checkout_review_requires_distinct_authenticated_parties","no requester, reviewer or invocation alias","assert!(!valid(&actor, &reviewer, session.as_str()))")
for n,src,fn,guards in [
    (1,registry19,"same_turn","issuer.current() ~ issuer.session() == session ~ issuer.turn() == turn ~ issuer.tenant() == scope.tenant() ~ issuer.actor() == scope.submitter() ~ issuer.reviewer() == reviewer ~ issuer.approvals_root() == approvals"),
    (2,registry19,"register_projection","connection.reviewed_job_issuer( ~ same_turn( ~ ctx.reviewer != issuer.actor() ~ ledger(&bound.store, ctx.jobs) ~ admission::ready( ~ JobKind::FRONTEND_PROJECTION ~ .check_registration(job, &ready, lease_ttl)? ~ admission::persist( ~ binding.check_review( ~ .check_registration(job, &expected, lease_ttl)? ~ self.offer_projection( ~ same_turn( ~ context.call != &call ~ context.wire.id != request ~ issuer.current() ~ consume(Assignment"),
    (3,renderer,"check_registration","self.authority(step, input)? ~ binding.check_review( ~ end > self.route.deadline ~ !ready(expected, self.route, &binding.job_input(self.wire)?, now)"),
    (4,renderer,"authority","!(self.reviewer_live)() ~ self.ctx.cancel() ~ self.host.require( ~ evidence::check_session_revision( ~ verify_owner("),
    (5,"harw-tool-frontend/src/handoff.rs","independent_reviewer","human.kind() == harw_types::PrincipalKind::Human ~ self.scope.submitter() ~ id == human.id() && id != self.actor.id()"),
]:
    rule(f"HOSTJOB-{n:02d}",src,fn,guards,"projection_rejects_same_surface_other_reviewer_and_self_review",
         "different principal denied, renderer fixture", "assert!(!ready(&row, &route, &row.input, now))",renderer)
for n,src,fn,guards in [
    (6,"harw-tool-python/src/lib.rs","reviewer_matches","reviewer.kind() == PrincipalKind::Human ~ id == reviewer.id() ~ reviewer.approval_actor() ~ harw_types::IngressSurface::Gateway ~ PermissionTier::Owner"),
    (7,registry19,"register_python","connection.reviewed_job_issuer( ~ !same_turn( ~ ledger(&bound.store, &jobs) ~ Payload::reviewed( ~ admission::ready( ~ JobKind::PYTHON_REVIEWED ~ !payload.admits_registration( ~ admission::persist( ~ payload.verify_live( ~ self.offer_python("),
    (8,python19,"for_owner","issuer.current() ~ !token.is_cancelled() ~ supervised::start( ~ while visit.current() ~ Err(Reject::Cancelled)"),
]:
    rule(f"HOSTJOB-{n:02d}",src,fn,guards,"gateway_reviewer_binds_operator_identity_without_a_surface_alias",
         "no agent or mismatched gateway reviewer","assert!(!reviewer_matches(&human.child_of(\"python\"), &actor))","harw-tool-python/src/tests.rs")
admission20="harw-cli/src/job_worker/reviewed/admission.rs"
for n,fn,guards in [
    (9,"ready","JobKind::PYTHON_REVIEWED | JobKind::FRONTEND_PROJECTION ~ retry.max_attempts != 1 ~ RetryPolicy::try_new_with_jitter( ~ Timestamp::now() ~ JobKind::Custom(kind.into()) ~ job.mark_ready(now) ~ lease_epoch: 0 ~ harw_runtime::new_root_trace("),
    (10,"persist","ledger(&bound.store, jobs) == Some(bound.ledger) ~ issuer.current() && reviewed() && issuer.current() ~ !eligible( ~ issuer.actor() != fresh.scope.submitter() ~ fresh.submitted_at < resolved ~ !current() ~ bound.store.admit(&fresh) ~ bound.store.get( ~ published && observed != fresh ~ !same_admission( ~ jobs.load( ~ !current() ~ Some(observed)"),
    (11,"same_admission","prior.submitted_at < resolved ~ prior.submitted_at > fresh.submitted_at ~ prior.trace.is_none() ~ let mut expected = fresh.clone() ~ expected.job.updated_at = prior.submitted_at ~ expected.trace = prior.trace.clone() ~ &expected == prior"),
]:
    rule(f"HOSTJOB-{n:02d}",admission20,fn,guards,"ambiguous_create_only_reuses_same_pristine_reviewed_row",
         "changed attempt, trace missing or mismatched payload denied","assert!(!same_admission(&row, &other, row.submitted_at))",admission20)
rule("HOSTJOB-12",reader_store,"admit","ReviewRoute::PythonReviewed | ReviewRoute::FrontendProjection ~ record.lease_epoch != 0 ~ record.job.usage != harw_job_core::BudgetUsage::default() ~ self.store()?.create_once(record)",
     "reviewed_routes_cannot_recreate_a_quarantined_attempt","retained quarantine denies replay of either reserved kind","assert!(reopened.admit(&row).is_err())",reader_store)
# P21. Require the actual lock, live terminal, scope, persistence and
# reread paths separately. Neither counts nor a final agent report suffice.
proc21 = "harw-plan-bridge/src/verify_exec.rs"
rev21 = "harw-cli/src/job_worker_work_driver_revision.rs"
journal21 = "harw-session-store/src/job_store/observations.rs"
store21 = "harw-session-store/src/job_store.rs"
ops21 = "harw-ops/src/work_driver/observations.rs"
view21 = "harw-tui/src/app/jobs_glue.rs"
state21 = "harw-plan-bridge/src/native_work_state.rs"
exit21 = "fenced_process_exit_binds_input_attempt_and_step_for_both_verdicts"
stop21 = "driver_observation_survives_stop_only_after_its_own_commit"
chain21 = "driver_observation_chain_rejects_reuse_foreign_copy_and_truncated_tail"
read21 = "successor_keeps_only_committed_expectations_without_a_worker_summary"
display21 = "command_history_is_distinct_from_current_verification_and_bound_to_the_local_job"
for n,src,fn,witness,assertion,expected in [
    (1,proc21,"run","submit(envelope.clone()) ~ handle.attempt_id().clone() ~ result.job_id != job || result.attempt_id != attempt ~ store.load_job(&job) ~ store.read_attempt(attempt.as_str()) ~ checked_command_run(coordinator.config()", "assert!(check(&row, &rec, &foreign).is_err())","reject different process attempt"),
    (2,proc21,"checked_command_run","envelope.spec.sandbox != SandboxRequirement::Required ~ stored.lease_epoch != 1 ~ stored.input != serde_json::to_value(envelope) ~ record.matches_completion(stored, &config.scope, &config.runner_id, attempt) ~ record.exit != result.exit", "assert!(check(&wrong_input, &rec, &live).is_err())","reject alternate envelope"),
    (3,proc21,"checked_command_run","deadline.is_expired(completed.completed_at) ~ LifecycleEvent::Spawned, end ~ run.terminal = Some(CommandTerminal ~ completion_binding(config, &request.raw, stored, record, code)", "assert!(check(&row, &wrong, &live).is_err())","no exit without spawn"),
    (4,proc21,"native_command_observation","actual == *expect_exit ~ actual != *expect_exit ~ material != trace.material ~ t.step != Some((self.index, *expect_exit)) || !t.matches(trace, evidence)", "assert!(relabelled.verified_command_terminal().is_none())","no relabelled exit"),
    (5,proc21,"run_observed","acquire_workspace_lock( ~ self.run_compared(steps, now, observer).await ~ drop(guard)", "assert_eq!(stopped.skipped, 1)","checkpoint under workspace lock"),
    (6,proc21,"run_compared","let before = match self.capture().await ~ self.run_locked(steps, now, observer.map( ~ let after = match self.capture().await ~ changed_paths(&before, &after) ~ discard_outcomes(", "assert!(discarded.steps[0].trace.as_ref().and_then(|t| t.terminal.as_ref()).is_none())","final comparison can invalidate aggregate"),
    (7,proc21,"run_locked","self.run_step(step, now).await ~ terminal.step = Some((index, *expect_exit)) ~ report.verified_command_terminal().is_some() ~ changed_paths(before, &after).is_empty() ~ !observe(report.clone()).await ~ return discard_outcomes(","assert_eq!(prefix.runner().seen()?.len(), 1)","await checkpoint before next step"),
    (8,driver,"verify_observed","coherent_command_expectations(steps) ~ run_observed(steps, offset_from_timestamp(Timestamp::now()), observer) ~ r.verified_command_terminal().is_none() ~ report.verdict = VerifyVerdict::Unverifiable", "assert!(report.verified_command_terminal().is_none())","unbound trace cannot pass live driver"),
]:
    rule(f"OBSERVE-{n:02}",src,fn,witness,exit21,expected,assertion,proc21)
rule("OBSERVE-09",proc21,"command_run_from","result.recovered ~ result.output_truncated != ~ LifecycleState::Succeeded, Some(ExitOutcome::Exited(0)) ~ code != 0 && result.reason.as_ref() == Some(&exit.to_string()) ~ s.satisfies(SandboxRequirement::Required)","cancelled_recovered_or_ambiguous_exit_cannot_be_a_normal_observation","no generic failed job becomes a failed expectation","assert!(command_run_from(bad).is_err())")
for n,src,fn,anchors,test,observation,outcome in [
    (10,rev21,"persist_observation","self.observation_source()? != before ~ before.record(steps, report, task, round ~ parent.jobs.append_effective_driver_observation(&parent.token, payload, effective_driver ~ row.scope != parent.scope ~ self.observation_source().as_ref().ok() != Some(before) ~ self.current()",stop21,"assert_eq!(entry.epoch, claim.token.epoch)","fence before commit"),
    (11,journal21,"append_effective_driver_observation","self.hold_live_lease(token)? ~ token.endpoint_commitment() ~ row.admits_endpoint_attempt( ~ bound_identity(self, &store, &row, effective)? ~ history(&store, &row, origin)?",stop21,"assert_eq!(entry.lease, claim.token.endpoint_commitment())","pin current live attempt"),
    (12,journal21,"append_effective_driver_observation","store.write_sidecar_checked(JOURNAL, &name ~ check(&row)? ~ store.load(work.as_str())? != row ~ read_control(&name, MAX_WIRE)?.is_some() ~ held.still_live() ~ write_tip(index + 1, digest)",stop21,"assert!(entries.is_empty())","no commit on fence refusal"),
    (13,journal21,"identity","driver_launch_origin(row, store)? ~ jobs.root(), &row.job.id, &row.job.kind ~ &row.scope, &row.input, row.submitted_at ~ &row.job.retry, launch",chain21,"assert!(store.driver_observations(&store.get(&other.job.id)?).is_err())","foreign job refused"),
    (14,journal21,"history","result.entries.len() != index ~ item.epoch > row.lease_epoch ~ item.revision <= p.revision ~ item.digest != link(previous, index ~ n > count ~ count > indexed + 1",chain21,'assert!(append(b"new tail").is_err())',"corruption blocks append"),
    (15,journal21,"effective_driver_observations","store.lock(work.as_str())? ~ store.load(work.as_str())? != *row ~ bound_identity(self, &store, row, effective)? ~ history(&store, row, origin)?",stop21,"assert!(store.driver_observations(&before).is_err())","stale snapshot refused"),
]:
    rule(f"OBSERVE-{n}",src,fn,anchors,test,outcome,observation,store21)
for n,src,fn,anchors,assertion,outcome in [
    (16,driver,"execute_work_driver_claim","context.verify_runner ~ VerificationExecutor::new(runner.clone(), verify_config.clone()) ~ gate.verifier(verifier) ~ verifier: &guarded_verifier ~ run_target_rounds(","assert_eq!(view.first_goal_revision, Some(3))","guarded claim path"),
    (17,driver,"run_verification","ports.verifier.verify_obligations(&steps, None, state.iteration).await ~ VerifyVerdict::Passed", "assert!(goal.evidence.is_empty())","before goal evidence"),
    (18,"harw-cli/src/job_worker_work_driver_plan.rs","verify_node","ports.verifier.verify_obligations(&steps, Some(&node.id), state.iteration).await","assert_eq!(view.first_source_revision, Some(plan.revision.value()))","node identity forwarded"),
    (19,rev21,"verify_obligations","gate.observation_source() ~ gate.persist_observation(&input.0, &input.1, &step, input.2.as_ref(), round) ~ self.inner.verify_observed(steps, Some(observer.as_ref())).await ~ self.gate.validate().await","assert_eq!(counts, (0, 1, 1))","observe individual step without aggregate"),
    (20,rev21,"observation_source","self.current()? ~ input.validate_snapshot(&plan)? ~ goal.tenant != input.tenant ~ id == &input.requested_by ~ check_admitted_plan_revision( ~ reconciled_round_binding( ~ Source::capture(Some(&goal), plan.as_ref())",'assert_eq!(view.original_goal.as_deref(), Some("original"))',"source owner and revision"),
    (21,ops21,"record","steps.get(index).ok_or(INVALID)? ~ report.verified_command_terminal().ok_or(INVALID)? ~ self.unique(observation.step, task) ~ observation.actual_exit != terminal.code ~ terminal.completion_digest() ~ append(&serde_json::to_vec(&event)", "assert_eq!(view.first_failure, Some((1, claim.token.epoch, 0, 0)))","exact expectation, job and attempt"),
    (22,ops21,"recover","pinned_graph(store, &row.job.id, base)? ~ now.created_at != source.created_at ~ Source::capture(goal, admitted.as_ref()) ~ jobs.effective_driver_observations(row, effective_driver) ~ project(&history, &source ~ plans?.current()", "assert_eq!(view.revision, Some(plan.revision.next().value()))","reread successor against admitted source"),
    (23,ops21,"project","attempt_id_for(&e.job, 1) ~ same_goal(source.goal.as_ref(), e.goal.as_ref()) ~ seen.insert( ~ original(pin)? ~ pinned.unique( ~ e.actual == e.obligation.expected ~ result.first_failure = Some( ~ project_command_history(", "assert_eq!(view.checks, [HistoricalCheck::Violated, HistoricalCheck::Unknown])","retain first violation and unknown remainder"),
    (24,ops21,"review","require_principal(ctx) ~ Permission::ReadWorkspace ~ load_driver_job(ctx, jobs ~ owner != principal.id() ~ recover(jobs, &row ~ contract(&goal)? != contract(&fresh)? ~ load_driver_job(ctx, jobs", "assert!(recover(&reopened, &row, Some(&goal), Some(&plans)).is_none())","substituted goal refused"),
    (25,"harw-ops/src/work_driver.rs","work_driver_status","load_driver_job(ctx, jobs ~ observations::review(ctx, &record.job.id) ~ fresh == record ~ report.unknown ~ serde_json::json!(report)", "assert_eq!(counts, (0, 0, 2))","no job status inference"),
    (26,ops21,"project","let met = e.actual == e.obligation.expected ~ observations.push((index, if met { NativeExpectation::Met } else { NativeExpectation::Violated })) ~ result.checks = project_command_history(","assert_eq!(counts, (1, 0, 1))","positive observation remains historical"),
]:
    rule(f"OBSERVE-{n}",src,fn,anchors,read21,outcome,assertion,ops21)
rule("OBSERVE-27",state21,"project_command_history","count > 512 ~ vec![Unknown; count] ~ result.get_mut(index).ok_or( ~ (Met, NativeExpectation::Violated) | (Violated, NativeExpectation::Met) => Conflicting","history_preserves_missing_and_conflicting_checks_without_changing_current_state","abstain on conflict","assert_eq!(output, Ok(vec![HistoricalCheck::Conflicting, HistoricalCheck::Met, HistoricalCheck::Unknown]))")
for n,fn,anchors in [
    (28,"review_commands","principal.kind() != PrincipalKind::Human ~ ServiceSurface::ModelTool ~ Arc::ptr_eq( ~ store.prepared_local_work_driver(work, root) ~ admitted_launch_matches( ~ let before = snapshot()? ~ observations::review(&ctx, work)? ~ snapshot()? == before"),
    (29,"refresh_work_driver","ui.work_driver_read.as_mut() ~ ui.command_history = history ~ review_commands("),
    (30,"command_history","ui.completed.as_ref()? ~ ui.command_history.as_ref()? ~ id == app.session_id() && &ui.work_driver.as_ref()?.work_id == job"),
]:
    rule(f"OBSERVE-{n}",view21,fn,anchors,display21,"human launch and displayed job stay bound","assert_eq!(command_history(&app), Some(label.as_str()))")
# P22. Effective envelope and immutable admission, session checks, and
# deterministic consumers. A bridge fixture does not establish a live issuer.
ops22 = "harw-ops/src/work_driver.rs"
reader22 = "released_status_requires_the_original_session_and_current_reader_epoch"
turn22 = "harw-cli/src/native_work_claim/turn.rs"
native22 = "harw-native-model-bridge/src/work_state/mod.rs"
hint22 = "history_vetoes_completion_but_never_fills_current_verification_slots"
test22 = "harw-native-model-bridge/src/work_state/tests.rs"
for i,src,fn,witness,test,assertion,why in [
    (1,journal21,"projected_driver","driver_candidate(row) ~ expected.input = released_input(row) ~ expected.job.kind ~ effective(row).as_ref() != Some(&expected)", "released_driver_observation_requires_exact_outer_and_inner_job","assert!(jobs.effective_driver_observations(&current, forged).is_err())","reject altered effective job"),
    (2,journal21,"released_input",'envelope.get("driver_origin") ~ fields.get("reader") ~ fields.get("goal") ~ envelope.len() != fields ~ input.get("personal_execution") ~ !parts.insert(part)',"released_driver_observation_rejects_spoofs_even_with_permissive_decoder","assert!(jobs.effective_driver_observations(&jobs.get(&row.job.id)?, project_fixture).is_err())","no personal or duplicate part"),
    (3,journal21,"bound_identity",'projected_driver(row, effective)? ~ identity(jobs, store, &inner)? ~ return Ok(binding) ~ store.read_sidecar(WORK_DRIVER_PERSONAL_ROUTES ~ &row.job.kind, &row.input, binding',"released_driver_observation_requires_exact_outer_and_inner_job","assert!(jobs.effective_driver_observations(&actual, project_fixture).is_err())","outer epochs and inner launch identify history"),
    (4,ops22,"admit_driver_job","released_sources_of(home, ctx.session_id().as_str()) ~ wrap_released_source(record, reader, sources) ~ observations::stamp_reader(ctx, jobs, &mut record, original) ~ jobs.admit(&record)",reader22,"assert!(observations::reader_current(&original, &jobs, &row).is_some())","pin opening reader before admission"),
    (5,ops21,"reader_binding","require_principal(ctx) ~ scope.owns_ledger(jobs) ~ Permission::ReadWorkspace ~ scope.check_current() ~ released_sources_of(scope.home(), ctx.session_id().as_str()) ~ reader != work.reader ~ work.sources.contains(source) ~ ctx.session_id(), principal, ctx.tenant() ~ &work.input, goal ~ scope.check_current()",reader22,"assert!(observations::reader_current(&original, &jobs, &revoked).is_none())","deny source epoch mismatch"),
    (6,ops22,"work_driver_status","observations::reader_current(ctx, jobs, &record) ~ read_state_sidecar( ~ observations::review(ctx, &record.job.id) ~ jobs.get(&record.job.id) ~ observations::reader_current(ctx, jobs, &record)",reader22,"assert!(observations::reader_current(&other, &jobs, &row).is_none())","same user in another session refused"),
    (7,ops21,"effective_driver","effective_job(row) ~ WorkDriverRunInput::from_job(row) ~ work.driver_origin?.goal? ~ pin.id != input.goal_id ~ input.tenant.as_ref() != Some(row.scope.tenant()) ~ input.prerequisites.is_some() ~ id == &input.requested_by",read21,"assert!(effective_driver(&ready).is_none())","old release missing original goal unavailable"),
    (8,rev21,"observation_source","is_released_source_kind(&row.job.kind) ~ Some(ProjectGuard::Released(_)) ~ project.check()? ~ source.bind_live_release(&row, &goal, plan, &scoped) ~ project.check()?",read21,"assert!(pinned.task_commitment(first).flatten().is_some())","recheck project around typed binding"),
    (9,ops21,"bind_live_release","goal.status != GoalStatus::Active ~ goal.plan_revision != Some(plan.revision) ~ Self::capture(Some(goal), Some(plan))? != self ~ pinned_graph(plans, &row.job.id, self.plan.as_ref()?)? ~ plans.plan_meta(&plan.id) ~ self.bind_release(row, &admitted, meta)",read21,"assert!(source.clone().bind_live_release(&ready, &stale_goal, &plan, &plans).is_none())","live tip must match historical obligation"),
    (10,ops21,"bind_release","effective_driver(row)? ~ same_goal(Some(goal), origin.goal.as_ref()) ~ plan.goal_id.as_deref() ~ meta.archived || meta.approval != PlanApproval::Confirmed ~ self.plan != input.admitted_plan ~ TaskPin::capture(origin.reader ~ pin.resolve(&origin.reader ~ pin.commitment()?",read21,"assert!(pinned.task_commitment(other).is_none())","no attribution for unpinned task"),
    (11,ops21,"project","!same_goal(e.goal.as_ref(), Some(start)) ~ e.task_pin != source.task_commitment(&e.obligation)? ~ same_goal(source.goal.as_ref(), e.goal.as_ref()) ~ pinned.unique(",read21,"assert_eq!(counts, (1, 0, 1))","only one observed slot"),
    (12,ops21,"recover","pinned_graph(store, &row.job.id, base)? ~ g.plan_revision != Some(now.revision) ~ source.bind_release(row, original, meta)? ~ jobs.effective_driver_observations(row, effective_driver) ~ project(&history, &source ~ plans?.plan_meta(&plan.id) ~ plans?.current()",read21,"assert_eq!(counts, (0, 0, 2))","stop before terminal leaves both unknown"),
    (13,ops21,"review","owner != principal.id() ~ reader_current(ctx, jobs, &row)? ~ recover(jobs, &row ~ goal.revision != fresh.revision ~ reader_current(ctx, jobs, &row)?",reader22,"assert!(observations::reader_current(&other, &jobs, &row).is_none())","no inspection right from cross-session identity"),
    (14,ops21,"claimed_history","row.admits_endpoint_attempt( ~ l.matches_token(token) ~ launch_pin_current(jobs, row) ~ name == WORK_DRIVER_JOB_KIND ~ goal.plan_revision != Some(plan.revision) ~ input.admitted_plan != source.plan ~ jobs.driver_observations(row).ok()?",read21,"assert!(claimed.is_none())","project releases never feed direct model claim"),
    (15,ops21,"claimed_history","e.epoch == token.epoch && e.attempt == attempt && e.lease == lease ~ project(&current, &source ~ row.revision, attempt, token.epoch, lease ~ jobs.get(&token.work_id).ok()? != *row || !live()",read21,"assert!(claimed_history(&jobs, &live, &other, &goal, &plan).is_none())","stale lease and claim fail"),
    (16,rev21,"current_checks","is_released_source_kind(&row.job.kind) ~ self.observation_source()? != expected ~ claimed_history(&parent.jobs, &row, &parent.token, goal, plan) ~ self.observation_source()? != expected",read21,"assert_eq!(checks, [first, HistoricalCheck::Unknown])","fresh current vector only"),
    (17,driver,"drive_round","WorkDriver::decide_with_plan( ~ WorkDriveStep::Judge ~ WorkDriveStep::ProposeAchieved ~ ports.verifier.current_checks(&goal, bound).await ~ command_history_check(&decision_input, bound, &checks) ~ HistoricalCheck::Conflicting ~ state.verification == VerificationState::Passed ~ if inconsistent ~ return RoundEnd::Finish(needs_input(",hint22,"assert_eq!(reconcile_history(&f.input(), &f.plan, &[Met], ReviewCompletion), Ok(Abstain))","contradiction veto at review"),
    (18,state21,"command_history_check","evaluate_goal_with_evidence(goal, Some(plan)) ~ exact_work_source_receipt(input, plan)? != exact_work_source_receipt(&refreshed, plan)? ~ goal.acceptance_criteria.iter() ~ goal.invariants.iter() ~ checks.get(index) ~ native_command_step_digest(step) ~ positions.insert( ~ count != checks.len()","history_checks_only_pinned_goal_command_and_invariant_positions","assert!(command_history_check(&f.input(), &f.plan, &[]).is_err())","missing position denies"),
    (19,native22,"history_allows_advice","command_history_check(input, plan, checks) ~ Ok(permits_review(input, history))",hint22,"assert!(reconcile_history(&f.input(), &f.plan, &[Met], ReviewCompletion).is_err())","history cannot repair stale report"),
    (20,native22,"reconcile_checked_history","!permits_review(input, history) ~ NativeWorkAdvice::Abstain ~ history.is_some() && advice == NativeWorkAdvice::ReviewCompletion ~ input.report.criteria_met.len() ~ !harw_plan::goal::completion_supported(input.goal, &input.goal.evidence)",hint22,"assert_eq!(reconcile_history(&f.input(), &f.plan, &[Met], Abstain), Ok(Abstain))","no advice invented"),
    (21,turn22,"step_pending","self.read(session, handle, input, plan)? ~ live != expected || observed != history ~ history_allows_advice(input, plan, &history.0)? ~ self.claim.model_for( ~ round.step_with_history(model, input, plan, &history.0, ~ read()? ",hint22,"assert_eq!(reconcile_history(&f.input(), &f.plan, &[Met], ReviewCompletion), Ok(Abstain))","gate on history before load and release"),
    (22,turn22,"readback","self.turn.read(session, handle, input, plan)? ~ current != self.expected || history != self.history ~ WorkRefusal::Stale",read21,"assert!(claimed_history(&reopened, &row, &claim.token, &goal, &plan).is_none())","pending hint fenced by exact history"),
]:
    tests = store21 if i <= 3 else ops22 if test == reader22 else ops21 if test == read21 else test22
    rule(f"MEMJOB-{i:02}",src,fn,witness,test,why,assertion,tests)

episode22 = "harw-ops/src/dream/episode.rs"
internal22 = "internal_session_is_not_experience_even_under_an_ordinary_thread_name"
profile22 = "a_profile_dream_skips_readers_and_needs_a_sound_registry"
for i,src,fn,witness,test,assertion,why in [
    (1,part,"recent_dream_context","session_part(transcript_root, &session_id) ~ transcripts.reader(&session_id) ~ record.session_id != session_id ~ SessionPurpose::from_opening_record(&record).is_some() ~ discard_session = true ~ session_part(transcript_root, &session_id) ~ history.to_model_messages()",internal22,'assert!(build_recent_dream_context(dir.path()).map_err(ctx("filter"))?.is_empty())',"internal marker overrides thread name"),
    (2,part,"launch","self.admit(trigger)? ~ recent_dream_context(&self.transcript_root, part.as_ref(), &skip) ~ AdmittedDream { host: self, part, excluded: skip } ~ admitted.may_write() ~ run_dream(&admitted,",profile22,"assert!(frozen.may_write().is_err())","frozen reader list must stay current"),
    (3,part,"reflect","self.may_write()? ~ self.host.reasoner.reflect(label, prompt).await? ~ self.may_write()?",profile22,"assert!(frozen.may_write().is_err())","no reuse after reader change"),
    (4,part,"may_write","reader_sessions(home, profile_dir) ~ != self.excluded ~ recheck(context) ~ session_store_part(context) ~ knowledge_matches(context, &self.host.knowledge) ~ ledger_matches(context, jobs) ~ self.host.reasoner.may_write()",profile22,"assert!(frozen.may_write().is_err())","revalidate scope before effects"),
    (5,episode22,"checked",'report.verified_command_terminal().is_none() ~ evidence.actor != "runtime:work-driver" ~ report.native_command_observation()? ~ native_command_step_digest(step)?',"synthetic_exits_cannot_teach_failure_correction_or_recovery","assert_eq!(fail.check, None)","synthetic exit cannot teach"),
    (6,episode22,"project","frame.pin.resolve( ~ !day.structured ~ !day.visibility.visible_to_caller(scope.caller) ~ KnowledgeOrigin::Project(p) if p == scope.project ~ r.value.verified_command_terminal() ~ !seen.insert((terminal.job.as_str(), terminal.attempt.as_str())) ~ checked(plan, node, r.value)","synthetic_exits_cannot_teach_failure_correction_or_recovery","assert_eq!(fail.check, None)","no repeated attempt or foreign project"),
    (7,"harw-ops/src/dream.rs","visible_reports","crate::diary::operator_origins(store) ~ artifact.frontmatter.visibility.visible_to_caller(viewer) ~ origins.allows(&artifact.frontmatter.origin()) ~ visible.insert(artifact.clone())","project_reports_are_filtered_before_listing_and_bare_id_lookup",'assert!(run(&own, &["show", "other"]).is_err())',"filter before bare ID lookup"),
    (8,"harw-ops/src/diary.rs","operator_origins","KnowledgeOrigin::Project(id) ~ OriginProjects::Only([id.clone()].into_iter().collect()) ~ KnowledgeOrigin::General ~ general: true","project_day_filters_text_json_range_search_and_agent_names",'assert!(!text.contains("entry-unknown") && !text.contains("entry-foreign") && !text.contains("entry-private"))',"restricted operator preview"),
    (10,"harw-ops/src/dream.rs","dispatch","crate::plan::require_principal(ctx)? ~ knowledge_store(ctx)? ~ KnowledgeCaller::from_context(ctx) ~ run(ctx).await","the_op_runs_via_the_launcher_and_publishes_a_knowledge_event","assert!(matches!(result, Err(OpError::NotAvailable(_))))","no implicit operator from missing principal"),
    (9,dream,"run_dream",r'let prompt = dream_prompt(request.trigger, request.transcript_context, "(keine Freigabe privater Wissenseinträge für den Modellturn)\n", ) ~ LedgerJob::admit(jobs, &work_id, &request, &prompt)',"a_structured_run_writes_report_sidecar_ledger_and_state",'assert!(!prompts[0].1.contains("private-diary-19"))',"no model grant from operator preview"),
]:
    rule(f"CONTEXT-{i:02}",src,fn,witness,test,why,assertion,"harw-ops/src/dream/episode/tests.rs" if src == episode22 else src)

# P23. The reviewer, claim, retained verifier and model consumer are
# separate obligations. An affirmative result at one never creates another.
proof23 = "harw-session-store/src/approval.rs"
wire23 = "harw-session-driver/src/bridge/work_turn.rs"
live23 = "harw-cli/src/native_work_claim/turn/hosted.rs"
auth23 = "harw-ops/src/work_driver/approved_work.rs"
host23 = "harw-ops/src/dream/project_review.rs"
round23 = "harw-native-model-bridge/src/work_state/tests/rounds.rs"
scope23 = "project_learning_needs_both_session_bindings_and_the_exact_ledger"
once23 = "purpose_approval_binds_source_session_and_rejects_reuse_or_generic_answers"
clock23 = "history_authority_requires_the_live_human_witness"
permit23 = "hosted_history_is_opt_in_exact_and_bounded"
link23 = "continuation_requires_a_live_first_pin_and_the_complete_original_journal"
cursor23 = "driver_continuation_rejects_nonjournal_revisions_and_reopened_publishers"
advice23 = "command_round_reconciles_the_actual_hint_before_the_last_read"
mount23 = "isolated_tui_review_host_is_session_scoped_and_only_on_slash"
task23 = "harw-plan/src/task_pin.rs"
for i,path,fn,anchors,testsrc,test,assertion,why in [
    (1,ops22,"decode_review","HostedReview::deserialize(d)? ~ v.permits(v.asset.as_bytes(), v.release.as_bytes(), v.through_revision) ~ return Err(",ops22,permit23,'assert!(parse(serde_json::json!({"hosted_review":null})).is_err())',"explicit null invalid"),
    (2,ops22,"permits","ReviewPurpose::ReviewCommandHistoryV1 ~ (2..=129).contains(&self.through_revision) ~ (2..=self.through_revision).contains(&revision) ~ self.asset.as_bytes() == asset && self.release.as_bytes() == release",ops22,permit23,"assert!(!grant.permits(release.as_bytes(), asset.as_bytes(), 2))","no different release"),
    (3,"harw-session-driver/src/bridge.rs","parked_approval","arguments: pending.call.arguments.clone() ~ work_turn::history_notice(&pending.call.arguments) ~ summary.insert_str(0, &prefix)",ops22,permit23,"assert!(!grant.permits(asset.as_bytes(), release.as_bytes(), 4))","disclose requested bound"),
    (4,proof23,"resolve_inner","decision == ReviewDecision::Approved && history_request(expected.payload) ~ expected.actor == &record.actor ~ self.is_hosted_turn(session, request)? ~ HumanWitness::bind( ~ self.persist_resolution(",proof23,clock23,"assert_eq!(store.witnessed_history_review(&decision, &wire, &clock), attested)","actor alone insufficient"),
    (5,proof23,"history_witness","self.lock_session(session) ~ self.pending(session, request) ~ self.resolved_path(session, request) ~ saved.response != *response ~ now >= witness.expires ~ self.is_hosted_turn(session, request) ~ self.payload(session, request) ~ HumanWitness::bind( ~ expected.digest == witness.digest",proof23,clock23,"assert!(!store.witnessed_history_review(&decision, &wire, &end))","human proof expires"),
    (6,wire23,"approved","store.resolution(session, id) ~ store.witnessed_history_review(&decision, &payload ~ wire.summary.starts_with(history_notice(&pending.call.arguments)? ~ decision.actor != pending.actor ~ arguments == &pending.call.arguments",proof23,clock23,"assert!(!store.witnessed_history_review(&decision, &other, &clock))","reviewed payload and summary required"),
    (7,"harw-core/src/turn_loop/work_turn.rs","operator_review","ApprovalActor::Operator ~ e.origin.pending.actor != e.decision.actor ~ !e.origin.live() ~ (self.verify)(&e.origin.pending ~ e.origin.pending.call.arguments.get(", "harw-core/src/turn_loop/work_turn.rs","approved_enqueue_is_turn_local_and_revoked_by_stop_or_new_evidence","assert!(!captured.take_advice())","one live originating control"),
    (8,live23,"from_claim","driver.current_work(session, handle)? ~ owner.current_control()? ~ source.owns_store(jobs) ~ source.claimed(claim).is_some() && owner.approval().is_some() ~ source.pin_first_claim(claim)? ~ owner.current()?",auth23,link23,"assert!(unpinned.pin_first_claim(&claim).is_none())","pin while first claim live only"),
    (9,auth23,"pin_first_claim","self.claimed(claim)? ~ self.latest()? ~ self.jobs.pin_driver_first_claim(&first)? ~ self.first.get_or_init( ~ Arc::ptr_eq(trace, &pin) ~ self.claimed(claim)? != first",auth23,link23,"assert!(unpinned.continued(&claim, &entries).is_none())","no post-hoc reconstruction"),
    (10,journal21,"follows","now >= self.first_deadline ~ log.unindexed ~ self.tip != log.entries.last() ~ row.admits_endpoint_attempt( ~ lease.renew(heartbeat).ok()? ~ next.revision = next.revision.checked_add(1)? ~ next == *row",store21,cursor23,'assert!(store.continued_driver_row(id, &pin, &latest).is_none(), "{gap}")',"unaccounted revisions denied"),
    (11,journal21,"append_effective_driver_observation","store.write_sidecar_checked(JOURNAL, &name ~ check(&row)? ~ held.still_live() ~ write_tip(index + 1, digest)? ~ self.note_driver_commit(&row, &log, digest)",store21,cursor23,"assert!(store.continued_driver_row(id, &pin, &observed).is_none())","publish witness only after tip"),
    (12,journal21,"continued_driver_row","self.driver_pins.lock() ~ Arc::ptr_eq(&active, pin) ~ cursor.row != row ~ cursor.tip != Some(expected.last()?.digest) ~ log.unindexed || log.entries != expected || now >= cursor.first_deadline",store21,cursor23,"assert!(reopened.continued_driver_row(id, &pin, &observed).is_none())","store instance and exact history"),
    (13,auth23,"continued","self.first.get()? ~ first_claim(&self.admitted, first, claim, Timestamp::now()) ~ self.latest()? ~ self.jobs.continued_driver_row( ~ row.admits_endpoint_attempt( ~ item.epoch == 1 && item.attempt == 1",auth23,link23,"assert!(original.continued(&claim, &forged).is_none())","no substituted journal"),
    (14,live23,"admitted_row","work.claimed(self.claim) ~ self.approval()? ~ self.jobs.driver_observations(&row) ~ work.continued(self.claim, &entries)? != row ~ observations::claimed_history( ~ work.continued(self.claim, &entries)? != row ~ self.current_control()?",auth23,link23,"assert_eq!(original.continued(&claim, &entries), Some(row))","exact journal extension and claim"),
    (15,live23,"current","self.current_control()? ~ self.admitted_row(work, &goal, &plan)? ~ ContextAdmission::new( ~ bytes.extend_from_slice(&row.revision.to_be_bytes()) ~ bytes.extend_from_slice(digest.as_bytes()) ~ turn_revision: ContentDigest::of(&bytes) ~ binding.live_job(",auth23,link23,"assert!(original.continued(&claim, &prior).is_none())","old tip cannot authorize new hint"),
    (16,live23,"admits_product","self.approval() ~ grant.permits( ~ product.owner.as_bytes(), product.release.as_bytes(), bound.job_revision.get() ~ self.current().as_ref() == Some(bound)",ops22,permit23,"assert!(!grant.permits(asset.as_bytes(), release.as_bytes(), 4))","check loaded owner and release"),
    (17,turn22,"bind","WorkGuard::HostedTurnV1 ~ product.check_live() ~ owner.admits_product(&product, &bound) ~ owner.artifact() != Some(product.owner) ~ !owner.take_advice(jobs)",ops22,permit23,"assert!(!grant.permits(release.as_bytes(), asset.as_bytes(), 2))","no substitution before activation"),
    (18,turn22,"read","read_claimed_work_fence( ~ observations::claimed_history( ~ self.owner.admits_product(&self.claim.product, b) ~ self.owner.current().as_ref() != Some(b)",auth23,link23,"assert!(original.continued(&foreign, &entries).is_none())","recheck before returning"),
    (19,"harw-native-model-bridge/src/session_context/round.rs","step_with_history","self.admission.matches( ~ current(self.admission)? ~ live != self.expected ~ model.decide_round_with_history(input, plan, checks, read)?",round23,advice23,"assert_eq!(stale, Err(WorkRefusal::Stale))","pass exact checks through linked adapter"),
    (20,"harw-native-model-bridge/src/work_state/claimed.rs","checked_advice","exact_work_source_receipt(input, plan) ~ NativeWorkFence { scope: self.scope, lease: self.lease, source } ~ specialist::observe( ~ permits_review(input, observation.command_history) ~ self.model.infer( ~ read()? != first ~ reconcile_checked_history(input, observation.command_history, hint)",round23,advice23,"assert_eq!(calls.load(Ordering::SeqCst), 0)","invalid input cannot start inference"),
    (21,"harw-native-model-bridge/src/work_state/claimed.rs","decide_round_with_history","self.checked_advice(input, plan, checks, &mut read)? ~ WorkDriver::decide_with_plan(input, plan) ~ read()? != expected ~ self.model.status() != Status::Ready",round23,advice23,"assert_eq!(f.goal.status, GoalStatus::Active)","advice confers no authority"),
    (22,"harw-cli/src/native_work_claim.rs","review","self.product.guard != WorkGuard::LiveClaimV1 ~ owner != self.product.owner ~ history_allows_advice(input, plan, &[])? ~ self.model_for(input, plan, &mut live)?.advise(",round23,"legacy_claim_cannot_skip_command_criteria_or_invariants","assert_eq!(calls.load(Ordering::SeqCst), 0)","unbound legacy command denied"),
    (23,auth23,"capture","args.hosted_review.is_some() ~ jobs.watch_driver_start(&admitted)? ~ let work = Self ~ work.latest()?",store21,cursor23,"assert!(watch.get().is_none())","passive watch before transfer"),
    (24,journal21,"watch_driver_start","store.lock(work.as_str()) ~ ready.revision != 0 ~ store.load(work.as_str()) ~ starts.contains_key(work) ~ starts.insert(work.clone(), Arc::downgrade(&first))",store21,cursor23,"assert!(store.watch_driver_start(&initial).is_none())","no post-hoc observer"),
    (25,store21,"claim_select","update_locked_checked(work_id.as_str(), acquire, before_publish)? ~ revision == 1 ~ self.observe_driver_start(&claim) ~ self.publish(JobLifecycleEvent",store21,cursor23,"assert_eq!(seen, &first)","only after durable claim"),
    (26,journal21,"observe_driver_start","self.driver_starts.lock().ok()?.remove(work)?.upgrade()? ~ row.lease.as_ref()? != &claim.lease ~ self.pin_driver_first_claim(&row)? ~ first.set((row, pin))",store21,cursor23,"assert!(Arc::ptr_eq(active, &pin))","exact pin before handing out claim"),
]:
    rule(f"CONTINUE-{i:02}",path,fn,anchors,test,why,assertion,testsrc)

assembly23 = "harw-runtime/src/assembly.rs"
summ23 = "consolidation_keeps_disagreement_and_omits_raw_identity_and_unknown_only_history"
local23 = "local_task_does_not_convert_a_tenant_or_a_legacy_pin"
source23 = "assert!(project_local(&entries, &source, &plan, start, reader, &wrong).is_none())"
for i,path,fn,anchors,testsrc,test,assertion,why in [
    (1,assembly23,"build","isolated_project && released_entry ~ spec.entry == EntryKind::Tui ~ rustix::process::getuid() == rustix::process::geteuid() ~ spec.principal.id() == format!( ~ ApprovalStore::new(&sessions_root) ~ services.with_project_review_host(",assembly23,mount23,"assert!(host.is_none())","local operator only"),
    (2,"harw-runtime/src/services.rs","assemble","surface == ServiceSurface::Slash && self.project_review_host.is_some() ~ self.work_driver_launch_scope.get() ~ LocalReviewScope::new(Arc::clone(scope)) ~ let Some(host) = &self.project_review_host",assembly23,mount23,"assert_eq!(found.is_some(), surface == ServiceSurface::Slash)","no model tool access"),
    (3,ops22,"admit_driver_job","observations::local_origin(ctx, jobs, &record, goal) ~ record.input[observations::LOCAL_ORIGIN] ~ serde_json::to_value(origin) ~ jobs.admit(&record)",ops21,read21,source23,"bind on admission"),
    (4,ops21,"local_binding","!scope.owns_ledger(jobs) ~ principal.id() != input.requested_by ~ !launch_pin_current(jobs, row) ~ pinned_graph(&store, &row.job.id, base)? ~ meta.approval != PlanApproval::Confirmed ~ principal, ctx.session_id() ~ local_tasks(binding, row.scope.tenant()",ops21,read21,source23,"same source requires confirmed plan"),
    (5,task23,"isolated_local_commitment",'plan.tenant.is_some() || job_tenant.as_str() != "tui" ~ meta.approval != crate::PlanApproval::Confirmed ~ plan.nodes.iter().filter( ~ digest: snapshot_digest(plan)? ~ pin.commitment()',task23,local23,"assert!(bind(&plan, &other, view)?.is_none())","no conversion to another tenant"),
    (6,ops21,"local_tasks","TaskPin::isolated_local_commitment(binding, tenant, plan, meta, id) ~ TaskPin::capture(binding, tenant, plan, meta, id) ~ pin.resolve(&binding, tenant, plan, meta)",task23,local23,"assert!(local.is_some())","distinct task domains"),
    (7,ops21,"project_local","first.epoch != row.lease_epoch ~ entry.attempt != first.attempt || entry.lease != first.lease ~ event.obligation.task.is_none() ~ !same_goal(event.goal.as_ref(), Some(start)) ~ project(entries, source, Some(plan) ~ row.revision, first.epoch",ops21,read21,source23,"no detached historical event"),
    (8,ops21,"learning_source","scope.0.admits(ctx, jobs, &row) ~ row.input.get(LOCAL_ORIGIN)? ~ reader != origin.reader ~ jobs.driver_observations(&row) ~ project_local(&entries, &source, &plan ~ *expect_exit != obligation.expected ~ retained_command_matches( ~ goal.revision != now.revision ~ jobs.driver_observations(&row).ok()? != entries",proc21,exit21,"assert!(!retained())","no projection after lost process proof"),
    (9,proc21,"retained_command_matches","attempt_id_for(job, 1) ~ RecordStore::<StoredJob>::open_existing_ambient( ~ store.load(job.as_str()) ~ store.read_sidecar( ~ !retained_exit( ~ store.load(job.as_str()).ok()? != stored ~ store.read_sidecar(",proc21,exit21,"assert!(retained())","double read of actual attempt"),
    (10,proc21,"retained_exit","split_command(raw) ~ stored.lease_epoch == 1 ~ envelope.spec.sandbox == SandboxRequirement::Required ~ record.matches_completion( ~ record.exit == Some(ExitOutcome::Exited(code)) ~ LifecycleEvent::Spawned, end ~ completion_binding(config, raw, stored, record, code) == Some(expected)",proc21,exit21,'assert!(!retained_exit(&config, "other", &row, &rec, code, digest))',"bind exact command and outcome"),
    (11,host23,"scope","!human(principal) ~ !scope.owns_ledger(jobs) ~ session_part(base, session) ~ catalog_session_purpose(session) ~ !record.bound_sessions().contains(session.as_str()) ~ scope.check_current()",host23,scope23,"assert!(host.scope(&op).is_none())","session and part must agree"),
    (12,host23,"offer","self.read(ctx, &work)? ~ Pending::new( ~ self.store.issue_with_payload(&pending.record, &pending.payload) ~ !pending.intact(&self.store)",host23,once23,"assert!(pending.decide(&store, ReviewDecision::ApprovedOnce).is_none())","review commitment only"),
    (13,host23,"decide","Timestamp::now() >= self.expires ~ !self.intact(store) ~ store.resolve_hosted_response( ~ resolved.decision == decision ~ self.intact(store) ~ store.resolution(",host23,once23,"assert!(pending.decide(&store, ReviewDecision::ApprovedOnce).is_none())","consume exactly once"),
    (14,host23,"answer","pending.addressed_to( ~ slot.take()? ~ self.read(ctx, &pending.work)?.0 != pending.source ~ pending.decide(&self.store, decision)? ~ decision == ReviewDecision::Rejected ~ self.read(ctx, &pending.work)? ~ fresh != pending.source ~ episode::consolidate(&summary)",host23,scope23,'assert!(dispatch(&op, &["missing-job".into()]).is_err())',"no release without revalidation"),
    (15,episode22,"consolidate","summary.revision? ~ HistoricalCheck::Conflicting => conflicting += 1 ~ HistoricalCheck::Unknown => unknown += 1 ~ unknown == summary.checks.len()", "harw-ops/src/dream/episode/tests.rs",summ23,'assert!(!text.contains("private-goal"))',"only historical counts"),
    (16,"harw-ops/src/dream.rs","dispatch",'parsed.subcommand() == Some("learn") ~ return project_review::dispatch(ctx, parsed.rest())',host23,scope23,"assert!(host.scope(&op).is_some())","dedicated local command"),
]:
    rule(f"LOCALDREAM-{i:02}",path,fn,anchors,test,why,assertion,testsrc)

# P24. A registry entry is passive. Numeric observations stay outside the
# V1 engine. Exercise both real fences and the return of the actual hint.
reg24 = "harw-native-model-bridge/src/registry.rs"
os24 = "harw-native-model-bridge/src/os_lifecycle/mod.rs"
ost24 = "harw-native-model-bridge/src/os_lifecycle/tests.rs"
spec24 = "harw-plan-bridge/src/native_work_state/specialist.rs"
st24 = "harw-plan-bridge/src/native_work_state/specialist/tests.rs"
policy24 = "harw-native-model-bridge/src/work_state/specialist.rs"
passive24 = "passive_link_preserves_release_descriptor_without_probing_or_loading"
pins24 = "assert_eq!(linked.descriptor(Capability::WorkAdvice), Some(descriptor))"
cap24 = "stored_budget_or_round_limit_substitution_never_reaches_factory"
regtest24 = "discovery_is_passive_and_cannot_supply_a_different_inventory"
ostest24 = "loss_of_isolation_at_factory_boundaries_blocks_load_or_publication"
masks24 = "live_masks_preserve_unknown_legacy_attempt_and_known_zero_without_padding"
label24 = "no_judge_or_worker_output_in_views_and_verdict_closes_both_views"
lost24 = "lost_specialist_fence_stops_before_inference"
equal24 = "indistinguishable_v1_counts_do_not_hide_unknown_evidence_from_review"
lim24 = "no_load_or_reuse_past_any_review_budget"
assign24 = "assignment_and_judge_unknowns_cannot_reopen_a_specialist_view"
for i,path,fn,anchors,testsrc,test,assertion,why in [
    (1,pack,"link","self.check_manifest(expected, target, weights)? ~ spec.abi.capability() != spec.capability ~ ArtifactDigest::of(entry.interface) != spec.interface ~ entry.implementation != spec.implementation ~ components.push((*spec, entry)) ~ self.weights.zip(weights)",entry_tests,passive24,pins24,"retain release-selected provider and storage"),
    (2,pack,"descriptor","self.components.iter() ~ spec.capability == capability ~ self.weights.map(|(pin, _)| pin)",entry_tests,passive24,"assert_eq!(linked.descriptor(Capability::MemoryReview), None)","absent channel has no descriptor"),
    (3,"harw-cli/src/native_work_model_entry.rs","compile","link.component(Capability::WorkAdvice) ~ link.descriptor(Capability::WorkAdvice) ~ pin.ok_or(LinkError::Weights)? ~ descriptor.abi ~ registry.register( ~ descriptor.interface.to_hex().parse() ~ registry.discover(id, abi, interface) ~ interface: evidence.interface() ~ weights: pin.digest.to_hex().parse() ~ registry.bind_work(evidence.pack(), expected, weights)",entry_tests,passive24,'assert_eq!(build.compile(&ir, &pack, storage, b"other").err(), Some(LinkError::Weights))',"never derive expected weights from substitution"),
    (4,reg24,"discover","abi.check_build()? ~ RegistryError::InvalidPin ~ .get(&(pack, abi)) ~ RegistryError::Unregistered ~ ContentDigest::of(component.interface) ~ interface != expected_interface ~ Ok(ComponentEvidence",reg24,regtest24,"assert_eq!((edge.pack(), edge.abi(), edge.interface()), (pack, abi, pin))","no probe or invocation needed"),
    (5,reg24,"resolve","self.discover(pack, abi, expected_interface)? ~ .get(&(edge.pack(), edge.abi())) ~ .map(|component| component.factory)",reg24,regtest24,"assert!(registry.resolve(pack, abi, pin).is_ok())","resolve from the same inventory"),
    (6,reg24,"discover","abi.check_build()? ~ .ok_or(RegistryError::Unregistered)?",reg24,"optional_discovery_distinguishes_disabled_from_missing_for_every_channel","assert_eq!(registry.discover(pack, abi, pin), Err(missing))","disabled and absent are distinct"),
    (7,"harw-cli/src/native_work_model_entry.rs","check_live","self.demand.resolve(true, (self.availability)(self.evidence.pack())) ~ Availability::NotInstalled ~ Availability::Disabled ~ Availability::Unknown ~ Availability::Unavailable",entry_tests,"substituted_package_scope_or_unavailable_product_never_publishes","assert_eq!","passive metadata cannot activate"),
    (8,turn22,"matches_job","self.bound.live_job(self.jobs, self.token) ~ WorkDriverJobInput::from_job(&row) ~ review_resources_match(&row, &job, input) ~ job.tenant == input.goal.tenant",entry_tests,cap24,"assert_eq!(claim.status(), ClaimStatus::Stopped)","bind limits to the stored job before factory"),
    (9,turn22,"review_resources_match","WorkDriverSpec::MAX_ITERATIONS ~ WorkDriverSpec::MAX_ATTEMPTS_PER_WORKER ~ WorkDriverSpec::MAX_PARALLEL_WORKERS ~ spec.stall_iterations ~ crate::job_worker::limits_from_spec(spec) ~ input.limits == limits ~ row.job.budget.max_tokens == spec.token_budget ~ row.job.budget.max_wall == wall",entry_tests,cap24,'assert!(claim.step(&live.session, &live.turn, &input, &f.plan).is_err(), "{field}")',"no relaxed round limits"),
    (10,turn22,"review_resources_match","try_from(row.job.usage.wall) ~ try_from(input.now - input.usage.started_at) ~ elapsed >= stored_wall ~ input.usage.tokens_used >= row.job.usage.tokens ~ input.usage.tokens_used < limits.token_budget ~ input.now - input.usage.started_at < limits.wall_budget ~ input.iteration < limits.max_iterations",entry_tests,"declared_token_and_wall_caps_match_the_admitted_round","assert_eq!(decision, WorkDriver::decide_with_plan(&input, &f.plan))","account subsecond usage"),
    (11,os24,"check","owner.current(&self.work) ~ live.package != self.package ~ live.spec.validate() ~ SandboxRequirement::Required ~ SandboxProfileName::NoNetwork ~ limits.memory_max.is_none() ~ !live.cgroup.is_enforced() ~ live.sandbox.dimensions() ~ !state.is_enforced()",ost24,ostest24,'assert_eq!(result.err(), Some(Error::Missing("network")))',"require actual isolation on every check"),
    (12,os24,"start","binding.check(owner)? ~ registry.register_child( ~ unit.model.start( ~ unit.current().map_err( ~ check()? ~ load(verified) ~ check()? ~ started.map_err( ~ unit.current()? ~ Ok(unit)",ost24,ostest24,"assert_eq!(calls, expected_calls)","no publication on withdrawn isolation"),
    (13,spec24,"project_specialist_input","project_native_work_state(input, plan, NativeWorkPlanMode::Bound, &mut current)? ~ fence.scope == fence.lease ~ fence.source != exact_work_source_receipt(input, plan)? ~ return Err(Denied) ~ NativeWorkSpecialistInput::check_source(input, plan)?",st24,"future_goal_or_node_evidence_is_denied_even_with_matching_source","assert!(matches!(project_specialist_input(&input, &plan, fence, &HISTORY, |_, _| true), Err(NativeWorkProjectionError::Denied)))","reject future inputs"),
    (14,spec24,"project_specialist_input","command_history_check(input, plan, checks)? ~ input.report.criteria_met.contains(&i) ~ node.evidence.iter().map( ~ positions(&goal.acceptance_criteria[i].verification) ~ goal.invariants.iter().map( ~ offset != checks.len() ~ if !current(goal, plan)",st24,masks24,"assert_eq!(view.checks[view.nodes[1].commands.clone()], [HistoricalCheck::Violated])","ordered commands preserve per-node provenance"),
    (15,spec24,"node_fields","node.dependencies.len() ~ node.read_scope.len() ~ node.write_scope.len() ~ node.forbidden_scope.len() ~ node.wave.map(u64::from) ~ .filter(|n| *n != 0) ~ a.job.is_some()",st24,masks24,"assert_eq!(work.nodes()[1].known_mask(), 0b1011111)","wave zero survives, attempt zero unknown"),
    (16,spec24,"goal_refs","evidence.digest.is_some() ~ EvidenceKind::Other => jobs = None ~ EvidenceKind::Job => jobs = jobs.map( ~ JudgeView(Row::new(",st24,masks24,"assert_eq!(judge.evidence().fields(), [Some(2), Some(1), None])","unknown kind cannot supply zero jobs"),
    (17,spec24,"project_specialist_input","judge.is_none().then( ~ Some(input.usage.tokens_used) ~ Some(limits.token_budget) ~ Some(limits.max_parallel_workers as u64) ~ input.effective_parallel.map( ~ .map(node_fields) ~ goal_refs(&goal.evidence)",st24,label24,"assert!(view.work_view().is_none() && view.judge_view().is_none())","no post-verdict views"),
    (18,spec24,"project_specialist_input","mask[12..=13].fill( ~ mask[16] = worker.is_some() ~ mask[17..=20].fill( ~ global_known[10..=11].fill( ~ global_known[13..=14].fill(",st24,label24,"assert!(!view.node_known[1][12] && !view.node_known[1][13])","unclassified evidence masks both counts"),
    (19,policy24,"observe","project_specialist_input(input, plan, expected, checks ~ match read() ~ live == expected && admission.matches(input, plan) ~ WorkRefusal::Stale ~ snapshot.fence != expected ~ snapshot.goal_revision != admission.goal_revision() ~ snapshot.plan_revision != admission.plan_revision() ~ snapshot.checks != checks",round23,lost24,"assert_eq!(result, Err(WorkRefusal::Stale))","reject transiently displaced owner"),
    (20,policy24,"observe","snapshot.work_view() ~ work.resources().fields() ~ used >= limit ~ provider.is_some_and(|cap| cap < configured) ~ work.nodes().len() != snapshot.nodes.len()",round23,lim24,"assert!(engine.advise(&input, &f.plan, || Ok(current)).is_err())","no extra provider entitlement"),
    (21,policy24,"ambiguous_evidence","snapshot.judge_view() ~ judge.evidence().fields() ~ total != digests ~ snapshot.command_history.is_some_and(|check| check != HistoricalCheck::Met) ~ snapshot.nodes.iter().enumerate() ~ !mask[12] || !mask[13] ~ !node.commands.is_empty() && !node.criterion_met",round23,equal24,"assert_eq!(hint, NativeWorkAdvice::Abstain)","same V1 counts with unknown provenance can veto completion hint"),
    (22,policy24,"restrict","ReviewJudge | ReviewCompletion ~ ambiguous_evidence(snapshot) => Abstain ~ ReviewContinue | ReviewRespawn ~ snapshot.work_view().is_none_or( ~ attempt.is_none() ~ has_job == Some(1) ~ !mask[16] ~ _ => hint",round23,assign24,"assert_eq!(specialist::restrict(&view, ReviewContinue), expected)","no assignment hint from legacy attempt"),
    (23,claimed,"start_checked","WorkAdmission::new( ~ !WorkDriver::has_review_budget(input) ~ admission.observe(input, plan, first.source)? ~ load(first.scope, &mut live)?",round23,lim24,"assert!(matches!(denied, Err(WorkRefusal::Denied)))","spent job cannot cause a new load"),
    (24,native22,"permits_review","!harw_plan_bridge::work_driver::WorkDriver::has_review_budget(input) ~ Some(HistoricalCheck::Conflicting) ~ HistoricalCheck::Violated | HistoricalCheck::Unknown ~ VerificationState::Passed",round23,advice23,"assert_eq!(calls.load(Ordering::SeqCst), 0)","no inference for conflicting history"),
    (25,"harw-plan-bridge/src/work_driver.rs","has_review_budget","input.usage.started_at <= input.now ~ limit_hit(input).is_none()",round23,lim24,"assert!(!WorkDriver::has_review_budget(&input))","share deterministic stop conditions"),
    (26,claimed,"checked_advice","specialist::observe( ~ !permits_review(input, observation.command_history) ~ self.model.infer(first.scope, observation.state.clone()) ~ read()? != first ~ reconcile_checked_history(input, observation.command_history, hint) ~ specialist::restrict(&observation, hint)",round23,equal24,"assert_eq!(decision, WorkDriver::decide_with_plan(&input, &f.plan))","V1 only, retain or abstain on actual hint"),
]:
    rule(f"NATIVEVIEW-{i:02}",path,fn,anchors,test,why,assertion,testsrc)

# P25. A selected product is mandatory. Checking never starts the build.
cmd25 = "harw-agent-compiler/src/commands.rs"
backend25 = "harw-agent-compiler/src/backend/mod.rs"
hosted25 = "harw-agent-compiler/src/model_pack/hosted.rs"
tests25 = "harw-agent-compiler/tests/model_pack.rs"
inspect25 = "operator_check_binds_real_uia_without_build_or_install"
decl25 = "hosted_selection_demands_provider_and_weights_but_no_unrelated_optional_edges"
fresh25 = "invalid_specialist_sources_block_the_factory_and_engine_reuse"
receipt25 = "covered_command_node_cannot_replace_the_goal_receipt"
for i,path,fn,anchors,testsrc,test,assertion,why in [
    (1,"harw-cli/src/agent_cmd.rs","compiler_command","AgentAction::Build ~ work_release, check_work_product, ~ AgentCommand::Build( ~ work_release, check_work_product,", "harw-cli/src/cli/tests.rs","test_agent_work_product_check_and_build_forward_the_exact_release","assert_eq!(build.check_work_product, check)","operator flag reaches compiler unchanged"),
    (2,cmd25,"selected_work","self.check_work_product && (self.work_release.is_none() || self.output.is_some()) ~ return Err( ~ !self.native || self.artifact_only || self.runner.is_some() ~ self.harw_src.as_ref().is_none_or( ~ return Err( ~ crate::backend::native::release_pin(pin).map(Some)",cmd25,"work_check_cannot_degrade_to_an_install_or_slash_command","assert!(args.selected_work().is_err())","explicit pin and source required before compilation"),
    (3,cmd25,"build_command","args.selected_work() ~ work_release, home_name: None ~ build_options.home_name = Some(native_home_name( ~ compiler.compile_input( ~ if args.check_work_product ~ return match crate::backend::check_work_product(&ctx.env, &compiled, &build_options) ~ json!(report) ~ match build(",tests25,inspect25,"assert!(!env.bin_dir().exists() && !env.build_cache_dir().exists())","no build fallthrough"),
    (4,backend25,"build_inputs","options.work_release.is_some() ~ options.runner.is_some() || options.harw_src.is_none() ~ compiled.unit.ir.role != harw_agent_dsl::roles::AgentRoleId::UserInterface ~ return Err( ~ crate::artifact_out::build_artifact(&compiled.unit)?.digest() != compiled.artifact.digest() ~ bundle.header.transport != compiled.unit.transport ~ Ok((bundle, target))",tests25,inspect25,'assert_eq!(output.json["owner"], serde_json::to_value(ir.owner)?)',"exact consuming artifact"),
    (5,backend25,"check_work_product","build_inputs(env, compiled, options)? ~ options.work_release.ok_or_else( ~ work_release: Some(release) ~ native.check_product(options.home_name.as_deref(), &compiled.artifact, &bundle)",tests25,inspect25,'assert_eq!(output.json["built"], false)',"preflight only"),
    (6,native,"check_product","find_sources(self.env, self.harw_src, NativeFlavor::Harw)? ~ self.selected_product(NativeFlavor::Harw, home_name, artifact, bundle, &src)? ~ .map(|work| work.report) ~ .ok_or_else(",native,product_test,"assert!(native.check_product(None, &artifact, &bundle).is_err())","require named home"),
    (7,native,"selected_product",'std::env::var_os("HARW_NATIVE_WORK_RELEASE") ~ select_release(self.work_release, inherited.as_deref())? ~ return Ok(None) ~ flavor != NativeFlavor::Harw ~ self.harw_src.is_none_or( ~ bundle.header.ir.get("role") ~ t.profile != TransportProfile::Offline ~ return Err( ~ NativeWorkProduct::check_launch(home_name, &bundle.header.ir)? ~ NativeWorkProduct::read(harw_src, release, artifact.digest(), self.target).map(Some)',tests25,inspect25,"assert_ne!(check().exit_code, 0)","reject substitution on recheck"),
    (8,native,"select_release","raw.to_str().ok_or_else( ~ release_pin(value) ~ .transpose()? ~ pin.as_bytes() == &[0; 32] ~ legacy.is_some_and(|other| other != pin) ~ return Err( ~ Ok(explicit.or(legacy))",native,"release_selection_never_substitutes_an_ambient_pin","assert!(select_release(Some(other), same).is_err())","no ambient override"),
    (9,native,"product_file","std::fs::symlink_metadata(&path) ~ !meta.is_file() || meta.len() == 0 || meta.len() > limit as u64 ~ return Err(invalid()) ~ std::fs::File::open(&path) ~ !opened.is_file() || opened.len() != meta.len() ~ file.take(limit as u64 + 1).read_to_end(&mut bytes) ~ bytes.len() as u64 != opened.len() || bytes.len() > limit ~ return Err(invalid()) ~ Ok(bytes)",native,"product_inputs_are_bounded_regular_files",'assert!(product_file(root, "host.rs", 4).is_err())',"reject oversize and nonregular inputs"),
    (10,hosted25,"assemble_hosted_product","ir.len() > MAX_MODEL_IR_BYTES ~ pack.len() > MAX_MODEL_PACK_BYTES ~ host.len() > MAX_MODEL_HOST_BYTES ~ weights.len() > MAX_MODEL_WEIGHTS_BYTES ~ target.is_empty() ~ std::str::from_utf8(host).is_err() ~ host.iter().all(u8::is_ascii_whitespace) ~ host.contains(&0) ~ return Err(LinkError::Implementation)",tests25,"embedded_limits_are_inclusive_and_invalid_source_is_not_a_product","assert_eq!(assemble_hosted_product(release, ir.owner, TARGET, a, b, c, d).err(), Some(expected))","bound parser and source input"),
    (11,hosted25,"assemble_hosted_product",'let contract: ModelIr = serde_json::from_slice(ir) ~ !ir.trim_ascii_start().starts_with( ~ let manifest: ModelPack = serde_json::from_slice(pack) ~ !shape.is_object() ~ shape.get("components") ~ !entries.iter().all(serde_json::Value::is_object) ~ shape.get("weights").is_some_and(|record| !record.is_object()) ~ return Err(LinkError::Manifest)',tests25,"duplicate_fields_positional_arrays_and_null_cannot_share_release","assert_eq!(assemble_hosted_product(release, ir.owner, TARGET, &i, &bytes, SOURCE, DATA).err()","reject ambiguous metadata before linking"),
    (12,hosted25,"assemble_hosted_product","weights.is_empty() ~ return Err(LinkError::Weights) ~ contract.check_hosted_product(release, owner, &manifest, target, host, weights)? ~ Ok(HostedProduct { release, ir: contract, pack: manifest, ir_bytes: ir, pack_bytes: pack, host, weights,",tests25,decl25,"assert_eq!(assemble_hosted_product(release, ir.owner, TARGET, &bytes, &manifest, SOURCE, &[]).err()","a demanded optional product needs real weights"),
    (13,native,"read","assemble_hosted_product( ~ model_ir: *assembled.ir(), model_pack: assembled.pack().clone() ~ weight_bytes: weights.len(), host_bytes: host.len(), built: false, activated: false",tests25,inspect25,'assert_eq!(output.json["activated"], false)',"no false activation claim"),
    (14,native,"build_identity","self.report.owner, self.release ~ ArtifactDigest::of(self.ir.as_slice()) ~ ArtifactDigest::of(self.pack.as_slice()) ~ ArtifactDigest::of(home_name.as_bytes())",native,product_test,'assert_ne!(product.build_identity("one"), product.build_identity("two"))',"isolate homes and raw metadata encodings"),
    (15,native,"build","product.build_identity( ~ cache_key(&identity, features, self.target, &harw_src) ~ let target_dir = if work.is_some() ~ shared.join(\"native-work\").join(&key) ~ .env(\"CARGO_TARGET_DIR\", &target_dir)",native,product_test,"assert!(main.contains(required)","product-specific build outputs"),
    (16,native,"harw_cargo_toml",'let transport_feature = if work ~ let work_deps = if work ~ "harw-native-model-bridge" ~ let features = if name == "harw-native-model-bridge" ~ toml_path(&spec.harw_src.join(name))',native,product_test,'assert!(generated.text("Cargo.toml").unwrap_or_default().contains("os-lifecycle"))',"host can use lifecycle only in opt-in output"),
    (17,spec24,"check_source","goal.evidence.iter().any( ~ node.evidence.iter().any( ~ return Err(Denied) ~ limits.max_iterations > WorkDriverSpec::MAX_ITERATIONS ~ limits.max_attempts_per_worker > WorkDriverSpec::MAX_ATTEMPTS_PER_WORKER ~ limits.max_parallel_workers > WorkDriverSpec::MAX_PARALLEL_WORKERS ~ contains(&limits.stall_iterations) ~ !limits.wall_budget.is_positive() ~ return Err(Unsupported)",round23,fresh25,"assert_eq!(engine.advise(&input, &f.plan, || Ok(pin)), Err(expected))","no reuse after invalid input"),
    (18,claimed,"start_checked","!WorkDriver::has_review_budget(input) ~ NativeWorkSpecialistInput::check_source(input, plan).map_err(WorkRefusal::Projection)? ~ admission.observe(input, plan, first.source)? ~ let model = load(first.scope, &mut live)?",round23,fresh25,"assert_eq!(start.err(), Some(expected))","reject before loader"),
    (19,native22,"reconcile_history","command_history_check(input, plan, checks) ~ reconcile_checked_history(input, history, advice)",round23,receipt25,"assert_eq!(reconcile_history(&f.input(), &f.plan, &[Met], ReviewCompletion), Ok(expected))","use one reconciliation path"),
    (20,native22,"reconcile_checked_history","!permits_review(input, history) ~ history.is_some() && advice == NativeWorkAdvice::ReviewCompletion ~ !harw_plan::goal::completion_supported(input.goal, &input.goal.evidence) ~ NativeWorkAdvice::Abstain",round23,receipt25,"assert_eq!(hint, expected)","command result never supplies missing goal receipt"),
    (21,policy24,"ambiguous_evidence","snapshot.command_history.is_some_and(|check| check != HistoricalCheck::Met) ~ return true ~ snapshot.nodes.iter().enumerate()",round23,"invariant_history_vetoes_judge_even_without_node_commands","assert_eq!(specialist::restrict(&view, ReviewJudge), expected)","invariants also veto Judge"),
    (22,spec24,"project_specialist_input","let command_history = command_history_check(input, plan, checks)? ~ command_history, invariant_commands ~ if !current(goal, plan)",st24,masks24,"assert_eq!(view.command_history, Some(HistoricalCheck::Violated))","preserve checked history for actual policy"),
]:
    rule(f"ASSEMBLY-{i:02}",path,fn,anchors,test,why,assertion,testsrc)

# P26. An inventory result never issues a grant. Pin the provider-bound
# projection separately from discovery cursors and durable job evidence.
round26 = "harw-core/src/turn_loop/round_context/mod.rs"
uia26 = "harw-runtime/src/uia_capabilities.rs"
guard26 = "harw-tools/src/sandbox_guard.rs"
policy26 = "permission_projection_separates_absent_owners_unknown_extensions_and_dispatch"
child26 = "admit_cuts_the_ceiling_alongside_the_sandbox_in_one_admission"
exact26 = "test_runtime_narrowing_preserves_exact_file_write_scope"
unknown26 = "runtime_root_discovers_then_invokes_real_mcp_without_describe"
required26 = "required_schema_without_permission_evidence_is_not_a_model_binding"
stale26 = "registered_permission_change_rejects_an_assembled_request_before_dispatch"
gate26 = "discovery_distinguishes_delegation_from_invocation_and_rechecks_policy"
meter26 = "model_surface_follows_live_turn_and_inherited_call_meters"
expiry26 = "pending_advice_expires_when_the_registered_surface_rotates"
usage26 = "shifted_accounting_origin_or_future_round_cannot_reach_activation"
lease26 = "exact_native_fence_requires_real_live_job_lease_and_fresh_store_receipt"
lease_tests26 = "harw-plan-bridge/src/native_work_state/lease_tests.rs"
native_state26 = "harw-plan-bridge/src/native_work_state.rs"
for i,path,fn,anchors,testsrc,test,assertion,why in [
    (1,assembly,"new_root_session","AgentSession::new_with_id( ~ .with_spawn_context(self.spawn_context.clone()) ~ .with_tool_permission_check(crate::uia_capabilities::tool_permission_gate)",assembly,exact26,'assert!(audit.iter().any(|entry| entry.name == "fs.read" && entry.invocation == harw_tools::discovery::Gate::CheckAtDispatch))',"mount root classifier"),
    (2,assembly,"build_spawner","ManagedAgentSpawner::new(manager, child_limits(config, model_id)) ~ .with_tool_permission_check(crate::uia_capabilities::tool_permission_gate)",controller,child26,'assert_eq!(worker.invocation_gate("fs.write"), harw_tools::discovery::Gate::Excluded)',"mount classifier at spawner"),
    (3,controller,"admit_inner","child_session.narrow_base_activation(&parent_activation) ~ if let Some(check) = self.tool_permission_check ~ child_session.install_tool_permission_check(check) ~ child_session.attach_live_mode(",controller,child26,'assert_eq!(worker.invocation_gate("fs.write"), harw_tools::discovery::Gate::Excluded)',"use child sandbox after activation cut"),
    (4,session,"invocation_gate","self.tool_requirement(canonical) == Requirement::Forbidden ~ limits.max_tool_calls == 0 ~ return Gate::Excluded ~ self.tool_permission_check, self.spawn_context() ~ return Gate::Unknown ~ check(canonical, &scope.sandbox)",turn_tests,required26,"assert!(super::capabilities::registered_tool_revision(&session).is_err())","absent classifier is unknown"),
    (5,session,"delegation_gate",'alias || name.as_str() == "py3.plan" || !ceiling.is_tool_enabled(name) ~ !harw_agent_dsl::ir_v2::GrantDistribution::transferable(name.as_str()) ~ Gate::Excluded ~ execution_owner_missing(name.as_str()) ~ Gate::MissingOwner ~ self.executable_snapshot_id().is_none() ~ Gate::Unknown ~ Gate::CheckAtDispatch',turn_tests,gate26,"assert_eq!(page.capabilities[0].delegate_execution, Gate::Unknown)","no derivation from invoke"),
    (6,uia26,"tool_permission_gate","let needs = tool_needs(canonical) ~ ToolNeeds::Unknown => Gate::Unknown ~ ToolNeeds::Unavailable { .. } => Gate::MissingOwner ~ ToolNeeds::OperationGuard => Gate::CheckAtDispatch ~ !needs.covered_by(sandbox.permissions()) => Gate::Excluded ~ exact_view_excludes_read(sandbox, canonical) => Gate::Excluded ~ !sandbox.write_scope().is_workspace() => Gate::MissingOwner",assembly,policy26,'assert_eq!(tool_permission_gate("fs.write", &read), Gate::Excluded)',"do not advertise a write on a read ceiling"),
    (7,uia26,"tool_inventory","session.capability_inventory() ~ tool_capabilities(session)? ~ entry.binding == Binding::Bound && entry.invocation == Gate::CheckAtDispatch ~ tool_permission_gate(&tool.canonical_name, &scope.sandbox) ~ == harw_tools::discovery::Gate::CheckAtDispatch ~ Capability::Direct ~ Capability::Delegated",assembly,exact26,'assert!(!inventory.iter().any(|entry| matches!(entry, crate::uia_capabilities::Capability::Direct { tool } if matches!(tool.name.as_str(), "fs.write" | "fs.edit" | "shell.exec" | "fs.glob"))))',"UIA admits only checked rows"),
    (8,guard26,"require_permission","required == Permission::ReadWorkspace ~ exact_view_excludes_read(ctx.sandbox(), tool_name) ~ Some(ToolOutput::error( ~ ctx.sandbox().permissions().contains(required)",guard26,"exact_read_projection_agrees_with_the_live_permission_guard","assert_eq!(require_permission(&context, Permission::ReadWorkspace, name).is_some(), excluded)","shared exact reader exclusion at execution"),
    (9,discovery,"invocation","self.source.activation_name(&spec.name).unwrap_or(self.full.name()) ~ session.invocation_gate(canonical)",assembly,unknown26,'assert_eq!(row["invocation"], "unknown")',"MCP name alone is no sandbox permission"),
    (10,discovery,"collect_callable_tool_catalog","collect_tool_catalog(session, authored_help)? ~ session.tool_requirement(tool.full.name()) != Requirement::Forbidden ~ matches!(tool.invocation(session), Gate::CheckAtDispatch | Gate::Unknown) ~ tool.source.executor(&function.name).is_some() ~ tool.source.tool_source_is_current()",turn_tests,gate26,'assert_eq!(page.tools, vec!["fs.read".to_owned()])',"missing publication owner omitted from model page"),
    (11,discovery,"catalog_revision","session.progressive_tools().catalog_salt ~ session.current_turn() ~ session.progressive_tools().epoch ~ spawn.sandbox.permissions().iter() ~ session.executable_snapshot_id() ~ session.default_turn_limits() ~ session.delegable() ~ session.tool_requirement(tool.full.name()), tool.invocation(session) ~ session.pass_on_tools().contains(tool.full.name()) ~ session.delegation_gate( ~ revision.extend_from_slice(ContentDigest::of(&gates).as_bytes()) ~ tool.descriptor_digest()? ~ Arc::as_ptr(&tool.source)",turn_tests,gate26,"assert!(!result.is_success())","reject discovery result on budget rotation"),
    (12,discovery,"registered_revision","catalog_revision(session, catalog)? ~ state.can_project(catalog) ~ state.is_revealed(tool) ~ revision.push(u8::from(visible)) ~ if visible ~ tool.projected.as_ref().unwrap_or(&tool.full) ~ serde_json::to_vec(wire).ok()? ~ Some(ContentDigest::of(&revision))",discovery,"reveal_changes_callability_without_rewriting_instruction_inputs","assert_ne!(earlier, current)","bind the current wire view without revealing hidden schemas"),
    (13,discovery,"prepare_model_catalog","tool.invocation(session) == harw_tools::discovery::Gate::CheckAtDispatch ~ binding != harw_tools::discovery::Binding::Bound ~ return Err(crate::CoreError::TurnRejected( ~ registered_revision(session, &catalog) ~ if !state.can_project(&catalog) ~ None, revision, ~ Ok((tools, Some(projection), revision))",turn_tests,required26,"assert!(super::capabilities::registered_tool_revision(&stopped).is_err())","required permission verified even for eager schemas"),
    (14,"harw-core/src/turn_loop/control/mod.rs","remaining_tool_calls","let meter = self.meter() ~ self.limits.max_tool_calls.saturating_sub(meter.tool_calls) ~ match meter.tool_call_budget ~ turn.min(limit.saturating_sub(before.saturating_add(meter.tool_calls))) ~ None => turn",turn_tests,meter26,"assert_eq!(control.remaining_tool_calls(), 0)","actual turn and inherited ceilings"),
    (15,round26,"assemble_round_request","let remaining = control.remaining_tool_calls() ~ let offer_tools = personal.is_none() && remaining > 0 ~ if !offer_tools ~ (Vec::new(), Vec::new(), None, None) ~ super::discovery::prepare_model_catalog(session)? ~ if offer_tools ~ append_handoff_tools( ~ ModelRequest::with_context_program_parts( ~ tools, ~ registered_tools, ~ tool_capacity: personal.is_none().then(|| (control.clone(), remaining))",turn_tests,meter26,"assert!(final_request.tools.is_empty())","no offers once exhausted"),
    (16,round26,"before_dispatch","meter.remaining_tool_calls() != *expected ~ self.registered_tools.is_some_and( ~ super::capabilities::registered_tool_revision(session).ok() != Some(expected) ~ return Err(CoreError::TurnRejected(retrieval::STALE_CONTEXT.to_owned())) ~ crate::context_ledger_hook::record_turn(",turn_tests,stale26,"assert!(matches!(result, Err(CoreError::TurnRejected(reason)) if reason == super::retrieval::STALE_CONTEXT))","reject stale request before ledger"),
    (17,"harw-core/src/turn_loop/capabilities.rs","registered_tool_revision","let (_, _, revision) = super::discovery::prepare_model_catalog(session)? ~ Ok(revision)",turn_tests,stale26,"assert_ne!(super::capabilities::registered_tool_revision(&session)?, old)","use real assembly for readback"),
    (18,turn22,"read","!self.owner.admits_session(session) ~ harw_core::turn_loop::capabilities::registered_tool_revision(session) ~ .map_err(|_| WorkRefusal::Denied)? ~ read_claimed_work_fence( ~ claimed_history( ~ registered_tools, activity, claim,",entry_tests,expiry26,"assert_eq!(claim.status(), ClaimStatus::Stopped)","bind model hint to actual session catalog"),
    (19,"harw-native-model-bridge/src/session_context/round.rs","step_with_history","let live = current(self.admission)? ~ live != self.expected ~ harw_core::turn_loop::capabilities::registered_tool_revision(self.session).ok() ~ != Some(self.expected.registered_tools) ~ return Err(WorkRefusal::Stale) ~ model.decide_round_with_history(",round23,"pinned_turn_and_job_have_independent_revisions","assert_eq!(stale.step::<ErasedWorkEngine>(None, &input, &f.plan, |_| Ok(foreign)), Err(WorkRefusal::Stale))","reject a consistently wrong external view"),
    (20,turn22,"readback","self.turn.read(session, handle, input, plan)? ~ current != self.expected || history != self.history ~ return Err(WorkRefusal::Stale) ~ Ok(self.output)",entry_tests,expiry26,"assert_eq!(pending.readback(&live.session, &live.turn, &input, &f.plan), Err(WorkRefusal::Stale))","no advice across schema visits"),
    (21,turn22,"review_resources_match","input.usage.started_at.unix_timestamp_nanos() != row.submitted_at.as_nanosecond() ~ input.now.unix_timestamp_nanos() < lease.acquired_at.as_nanosecond() ~ input.now.unix_timestamp_nanos() > Timestamp::now().as_nanosecond() ~ !harw_plan_bridge::work_driver::WorkDriver::has_review_budget(input) ~ return false ~ input.usage.tokens_used >= row.job.usage.tokens",entry_tests,usage26,'assert!(claim.step(&live.session, &live.turn, &input, &f.plan).is_err(), "{field}")',"no queue-time reset or future clock"),
    (22,turn22,"matches_job","self.bound.attempt.get() <= row.job.retry.max_attempts ~ review_resources_match(&row, &job, input) ~ job.tenant.as_ref() == Some(row.scope.tenant())",entry_tests,"unspent_zero_tool_ceiling_and_in_flight_tokens_allow_model_only_review","assert_eq!(live.jobs.get(&live.token.work_id)?, before)","zero tool allowance does not consume model budget"),
    (23,native_state26,"read_claimed_work_fence","row.job.attempts.checked_add(1).ok_or(Denied)? ~ attempt > row.job.retry.max_attempts ~ !row.admits_endpoint_attempt( ~ !lease.matches_token(token) ~ lease.heartbeat_at.checked_add(lease.ttl).ok() != Some(lease.expires_at) ~ row.job.budget.check(&row.job.usage).is_err() ~ let before = read()? ~ latest().ok_or(Denied)? ~ let after = read()? ~ if before != after ~ return Err(Denied)",lease_tests26,lease26,"assert_eq!(renewed, Err(NativeWorkProjectionError::Denied))","renewal during source read invalidates the pair"),
    (24,native_state26,"read_claimed_work_fence",'if before != after ~ of_domain_stream("harwness.native-work-owner.v2" ~ &after.scope, &after.job.id, &after.job.kind, &after.input, ~ after.revision, after.job.attempts, &after.job.retry, ~ &after.job.budget, &after.job.usage ~ &lease.holder, lease.epoch, lease.acquired_at, lease.heartbeat_at, lease.expires_at, ~ Ok(NativeWorkFence',lease_tests26,lease26,"assert_ne!(charged.scope, next.scope)","same-token usage changes rotate the local scope"),
]:
    rule(f"SURFACE-{i:02}",path,fn,anchors,test,why,assertion,testsrc)

# P27. Explorer reads enter through the real tool provider. Only a
# post-persistence visible pair may condition a subsequent proposal.
provider27 = "harw-tool-explorer/src/provider.rs"
scan27 = "harw-explorer/src/scan.rs"
edge27 = "harw-explorer/src/relations.rs"
wire27 = "harw-tools/src/exploration.rs"
admit27 = "harw-core/src/turn_loop/explorer_preflight.rs"
result27 = "harw-core/src/turn_loop/discovery/exploration.rs"
tests27 = "harw-core/src/turn_loop/tests/explorer.rs"
required27 = tests27,"required_explorer_needs_the_linked_parser_before_model_dispatch","assert!(capabilities::registered_tool_revision(&session).is_err())"
known27 = tests27,"explorer_needs_an_offered_schema_validator_and_known_permission","assert_eq!(handler.total_reviews(), 0)"
batch27 = tests27,"explorer_batch_refuses_bad_arguments_before_approval_or_parallel_execution","assert_eq!(handler.reviews_for(&invalid.id), 0)"
resume27 = tests27,"explorer_approval_cannot_restore_an_expired_catalog_visit","assert_eq!(calls.load(Ordering::SeqCst), usize::from(!rotate))"
context27 = "harw-core/src/turn_loop/tests/retrieval.rs","explorer_rechecks_the_model_context_after_an_approval_pause","assert_eq!(calls.load(Ordering::SeqCst), 0)"
budget27 = tests27,"explorer_approval_does_not_reset_or_double_charge_the_child_read_budget","assert_eq!(handler.reviews_for(&second.id), 0)"
read27 = tests27,"discovery_exposes_the_linked_read_protocol_without_a_grant","assert_eq!(entry.outcome, Observation::InventoryOnly)"
prior27 = "exploration_requires_the_exact_visible_persisted_pair_and_visit"
pair27 = tests27,prior27,"assert!(prior.current(&session))"
edit27 = tests27,prior27,"assert!(session.explorer_result.is_none())"
stale27 = tests27,prior27,"assert!(!prior.current(&session))"
link27 = "link_origin_uses_exact_read_and_filtered_ordinal_without_text"
span27 = provider27,link27,'assert_eq!(text.get(start as usize..end as usize), Some("See [private-label](docs/guide.md)."))'
pin27 = provider27,link27,"assert_ne!(first.revision, second.revision)"
hidden27 = provider27,"dependency_targets_must_exist_in_the_visible_scan",'assert!(!value.to_string().contains(".private"))'
meta27 = provider27,"projects_and_matches_distinguish_manifest_metadata_and_unavailable","assert!(view.items.iter().any(|i| i.source == Source::Unavailable))"
parser27 = provider27,"strict_preflight_matches_both_specs_and_rejects_bad_arguments","assert!(explorer_demand(&changed, None).is_none())"
for i,path,fn,anchors,proof,why in [
    (1,assembly,"new_root_session","AgentSession::new_with_id( ~ .with_tool_permission_check(crate::uia_capabilities::tool_permission_gate) ~ .with_explorer_check(harw_registry_defaults::profile::explorer_demand)",required27,"root parser and sandbox"),
    (2,assembly,"build_spawner","ManagedAgentSpawner::new( ~ .with_tool_permission_check(crate::uia_capabilities::tool_permission_gate) ~ .with_explorer_check(harw_registry_defaults::profile::explorer_demand)",known27,"spawner parser alongside permission check"),
    (3,controller,"admit_inner","child_session.install_tool_permission_check(check) ~ if let Some(check) = self.explorer_check ~ child_session.install_explorer_check(check)",budget27,"child validates in its own session"),
    (4,"harw-registry-defaults/src/profile.rs","read_only_base","Arc::new(ExplorerToolProvider::new()) ~ vec![filesystem, doc, explorer, dependencies]",parser27,"registry supplies real Explorer"),
    (5,provider27,"explorer_demand","Demand::for_name(spec.name())? ~ validate_explorer_call(spec, call).then_some(demand) ~ matches_spec(spec).then_some(demand)",parser27,"same typed interface across discovery and dispatch"),
    (6,provider27,"validate_explorer_call","call.arguments.as_object() ~ fields.values().any(Value::is_null) ~ !matches_spec(spec) ~ validate_relative(path).is_ok() ~ serde_json::from_value::<ExploreTreeArgs>(args) ~ serde_json::from_value::<ExploreProjectsArgs>(args) ~ serde_json::from_value::<ExploreRelationsArgs>(args) ~ serde_json::from_value::<ExploreFindArgs>(args) ~ (1..=MAX_FIND_LIMIT).contains(&n)",parser27,"exact four parser branches with bounded inputs"),
    (7,discovery,"explorer_visible","session.explorer_check ~ Demand::for_name(name) ~ alias.is_none() ~ self.invocation(session) == Gate::CheckAtDispatch ~ tool_binding(session.registry(), name) == Binding::Bound ~ check(&self.full, None) == Some(demand) ~ check(spec, None) == Some(demand)",known27,"no alias or partial descriptor binding"),
    (8,discovery,"collect_callable_tool_catalog","tool.source.executor(&function.name).is_some() ~ tool.source.tool_source_is_current() ~ tool.explorer_visible(session)",required27,"required missing parser blocks dispatch"),
    (9,discovery,"capability","binding != Binding::Bound ~ outcome: Observation::InventoryOnly ~ invocation == Gate::CheckAtDispatch && alias.is_none() ~ session.explorer_check.and_then(|check| check(&tool.full, None))",read27,"read metadata gives no authority"),
    (10,admit27,"capture","session.explorer_check? ~ request.tools.iter() ~ session.spawn_context()?.sandbox.clone() ~ discovery::explorer_predecessor(session, request).ok()?",pair27,"only wire-offered schema and visible input"),
    (11,admit27,"allows","offer.tools.iter() ~ matching.next().is_none() ~ scope.sandbox == offer.sandbox ~ session.invocation_gate(name) == Gate::CheckAtDispatch ~ validate(spec, Some(call)) ~ prior.current(session) ~ offer.still_current(session) ~ control.tool_checkpoint(0).is_none()",batch27,"reject unavailable permission or bad proposal"),
    (12,admit27,"still_current","scope.sandbox == self.sandbox ~ retrieval::ContextAttempt::is_current ~ capabilities::registered_tool_revision(session).ok() == Some(self.revision)",context27,"stale context refuses approval"),
    (13,"harw-core/src/turn_loop/dispatch/mod.rs","try_execute_parallel_calls","super::explorer_preflight::applies(session, &call.name) ~ return Ok(ParallelOutcome::NotApplicable) ~ preflight_approvals(session, calls, prepared)",batch27,"serial admission before parallel approval"),
    (14,turn_loop,"drive_turn","explorer_preflight::Offer::capture( ~ round_context.before_dispatch(session, ctx, &request)? ~ offer.context = attempt.clone() ~ control.tool_checkpoint(response.tool_calls.len()) ~ let session_denial = apply_session_guard( ~ !explorer_preflight::allows(session, &call, explorer_offer.as_ref()) ~ session.pending_explorer_offer = explorer_offer.take()",budget27,"preserve charged admission across pause"),
    (15,turn_loop,"resume_after_approval_with_store","session.resolve_approval(&actor)? ~ session.pending_explorer_offer.take() ~ !explorer_preflight::allows(session, &pending.call, explorer_offer.as_ref()) ~ note_grant_answer(session, &pending.call, GrantAnswer::Approved) ~ !explorer_preflight::allows(session, &pending.call, explorer_offer.as_ref()) ~ executor.traced_execute_placed(",resume27,"original offer rechecked at actual dispatch"),
    (16,scan27,"bounded_file","self.read_bounded(relative, max_bytes) ~ ContentDigest::of(bytes) ~ if *entry != Some(pin) ~ *entry = None ~ self.incomplete() ~ self.invalidate(relative)",(scan27,"changed_and_restored_manifest_cannot_regain_its_read_pin","assert_eq!(sources.file(path), None)"),"changed and restored source stays unavailable"),
    (17,edge27,"find_relations_with","sink.directories = Some(nodes.iter() ~ node.kind == FileKind::Dir && !node.ignored ~ cargo_dependencies(scan, project, projects, &mut sink)",hidden27,"do not resolve into ignored trees"),
    (18,edge27,"push_path_dep","sink.directories.as_ref().map_or_else( ~ visible.contains(&to) ~ if !present ~ sink.push( ~ RelationKind::PathDependency",hidden27,"require observed target"),
    (19,edge27,"doc_links","scan.bounded_file(&node.path, MAX_MARKDOWN_BYTES) ~ scan.invalidate(&node.path) ~ for (text, target, span) in extract_links(&text) ~ !known.contains(to.as_path()) ~ sink.origin = Some(RelationOrigin::Line(span))",span27,"line pin from actual read"),
    (20,provider27,"explore_projects","ProjectScan::build_with_sources( ~ project_json(p, &sources) ~ observation_output(TOOL, value)",meta27,"project provenance states"),
    (21,provider27,"explore_relations","ExplorerIndex::build_with_sources( ~ .enumerate() ~ filter_kind.is_none_or( ~ relation_json(relation, i, &sources) ~ observation_output(TOOL, value)",span27,"filter preserves scan ordinal"),
    (22,provider27,"explore_find","ExplorerIndex::build_with_sources( ~ index.find(query, limit + 1) ~ .take(limit) ~ find_match_json(&index, node, &sources) ~ hit_limit || omitted > 0 || index.truncated ~ observation_output(TOOL, value)",(provider27,"test_find_limit_marks_truncation",'assert_eq!(value["truncated"], true)'),"bounded path search"),
    (23,provider27,"observation_output","match seal(tool, value) ~ Some(visible) => ToolOutput::json(visible) ~ None => error_output(",pin27,"seal only representable observations"),
    (24,wire27,"project","serde_json::from_value(row.get(\"source\")?.clone()) ~ line - 1 <= start && start < end && end <= bytes ~ project = Some(path_pin(p)?) ~ ContentDigest::of_domain_stream(SCHEMA, ~ serde_json::to_writer(w, &(tool, content))",span27,"check offsets, project identity and result domain"),
    (25,wire27,"export",'content.get("schema")?.as_str()? != SCHEMA ~ fields.remove("revision")? ~ project(tool, &visible)? ~ snapshot.revision == revision',(provider27,link27,"assert!(export(tool, &result).is_none())"),"edited result rejected"),
    (26,turn_loop,"drive_turn","!explorer_preflight::allows(session, &call, explorer_offer.as_ref()) ~ executor.traced_execute_placed(&execution_context, &call) ~ observed = discovery::result_revision(call.name.as_str(), &result) ~ if was_cancelled ~ apply_tool_guard( ~ .push_tool_result(call.id.clone(), result_value, result_duration_ms) ~ persist_last(session, store).await? ~ if let Some(abort_reason) = abort_reason ~ discovery::record_exploration(",pair27,"bind original executor result only after persistence"),
    (27,turn_loop,"resume_after_approval_with_store","executor.traced_execute_placed( ~ observed = discovery::result_revision(pending.call.name.as_str(), &result) ~ if was_cancelled ~ .push_tool_result( pending.call.id.clone(), result_value, result_duration_ms, ~ persist_last(session, store).await? ~ discovery::record_exploration(",pair27,"resumed outcome uses same evidence fence"),
    (28,result27,"record_exploration","session.explorer_result = None ~ let Some(observation) = original ~ session.history().last() ~ !offered.still_current(session) ~ if prior.matches(session.history().items()) ~ session.explorer_result = Some(prior)",edit27,"no imported or rewritten success"),
    (29,result27,"matches","c.id != self.call_item ~ invocation(&c.tool_name, &c.arguments) != Some(self.invocation) ~ r.id != self.result_item ~ r.trust != ResultTrust::Untrusted ~ result_revision(tool, &r.result) != Some(self.observation)",edit27,"same invocation and untrusted result"),
    (30,result27,"current","session.id() == &self.session ~ session.current_turn() == Some(&self.turn) ~ s.sandbox == self.sandbox ~ self.matches(session.history().items()) ~ catalog(session) == Some(self.catalog)",stale27,"no cross-visit reuse"),
    (31,result27,"explorer_predecessor","request.history.items().iter().any( ~ return Ok(None) ~ !prior.matches(request.history.items()) || !prior.current(session) ~ return Err(CoreError::TurnRejected( ~ Ok(Some(prior.clone()))",stale27,"compacted pair gives no evidence, stale input refused"),
]:
    testsrc,test,assertion = proof
    rule(f"EXPLORE-{i:02}",path,fn,anchors,test,why,assertion,testsrc)

# P28. The same candidate carries graph discovery and the still-open
# native model activation boundary. No rank or navigation edge grants trust.
pal28 = "harw-registry-defaults/src/palace_tools.rs"
nodes28 = "harw-knowledge/src/memory/palace.rs"
facts28 = "harw-memory/src/facts.rs"
index28 = "harw-memory/src/file_index.rs"
personal28 = "harw-runtime/src/assembly/personal_uia"
fed28 = personal28+"/recall/federation.rs"
turn28 = personal28+"/recall.rs"
mount28 = "harw-memory/src/routing/mounted_facts.rs"
short28 = "harw-memory/src/short_term.rs"
selector28 = "harw-memory/src/context_selector.rs"
review28 = "harw-native-model-bridge/tests/native_memory.rs","native_review_keeps_identical_bytes_scoped_and_rejects_stale_or_unknown_relations","assert_ne!(first, second)"
same28 = "same_title_keeps_distinct_sources_and_alias_does_not_transfer_a_property"
title28 = pal28,same28,'assert_ne!(a["revision"], b["revision"])'
alias28 = pal28,same28,'assert_eq!(alias["alias_source"]["revision"], b["revision"])'
hidden28 = pal28,same28,'assert!(lookup("alias:Haze", 0)?.is_empty())'
property28 = pal28,same28,'assert!(!neighbor.to_string().contains("Quartz"))'
cap28 = pal28,"navigation_drops_withdrawn_nodes_and_bounds_direct_links",'assert!(!after.to_string().contains("palace/other-0"))'
consent28 = "harw-runtime/src/assembly/tests/personal_recall_dispatch.rs","wrong_purpose_or_replaced_disclosure_never_enters_history_or_dispatch","assert_eq!(transcript.send_checks.load(Ordering::Acquire), 0)"
federated28 = fed28,"exact_federated_turn_revalidates_both_dispatch_and_commit","assert!(prepare_at(turn.purpose, jiff::Timestamp::MAX).is_err())"
scope28 = facts28,"auto_recall_binds_terms_origin_and_revision_to_the_same_record","assert!(store.auto_recall_facts(FactScope::Global).is_err())"
input28 = facts28,"auto_recall_refuses_hardlinks_and_swapped_facts_directory","assert!(store.auto_recall_facts(FactScope::Project).is_err())"
receipt28 = assembly,"recall_pins_selected_record_even_when_the_visible_text_is_identical","assert_ne!(before, after.revision)"
shared28 = assembly,"shared_facts_are_capped_filtered_and_never_counted",'assert!(!text.contains("HIDDEN-MARKER"), "{text}")'
file28 = index28,"recall_index_refuses_redirected_files_and_replaced_directory","assert!(index.list().is_err())"
size28 = selector28,"selector_charges_role_and_newline_at_exact_filtered_byte_boundary","assert!(result.base.stm.is_empty())"
for i,path,fn,anchors,proof,why in [
    (1,assembly,"build","let palace_allowed = !matches!( ~ PalaceToolProvider::TOOL_PERMISSIONS ~ sandbox.permissions().contains(*needed) ~ Some(store) if palace_allowed ~ PalaceToolProvider::new(Arc::clone(store)) ~ .with_project_memory(tool_memory.clone())",cap28,"registration requires existing store and permission"),
    (2,pal28,"execute_in_context","guarded( ~ memory.check_knowledge_read(store) ~ recall_with(store, Some(call), arguments) ~ call.memory.check_knowledge_read(store).is_err()",cap28,"no delivery after project read withdrawal"),
    (3,"harw-knowledge/src/index.rs","readable_palace",'root.join("palace") ~ markdown_files(&dir, ~ store.read_artifact(&path, id, ArtifactKind::PalaceNode) ~ is_agent_readable(&node) && origins.allows(&node.frontmatter.origin()) ~ index.insert(node)',cap28,"current reviewed and scoped Palace only"),
    (4,pal28,"attach_foreign","foreign.add_shared( ~ palace_for(store, filter)? ~ find(&view)? ~ mark_origin(hit, &origin) ~ foreign.add_released( ~ foreign.attach(output)",cap28,"separate origin-filtered subgraphs"),
    (5,pal28,"palace_for","KnowledgeIndex::readable_palace(store, filter) ~ Ok(visible_navigation(&visible))",cap28,"rebuild visibility before ranking"),
    (6,nodes28,"visible_navigation","nodes.sort_by( ~ links.retain( ~ valid.contains(id) ~ target.frontmatter.origin() == original.frontmatter.origin() ~ links.dedup() ~ visit_links(&original.body, ~ i < MAX_DIRECT_LINKS ~ visible.insert(node)",hidden28,"undeclared hints and other origins cannot add edges"),
    (7,nodes28,"alias_targets","is_agent_readable(source) ~ visit_links(&source.body, ~ alias == Some(label) ~ source.frontmatter.links.contains(&id) ~ matched.push(id)",alias28,"explicit visible alias witness"),
    (8,pal28,"new","sources.sort_by( ~ alias_targets(source, label) ~ aliases.entry(target).or_insert(source)",alias28,"stable referencing node per target"),
    (9,pal28,"rank",'text.starts_with("palace/") ~ text.starts_with("alias:") ~ node.id.as_str() == text ~ node_title(node) == text ~ self.aliases.contains_key(&node.id) ~ return exact ~ KeywordRanker.rank(query, candidates)',title28,"same title retains separate IDs, exact miss abstains"),
    (10,pal28,"navigate","Navigation::new(view, text) ~ palace_query(text, hops, limit) ~ ranked_search(view, &query, &navigation)",property28,"reuse bounded recall ranker"),
    (11,pal28,"find_snippets","navigate(view, query, 0, limit)? ~ navigation_revision(node) ~ navigation.witness(&node.id) ~ !charge(&row, &mut budget) ~ hits.push(row)",alias28,"search rows retain source and budget"),
    (12,pal28,"find_nodes","navigate(view, query, max_hops, limit)? ~ links.iter().take(MAX_DIRECT_LINKS) ~ view.get(id).and_then(navigation_revision) ~ hit.hop_path.iter() ~ navigation_revision(node) ~ !charge(&row, &mut budget) ~ nodes.push(row)",property28,"typed outgoing evidence separate from path"),
    (13,nodes28,"navigation_revision","fm.extra.get(REVISION_KEY) ~ !is_agent_readable(node) ~ &node.id, fm.created_at, fm.updated_at ~ &fm.tags, &fm.links, &node.body ~ ContentDigest::of(&bytes)",title28,"selected version includes record identity"),
    (14,pal28,"charge","remaining.checked_sub(row.to_string().chars().count()) ~ return false ~ *remaining = rest",(pal28,"output_is_capped",'assert_eq!(recalled["truncated"], true)'),"charge full JSON row including references"),
    (15,facts28,"decode_auto_recall","fact_from_markdown(raw, name, scope) ~ fact.name != name ~ fact.scope != scope ~ !terms.auto_recall(now) ~ fact.updated > now ~ to_markdown(&fact, terms).as_bytes() != bytes",scope28,"explicit normal nonexpired record"),
    (16,facts28,"auto_recall_facts","self.scope != expected ~ open_dir_nofollow(&self.root) ~ open_dir_at(root.as_fd(), facts) ~ harw_fsutil::open_beneath( ~ ensure_private_regular(&record) ~ same_file_at(dir.as_fd(), path, &record) ~ decode_auto_recall(expected, name, &bytes, now) ~ ContentDigest::of(&bytes) ~ same_file_at(current.as_fd(), facts, &dir)",input28,"confined single-read fact and store identity"),
    (17,facts28,"rank_recall","Self::rank_by_keywords(facts, keywords, limit, |(fact, _)| fact)",(facts28,"rank_recall_keeps_selected_revisions_and_never_rereads_or_writes_usage",'assert_eq!(FactStore::rank_recall(selected, &["NEEDLE"], 1), vec![winner])'),"ranking does not reopen records"),
    (18,assembly,"preferences_and_pitfalls","store.auto_recall_facts(expected) ~ guiding_facts(&facts) ~ projection.sources.push(*digest) ~ snapshots.push((label, facts)) ~ FactStore::rank_recall(facts, &terms, remaining) ~ projection.sources.push(digest)",receipt28,"same snapshot for preference and keyword recall"),
    (19,assembly,"revision","if self.read_failed ~ return ContextSourceRevision::Unavailable ~ for source in &self.sources ~ bytes.extend_from_slice(source.as_bytes()) ~ for fragment in &self.fragments ~ ContextSourceRevision::Current(ContentDigest::of(&bytes))",receipt28,"same visible text cannot replace a revision"),
    (20,assembly,"project","crate::project_memory::recheck(context).is_err() ~ self.preferences_and_pitfalls( ~ self.known_files( ~ if projection.read_failed ~ crate::project_memory::recheck(home).is_err() ~ return MemoryProjection { read_failed: true",(assembly,"failed_memory_read_never_yields_a_reusable_revision","assert!(partial.fragments.is_empty())"),"no unversioned partial dispatch"),
    (21,"harw-runtime/src/project_memory.rs","auto_recall","recheck(&self.context)? ~ self.store.auto_recall_facts(FactScope::Global) ~ allows_fact_origin(&self.context.memory, &self.store.origin_of(fact, |_| false)) ~ recheck(&self.context)?",shared28,"shared origin checked before ranking"),
    (22,assembly,"shared_facts_lines","shared.auto_recall() ~ guiding_facts(&facts) ~ MAX_FOREIGN_TOKENS ~ MAX_FOREIGN_HITS ~ !foreign.take(&line) ~ !budget.take(&line) ~ projection.sources.push(digest)",shared28,"foreign hits share one scoped budget"),
    (23,index28,"read_bound_index","self.check_anchor()? ~ harw_fsutil::open_beneath( ~ harw_fsutil::ensure_private_regular(&file)? ~ file.metadata()?.nlink() != 1 ~ same_file_at(self.anchor.as_fd(), name, &file) ~ self.check_anchor()?",file28,"no redirected index reads"),
    (24,assembly,"known_files","index.search(keywords, MEMORY_FILES_MAX_DELIVERED) ~ is_secret_path(&entry.path) ~ path_pin(&entry.path).is_none() ~ entry.symbols.iter().take(8) ~ serde_json::to_vec(entry) ~ projection.sources.push(ContentDigest::of(&bytes))",file28,"historical file record with bounded symbols"),
    (25,short28,"render_above_salience","entry.salience >= min_salience ~ max_tokens.saturating_mul(4) ~ entry.content.len().saturating_add(role.len() + 4) ~ if bytes > max_bytes - out.len() ~ out.push_str(&entry.content)",size28,"include separators before admission"),
    (26,selector28,"select_for_turn","render_turn_context_with_stm( ~ stm.render_above_salience(max_tokens, request.min_stm_salience)",size28,"single salience-filtered selection"),
    (27,turn28,"valid_recall_turn","turn.purpose == PersonalTurnPurpose::Converse ~ turn.expected_head.live == 0 ~ turn.binding.instance.validate().is_ok() ~ route.trim() == route ~ !route.chars().any(char::is_control)",consent28,"conversation only and canonical processor route"),
    (28,turn28,"prepare","self.prepare_current(&input)? ~ original_expiry = prepared.commit_expires_at ~ check() && self.prepare_current(&send_input) ~ current.fragment.digest == digest ~ current.commit_expires_at == original_expiry",consent28,"no extension through replacement approval"),
    (29,turn28,"for_turn","!valid_recall_turn(turn, processor_route) ~ jiff::Timestamp::now() >= self.commit_expires_at ~ self.expected_head != turn.expected_head ~ jiff::Timestamp::now() < expires_at && original() ~ gate(&mut || ~ jiff::Timestamp::now() >= expires_at ~ append()",consent28,"preserve original grant on dispatch and commit"),
    (30,personal28+".rs","compose_inner","recall.for_turn(&check, processor) ~ let before = Arc::clone(&recall_check) ~ !tokio::task::spawn_blocking(move || before()) ~ return Err(recall_unavailable()) ~ control.with_personal_recall(fragment)?",consent28,"recheck before prompt admission"),
    (31,fed28,"prepare_selected","!valid_recall_turn(&turn, &self.processor_route) ~ .resolve(&turn, &self.processor_route) ~ now >= disclosure.expires_at ~ disclosure.evidence.iter().any(|hit| hit.updated > now) ~ hosted_projection( ~ !check()",federated28,"future evidence or expired authority refused"),
    (32,mount28,"observe_native_revalidation","before.revision != observed ~ verify(&before) ~ after.revision != observed ~ if revision != observed ~ evidence == observed || evidence.as_bytes() == &[0; 32] ~ owner: self.source.owner.to_owned() ~ selector: name.to_owned()",review28,"revalidate same revision and independent proof"),
    (33,mount28,"review_native_observation","self.observe_native_revalidation( ~ observation.verdict() != NativeEvidenceVerdict::Corroborated ~ return Err(NativeReviewRefusal::Contradicted) ~ Ok(NativeReviewCandidate { observation })",review28,"preserve source in positive proposal"),
    (34,"harw-native-model-bridge/src/lib.rs","review_mounted",".read_native_metadata(name, node, ~ let revision = observation.revision ~ dispatch(observation)? ~ if proposed == revision ~ .review_native_observation(",review28,"existing library consumer only, link owner absent"),
    (35,assembly,"build","config.harness.memory.enabled ~ MemoryFactsContextProvider::new( ~ .with_limits( ~ config.harness.memory.global_enabled ~ .with_shared_facts(shared_facts) ~ .with_home_context(Arc::clone(&home_context))",shared28,"root projection uses resolved memory context and policy"),
    (36,assembly,"read_context","let projection = self.project_request(request) ~ let revision = projection.revision() ~ self.record_delivery(request.input.session_id.as_str(), projection.delivered) ~ ContextRead::from_v1(projection.fragments, revision)",receipt28,"emit same projected revision"),
    (37,"harw-core/src/turn_loop/retrieval.rs","read_current","ContextSourceRevision::Current(revision) ~ None => source.read_context(request).await ~ if revision != expected ~ !matches_projection(&fragments, outputs) ~ source.context_revision(request) != expected ~ session.context_cache.invalidate(&weak)",receipt28,"discard a changed revision before model delivery"),
    (38,pal28,"recall_with","max_hops > MAX_RECALL_HOPS ~ bounded(args.limit, DEFAULT_LIMIT, MAX_RECALL_LIMIT ~ agent_view(store) ~ find_nodes(view, &args.query, max_hops, limit) ~ match find(&view) ~ attach_foreign(call, limit, ~ ToolOutput::json(output)",cap28,"bounded real recall tool uses navigation"),
    (39,pal28,"search_with","bounded(args.limit, DEFAULT_LIMIT, MAX_SEARCH_LIMIT ~ agent_view(store) ~ find_snippets(view, &args.query, limit) ~ match find(&view) ~ attach_foreign(call, limit, ~ ToolOutput::json(output)",title28,"real search tool uses navigation"),
]:
    testsrc,test,assertion = proof
    rule(f"RECALL-{i:02}",path,fn,anchors,test,why,assertion,testsrc)

# P29 checks typed native worker calls, not the existence of a product loader.
unit29 = "harw-native-model-bridge/src/os_lifecycle/mod.rs"
ut29 = "harw-native-model-bridge/src/os_lifecycle/tests.rs"
ledger29 = "harw-context-ledger/src/lib.rs"
bridge29 = "harw-native-model-bridge/src/lib.rs"
session29 = "harw-native-model-bridge/src/session_context/mod.rs"
features29 = "harw-native-model-bridge/src/session_context/memory_features.rs"
featuretests29 = "harw-native-model-bridge/src/session_context/memory_features/tests.rs"
origin29 = "harw-core/src/turn_loop/work_turn.rs"
identity29 = ut29,"isolated_review_rejects_foreign_instance_attempt_scope_and_package_before_read","assert_eq!(check(id, &stale, f.scope, pin), Err(Error::StaleClaim))"
proof29 = ut29,"isolated_fact_review_discards_proof_if_lease_is_lost_during_verification","assert_eq!(run(true), Err(BridgeError::Host(Error::StaleClaim)))"
stale29 = ut29,"isolated_session_review_denies_revocation_and_same_counts_from_another_revision","assert_eq!(result, Err(ContextRefusal::Stale))"
replay29 = featuretests29,"unchanged_grant_and_counts_do_not_validate_an_evicted_context","assert_eq!(exercise(Scenario::ReplayedCounts), (Err(ContextRefusal::Stale), 1))"
for i,path,fn,anchors,proof,why in [
    (1,ledger29,"observed_turn_snapshot","let state = self.state.try_lock().ok()? ~ state.recent.iter().find( ~ s == session && t == turn ~ Some((row.2, std::num::NonZeroU64::new(row.3)?))",(ledger29,"turn_revision_cannot_repeat_after_eviction_or_count_replay","assert_ne!(replay, initial)"),"counts and sequence from one live ledger row"),
    (2,"harw-core/src/session.rs","native_context_snapshot","self.state != SessionState::Running ~ self.id != handle.session_id ~ self.current_turn.as_ref() != Some(&handle.turn_id) ~ .observed_turn_snapshot(self.id.as_str(), handle.turn_id.as_str())",("harw-core/src/session.rs","native_context_activity_requires_the_running_own_turn","assert_eq!(session.native_context_snapshot(&other), None)"),"only own current active turn"),
    (3,origin29,"capture","control.work_turn.as_ref()? ~ !control.work_live() ~ let (_, revision) = session.native_context_snapshot(handle)? ~ ledger: Arc::downgrade(ledger) ~ revision,", (origin29,"approved_enqueue_is_turn_local_and_revoked_by_stop_or_new_evidence","assert!(!captured.take_advice())"),"capture approval against same ledger sequence"),
    (4,unit29,"admitted_review","id != &self.id ~ scope != binding.scope_pin ~ claim.scope != binding.scope ~ claim.job.id != binding.work ~ claim.job.kind != binding.kind ~ claim.job.state != JobState::Running ~ claim.job.attempts.checked_add(1) != Some(binding.attempt) ~ claim.token.work_id != binding.work ~ claim.token.epoch != binding.epoch ~ !claim.lease.matches_token(&claim.token) ~ claim.token.endpoint_commitment() != binding.proof ~ self.current()? ~ binding.package != package ~ self.model.ready_package(scope).map_err(Error::Model)? != package",identity29,"live claim, instance, scope, package and ready lifecycle agree"),
    (5,unit29,"review_fact","self.admitted_review(id, claim, scope, package) ~ check()? ~ crate::review_mounted(mount, name, node, current_access, verify, ~ self.infer(id, metadata) ~ check()? ~ result",proof29,"isolated attempt survives independent revalidation"),
    (6,bridge29,"review","review_mounted( ~ self.mount, name, self.node, current_access, verify, ~ self.model.infer(self.scope, observation)",review28,"local review shares the exact capture and evidence path"),
    (7,unit29,"review_session","self.admitted_review(id, claim, admission.scope(), package) ~ check()? ~ review_activity(session, handle, admission, current, ~ self.infer(id, activity) ~ check()? ~ result",stale29,"typed session inference within checked instance"),
    (8,session29,"review_activity","!binding.matches(session, handle) || !current(binding) ~ session.native_context_snapshot(handle) ~ return Ok(None) ~ dispatch(row.0)? ~ !binding.matches(session, handle) || !current(binding) ~ session.native_context_snapshot(handle) != Some(row) ~ Err(ContextRefusal::Stale) ~ Ok(Some(advice))",stale29,"engine sees counts only and replay invalidates output"),
    (9,session29,"infer_context_advice","review_activity(session, handle, binding, current, ~ model.infer(binding.scope, activity)",("harw-native-model-bridge/src/session_context/tests.rs","actual_session_and_ledger_feed_native_model_only_for_current_matching_admission","assert_eq!(calls.load(Ordering::SeqCst), 3)"),"in-process adapter shares the checked turn read"),
    (10,features29,"snapshot","source != self.source ~ !self.admission.matches( ~ grant.revisions != self.expected ~ grant.activity.is_some() != grant.revisions.context.is_some() ~ .read_native_metadata( ~ fact.revision != self.expected.fact ~ layout.uses_context() && self.expected.context.is_some() ~ self.session.native_context_snapshot(self.handle) ~ admit(self.source, self.name)? ~ Some(row.0) != authorized_activity ~ self.session.native_context_snapshot(self.handle) != Some(row) ~ Some(row)",replay29,"joint grant and mounted fact plus independent current ledger observation"),
    (11,features29,"infer","selection.admission.scope() != self.scope ~ selection.snapshot(&self.layout, &mut current)? ~ FeatureRow::project(self.layout, &before.fact, before.activity.map(|row| row.0)) ~ .infer(self.scope, row) ~ selection.snapshot(&self.layout, &mut current)? != before",replay29,"sequence stays off model and late abstention can go stale"),
    (12,features29,"start","NativeModel::default() ~ model.start(pin, &layout.interface(), weights, scope, load)?",(featuretests29,"role_version_and_slot_order_are_bound_before_load","assert!(matches!(result, Err(ModelError::PackageMismatch)))"),"only the independent existing sparse layout, no reinterpretation as raw counts"),
    (13,features29,"project","layout.slots.map( ~ Signal::Unknown => Value::Missing ~ Signal::OfferedRecords => activity ~ .unwrap_or(Value::Missing) ~ Signal::OmittedRecords => activity ~ .unwrap_or(Value::Missing) ~ Signal::UsedRecords => activity ~ .unwrap_or(Value::Missing) ~ values.iter().any(|v| *v != Value::Missing)",(featuretests29,"count_zero_requires_a_current_observation","assert_eq!(exercise(Scenario::AllMissing), (Ok(None), 0))"),"unknown activity is never counted as zero"),
    (14,unit29,"infer","id != &self.id ~ self.current()? ~ self.model.infer(self.binding.scope_pin, request) ~ self.current()? ~ result.map_err(Error::Model)",proof29,"do not bypass existing supervised invocation"),
]:
    testsrc,test,assertion = proof
    rule(f"CAPTURE-{i:02}",path,fn,anchors,test,why,assertion,testsrc)

# P30: separate structured review ABI. A source-level link or a successful
# directory preflight is never evidence that a factory has been deployed.
layout30 = "harw-agent-compiler/src/model_pack/relations.rs"
manifest30 = "harw-agent-compiler/src/model_pack/relation_pack.rs"
capture30 = "harw-cli/src/native_work_claim/turn/hosted/relations.rs"
decl30 = layout30,"reviewed_layout_binds_every_named_field_and_preserves_known_empty","assert_eq!(layout.compile(pin), Err(LinkError::Interface))"
wrong30 = layout30,"fresh_pin_cannot_repair_wrong_order_source_shape_or_all_forbidden","assert_eq!(candidate.compile(candidate.digest()?), Err(LinkError::Contract))"
mask30 = layout30,"unknown_and_conflicting_are_payload_free_and_only_optional","assert_eq!(field.accepts(mask, 0), requirement == Requirement::Optional)"
pack30 = tests25,"separate_relation_release_checks_owner_layout_constructor_and_payload","assert_eq!(assemble_relations(changed, &bytes, &manifest, wire).err(), Some(error))"
operator30 = tests25,inspect25,'assert_eq!(report["factory_verified"], false)'
mount30 = pal28,"native_projection_requires_exact_own_project_and_active_store","assert_eq!(wrong.native_project_links(&project, &id, &revision), Err(RelationReadError::Denied))"
edges30 = nodes28,"reviewed_links_pin_visible_source_and_each_distinct_endpoint","assert_ne!(prior, changed)"
filter30 = nodes28,"filtered_links_are_neither_known_empty_nor_partial","assert_eq!(reviewed_direct_links(&store, &project, &id, &revision), Err(RelationReadError::Unknown))"
project30 = capture30,"ordered_projection_keeps_zero_empty_unknown_and_forbidden_distinct","assert_eq!(required.err(), Some(CaptureError::Missing(FieldName::PalaceLinks, mask)))"
live30 = capture30,"same_source_with_new_target_revision_or_grant_cannot_replay","assert_eq!(stale.err(), Some(CaptureError::Stale))"
for i,path,fn,anchors,proof,why in [
    (1,layout30,"decode","serde_json::from_slice(bytes) ~ let wire: serde_json::Value ~ serde_json::to_value(&layout) ~ != wire ~ Err(LinkError::Contract)",(layout30,"strict_decode_rejects_unnamed_missing_duplicate_null_and_foreign_fields","assert_eq!(RelationLayout::decode(malformed.as_bytes()), Err(LinkError::Contract))"),"reject duplicate and non-named declarations"),
    (2,layout30,"valid","Requirement::Required => MaskPolicy::KnownOnly ~ Requirement::Optional => MaskPolicy::KnownUnknownConflicting ~ Requirement::Forbidden => MaskPolicy::AbsentOnly ~ self.masks != masks ~ Source::ReviewedProjectPalace ~ ValueType::DirectReference ~ min: 0, max: 1..=MAX_DIRECT_LINKS ~ Source::LiveTurnLedger ~ ValueType::U32 ~ Cardinality::Fixed { count: 1 }",wrong30,"source type and shape explicit"),
    (3,layout30,"compile","self.fields.as_slice() ~ .try_into() ~ fields.iter().all( ~ fields.iter().zip(ORDER) ~ field.name != name || !field.valid() ~ let digest = self.digest()? ~ reviewed != digest ~ Ok(CheckedLayout",decl30,"complete independently pinned layout"),
    (4,layout30,"accepts","!self.valid() ~ Requirement::Required | Requirement::Optional, Mask::Known ~ self.bounds() ~ (min..=max).contains(&count) ~ Requirement::Optional, Mask::Unknown | Mask::Conflicting ~ Requirement::Forbidden, Mask::Absent ~ count == 0 ~ _ => false",mask30,"unknown and conflict have no payload or required success"),
    (5,manifest30,"assemble_relations","decode(ir) ~ contract.digest()? != build.release ~ contract.owner != build.owner ~ contract.review == Requirement::Forbidden ~ RelationLayout::decode(declaration)?.compile(build.reviewed_layout)? ~ contract.layout != layout.digest() ~ decode(manifest) ~ contract.pack != pack.digest()? ~ pack.interface != ArtifactDigest::of(&relation_interface(layout.digest())) ~ pack.implementation != ArtifactDigest::of(build.implementation) ~ check_product_inputs( ~ Some(pack.weights) ~ Ok(CheckedRelations",pack30,"bind release owner provider layout implementation and exact immutable inputs"),
    (6,pack,"check_product_inputs",'product.kind != "model" ~ u64::from(product.major) != version.0.major ~ declared_target != target ~ match (declared_weights, weights) ~ !bytes.is_empty() ~ spec.storage == storage ~ spec.digest == ArtifactDigest::of(bytes) ~ _ => return Err(LinkError::Weights)',pack30,"shared exact target and payload checks"),
    (7,pack,"check_manifest","self.digest()? != expected ~ check_product_inputs( ~ &self.product, &self.version, &self.target, target, self.weights, weights",(tests25,"consumer_edges_are_total_and_pinned","assert_eq!"),"legacy V1 keeps manifest identity and same product checks"),
    (8,"harw-cli/src/agent_cmd.rs","run","AgentAction::CheckRelations ~ working_dir(g)?.join(directory) ~ harw_agent_compiler::backend::native::check_relation_product( ~ &root, &release, &layout, &target ~ Printer::new(g.output()).value(",("harw-cli/src/cli/tests.rs","check_relations_requires_independent_pins_and_has_no_build_mode","assert!(agent_action(&build).is_err())"),"explicit CLI preflight separate from build"),
    (9,native,"check_relation_product",'release_pin(release)? ~ release_pin(layout)? ~ std::fs::symlink_metadata(root) ~ product_file(root, NATIVE_ARTIFACT_FILE ~ Artifact::from_bytes(&bytes) ~ Bundle::from_artifact(&artifact) ~ Some("user-interface") ~ t.profile != TransportProfile::Offline ~ product_file(root, "model-ir.json" ~ product_file(root, "model-pack.json" ~ product_file(root, "layout.json" ~ product_file(root, "host.rs" ~ product_file(root, "weights.bin" ~ assemble_relations(RelationBuild ~ owner: artifact.digest() ~ "factory_verified": false, "built": false, "activated": false',operator30,"actual CLI consumer verifies files only"),
    (10,capture30,"link","assemble_relations(build, ir, manifest, layout)? ~ self.interface != relation_interface(checked.layout().digest()).as_slice() ~ ArtifactDigest::of(self.interface) != checked.pack().interface ~ self.implementation != checked.pack().implementation ~ Ok(LinkedRelations { checked, _factory: self })",pack30,"typed passive host entry with no factory invocation"),
    (11,nodes28,"reviewed_direct_links","general: false ~ OriginProjects::Only([project.clone()].into()) ~ unknown: false ~ !exact_palace_id(id) ~ !origins.allows(store.write_origin()) ~ KnowledgeIndex::readable_palace(store, &origins) ~ visible_navigation(&view) ~ revision(id)? != expected_revision ~ for target in declared ~ links.binary_search(target).is_err() ~ revision(target)? ~ links.len() > MAX_DIRECT_LINKS ~ revision(key)? ~ let first = read()? ~ first != read()? ~ Ok(first)",edges30,"same-origin complete stable adjacency only"),
    (12,nodes28,"reviewed_direct_links","view.get(key).ok_or(Unknown)? ~ !origins.allows(&raw.frontmatter.origin()) ~ raw.frontmatter.extra.contains_key(SUPERSEDED_BY_KEY) ~ visible.get(key).and_then(navigation_revision).ok_or(Conflicting) ~ target == id || !exact_palace_id(target) ~ revision(target)? ~ return Err(Conflicting)",filter30,"hidden or missing endpoints never become known empty"),
    (13,pal28,"native_project_links","self.memory.as_ref().ok_or(RelationReadError::Denied)? ~ memory.native_diary_filter(&self.store) ~ !filter.allows( ~ reviewed_direct_links(&self.store, project, node, revision) ~ memory.native_diary_filter(&self.store).ok().as_ref() != Some(&filter) ~ return Err(RelationReadError::Denied) ~ links",mount30,"current active own-project mount on both sides"),
    (14,capture30,"direct","selected.provider.native_project_links( ~ selected.project, selected.node, &selected.revision.to_string() ~ Err(Unknown) => return Ok(Observation::Unknown) ~ Err(Conflicting) => return Ok(Observation::Conflicting) ~ Err(Stale) => return Err(CaptureError::Stale) ~ Err(Denied) => return Err(CaptureError::Denied) ~ Err(Unavailable) => return Err(CaptureError::Unavailable) ~ Err(Overflow) => return Err(CaptureError::Bounds) ~ endpoint(scope, selected.project, selected.node, selected.revision) ~ endpoint(scope, selected.project, &id, revision)",filter30,"typed relation, no sensitive strings or partial success"),
    (15,capture30,"endpoint","scope.as_bytes() ~ project.as_str().as_bytes() ~ id.as_str().as_bytes() ~ let identity = ContentDigest::of(&bytes) ~ identity.as_bytes() ~ revision.as_bytes() ~ revision: ContentDigest::of(&version)",live30,"opaque identity and independent endpoint revision"),
    (16,capture30,"project","for field in layout.fields() ~ Requirement::Forbidden, .. } => Observation::Absent ~ FieldName::PalaceLinks, .. } => read_links()? ~ read_counts()? ~ FieldName::OfferedRecords => offered ~ FieldName::OmittedRecords => omitted ~ FieldName::UsedRecords => used ~ value.shape() ~ !field.accepts(mask, count) ~ CaptureError::Missing(field.name, mask) ~ fields.push((field.name, value))",project30,"skip forbidden reads and enforce mask plus cardinality before handoff"),
    (17,capture30,"capture_relations","reads_links != selection.is_some() ~ self.artifact() != Some(checked.owner()) ~ self.current().as_ref() != Some(expected) ~ check()? ~ authorize(expected, checked.release(), layout, selection) ~ check()? ~ let generation = grant()? ~ expected.admission.scope().as_bytes() ~ expected.turn_revision.as_bytes() ~ checked.release().as_bytes() ~ generation.get().to_be_bytes() ~ project(layout, provenance, ~ direct(selection.ok_or(CaptureError::Denied)?, scope) ~ self.session.native_context_snapshot(self.handle) ~ self.work.observation::<harw_ops::work_driver::ApprovedWork>() ~ revision != admitted ~ readback(generation, capture, grant)",live30,"admitted session plus independent purpose and release check"),
    (18,capture30,"readback","let row = capture()? ~ grant()? != generation || capture()? != row || grant()? != generation ~ return Err(CaptureError::Stale) ~ Ok(row)",live30,"revocation and changed endpoints invalidate projected result"),
]:
    testsrc,test,assertion = proof
    rule(f"RELATION-{i:02}",path,fn,anchors,test,why,assertion,testsrc)



bridge31 = "harw-plan-bridge/src/work_driver.rs"
chat31 = "harw-cli/src/chat_work_driver.rs"
wait31 = "harw-cli/src/chat_work_driver/wait_tests.rs"
budget31 = wait31,"exhausted_or_impossible_detached_wait_neither_dispatches_nor_claims_completion","assert!(!dispatched && !waited)"
stale31 = wait31,"detached_backoff_preserves_stop_and_never_adopts_an_operator_retry","assert!(current.revision > row.revision)"
claim31 = wait31,"detached_launch_rechecks_ready_at_claim_and_rejects_the_spent_snapshot","assert!(launch.check(&jobs, &cwd, &running).is_err())"
scope31 = bridge31,"verified_wave_still_requires_exact_scopes_revision_and_budget","assert!(matches!(only_step(&decision)?, WorkDriveStep::Escalate { .. }))"
batch31 = bridge31,"stale_conflicting_or_unknown_receipts_cannot_release_a_slot","assert!(matches!(only_step(&unsealed)?, WorkDriveStep::Escalate { .. }))"
next31 = bridge31,"current_wave_releases_only_a_disjoint_ready_slot_and_preserves_history","assert_eq!(scope.owned_paths, vec![\"docs/b.md\"])"
guard31 = driver,"test_admitted_plan_pin_survives_goal_rebinding_before_effects","assert!(matches!(end, RoundEnd::Finish(JobOutcome::Blocked { reason }) if reason.contains(\"Missing current wave observations\")))"
limit31 = driver,"plan_only_rate_limit_blocks_without_resetting_the_retry_window","assert_eq!(calls.len(), limited as usize)"
pace31 = driver,"test_pacing_poll_cap_blocks_without_dispatch","assert!(spawner.calls()?.is_empty())"
judge31 = driver,"judge_throttle_stops_without_a_verdict_or_a_success_claim","assert!(state.last_judge.is_none())"
live31 = ops22,"unbound_goal_cannot_adopt_an_ambient_or_unconfirmed_plan","assert!(!confirmed_work_plan(plans.as_ref(), &approved))"
status31 = ops22,"status_keeps_budget_refusal_distinct_from_wait_and_completion","assert_eq!(row.job.state, JobState::Ready)"
for i,path,fn,anchors,proof,why in [
    (1,driver,"drive_round","progress.is_none() && plan.is_some() ~ state.verification == VerificationState::Passed ~ result.outcome == WorkerOutcome::Done ~ memory.observed.as_ref() else ~ work != state.work_id.as_str() || admitted != input || *revision != goal.revision ~ input.tenant != goal.tenant ~ !ports.goals.sealed_wave(input, &goal, &state.work_id, receipts) ~ WorkDriver::decide_with_receipts(&decision_input, plan.as_ref(), receipts)",guard31,"a checkpoint alone cannot retire a completed wave"),
    (2,driver,"sealed_wave","self.checked_parent(input) ~ parent.jobs.get(work) ~ harw_plan::goal::verified_batch(goal) ~ batch.work == work.as_str() ~ row.lease_epoch == parent.token.epoch ~ batch.epoch == parent.token.epoch && batch.revision == goal.revision ~ batch.scope == harw_types::ContentDigest::of(&material) ~ batch.items == receipts ~ parent.jobs.hold_live_lease(&parent.token) ~ !*parent.control.cancellation().borrow() && lease.still_live().is_ok()",guard31,"only the verification owner's live lease and exact scoped batch qualify"),
    (3,bridge31,"decide_with_receipts","!current_observations(receipts) ~ !same_observation_tail(input.goal, receipts) ~ observed.evidence = receipts.to_vec() ~ evaluate_goal_with_evidence(&observed, None) ~ report.criteria_open != input.report.criteria_open ~ !schedule.completed_wave(input.workers) ~ schedule.dispatch.retain( ~ !scopes_overlap(candidate, &worker.scope) ~ workers: &remaining ~ Self::decide_inner(&successor, Some(&schedule)) ~ schedule.guard_steps(&successor, &mut result)",next31,"release only evidence-backed capacity for a new independent scope"),
    (4,bridge31,"completed_wave","ids.insert(worker.worker_id.as_str()) ~ exact_paths(scope) ~ Self::scope_matches(&self.history, scope) ~ Self::scope_identity(&self.history, scope) ~ claimed_criteria(worker) ~ !scopes_overlap(scope, &other.scope)",scope31,"reject duplicated or aliased assignments"),
    (5,bridge31,"same_observation_tail","harw_plan::goal::verified_batch(goal) ~ batch.revision != goal.revision ~ let tail = batch.items ~ tail == receipts",batch31,"deny detached proof even for equal coverage"),
    (6,driver,"drive_round","let successor = finished_wave ~ WorkDriveStep::Delegate ~ if successor && (goal.tenant.is_none() ~ (successor || decided.steps.iter() ~ ports.verifier.current_checks(&goal, bound).await ~ Ok(None) => successor ~ command_history_check(&decision_input, bound, &checks) ~ HistoricalCheck::Conflicting ~ HistoricalCheck::Unknown | HistoricalCheck::Violated ~ if inconsistent ~ execute_steps(",guard31,"consult the current attempt before delegating again"),
    (7,driver,"run_target_rounds","if cancelled() ~ ports.pacer.interrupted() ~ owner_pause(job_store, token, &state, memory).await ~ if end == RoundEnd::Repeat ~ busy >= MAX_BUSY_POLLS ~ state.paused_question = match ~ write_state_sidecar(&store, &write_token, &checkpoint) ~ RoundEnd::Finish(outcome) => return RoundsEnd::Finished(outcome)",(driver,"busy_verifier_parks_the_claim_with_no_new_wave_or_proposal","assert_eq!(fakes.spawner.calls()?.len(), 1)"),"park repeated verifier contention without another worker"),
    (8,driver,"execute_wave","memory.observed = None ~ wait_for_capacity(ports).await ~ break 'wave ~ ports.scope_guard.before_wave() ~ ports.workers.run(request.clone()) ~ ports.scope_guard.after_wave( ~ if stopped.is_some() || !violations.is_empty() ~ break 'wave",(driver,"test_a_write_into_a_different_blocks_owned_path_is_caught_across_blocks","assert_eq!(spawner.calls()?.len(), 1)"),"contain a scope breach before the second block"),
    (9,driver,"wait_for_capacity","ports.pacer.interrupted() ~ ports.pacing.pacing_wait() ~ if polls >= MAX_PACING_POLLS ~ return Some(needs_input( ~ ports.pacer.pause(wait).await ~ polls += 1",pace31,"poll exhaustion never unlocks dispatch"),
    (10,driver,"execute_wave","WorkerReply::RateLimited ~ retries = retries.saturating_add(1) ~ ports.pacer.pause(rate_limit_backoff(retry_after, retries)).await ~ if retries > MAX_RATE_LIMIT_RETRIES ~ WorkerOutcome::Blocked ~ stopped = Some(needs_input(reason)) ~ break ~ pending = limited ~ ports.pacer.interrupted().or(stopped)",limit31,"bounded in-claim retry with no round reset"),
    (11,driver,"run_judge","wait_for_capacity(ports).await ~ ports.judge.judge(&request).await ~ Err(JudgeError::RateLimited ~ state.last_judge = None ~ memory.judge_limits.saturating_add(1) ~ rate_limit_backoff(retry_after_secs, memory.judge_limits) ~ memory.judge_limits > MAX_RATE_LIMIT_RETRIES",judge31,"throttled judge cannot pass or cause an unbounded retry"),
    (12,driver,"rate_limit_backoff","RATE_LIMIT_BASE_BACKOFF_SECS.saturating_mul( ~ retry_after_secs.max(exponential.min(RATE_LIMIT_MAX_BACKOFF_SECS))",(driver,judge31[1],"assert!(fakes.pacer.pauses().iter().all(|wait| wait.as_secs() == 900))"),"do not shorten Retry-After"),
    (13,ops22,"start_budget_at","remaining_wall_at(record, now) ~ now < record.submitted_at || usage.wall.is_negative() || left.is_zero() ~ usage.tokens >= max ~ usage.tool_calls >= max ~ record.not_before > now ~ delay >= left",budget31,"exhausted budgets deny a new claim even before the provider opens"),
    (14,chat31,"drive_detached","waiting.take().is_some_and(|prior| prior != record) ~ require_launch_binding( ~ check_local_record(&record, cwd, route)? ~ require_start_budget(&record)? ~ jobs.work_driver_pause(&record) ~ launch.check(jobs, cwd, &record)? ~ waiting = Some(record)",stale31,"never adopt a stop followed by a fresh retry while waiting"),
    (15,chat31,"check","check_local_record(expected, cwd, route.as_deref())? ~ expected.job.state != JobState::Ready ~ expected.lease.is_some() ~ expected.cancellation.is_some() ~ expected.completion.is_some() ~ jobs.get(&self.work) ~ != *expected ~ require_start_budget(expected)?",claim31,"exact launch at claim publication"),
    (16,chat31,"run_admitted_claim","launch.check(&jobs, &cwd, &record)? ~ let provider: Arc<dyn ModelProvider> = match personal_route ~ crate::runtime_entry::configured_secret_resolver",budget31,"validate again before resolving the provider"),
    (17,"harw-cli/src/job_worker/profile.rs","may_serve","effective_job(stored) ~ !work_driver_job::is_work_driver_kind(&row.job.kind) ~ crate::chat_work_driver::require_start_budget(row).is_err() ~ !crate::chat_work_driver::serve_can_claim",budget31,"service respects effective job limits"),
    (18,driver,"execute_work_driver_claim","super::settle_claim_usage(&job_store, &mut claim).await ~ settled.job.usage = claim.job.usage.clone() ~ crate::chat_work_driver::require_start_budget(&settled) ~ return blocked_before_round(&reason) ~ PromptTokenLedger::persisted",budget31,"reclaim cannot reset settled usage"),
    (19,ops22,"driver_lifecycle","job.state == JobState::Ready ~ start_budget_at(record, now).err() ~ start_blocked.is_none() && record.not_before > now ~ !ready || !proposal || start_blocked.is_some()",status31,"display a blocked launch separately from a wait without mutating the job"),
    (20,ops22,"work_driver_enqueue","args.plan_id.as_deref().map(crate::plan::parse_plan_id).transpose()? ~ plan_id.is_none() && goal.acceptance_criteria.is_empty() ~ return Err(OpError::InvalidArguments ~ goal.plan_id.is_some() != goal.plan_revision.is_some() ~ requires_collection_plan(&goal) ~ active_run_for_goal(",(ops22,"empty_goal_requires_planning_before_a_direct_start","assert!(fx.jobs.list(&JobListQuery::default()).map_err(ctx(\"jobs\"))?.jobs.is_empty())"),"decline an empty goal without manufacturing a plan"),
    (21,ops22,"confirmed_work_plan","AdmittedPlanBaseline::capture(plan) ~ plans.apply_snapshot_checked( ~ Vec::new() ~ plan.revision ~ meta.archived ~ meta.approval != harw_plan::PlanApproval::Confirmed ~ AdmittedPlanBaseline::capture(current) ~ checked.revision == plan.revision && checked.events.is_empty()",live31,"require current confirmed catalog metadata even on unchanged revision"),
    (22,driver,"plan","ScopedPlanStore::new(services.plan(), self.tenant.clone()) ~ harw_plan::PlanStore::current(&scoped) ~ plan.id.as_str() != id ~ !harw_ops::work_driver::confirmed_work_plan(&scoped, &plan)",live31,"revalidate under the store owner on each bound worker read"),
    (23,ops22,"work_driver_enqueue","plan.tenant != goal.tenant ~ goal.plan_id.is_none() && plan.goal_id.is_none() ~ current.revision != goal.revision ~ current.plan_revision != goal.plan_revision ~ !confirmed_work_plan(&plans, &live)",live31,"refuse ambient, changed or unconfirmed bindings"),
    (24,ops22,"requires_collection_plan","goal.acceptance_criteria.iter() ~ goal.invariants.iter() ~ matches!(step, VerificationStep::CollectSources",(ops22,"planless_collection_never_starts_or_creates_its_own_plan","assert!(plans.list_plans().map_err(ctx(\"plans\"))?.is_empty())"),"no collection proof from a workspace worker or self-created plan"),
]:
    testsrc,test,assertion = proof
    rule(f"PROGRESS-{i:02}",path,fn,anchors,test,why,assertion,testsrc)


# Keep literals opaque. Comments, diagnostic strings and test doubles must not
# satisfy production anchors. Lexical subset only, deliberately no Rust tooling.
LEX = re.compile(r"""//[^\n]*|/\*|(?:b|c)?r(?P<hash>\#*)"(?s:.*?)"(?P=hash)|(?:b|c)?"(?:\\.|[^"\\])*"|b?'(?:\\.|[^'\\\n])'|[A-Za-z_]\w*|\d+|[^\s]""", re.DOTALL)
class Invalid(ValueError):
    pass

def tokens(source):
    result, end = [], 0
    while (hit := LEX.search(source, end)) is not None:
        end = hit.end()
        token = hit.group()
        if token.startswith("//"):
            continue
        if token == "/*":
            level = 1
            for block in re.finditer(r"/\*|\*/", source[hit.end():]):
                level += 1 if block.group() == "/*" else -1
                if not level:
                    end = hit.end() + block.end()
                    break
            if level:
                raise Invalid("unclosed comment")
            continue
        result.append(token)
    return tuple(result)

@lru_cache(None)
def bodies(path):
    if path.endswith(".py"):
        # Only parse the two APK contract files. No import or execution.
        source = (ROOT / path).read_text()
        result = {}
        for node in ast.walk(ast.parse(source)):
            if isinstance(node, ast.FunctionDef):
                body = " ".join(ast.get_source_segment(source, stmt) for stmt in node.body)
                result.setdefault(node.name, []).append((node.name.startswith("test_"), tokens(body)))
        return result
    t = tokens((ROOT / path).read_text(encoding="utf-8"))
    stack, paired, result = [], {}, {}
    for i, v in enumerate(t):
        if v == "{":
            stack.append(i)
        elif v == "}":
            if not stack:
                raise Invalid(f"{path}: unmatched brace")
            paired[stack.pop()] = i
    if stack:
        raise Invalid(f"{path}: incomplete body")
    test_modules = []
    for start, close in paired.items():
        prefix = "".join(t[max(0, start-18):start])
        if re.search(r"#\[cfg\(test\)\](?:pub)?mod\w+$", prefix):
            test_modules.append((start, close))
    for i, v in enumerate(t[:-1]):
        if v != ("fun" if path.endswith(".kt") else "fn"):
            continue
        start = i+2
        # A semicolon within [T; N] is part of the type, not a
        # bodyless method declaration. Keep the latter excluded.
        brackets = 0
        while start < len(t):
            if t[start] in (";", "{") and brackets == 0:
                break
            if t[start] in ("[", "("):
                brackets += 1
            elif t[start] in ("]", ")"):
                brackets -= 1
                if brackets < 0:
                    break
            start += 1
        if start not in paired:
            continue
        attrs = "".join(t[max(0, i-15):i])
        is_test = bool(re.search(r"#\[(?:tokio::)?test\](?:#\[cfg\([^\]]+\)\])?(?:async)?$", attrs))
        if not is_test and ("#[cfg(test)]" in attrs or any(a < i < b for a, b in test_modules)):
            continue
        if path == driver and t[i+1] == "verify" and "ExecutorVerifier" not in t[max(0,i-24):i]:
            continue
        result.setdefault(t[i+1], []).append((is_test, t[start+1:paired[start]]))
    return result

def locate(t, needle, start=0):
    for i in range(start, len(t)-len(needle)+1):
        if t[i] == needle[0] and t[i:i+len(needle)] == needle:
            return i
    raise Invalid("missing or reordered: " + "".join(needle))

def reject_dead_witness(t, positions):
    # Deliberately small lexical subset. Follow block nesting so a return
    # inside one arm cannot invalidate an unrelated later arm. Reject direct
    # statements after an unconditional return and literal dead branches.
    starts = {start for start, _ in positions}
    blocks = [False]
    stops = set()
    for i, token in enumerate(t):
        if i in stops:
            blocks[-1] = True
        if i in starts and blocks[-1]:
            raise Invalid("obligation is only present in a dead block")
        if token == "{":
            prefix = t[max(0, i-12):i]
            dead = (prefix[-2:] == ("if", "false")
                    or prefix[-4:] == ("if", "(", "false", ")")
                    or prefix[-7:] == ("#", "[", "cfg", "(", "test", ")", "]")
                    or prefix[-4:-3] == ("fn",) and prefix[-2:] == ("(", ")"))
            blocks.append(blocks[-1] or dead)
        elif token == "}" and len(blocks) > 1:
            blocks.pop()
        elif token == "return" and (not i or t[i-1] in (";", "{", "}")):
            # A guard may itself be part of the return expression.
            j = i + 1
            depth = 0
            while j < len(t):
                if t[j] in ("(", "[", "{"):
                    depth += 1
                elif t[j] in (")", "]", "}"):
                    if not depth:
                        break
                    depth -= 1
                elif not depth and t[j] == ";":
                    stops.add(j + 1)
                    break
                j += 1

def sequence(t, anchors):
    cursor, positions = 0, []
    for pattern in anchors:
        witness = tokens(pattern)
        begin = locate(t, witness, cursor)
        cursor = begin + len(witness)
        positions.append((begin, cursor))
    reject_dead_witness(t, positions)
    return positions

def body(path, name, test, anchors):
    variants = bodies(path).get(name, [])
    found, reason = [], "missing definition or test attribute"
    for is_test, t in variants:
        if is_test != test:
            continue
        try:
            positions = sequence(t, anchors)
        except Invalid as error:
            reason = str(error)
            continue
        found.append((t, positions))
    if len(found) != 1:
        raise Invalid(f"{path}:{name} ({len(found)} matches): {reason}")
    return found[0]

def inspect_rule(row, mutations):
    t, positions = body(row["source"], row["caller"], False, row["guard"])
    test, observations = body(row["test_source"], row["test"], True, [row["observation"]])
    if not any(x in test for x in ("assert", "assert_eq", "assert_ne", "assert_matches", "refused", "assertRaises", "assertEqual")):
        raise Invalid("test has no assertion")
    if not mutations:
        return 0
    rejected = 0
    for altered in (("return", ";") + t, ("if", "false", "{") + t + ("}",),
                    ("fn", "decoy", "(", ")", "{") + t + ("}",)):
        try:
            sequence(altered, row["guard"])
        except Invalid:
            rejected += 1
        else:
            raise Invalid("unreachable guard mutation survived")
    for start, end in positions:
        # Keep the named helper in its original file. Only sever the use
        # inside the caller. Also leave a misleading comment and string.
        # Sever every identical use within this body so another identical
        # branch cannot serve as a false witness for the missing call.
        altered = t
        needle = t[start:end]
        while True:
            try:
                at = locate(altered, needle)
            except Invalid:
                break
            altered = altered[:at] + tokens('/* ' + ' '.join(needle) + ' */ "guard"') + altered[at+len(needle):]
        try:
            sequence(altered, row["guard"])
        except Invalid:
            rejected += 1
        else:
            raise Invalid("detached guard mutation survived: " + "".join(t[start:end]))
    # Destroy the test observation, retaining the test name and unrelated assertions.
    start, end = observations[0]
    needle = test[start:end]
    while True:
        try:
            at = locate(test, needle)
        except Invalid:
            break
        test = test[:at] + ("unrelated",) + test[at+len(needle):]
    try:
        sequence(test, [row["observation"]])
    except Invalid:
        rejected += 1
    else:
        raise Invalid("detached test mutation survived")
    return rejected

def git(*args):
    return subprocess.check_output(["git", *args], cwd=ROOT, text=True).strip()

def model_table(t):
    # Evaluate this restricted Rust match as data. Reject extra statements,
    # guards and syntax outside the supported grammar. First matching arm wins.
    match = re.fullmatch(r"match\(self,demanded,state\)\{(.*)\}", "".join(t))
    if not match:
        raise Invalid("unexpected model match shape")
    arm = re.compile(r"\(((?:Self::\w+\|)*Self::\w+),(false|true|_),Availability::(\w+)\)=>Ok\((false|true)\),")
    rest, arms = match[1], []
    while (item := arm.match(rest)):
        arms.append((item[1].replace("Self::", "").split("|"), item[2], item[3], item[4]))
        rest = rest[item.end():]
    if rest != "_=>Err(state),":
        raise Invalid("availability default is not closed")
    states = ("Available", "NotInstalled", "Disabled", "Unavailable", "Unknown")
    rows = []
    for req, demand, state in product(("Required", "Forbidden", "Optional"), (False, True), states):
        outcome = next((value for roles, flag, availability, value in arms
                       if req in roles and flag in ("_", str(demand).lower()) and state == availability), "reject")
        # Independent three-way specification: use, skip, refuse.
        expected = "reject"
        if state == "Available" and req != "Forbidden":
            expected = "true"
        if state == "NotInstalled" and not demand and req != "Required":
            expected = "false"
        if outcome != expected:
            raise Invalid(f"wrong demand semantics {req}/{demand}/{state}")
        rows.append([req, demand, state, expected])
    return rows

def graph_oracle(edges):
    # Independent reference, no Rust invocation. TopologicalSorter accepts
    # dangling parents by default, so membership must be checked separately.
    if "r" not in edges or any(k not in edges or k == "r" for out in edges.values() for k in out):
        return False
    if any(len(set(out)) != len(out) for out in edges.values()):
        return False
    try:
        tuple(TopologicalSorter(edges).static_order())
    except CycleError:
        return False
    reachable = {"r"}
    while True:
        more = reachable.union(*(edges[k] for k in reachable))
        if more == reachable:
            return more == edges.keys()
        reachable = more

def reference_cases(mutations):
    t, _ = body(pack, "resolve", False, RULES["MODEL-02"]["guard"])
    rows = model_table(t)
    graph_cases = [
        ({"r": []}, True),
        ({"r": ["a", "b"], "a": ["c"], "b": ["c"], "c": []}, True),
        ({"r": ["a"], "a": ["b"]}, False),
        ({"r": ["a", "a"], "a": []}, False),
        ({"r": [], "a": []}, False),
        ({"r": ["a"], "a": ["b"], "b": ["a"]}, False),
        ({"r": ["r"]}, False),
    ]
    for graph, expected in graph_cases:
        if graph_oracle(graph) != expected:
            raise Invalid("reference DAG case")
    rejected = 0
    if mutations:
        # Keep every named state and both valid arms. A preceding arm that
        # allows missing demanded providers would otherwise look correct.
        start = t.index("{") + 1
        for arm in ("(Self::Optional,true,Availability::NotInstalled)=>Ok(false),",
                    "(Self::Forbidden,_,Availability::Available)=>Ok(true),",
                    "(Self::Required,_,Availability::Unknown)=>Ok(true),"):
            try:
                model_table(t[:start]+tokens(arm)+t[start:])
            except Invalid:
                rejected += 1
            else:
                raise Invalid("shadowing arm mutation survived")
    return rows, len(graph_cases), rejected

@lru_cache(None)
def fingerprint(path):
    return hashlib.sha256((ROOT / path).read_bytes()).hexdigest()

def record(key, revision):
    row = RULES[key]
    _, guards = body(row["source"], row["caller"], False, row["guard"])
    _, observed = body(row["test_source"], row["test"], True, [row["observation"]])
    # A source adapter without a production issuer cannot be counted as
    # completed deployment. Keep the gap machine-readable for downstream review.
    missing = None
    if key.startswith("RESERVED-"):
        missing = "default service supplies neither supervised host, other namespaces have no execution owner"
    elif key.startswith(("SCOPED-", "HOSTED-")):
        missing = "authenticated declaration, current assigned child and hosted receipt producer"
    elif key.startswith(("OBSERVE-", "MEMJOB-", "CONTEXT-")):
        missing = "historical commands only, no general learning or criterion effect grant"
    elif key.startswith("PROGRESS-"):
        missing = "P31 local candidate, G open. Direct scoped continuation only. Plan creation requires a separate planning approval. No alternate provider mandate or runtime proof."
    elif key.startswith("RELATION-"):
        missing = "P30 local candidate, G open. Separate direct-context compiler preflight. No installed reviewed model, production typed factory, source-purpose issuer or activation."
    elif key.startswith("CAPTURE-"):
        missing = "P29 candidate only, G open. Requires independent approved interface, engine factory, package, live worker owner and authorized product caller. No relation slots."
    elif key.startswith("RECALL-"):
        missing = "P28 local candidate, G open. Navigation only, no property inheritance, reviewed analogue type, production native recall factory or training grant"
    elif key.startswith("EXPLORE-"):
        missing = "session-local untrusted navigation observations only, no learned ABI, signed effect, workspace snapshot or training grant"
    elif key.startswith("SURFACE-"):
        missing = "no registered Explorer model ABI or device evidence; dispatch-time guards and host attestation still required"
    elif key.startswith("ASSEMBLY-"):
        missing = "requires independent release, trusted host implementation, matching weights, lease and Steward authority for activation"
    elif key.startswith("NATIVEVIEW-"):
        missing = "no deployed WorkHost, weights, Tiny tensor mapping, supervised NativeUnit owner or peer attestation"
    elif key.startswith("CONTINUE-"):
        missing = "requires live in-process first claim host and authorized native release, no durable continuation"
    elif key.startswith("LOCALDREAM-"):
        missing = "isolated local command counts only, no grant for model memory or training"
    elif key.startswith("FRONT-"):
        missing = "mounted authenticated frontend resolver, scoped hosted review producer and independent peer channel"
    elif key.startswith("DERIVE-"):
        missing = "remote human authorization and durable revocation across restart"
    elif key.startswith("SUPERVISE-"):
        missing = "authenticated approval and process mandate, measured suspended Python backend and scoped publication"
    elif key.startswith("WITNESS-"):
        missing = "tenant-bound hosted once-only request producer and authoritative agent assignment"
    elif key.startswith(("CHILD-","READ-","ACK-")):
        missing = "external anti-rollback and independent effect witnesses beyond the admitted local read"
    elif key.startswith(("MOUNT-", "HOSTJOB-")):
        missing = "authenticated supervisor, process mandate or renderer peer host, default unmounted"
    elif key.startswith(("REVIEW-", "CHECKOUT-", "CONSENT-")):
        missing = "exclusive checkout supervisor and live host mounting on the matching original assignment"
    elif key.startswith(("RECEIPT-", "ADMIT-")):
        missing = "independent execution/effect signer and Goal witness outside exact artifact verification"
    elif key.startswith(("PLAN-", "ACTOR-05", "ACTOR-06", "ACTOR-07")):
        missing = "independent PlanMandate issuer and environment authorization"
    elif key.startswith("DISPATCH-"):
        missing = "checkout publication and authenticated assigned-child grant for generic legacy execution"
    return dict(id=key, revision=revision, **row,
                reachability="unverified", known_missing_owner=missing,
                source_sha256=fingerprint(row["source"]), test_sha256=fingerprint(row["test_source"]),
                guard_token_ranges=[list(pair) for pair in guards],
                observation_token_range=list(observed[0]), test_execution="not-run")

# These edges must exist independently of the current list of manifests.
# Resolve ordinary path dependencies, including optional providers. Do not
# infer activation from installation or claim a Cargo feature resolution.
DEMANDS = {
    "harw-cli": ["harw-plan-bridge", "harw-agent-compiler", "harw-native-model", "harw-native-model-bridge", "harw-runtime", "harw-tool-frontend", "harw-tool-python"],
    "harw-agent-compiler": ["harw-agent-artifact", "harw-agent-dsl"],
    "harw-agent-runner": ["harwness-sdk", "harw-agent-artifact", "harw-agent-dsl", "harw-runtime"],
    "harw-runtime": ["harw-ops", "harw-agent-dsl", "harw-tool-python"],
    "harw-tui": ["harw-plan-bridge", "harw-job-core"],
    "harwness-sdk": ["harw-runtime"],
    "harw-ops": ["harw-plan-bridge", "harw-agent-compiler"],
    "harw-plan-bridge": ["harw-plan", "harw-tool-fsread"],
    "harw-tool-python": ["harw-python-core", "harw-extension-api", "harw-protocol", "harw-job-runtime", "harw-job-store"],
    "harw-tool-frontend": ["harw-job-runtime", "harw-job-store", "harw-frontend-ir", "harw-tools", "harw-extension-api"],
    "harw-python-core": ["harw-macros"],
    "harw-mobile-ffi": ["harw-frontend-ir"],
}
ACTIVATION = {
    ("harw-cli", "harw-tool-python"): "reviewed-python-worker",
    ("harw-cli", "harw-tool-frontend"): "frontend-projection-worker",
    ("harw-tool-python", "harw-protocol"): "supervised-worker",
    ("harw-tool-python", "harw-job-runtime"): "supervised-worker",
    ("harw-tool-python", "harw-job-store"): "supervised-worker",
    ("harw-runtime", "harw-tool-python"): "tool-python-plan",
    ("harw-cli", "harw-native-model"): "native-work-advice",
    ("harw-cli", "harw-native-model-bridge"): "native-work-advice",
    ("harw-mobile-ffi", "harw-frontend-ir"): "app-provider-management",
}

def verify_edges(edges):
    for owner, providers in DEMANDS.items():
        for provider in providers:
            pair = owner, provider
            if pair not in edges or edges[pair] != ACTIVATION.get(pair):
                raise Invalid(f"missing or incorrect provider contract {pair}")

def assigned_graph(mutations):
    import copy
    folder = 'harw-registry-defaults/agents/'
    files = ("root-orchestrator", "assigned-read-supervisor", "assigned-reader",
             "family/assigned-read", "organization/default")
    names = [folder + name + '.toml' for name in files]
    graph = [tomllib.loads((ROOT / name).read_text()) for name in names]
    def require(data):
        root, lead, worker, family, org = data
        clan, = [c for c in org['clans'] if c['id'] == 'assigned-read']
        cell, = [c for c in org['cells'] if c['clan'] == clan['id']]
        roles = files[:3]
        agents = [root, lead, worker]
        if not (all(r['id'] == f"harwness.agent.{name}@1" and r["specialization"] == name
                    for r, name in zip(agents, roles))
                and [r["role"] for r in agents] == ["root-orchestrator","child-orchestrator","worker"]
                and [r["spawn"]["max_depth"] for r in agents] == [2,1,0]
                and roles[1] in root['delegation']['targets']
                and roles[1] in root['spawn']['child_orchestrators']
                and '*' not in root['spawn']['child_orchestrators']
                and 'fs.read' in root['delegation']['pass_on_tools']
                and lead['delegation'] == {'targets':[roles[2]],'pass_on_tools':['fs.read']}
                and set(lead['tools']['admitted']) == {'delegate_wave','agent.message','agent.result'}
                and worker['tools']['admitted'] == worker['selection']['requires'] == ['fs.read']
                and 'delegation' not in worker and not worker.get('work',{}).get('may_write_code',False)):
            raise Invalid("reader authority graph")
        if not (family['universe']['capabilities'] == ['fs.read']
                and family['workers']['allowed'] == [worker['id']]
                and family['orchestrators']['allowed'] == [lead['id']]
                and clan['leader']['id'] == lead['id'] and clan['family']['id'] == family['id']
                and cell['members_from_plan'] == clan['plan_scope'] == 'assigned-read-*'
                and cell['write_partition'] == 'none' and cell['id'] == 'assigned-read-wave'):
            raise Invalid("reader assignment graph")
    require(graph)
    checks = 0
    if mutations:
        for i,k,field,value in [(0,'spawn','child_orchestrators',['*']),
            (0,'delegation','pass_on_tools',[]),(1,'delegation','targets',['rust-implementer']),
            (1,'tools','admitted',['fs.read']),(2,'selection','requires',[]),
            (2,'tools','admitted',['fs.write']),(3,'workers','allowed',[])]:
            changed = copy.deepcopy(graph)
            changed[i][k][field] = value
            try:
                require(changed)
            except Invalid:
                checks += 1
            else:
                raise Invalid("reader mutation survived")
    return {name:fingerprint(name) for name in names}, checks

def component_graph(mutations=False):
    version = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]
    pending = [ROOT / x for x in ("harw-cli", "harw-agent-runner", "harw-tool-python", "harw-tool-frontend", "mobile/rust")]
    nodes, packages, edges, checks = {}, {}, {}, 0
    while pending:
        path = pending.pop()
        if path in nodes:
            continue
        rel = (path / "Cargo.toml").relative_to(ROOT).as_posix()
        doc = tomllib.loads((ROOT / rel).read_text())
        pkg = doc["package"]
        name = pkg["name"]
        if name in packages:
            raise Invalid(f"ambiguous local package {name}")
        ver = pkg["version"]
        if ver == {"workspace": True}:
            ver = version
        if not isinstance(ver, str) or not ver.strip():
            raise Invalid(f"unknown version {name}")
        packages[name] = dict(manifest=rel, sha256=fingerprint(rel), version=ver)
        nodes[path] = {}
        packages[name]["local_dependencies"] = []
        for alias, dep in doc.get("dependencies", {}).items():
            if not isinstance(dep, dict) or "path" not in dep:
                continue
            target = (path / dep["path"]).resolve()
            provider = dep.get("package", alias)
            if target in nodes[path]:
                raise Invalid(f"duplicate edge from {name} to {provider}")
            nodes[path][target] = provider
            pending.append(target)
            pair = name, provider
            gate = ACTIVATION.get(pair)
            if provider in DEMANDS.get(name, []):
                if dep.get("optional", False) != bool(gate):
                    raise Invalid(f"incorrect obligation {pair}")
                if gate and doc["features"][gate].count("dep:" + alias) != 1:
                    raise Invalid(f"missing or duplicate activation {pair}")
                if pair == ("harw-cli", "harw-tool-python"):
                    enabled = doc["features"][gate]
                    if enabled.count("harw-tool-python/supervised-worker") != 1 or gate in doc["features"]["default"]:
                        raise Invalid("typed Python worker must be explicit")
                if pair == ("harw-cli", "harw-native-model-bridge"):
                    if not {"work-state", "session-context"} <= set(dep.get("features", [])):
                        raise Invalid("unbound work bridge interfaces")
            packages[name]["local_dependencies"].append(dict(
                alias=alias, package=provider, optional=dep.get("optional", False),
                features=dep.get("features", []), default_features=dep.get("default-features", True),
            ))
            edges[pair] = gate
    for deps in nodes.values():
        for target, name in deps.items():
            if packages.get(name, {}).get("manifest") != (target / "Cargo.toml").relative_to(ROOT).as_posix():
                raise Invalid(f"wrong provider path or package {name}")
    try:
        tuple(TopologicalSorter(nodes).static_order())
    except CycleError as error:
        raise Invalid("cyclic ordinary path dependency") from error
    verify_edges(edges)
    # Local topology only. Inspect the real root lock without a resolver.
    workspace = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]
    runner = tomllib.loads((ROOT / "harw-agent-runner/Cargo.toml").read_text())["features"]
    sdk = tomllib.loads((ROOT / "harwness-sdk/Cargo.toml").read_text())["features"]
    if (runner.get("tool-python-plan") != ["harw-runtime/tool-python-plan", "harwness-sdk/tool-python-plan"]
            or sdk.get("tool-python-plan") != ["harw-runtime/tool-python-plan"]
            or any("tool-python-plan" in features["default"] for features in (runner, sdk))):
        raise Invalid("wrong runner planning feature")
    locked = tomllib.loads((ROOT / "Cargo.lock").read_text())["package"]
    for owner in ("harw-tool-python", "harw-tool-frontend", "harw-runtime", "harw-frontend-ir",
                  "harw-cli", "harw-plan-bridge", "harw-tui", "harw-agent-runner", "harwness-sdk"):
        if owner != "harw-frontend-ir" and workspace["members"].count(owner) != 1:
            raise Invalid(f"missing or duplicate workspace member {owner}")
        matches = [row for row in locked if row["name"] == owner]
        if len(matches) != 1 or matches[0]["version"] != packages[owner]["version"] or "source" in matches[0]:
            raise Invalid(f"unbound local package {owner}")
        deps = [dep.split()[0] for dep in matches[0].get("dependencies", [])]
        for dep in DEMANDS.get(owner, ()):
            if deps.count(dep) != 1:
                raise Invalid(f"wrong lock multiplicity {owner} -> {dep}")
    demanded = []
    for owner, providers in DEMANDS.items():
        for provider in providers:
            pair = owner, provider
            demanded.append([owner, provider, edges[pair]])
            if mutations:
                changed = edges.copy()
                del changed[pair]
                try:
                    verify_edges(changed)
                except Invalid:
                    checks += 1
                else:
                    raise Invalid(f"missing dependency mutation survived {pair}")
    binding, extra = assigned_graph(mutations)
    checks += extra
    return dict(assigned_read=binding, packages=packages, ordinary_edges=len(edges), obligations=demanded, root_manifest=fingerprint("Cargo.toml"), root_lock=fingerprint("Cargo.lock")), checks

def unique_object(pairs):
    unique = dict(pairs)
    if len(unique) != len(pairs):
        raise Invalid("duplicate JSON field")
    return unique

def verify_matrix(matrix):
    if set(matrix) != {"baseline", "schema", "revision", "requirements",
                       "model_demand_outcomes", "component_graph"}:
        raise Invalid("unexpected matrix shape")
    if matrix.get("baseline") != BASE or matrix.get("schema") != 1:
        raise Invalid("wrong baseline or schema")
    revision = matrix["revision"]
    if not re.fullmatch("[a-f0-9]{40}", revision) or git("rev-parse", revision+"^") != PREVIOUS or git("rev-parse", PREVIOUS+"~36") != BASE:
        raise Invalid("wrong candidate ancestry")
    if git("rev-parse", "HEAD") != revision and git("rev-parse", "HEAD^") != revision:
        raise Invalid("detached source revision")
    if git("diff", "--name-only", revision, "--", ".", ":(exclude)scripts/contracts/matrix.json",
           ":(exclude)docs/design/compiler-evidence-candidate.md"):
        raise Invalid("worktree source drift")
    other = git("ls-files", "--others", "--exclude-standard", "--", ".",
                ":(exclude)scripts/contracts/matrix.json", ":(exclude)docs/design/compiler-evidence-candidate.md")
    if other:
        raise Invalid("untracked source drift")
    rows = matrix["requirements"]
    if len(rows) != len(RULES) or {r["id"] for r in rows} != RULES.keys():
        raise Invalid("duplicate or missing requirement")
    for row in rows:
        key = row["id"]
        if row != record(key, revision):
            raise Invalid(f"{key}: changed obligation")
    return revision

def patch_contract(mutations):
    """Compare every flat request value to the expected source expression."""
    expected = {
        "scope": "row.scope", "session": "ctx.session_id()", "call": "owner.call",
        "actor": "owner.actor", "reviewer": "owner.reviewer",
        "actor_role": '"review_requester"', "invocation_role": '"staging_worker"',
        "job": "row.job.id", "publication_epoch": "epoch", "receipt": "self.receipt()",
        "effect": "self.effect()", "worker": "self.worker_definition()?",
        "worker_id": "self.worker_id()", "role": "self.role()", "invocation": "self.invocation()",
        "source_epoch": "self.source_epoch()", "source_task": "self.edition.state.manifest.task",
        "source_launch": "self.edition.state.manifest.launch",
        "scope_digest": "self.edition.state.manifest.review_scope",
        "grant_revision": "owner.grant_revision", "policy": "owner.policy",
        "staging": '"temporary sibling, preserve attributes, replace once"',
        "path": "file.path", "before": "file.preimage", "after": "file.digest",
        "replacement": "file.content",
    }
    fields = {json.dumps(k): tokens(v) for k, v in expected.items()}
    t, pos = body(checkout19, "review_request", False, ["arguments:serde_json::json!({"])
    start = pos[0][1]
    wire = t[start:t.index("}", start)]
    def verify(values):
        cursor, observed = 0, {}
        while cursor < len(values):
            key = values[cursor]
            if key in observed or key not in fields or values[cursor+1:cursor+2] != (":",):
                raise Invalid("unknown or duplicate hosted patch argument")
            stop = values.index(",", cursor+2)
            observed[key] = values[cursor+2:stop]
            cursor = stop+1
        if len(fields) != 26 or observed != fields:
            raise Invalid("changed hosted patch bindings")
    verify(wire)
    body(issuer20, "matches", False, [
        "a.as_object().is_some_and(|o| o.len() == 26)", 'a["job"] == wire.work_id.as_str()',
        'a["staging"] == "temporary sibling, preserve attributes, replace once"',
        'a["actor_role"] == "review_requester"', 'a["invocation_role"] == "staging_worker"',
        'a["grant_revision"].as_u64().is_some_and(|n| n > 0)',
        'a["publication_epoch"].as_u64().is_some_and(|n| n > source.saturating_add(1))',
        '["invocation","role","worker_id","session","call","job"].iter().all(',
        '["receipt","effect","before","after","worker","policy","scope_digest","source_launch","source_task"].iter().all(',
        'serde_json::from_value::<harw_types::ContentDigest>(a[*k].clone()).is_ok()',
        'before != after', 'ContentDigest::of(replacement.as_bytes()).to_string() == after',
    ])
    if not mutations:
        return 0
    for key in fields:
        i = wire.index(key)
        j = wire.index(",", i+2)
        for changed in (wire[:i] + wire[j+1:], wire + wire[i:j+1],
                        wire[:i+2] + ("unbound",) + wire[j:]):
            try:
                verify(changed)
            except Invalid:
                continue
            raise Invalid(f"surviving patch binding mutation {key}")
    return 3 * len(fields)

def check(mutations=False, draft=False):
    binding_count = patch_contract(mutations)
    revision = "uncommitted"
    # Pin the private protocol on both independently compiled sides.
    protocol = '"harwness.agent-child/v2"'
    for path, label in ((probe, "CHILD_PROTOCOL"),
                        ("harw-agent-runner/src/child_protocol.rs", "PROTOCOL_VERSION")):
        t = tokens((ROOT / path).read_text())
        sequence(t, [f"pub const {label}: &str = {protocol};"])
    capability = tokens((ROOT / "harw-agent-runner/src/capabilities.rs").read_text())
    sequence(capability, ["pub const CHILD_PROTOCOL: &str = crate::child_protocol::PROTOCOL_VERSION;",
                          "child_protocol: Some(CHILD_PROTOCOL)"])
    if not draft:
        matrix = json.loads(MATRIX.read_text(encoding="utf-8"), object_pairs_hook=unique_object)
        revision = verify_matrix(matrix)
    errors, count = [], binding_count
    for key, row in RULES.items():
        try:
            count += inspect_rule(row, mutations)
        except Invalid as error:
            errors.append(f"{key}: {error}")
    if errors:
        raise Invalid("\n".join(errors))
    variants, graph_count, extra = reference_cases(mutations)
    graph, graph_checks = component_graph(mutations)
    count += extra + graph_checks
    if not draft and graph != matrix.get("component_graph"):
        raise Invalid("unbound component graph")
    if not draft and variants != matrix.get("model_demand_outcomes"):
        raise Invalid("incomplete or wrong model demand table")
    if mutations and not draft:
        for field in ("guard", "caller", "test", "expected", "revision", "source_sha256", "observation_token_range", "test_execution", "known_missing_owner", "reachability"):
            changed = json.loads(MATRIX.read_text())
            changed["requirements"][0][field] = "unbound"
            try:
                verify_matrix(changed)
            except Invalid:
                count += 1
            else:
                raise Invalid(f"matrix mutation survived: {field}")
    print(f"static only | revision {revision} | {len(RULES)} scoped source/test contracts | {count} rejected mutations")
    print(f"{len(graph['packages'])} local packages | {graph['ordinary_edges']} ordinary path dependencies | {len(graph['obligations'])} required link checks")
    print(f"{len(variants)} lexical model demand cases | {graph_count} synthetic DAG cases")
    print("Rust build, execution, reachability and host enforcement not evaluated.")

if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--mutations", action="store_true")
    parser.add_argument("--draft", action="store_true", help="development only, skip revision verification")
    args = parser.parse_args()
    try:
        check(args.mutations, args.draft)
    except Invalid as exc:
        raise SystemExit(str(exc))
