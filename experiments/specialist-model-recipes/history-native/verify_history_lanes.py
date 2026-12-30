#!/usr/bin/env python3
"""Run ONE explicit, feature-on Rust test and emit a small local receipt.

This is an opt-in CLI, not an automation, a CI trigger, or a model experiment.
It never installs a toolchain, changes the checkout, or uploads a log.
"""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import time
import tomllib

# Exact narrow first tests. Their assertions establish source/owner/function
# behavior, not model quality or all-feature production readiness.
LANES = {
    "job-owner": (
        "harw-cli", "native-local-job-history",
        "native_advisory::job_history_owner::tests::actual_process_history_links_and_encodes_once",
        "harw-cli/src/native_advisory/job_history_owner.rs",
    ),
    "goal-source-cpu": (
        "harw-native-model-bridge", "local-goal-history-source",
        "goal_history_cpu::tests::actual_scoped_goal_history_reaches_its_own_cpu_abi",
        "harw-native-model-bridge/src/goal_history_cpu.rs",
    ),
    "plan-source-cpu": (
        "harw-native-model-bridge", "local-plan-history-source",
        "plan_history_cpu::tests::actual_plan_wal_epoch_bands_reach_own_cpu_abi",
        "harw-native-model-bridge/src/plan_history_cpu.rs",
    ),
    "goal-plan-link": (
        "harw-cli", "native-local-goal-history,native-local-plan-history",
        "native_work_claim::turn::hosted::history::tests::readback_shares_original_source_byte_ceiling",
        "harw-cli/src/native_work_claim/turn/hosted/history.rs",
    ),
    "turn-arbitration": (
        "harw-core", None, "turn_loop::work_turn::tests::approved_enqueue_is_turn_local_and_revoked_by_stop_or_new_evidence",
        "harw-core/src/turn_loop/work_turn.rs",
    ),
    "physical-claim-source": (
        "harw-session-store", None,
        "job_store::tests::issued_worker_source_refuses_same_path_replacement_and_never_renews_it",
        "harw-session-store/src/job_store.rs",
    ),
    "issued-claim": (
        "harw-session-store", None,
        "job_store::tests::issued_worker_claim_is_bound_to_original_store_and_real_publication",
        "harw-session-store/src/job_store.rs",
    ),
    "checked-record-create": (
        "harw-job-store", None,
        "tests::checked_once_creation_refuses_after_staging_and_keeps_quarantine_fence",
        "harw-job-store/src/tests.rs",
    ),
    "checked-direct-admission": (
        "harw-session-store", None,
        "job_store::tests::checked_direct_driver_admission_refuses_without_publishing_or_reusing_metadata",
        "harw-session-store/src/job_store.rs",
    ),
    "bounded-source-reader": (
        "harw-job-store", None,
        "tests::bounded_source_reads_charge_actual_bytes_and_refuse_changed_or_oversized_records",
        "harw-job-store/src/tests.rs",
    ),
    "retained-verifier-owner": (
        "harw-plan-bridge", None,
        "verify_exec::tests::fenced_process_exit_binds_input_attempt_and_step_for_both_verdicts",
        "harw-plan-bridge/src/verify_exec.rs",
    ),
    "bounded-retained-verifier": (
        "harw-plan-bridge", None,
        "verify_exec::tests::fenced_process_exit_binds_input_attempt_and_step_for_both_verdicts",
        "harw-plan-bridge/src/verify_exec.rs",
    ),
    "shared-driver-source": (
        "harw-session-store", None,
        "job_store::tests::issued_driver_source_counts_rows_and_journal_under_existing_lock",
        "harw-session-store/src/job_store.rs",
    ),
    "bounded-driver-journal": (
        "harw-session-store", None,
        "job_store::tests::bounded_direct_journal_counts_repeated_reads_and_refuses_partial_history",
        "harw-session-store/src/job_store.rs",
    ),
    "job-owned-policy-wire": (
        "harw-types", None,
        "job_owned_review::tests::job_policy_only_derives_exact_reviews_for_an_unchanged_target_and_attempt",
        "harw-types/src/job_owned_review.rs",
    ),
    "mounted-job-policy-response": (
        "harw-cli", None,
        "job_worker::job_policy_owner::tests::mounted_job_policy_response_reaches_only_original_ticket",
        "harw-cli/src/job_worker/job_policy_owner.rs",
    ),
    "job-policy-decision-fence": (
        "harw-session-store", None,
        "job_store::job_owned_policy::broker::tests::real_pending_policy_broker_is_scoped_one_shot_and_nonblocking",
        "harw-session-store/src/job_store/job_owned_policy/broker.rs",
    ),
    "local-job-decision-fence": (
        "harw-session-host", None,
        "host::tests::local_job_operator::local_job_operator_requires_hello_caps_and_live_transport",
        "harw-session-host/src/host/tests/local_job_operator.rs",
    ),
    "job-policy-worker-mount": (
        "harw-cli", None,
        "job_worker::job_policy_owner::tests::mount_requires_exact_active_profile_and_worker_lifetime",
        "harw-cli/src/job_worker/job_policy_owner.rs",
    ),
    "local-job-operator-visit": (
        "harw-session-host", None,
        "host::tests::local_job_operator::local_job_operator_requires_hello_caps_and_live_transport",
        "harw-session-host/src/host/tests/local_job_operator.rs",
    ),
    "job-owned-approval-broker": (
        "harw-session-store", None,
        "job_store::job_owned_policy::broker::tests::real_pending_policy_broker_is_scoped_one_shot_and_nonblocking",
        "harw-session-store/src/job_store/job_owned_policy/broker.rs",
    ),
    "verifier-exact-owner": (
        "harw-plan-bridge", None,
        "verify_exec::tests::retained_verifier_owner_identity_is_not_the_path",
        "harw-plan-bridge/src/verify_exec.rs",
    ),
    "review-workspace-origin": (
        "harw-cli", None,
        "job_worker::work_driver_job::revision::tests::review_workspace_is_exact_origin_and_read_only",
        "harw-cli/src/job_worker_work_driver_revision.rs",
    ),
    "profile-verifier-root": (
        "harw-cli", None,
        "verify_sandbox::tests::profile_verifier_storage_requires_exact_owned_profile_ledger",
        "harw-cli/src/verify_sandbox.rs",
    ),
    "job-policy-abort": (
        "harw-ops", None,
        "work_driver::observations::tests::store_bound_command_policy_rechecks_exact_physical_sources",
        "harw-ops/src/work_driver/observations.rs",
    ),
    "command-cognition-custody": (
        "harw-session-store", None,
        "job_store::tests::bounded_job_policy_owns_one_source_budget_across_selection_and_readback",
        "harw-session-store/src/job_store.rs",
    ),
    "command-cognition-mount": (
        "harw-cli", "native-command-evidence,native-command-cognition",
        "native_advisory::tests::command_cognition_pool_links_distinct_products_without_dispatch",
        "harw-cli/src/job_worker/job_policy_owner.rs",
    ),
    "command-cognition-pool": (
        "harw-cli", "native-command-evidence,native-command-cognition",
        "native_advisory::tests::command_cognition_pool_links_distinct_products_without_dispatch",
        "harw-cli/src/native_advisory.rs",
    ),
    "command-cognition-followup": (
        "harw-types", None, "job_owned_review::tests::cognitive_followup_requires_explicit_pinned_declaration",
        "harw-types/src/job_owned_review.rs",
    ),
    "command-cognition-payload": (
        "harw-native-model-bridge", "work-state",
        "work_state::command_evidence_cpu::tests::paired_payload_pins_include_facts_and_order",
        "harw-native-model-bridge/src/work_state/command_evidence_cpu.rs",
    ),
    "command-cognition-junction": (
        "harw-agent-compiler", None,
        "model_pack::command_cognition_junction::tests::exact_paired_projection_is_not_the_encoder_output",
        "harw-agent-compiler/src/model_pack/command_cognition_junction.rs",
    ),
    "command-cognition-compiler": (
        "harw-agent-compiler", None, "command_cognition_has_independent_budget_and_pins",
        "harw-agent-compiler/tests/advisory_pack.rs",
    ),
    "command-cognition-linker": (
        "harw-cli", "native-command-cognition",
        "native_advisory::tests::command_cognition_links_without_dispatch",
        "harw-cli/src/native_advisory.rs",
    ),
    "command-cognition-cpu": (
        "harw-native-model-bridge", "work-state",
        "work_state::command_cognition_cpu::tests::distinct_paths_and_fact_masks_through_pinned_packages",
        "harw-native-model-bridge/src/work_state/command_cognition_cpu.rs",
    ),
    "command-cognition-paired-input": (
        "harw-native-model-bridge", "work-state",
        "work_state::command_evidence_cpu::tests::paired_cognition_preserves_facts_despite_equal_embeddings",
        "harw-native-model-bridge/src/work_state/command_evidence_cpu.rs",
    ),
    "job-policy-cleanup-group": (
        "harw-cli", "native-command-evidence",
        "job_worker::job_policy_owner::tests::command_cleanup_joins_after_cancelled_waiter",
        "harw-cli/src/job_worker/job_policy_owner.rs",
    ),
    "job-policy-scoped-inbox": (
        "harw-cli", "native-command-evidence",
        "native_advisory::tests::command_encoder_links_exact_native_factory_without_dispatch",
        "harw-cli/src/native_advisory/job_owned_command.rs",
    ),
    "job-policy-command-pump": (
        "harw-cli", "native-command-evidence",
        "job_worker::work_driver_job::revision::job_policy_cycle::tests::terminal_cycle_ignores_later_triggers",
        "harw-cli/src/job_worker_work_driver_policy_cycle.rs",
    ),
    "job-policy-command-trigger": (
        "harw-cli", "native-command-evidence",
        "job_worker::work_driver_job::revision::job_policy_cycle::tests::committed_anomalies_arm_only_once",
        "harw-cli/src/job_worker_work_driver_policy_cycle.rs",
    ),
    "job-policy-native-mount": (
        "harw-cli", "native-command-evidence",
        "native_advisory::tests::command_encoder_links_exact_native_factory_without_dispatch",
        "harw-cli/src/native_advisory.rs",
    ),
    "job-policy-native-pool": (
        "harw-cli", "native-command-evidence",
        "native_advisory::tests::command_encoder_links_exact_native_factory_without_dispatch",
        "harw-cli/src/native_advisory.rs",
    ),
    "job-policy-target": (
        "harw-ops", None,
        "work_driver::observations::tests::successor_keeps_only_committed_expectations_without_a_worker_summary",
        "harw-ops/src/work_driver/observations.rs",
    ),
    "job-policy-budget": (
        "harw-cli", "native-command-evidence",
        "native_advisory::job_owned_command::tests::host_limits_never_expand_compiled_or_lease_ceiling",
        "harw-cli/src/native_advisory/job_owned_command.rs",
    ),
    "job-policy-product": (
        "harw-cli", "native-command-evidence",
        "native_advisory::tests::command_encoder_links_exact_native_factory_without_dispatch",
        "harw-cli/src/native_advisory.rs",
    ),
    "job-policy-claim-custody": (
        "harw-cli", None,
        "job_worker::profile::custody_tests::ordinary_profile_dispatch_supplies_revocable_review_witness",
        "harw-cli/src/job_worker/profile.rs",
    ),
    "physical-review-dispatch": (
        "harw-cli", None,
        "job_worker::profile::custody_tests::ordinary_profile_dispatch_supplies_revocable_review_witness",
        "harw-cli/src/job_worker/profile.rs",
    ),
    "physical-review-handoff": (
        "harw-cli", None,
        "job_worker::profile::custody_tests::review_witness_cannot_survive_runner_custody",
        "harw-cli/src/job_worker/profile.rs",
    ),
    "store-bound-command-policy": (
        "harw-ops", None,
        "work_driver::observations::tests::store_bound_command_policy_rechecks_exact_physical_sources",
        "harw-ops/src/work_driver/observations.rs",
    ),
    "physical-worker-plan-owner": (
        "harw-cli", None,
        "tests::persistent_worker_plan_owner_is_not_reopened_or_inferred",
        "harw-cli/src/lib.rs",
    ),
    "current-goal-plan-source": (
        "harw-plan", None,
        "history_source::tests::current_goal_and_plan_are_derived_from_exact_sealed_sources",
        "harw-plan/src/history_source.rs",
    ),
    "common-goal-plan-budget": (
        "harw-plan", None,
        "history_source::tests::actual_goal_and_plan_stores_share_one_budget",
        "harw-plan/src/history_source.rs",
    ),
    "common-source-budget": (
        "harw-plan", None,
        "history_source::tests::separate_readers_borrow_one_monotone_budget",
        "harw-plan/src/history_source.rs",
    ),
    "goal-plan-history-sentinel": (
        "harw-plan", None,
        "history_source::tests::source_growth_cannot_read_past_remaining_allowance",
        "harw-plan/src/history_source.rs",
    ),
    "attempt-history-sentinel": (
        "harw-job-store", None,
        "attempt_observation::tests::source_growth_charges_sentinel_inside_total_allowance",
        "harw-job-store/src/attempt_observation.rs",
    ),
    "bounded-job-policy": (
        "harw-session-store", None,
        "job_store::tests::bounded_job_policy_owns_one_source_budget_across_selection_and_readback",
        "harw-session-store/src/job_store.rs",
    ),
    "job-owned-policy-custody": (
        "harw-session-store", None,
        "job_store::tests::job_owned_policy_requires_exact_human_review_and_spends_before_source",
        "harw-session-store/src/job_store.rs",
    ),
    "job-owned-review-wire": (
        "harw-types", None,
        "job_owned_review::tests::job_owned_review_rejects_hosted_or_different_attempt_scope_and_product",
        "harw-types/src/job_owned_review.rs",
    ),
    "bounded-command-coverage": (
        "harw-ops", None,
        "work_driver::observations::tests::successor_keeps_only_committed_expectations_without_a_worker_summary",
        "harw-ops/src/work_driver/observations.rs",
    ),
    "job-owned-coverage-source": (
        "harw-ops", None,
        "work_driver::observations::tests::successor_keeps_only_committed_expectations_without_a_worker_summary",
        "harw-ops/src/work_driver/observations.rs",
    ),
    "live-claim-comparison": (
        "harw-session-store", None,
        "job_store::tests::live_claim_comparison_uses_the_locked_exact_row_without_renewal",
        "harw-session-store/src/job_store.rs",
    ),
    "sealed-wave-comparison": (
        "harw-cli", None,
        "job_worker::work_driver_job::tests::sealed_wave_compares_real_batch_and_live_claim_without_renewal",
        "harw-cli/src/job_worker_work_driver.rs",
    ),
    "claimed-checkpoint-read": (
        "harw-session-store", None,
        "job_store::tests::claimed_checkpoint_read_holds_fence_without_renewing_or_advancing_revision",
        "harw-session-store/src/job_store.rs",
    ),
    "issued-startup-publisher": (
        "harw-session-store", None,
        "job_store::tests::issued_worker_start_preserves_only_the_exact_published_first_renewal",
        "harw-session-store/src/job_store.rs",
    ),
    "prepared-startup-runner": (
        "harw-core", None,
        "durable_job_runner::tests::prepared_worker_runner_start_uses_the_actual_store_publisher",
        "harw-core/src/durable_job_runner.rs",
    ),
    "prepared-startup-goal-plan": (
        "harw-ops", None,
        "work_driver::approved_work::tests::prepared_startup_keeps_real_goal_plan_history_contiguous",
        "harw-ops/src/work_driver/approved_work.rs",
    ),
    "checked-publication-stage": (
        "harw-job-store", None,
        "tests::checked_creation_reports_refusal_visible_unsynced_and_durable_result_loss",
        "harw-job-store/src/tests.rs",
    ),
    "direct-publication-stage": (
        "harw-session-store", None,
        "job_store::tests::checked_direct_driver_report_preserves_pre_link_refusal_and_collision",
        "harw-session-store/src/job_store.rs",
    ),
    "hosted-publication-stage": (
        "harw-ops", None,
        "work_driver::tests::hosted_enqueue_failure_never_confuses_visible_row_with_durable_result",
        "harw-ops/src/work_driver.rs",
    ),
    "profile-permit-custody": (
        "harw-job-runtime", None,
        "lanes::profile::tests::active_profile_permit_binds_exact_original_claim_without_granting_a_lease",
        "harw-job-runtime/src/lanes/profile/tests.rs",
    ),
    "profile-worker-custody": (
        "harw-cli", None,
        "job_worker::profile::custody_tests::actual_profile_custody_requires_issued_claim_and_exact_store",
        "harw-cli/src/job_worker/profile.rs",
    ),
    "hosted-enqueue-assembly": (
        "harw-runtime", None,
        "assembly::tests::hosted_enqueue_assembly_requires_exact_profile_owner_and_model_surface",
        "harw-runtime/src/assembly.rs",
    ),
    "hosted-ledger-separation": (
        "harw-runtime", None,
        "assembly::tests::an_agent_job_store_is_never_published_as_a_service",
        "harw-runtime/src/assembly.rs",
    ),
    "driver-start-watch": (
        "harw-session-store", None,
        "job_store::tests::driver_start_watch_requires_its_original_issued_claim_and_store",
        "harw-session-store/src/job_store.rs",
    ),
    "approved-work-source": (
        "harw-ops", None,
        "work_driver::approved_work::tests::continuation_requires_a_live_first_pin_and_the_complete_original_journal",
        "harw-ops/src/work_driver/approved_work.rs",
    ),
    "scoped-driver-visitor": (
        "harw-session-driver", None,
        "bridge::work_turn::tests::scoped_hosted_visitor_refuses_unmounted_turn_and_does_not_retain_driver",
        "harw-session-driver/src/bridge/work_turn.rs",
    ),
    "workdriver-resume-actual": (
        "harw-runtime", None,
        "actual_workdriver_enqueue_reaches_original_durable_resume_visitor",
        "harw-runtime/tests/hosted_work_resume.rs",
    ),
    "core-resume": (
        "harw-core", None,
        "turn_loop::work_turn::tests::actual_core_resume_visits_only_after_persisted_success_and_human_witness",
        "harw-core/src/turn_loop/work_turn.rs",
    ),
    "plan-wal-cancel": (
        "harw-plan", None,
        "file_wal::tests::guarded_read_withdrawal_never_returns_prior_or_partial_frames",
        "harw-plan/src/file_wal.rs",
    ),
    "plan-source-cancel": (
        "harw-plan", None,
        "plan_history_density::tests::actual_wal_current_and_prior_epochs_are_separate",
        "harw-plan/src/plan_history_density.rs",
    ),
    "human-witness": (
        "harw-session-store", None, "approval::tests::history_and_encoding_require_their_exact_live_human_witness",
        "harw-session-store/src/approval.rs",
    ),
    "render": (
        "harw-agent-compiler", None, "backend::native::local_history::tests::history_products_render_exact_distinct_entrypoints_without_build",
        "harw-agent-compiler/src/backend/native/local_history.rs",
    ),
}

