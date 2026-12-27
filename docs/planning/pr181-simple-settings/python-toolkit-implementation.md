# S8 — Structured Python toolkit Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: use superpowers:subagent-driven-development
> or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox
> syntax. The owner requested this separate plan on 24 December 2026 and has since released
> the build: #180 is merged. Q is reviewed below, R is done, S is done except for the macro, T to AB are not started.
> Merging still needs owner direction.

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
**Baseline:** dev 60d06a42fc31d2f1d3f497e2be05458fea0bdb5f source inspected only;
revalidated by Q at ff84666646a435c1dfa7e832a13ab354bf30aade.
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
| Q | Rebase review, architecture and capability contracts | #180 merged; explicit execution direction | Reviewed; baseline test snapshot open |
| R | Pure IR, value types, canonical digest and validator | Q | Done |
| S | Macro-generated operations + fluent Rust/model builders | R | Operations, catalog and builder done; `py_operation!` open |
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
- [x] Define shared boundary contracts: no generic job dependency on Python,
  optional worker packaging, typed artifact store/service port use, host approval
  and job composition ownership.
- [ ] Snapshot existing baseline tests, architecture gates and no Python availability
  behavior (including no interpreter found).
- [x] Record all discrepancies, exact CI commands/platform/toolchain and
  resolved paths in ledger. Gate: no premature crate implementation before review.

### Task Q results — seam review at ff8466664

Reviewed on 27 December 2026 against `coop/harwness-next` at
ff84666646a435c1dfa7e832a13ab354bf30aade. The old design baseline 60d06a42 is an
ancestor of that commit. Everything below comes from reading source, `cargo tree`,
`cargo metadata` and the repository gates. No test suite was run for this review.
Line numbers refer to ff8466664.

#### Section 2 of the design, row by row

"Holds" means true today. "Lines moved" means the cited code is at other lines than at
60d06a42. "Imprecise" means the design text already did not match the code at 60d06a42.
Nothing that section 2 names has been removed.

