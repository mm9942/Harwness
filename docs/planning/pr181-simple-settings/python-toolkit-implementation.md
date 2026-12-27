# S8 — Structured Python toolkit Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: use superpowers:subagent-driven-development
> or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox
> syntax. This document remains **PLANNED ONLY** in draft PR #181; do not begin code or
> merge without owner direction. Rebase after #180 and revalidate source paths first.
> The owner requested this separate plan on 24 December 2026.

**Goal:** Give agents a typed, composable internal Python toolkit with meaningful approvals
and Workbench-owned plans executed by the existing managed Job System.

**Architecture:** Pure typed IR/Builder and one macro-defined operation catalog, a
stateful py3 provider wired into the existing registry, Workbench and approval
paths, and an isolated worker with optional CPython/PyO3/async adapter. Job
identity, lifecycle, resources, cancellation, events and receipts remain Harw's.

**Tech stack:** Rust safe first-party code, existing workspace serde/Tokio/jobs/
authority/macros/knowledge/CLI/TUI; separately packaged CPython, optional matched
PyO3 + pyo3-async-runtimes Tokio backend (Tokio feature), vetted Python package tooling.
**Spec:** [python-toolkit.md](python-toolkit.md).
**Baseline:** dev 60d06a42fc31d2f1d3f497e2be05458fea0bdb5f source inspected only.
**Branch:** feature/pr181-simple-settings; add to existing scope without overwriting S1–S7.
S7 uses J–P; S8 uses Q–AB. No automatic rebase or execution is authorized by this plan.

## Global constraints

- Existing native FS, Explorer, Git, deps, MCP, shell/job.start remain working; no
  second policy store, scheduler, job lifecycle, transport, or agent authority.
- All new process effects run via existing job boundary; required sandbox, explicit
  scopes, no host fallback, no direct agent Coordinator or shell string invocation.
- Schema generation, compiled static operation catalog and Builder must remain
  one source of truth; dynamic packages are not statically trusted.
- Exact frozen inputs/environment/adapter/operation/effects and caller identity bind
  review; recheck current authority before dispatch and publication.
- Workbench records are scoped, revisioned and durable; live Python and Tokio
  handles never serialized; retry uses existing receipts and verified state.
- CPython/native code only in isolated optional worker; no default dependency
  on PyO3 or libpython from host, SDK, mobile, compiler or DoD/Warden.
- No production code, package install, build, live test, rebase or merge as part
  of documenting S8. Keep first-party unsafe_code = "forbid".
- Default limits fail closed; first backend must report sufficient isolation,
  Linux-first, verified Darwin capability only, no false Android/Windows parity.
- Proposed file names/interfaces here are a plan; Q confirms exact existing
  APIs. Preserve semantics and adapt names on the rebase in the ledger.
- Test commands below are implementation targets, not already-run commands.
  Each task: add test, run red for intended reason, implement smallest complete
  slice, run green, review diff and commit only task-related files.

## Review focus (and owning tests)

1. Mutating a frozen input, adapter or environment between review and dispatch → refuse (U/V).
2. Duplicate submit or lost publish receipt across reconnect, process or host restart → original receipt or explicit unknown, no twice-run effect (V/X).
3. Unknown dynamic function, import-time code, malicious file/archive/link or wheel → no false read-only, scoped process, reject traversal (T/Y/Z).
4. Nested task and blocking extension ignores cooperative cancellation → bounded job shutdown and process-tree cleanup (W/X).
5. Shared object, same output, or competing environment mutations → no data race or widened permission (S/W/Y).
6. Legacy client reattach and limited agent roles → no ambiguous approval or privilege widening (V/AA).

## Dependency and delivery ledger

