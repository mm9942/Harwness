# S8 — Structured Python toolkit, Workbench IR and isolated job execution

> **Status: the owner has released the build. #180 is merged; Q is reviewed, R is done, S lacks the macro.**
> Owner discussion: 24 December 2026. Design baseline: merged PR #180, dev at
> 60d06a42fc31d2f1d3f497e2be05458fea0bdb5f (source inspected; no build).
> Section 2 was rechecked at ff84666646a435c1dfa7e832a13ab354bf30aade; its links keep the old
> commit. Current lines and corrections: Task Q results in the companion plan.
> Companion: [ordered implementation and acceptance plan](python-toolkit-implementation.md).

## 1. Intent and success criteria

Python is currently a programming language the agent often reaches through an opaque
shell command or heredoc. The owner wants it to become a first-class **internal,
typed, composable tool library** alongside shell.exec, fs.*, deps.*, native Git and
authorized GitHub MCP tools. She explicitly wants a Diesel-inspired Builder/Object
Pattern, PyO3 together with pyo3-async-runtimes, Futures and JoinHandles, the existing
Harw macro system, and Workbench → Job System as the only main execution path.
The decisive outcome is readable informed approval: a human must be able to tell
what is about to be done, to which inputs, with what dependencies and effects.

Do not force a model to construct another programming language in JSON, wrap
every Python library symbol in a tool, or require lengthy code for common tasks.
Prefer semantic operations with inspectable, typed inputs and receipts. Keep an
explicit generic dynamic-call path and a script fallback for cases that cannot be
expressed through known adapters. Preserve Python's usefulness without pretending
that it is provably pure or that a virtual environment is a sandbox.

Goals:
- One Rust library API and one compact model-facing wire representation, both lowering
  into the same validated, versioned IR, no implicit execution in a builder.
- Reusable known-class operations for common agent workloads; discover package and
  member contracts on demand. No model-specific Python prompt dialect.
- Typed plans, environment revisions, result references, and reviewed effect scopes
  in the existing Workbench, not an independent agent memory or execution engine.
- All materialization, installation, introspection that executes code, interpretation,
  and transformations dispatched through the existing managed job infrastructure;
  status, logs, cancellation, limits, and ownership remain Harw's.
- Native approval summaries rendered from the validated plan and the exact effect
  scope, not from an agent's prose or an unreviewable shell string.
- Reproducible dependency selection and immutable runtime versions; unknown outcomes
  reconciled, not silently replayed; no zombies or unowned subprocesses.

Non-goals: rewrite shell.exec / native FS / Explorer / Rust Git / GH-MCP; replace
CPython itself; use Python in the DoD/Warden TCB; expose a new privileged Python-to-Harw
RPC; auto-grant network, secrets, or host rights; arbitrary remote job placement in
v1; mandatory Python dependency for CLI startup, core, mobile or agent compilation.
No product code, dependency changes or execution in this PR planning commit.

## 2. CURRENT: concrete seams in merged #180

All links in this section refer to the inspected pinned commit, not the stale
PR #181 branch. Source reads and manifest inspection are not execution proof.