def command_for(lane: str, offline: bool) -> list[str]:
    package, features, test, _ = LANES[lane]
    command = ["cargo", "test", "--locked"]
    if offline:
        command.append("--offline")
    command += ["-p", package]
    integration_tests = {"workdriver-resume-actual": "hosted_work_resume",
                         "command-cognition-compiler": "advisory_pack"}
    command += ["--test", integration_tests[lane]] if lane in integration_tests else ["--lib"]
    if features:
        command += ["--features", features]
    command += [test, "--", "--exact"]
    return command

class HarnessEvidence:
    """Collect only test-harness facts, not a private raw compiler log."""
    def __init__(self, name: str):
        self.name = name
        self.running: list[int] = []
        self.named: list[str] = []
        self.summaries: list[tuple[int, int, int]] = []

    def feed(self, line: str) -> None:
        line = line.strip()
        m = re.fullmatch(r"running (\d+) tests?", line)
        if m:
            self.running.append(int(m.group(1)))
        m = re.fullmatch(r"test ([A-Za-z0-9_:]+) \s*\.\.\. (ok|FAILED|ignored.*)", line)
        if m and m.group(1) == self.name:
            self.named.append(m.group(2))
        m = re.match(r"test result: (?:ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored;", line)
        if m:
            self.summaries.append(tuple(map(int, m.groups())))

    def verdict(self, returncode: int) -> str:
        # A filtered-out or ignored fixture, a similarly named test and any
        # multi-test run are not the requested one-test execution receipt.
        if returncode == 0 and self.running == [1] and self.named == ["ok"] and self.summaries == [(1, 0, 0)]:
            return "passed"
        if returncode != 0 and self.running == [1] and self.named == ["FAILED"] and self.summaries == [(0, 1, 0)]:
            return "test_failed"
        if returncode != 0 and not self.running:
            return "compile_or_dependency_blocked"
        return "not_verified"

