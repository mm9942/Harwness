import unittest
from verify_history_lanes import HarnessEvidence, command_for

class ReceiptTest(unittest.TestCase):
    def evidence(self, lines):
        evidence = HarnessEvidence("native::tests::fixture")
        for line in lines:
            evidence.feed(line)
        return evidence

    def test_local_job_operator_visit_is_not_a_broker_or_mount(self):
        self.assertEqual(command_for("local-job-operator-visit", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-session-host", "--lib",
            "host::tests::local_job_operator::local_job_operator_requires_hello_caps_and_live_transport",
            "--", "--exact",
        ])

    def test_job_policy_worker_mount_is_separate_from_host_visit(self):
        self.assertEqual(command_for("job-policy-worker-mount", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-cli", "--lib",
            "job_worker::job_policy_owner::tests::mount_requires_exact_active_profile_and_worker_lifetime",
            "--", "--exact",
        ])

    def test_job_policy_decision_fence_is_distinct_from_read_mount(self):
        self.assertEqual(command_for("mounted-job-policy-response", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-cli", "--lib",
            "job_worker::job_policy_owner::tests::mounted_job_policy_response_reaches_only_original_ticket",
            "--", "--exact",
        ])
        self.assertEqual(command_for("job-policy-decision-fence", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-session-store", "--lib",
            "job_store::job_owned_policy::broker::tests::real_pending_policy_broker_is_scoped_one_shot_and_nonblocking",
            "--", "--exact",
        ])
        self.assertEqual(command_for("local-job-decision-fence", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-session-host", "--lib",
            "host::tests::local_job_operator::local_job_operator_requires_hello_caps_and_live_transport",
            "--", "--exact",
        ])

    def test_job_policy_claim_custody_is_actual_dispatch(self):
        self.assertEqual(command_for("job-policy-claim-custody", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-cli", "--lib",
            "job_worker::profile::custody_tests::ordinary_profile_dispatch_supplies_revocable_review_witness",
            "--", "--exact",
        ])

    def test_job_policy_product_target_links_existing_compiler_and_real_source(self):
        self.assertEqual(command_for("job-policy-target", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-ops", "--lib",
            "work_driver::observations::tests::successor_keeps_only_committed_expectations_without_a_worker_summary",
            "--", "--exact",
        ])
        self.assertEqual(command_for("job-policy-budget", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-cli", "--lib",
            "--features", "native-command-evidence",
            "native_advisory::job_owned_command::tests::host_limits_never_expand_compiled_or_lease_ceiling",
            "--", "--exact",
        ])
        self.assertEqual(command_for("job-policy-product", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-cli", "--lib",
            "--features", "native-command-evidence",
            "native_advisory::tests::command_encoder_links_exact_native_factory_without_dispatch",
            "--", "--exact",
        ])

    def test_job_policy_native_pool_and_abort_have_exact_fixtures(self):
        self.assertEqual(command_for("job-policy-abort", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-ops", "--lib",
            "work_driver::observations::tests::store_bound_command_policy_rechecks_exact_physical_sources",
            "--", "--exact",
        ])
        self.assertEqual(command_for("job-policy-native-pool", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-cli", "--lib",
            "--features", "native-command-evidence",
            "native_advisory::tests::command_encoder_links_exact_native_factory_without_dispatch",
            "--", "--exact",
        ])

    def test_actual_job_policy_native_mount_uses_exact_linked_product(self):
        self.assertEqual(command_for("job-policy-native-mount", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-cli", "--lib",
            "--features", "native-command-evidence",
            "native_advisory::tests::command_encoder_links_exact_native_factory_without_dispatch",
            "--", "--exact",
        ])

    def test_job_policy_trigger_only_after_committed_anomaly(self):
        self.assertEqual(command_for("job-policy-command-trigger", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-cli", "--lib",
            "--features", "native-command-evidence",
            "job_worker::work_driver_job::revision::job_policy_cycle::tests::committed_anomalies_arm_only_once",
            "--", "--exact",
        ])

    def test_command_cognition_scope_owned_mount(self):
        self.assertEqual(command_for("command-cognition-mount", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-cli", "--lib",
            "--features", "native-command-evidence,native-command-cognition",
            "native_advisory::tests::command_cognition_pool_links_distinct_products_without_dispatch",
            "--", "--exact",
        ])

    def test_command_cognition_pool_selection(self):
        self.assertEqual(command_for("command-cognition-pool", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-cli", "--lib",
            "--features", "native-command-evidence,native-command-cognition",
            "native_advisory::tests::command_cognition_pool_links_distinct_products_without_dispatch",
            "--", "--exact",
        ])

    def test_command_cognition_followup_custody(self):
        self.assertEqual(command_for("command-cognition-custody", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-session-store", "--lib",
            "job_store::tests::bounded_job_policy_owns_one_source_budget_across_selection_and_readback",
            "--", "--exact",
        ])

    def test_command_cognition_followup_declaration(self):
        self.assertEqual(command_for("command-cognition-followup", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-types", "--lib",
            "job_owned_review::tests::cognitive_followup_requires_explicit_pinned_declaration",
            "--", "--exact",
        ])

    def test_command_cognition_payload_commitment(self):
        self.assertEqual(command_for("command-cognition-payload", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-native-model-bridge", "--lib",
            "--features", "work-state",
            "work_state::command_evidence_cpu::tests::paired_payload_pins_include_facts_and_order",
            "--", "--exact",
        ])

    def test_command_cognition_junction(self):
        self.assertEqual(command_for("command-cognition-junction", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-agent-compiler", "--lib",
            "model_pack::command_cognition_junction::tests::exact_paired_projection_is_not_the_encoder_output",
            "--", "--exact",
        ])

    def test_command_cognition_compiler_contract(self):
        self.assertEqual(command_for("command-cognition-compiler", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-agent-compiler",
            "--test", "advisory_pack",
            "command_cognition_has_independent_budget_and_pins", "--", "--exact",
        ])
        self.assertEqual(command_for("command-cognition-linker", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-cli", "--lib",
            "--features", "native-command-cognition",
            "native_advisory::tests::command_cognition_links_without_dispatch", "--", "--exact",
        ])

    def test_command_cognition_cpu_product(self):
        self.assertEqual(command_for("command-cognition-cpu", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-native-model-bridge", "--lib",
            "--features", "work-state",
            "work_state::command_cognition_cpu::tests::distinct_paths_and_fact_masks_through_pinned_packages",
            "--", "--exact",
        ])

    def test_command_cognition_paired_input(self):
        self.assertEqual(command_for("command-cognition-paired-input", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-native-model-bridge", "--lib",
            "--features", "work-state",
            "work_state::command_evidence_cpu::tests::paired_cognition_preserves_facts_despite_equal_embeddings",
            "--", "--exact",
        ])

    def test_job_policy_cleanup_group(self):
        self.assertEqual(command_for("job-policy-cleanup-group", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-cli", "--lib",
            "--features", "native-command-evidence",
            "job_worker::job_policy_owner::tests::command_cleanup_joins_after_cancelled_waiter",
            "--", "--exact",
        ])

    def test_job_policy_scope_owned_inbox(self):
        self.assertEqual(command_for("job-policy-scoped-inbox", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-cli", "--lib",
            "--features", "native-command-evidence",
            "native_advisory::tests::command_encoder_links_exact_native_factory_without_dispatch",
            "--", "--exact",
        ])

    def test_job_policy_pump_closes_on_terminal(self):
        self.assertEqual(command_for("job-policy-command-pump", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-cli", "--lib",
            "--features", "native-command-evidence",
            "job_worker::work_driver_job::revision::job_policy_cycle::tests::terminal_cycle_ignores_later_triggers",
            "--", "--exact",
        ])

    def test_exact_feature_and_lib_target(self):
        self.assertEqual(command_for("job-owner", False), [
            "cargo", "test", "--locked", "-p", "harw-cli", "--lib",
            "--features", "native-local-job-history",
            "native_advisory::job_history_owner::tests::actual_process_history_links_and_encodes_once",
            "--", "--exact",
        ])
        self.assertIn("--offline", command_for("job-owner", True))
        goal = command_for("goal-source-cpu", False)
        plan = command_for("plan-source-cpu", False)
        self.assertIn("local-goal-history-source", goal)
        self.assertNotIn("local-plan-history-source", goal)
        self.assertIn("local-plan-history-source", plan)
        self.assertNotIn("local-goal-history-source", plan)

    def test_named_new_resume_and_wal_lanes(self):
        for lane, package, module in [
            ("core-resume", "harw-core", "turn_loop::work_turn::tests::"),
            ("scoped-driver-visitor", "harw-session-driver", "bridge::work_turn::tests::"),
            ("issued-claim", "harw-session-store", "job_store::tests::"),
            ("approved-work-source", "harw-ops", "work_driver::approved_work::tests::"),
            ("plan-wal-cancel", "harw-plan", "file_wal::tests::"),
            ("plan-source-cancel", "harw-plan", "plan_history_density::tests::"),
        ]:
            command = command_for(lane, True)
            self.assertEqual(command[command.index("-p") + 1], package)
            self.assertEqual(command[-2:], ["--", "--exact"])
            self.assertTrue(command[-3].startswith(module))
            self.assertIn("--offline", command)
            self.assertNotIn("--features", command)

    def test_bounded_journal_has_its_own_real_store_fixture(self):
        self.assertEqual(command_for("bounded-driver-journal", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-session-store", "--lib",
            "job_store::tests::bounded_direct_journal_counts_repeated_reads_and_refuses_partial_history",
            "--", "--exact",
        ])

    def test_job_policy_declaration_and_local_human_custody_are_distinct(self):
        for lane, package, name in [
            ("job-owned-policy-wire", "harw-types", "job_owned_review::tests::job_policy_only_derives_exact_reviews_for_an_unchanged_target_and_attempt"),
            ("job-owned-policy-custody", "harw-session-store", "job_store::tests::job_owned_policy_requires_exact_human_review_and_spends_before_source"),
        ]:
            self.assertEqual(command_for(lane, True), [
                "cargo", "test", "--locked", "--offline", "-p", package, "--lib",
                name, "--", "--exact",
            ])

    def test_job_owned_review_wire_and_real_coverage_source_are_separate(self):
        for lane, package, name in [
            ("job-owned-review-wire", "harw-types", "job_owned_review::tests::job_owned_review_rejects_hosted_or_different_attempt_scope_and_product"),
            ("job-owned-coverage-source", "harw-ops", "work_driver::observations::tests::successor_keeps_only_committed_expectations_without_a_worker_summary"),
        ]:
            self.assertEqual(command_for(lane, True), [
                "cargo", "test", "--locked", "--offline", "-p", package, "--lib",
                name, "--", "--exact",
            ])

    def test_live_wave_comparison_uses_distinct_store_and_worker_fixtures(self):
        for lane, package, name in [
            ("live-claim-comparison", "harw-session-store", "job_store::tests::live_claim_comparison_uses_the_locked_exact_row_without_renewal"),
            ("sealed-wave-comparison", "harw-cli", "job_worker::work_driver_job::tests::sealed_wave_compares_real_batch_and_live_claim_without_renewal"),
        ]:
            self.assertEqual(command_for(lane, True), [
                "cargo", "test", "--locked", "--offline", "-p", package, "--lib",
                name, "--", "--exact",
            ])

    def test_checkpoint_read_lane_does_not_infer_a_renewal(self):
        self.assertEqual(command_for("claimed-checkpoint-read", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-session-store", "--lib",
            "job_store::tests::claimed_checkpoint_read_holds_fence_without_renewing_or_advancing_revision",
            "--", "--exact",
        ])

    def test_startup_publisher_fixtures_are_distinct(self):
        for lane, package, name in [
            ("issued-startup-publisher", "harw-session-store", "job_store::tests::issued_worker_start_preserves_only_the_exact_published_first_renewal"),
            ("prepared-startup-runner", "harw-core", "durable_job_runner::tests::prepared_worker_runner_start_uses_the_actual_store_publisher"),
            ("prepared-startup-goal-plan", "harw-ops", "work_driver::approved_work::tests::prepared_startup_keeps_real_goal_plan_history_contiguous"),
        ]:
            self.assertEqual(command_for(lane, True), [
                "cargo", "test", "--locked", "--offline", "-p", package, "--lib",
                name, "--", "--exact",
            ])

    def test_publication_stage_fixtures_are_distinct(self):
        for lane, package, name in [
            ("checked-publication-stage", "harw-job-store", "tests::checked_creation_reports_refusal_visible_unsynced_and_durable_result_loss"),
            ("direct-publication-stage", "harw-session-store", "job_store::tests::checked_direct_driver_report_preserves_pre_link_refusal_and_collision"),
            ("hosted-publication-stage", "harw-ops", "work_driver::tests::hosted_enqueue_failure_never_confuses_visible_row_with_durable_result"),
        ]:
            self.assertEqual(command_for(lane, True), [
                "cargo", "test", "--locked", "--offline", "-p", package, "--lib",
                name, "--", "--exact",
            ])

    def test_profile_custody_is_not_a_raw_claim_or_a_reopened_store(self):
        for lane, package, name in [
            ("profile-permit-custody", "harw-job-runtime", "lanes::profile::tests::active_profile_permit_binds_exact_original_claim_without_granting_a_lease"),
            ("profile-worker-custody", "harw-cli", "job_worker::profile::custody_tests::actual_profile_custody_requires_issued_claim_and_exact_store"),
        ]:
            self.assertEqual(command_for(lane, True), [
                "cargo", "test", "--locked", "--offline", "-p", package, "--lib",
                name, "--", "--exact",
            ])

    def test_hosted_opt_in_assembly_owner_and_surface_fixture(self):
        self.assertEqual(command_for("hosted-enqueue-assembly", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-runtime", "--lib",
            "assembly::tests::hosted_enqueue_assembly_requires_exact_profile_owner_and_model_surface",
            "--", "--exact",
        ])

    def test_checked_admission_lanes_use_real_publication_fixtures(self):
        for lane, package, name in [
            ("checked-record-create", "harw-job-store", "tests::checked_once_creation_refuses_after_staging_and_keeps_quarantine_fence"),
            ("checked-direct-admission", "harw-session-store", "job_store::tests::checked_direct_driver_admission_refuses_without_publishing_or_reusing_metadata"),
        ]:
            self.assertEqual(command_for(lane, True), [
                "cargo", "test", "--locked", "--offline", "-p", package, "--lib",
                name, "--", "--exact",
            ])

    def test_hosted_child_ledger_is_not_a_job_service(self):
        self.assertEqual(command_for("hosted-ledger-separation", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-runtime", "--lib",
            "assembly::tests::an_agent_job_store_is_never_published_as_a_service",
            "--", "--exact",
        ])

    def test_start_watch_requires_exact_fixture(self):
        self.assertEqual(command_for("driver-start-watch", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-session-store", "--lib",
            "job_store::tests::driver_start_watch_requires_its_original_issued_claim_and_store",
            "--", "--exact",
        ])

    def test_actual_operation_resume_uses_integration_test_target(self):
        self.assertEqual(command_for("workdriver-resume-actual", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-runtime",
            "--test", "hosted_work_resume",
            "actual_workdriver_enqueue_reaches_original_durable_resume_visitor",
            "--", "--exact",
        ])

    def test_job_owned_broker_requires_scoped_authenticated_human(self):
        self.assertEqual(command_for("job-owned-approval-broker", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-session-store", "--lib",
            "job_store::job_owned_policy::broker::tests::real_pending_policy_broker_is_scoped_one_shot_and_nonblocking",
            "--", "--exact",
        ])

    def test_verifier_owner_is_not_a_path_or_equivalent_store(self):
        self.assertEqual(command_for("verifier-exact-owner", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-plan-bridge", "--lib",
            "verify_exec::tests::retained_verifier_owner_identity_is_not_the_path",
            "--", "--exact",
        ])

    def test_review_workspace_is_original_origin_and_read_only(self):
        self.assertEqual(command_for("review-workspace-origin", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-cli", "--lib",
            "job_worker::work_driver_job::revision::tests::review_workspace_is_exact_origin_and_read_only",
            "--", "--exact",
        ])

    def test_profile_verifier_uses_actual_ledger_storage(self):
        self.assertEqual(command_for("profile-verifier-root", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-cli", "--lib",
            "verify_sandbox::tests::profile_verifier_storage_requires_exact_owned_profile_ledger",
            "--", "--exact",
        ])

    def test_ordinary_profile_dispatch_uses_actual_renewed_claim(self):
        self.assertEqual(command_for("physical-review-dispatch", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-cli", "--lib",
            "job_worker::profile::custody_tests::ordinary_profile_dispatch_supplies_revocable_review_witness",
            "--", "--exact",
        ])

    def test_only_active_worker_owner_can_visit_the_review_issuer(self):
        self.assertEqual(command_for("physical-review-handoff", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-cli", "--lib",
            "job_worker::profile::custody_tests::review_witness_cannot_survive_runner_custody",
            "--", "--exact",
        ])

    def test_store_bound_command_review_uses_exact_policy_fixture(self):
        self.assertEqual(command_for("store-bound-command-policy", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-ops", "--lib",
            "work_driver::observations::tests::store_bound_command_policy_rechecks_exact_physical_sources",
            "--", "--exact",
        ])

    def test_worker_actual_composition_retains_concrete_plan_owner(self):
        self.assertEqual(command_for("physical-worker-plan-owner", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-cli", "--lib",
            "tests::persistent_worker_plan_owner_is_not_reopened_or_inferred",
            "--", "--exact",
        ])

    def test_authoritative_current_sources_use_real_store_owners(self):
        self.assertEqual(command_for("current-goal-plan-source", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-plan", "--lib",
            "history_source::tests::current_goal_and_plan_are_derived_from_exact_sealed_sources",
            "--", "--exact",
        ])

    def test_common_source_budget_uses_exact_cross_history_reader_fixture(self):
        self.assertEqual(command_for("common-source-budget", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-plan", "--lib",
            "history_source::tests::separate_readers_borrow_one_monotone_budget",
            "--", "--exact",
        ])

    def test_common_source_budget_uses_real_store_trait_owners(self):
        self.assertEqual(command_for("common-goal-plan-budget", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-plan", "--lib",
            "history_source::tests::actual_goal_and_plan_stores_share_one_budget",
            "--", "--exact",
        ])

    def test_history_sentinel_is_inside_physical_read_ceiling(self):
        for lane,package,name in [
            ("goal-plan-history-sentinel","harw-plan","history_source::tests::source_growth_cannot_read_past_remaining_allowance"),
            ("attempt-history-sentinel","harw-job-store","attempt_observation::tests::source_growth_charges_sentinel_inside_total_allowance"),
        ]:
            self.assertEqual(command_for(lane, True), [
                "cargo", "test", "--locked", "--offline", "-p", package, "--lib",
                name, "--", "--exact",
            ])

    def test_bounded_job_policy_spends_before_actual_source_and_rejects_replaced_budget(self):
        self.assertEqual(command_for("bounded-job-policy", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-session-store", "--lib",
            "job_store::tests::bounded_job_policy_owns_one_source_budget_across_selection_and_readback",
            "--", "--exact",
        ])

    def test_bounded_command_coverage_uses_actual_source_projection_fixture(self):
        self.assertEqual(command_for("bounded-command-coverage", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-ops", "--lib",
            "work_driver::observations::tests::successor_keeps_only_committed_expectations_without_a_worker_summary",
            "--", "--exact",
        ])

    def test_retained_verifier_owner_is_borrowed_from_coordinator(self):
        self.assertEqual(command_for("retained-verifier-owner", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-plan-bridge", "--lib",
            "verify_exec::tests::fenced_process_exit_binds_input_attempt_and_step_for_both_verdicts",
            "--", "--exact",
        ])

    def test_issued_journal_uses_same_actual_source_budget_as_receipts(self):
        self.assertEqual(command_for("shared-driver-source", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-session-store", "--lib",
            "job_store::tests::issued_driver_source_counts_rows_and_journal_under_existing_lock",
            "--", "--exact",
        ])

    def test_issued_claim_uses_physical_publisher_and_refuses_replaced_root(self):
        self.assertEqual(command_for("physical-claim-source", True), [
            "cargo", "test", "--locked", "--offline", "-p", "harw-session-store", "--lib",
            "job_store::tests::issued_worker_source_refuses_same_path_replacement_and_never_renews_it",
            "--", "--exact",
        ])

    def test_bounded_source_and_actual_retained_receipt_have_distinct_lanes(self):
        for lane, package, name in [
            ("bounded-source-reader", "harw-job-store", "tests::bounded_source_reads_charge_actual_bytes_and_refuse_changed_or_oversized_records"),
            ("bounded-retained-verifier", "harw-plan-bridge", "verify_exec::tests::fenced_process_exit_binds_input_attempt_and_step_for_both_verdicts"),
        ]:
            self.assertEqual(command_for(lane, True), [
                "cargo", "test", "--locked", "--offline", "-p", package, "--lib",
                name, "--", "--exact",
            ])

    def test_other_module_same_basename_is_not_proof(self):
        ev = self.evidence(["running 1 test", "test unrelated::tests::fixture ... ok",
            "test result: ok. 1 passed; 0 failed; 0 ignored;"])
        self.assertEqual(ev.verdict(0), "not_verified")
        self.assertEqual(ev.named, [])

    def test_named_one_pass(self):
        ev = self.evidence(["running 1 test", "test native::tests::fixture ... ok",
            "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 200 filtered out; finished"])
        self.assertEqual(ev.verdict(0), "passed")

    def test_zero_wrong_ignored_multiple_not_pass(self):
        for lines in [
            ["running 0 tests", "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured;"],
            ["running 1 test", "test native::other_fixture ... ok", "test result: ok. 1 passed; 0 failed; 0 ignored;"],
            ["running 1 test", "test native::tests::fixture ... ignored", "test result: ok. 0 passed; 0 failed; 1 ignored;"],
            ["running 2 tests", "test native::tests::fixture ... ok", "test result: ok. 2 passed; 0 failed; 0 ignored;"],
        ]:
            self.assertEqual(self.evidence(lines).verdict(0), "not_verified")

    def test_failure_families(self):
        self.assertEqual(self.evidence(["error: could not compile harw-cli"]).verdict(101),
                         "compile_or_dependency_blocked")
        self.assertEqual(self.evidence(["running 1 test", "test native::tests::fixture ... FAILED",
            "test result: FAILED. 0 passed; 1 failed; 0 ignored;"]).verdict(101), "test_failed")

if __name__ == "__main__":
    unittest.main()
