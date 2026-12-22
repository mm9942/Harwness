##### docs/design/agent-definition-dsl.md

# Harwness Agent Definition DSL

> Status: partially implemented · Last reviewed: 2026-09-25

**Status:** Normative design draft  
**Scope:** User-extensible TOML definitions for roles, specializations, families, clans, cells, context policies, return contracts, and organization templates  
**Companion documents:** [`philosophy.md`](../philosophy/philosophy.md), [`coding-philosophy.md`](../philosophy/coding-philosophy.md)

> Users may extend behavior, composition, models, context policies, families, clans, and organization templates.  
> Users may never extend authority beyond the runtime maximum or violate the role hierarchy.

---

## 1. Purpose

Harwness agents should not be hard-coded as a fixed list of Rust enums and `match` arms.

The runtime must provide a small set of strongly typed authority roles:

```text
UserInterfaceAgent
RootOrchestrator
ChildOrchestrator
Worker
```

On top of these roles, users must be able to define, extend, combine, replace, version, and share reusable agent specializations such as:

```text
FocusedCodingOrchestrator
FocusedPureCodingTaskAgent
FocusedCodingPlanningTaskAgent
FocusedDepsDocArtifactResearcher
FocusedDocsWebResearcher
FocusedInCodeDocsWriter
FocusedObsidianVaultUpdateAgent
FocusedDocsUpdateAgent
FocusedVerificationAgent
FocusedBenchmarkAgent
FocusedDependencyUpdateAgent
```

The configuration system must also support reusable:

- agent families;
- organization templates;
- clans;
- temporary cells;
- context policies;
- return contracts;
- tool policies;
- model-routing policies;
- verification profiles;
- user and project overlays.

The resulting system is a TOML-based declarative DSL compiled by Rust into validated, typed runtime definitions.

---

## 2. Four Orthogonal Dimensions

Every instantiated agent is defined by four independent dimensions.

```text
Role
→ authority and place in the orchestration tree

Lifecycle
→ defined, provisioned, running, completed, failed, cancelled

Specialization
→ work contract, tools, context, model policy, and return schema

Organization
→ family, clan, cell, parent, and run-tree membership
```

The DSL may configure specializations and organizations extensively.

The DSL may select a permitted role.

The DSL may not invent a new authority role or alter the built-in spawn matrix.

---

## 3. Authority Roles Are Closed

Roles are a closed Rust-level set:

```rust
pub enum AgentRoleId {
    UserInterface,
    RootOrchestrator,
    ChildOrchestrator,
    Worker,
    UiaWorker,
    AgentSteward,
}
```

The role hierarchy is not user-extensible through TOML.

The runtime enforces:

| Caller | Root | Child | Worker | UiaWorker | AgentSteward | AgentTool |
|---|---:|---:|---:|---:|---:|---:|
| UserInterfaceAgent | yes | with a grant | no | yes | yes | policy |
| RootOrchestrator | no | with a grant | yes | no | yes | yes |
| ChildOrchestrator | no | with a grant, within depth | yes | no | no | yes |
| Worker | no | no | no | no | no | yes |
| UiaWorker | no | no | no | no | no | policy |
| AgentSteward | no | no | no | no | no | policy |
| AgentTool | no | no | no | no | no | nested tools by policy |

"With a grant" means that the caller's own definition names the child
orchestrator in `[spawn] child_orchestrators`, or lists `"*"` there where its
role allows that (§8.4). The table is an upper bound: which workers a caller
may start also depends on its `[delegation] targets` (§8.4).

No user definition, family, clan, mixin, plugin metadata, or organization template may override this table.

---

## 4. Definition Layers

Definitions are resolved through explicit layers.

```text
1. Built-in Harwness definitions
2. Installed agent packs
3. User-global definitions
4. Workspace definitions
5. Project overlays
6. Run-local instantiation overrides
```

Recommended locations:

```text
harwness built-ins
  embedded://agents/
  embedded://families/
  embedded://policies/

installed packs
  ~/.config/harwness/packs/<pack-id>/

user-global
  ~/.config/harwness/agents/
  ~/.config/harwness/families/
  ~/.config/harwness/organizations/
  ~/.config/harwness/policies/

workspace
  <workspace>/.harwness/agents/
  <workspace>/.harwness/families/
  <workspace>/.harwness/organizations/
  <workspace>/.harwness/policies/

project
  <project>/.harwness/overlays/

run-local
  persisted in the run snapshot, not silently written back to source TOML
```

Later layers may refine earlier layers only through explicit merge operations.

---

## 5. Namespaced Identifiers

Every reusable definition has a stable namespaced ID.

```toml
id = "harwness.agent.focused-pure-coding@1"
id = "acme.agent.rust-pqc-worker@1"
id = "harwness.family.focused-coding@1"
id = "acme.organization.crypt-guard-release@2"
```

The syntax is:

```text
<namespace>.<kind>.<name>@<major-version>
```

Examples of kinds:

```text
agent
family
organization
policy
context
return
model-routing
verification
toolset
mixin
```

The major version is part of compatibility resolution.

Definitions should also include a full semantic version:

```toml
version = "1.4.0"
```

---

## 6. Single Base Plus Explicit Mixins

To avoid ambiguous multiple inheritance, each definition may have:

- zero or one `extends` base;
- zero or more ordered `mixins`.

```toml
extends = "harwness.agent.worker-base@1"

mixins = [
  "harwness.mixin.rust-coding@1",
  "harwness.mixin.file-scoped-write@1",
  "acme.mixin.no-clone-preference@1",
]
```

`extends` provides the structural base.

`mixins` provide reusable additive policy fragments.

Mixins may not change the role.

A mixin that requires a role declares that requirement:

```toml
id = "harwness.mixin.file-scoped-write@1"
version = "1.0.0"

[requires]
roles = ["worker"]
```