def capture(command: list[str], cwd: Path, env: dict | None = None) -> str:
    return subprocess.check_output(command, cwd=cwd, env=env, text=True, stderr=subprocess.PIPE).strip()

def prepare_environment(checkout: str, expected_head: str, fixture: str,
                        receipt: dict, lane: str | None = None) -> tuple[Path, dict] | None:
    def blocked(reason: str) -> None:
        receipt["blocker"] = reason
        return None

    if not re.fullmatch("[0-9a-f]{40}", expected_head):
        return blocked("expect_head_must_be_full_lowercase_commit_sha")
    root = Path(checkout).resolve()
    try:
        # Exact checkout and clean tracked and non-ignored untracked material.
        head = capture(["git", "rev-parse", "HEAD"], root)
        receipt["head"] = head
        if head != expected_head:
            return blocked("head_changed")
        if capture(["git", "status", "--porcelain", "--untracked-files=normal"], root):
            return blocked("checkout_not_clean")
        capture(["git", "cat-file", "-e", f"HEAD:{fixture}"], root)
    except (OSError, subprocess.SubprocessError):
        return blocked("checkout_or_fixture_unavailable")
    if sys.platform != "linux" and lane == "job-owner":
        return blocked("linux_runner_required")
    if sys.platform not in ("linux", "darwin") and lane in (
            "goal-source-cpu", "plan-source-cpu", "plan-source-cancel", "goal-plan-link",
            "approved-work-source", "workdriver-resume-actual"):
        return blocked("linux_or_macos_runner_required")
    if shutil.which("cargo") is None or shutil.which("rustc") is None:
        return blocked("rust_toolchain_unavailable")
    # Resolve the repository's exact pin before invoking any rustup-proxied
    # Cargo/rustc command. toolchain list is inventory, not installation.
    env = os.environ | {"CARGO_TERM_COLOR": "never"}
    try:
        channel = tomllib.loads((root / "rust-toolchain.toml").read_text())["toolchain"]["channel"]
        if not isinstance(channel, str) or not re.fullmatch(r"\d+\.\d+\.\d+", channel):
            return blocked("exact_toolchain_pin_required")
        receipt["pinned_toolchain"] = channel
        if shutil.which("rustup"):
            installed = capture(["rustup", "toolchain", "list"], root)
            names = [line.split()[0] for line in installed.splitlines() if line.strip()]
            candidates = [name for name in names if name == channel or name.startswith(channel + "-")]
            explicit = env.get("RUSTUP_TOOLCHAIN")
            chosen = explicit if explicit in candidates else candidates[0] if len(candidates) == 1 else None
            if chosen is None:
                return blocked("pinned_toolchain_missing_or_ambiguous")
            env["RUSTUP_TOOLCHAIN"] = chosen
            receipt["active_toolchain"] = chosen
        receipt["cargo"] = capture(["cargo", "--version"], root, env)
        receipt["rustc"] = capture(["rustc", "--version"], root, env)
        if receipt["rustc"].split()[1] != channel:
            return blocked("rustc_version_does_not_match_pin")
        receipt.setdefault("active_toolchain", receipt["rustc"])
    except (OSError, subprocess.SubprocessError, IndexError, KeyError, ValueError):
        return blocked("toolchain_version_unavailable")

    return root, env