| Row | Result | Evidence and consequence |
|---|---|---|
| fs.edit and shell help | Holds | `harw-tool-fs/src/edit.rs:66-73` and `harw-tool-shell/src/exec.rs:2217`, `:2268`. The text names two reasons: such edits skip the workspace path checks and give no reviewable diff. |
| deps, explorer, fsread, gitread | Holds | Five `deps.*` tools (`harw-tool-deps/src/provider.rs:38`), four `explore.*` (`harw-tool-explorer/src/provider.rs:45`), sixteen `fsread.*` (`harw-tool-fsread/src/provider.rs:23`), six `git.*` (`harw-tool-gitread/src/tools.rs:710`; that crate has no `provider.rs`). "Low-token" is a design property: output is bounded, but no measurement was found. |
| harw-macros | Holds | `Tool` derive `harw-macros/src/lib.rs:166`, `#[tool]` `:329`, `#[operation]` `:548`, `permission_request!` `:1407`, `Redact` `:830`, `#[traced]` `:935`. Schema inference is in `harw-macros/src/schema.rs:22` and rejects every type except strings, numbers, bool, `Vec` and `Option` (`:69-74`). |
| tool_provider! and PlanToolProvider | Holds, imprecise | State form `harw-tools/src/provider_macro.rs:668`, `impl for` form `:706`, example `harw-tool-plan/src/provider.rs:140`. The `impl for` form takes an existing type and writes its `ToolProvider` implementation; it does not wrap an existing one, and it does not forward `model_tool_spec`. |
| Registry discovery | Imprecise, lines moved | `harw-registry-defaults/src/profile.rs:1113`. `tool.index` lists every tool the binary knows (`harw-ops/src/tool_index_op.rs:33`); only `tool.describe` and `tool.discover` follow the session catalog (`harw-core/src/turn_loop/discovery.rs:244`). Families exist only in the static index. Unknown roles and `NoTools` still get nothing (`profile.rs:2759`, `:2097`). |
| Workbench | Holds, lines moved | Scopes `harw-knowledge/src/workbench.rs:132`, lock `:89`, atomic replace `harw-knowledge/src/store.rs:437`, notifier `harw-registry-defaults/src/workbench_tools.rs:103`, mount `harw-runtime/src/assembly.rs:4362`. Model tools write the caller's session only; project scope is read-only for them and pins belong to the operator command (`harw-ops/src/workbench.rs:39`). There is no revision or compare-and-swap for writers and no share function. |
| JobSpec and command port | Holds | `harw-job-core/src/spec.rs:665`, `harw-command/src/port.rs:179`, `:213`, `:624`. Two properties the design might suggest do not exist: the port does not deduplicate by idempotency key (`port.rs:17-31`, `:1464`), and its answers carry no sandbox report (`:332`, `:391`). |
| job.start, launcher, manager | Holds, lines moved | `harw-tool-job/src/tools.rs:1098-1143`, `launcher.rs:78`; the start code is now `manager.rs:2218-2354`. Most of the change in `manager.rs` is record retention. `job.start` with `argv` still ends in a shell (`tools.rs:796`, `:874`). A typed seam below it already exists, see the interfaces. |
| Coordinator and job_wiring | Holds | `start_existing` `harw-job-runtime/src/coordinator/runner.rs:749` has callers only in tests; `start_reviewed_existing` `:766` has one production caller (`harw-runtime/src/deployment/cloud_compile_handoff/owner.rs:900`). Routing is at `harw-runtime/src/job_wiring.rs:195`. |
| Authority, mapping, prefilter | Holds, lines moved | `harw-authority/src/lib.rs:34` has eight permissions, the design names five. `tool_permission` is now `harw-registry-defaults/src/authority.rs:721` and returns one permission per name. The prefilter (`harw-runtime/src/auto_classifier.rs:324`) also checks top-level network arguments of all other tools (`:375`). Nothing knows `py3.*` yet. |
| Approval wire, durable approvals, activity | Holds, imprecise | `harw-protocol/src/approvals.rs:79`, `harw-session-store/src/approval.rs:95`, `harw-activity/src/descriptor.rs:114`. No record has a plan digest, so plan binding is still to be built. The server-side review text hook already exists: `harw-tools/src/executor.rs:395`, carried by `harw-session-driver/src/bridge.rs:3069`. |
| Paragraph below the table | Holds | Version 0.11.0 (`Cargo.toml:241`), no py3 provider, no PyO3 among the 805 packages of `cargo metadata --locked`. No test covers a Python flow. |

#### Exact interfaces for S to V

**Macros and schemas (S, T).** `py_operation!` needs a private module, a thin
`#[proc_macro]` entry and `syn::Error` diagnostics; `retention_classes!`
(`harw-macros/src/lib.rs:775`) is the closest pattern.
`action_variant_schema` (`harw-macros/src/warden_actions.rs:573`) is the closest
pattern for a strict tagged schema. Generated paths are plain text and resolve in the
calling crate. Emitting `::harw_tools` would pull a layer I crate into the pure core,
so the tool schema should stay optional, as `tool_schema` in `warden_actions!` does.
`#[derive(Tool)]` always yields `strict: false`; strict specs go through `schema_from`
or an explicit spec. New compile-fail cases start at number 48 in
`harw-macros/tests/compile_fail/`.

**Provider (T).**

```rust
pub trait ToolProvider: Send + Sync {
    fn tools(&self) -> Vec<ToolSpec>;
    fn model_tool_spec(&self, _name: &ToolName) -> Option<ToolSpec> { None }
    fn activation_name(&self, _name: &ToolName) -> Option<&str> { None }
    fn tool_source_is_current(&self) -> bool { true }
    fn executor(&self, name: &ToolName) -> Option<Arc<dyn ToolExecutor>>;
    fn parallel_safe(&self, _name: &ToolName) -> bool { false }
} // harw-extension-api/src/contributors.rs:91
```

No macro form supports a tool set that depends on runtime state. "Do not advertise
unavailable exec" therefore needs a second provider, conditional mounting or a
handwritten implementation.

**Workbench access (T).**