`[selection]` and `[delegation] pass_on_tools` are not inherited through
`extends` and cannot come from a mixin (§8.4).

---

## 7. Explicit Merge Semantics

Harwness must not use an invisible recursive TOML merge.

Each inherited field follows one explicit operation:

```text
replace
append
prepend
remove
intersect
min
max-within-parent
```

A user overlay may express:

```toml
[patch.tools]
append = ["cargo-test", "cargo-clippy"]
remove = ["web-search"]

[patch.context.must_include]
append = ["task.acceptance_criteria"]

[patch.limits]
max_tool_calls = { min = 24 }
max_context_tokens = { min = 24000 }

[patch.models.preferred]
replace = ["anthropic/claude-sonnet-5", "openai/gpt-5.6-codex"]
```

For authority-bearing sets, only `intersect` and removal are allowed:

```toml
[patch.authority.capabilities]
intersect = ["filesystem.read", "filesystem.write.scoped", "process.spawn.sandboxed"]
```

Attempts to append authority fail validation.

**Implementation status (IR v2, #22 wave 1).** All seven operators are
implemented in `harw-agent-dsl/src/merge.rs`, which is authoritative:

| Operator | Applies to | Result |
|---|---|---|
| `replace` | any value | the given value |
| `append` / `prepend` | arrays | given elements after / before the inherited ones |
| `remove` | arrays | inherited elements minus the given ones |
| `intersect` | arrays | only elements present in both |
| `min` | numbers | the smaller of the inherited and the given value; a patch can only tighten |
| `max-within-parent` | numbers | the given value, but never more than the parent's value; asking for more is a diagnostic, not a silent clamp |

Patch paths may be nested. `[patch.context.must_include]` addresses the
key `must_include` inside `[context]`, and `[patch.limits]` with
`max_tool_calls = { min = 24 }` addresses a single key of `[limits]`.
A path that does not name an inherited field, an operator applied to a
value of the wrong type, and a non-reducing operator on an
authority-bearing set are all errors with a `HARW-PATCH-*` or `HARW-AUTH-*`
diagnostic (§20). Earlier versions ignored nested patch paths silently.

`[patch.persona.<section>.<field>]` changes one inherited Persona field. Lists
accept `set` (or `replace`), `prepend`, `append`, `remove` and `intersect`;
other fields accept only `set` (or `replace`). Using `set` and `replace`
together is an error. `unset = true` stands alone and drops an inherited
descriptive value; it does not apply to learning or evolution settings.
Learning and evolution settings can be patched, but only a definition in the
user-global layer can widen them. Every other layer can only narrow them, and a
wider request is an error. Narrowing evolution also lowers inherited reflection
bindings. Errors are reported as `HARW-SCHEMA-008`.

`[persona.reflection.<field-id>]` limits how one field may learn. It requires
`sources`, `purpose` and `mode`. `seed`, `bounds.max_chars` and
`bounds.max_entries` are optional. A binding only narrows the learning and
evolution settings and cannot be patched. An invalid binding is reported as
`HARW-PARSE-002`. `harw uia persona ... show` lists each binding and why an
unsupported one is disabled.

Four values are never merged element by element: `[selection]`,
`[delegation] targets`, `[delegation] pass_on_tools` and
`[spawn] child_orchestrators`. A definition that states one of them replaces
the inherited value as a whole (§8.4).

---

## 8. Core Agent Definition Syntax

Example: built-in pure coding worker.

```toml
schema = "harwness.agent/v1"
id = "harwness.agent.focused-pure-coding@1"
version = "1.0.0"

extends = "harwness.agent.worker-base@1"

name = "Focused Pure Coding Task Agent"
description = "Implements one bounded coding task without redesigning architecture."

role = "worker"
specialization = "focused-pure-coding"

[compatibility]
min_harwness = "0.1.0"

[binding]
required = "plan-node"
requires_parent_orchestrator = true

[work]
mode = "implementation"
may_research_web = false
may_change_plan = false
may_change_architecture = false
may_spawn_agents = false
may_invoke_agent_tools = true

[scope]
mode = "declared-write-set"
require_base_revision = true
require_plan_revision = true
reject_out_of_scope_diff = true

[context]
policy = "harwness.context.focused-worker@1"
budget_tokens = 18000
include_full_transcript = false
load_details = "on-demand"

[return]
contract = "harwness.return.coding-task@1"
rerun_parent_on_success = true
rerun_parent_on_failure = true
reset_tool_choice = true

[tools]
policy = "harwness.toolset.focused-coding@1"
default_choice = "auto"
forced_choice_scope = "single-turn-single-use"

[models]
routing = "harwness.model-routing.focused-coding@1"

[verification]
profile = "harwness.verification.rust-focused-task@1"

[limits]
max_tool_calls = 40
max_agent_tool_calls = 4
max_wall_time_seconds = 1800
```

Under IR v2 every table above is lowered into a typed section of `AgentIr`
([`agent-ir-v1.md`](agent-ir-v1.md) §6) or rejected with a diagnostic. No
table is read out of band, and none is dropped silently.

### 8.1 Model preferences: `[models]`

`[models]` states which model an agent prefers and what it needs at
runtime. It is lowered into the `Models` section of `AgentIr`; the
compiler's `ResolveModels` pass copies `required_env` into the rights
manifest of a compiled agent.

```toml
[models]
provider = "anthropic"
model = "claude-sonnet-5"
effort = "high"
fallbacks = ["openai/gpt-5.6-codex", "ollama/qwen3-coder"]
required_env = ["ANTHROPIC_API_KEY"]
```

| Key | Type | Meaning |
|---|---|---|
| `provider` | string | preferred provider id |
| `model` | string | preferred model id at that provider |
| `effort` | string | reasoning effort: `minimal`, `low`, `medium`, `high`, `xhigh` or `max` |
| `fallbacks` | array of `"provider/model"` | tried in order when the preferred model is unavailable |
| `required_env` | array of strings | environment variables the agent needs (for example API keys); read through `env:` references, never stored in the definition or an artifact |

Model preferences are behavior, not authority (§19): a user overlay may
change them, and a runtime without the preferred model falls back or
reports an error instead of running a different agent.

### 8.2 Binary settings: `[binary]`

`[binary]` configures the standalone binary that `harw agent build`
produces from this definition (**planned in #22**, see
[ADR 0001](../adr/0001-agent-compiler.md) and the
[agent compiler guide](../guides/agent-compiler.md)). It is lowered into the
`Binary` section of `AgentIr` and has no effect when the definition runs
inside harw.

```toml
[binary]
name = "evidence-critic"
interfaces = ["cli", "mcp"]
default_interface = "cli"
child_execution = "job"
```

| Key | Type | Meaning |
|---|---|---|
| `name` | string | file name of the built binary and name it reports on `--version`; defaults to the specialization |
| `interfaces` | array | interfaces built in by default: `cli` (one-shot), `repl`, `mcp`, `http`, `tui` |
| `default_interface` | string | the interface used when none is chosen at runtime; must be one of `interfaces` |
| `child_execution` | string | how the binary runs its child agents: `"job"` or `"in-process"`; defaults to `"job"` |

`harw agent build --interface …` overrides `interfaces` for one build; at
runtime `--interface` picks one of the interfaces that were built in. An
unknown interface name, an empty list and a `default_interface` outside
the list are `HARW-BINARY-*` errors (§20).

`child_execution` controls how a compiled binary starts its child agents
(delegation targets and child orchestrators). `"job"`, the default for
compiled binaries, starts each child as a separate process through the job
system (`harw-tool-job`): the same binary re-invoked as
`--child <agent-id> --child-protocol stdio`, with process group control,
logs and crash containment. `"in-process"` keeps the legacy in-process
spawner instead. Inside harw itself, child agents always run in-process
regardless of this key — it only takes effect in a compiled binary. An
unknown `child_execution` value is `HARW-BINARY-006`. The default `"job"`
never appears in the IR JSON and never changes the v7 snapshot hash (§18):
it is written into `AgentIr` only when a definition sets it explicitly to
something other than `"job"`.

### 8.3 WorkDriver settings: `[work_driver]`

`[work_driver]` is an optional table for orchestrator definitions that may
run a WorkDriver: a loop that hands work items to a worker role, optionally
has an evaluator role judge the results, runs verification commands and
stops after a bounded number of iterations or when progress stalls. It is
lowered into `AgentIr.work_driver` (`WorkDriverSpec`). No shipped
definition sets it yet.

```toml
[delegation]
targets = ["executor", "critic"]

[work_driver]
worker_role = "executor"
judge_role = "critic"
max_iterations = 8
max_parallel_workers = 4
max_attempts_per_worker = 3
stall_iterations = 2
verify = ["cargo test -p harw-agent-dsl"]
token_budget = 500000
wall_budget_secs = 3600
```

| Key | Type | Default | Range | Meaning |
|---|---|---|---|---|
| `worker_role` | string | — (required) | role name | role the driver delegates work items to |
| `judge_role` | string | none | role name | optional evaluator role that judges worker results |
| `max_iterations` | integer | `8` | `1..=1000` | upper bound of driver iterations |
| `max_parallel_workers` | integer | `4` | `1..=64` | workers running at the same time |
| `max_attempts_per_worker` | integer | `[lifecycle] max_attempts`, else `4` | `1..=100` | attempts per work item, including the first |
| `stall_iterations` | integer | `2` (at most `max_iterations`) | `1..=max_iterations` | iterations without progress before the driver stops |
| `verify` | array of strings | `[]` | non-blank | verification commands, one per entry (the same shape as `[verification] commands`, which is not copied implicitly) |
| `token_budget` | integer | none | `>= 1` | token budget of the whole drive |
| `wall_budget_secs` | integer | none | `>= 1` | wall-clock budget of the whole drive in seconds |

Role names match `[a-z0-9][a-z0-9._-]{0,63}`. A work driver is authority,
not behavior: the table grants no new right, it only uses the right to
delegate the definition already has. The lowering therefore requires an
orchestrator role (one that may spawn workers, §3), a spawn depth above 0,
and `worker_role` (and `judge_role`, if set) listed as a spawn target in
`[delegation] targets` or `[spawn] child_orchestrators`. Whether the named
role exists in the roster is checked by the consumer that knows the
roster.

Diagnostics (§20): an unknown key is `HARW-DRIVER-001`, a value outside
its range `HARW-DRIVER-002`, a missing or malformed role reference
`HARW-DRIVER-003`, missing delegation rights `HARW-DRIVER-004`, a blank
`verify` entry `HARW-DRIVER-005`. A wrongly typed value is
`HARW-PARSE-003` and a negative integer `HARW-PARSE-004`, as everywhere.
Without the table, `work_driver` does not appear in the IR JSON at all, so
the canonical form and the v7 snapshot hash (§18) of every existing
definition are unchanged.

### 8.4 Selection, pass-on tools and child-orchestrator grants

These keys state what an agent is for, whom it may start and which tools it
may hand to its children.

```toml
[selection]
task_kinds = ["coding", "refactoring"]
keywords = ["rust", "cargo", "compile"]
requires = ["fs.read"]

[delegation]
targets = ["explorer", "executor"]
pass_on_tools = ["shell.exec"]

[spawn]
child_orchestrators = ["research-orchestrator"]
```

**`[selection]`** is the data the runtime chooses an agent by. It grants
nothing. An agent without the table is found by its name only.

| Key | Type | Meaning |
|---|---|---|
| `task_kinds` | array of strings | at most 4 lowercase labels without whitespace; may be empty |
| `keywords` | array of strings | at most 24 words that suggest this agent |
| `generic` | boolean | marks the general agent of its role group. Only one definition of the owner can replace the built-in one; the claim of a bundled or project definition is ignored with a warning |
| `requires` | array of strings | tools the agent cannot work without: a subset of its resolved `tools.admitted`. If its parent cannot pass one of them on, the agent does not start |

The table of the same name in a context policy (§12) is a different one: it
orders context fragments and has nothing to do with choosing an agent.

**`[delegation] targets`** declares the workers an orchestrator may start.
Every start path checks it: the handoff tools, `agents.delegate`, waves and
starts by the runtime itself. A role other than `user-interface` that does not
state the key may start no worker, and `[]` also means none. A list without any
custom agent still lets custom workers through; a list that names one admits
only the workers it names.

**`[delegation] pass_on_tools`** names tools the agent may hand to its
children. The agent itself can never call them because of this list. A tool may
therefore be in both `[tools] forbidden` and `pass_on_tools`: `forbidden`
covers the agent's own calls. The runtime cuts the list with what the agent's
own parent may pass on. A user interface passes on only the tools it holds
itself.

**`[spawn] child_orchestrators`** names the child orchestrators the agent may
start:

| Value | Meaning |
|---|---|
| exact names | only these |
| `["*"]` | every child orchestrator of the roster; only for the roles `root-orchestrator` and `user-interface` |
| `[]` | none |
| key missing | `user-interface`: the same as `["*"]`; every other role: none |

A child's grants are always cut with those of its parent, so `*` below a
narrower parent opens nothing.

**Denying a target.** `forbidden = ["transfer_to_<name>"]` under `[tools]` in
the definition of the user interface denies that target for the whole tree, not
only for the user interface. In any other definition the entry only hides the
target from the model of that agent. The runtime can still start a declared
target, as the matrix game master does with its seats.

**Inheritance.** `[selection]` and `pass_on_tools` never come from an
`extends` base; every definition states them itself. An own `targets` or
`child_orchestrators` replaces the inherited list, also when it is `[]`. A
higher layer of the same definition (§4) replaces each of the four values it
states and leaves the others alone. A mixin or a patch may set neither
`[selection]` nor `pass_on_tools`.

Diagnostics (§20):

| Code | Cause |
|---|---|
| `HARW-SCHEMA-009` | a task kind is not a lowercase label without whitespace |
| `HARW-SCHEMA-010` | more than 4 task kinds or 24 keywords |
| `HARW-RESOLVE-008` | a mixin or a patch sets `[selection]` or `pass_on_tools` |
| `HARW-TOOL-004` | `requires` names a tool the definition does not admit |
| `HARW-ROLE-002` | the role may not list child orchestrators at all |
| `HARW-ROLE-003` | `*` in a role other than `root-orchestrator` and `user-interface` |

Fields that are not set do not appear in the IR JSON, so the v7 snapshot hash
(§18) of definitions without them is unchanged. An artifact that carries
`[selection]`, `pass_on_tools` or an explicit `child_orchestrators` of a user
interface needs a runner that announces the capability
`agent-ir-selection-v1`.

---

## 9. User Extension Example

A user may build on the pure coding worker:

```toml
schema = "harwness.agent/v1"
id = "acme.agent.rust-pqc-pure-coder@1"
version = "1.0.0"

extends = "harwness.agent.focused-pure-coding@1"

name = "Rust PQC Pure Coding Agent"
description = "A file-scoped Rust worker for cryptographic code with explicit ownership discipline."

mixins = [
  "harwness.mixin.rust-coding@1",
  "acme.mixin.cryptographic-zeroize@1",
  "acme.mixin.explicit-ownership-elevation@1",
]

[patch.models.preferred]
replace = [
  "anthropic/claude-opus-4.8",
  "openai/gpt-5.6-codex",
]

[patch.tools]
remove = ["web-search", "web-fetch"]
append = ["cargo-test", "cargo-clippy", "cargo-fmt"]

[patch.context.must_include]
append = [
  "project.philosophy",
  "project.cryptographic_invariants",
  "task.required_trait_contract",
]

[patch.context.may_include]
remove = ["global.user_memory", "unrelated_run_history"]

[patch.verification.commands]
append = [
  "cargo test -p ${crate} --lib",
  "cargo clippy -p ${crate} --all-targets -- -D warnings",
]

[custom]
ownership_style = "borrow-first"
secret_clone_policy = "forbidden"
zeroize_required = true
```

The `[custom]` table is preserved as namespaced user metadata.

It does not affect authority unless a registered compiler extension understands and validates the fields.

---

## 10. Specialization Contracts

Specializations are registered by Rust code or installed plugins.

TOML selects and configures a specialization; it does not dynamically create executable Rust behavior from arbitrary strings.

```rust
pub trait AgentSpecialization<R: AgentRole>: sealed::Sealed {
    type Config: DeserializeOwned + Validate;
    type Return: Serialize + DeserializeOwned;
    type ContextPolicy: ContextCompiler<R>;
    type ToolPolicy: ToolResolver<R>;
}
```

A registry maps DSL names to typed compilers:

```rust
registry.register::<Worker, FocusedPureCoding>(
    "focused-pure-coding",
    focused_pure_coding_schema(),
);
```

User-created agents may freely combine registered specializations, policies, mixins, and templates.

A user wishing to create an entirely new specialization implementation may install a trusted plugin that registers:

- its config schema;
- role compatibility;
- tool policy;
- context compiler;
- return schema;
- validation hooks.

---

## 11. Focused Agent Specializations

### 11.1 Focused Coding Orchestrator

Valid roles:

```text
RootOrchestrator
ChildOrchestrator
```

```toml
schema = "harwness.agent/v1"
id = "harwness.agent.focused-coding-orchestrator@1"
version = "1.0.0"

extends = "harwness.agent.orchestrator-base@1"

name = "Focused Coding Orchestrator"
specialization = "focused-coding-orchestrator"

[roles]
allowed = ["root-orchestrator", "child-orchestrator"]

[planning]
requires_plan = true
requires_dependency_graph = true
requires_write_set_partition = true
requires_acceptance_criteria = true

[delegation]
allowed_worker_specializations = [
  "focused-pure-coding",
  "focused-coding-planning",
  "focused-deps-doc-artifact-researcher",
  "focused-docs-web-researcher",
  "focused-in-code-docs-writer",
  "focused-docs-update",
  "focused-obsidian-vault-update",
  "focused-verification",
]
child_orchestrators = "within-runtime-depth"
workers = "within-budget"

[context]
policy = "harwness.context.coding-orchestrator@1"
include_full_worker_transcripts = false
aggregate_returns = true
details = "artifact-references"

[return]
rerun_on_child_return = true
rerun_on_worker_return = true
rerun_on_tool_return = true
reset_tool_choice = true
```

### 11.2 Focused Coding Planning Task Agent

This is a worker that produces a plan artifact.

It does not mutate the authoritative plan directly.

```toml
id = "harwness.agent.focused-coding-planning@1"
version = "1.0.0"

extends = "harwness.agent.worker-base@1"

role = "worker"
specialization = "focused-coding-planning"

[work]
mode = "plan-proposal"
may_change_plan = false
may_write_code = false

[tools]
policy = "harwness.toolset.planning-readonly@1"

[return]
contract = "harwness.return.plan-proposal@1"
```

### 11.3 Focused Dependency and Artifact Researcher

```toml
id = "harwness.agent.focused-deps-doc-artifact-researcher@1"
version = "1.0.0"

extends = "harwness.agent.worker-base@1"

role = "worker"
specialization = "focused-deps-doc-artifact-researcher"

[research]
sources = ["local-docs", "source-tree", "lockfiles", "artifacts", "release-notes"]
primary_sources_required = true
output = "structured-evidence"
may_write_code = false
```

### 11.4 Focused Web Documentation Researcher

```toml
id = "harwness.agent.focused-docs-web-researcher@1"
version = "1.0.0"

extends = "harwness.agent.worker-base@1"

role = "worker"
specialization = "focused-docs-web-researcher"

[research]
sources = ["official-docs", "official-repositories", "standards", "release-notes"]
freshness = "required"
primary_sources_required = true
output = "verified-research-records"
```

### 11.5 Focused In-Code Documentation Writer

```toml
id = "harwness.agent.focused-in-code-docs-writer@1"
version = "1.0.0"

extends = "harwness.agent.worker-base@1"

role = "worker"
specialization = "focused-in-code-docs-writer"

[work]
mode = "code-documentation"
allowed_mutations = ["comments", "rustdoc", "examples", "doctests"]
behavioral_code_changes = false
```

### 11.6 Focused Docs Update Agent

```toml
id = "harwness.agent.focused-docs-update@1"
version = "1.0.0"

extends = "harwness.agent.worker-base@1"

role = "worker"
specialization = "focused-docs-update"

[work]
mode = "documentation"
allowed_file_types = ["md", "mdx", "toml", "yaml"]
source_grounded = true
behavioral_code_changes = false
```

### 11.7 Focused Obsidian Vault Update Agent

```toml
id = "harwness.agent.focused-obsidian-vault-update@1"
version = "1.0.0"

extends = "harwness.agent.focused-docs-update@1"

role = "worker"
specialization = "focused-obsidian-vault-update"

[obsidian]
preserve_frontmatter = true
preserve_block_ids = true
preserve_wikilinks = true
update_backlinks = true
avoid_orphan_notes = true
canvas_updates = "explicit-only"
```

---

## 12. Context Policy Definitions

Context policies are reusable TOML definitions.

```toml
schema = "harwness.context/v1"
id = "harwness.context.focused-worker@1"
version = "1.0.0"

[budget]
tokens = 18000
reserved_for_output = 6000

[must_include]
items = [
  "agent.role_contract",
  "agent.specialization_contract",
  "task.objective",
  "task.acceptance_criteria",
  "task.write_scope",
  "task.forbidden_scope",
  "task.required_dependencies",
  "task.plan_revision",
  "task.base_revision",
  "new.trigger_return",
]

[should_include]
items = [
  "relevant.interface_contracts",
  "direct_dependency_returns",
  "current_failure_context",
]

[may_include]
items = [
  "recent_related_decisions",
  "selected_project_memory",
]

[exclude]
items = [
  "full_parent_transcript",
  "sibling_transcripts",
  "unrelated_plan_nodes",
  "global_user_history",
  "successful_raw_tool_logs",
]

[selection]
priority = true
severity = true
relevance_weight = true
confidence = true
freshness = true

[details]
mode = "references"
load_on_demand = true
```

---

## 13. Return Contracts and LLM Reruns

Every terminal tool, worker, or child return is persisted before the parent rerun.

```toml
schema = "harwness.return/v1"
id = "harwness.return.coding-task@1"
version = "1.0.0"

[fields]
required = [
  "agent_id",
  "plan_node_id",
  "outcome",
  "summary",
  "changed_paths",
  "verification",
  "artifacts",
  "priority",
  "severity",
  "state_revision_after",
]

optional = [
  "blockers",
  "warnings",
  "suggested_next_actions",
]

[delivery]
persist_before_enqueue = true
enqueue_parent_inbox = true
trigger_parent_rerun = true
include_full_transcript = false

[tool_state]
reset_tool_choice = true
reset_forced_tool = true
reset_parallel_batch = true
reset_pending_invocation = true
default_next_choice = "auto"
```

The rerun is a new turn with:

```text
same agent identity
same run-tree binding
same plan binding
new turn ID
new trigger
new context compilation
new resolved tool view
reset tool-choice state
```

---

## 14. Agent Families

A family is a reusable design and policy bundle.

```toml
schema = "harwness.family/v1"
id = "harwness.family.focused-coding@1"
version = "1.0.0"

name = "Focused Coding Family"

[orchestrators]
allowed = [
  "harwness.agent.focused-coding-orchestrator@1",
]

[workers]
allowed = [
  "harwness.agent.focused-pure-coding@1",
  "harwness.agent.focused-coding-planning@1",
  "harwness.agent.focused-deps-doc-artifact-researcher@1",
  "harwness.agent.focused-docs-web-researcher@1",
  "harwness.agent.focused-in-code-docs-writer@1",
  "harwness.agent.focused-docs-update@1",
  "harwness.agent.focused-obsidian-vault-update@1",
  "harwness.agent.focused-verification@1",
]

[defaults]
context_policy = "harwness.context.coding-orchestrator@1"
verification_profile = "harwness.verification.rust-workspace@1"

[invariants]
research_before_greenfield_plan = true
contracts_before_fanout = true
disjoint_write_sets = true
workers_are_pure_implementers = true
workspace_barrier_required = true
```

Users can extend the family:

```toml
schema = "harwness.family/v1"
id = "acme.family.crypt-guard-coding@1"
version = "1.0.0"

extends = "harwness.family.focused-coding@1"

[patch.workers.allowed]
append = [
  "acme.agent.rust-pqc-pure-coder@1",
  "acme.agent.crypto-verification@1",
]

[patch.invariants]
append = [
  "secret_types_never_clone",
  "zeroize_on_drop",
  "fips_mapping_evidence_required",
]
```

---

## 15. Root Organization Templates

A RootOrchestrator may instantiate an organization template.

```toml
schema = "harwness.organization/v1"
id = "harwness.organization.software-project@1"
version = "1.0.0"

name = "Software Project Organization"

[root]
agent = "harwness.agent.focused-coding-orchestrator@1"
family = "harwness.family.focused-coding@1"

[[clans]]
id = "research"
name = "Research Clan"
leader = "harwness.agent.focused-coding-orchestrator@1"
family = "harwness.family.focused-coding@1"
plan_scope = "research/*"
child_depth_cost = 1

[[clans]]
id = "implementation"
name = "Implementation Clan"
leader = "harwness.agent.focused-coding-orchestrator@1"
family = "harwness.family.focused-coding@1"
plan_scope = "implementation/*"
child_depth_cost = 1

[[clans]]
id = "verification"
name = "Verification Clan"
leader = "harwness.agent.verification-orchestrator@1"
family = "harwness.family.verification@1"
plan_scope = "verification/*"
child_depth_cost = 1

[[cells]]
id = "provider-adapters"
clan = "implementation"
kind = "fanout"
barrier = "all-terminal"
write_partition = "required"
members_from_plan = "implementation/providers/*"
```

A user may build on it:

```toml
schema = "harwness.organization/v1"
id = "acme.organization.harwness-development@1"
version = "1.0.0"

extends = "harwness.organization.software-project@1"

[[patch.clans.append]]
id = "memory"
name = "Memory Systems Clan"
leader = "harwness.agent.focused-coding-orchestrator@1"
family = "acme.family.harwness-memory@1"
plan_scope = "memory/*"
child_depth_cost = 1

[[patch.clans.append]]
id = "agent-runtime"
name = "Agent Runtime Clan"
leader = "harwness.agent.focused-coding-orchestrator@1"
family = "harwness.family.focused-coding@1"
plan_scope = "agents/*"
child_depth_cost = 1
```

Organization templates may create only descendants inside one Root run-tree.

They may never declare additional roots.

---

## 16. Dynamic User Creation

Users should be able to create definitions through:

- direct TOML editing;
- CLI commands;
- TUI forms;
- an authorized UIA workflow;
- imported agent packs;
- project templates.

Example CLI:

```text
harwness agent new acme.agent.rust-api-worker@1 \
  --extends harwness.agent.focused-pure-coding@1

harwness agent validate acme.agent.rust-api-worker@1

harwness family new acme.family.backend@1 \
  --extends harwness.family.focused-coding@1

harwness org instantiate acme.organization.harwness-development@1 \
  --goal goal_01J...
```

The UIA may help author definitions, but it only proposes file changes.

The runtime validates and persists them.

### 16.1 The `harw agent` compiler commands

> Status: **planned in #22** (wave 2). The `harwness agent …` lines above
> remain illustrative; the commands below are the decided CLI surface.

The compiler is exposed as four subcommands of `harw agent`:

```text
harw agent check   <name|path>                       # diagnostics only
harw agent build   <name|path> [--interface cli,repl,mcp,http,tui]
                               [--native] [-o <out>] [--target <triple>]
harw agent inspect <binary|artifact>                 # manifest, hash, interfaces, skills
harw agent run     <artifact> [task]                 # run an artifact without building
```

- `check` runs the pipeline of §17 up to and including the compiler passes
  and prints diagnostics (§20). It exits non-zero on any error.
- `build` also runs a backend (§17) and writes one executable. Builds run
  as a job with progress in the panel.
- `inspect` reads an artifact or a built binary and shows its rights
  manifest, artifact hash, interfaces and embedded skills. It verifies the
  hash first.
- `run` executes an artifact directly, with the same rights rules as a
  built binary.

Inside harw, `/agent build` offers the same build, and agents may call an
`agents.build` tool. That tool carries rights like `shell.exec` and always
needs approval. User guide: [`guides/agent-compiler.md`](../guides/agent-compiler.md).

---

## 17. Definition Compiler Pipeline

TOML definitions are not used directly at runtime.

They pass through a compiler:

```text
discover
→ parse
→ resolve IDs and versions
→ load base
→ apply ordered mixins
→ apply explicit patches
→ validate schemas
→ validate role compatibility
→ validate authority monotonicity
→ validate organization graph
→ resolve policies
→ freeze snapshot
→ compute definition hash
→ compile typed definition
```

**IR v2 and the agent compiler.** With [ADR 0001](../adr/0001-agent-compiler.md)
the pipeline becomes concrete. Stages 1–3 exist inside harw; stages 4–5
belong to `harw-agent-compiler` and are **planned in #22**.

```text
1. frontend     discover → parse → resolve IDs and versions → load base
                → apply mixins → apply patches (all §7 operators, nested paths)
                (harw-agent-dsl: parse.rs, resolve.rs, merge.rs)
2. lowering     lower_v2(resolved, sources) → AgentIr
                schema "harwness.agent-ir/v2"; every table lowered or rejected;
                instructions and context programs bound; snapshot hash v7
3. view         ExecutableAgentIr = From<&AgentIr>  → runtime inside harw
4. passes       ValidateRoles     role and spawn matrix admissible
                RightsCheck       manifest ≤ base role ≤ author ceiling
                ResolveSkills     skills from the SkillIndex, content embedded
                ReachableTools    tool providers the admitted tools need
                PruneUnusedTools  drop providers nothing reaches
                ResolveModels     model preferences; required env into the manifest
                DeriveRequirements execution requirements (target, sandbox, kernel; PL-90)
                ChildClosure      embed children; union their requirements into the parent
5. backend      A (default): artifact appended to the prebuilt harw-agent-runner
                B (--native): generated Rust crate, only needed features, cargo build
```

Every stage reports diagnostics with stable codes (§20) and stops at the
first stage that produced an error. Both backends embed the same artifact
([`agent-artifact-v1.md`](agent-artifact-v1.md)), so the artifact hash
does not depend on the backend.

Child depth in `ChildClosure` mirrors the runtime, which caps a child at the
smaller of the inherited remaining depth and its own `max_depth`: a child
stating a larger `max_depth` is no conflict. `HARW-BUILD-013` reports depth
only when the embedded family below a child is deeper than the parent's
`max_depth` (under `max_depth = 0` that is any child). Among generic writing
workers, only the definition `harwness.agent.test-engineer@1` may hold
`cargo.test_one`, and it may not pass it on.

The Rust types below are the original design sketch. The implemented IR
is `AgentIr` ([`agent-ir-v1.md`](agent-ir-v1.md) §6); the typed
`CompiledAgentDefinition<R, S>` remains a design direction.

Rust representations:

```rust
pub struct RawAgentDefinition {
    pub schema: String,
    pub id: DefinitionId,
    pub version: Version,
    pub extends: Option<DefinitionRef>,
    pub mixins: Vec<DefinitionRef>,
    pub role: AgentRoleId,
    pub specialization: String,
    pub tables: toml::Table,
}

pub struct ResolvedAgentDefinition {
    pub id: DefinitionId,
    pub version: Version,
    pub provenance: ResolutionTrace,
    pub role: AgentRoleId,
    pub specialization: SpecializationId,
    pub context: ResolvedContextPolicy,
    pub tools: ResolvedToolPolicy,
    pub models: ResolvedModelPolicy,
    pub return_contract: ResolvedReturnContract,
    pub authority: AuthorityCeiling,
}

pub struct CompiledAgentDefinition<R, S>
where
    R: AgentRole,
    S: AgentSpecialization<R>,
{
    pub identity: DefinitionIdentity,
    pub config: S::Config,
    pub policies: CompiledPolicies<R>,
    _role: PhantomData<R>,
}
```

At the dynamic boundary:

```rust
pub enum AnyCompiledAgentDefinition {
    UserInterface(CompiledAgentDefinition<UserInterfaceAgent, UserInterfaceSpecialization>),
    RootCoding(CompiledAgentDefinition<RootOrchestrator, FocusedCodingOrchestrator>),
    ChildCoding(CompiledAgentDefinition<ChildOrchestrator, FocusedCodingOrchestrator>),
    PureCoding(CompiledAgentDefinition<Worker, FocusedPureCoding>),
    Planning(CompiledAgentDefinition<Worker, FocusedCodingPlanning>),
    // registered variants or erased validated plugin definitions
}
```

---

## 18. Frozen Run Snapshots

A running agent must not silently change when a user edits its TOML.

At admission, the runtime stores:

```text
definition ID
resolved version
definition hash
full resolved snapshot
policy hashes
model-routing snapshot
organization revision
plan revision
```

Changes affect new instances by default.

An active run may upgrade only through an explicit migration:

```text
propose definition upgrade
→ compute semantic diff
→ identify affected agents
→ validate compatibility
→ pause or drain affected work
→ create new organization revision
→ resume with migrated definitions
```

**IR v2.** The resolved snapshot is the canonical JSON of `AgentIr`, and
the definition hash is its v7 snapshot hash, which covers the version, the
instructions, the skill content hashes and the rights manifest
([`agent-ir-v1.md`](agent-ir-v1.md) §6.2).

**The artifact as the frozen snapshot** (**planned in #22**). A compiled
agent takes this one step further: the artifact
([`agent-artifact-v1.md`](agent-artifact-v1.md)) *is* the frozen snapshot.
It holds the `AgentIr` header and every input the agent reads at runtime
(instructions, skills, knowledge, context programs, templates) with a
BLAKE3 hash each, plus a hash over the whole artifact. A built binary
reads nothing from `~/.harw` or the definition layers, so editing a TOML
file cannot change it; only a new build can. The upgrade path above does
not apply to compiled agents: a new definition means a new binary with a
new artifact hash.

---

## 19. User Overrides and Safety

Users may override:

- names and descriptions;
- model preferences;
- context budgets within system limits;
- tool subsets;
- verification commands;
- return verbosity;
- family membership;
- organization templates;
- clan structure;
- worker specializations;
- project-specific invariants;
- custom metadata.

Users may not override:

- the closed role set;
- the Root admission rule;
- the spawn matrix;
- parent bindings;
- run-tree identity;
- role-required lifecycle transitions;
- authority ceilings;
- lease and fencing requirements;
- persist-before-rerun ordering;
- tool-choice reset after terminal returns;
- runtime validation.

---

## 20. Diagnostics

Validation errors should be precise and source-aware.

Example:

```text
error[HARW-AUTH-004]:
  definition `acme.agent.experimental-worker@1` attempts to append
  capability `agent.spawn.child-orchestrator`

  workers may not spawn durable agents

  inherited from:
    harwness.agent.worker-base@1

  invalid patch:
    agents/experimental-worker.toml:27:1

  allowed fix:
    remove the capability, or change the definition to a permitted
    child-orchestrator specialization
```

Example organization error:

```text
error[HARW-ORG-011]:
  clan `provider-research` declares a RootOrchestrator as leader

  organizations may contain only the existing root plus descendants;
  a clan leader must be a ChildOrchestrator
```

### 20.1 Diagnostic codes

With IR v2 every diagnostic carries a stable code `HARW-<AREA>-NNN`, a
severity (`error`, `warning`, `note`), a source location
(`file:line:column`, taken from TOML spans) and a help text. `harw agent
check` prints them in the format above. The catalog in
`harw-agent-dsl/src/diagnostics.rs` is authoritative: it lists every code,
and a code is never reused for a different meaning. The areas are:

| Area | Covers | Example |
|---|---|---|
| `PARSE` | TOML syntax, wrongly typed values (formerly read as absent) | a string where a number is expected |
| `SCHEMA` | the `schema` field, unknown tables or keys | `schema = "harwness.agent/v9"` |
| `RESOLVE` | IDs, versions, `extends`, mixins, cycles | unknown base definition |
| `PATCH` | patch paths and operators (§7) | nested path that names no inherited field |
| `AUTH` | authority monotonicity and ceilings | `HARW-AUTH-004` above |
| `ROLE` | role compatibility, spawn matrix | worker declares a spawn target |
| `TOOL` | tool surface, unknown tools, providers | admitted tool not in the capability catalog |
| `CTX` | context policy and program binding | unknown context program |
| `RETURN` | return contracts and validators | unknown return contract (formerly a silent `Text` fallback) |
| `MODEL` | `[models]` | `effort` outside the allowed values |
| `SKILL` | skill references and content | skill not found in the `SkillIndex` |
| `BINARY` | `[binary]` and interface selection | `default_interface` not in `interfaces` |
| `DRIVER` | `[work_driver]` keys, ranges, role references and delegation rights | `worker_role` is not a spawn target |
| `ORG` | families, clans, organizations | `HARW-ORG-011` above |
| `BUILD` | compiler backends (**planned in #22**) | requested interface missing from the installed runner |

Codes shown in this document are examples. The number within an area is
assigned in the catalog, not here.

---

## 21. Recommended Repository Layout

```text
.harwness/
├── agents/
│   ├── rust-pqc-pure-coder.toml
│   ├── provider-researcher.toml
│   └── obsidian-update.toml
├── families/
│   ├── focused-coding.toml
│   └── crypt-guard.toml
├── organizations/
│   ├── software-project.toml
│   └── harwness-development.toml
├── policies/
│   ├── contexts/
│   ├── returns/
│   ├── tools/
│   ├── models/
│   └── verification/
├── mixins/
└── overlays/
    ├── development.toml
    └── release.toml
```

---

## 22. Central Design Invariants

1. Roles are closed and enforced by Rust.
2. User definitions are extensible through composition, not authority invention.
3. Every definition has a stable namespaced ID and version.
4. Each definition has at most one structural base.
5. Mixins are ordered and role-constrained.
6. Merge behavior is explicit.
7. Authority-bearing fields may only narrow inherited authority.
8. Specializations determine work contracts, not role authority.
9. Families are reusable design bundles.
10. Clans are run-local organizational subtrees.
11. Cells are temporary fan-out batches.
12. Organizations never create additional roots.
13. Only the UIA may request Root admission.
14. Workers never spawn durable agents.
15. Worker AgentTools remain bounded tool invocations.
16. Context is compiled per role and turn trigger.
17. Terminal returns persist before parent rerun.
18. Every rerun resets transient tool-choice state.
19. Running agents use frozen resolved snapshots.
20. Configuration changes require explicit migration for active runs.
21. User extensions may add metadata, policies, and templates.
22. Plugins may add registered specializations but cannot bypass role rules.
23. Validation errors must explain inheritance and source provenance.
24. The runtime, not TOML, owns authority, lifecycle, leases, and fencing.

---

## Conclusion

The Harwness Agent Definition DSL should feel expressive and pleasant:

```toml
extends = "harwness.agent.focused-pure-coding@1"

mixins = [
  "harwness.mixin.rust-coding@1",
  "acme.mixin.cryptographic-zeroize@1",
]

[patch.context.must_include]
append = ["project.cryptographic_invariants"]

[patch.tools]
remove = ["web-search"]
```

But the pleasant syntax compiles into hard Rust guarantees:

```text
User configuration
→ validated composition
→ authority reduction
→ frozen definition snapshot
→ typed agent instance
```

Users may build entire ecosystems of custom agents, families, clans, cells, and organization templates on top of Harwness.

They may extend how agents work.

They may not extend what the role hierarchy is allowed to do.