| Source | Current property and consequence |
|---|---|
| [harw-tool-fs/src/edit.rs](https://github.com/mm9942/Harwness/blob/60d06a42fc31d2f1d3f497e2be05458fea0bdb5f/harw-tool-fs/src/edit.rs#L68-L73), [shell provider](https://github.com/mm9942/Harwness/blob/60d06a42fc31d2f1d3f497e2be05458fea0bdb5f/harw-tool-shell/src/exec.rs) | Existing help explicitly discourages Python heredocs for file edits because they bypass reviewable FS diffs. Keep structured FS writes; Python can prepare a patch. |
| [deps provider](https://github.com/mm9942/Harwness/blob/60d06a42fc31d2f1d3f497e2be05458fea0bdb5f/harw-tool-deps/src/provider.rs), harw-tool-explorer, harw-tool-fsread, harw-tool-gitread | Purpose-built search/graph/source APIs already demonstrate low-token, structured operations. They remain native tools, not duplicated in Python. |
| [harw-macros/src/lib.rs](https://github.com/mm9942/Harwness/blob/60d06a42fc31d2f1d3f497e2be05458fea0bdb5f/harw-macros/src/lib.rs) | Existing Tool derive, tool and operation attributes, permission_request!, tracing/redaction and schema generation. Unsupported compound schema types must be handled explicitly rather than assumed supported. |
| [provider_macro.rs](https://github.com/mm9942/Harwness/blob/60d06a42fc31d2f1d3f497e2be05458fea0bdb5f/harw-tools/src/provider_macro.rs#L246-L291), [PlanToolProvider](https://github.com/mm9942/Harwness/blob/60d06a42fc31d2f1d3f497e2be05458fea0bdb5f/harw-tool-plan/src/provider.rs#L138-L177) | tool_provider! accepts injected state and existing provider implementations; no need for a global Python runner. |
| [registry discovery](https://github.com/mm9942/Harwness/blob/60d06a42fc31d2f1d3f497e2be05458fea0bdb5f/harw-registry-defaults/src/profile.rs#L1096-L1125) | tool.index/describe/discover expose active tool metadata on demand. Family-level discovery is role/profile dependent; preserve root/child and no-tools boundaries. |
| [workbench.rs](https://github.com/mm9942/Harwness/blob/60d06a42fc31d2f1d3f497e2be05458fea0bdb5f/harw-knowledge/src/workbench.rs), [workbench_tools.rs](https://github.com/mm9942/Harwness/blob/60d06a42fc31d2f1d3f497e2be05458fea0bdb5f/harw-registry-defaults/src/workbench_tools.rs), [assembly](https://github.com/mm9942/Harwness/blob/60d06a42fc31d2f1d3f497e2be05458fea0bdb5f/harw-runtime/src/assembly.rs#L4352-L4404) | Session/project-scoped notes/pins/hypotheses, locks, atomically replaced knowledge artifacts and live update notifier. Present Workbench is NOT an executable Python notebook. Add typed artifact/store compartment and reuse scope/visibility; do not make Markdown executable. Personal encrypted UIA notebook remains separate; no implicit sharing. |
| [JobSpec](https://github.com/mm9942/Harwness/blob/60d06a42fc31d2f1d3f497e2be05458fea0bdb5f/harw-job-core/src/spec.rs#L665-L815), [command port](https://github.com/mm9942/Harwness/blob/60d06a42fc31d2f1d3f497e2be05458fea0bdb5f/harw-command/src/port.rs#L230-L310) | Typed program + verbatim argv, explicit env, scope, resources and required sandbox/write scope already exist. Reuse typed command/execution interfaces. Builder defaults are not sufficient security defaults. |
| [job.start](https://github.com/mm9942/Harwness/blob/60d06a42fc31d2f1d3f497e2be05458fea0bdb5f/harw-tool-job/src/tools.rs#L1080-L1164), [ShellJobLauncher](https://github.com/mm9942/Harwness/blob/60d06a42fc31d2f1d3f497e2be05458fea0bdb5f/harw-tool-job/src/launcher.rs), [manager](https://github.com/mm9942/Harwness/blob/60d06a42fc31d2f1d3f497e2be05458fea0bdb5f/harw-tool-job/src/manager.rs#L1778-L1838) | Existing user-visible job.start goes through shell preparation; it tracks ownership, origin, capacity, notifications and logs. Extract or extend the typed shared launch seam; do not call job.start with a new shell string or bypass its checks. |
| [Coordinator](https://github.com/mm9942/Harwness/blob/60d06a42fc31d2f1d3f497e2be05458fea0bdb5f/harw-job-runtime/src/coordinator/runner.rs#L700-L755), harw-runtime/src/job_wiring.rs | Durable job record, claim, attempt handle, existing-record replay protection, current job lineage and routed notifications. Coordinator::start_existing is a trusted internal API, not an agent grant. |
| [authority](https://github.com/mm9942/Harwness/blob/60d06a42fc31d2f1d3f497e2be05458fea0bdb5f/harw-authority/src/lib.rs), [registry permission mapping](https://github.com/mm9942/Harwness/blob/60d06a42fc31d2f1d3f497e2be05458fea0bdb5f/harw-registry-defaults/src/authority.rs#L715-L753), harw-runtime/src/auto_classifier.rs | ExecuteProcess, ReadWorkspace, WriteWorkspace, NetworkAccess and ReadSecrets are separate; current prefilter is shell/job.start and fs-oriented; add py3 effect-aware review and guard rather than rely on string matching. |
| [approval wire](https://github.com/mm9942/Harwness/blob/60d06a42fc31d2f1d3f497e2be05458fea0bdb5f/harw-protocol/src/approvals.rs), [durable approvals](https://github.com/mm9942/Harwness/blob/60d06a42fc31d2f1d3f497e2be05458fea0bdb5f/harw-session-host/src/durable_approvals.rs#L102-L137), [activity descriptor](https://github.com/mm9942/Harwness/blob/60d06a42fc31d2f1d3f497e2be05458fea0bdb5f/harw-activity/src/descriptor.rs#L109-L128) | DynamicTool carries structured arguments; persisted request binds actor and session. Reuse envelope, add immutable plan binding and server-generated review summary. ActivityDescriptor is observation only, never authority. |

Root workspace is version 0.11.0 at the baseline; no py3 provider or PyO3
dependency in the inspected root Cargo manifest/lock. Relevant native/runtime
tests and golden schemas exist; no current test proves the proposed Python flow.

## 3. Approaches and chosen architecture

A. Direct interpreter with argv: a minimal portable backend, straightforward isolation,
but imports repeat and generic calls alone don't create the user experience.

B. Embed PyO3 into the main Harw host: ergonomic objects and awaitables, but native
Python extensions, crash, GIL, process-global state and cancellation become host
risks. Rejected for main host/agent/TCB.

C. **Selected: compile a typed Python work plan and run it inside managed isolated
worker processes.** External CPython is a baseline backend; a separately built
PyO3 + pyo3-async-runtimes worker/extension provides the richer in-job object and
async bridge. Both interpret the same checked IR. Optional long-lived interpreter
jobs are a distinct, bounded mode, not the default.

~~~
Model (compact py3.* calls)            Rust consumer (fluent Builder)
             |                                     |
             +-------------> PyPlanDraft <---------+
                                  |
                 validate / lower / resolve versions / freeze
                                  |
               Workbench immutable plan and concrete effect scope
                                  |
              existing review/approval + scope/grant revalidation
                                  |
          existing JobCoordinator / managed typed command port
                                  |
           [isolated Python worker, exact dependency snapshot]
                | CPython | PyO3 + asyncio/Tokio bridge |
                                  |
         typed results / errors / immutable artifact manifests
                                  |
       existing job events + Workbench projection + TUI/CLI/SDK
~~~

Do not introduce a second scheduler, approvals database, job lifecycle, automatic
agent role, remote placement plane or terminal subprocess manager. Composition
adapts the Python domain to existing generic infrastructure. A plan step can be
a task inside one job or an isolated child job if the policy/scheduler admits it.
A DAG dependency is not evidence that separate Python processes can share a live
object. Co-locate nonserializable or mutably borrowed objects in one worker;
parallelize only disjoint or immutable/serialized inputs under the admitted effects.

## 4. Proposed ownership and dependency direction

Names are proposed folders/crates, not existing packages.

| Component | Owns / deliberately does not own |
|---|---|
| harw-python-core | Pure versioned IR, IDs, value/operation types, declared effect templates, validation and typed Builder. No CPython, I/O, network, runtime, knowledge store or model provider. |
| harw-python-env | Discovery of trusted interpreter identity, environment manifests, package resolution and materialization plans; storage/verification; no direct unsupervised process spawn. |
| harw-python-runtime | Lower validated IR to worker inputs; bounded backend port, async task supervision within a worker, artifact materialization/receipt; no authority minting, no independent scheduler. |
| harw-python-worker | Optional separately shipped executable/extension with CPython or PyO3 adapter. Native ABI / optional PyO3 ecosystem only here or worker-private feature crate. Model host links no libpython. |
| harw-tool-python | Stateful internal py3.* provider with injected Workbench/Job/Environment ports and full runtime validation. No concrete coordinator global. |
| harw-macros | Small pure syntax expansion for operation declarations and schema lowering. No productive dependency on Python crates or PyO3. |
| harw-knowledge / harw-ops | Typed session/project artifact projection / shared operations; cannot execute stored markdown or bypass admission. No Python runtime dependency from knowledge. |
| harw-runtime / harw-registry-defaults / harw-cli | Composition, catalog/permission/profile registration, existing job/admission integration; optional runtime capability discovery, fail closed. |
| harw-tui / protocol / SDK | Review and inspect server-authoritative snapshots and existing receipts; no interpreter. Existing consumers without understanding typed preview may not downgrade to an opaque approval. |

Dependency arrows: composition → tool-python → python-core + narrow typed service
ports; worker → runtime/core; runtime → core; Python env → core; macro paths expand
textually against consumer types. Workbench-specific ownership belongs at the
composition boundary; generic job-core/job-runtime must not depend on Python.
Keep unsafe_code = "forbid" for first-party code, audit transitive FFI/native code,
no PyO3/libpython path into default client/core/agent compiler/DoD/Warden graphs.
Feature-gated executable packaging and platform support are explicit decisions,
not a new unconditional dependency. Reuse workspace versions of Tokio/serde and
document exact pyo3/pyo3-async-runtimes matching versions, feature sets and ABI
at implementation time. Do not invent a pinned version without a compatible
build matrix.

## 5. One object model: semantic adapters, generic object calls, scripts

Tier 1: semantic builders encode the common intention, schema, output, effects and
parallelism contract. Start with one DataSet CSV transform; expand by measured agent
usage rather than wrap all of PyPI. The following inventory is intentionally broad:

| Object families | Common reasons agents reach for Python | Proposed adapter direction |
|---|---|---|
| Text / Records | parse line/JSON/JSONL, extract fields, regex, sort, dedup, count, convert encodings | bounded typed match/split/parse/project/replace; native Harw search stays native |
| Dataset / Workbook | CSV/TSV/XLSX/Parquet, select/filter, join, group/aggregate, normalize, compare | typed expressions (not eval), explicit null, time, numeric and overflow semantics; portable CSV first, optional pandas/Polars/openpyxl |
| Document / Page / Table | text/page/metadata extraction, table parsing, generation and conversion | explicit page ranges, units and output media; prefer native doc helpers if adequate; optional reviewed library adapters |
| Image / Frame | inspect dimensions, crop/resize, thumbnail, contact sheet, image comparison | bounded pixels/frame count; optional image adapters; no unrestricted decoder I/O |
| Archive / Entry | inventory, safe select, pack/verify/extract artifacts | bounded entry count/size, reject traversal/link escape and decompression bombs, staged outputs |
| Source / AST / Graph | parse, inspect symbols, structural edits, dependency graphs, statistics, transform source | native Explorer/deps/git first; Python for structured transformations/graphs, not a second project indexer |
| Artifact / Patch / Metric | checksums, difference, structured reports, synthetic fixtures, results | immutable references and typed output, existing fs.edit or authorized patch application for workspace mutation |
| External data | call scoped API, process returned JSON | model can select existing authorized native/GH-MCP input as artifact; avoid Python inheriting global API credentials |

Tier 2: dynamic module/class/function/member selection by an environment-scoped
descriptor (ModuleRef, MemberRef, ObjectRef). Arguments use typed ValueRef and
explicit kwargs. Describe package metadata and parse source/stubs statically where
possible; importing, getattr/descriptors, __repr__ and introspection can execute
code. Live inspection is a separately admitted isolated job, never a free discovery
hook. A dynamic adapter is potentially arbitrary code: do not infer purity from
a method name or package description. No direct unrestricted __dunder__ traversal
or eval smuggled through semantic calls; supported generic invocation remains
explicitly opaque and constrained by required process sandbox.

Tier 3: py3.exec with ScriptRef for existing .py file or explicit script artifact;
review path, digest, arguments and maximum enforceable effects. Raw source
must be shown as opaque, not presented as a set of proven operations.
Support -f in a human CLI alias only; model tools use a structured tagged request.
No shell expansion, quoting or shell-based source activation. Live notebook-like
interpreter only under a separately admitted, scoped, rate- and time-limited job.

## 6. Builder, IR and macro integration (one declaration, one contract)

Design principle: Builder stores data; it neither imports packages nor calls
Python nor owns approval. The Rust API and model schema both lower through the
same typed constructors and versioned decoder. Use Rust pattern composition and
typestate where the type is known; dynamic values require runtime checks.

~~~rust
// Conceptual usage, not implemented Rust API.
let plan = PyPlan::builder(env_revision)
    .dataset("orders", FileRef::new("orders.csv"))
    .filter(col("status").eq("paid"))
    .group_by(["customer"])
    .aggregate(sum("amount"))
    .export(ArtifactFormat::Csv)
    .build()?;
let job = workbench.submit(plan).await?;
~~~

Actual target core contract: PyPlanDraft {schema_version, requested_env,
nodes, outputs, requested_bounds}; PyNode {id, OperationId@version, inputs,
typed_args, depends_on}; PyValueRef = literal | input artifact | step output |
live object ref (last only for a live interpreter operation). Use distinct
opaque newtypes for PlanId, PlanDigest, EnvRevisionId, ArtifactId, StepId and
LiveObjectId. FileRef is a workspace-relative *request*, not bound authority.
Typed expressions are tagged enums: Column, Literal, Eq, And, Or, NullCheck;
no expression strings interpreted by eval. Rust type builders make invalid
compositions hard; validation remains mandatory at deserialization.
Validate graph acyclicity, unique ids, input existence, type/shape, max nodes,
fanout, depth, args bytes, finite numbers, resource bounds, output uniqueness.
Versioned strict decoder refuses unknown operation, fields, versions and
unsupported backends. Compute immutable canonical content digest with explicit
domain + schema version; include env/adapter identities, resolved input hashes,
output targets, bounds and effect snapshot. Do not hash mutable display labels
instead of content. Bind canonical identities to authorized actual files at use.

Macro integration:
- Continue existing #[derive(Tool)] / #[tool] / #[operation] for surface tools;
  tool_provider! with state: Arc<PyServices> (or impl for existing provider).
- Introduce a narrowly scoped declaration macro, proposed py_operation!, for
  first-party semantic operations only. Its generated paths are textual,
  preserving harw-macros as a leaf. Example:
~~~rust
py_operation! {
    DatasetFilter {
        id: "dataset.filter@1",
        input: DatasetRef,
        args: FilterExpr,
        output: DatasetRef,
        effects: [ReadArtifact],
        concurrency: IndependentInputs,
        backend: DatasetAdapter,
    }
}
~~~
- The declaration generates an OperationId/version, typed argument/receiver/result
  metadata and schema, builder method/node constructor, explicit runtime dispatch
  binding, declared effect template, concurrency contract and compact discovery
  metadata; use existing Harw schema helpers when they fit. Compound types have
  explicit schema generation and validation rather than untyped JSON fallback.
  All surfaces derive from that declaration; no manually synchronized names or
  parallel lists. Compile errors for duplicate IDs, missing effect/concurrency
  declaration or unsupported signature, plus explicit registry-wide uniqueness
  checks across crates; no silent defaults to pure/parallel_safe.
- Adapter trait implementation is separate, fully reviewable Rust/Python worker code.
  Macro does not determine actual side effects, implementation behavior, policy,
  role grants or safe locks. Macro declared effects are promises constrained by
  enforceable sandbox and validated instance. Generate ActivityDescriptor only for
  observation. Need separate EffectScope admission and conflict analysis.
- First-party composable typed builders and static operation registrations compile
  without CPython. Unknown runtime package symbols do not generate Rust macros at
  runtime, load code in the host or get new authority. Dynamic descriptors are
  bounded data from exact environment revision with clear trust classification.
- Patterns: Builder -> pure draft; Composite -> subgraph; Adapter/Strategy ->
  backend; Command -> admitted job; Future/Handle -> async completion; typestate ->
  known object sequencing. Keep other abstractions only when demanded by real use.

## 7. Model-facing tool contract

Expose a small stable py3 family via existing tool catalog and role profiles;
use operation selectors rather than one tool per method. Final names to freeze
with schema tests; proposed contract below.

| Tool | Tagged request and response | Effect / behavior |
|---|---|---|
| py3.venv | list, inspect, prepare, materialize; EnvironmentRef, InterpreterRef | list/inspect authorized metadata; prepare draft; materialize job separately approved |
| py3.pip | resolve, inspect_lock, install, verify; EnvRevisionId, ReqSpec | resolution/download/build/install are distinct work; new immutable revision only |
| py3.source | list_packages, describe, source_read, inspect_live; ModuleRef/MemberRef | bounded static metadata and source under granted scope, live needs process admission |
| py3.plan | create, append/replace, validate, show; revisioned draft ID, typed nodes, preview | no process; draft CAS; strict validate/freeze immutable approved candidate |
| py3.exec | {kind:plan, plan_ref} or {kind:script, script_ref, args}; JobReceipt | execute only through existing managed job launch; exact plan/env/input/effects |
| py3.exec.intrp | open/call/close with InterpreterJobRef and typed call | optional later; no global session, each call checked; close cancels/joins job |
| py3.result | status/ref/result/manifest by job/step ID, cursor/limit | read authorized projection; use job.status/logs/stop for universal lifecycle |

Example model plan (wire sketch; use one typed IR rather than a second parser):
~~~json
{
  "env": "analysis@rev3",
  "steps": [
    {"id":"table","call":"pandas.read_excel","args":[{"file":"data.xlsx"}]},
    {"id":"filtered","receiver":{"ref":"table"},"method":"dropna"},
    {"id":"summary","receiver":{"ref":"filtered"},"method":"describe"}
  ],
  "return":["summary"]
}
~~~
The example demonstrates dynamic invocation; the real semantic CSV slice uses
versioned operation IDs and typed arguments, and neither implies an automatically
read-only pandas call. Results are small typed summaries with cursor and
ArtifactRef {identity, version, digest, media_type, size}; big arrays/documents
stay as bounded artifacts, not unlimited tool JSON. No raw PyObject crossing IPC,
pickle deserialization, unserializable values in durable storage, or automatic
inclusion of large workbench artifacts in every prompt. Discovery returns only
active/relevant operation descriptors with paging and concise model schemas.

## 8. Workbench as workspace and job handoff (not interpreter host)

Add a typed Python Workbench compartment beneath the host-owned existing access
model. Store versioned draft records (optimistic revision + CAS), immutable
frozen plan content, environment references, job links, step receipts and immutable
output manifests. Keep plan data/index distinct from ordinary notes and the
bounded context summary. Use reviewed artifact storage or typed sidecar in the
existing session/project scope; align atomic writes / cross-process locks with
KnowledgeStore. Do not put venvs or binary blobs directly into Markdown, scan
them for memory, or give Python direct access to private knowledge storage.

Scope = exact existing tenant/user/session/project identity with approved
share rules, not name or caller-chosen filesystem path. A project may own
read-only environments; a session cannot obtain another plan's/live object's
rights through identifier guessing or project sharing. Personal UIA canonical
private workbench is distinct; register only through existing explicit
permissions/role activation, not baseline chat. Workbench edits and job
publication use revision checks; no long-held Workbench lock during execution.

State model:
  draft -> validated/frozen -> awaiting_review -> approved -> queued ->
  running(attempt lease) -> succeeded | failed | cancelled | unknown.
  terminal publish is a separate verified commit, not the moment Python exits.
  A denied/expired/revoked/changed candidate cannot dispatch. Edit = new draft
  revision, not mutate frozen payload. Model approval/effects cannot be authored
  by Python. Job id + digest + attempt fenced token identify exact work; admission
  idempotency key binds calling scope and immutable plan. Crash before/after
  job record commit or artifact publish reconciles original receipts, not replay
  arbitrary external effects. Do not make Workbench and job store appear to be one
  transaction; use explicit pending link and idempotent reconciliation semantics.

Expose Workbench view of Python plans and entries, exact EnvRevision and status,
results, failures, provenance and limits; notify via existing workbench/job events,
not a poll loop. Cleanup releases artifact references and retires stale revisions
only when no pending approval/active job/retention pin references them. Do not
purge an ongoing job just because a session is archived.

## 9. Environments, package supply chain and compatibility

Treat interpreter, OS/arch, Python implementation, exact ABI (incl free-threaded),
version, platform wheel tags, Python runtime build/digest, selected resolver,
dependency lock and installed wheel hashes as an immutable EnvRevision.
Discover trusted absolute interpreter path and version with bounded supervised
probe; never pick an untrusted executable from agent-controlled PATH. Local system
python may be a read-only selected baseline; never perform pip install into
system environment, use sudo pip, break externally-managed environments or
activate via shell source. Invoke the exact venv interpreter directly.

Preparation: manifest request → reviewed resolver with approved sources →
resolution/lock → approved acquisition/builder job → verified materialization
in private staging → atomic immutable publish. All packages including transitives
are pinned and hash checked; wheels-only first, source builds an explicit later
sandbox profile with separate reviewed build deps/toolchain and isolated network.
Hash is integrity evidence, not proof of package trust. Treat wheel extraction,
build hooks, .pth, extension import, installed entrypoint and Python executable
as arbitrary code. No unsafe wheel path/link traversal; bounded size and count,
no implicit user-site, PYTHONPATH, inherited credentials, unreviewed alternate
registries/indexes, dependency confusion or package-exported instructions.
Enforce permitted egress during resolution/download, then verify and run offline
by default. No hidden lock/sync/upgrade at exec; fail closed if exact revision
or backend is unavailable. Use existing scoped registry/secret authority for
private package access in installation job only, no ambient token inheritance.
An offline host may run a matching already verified environment; never silently
build a different revision. Keep active jobs pinned while installing/removing
new versions, serialize same-environment publish, dedup identical verified build,
record concurrent conflicting lock edits as distinct revisions. Portability
requires manifest and ABI match; do not copy live venv wholesale across hosts.

## 10. Job system wiring, Python runtime and concurrency

Admission computes concrete execution and write/read/network scope from actual
resolved inputs and declared operations; intersect live role/agent/session grant,
project/tenant constraints, policy mode and parent ceiling. Require process right
on launch, distinct filesystem/network rights, optional install capability narrowed
to private env root. Never use read-only Workbench permission as execution right.
Plan preparation may show intended effects but grants nothing. A planner-only
agent may draft but cannot run or delegate to a more privileged worker.

Use existing typed CommandRequest/job_spec, command port and managed JobManager/
Coordinator semantics; implement one adapter for typed Python launch with
explicit provenance (origin tool/call, work id, tenant, session, plan digest,
env revision), claim and cancellation. Never route through shell.exec or
compose(...).shell; preserve sandbox enforcement, capacity, owner lineage,
resource budgets, process identity, notifications, job.logs/stop, recovery and
WorkDriver observation. Runtime accepts only validated admitted execution token
from trusted composition; no direct coordinator submission by model or Python.
Choose verified local backend with required sandbox dimensions; Linux strongest
baseline (existing bwrap/Landlock/cgroup/pidfd as applicable), Darwin only if
required guarantees reported, unsupported platform honest unavailable. No best
effort or host lease fallback without separate explicit authorized scope;
v1 no elevated host Py3 path. Cross-host later use existing authenticated placement
and exact environment, not implement a new transport in this feature.

Within worker, Rust Tokio supervises tasks. PyO3 works inside isolated CPython
worker; pyo3_async_runtimes::tokio converts Python awaitable into Rust Future
and Rust Future into Python awaitable. Bind correct event loop/TaskLocals;
contextvars are not authorization tokens. Do not hold bound Python guard or lock
across unrelated await, block event loop with sync operations, or share live
Python objects across processes. Standard Python with GIL: I/O concurrency
through async; CPU parallel work via independent managed processes; native
extensions may release GIL, optional free-threaded or subinterpreter support
only after package compatibility and benchmarks. Subinterpreters are not
security isolation. Blocking work has bounded separate worker capacity;
do not assume spawn_blocking abort works.

Job supervisor owns all in-process handles; internal functions can return
JoinHandle<Result<PyValue, PyError>> and compose Futures / JoinSet / bounded
queues/select. Dropping JoinHandle detaches, not cancels; no fire-and-forget.
External Rust API proposed async submit returns durable PyJobRef (existing
Job ID + scoped receipt identity), not serializable Tokio JoinHandle. Waiting
for one future is distinct from cancelling the job. Cancellation: stop new
steps; signal cooperative Python cancellation and await bounded grace; then
use existing job-wide termination, reclaim process tree/leases and record
verified terminal state. If native blocking call cannot be stopped cooperatively,
kill job boundary, never host. Grace, time, RAM, CPU, PID, output, max concurrency
and per-tenant caps are explicit server limits. Use bounded DAG scheduling with
dependency readiness, read/write overlap and shared mutable object conflict checks;
unknown effect/dynamic scripts default serial per job scope. Independent jobs may
run only within admitted resources and isolated outputs. Stable ordering of
receipts/artifacts independent of completion order. Jobs never leak live handles
into Workbench. Warm interpreter sessions have owner/scope/attempt/incarnation,
TTL/idle/lifetime/size quotas, no cross-scope reuse; lost object returns stale,
never automatic reconstruction by executing a previous impure call. Persist
logical references only; reconstruction from immutable typed artifacts requires a
valid recipe, permissions and safe recovery semantics.

## 11. Human-readable approvals, enforcement and publication

Render from *server-validated frozen information*, not a model's summary:

~~~
Python: summarize paid orders
Read     orders.csv [content revision]
Steps    load CSV; filter status=paid; group customer; sum amount
Write    artifact summary.csv (no source overwrite)
Env      analysis@rev3 / CPython build / adapter version
Network  denied
Limits   current approved wall/CPU/RAM/output scope
Review   exact immutable plan digest; inspect detailed plan
~~~

Use existing ApprovalRequest DynamicTool and DurableApprovals with server
identity, expiry and immutable canonical plan reference; add explicit
commit/dispatch binding (not already implemented). Bind approval to actor/session/
tenant, originating call, resolved environment including lock and wheel hashes,
adapter/worker binary version, exact input versions/handles, output policy,
network and resource bounds. Revalidate at dispatch incl live authority revision,
not rely on mutable path/name/preview. Changed bytes, symlink/rename, output
collision, env rev, operation/adapter, rights or expired decision = refuse or
new approval. Never trust a client-supplied digest in lieu of server recomputation.
Legacy client unable to display reviewed scope cannot approve this flow
through an ambiguous degraded dialog. Resume/reattach shows same pending request
and exact immutable plan after generation check, no second approval/dispatch.
Explicitly disallow blanket authorization of arbitrary Python by a harmless
package name. Separate read-only static discovery from prepare/execute and
install/network. Macro effect labels and auto classifier suggestions are not
enforcement; use checked actual scoped environment, kernel controls and typed
publication path.

Default semantic transformations read staged inputs, produce private attempt
outputs; broker verifies bounded type/format, digest, ownership and result
manifest, atomically publishes into authorized scope; no direct overwrite of
source. User-visible workspace edit goes through existing FS/patch facilities and
their authority/diff, apply CAS/precondition. For script path that must directly
write within granted workspace, explicitly declare/enforce max write-scope and
show that arbitrary effects possible; no fake exact purity claim; unsafe
unsupported containment must refuse. Output commit distinct from exit 0.
Do not rerun effects with unknown commitment or blindly retry network mutations.
Audit redacted call hash/approval/attempt/manifest + actual SandboxReport; no
credentials, raw sensitive data, stdout as authority or PyObject repr execution
in TUI. Use existing event/telemetry contracts, observation separate from effects.

## 12. Sideways integration, acceptance and open boundaries

- Existing FS/Explorer/deps/native Git and GitHub MCP remain independent services.
  Compose their *authorized results* into Python inputs: use exact artifact
  references and narrow export, not automatic callbacks that smuggle connector
  credentials. Future Python-to-tool ports require individual dispatcher admission
  and review; no general host callback in first slice.
- Registry/role catalog, compiler/entry profiles, grant ceilings, tool index,
  task-local validators, root/child context budgets, remote presence and UIA
  capabilities must agree. Disabled/no-runtime capability not advertised or
  explicitly unavailable; do not widen any default role. Avoid exposing every
  library descriptor at once.
- TUI: short typed approval, expand details, existing Jobs pane and attached
  originating call, running vs terminal and individual step errors. Stable view
  through reattach. CLI JSON and SDK surface same authoritative receipt.
  App/Web display only after versioning/rights/approval parity verified;
  no promise equal local interpreter support on Android.
- WorkDriver: observe step receipts, may use normal authorized jobs from an
  approved workflow; never treat Python completion as goal acceptance or bypass
  human effect gate. Job status remains separate from Workbench output commit.
- S7 broadcast maintenance, S6 agent authoring, DoD enforcement stay separate;
  drain policy must quiesce through existing job runtime; no new authority
  introduced by reporting or creating Python-enabled agent definitions.
- Benchmark on fixed tasks: count model/tool tokens with actual schema included,
  round trips, approval review time/accuracy, cold/warm startup, CPU/RAM, throughput
  at 1/N workers, cancel latency, output sizes. Claim no speedup until measured.
  Compare existing shell/FS path with structured API; preserve fallback for genuinely
  novel Python tasks rather than forcing long builder sequences.

First implementation proof: synthetic CSV with divergent paid/unpaid rows;
one typed plan and one model tool sequence lower to identical IR, reviewed
summary shows precisely read/write/env/limits, approves once, runs through
existing managed job, attaches after disconnect and sees exactly one typed
result/artifact. Changing input/output/env/adapter/grants after review refuses.
Then expand package/environment and async features in the ordered implementation
plan; do not start with a giant library catalog or embedded interpreter in host.

Open pre-implementation verification: pin exact Python/PyO3/async runtime
compatible versions and wheel/build provenance; confirm typed command job manager
integration and actual reported sandbox dimensions per backend; inspect TUI version
and approval route; decide exact artifact-store layout and cross-process CAS in
existing data model; measure ABI and packaging on target Linux/Darwin; choose
supported interpreter versions based on CI (do not claim a floor unverified).
Optional live interpreter may be deferred without weakening the initial proof.

## References

- [PyO3 async integration](https://pyo3.rs/main/ecosystem/async-await)
- [pyo3-async-runtimes Tokio bridge](https://docs.rs/pyo3-async-runtimes/latest/pyo3_async_runtimes/tokio/index.html)
- [Tokio JoinHandle](https://docs.rs/tokio/latest/tokio/task/struct.JoinHandle.html) and [JoinSet](https://docs.rs/tokio/latest/tokio/task/struct.JoinSet.html)
- [CPython concurrency](https://docs.python.org/3.14/library/concurrency.html) and [interpreters](https://docs.python.org/3.14/library/concurrent.interpreters.html)
- [PyO3 parallelism](https://pyo3.rs/main/parallelism)
- [pip secure installs](https://pip.pypa.io/en/stable/topics/secure-installs/)
- [uv automatic lock/sync semantics](https://docs.astral.sh/uv/concepts/projects/sync/#automatic-lock-and-sync) (candidate tooling only; not a dependency decision).
- [Merged source 60d06a42](https://github.com/mm9942/Harwness/tree/60d06a42fc31d2f1d3f497e2be05458fea0bdb5f).

Implementation status: design only. No packages added, no Python jobs executed,
no tests or builds performed, no actual approval policy changed.