| Package | Deliverable | Depends on | Status |
|---|---|---|---|
| Q | Rebase review, architecture and capability contracts | #180 merged; explicit execution direction | Planned |
| R | Pure IR, value types, canonical digest and validator | Q | Planned |
| S | Macro-generated operations + fluent Rust/model builders | R | Planned |
| T | Workbench draft/freeze/artifact store + scoped provider/discovery | R, S | Planned |
| U | Review renderer, exact approval binding, registry/authority | T | Planned |
| V | Typed launch through existing Job System, single end-to-end CSV slice | U | Planned |
| W | PyO3 + asyncio/Tokio worker, bounded concurrency | V | Planned |
| X | Receipt/recovery/cancellation/atomic publish and maintenance tests | V, W | Planned |
| Y | Interpreter/venv/pip revision lifecycle, package provenance | V | Planned |
| Z | Dynamic discovery and script path; optional live interpreter | W, X, Y | Planned |
| AA | CLI/TUI/SDK/user-visible Workbench, registry/profile compatibility | V, X, Y | Planned |
| AB | Additional semantic adapters, performance and release gates | Z, AA | Planned |

Q–V are the initial working vertical slice, not all S8 features.
Y can be built independently of asyncio after V; no dependency mutation in V.
Q–AB do not require S7's separate authority or an implemented S6 agent editor.
Before combining changes with S1–S7, coordinate touching shared registry,
approval UI, Cargo manifests and job wiring. Do not duplicate simultaneous changes.

## Task Q — Rebase review and ownership contracts

**Files:** update the S8 design and this ledger; inspect, do not gratuitously modify:
root Cargo.toml/Cargo.lock; harw-macros/src/{lib,tool,schema}.rs; harw-tools/src/
{provider_macro,executor}.rs; harw-knowledge/src/workbench.rs;
harw-registry-defaults/src/{profile,authority,capability_catalog,workbench_tools}.rs;
harw-command/src/port.rs; harw-tool-job/src/{launcher,manager,tools}.rs;
harw-job-runtime/src/coordinator/runner.rs; harw-runtime/src/{assembly,children,job_wiring,auto_classifier,permission_rules}.rs;
harw-protocol/src/approvals.rs; harw-session-host/src/durable_approvals.rs;
harw-tui/src/{workbench_pane,history_cell}.rs; current actual approval render paths;
existing architecture gates and test suites. Find all reverse consumers and feature
edges rather than relying on filenames alone.

- [ ] With authorization to start, rebase #181 onto then-current dev and pin SHA;
  compute cargo metadata graph and default/no-feature trees for host, compiler,
  SDK, mobile and DoD/Warden. Inventory exact command-port seam, actual sandbox
  reports, workspace access and approval binding.
- [ ] Define shared boundary contracts: no generic job dependency on Python,
  optional worker packaging, typed artifact store/service port use, host approval
  and job composition ownership.
- [ ] Snapshot existing baseline tests, architecture gates and no Python availability
  behavior (including no interpreter found).
- [ ] Record all discrepancies, exact CI commands/platform/toolchain and
  resolved paths in ledger. Gate: no premature crate implementation before review.

## Task R — Pure IR, validation and typed values

**Files (new):** harw-python-core/{Cargo.toml,src/lib.rs,src/ids.rs,src/value.rs,
src/ir.rs,src/validate.rs,src/digest.rs,tests/ir_contract.rs};
modify root Cargo.toml workspace membership.

**Produces:** PyPlanDraft, PyNode, OperationId/version, ValueRef, FileRef,
ArtifactRef, EnvRevisionId, PlanDigest, LiveObjectId, EffectTemplate,
ExecutionBounds, OperationCatalog interface; validate(draft, &catalog, &bounds)
→ Result<CheckedDraft, PyError>. CheckedDraft carries no authority.
freeze(checked, ResolvedBindings) → Result<FrozenPlan, PyError> produces canonical
digest for versioned IR including resolved identities/effects. Model wire and
Rust builder use same checked draft.

- [ ] Write tests in ir_contract.rs: rejects_unknown_schema_and_fields,
  rejects_duplicate_step_missing_input_cycle_and_bad_types, rejects_unbounded_graph,
  rejects_duplicate_output_and_invalid_path, canonical_digest_is_stable,
  every_execution_relevant_change_changes_digest.
  Include content-only input change, adapter/env revisions, network and bounds,
  ordering of semantic map fields, invalid Unicode/path traversal and nonfinite numbers.