def checkout_unchanged(root: Path, head: str, receipt: dict) -> bool:
    try:
        if capture(["git", "rev-parse", "HEAD"], root) != head or capture(
                ["git", "status", "--porcelain", "--untracked-files=normal"], root):
            receipt.update(outcome="not_verified", blocker="checkout_changed_during_test")
            return False
    except (OSError, subprocess.SubprocessError):
        receipt.update(outcome="not_verified", blocker="final_checkout_check_unavailable")
        return False
    return True

def run_one(args: argparse.Namespace) -> dict:
    receipt = {"schema": "harwness.history-test-receipt/v2", "lane": args.lane,
               "exact_test": LANES[args.lane][2],
               "expected_head": args.expect_head, "command": command_for(args.lane, args.offline),
               "outcome": "not_verified", "executed_tests": 0}
    prepared = prepare_environment(args.checkout, args.expect_head, LANES[args.lane][3],
                                   receipt, args.lane)
    if prepared is None:
        return receipt
    root, env = prepared
    head = receipt["head"]

    evidence = HarnessEvidence(LANES[args.lane][2])
    start = time.monotonic()
    try:
        proc = subprocess.Popen(receipt["command"], cwd=root, env=env, text=True,
                                stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                errors="replace", bufsize=1)
        assert proc.stdout is not None
        for line in proc.stdout:
            # Print the local log for the operator; receipt keeps count only.
            sys.stderr.write(line)
            evidence.feed(line)
        code = proc.wait()
    except OSError:
        return receipt | {"blocker": "cargo_could_not_start"}
    receipt |= {"exit_code": code, "elapsed_seconds": round(time.monotonic() - start, 3),
                "executed_tests": sum(result in ("ok", "FAILED") for result in evidence.named),
                "observed_harness_count": evidence.running, "named_results": evidence.named,
                "harness_summaries": evidence.summaries, "outcome": evidence.verdict(code)}
    checkout_unchanged(root, head, receipt)
    return receipt

def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--checkout", default=".")
    parser.add_argument("--expect-head", required=True)
    parser.add_argument("--lane", choices=LANES, default="job-owner")
    parser.add_argument("--offline", action="store_true", help="use only cached dependencies")
    parser.add_argument("--receipt", type=Path, help="optionally create a new local JSON receipt")
    args = parser.parse_args()
    # Reserve the named receipt before expensive work; never overwrite it.
    if args.receipt is not None:
        with args.receipt.open("x", encoding="utf-8") as output:
            result = run_one(args)
            output.write(json.dumps(result, indent=2) + "\n")
    else:
        result = run_one(args)
    print(json.dumps(result, indent=2))
    return 0 if result["outcome"] == "passed" else 1

if __name__ == "__main__":
    raise SystemExit(main())