```rust
pub enum WorkbenchScope { Session(String), Project(String) } // harw-knowledge/src/workbench.rs:132
pub fn project_for_path(path: &Path) -> Option<Self>         // :222
pub fn workbench_dir(&self, scope_id: &str) -> PathBuf       // harw-knowledge/src/store.rs:159
pub fn acquire(lock_path: &Path) -> KnowledgeResult<Self>    // harw-knowledge/src/lock.rs:63, blocks up to 5 s
pub fn knowledge_store(&self) -> Option<&Arc<KnowledgeStore>> // harw-runtime/src/services.rs:843
```

The scope lock is private to `workbench.rs` and its child modules. The session scope
comes from the tool context (`harw-tools/src/executor.rs:279`), never from an argument.
`knowledge_store()` applies no profile filter; the mount has to gate itself, as
`workbench_allowed` does. A revision check can follow the personal notebook
(`harw-knowledge/src/workbench/assistant.rs:250`), without sharing its store.

**Typed command path with program and argv (V).**

```rust
pub fn new(program: impl Into<String>, cwd: impl Into<PathBuf>, timeout: Duration) -> Self // harw-command/src/port.rs:213
pub enum CommandSandbox { Host, Profile(SandboxProfileName, SandboxRequirement), Workspace(Box<WorkspaceSandbox>) } // :70
pub struct PreparedJob { pub command: TokioCommand, pub executed_on_host: bool, pub env_cleared: bool } // harw-tool-job/src/launcher.rs:46
pub struct PreparedLaunch { pub job: PreparedJob, pub warnings: Vec<String>, pub sandboxed: Option<SandboxedLaunch> } // :63
pub fn isolated_worker_launch(manager: &crate::JobManager, mut job: PreparedJob, workspace_root: &Path) -> Result<PreparedLaunch, String> // :262, Linux
pub async fn start_launch_with_origin(self: &Arc<Self>, request: StartRequest, launch: PreparedLaunch, origin: JobOrigin) -> Result<JobStatus, JobError> // manager.rs:2218
pub async fn start_piped_launch_with_origin(self: &Arc<Self>, request: StartRequest, launch: PreparedLaunch, max_line_bytes: usize, origin: JobOrigin) -> Result<PipedJob, JobError> // :2428
```

V needs a small typed request and launcher on this seam, not a second job path.
`JobLauncher` itself takes shell text and does not fit. The caller sets sandbox,
requirement, profile, limits, scope and a complete environment itself, and performs the
permission check before the start, as `job.start` does. `isolated_worker_launch` is the
closest precedent (caller: `harw-agent-runner/src/brokered_child.rs:485`), but it does not
fit a system Python: it has an empty write scope, passes no limits, and accepts only a
program that is an owner-private file (mode 0500) directly in its read-only workspace
(`harw-job-runtime/src/coordinator/linux.rs:721-750`). V needs its own launcher with a
cleared environment, no network, `Required` and a staging directory outside `/tmp`.

**Job manager and Coordinator (V).**

- The manager owns capacity, ids, logs, owner, origin and notifications. Its starts are
  always ephemeral, so the Coordinator record holds no job spec and cannot be started
  again. V chooses between the manager path with its own receipt, and a durable
  Coordinator record without the manager's owner and notification handling.
- The manager passes its own fixed deadline as the timeout (`manager.rs:790`, `:833`),
  which replaces `limits.wall_timeout` (`harw-command/src/port.rs:288`). V needs its own
  wall deadline.
- `start_reviewed_existing` runs a last review under the store lock before the claim and
  fits an approval that is bound to one exact job.
- The attempt id reaches the caller only through `StartedCommand.cgroup`, that is, only
  when a cgroup was created. A receipt cannot rely on it.
- With `[retention.job_logs]` set, directories of finished jobs are deleted
  (`manager.rs:1849`). X must keep results in a store of their own.
- Session jobs are opened for the TUI entry only (`harw-runtime/src/assembly.rs:3317`).
  V must state what happens in other entries. `JobManager::with_command_port`
  (`manager.rs:1637`) is the seam for fixtures.

**Sandbox reports (V).**