- [ ] Run cargo test -p harw-python-core --test ir_contract; red.
- [ ] Implement closed tagged enums, versioned schema and bounded validation
  independent of CPython. Canonical encoding/digest domain explicit;
  never use Display strings as identity. Define safe path request separate
  from resolved handle; allocator and authority kept outside.
- [ ] Run same tests + cargo test -p harw-python-core; assert compile without PyO3
  or async runtime dependencies. Commit scope only.

## Task S — Macro-generated operation catalog and Builder

**Files:** harw-macros/src/py_operation.rs (new), harw-macros/src/lib.rs;
existing schema/helper/macro tests; harw-python-core/src/{builder,operation,expr}.rs
(new), tests/operation_contract.rs, tests/builder_contract.rs. Add first-party
semantic CSV operations: LoadCsv, Filter Eq, GroupSum, ExportCsv with version 1.

**Consumes:** R types and catalog interface.
**Produces:** py_operation! declaration lowers to OperationDescriptor, typed
Builder method, PyNode constructor and dispatch key, schema, effect template,
concurrency declaration. Builder.finish/build → Result<PyPlanDraft, PyError>;
model JSON decoding calls same operation constructors and validator. No Python
dependency on macro crate; actual dispatch adapter registered separately.

- [ ] Macro compile tests: reject_duplicate_operation_ids_in_declaration,
  reject_missing_effects_and_concurrency, reject_unsupported_argument_schema.
  Registry test rejects duplicate names across assembled catalogs. Golden test
  checks generated strict schema/version, receiver and result, effect/concurrency
  metadata and dispatch key. No default ReadArtifact/parallel_safe.
- [ ] Builder tests: typed_and_wire_csv_plans_lower_identically,
  filter_predicate_is_data_not_eval, building_does_not_execute, invalid_output_use
  rejected statically where typed and at runtime for wire; same effect metadata from
  both forms. Independent read-only transforms allowed only after instance-level
  conflict check; shared output not safe by macro declaration.
- [ ] Run cargo test -p harw-macros and cargo test -p harw-python-core --test
  operation_contract --test builder_contract; red.
- [ ] Implement single declarative registration and generated builders. Preserve
  existing Tool/operation/provider macro semantics; schema complexity explicit.
  Add compile-fail tests in current macro test harness, no new framework if not needed.
- [ ] Run tests green, default build and feature graph check. Review generated
  expansion for one source of truth and no grant creation; commit.

## Task T — Workbench scope and stateful tool provider

**Files:** harw-knowledge/src/workbench/python.rs or a composition-owned
typed sidecar implementation identified in Q; harw-knowledge/src/workbench.rs;
harw-tool-python/{Cargo.toml,src/lib.rs,src/provider.rs,src/plan.rs,src/ports.rs,
src/result.rs,tests/provider_contract.rs,tests/workbench_contract.rs};
harw-registry-defaults/src/{profile,tool_index}.rs, harw-runtime/src/assembly.rs.
Use tool_provider! state or impl-for form. Draft-only feature until V.

**Consumes:** R/S pure IR and descriptor catalog.
**Produces:** WorkbenchPyStore trait with create(scope, draft), edit(scope, id,
expected_revision, draft), freeze(scope, id, revision, resolved), get_frozen(scope,id,digest),
link_job(scope, plan_digest, job_ref), publish_receipt(scope, job_ref, manifest).
Exact scope comes from trusted session/project binding. Implement with
atomic filesystem/database primitives and revision CAS; no locks held during jobs.
PyServices holds injected Workbench/Environment/Job ports. py3.plan and metadata
discovery are actual typed tools; unavailable exec must not be advertised as working.

- [ ] Add tests: two_sessions_cannot_read_each_others_plan, share_does_not_grant_exec,
  concurrent_edit_is_cas_conflict, frozen_plan_immutable, no_plain_markdown_execution,
  result_pagination_bounded, frozen_plan_survives_reload, no_python_reference_in_recall.
  Assert provider advertises/retrieves only configured operations and strict schemas.
  Ensure no-tools and restricted UIA profiles still have no py3 process capability.
