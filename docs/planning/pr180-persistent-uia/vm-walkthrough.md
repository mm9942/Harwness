# Disposable Linux VM acceptance for AC-18–23

Reference source is `d7710ccabc77d078c08e0f8323969b16783b328b`, tree `9a2c22095959aeb164578f625e8d6b8d81f5250f`. This is a handoff for a future operator-run exercise. No VM cases are recorded as passed. See the [acceptance cases](20a-acceptance.md#ac-18) and the [D4/O10 source evidence](04c-dod-android-evidence.md#177-d4o10).

The repository has an installed [Freeze and early Thaw exercise](../../setup/dod.md#opt-in-escalator-setup-and-exercise), an ignored [native Netfilter fixture](../../../harw-dod/crates/harw-dod-nft/tests/kernel.rs), and source fixtures for the other controls. It has no single runner that joins the six cases. The installed exercise uses an independent human approver and a harmless local workload. The kernel fixture directly invokes the native backend and uses traffic confined to its private network namespace.

## Prepare and reset the VM

1. Start from a clean snapshot of a disposable systemd Linux VM. Use its console, test identities and a private fixture network. Keep production credentials, host mounts, provider keys and unrelated workloads out. Record the source commit/tree, package and prerequisite check results, kernel and boot identity. Use the same package and tree for each claimed case.
2. Run `make -C harw-dod stage-test` for the static packaging contract and `make -C harw-dod doctor` in the guest for prerequisites. Use the existing installed exercise for the exact package, cgroup v2, peer PID-file-descriptor support and Polkit setup. Start with privileged components disabled and record that baseline. For native network checks, follow the fixture's separate delegation and namespace requirements. For the required sandbox case record the guest's available enforcement dimensions.
3. Before any authorized effect, identify the disposable target by boot, cgroup path and directory inode, and independently check a separate control workload. Keep the fixture, independent approver and enforcement services in different cgroups. Retain the baseline state, expected scope, owner epoch and any workload identifiers. Use a fresh fixture or restore the clean snapshot before unrelated repetitions and negative cases.
4. After the exercise, withdraw new proposals using the documented Escalator teardown. Keep Warden available until exact holds have settled through their normal release path and the fixture is independently confirmed unfrozen. Confirm the fixture rule is gone where applicable, the control workload is unchanged, and the fixture cgroup has no remaining workload. Export only the bounded record described below. Stop the fixture, remove test-specific configuration as directed by the setup guide, and restore the clean snapshot. If state or cleanup cannot be verified, record it as unresolved and discard the guest. Keep ambiguous acknowledgements for reconciliation. Avoid clearing unrelated rules or issuing a generic resume as cleanup.

For client evidence, record the [gateway's Owner selection](../../../harw-cli/src/runtime_gateway.rs) and the [mounted read, Inbox and answer capabilities](../../../harw-cli/src/session_serve_remote.rs). The [original local Owner setup](../dod-onion-terminal/07-dod-watch-deployment.md#explicit-opt-in) specifies a non-root gateway. With `HARW_DOD_OWNER_CONFIG`, the [separate service](../../../deploy/owner-profile/harw-dod-owner.service) runs as a dedicated non-root user in notify mode, while [its socket contract](../../../harw-runtime/src/dod_watch/owner.rs) requires a root gateway. Record an incompatible pairing as blocked. Keep the approved accounts and socket permissions intact. A read-only snapshot can succeed without an Owner. The [notify route](../../../harw-runtime/src/dod_watch.rs) creates no new answerable questions, so the [M3 race](04c-dod-android-evidence.md#179-m1m8) needs a current, independently verified pending ticket.

## Existing fixture entry points

These commands are for the future acceptance runner from an exact, clean candidate checkout with dependencies already available offline. The source fixtures and the native kernel subtest are distinct evidence.

```sh
cargo test --locked --offline -p harw-warden test_production_warden_freezes_a_fixture_cgroup_after_inode_check
cargo test --locked --offline -p harw-warden test_production_executor_refuses_a_cgroup_recreated_at_the_signed_path
cargo test --locked --offline -p harw-warden test_warden_isolates_and_lifts_through_the_backend
cargo test --locked --offline -p harw-warden test_native_network_policy_requires_no_exec_or_path_allowance
cargo test --locked --offline -p harw-dod-warden test_kill_and_isolate_without_irreversible_ack_are_refused
cargo test --locked --offline -p harw-dod-warden test_hold_expiry_thaws_but_never_lifts_isolation
cargo test --locked --offline -p harw-dod-warden test_holds_survive_restart_and_become_due
cargo test --locked --offline -p harw-dod-warden test_early_thaw_releases_exact_durable_freeze_after_warden_restart
cargo test --locked --offline -p harw-tool-job a_warden_freeze_after_suspend_is_not_lifted_by_resume
cargo test --locked --offline -p harw-ops current_dimensions_and_launch_reports_keep_independent_meanings
cargo test --locked --offline -p harw-ops archived_freeze_outcome_does_not_assert_current_kernel_state
cargo test --locked --offline -p harw-job-exec --test trampoline test_read_only_analysis_denies_workspace_writes_when_landlock_enforces
cargo test --locked --offline -p harw-job-exec --test trampoline test_required_requirement_refuses_before_exec
cargo test --locked --offline -p harw-escalator only_live_exact_approved_subject_and_target_can_commit
cargo test --locked --offline -p harw-warden test_valid_request_reaches_the_warden_and_replay_is_refused
cargo test --locked --offline -p harw-ops only_current_grant_and_exact_verified_occurrence_produce_observation
```

For the native AC-19 subtest, the repository build selector is `cargo test --locked --offline -p harw-dod-nft --test kernel --no-run`. Set `kernel_test_bin` to the exact compiled test binary and `fixture_cgroup` to the absolute path of the dedicated current `harw-dod-*` leaf. Run only inside the disposable VM, as required by the [fixture](../../../harw-dod/crates/harw-dod-nft/tests/kernel.rs). The fixture creates its own child cgroup, restarts in a new network namespace and refuses a mismatched delegation.

```sh
HARW_DOD_NFT_TEST_DELEGATION="$fixture_cgroup" "$kernel_test_bin" test_real_kernel_isolates_and_releases_a_temporary_cgroup --exact --ignored --test-threads=1
```

Check that each selected test actually ran. Record test selection, ignored count, kernel support and enforcement branch. In particular, the read-only trampoline test can pass with a permitted write when Landlock is unsupported. Its separate required-mode fixture expects refusal before execution and absence of the canary marker.

## Case checklist

| Case | What can be exercised now | Remaining gate and expected evidence |
| --- | --- | --- |
| [AC-18](20a-acceptance.md#ac-18) · Observed freeze | Run the installed Freeze exercise. Cancel the independent review first, then use a fresh, exact approval. The production-factory source test writes a temporary fixture file and covers wrong or replaced inode without requiring the freezer. | Record the original finding, displayed target/digest and authorization result, Warden request/ledger correlation, the independent kernel `cgroup.events` state and workload pause. The control workload must continue. A changed inode, wrong target or invalid authorization must produce no successful action. On expiry or separate authorized Thaw, record independent release and absence of a stale owned hold. |
| [AC-19](20a-acceptance.md#ac-19) · Network enforcement | The isolated native fixture checks delivered traffic before, denied input/output after, unaffected control traffic and restoration after release. The [Warden call fixture](../../../harw-dod/crates/harw-warden/src/isolation.rs) injects a recording backend. The [production factory fixture](../../../harw-dod/crates/harw-warden/src/warden_factory.rs) checks native construction and sandbox requirements. | The installed Escalator currently offers Freeze and opt-in early Thaw. An independently reviewed provisioning and authorized requester for the production Warden network action is still needed. Record actual target, both expected rule directions and generation, representative blocked and unaffected traffic, and scoped release after independent readback. Missing backend, wrong rule, changed target or uncertain readback yields failed, partial or unknown coverage. An exact rule observation covers that rule, while table-absence evidence is a separate release check. |
| [AC-20](20a-acceptance.md#ac-20) · Resume and restart | The Warden fixture retains the hold after its restart and requires exact release. The Job fixture protects a Warden freeze from ordinary resume. | The installed standalone sleep fixture is insufficient for this case. Use the same exact managed job cgroup across the Warden hold, a normal job resume attempt and a job-coordinator restart. Record the hold, independently observed freezer state and denied or ineffective resume before and after restart. Wrong hold, expired or job-only approval leaves containment intact. End with the separately authorized Warden release and verify the effect. |
| [AC-21](20a-acceptance.md#ac-21) · Partial reporting | The read-only containment projection covers exact case/node/epoch/time, requested freeze versus observation, directional rules and launch-reported filesystem protection. The client fixtures cover DoD status and verified defense audit rows. | A joined live VM observation to typed output and Android/TUI rendering is still required. Capture one observed dimension and one explicitly unavailable or partial dimension. Compare identities and freshness across source, transport and display. A historical receipt, missing sample, expired record, changed source or unverifiable target cannot establish current containment. Record IPC and device access as unknown absent independent evidence. |
| [AC-22](20a-acceptance.md#ac-22) · Required analysis sandbox | The trampoline fixtures exercise conditional read-only enforcement and a distinct required-mode refusal before executing a harmless marker. Ordinary scoped WorkDriver/cycle launch is a separate path. | The repository does not supply the joined, issued incident-analysis job for this acceptance. Require an owner-reviewed read-only synthetic canary manifest, pinned scope and required enforcement in the actual launcher. Record the allowed read and independent denials of unrelated evidence, workspace writes, network use and privilege change. Missing enforcement or a changed evidence root must produce refusal before execution. Use only benign synthetic data. |
| [AC-23](20a-acceptance.md#ac-23) · Independent approvals | The installed exercise walks through human confirmation for Freeze and optional early Thaw. Escalator/Warden fixtures cover distinct principals, exact digest/target, expiry and nonce replay. The optional DoD assignment fixture projects exact verified observations under a live read grant. | A live optional UIA proposal-to-independent-approval handoff remains open. Before human approval, require zero privileged effects and a bounded proposal for the exact fixture. Record one resulting action only after the separate reviewer authorizes it. Refuse UIA self-approval, reused or expired proofs, changed payload, wrong actor and ordinary job approval presented as Warden authority. Keep mandatory reports independent and avoid enabling unattended actions. |

### Independent releases and acknowledgments

For [D4/O10](../dod-onion-terminal/01-dod.md#d4-defense), the [Warden fixtures](../../../harw-dod/crates/harw-dod-warden/src/warden.rs) record calls. Keep the following live checks open until the separately reviewed requester and policy cover each action.

- Use an initially running disposable target with no other holds. Confirm Freeze and network isolation on that target. Exercise timed expiry and separately authorized early Thaw in distinct runs. After each, verify execution resumes while the network rules and their tested effect persist. Require a separate authorized `LiftIsolation` before recording network release.
- For `IsolateNetwork` and `KillProcessTree`, require refusal with zero effect when the action-specific irreversible acknowledgment is absent. Record scope and approval separately for each. The installed Freeze and Thaw exercise cannot establish these results.

## Retain the acceptance record

For each case, record the candidate commit/tree, installed artifact digest, guest kernel/boot, selected fixture and scope, and the timestamps of proposal, human decision, effect observation and reset. Link the bounded finding or job reference, exact Warden authorization and durable receipt identifiers, and independent kernel observation as distinct entries. Mark each row **passed**, **failed**, **blocked**, or **not run** for that exact environment and state why. A permitted timeout, skipped fixture, authorization acknowledgment or historical audit alone leaves the live gate open.

The human-reviewed report should identify what was independently observed, what remains partial or unknown, and the pending release decision. Keep source identity, target correlation and observation time with each claim. Export only approved summaries, bounded synthetic metadata, and digest references. Keep credentials, raw private evidence and unrestricted journals in the guest.