```rust
pub struct SandboxReport {
    pub filesystem: EnforcementState,
    pub network: EnforcementState,
    pub no_new_privs: EnforcementState,
    pub capabilities: EnforcementState,
    pub resource_limits: EnforcementState,
} // harw-job-core/src/enforcement.rs:50
pub fn satisfies(&self, requirement: SandboxRequirement) -> bool // :132
```

`Required` needs all five `Enforced`. The report of the trampoline backends exists only
after the job ended, in `JobResult.sandbox` (`runner.rs:226`); the start frame carries
`None` there. It does not reach the command port or the manager's records, so V has to
build that passage.

| Backend | Can it meet `Required` without network? |
|---|---|
| Bubblewrap alone | No. Filesystem is `Partial`; refused at `harw-job-runtime/src/coordinator/linux.rs:1671`. |
| Landlock trampoline | No. A restricted network is at best `Partial` (`harw-job-linux/src/sandbox.rs:400`). |
| Bubblewrap plus trampoline | Yes, with trusted bwrap, user namespaces, Landlock ABI 5 or later, `harw-job-exec`, and a plan directory outside `/tmp` (`harw-job-runtime/src/host.rs:563`, `:702`). |
| Darwin | No. Refused before the spawn (`harw-job-runtime/src/coordinator/darwin.rs:161`). |

Memory, pids and CPU job limits need a delegated cgroup v2 (`linux.rs:2256`).
Per-process limits (`harw-job-core/src/spec.rs:404`) do not. `requires_job_cgroup`
requires the no-network profile and an explicit, empty write scope; a missing or
non-empty scope is refused (`linux.rs:549-567`). Staged output files can use `Required`,
no network and a non-empty write scope without that flag.

**Interpreter and network access (Y).** The sandbox always binds `/usr`, `/bin`, `/lib`
and `/lib64` read-only (`harw-job-executor-bwrap/src/executor.rs:98`). `WorkspaceSandbox`
has no field for other read-only mounts, except the directories of a host `PATH` binding.
An environment outside those trees needs a new, typed mount. `with_proxy_relay`
(`executor.rs:187`) is called only in tests, so no limited network path exists yet.

**Approval binding (U).**

```rust
DynamicTool { turn_id: TurnId, tool_name: String, arguments: serde_json::Value } // harw-protocol/src/approvals.rs:79
pub struct ApprovalRecord { pub request: ItemId, pub session: SessionId, pub call_id: ToolCallId,
    pub actor: ApprovalActor, pub issued_at: Timestamp, pub tenant: Option<TenantId> } // harw-session-store/src/approval.rs:95
fn approval_question<'a>(&'a self, _call: &'a ToolCall) -> Option<ApprovalQuestionFuture<'a>> // harw-tools/src/executor.rs:395
```

`ApprovalRequest` denies unknown fields, so digest and effects travel inside
`arguments` and `summary`; a new field or kind would be unreadable for existing clients.
The stored record keeps the whole request as payload, so a digest in `arguments` is
stored without a schema change. `approval_question` sees only the call, waits at most
20 s and is limited to 64 KiB (`bridge.rs:1018-1030`). After a timeout or with a longer
text the request is shown without the text; an `Err` from the executor is shown as the
text, and the request stays approvable. A mandatory review therefore needs a separate
check, and the executor has to refuse when the review could not be rendered. The resumed call runs
at `harw-core/src/turn_loop/mod.rs:4035`; the executor has to verify the plan digest.

#### Shared boundary contracts

1. `harw-command`, `harw-job-*` and `harw-tool-job` learn nothing about Python. Python
   crates depend on them, never the other way round.
2. `harw-python-core` stays pure. It has no dependency on tools, jobs or knowledge.
3. The worker is a separate executable. No other workspace package depends on it, not
   even optionally, because the arch gate also follows optional edges.
4. `harw-knowledge` stores typed plan data and gets no execution types. A child module
   of `workbench.rs` can use the scope lock and extend retention; an adapter outside
   can use only the public lock, `write_atomic` and `workbench_dir`. T decides.
5. The host owns approval, and `harw-runtime` composes Workbench, jobs and provider from
   the same objects (`assembly.rs:3321`, `:4362`).