- [ ] Run package test targets red.
- [ ] Implement trusted binding, durable file format/journal and scoped provider;
  existing Workbench notify event refresh after commit, compact context pointer
  only; no direct access to private knowledge store from worker.
- [ ] Run cargo test -p harw-tool-python -p harw-knowledge and registry provider
  golden tests; commit. No execution before U/V.

## Task U — Server-rendered effect preview, approval and permission integration

**Files:** harw-tool-python/src/{effects,review}.rs; harw-registry-defaults/src/
{authority,profile,capability_catalog}.rs; harw-runtime/src/{approval,auto_classifier,
permission_rules,children}.rs; harw-protocol/src/approvals.rs and
harw-session-host/src/durable_approvals.rs only if needed for compatible typed binding;
tests/review_contract.rs + existing approval/role tests.

**Consumes:** immutable FrozenPlan from T. **Produces:** EffectScope with
canonical read/write artifact handles, optional egress, sandbox dimensions,
effective resource limits and opaque effect marker; AdmissionPreview (human
summary, detailed plan ref, digest), an admitted token/record scoped to exact
actor/session/tenant/call and plan, revalidated by trusted host at dispatch.

- [ ] Golden fixture for paid-only CSV: reads orders.csv exact revision,
  no source overwrite, writes summary.csv, network off, resolved env/adapter,
  limits. Assert summary recomputed on server not agent text.
- [ ] Tests: reject_readonly_agent_exec, reject_write_or_net_without_right,
  deny_broad_dynamic_claim_of_readonly, deny_after_expiry_revocation_or_scope_change,
  deny_replaced_input_after_approval, deny_env_adapter_output_or_effect_swap,
  same_review_after_reattach, reject_unsupported_client_opaque_fallback.
  Existing shell/policy matrix unchanged. Do not trust ActivityDescriptor.
- [ ] Run relevant python provider, runtime approval, protocol/session-host tests red.
- [ ] Add effect-aware admission/classifier and permission mapping with dynamic
  instance scope: static one-per-tool permission is a minimum, not the complete
  effect check. Use existing DynamicTool approval/rules and immutable binding;
  separate prepare/resolve/install/process gates. No blanket name-based Python allow.
- [ ] Run tests green including regression for deny/ask/full modes and
  root/child/grant/share boundaries; no increase of default rights. Commit.

## Task V — First supervised typed launch and TUI proof

**Files:** harw-python-runtime/{Cargo.toml,src/lib.rs,src/backend.rs,src/receipt.rs};
harw-python-worker/{Cargo.toml,src/main.rs,src/adapter.rs,tests/fixture.rs};
harw-tool-python/src/exec.rs; harw-runtime/src/{job_wiring,assembly}.rs;
typed command-port / harw-tool-job manager integration files verified in Q;
harw-cli/src concrete adapter, harw-tui approval and Jobs paths identified in Q;
tests/python_csv_e2e.rs under owning composition crate. Use installed, explicitly
selected CPython backend with standard-library CSV adapter and pinned interpreter
identity for this first proof. Neither pip nor PyO3 is required for V.

**Consumes:** U admitted immutable plan; T workbench port; R/S operations.
**Produces:** PythonJobPort::submit(admitted) → Future<Result<PyJobRef, PyError>>;
PyJobRef is scope-bound current job ID/receipt; existing job runtime owns live handles.
Backend consumes typed worker request, returns bounded typed step outputs, error and
artifact manifest. Submit goes via trusted typed command request/job_spec/managed job
seam; no /bin/sh, no unmanaged process. Preserve existing job owner/origin/capacity.

- [ ] Fixture orders.csv rows: customer Ada paid 10, Ada unpaid 90, Ada paid 5,
  Ben paid 7. Expected summary exact normalized CSV: customer,total newline Ada,15
  newline Ben,7; source unchanged. One approval and one managed job/attempt;
  typed and model built plans have identical digest. Use synthetic data only.
- [ ] Integration tests: one_review_one_job_one_result, no_shell_launch,
  worker_cannot_write_source_or_outside_stage, network_denied,
  missing_required_sandbox_refuses_before_launch, invalid_or_missing_interpreter_refuses,
  duplicate_submit_does_not_spawn_again, reattach_receipt_and_output.
- [ ] Run composition python_csv_e2e target red. If sandbox backend unavailable,
  unit tests may pass separately but real isolation integration remains not accepted.
- [ ] Implement worker protocol, bounded JSON/typed artifacts, job adapter/receipt
  tracking and server-authoritative concise TUI approval + expanded detail.
  Required sandbox actual report, exact program/argv/env and staged outputs.
  No shell exec fallback, no approval bypass. Ensure job events match existing UI.
- [ ] Run test target on supported Linux sandbox + current job/sandbox/FS tests;
  manually inspect exact real TUI fixture approved through normal owner flow
  (no blanket permissions). Check status/logs/stop and 80×24 rendering.
  Do not claim physical phone evidence. Commit only V.

## Task W — Isolated PyO3 + asyncio/Tokio worker and concurrency

**Files:** harw-python-worker/{Cargo.toml,src/pyo3_backend.rs,src/async_bridge.rs,
src/supervisor.rs,src/graph.rs,tests/async_contract.rs};
harw-python-runtime/src/{backend,receipt}.rs; optional worker packaging configuration.
Pin compatible pyo3 / pyo3-async-runtimes versions after actual matrix test, with minimal
features, no FFI or PyO3 dependency in default host. Use optional worker feature.

**Produces:** worker-internal run_step(ValidatedNode) -> Future<Result<PyValue, PyError>>;
spawn_owned may return JoinHandle<Result<PyValue, PyError>> only to supervisor;
JoinSet/bounded semaphore for runnable nodes. into_future / future_into_py handles
explicit event-loop context. Pure Rust JobRef remains external.

- [ ] Tests: python_awaitable_to_rust_and_rust_to_python, loop_context_isolation,
  independent_steps_overlap_under_cap, dependent_step_waits, shared_mutable_ref_serialized,
  cross_process_ref_rejected, dropped_waiter_does_not_lose_supervised_result,
  python_exception_and_join_error_typed, blocking_io_does_not_stall_scheduler,
  duplicate_completion_rejected. Dynamic unknown effects never assumed independent.
- [ ] Run optional feature tests red; choose actual ABI/platform versions, record lock
  and SBOM/feature tree, no first-party unsafe or host linkage.
- [ ] Implement PyO3 optional backend + Tokio/asyncio bridge in worker, owned joins,
  reject incompatible ABI, explicit bounded blocking lane; cooperative cancellation
  not hard kill guarantee. No lock across unrelated await; bounded input/output.
- [ ] Run green under pinned interpreter and optional feature, GIL build first;
  optional free-threaded or subinterpreter only after compatibility and benchmark.
  Measure CPU/I/O separately; commit.

## Task X — Lifecycle, recovery, cancellation and artifact publication

**Files:** harw-python-runtime/src/{receipt,recovery,publish}.rs;
harw-tool-python/src/result.rs; Workbench sidecar and trusted job composition;
tests/python_job_recovery.rs in composition; worker/supervisor tests.

**Consumes:** job runtime receipts/claims, T immutable refs, V/W worker output.
**Produces:** idempotent reconciliation from Workbench pending link and exact job ID,
attempt-fenced publish, typed terminal outcomes, bounded cancellation path.

- [ ] Failure injection: crash before create, after job record before link, after
  worker output before publish, after publish before receipt; reconnect/reboot
  recovers original outcome or explicit unknown. Never blindly replay impure step.
  Cancel queued/async/blocking/native-hang, stop all children after grace and validate
  no lingering process/lease; dropped JoinHandle does not orphan task.
- [ ] Tests: stale_attempt_cannot_publish, output_commit_cas_conflict,
  invalid_or_oversize_manifest_rejected, partial_failure_outputs_not_committed,
  denied_after_revocation, retention_preserves_live_refs, quiesce_drain_existing_job.