6. `harw-macros` gets no normal dependency on a Python crate: `harw-warden` depends on it.

#### Architecture rules and gates

Every workspace package must be classified in `xtask/arch-policy.toml`
(`xtask/src/gate_arch.rs:938`). Layer rules are at `arch-policy.toml:44-53`.

| Planned crate | Layer | Reason |
|---|---|---|
| harw-python-core | F | Only F dependencies |
| harw-python-env | I, or A once it starts commands | `harw-command` is J |
| harw-python-runtime | A recommended | J may not depend on `harw-tool-job` or `harw-knowledge` (both A) |
| harw-python-worker | A | The only package that may carry PyO3 |
| harw-tool-python | A | As every `harw-tool-*` crate |

- No gate forbids PyO3 in host, SDK, mobile, compiler or Warden today. V needs
  `[[forbidden_crates]]` rows (`arch-policy.toml:622`) before PyO3 enters the lock file.
- A new `Command::new(` needs an entry in `xtask/spawn-policy.toml`; a new socket needs
  one in `xtask/connection-inventory.toml`. The typed seam above needs neither.
- `cargo deny` resolves all features (`deny.toml:14`). PyO3's licenses and transitive
  packages are undetermined, because it is not in the lock file.

#### Dependency trees

`cargo tree --locked -e normal --prefix none -p <package>`, with and without
`--no-default-features`, counting distinct packages:

| Package | Default / no default features | Reaches harw-registry-defaults | Reaches harw-runtime |
|---|---|---|---|
| harw | 466 / 466 | yes | no |
| harw-cli | 575 / 575 | yes | yes |
| harw-local-host | 486 / 486 | yes | yes |
| harwness-sdk | 509 / 487 | yes | yes |
| harw-agent-compiler | 75 / 75 | no | no |
| harw-mobile-core | 40 / 40 | no | no |
| harw-warden | 76 / 76 | no | no |

No tree contains PyO3 or a Python crate. Three consequences:

- `harwness-sdk` depends on `harw-runtime` without an option (`harwness-sdk/Cargo.toml:62`).
  A plain `harw-tool-python` edge there lands in the SDK, so T needs a feature.
- `harw-agent-runner` reaches both crates. A provider feature also has to be mirrored in
  its `Cargo.toml` and in `src/capabilities.rs:76`.
- `mobile/rust` is its own workspace and can reach both crates through optional
  dependencies (`mobile/rust/Cargo.toml:82`, `:102`). A check of `harw-mobile-core`
  alone does not cover the phone library.

#### Files that S to V have to change, and who holds them

"Free" means: not on the list of held areas on 27 December 2026. Ask again before
editing. New files of a package are left out unless they are held.

| File | Package | Holder |
|---|---|---|
| `harw-macros/src/py_operation.rs` (new), one line in `harw-macros/src/lib.rs` | S | Codex, for S |
| `harw-macros/tests/py_operation_contract.rs` (new) | S | Codex, for S |
| `harw-python-core/src/{builder,operation,expr}.rs`, `tests/{operation,builder}_contract.rs` (new) | S | the holder of R, as a second package |
| `harw-python-core/src/lib.rs` (modules and re-exports) | S | the holder of R, with the row above |
| other `harw-macros` files: `tests/compile_fail/*`, `Cargo.toml` dev-dependencies | S | held, `harw-macros` |
| root `Cargo.toml`, `Cargo.lock`, `xtask/arch-policy.toml` | R, T, V; S only `Cargo.lock`, if it adds a dev-dependency | shared; one small commit per package |
| `harw-knowledge/src/workbench.rs`, `src/workbench/python.rs` (new) | T | held, `workbench*` |
| `harw-registry-defaults/src/{profile,capability_catalog,authority,activity_map,provider_golden}.rs`, `Cargo.toml`, `tests/golden*` | T, U | partly held |
| `harw-registry-defaults/src/lib.rs` (approval lists `:185`, `:553`, `:614`) | U | partly held |
| `harw-ops/src/tool_index_op.rs` (`WITHOUT_SUMMARY`, `:1002`) | T | crate partly held (models, providers, rights) |
| `harw-agent-runner/{Cargo.toml,src/capabilities.rs}` | T | free |
| `harw-cli/src/lifecycle.rs` (exact root tool list, `:2044`) | T | free |
| `harw-runtime/Cargo.toml`, `src/assembly.rs` | T, V | free |
| `harw-runtime/src/{approval,auto_classifier,permission_rules,children}.rs` | U | free |
| `harw-extension-api/src/allow_rules.rs` (rule matching, `:259`) | U | free |
| `harw-session-driver/src/children.rs` (`wire_request`, `:348`) | U | free; ask the holder of `driver.rs` and `bridge.rs` |
| `harw-protocol/src/approvals.rs`, `harw-session-host/src/{durable_approvals,tool_host}.rs`, `harw-tools/src/sandbox_guard.rs` | U, only if needed | free |
| `harw-session-driver/src/bridge.rs` | U, only if needed | held |
| `harw-core/src/session.rs`, `src/turn_loop/*` | U, only if needed | held |
| `harw-runtime/src/job_wiring.rs` | V | free |
| `harw-tool-job/src/{launcher,manager}.rs`, `harw-command/src/port.rs` | V | free |
| `harw-cli/src/chat.rs` (installs the command port, `:221`) | V | free |
| `harw-tui/src/approval_dialog.rs`, `src/app/{mod,hosted}.rs`, `src/jobs_panel.rs`, `src/app/jobs_glue.rs`, `src/locales/*` (new text); `src/{workbench_pane,history_cell}.rs` only if needed | V | held, `harw-tui` |

#### Discrepancies the later packages have to resolve

1. **S:** the design example `args: FilterExpr` does not pass schema inference. S needs an
   explicit schema for compound types. `JsonSchema` (`harw-tools/src/schema.rs:24`) has no
   recursion, length or range keywords, so the validator enforces those bounds. In
   `harw-python-core` the trait `PlanArg` links each Rust argument type to its declared
   type, so the macro does not have to infer it from the spelling.
2. **T:** registering a tool already requires a catalog row, a permission mapping and, if
   the root gets it, the exact root list in `lifecycle.rs`. Without an entry in
   `tool_permission` (`authority.rs:721`) a tool drops out without a message. An activity
   descriptor and a provider golden are not enforced, but T should add both. The plan lists
   catalog and authority only under U. Either they move to T, or registration waits for U.
   `tool_index.rs` needs no edit; the index is derived.
3. **T:** `tool.discover` hides new tools only for entries with model tools at the root.
   Deferral cannot be assumed for children.
4. **T:** `WorkbenchScope` has no tenant or user. `share_does_not_grant_exec` has no share
   function to exercise until sharing is designed.
5. **T:** maintenance removes a session scope after 14 days without activity in the three
   known files (`workbench.rs:990`, `:1118`). Plans need their own activity rule or root.
6. **T:** the project memory guards are `pub(crate)` in `harw-registry-defaults`
   (`memory_tools.rs:944-958`). A separate crate cannot call them without an API change.
7. **U:** one static permission per tool cannot express plan effects. The executor checks
   the rest. `require_permission` for `WriteWorkspace` also demands a whole-workspace
   write scope (`harw-tools/src/sandbox_guard.rs:94`). `require_file_write` (`:124`) is the
   target-aware check, but it refuses every file-scoped write until an isolated writer
   backend exists. The sandboxed job therefore stages outputs and the host publishes them.
8. **U:** rule matching is in `allow_rules.rs`, not in `permission_rules.rs`, and patterns
   work only for shell, `job.start` and `fs.*`.
9. **U:** actor, session and call are bound in the stored record, not in the wire request.
   The driver's own record has no tenant (`bridge.rs:809`). Gateway tools use a second
   approval path (`harw-session-host/src/tool_host.rs:1051`).
10. **V:** `duplicate_submit_does_not_spawn_again` needs its own receipt or a durable
    record; no layer below deduplicates.
11. **V:** the "harw-cli/src concrete adapter" is `chat.rs:221`. `runtime_jobs.rs` serves the
    prompt and plan-node worker.