- [ ] Run red; implement idempotent linking/publication and job-wide termination
  with original runtime's actual process identity and enforcement reports. Await
  outside store locks. Cancel pending, cooperative signal then managed hard stop.
- [ ] Run green with real sandbox/process tests and reattach fixture; commit.
  No separate daemon or secondary scheduler.

## Task Y — Interpreter, environment and dependency revisions

**Files:** harw-python-env/{Cargo.toml,src/lib.rs,src/interpreter.rs,src/manifest.rs,
src/lock.rs,src/materialize.rs,src/store.rs,tests/environment_contract.rs};
harw-tool-python/src/{venv,pip}.rs; composition port; host capability reporting.
**Produces:** InterpreterRef, EnvManifest {Python build, ABI, platform, resolver,
packages/transitive hashes, policy}, verified immutable EnvRevisionRef;
separate resolve/materialize/verify Jobs through V. Select exact interpreter
and revision at exec; no auto sync.

- [ ] Tests: externally_managed_system_untouched, untrusted_path_rejected,
  wrong_wheel_abi_or_digest_rejected, transitives_hash_required, registry
  policy_denies_unapproved_index, offline_exec_no_download_or_relock,
  malicious_wheel_traversal_and_link_rejected, concurrent_build_publication_cas,
  old_revision_usable_during_update, failed_install_never_activates,
  pinned_revision_not_deleted_while_job_or_approval_active. No plaintext secrets
  in trace, config, argv or execution env. Wheel-only first, build-from-source
  separately reviewed and not silently enabled.
- [ ] Run red; implement discovery with supervised probe, strict manifest,
  authorized acquisition/materialization into staging and verification/atomic publish.
  Use explicit venv interpreter not source or shell. Package resolution/download
  and import/install are executable effects; no global pip. Record SBOM/provenance.
- [ ] Run green with local synthetic wheel repository, no public unknown packages;
  test missing interpreter/ABI unsupported/limited-network and precise refusal.
  Commit.

## Task Z — Generic package calls, source discovery and script/live interpreter

**Files:** harw-python-core/src/dynamic.rs; harw-tool-python/src/{source,script,intrp}.rs;
harw-python-worker/src/{dynamic,interactive}.rs; tests/dynamic_contract.rs;
scope/auth/registry wiring. Live optional behind explicit capability.

- [ ] Static discovery tests: metadata/stub read no import, huge metadata bounded,
  source path scope preserved, unknown member and dynamic code visibly unknown.
  Live inspection import side effect requires separate admitted job.
- [ ] Script tests: .py digest/version and args bound; no shell expansion;
  arbitrary-effect summary honest; altered content denied; narrower scope preserved;
  unsupported containment refused. No raw string eval in semantic expression.
- [ ] Optional interpreter tests: wrong session/tenant/env/attempt handle denied,
  object invalidated after process death or close, TTL and quotas enforced,
  no reconstruction without pure recipe, revoke cancels subsequent use,
  no implicit shared/global interpreter, closing joins and reaps.
- [ ] Run tests red, implement descriptor and typed invocation in isolated worker;
  distinguish pure data schema from executable discovery; return bounded refs and
  typed exceptions; no pickle/raw PyObject across IPC, no generic host callback,
  no connector token access. Implement optional live feature only with explicit
  capability and lifecycle review.
- [ ] Run unit + isolated native tests green; otherwise keep optional mode disabled.
  Commit.

## Task AA — Presentation, discovery, permissions and transport compatibility

**Files:** harw-tui/src/{workbench_pane,history_cell}.rs plus actual approval render
and Jobs view path identified in Q; harw-ops/src/workbench.rs;
harw-cli shared operations/commands; relevant harwness-sdk and protocol files;
role/profile/capability registry and golden snapshots; optional Android/Web
presentation only if existing version/authority parity supports it.