12. **V:** fixtures with a state directory below `/tmp` lose both trampoline backends.
13. **U:** approvals of child agents are built in `harw-session-driver/src/children.rs:348`
    without `approval_question`. The plan does not list that file; without it a plan
    started by a child has no rendered review.
14. **U, before R's schema version 1 is used:** the output policy (target must be absent, or
    may replace a named version) is not part of `ResolvedBindings` or the plan digest. U
    either binds it next to the digest or R gets a field; a later field changes the digest.
    **Decided:** it becomes part of the plan digest, so R gets the field. Written:
    `PlanOutput::replace_existing`, `ResolvedBindings::outputs` with `TargetState`,
    `PyError::{MissingTargetState, UnexpectedTargetState, ReplaceNotRequested}` and
    `export_csv_replacing`.

#### Commands, toolchain and baseline

rustc and cargo 1.98.1 from `rust-toolchain.toml`; this review ran on Linux x86_64. The CI
job `check` runs on Linux x64 and arm64 (`.github/workflows/ci.yml:105-112`):
`cargo fmt --all -- --check` (`:150`), `python3 -m unittest discover -s scripts/tests -v`
(`:153`), `cargo clippy --workspace --tests -- -D warnings` (`:156`),
`cargo run -q -p xtask -- gates` (`:162`), `cargo nextest run --workspace` (`:167`) and
`cargo test --workspace --doc` (`:170`). Separate jobs are `dod` (`:172`), `cargo-deny`
(`:247`), `actionlint` (`:268`), `macos` (`:287`) and `native-agent` (`:328`).

| Command on the unchanged commit | Result |
|---|---|
| `cargo fetch --locked` | exit 0 |
| `cargo run -q -p xtask -- gates` | exit 1. Green: edges, privileges, warden-dependency-budget, warden-no-c-build, arch, operator-decision. Red: spawn (5 findings), connections (2) |
| `cargo fmt --all -- --check` | exit 1; 269 places in 120 files across 24 top-level directories, most of them in `harw-cli` |
| `cargo metadata --locked --format-version 1` | exit 0; 186 members, 805 packages |
| the 14 `cargo tree` runs above | exit 0 each |

The red gates exist without any S8 change. spawn: `harw-cli/src/personal_uia_team.rs`,
`personal_uia_team/contribution.rs`, `personal_uia_team/peer/worker.rs`,
`update_cmd/services.rs` and `harw-dod/crates/harw-probe-fs/src/metadata/vm.rs`.
connections: `harw-cli/src/connect.rs#fetch` is missing from the inventory, and
`connect.rs#telegram_request` is a stale entry.

Still open for Q: the rebase of #181 onto dev (first box; graph, trees and seams are
reviewed at ff8466664), baseline test suites of the crates that T to V touch, and a recorded
behavior for hosts without a Python interpreter. No code looks for one today, so there
is nothing to snapshot before T.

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

- [x] Write tests in ir_contract.rs: rejects_unknown_schema_and_fields,
  rejects_duplicate_step_missing_input_cycle_and_bad_types, rejects_unbounded_graph,
  rejects_duplicate_output_and_invalid_path, canonical_digest_is_stable,
  every_execution_relevant_change_changes_digest.
  Include content-only input change, adapter/env revisions, network and bounds,
  ordering of semantic map fields, invalid Unicode/path traversal and nonfinite numbers.
- [x] Run cargo test -p harw-python-core --test ir_contract; red.
- [x] Implement closed tagged enums, versioned schema and bounded validation
  independent of CPython. Canonical encoding/digest domain explicit;
  never use Display strings as identity. Define safe path request separate
  from resolved handle; allocator and authority kept outside.
- [x] Run same tests + cargo test -p harw-python-core; assert compile without PyO3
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

State: `src/{expr,operation,builder}.rs` and both contract tests exist. The four
operations are written by hand in the shape the macro has to generate: a constant id,
`node(..)`, `descriptor()`. The dispatch key is the `OperationId`; there is no second key.
`may_overlap` is the instance-level conflict check. Still open are `py_operation!`, its
compile-fail tests and the switch of the four operations to it, so no box below is ticked.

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