- [ ] Tests: concise review 80×24 + expanded details, legacy clients cannot approve
  an ambiguous scope, reattach restores same immutable approval, job events identify
  origin and step, workbench result and job terminal state independently visible,
  structured errors distinguish invalid plan/import/ABI/denied/timeout/cancel/unknown,
  result cursor/paging/size bounds. Same semantics through Rust API/model/CLI/SDK;
  none for disabled backend or restricted role. No UIA baseline permission gain.
- [ ] Test cross-profile/session/tenant read and write grant, root/child admission,
  tool.index/discover exact active metadata, no huge operation-list prompt. Native
  tools unaffected; existing CLI scripts keep output.
- [ ] Run red; implement shared projections and capability negotiation, stable
  typed summary from server, no UI-specific authority or scheduler. Existing job
  stop/logs/status routes and Workbench event path reused.
- [ ] Run green on real TUI and CLI, SDK compatibility tests; verify supported
  Android/Web read-only/approval if offered. No claim mobile local Python.
  Commit.

## Task AB — Additional adapters, measured outcome, architecture/release gates

**Files:** first-party adapter crate/modules under worker/core (one module per
semantic family); macro registry declarations; fixture tests + benchmarks
in corresponding crates; docs/design and tool skill metadata/usage docs.
Prioritize Text/JSON/CSV and archive manifest, followed by XLSX/Document/Image/
Source/Graph only according to usage and policy. The native Harw tools remain
preferred for existing capabilities. Each adapter registered through py_operation!
rather than hand-writing duplicate schemas or a new Python DSL.

- [ ] Per adapter add golden fixture, typed Builder vs model equivalence, valid
  output/digest, malformed/oversize input, error and permission tests. Add
  decompression bomb, image pixel limits, parser overflow, empty/null and numeric
  edge cases as appropriate. Artifact results not arbitrary code.
- [ ] Benchmark fixed suite against current shell/script/native-tool routes:
  total schema + calls + results tokens, number of turns, p50/p95 latency,
  cold/warm imports, throughput and peak RSS under caps, cancellation and
  approval readability. Same inputs/output semantics and policy; report actual
  measurements with SHA and environment. No predicted speedup presented as fact.
- [ ] Run focused crate tests, cargo fmt --all -- --check, cargo clippy for
  affected crates/features, cargo test for corresponding scope; then existing
  repository CI/architecture guards in exact commands recorded by Q. Inspect
  default build, optional worker ABI and dependency graph; no Python path into
  main/core/compiler/SDK/DoD/Warden. Check licenses, native transitive unsafe
  boundary, package provenance and version lock. Real Linux untrusted worker
  proof, Darwin reported supported or explicitly unavailable.
- [ ] Validate non-regression for shell/FS/Explorer/deps/Git/MCP, approvals,
  job limits, work driver, no default role changes, existing TUI/CLI.
  Document accepted code vs tests actually executed vs outstanding gaps.
  Only after owner-directed review consider release/merge.

## Acceptance matrix

| Gate | Expected proof | Package |
|---|---|---|
| Single source macro → Builder → IR → tool/schema | generated catalog and typed/wire digest equivalence, invalid declaration red | R,S |
| Human informed decision | exact finite summary plus expandable plan; no stale approval or opaque downgrade | U,V,AA |
| Job ownership | exactly one managed attempt/receipt, existing logs/status/cancel, no shell path | V,X |
| Real isolation | unapproved write/network/host denied, required report or fail closed | V,X,Y,Z |
| Workbench scope | versioned drafts, frozen plan, authorized refs and reconciliation | T,X |
| Async | correct event-loop context, bounded concurrency, owned join, blocking cancellation and cleanup | W,X |
| Immutable environment | lock, hashes, executable/ABI identity, no sync at exec, update pin | Y |
| Generic escape path | static discovery vs executed import, exact scripts, scoped live handles optional | Z |
| No exposure drift | registry/roles, discovery, TUI/SDK and client capability behavior | U,AA |
| Performance and release proof | measured output/cost/latency, architecture gates and regression suite | AB |

All boxes are unchecked: this is an implementation plan, not a result or an
acceptance claim. The first concrete success is the readable, actually enforced
CSV approval, not a giant Python package list.
