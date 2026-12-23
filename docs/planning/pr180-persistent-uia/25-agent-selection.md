# 25 — Agent selection: the best defined agent per role, with strict rights

Status: PROPOSED; pinned PR180 178d986ba5585033cbbc75a8e512faab5219cb3d plus uncommitted edits by other agents, so line numbers may shift. Read from source; nothing built, run or implemented. Changes `docs/design/delegation-capabilities.md` and UIA routing.

Owner intent: starting an orchestrator must not always give the generic Root Orchestrator. Roles stay fixed in code, each role may have several definitions, and the best one is chosen automatically. Rights stay strict down to the last child.

## AS0 — Causes

**Selection**

- A UIA may start only root-role orchestrators (`harw-agent-dsl/src/roles.rs:92`, `can_spawn`). Coding-, research- and analysis-orchestrator are child orchestrators.
- Owner-defined root orchestrators are dropped without a warning (`harw-registry-defaults/src/roster.rs:353`).
- Root reaches three child orchestrators by name (`root-orchestrator.toml:132`). The seven bundled ones and all owner-defined ones are registered but unreachable.
- The UIA prompt says "Du siehst nur den Root-Orchestrator" (`knowledge/roles/uia.md:16`).
- Above 8 targets the model sees bare names (`harw-core/src/turn_loop/delegation/mod.rs:328`). The recommendation reads only skills and role (`harw-extension-api/src/capabilities.rs:284`). With no match it still recommends the first names alphabetically.

**Rights and definitions**

- Child tools are cut with what the orchestrator may call itself (`harw-core/src/child_controller.rs:9131`). Orchestrators forbid shell, write and web, so their executors, writers and web researchers start without those tools. Better selection alone would pick specialists that cannot work.
- With `extends`, a table of the base wins and the same table of the derived definition is discarded (`merge_tables` in `harw-agent-dsl/src/resolve.rs`). An owner orchestrator based on coding-orchestrator therefore loses its own `[delegation]` and `[spawn]` tables, and would lose `[selection]`. A higher layer of the same definition can only append to lists (`merge_overlay_tables`).
- With only home and profile loaded, the owner's profile is labelled `Project` (`harw-config/src/discovery.rs:866`). The layer label cannot tell the owner's definitions from a repository's.

## AS1 — Decision: specialist directly, root only for mixed work

A task in one field goes from the UIA straight to the matching specialised orchestrator. The generic root takes mixed or unclear tasks and uses the specialists as sub-orchestrators.

Reasons in the source:

- The binding owner decision calls root versus sub *positional*, not a rights class (`delegation-capabilities.md:98`).
- The limit check already counts either orchestrator role directly below a UIA (`background_children.rs:205`).
- Coding- and root-orchestrator have nearly the same tools; a "coding root" would duplicate a definition.
- The path has one level less: UIA → coding-orchestrator → worker.

| Task | Start |
| --- | --- |
| Small and clear | matching UIA worker, no orchestrator |
| One field | specialised orchestrator |
| Several fields or unclear | generic root with fitting sub-orchestrators |

`can_spawn` gains one upper bound, UserInterface → ChildOrchestrator. As for other callers, it also needs an exact grant. UIA → Worker stays forbidden.

**Position decides model, effort and budget.** Today a child orchestrator always gets the `sub_orchestrator` model (`harw-runtime/src/children.rs:133`) and the lower effort weight. Rerouted coding tasks would silently lose the owner's strong orchestrator model.

- Any orchestrator directly below a UIA uses the `root_orchestrator` model setting and effort weight. Below another orchestrator it uses the `sub_orchestrator` ones.
- Coding, research, analysis and child-orchestrator-base get the root's budget: 1,500,000 tokens, 600 tool calls, 14,400 s. Below a root nothing grows beyond the root's budget, because admission already cuts a child to what its parent has left (`tighten_agent_budget`).

## AS2 — Definitions

New optional data; roles stay a closed Rust enum:

```toml
[selection]
task_kinds = ["coding"]        # at most 4
keywords = ["code", "refactoring", "programmieren"]  # at most 24
generic = false
requires = ["shell.exec"]      # subset of admitted tools

[delegation]
targets = ["explorer", "executor"]
pass_on_tools = ["shell.exec", "fs.write"]
```

**Inheritance**

- `[selection]` and `pass_on_tools` are never inherited through `extends`, and mixins may not set them. Each orchestrator states what it is for and what it passes on.
- An own `delegation.targets` or `spawn.child_orchestrators` replaces the inherited list; an empty list means none.
- A higher layer of the same definition replaces all four when it states them. A definition can therefore always be narrowed.
- A definition without `[selection]` is chosen only by name; this gives a warning.

**Required tools.** Only tools in `requires` can block a start. Losing any other tool gives a visible warning. A custom definition without `requires` takes over the required tools of its built-in base role, as far as it admits them.

**Generic.** Each role has at most one generic definition. Built-in: root-orchestrator for orchestrators, uia-worker for UIA workers. An owner definition replaces it only by stating `generic = true` itself. If several do, the built-in stays and a warning names them. Repository and run-local definitions cannot be generic.

**Child-orchestrator grants**

- `child_orchestrators = ["*"]` means every child orchestrator admitted to the roster. The runtime expands it to exact names. It is allowed only for root orchestrators and UIAs.
- A UIA without the field gets `*`, so existing UIAs need no edit. `[]` means none.
- `forbidden = ["transfer_to_<name>"]` in a UIA definition blocks that target for the UIA and everything below it. Today the UIA's tool table is not applied to its session (`harw-runtime/src/assembly.rs:2575`), so only these entries are taken over.
- Personal UIA turns keep no delegation.

**Owner-defined root orchestrators** are admitted and clamped to the built-in root, or to the built-in root-role definition they extend: tools, `pass_on_tools`, depth, budget and grants. Built-in names still win. Every skipped definition and every clamped entry produces a warning with its reason.

**Origin.** Each definition is marked `owner` (home or active profile), `built-in`, `bundled` (shipped file and instructions unchanged), `project` or `run`. The least trusted contributing layer decides. A bundled file the owner has edited counts as `owner`.

## AS3 — Rights

```text
child tools       = child definition ∩ role ceiling ∩ parent.delegable
parent.delegable  = (own tools ∪ pass_on_tools) ∩ grandparent.delegable
child grants      = own grants ∩ parent grants
```

- `pass_on_tools` never lets the orchestrator call the tool itself. `forbidden` governs its own calls.
- Without `pass_on_tools`, behaviour equals today's cut. The generic base for custom orchestrators grants nothing; a constant in the roster only limits what such a definition may state.
- A root session's delegable set is its activation, plus `pass_on_tools` if it is a chosen agent definition. For a normal UIA the activation is already the full set; this plan makes that explicit but does not change it.
- The sandbox check stays the hard boundary: a tool on the list gives no write, process or network permission the parent lacks. An orchestrator started through a read-only wave therefore cannot start writing or executing workers.
- **Decision E1, 2026-12-22: yes, option (a).** An orchestrator may have commands run through its workers and never runs them itself. The right it has is the right to pass a tool on, so its pass-on list counts as part of what a child can get. Approval rules do not change; `job.suspend` and `job.resume` still always ask.
- Execution tools passed on (`shell.exec`, `job.start`, `job.suspend`, `job.resume`, `cargo.test_one`):

  | Orchestrator | Passes on | Why |
  | --- | --- | --- |
  | root | all five | bounds everything its sub-orchestrators pass on |
  | coding, implementation | all five | `executor` and `test-engineer`; coding reaches the latter without naming it, because its list names built-ins only |
  | debug | `cargo.test_one` | `test-engineer`; no target needs a shell |
  | research, analysis, matrix-game-master, dependency-research, evidence-review, intel-analysis, security-inspection, wargaming | none | no declared worker needs execution; unchanged |

  `job.status`, `job.logs`, `job.stop` and `job.list` need no entry, because these orchestrators hold them themselves. A definition over `child-orchestrator-base` may state all execution tools; one over another built-in role stays bounded by that role's own list.
- Only the executor gets the reducer `ExecuteWorkspace`: reading the workspace and running processes, cut with the parent's sandbox. No network, no write permission, no extra write roots.
- Mode changes cut the delegable set like the activation. Remote children use the same set.
- The review of new definitions counts `pass_on_tools` and child-orchestrator grants. An author cannot grant more than its own delegable set, and any increase over the base role needs the user's confirmation. Today neither would appear in the comparison (`claimed_rights_of` in `agent_definition_tools.rs`).

**Declared workers apply everywhere.** `[delegation].targets` governs worker targets on every start path, not only `delegate_wave`; child orchestrators are governed by the grants above. As today, undeclared custom workers pass if the list names built-ins only. The fallback to all roles when nothing matches is removed (`delegate_wave.rs:613`). This changes who is reachable:

| Caller | Change |
| --- | --- |
| Root | memory-steward, intel-scout and context-steward are added to its list and stay reachable |
| Root | the four security-triage roles are reached through analysis-orchestrator |
| Root | the four matrix seats are no longer reachable |
| Matrix game master | the four seat roles are added to its list so that its runner can start them; `forbidden` still hides them from the model |
| Other orchestrators | built-in workers outside their own list are no longer reachable |

## AS4 — Selection

**Step 1, code: allowed candidates.** Spawn matrix, exact grants, declared workers, depth, plan mode, orchestration limits, then required tools and permissions against the parent's delegable set and sandbox. Each granted target is `suitable` or `unsuitable` with a reason, for example "shell.exec cannot be passed on". Targets without a grant are not listed and keep today's neutral refusal. Visibility and admission share this check. Admission repeats it against the tools actually built for the child and refuses instead of starting it half equipped.

**Step 2: choice.** `agents.delegate` lists each candidate with a one-line purpose. `agent` becomes optional. New fields are `role` (orchestrator or worker), `task_kind` (kinds of the visible candidates, plus `mixed`) and `user_named`.

1. With `continue_from` and no agent, the role of that own finished child is used without ranking. A foreign or unknown child is refused as today.
2. A named agent is used if suitable. Otherwise the call is refused with the reason.
3. **Named generic orchestrator:** if the ranking would choose a specialist, nothing starts and the call returns that specialist with the reason. It is accepted with `task_kind = "mixed"` or `user_named = true`. The same applies to `transfer_to_<generic>`. This closes the path on which a model keeps naming root out of habit.
4. Without a name, `role` is required; if it is missing, the call is refused with the candidate list. Then the ranking decides.

**Ranking**

- Candidates with the exact task kind come first. Among them: origin, number of distinct keyword, kind and name words found in the task, fewer declared kinds, name.
- Without a matching kind: word hits, then origin, fewer declared kinds, name.
- Origin order is owner, built-in, bundled. `project` and `run` definitions never win automatically; they are used only when named. An owner who trusts one copies it into the profile.
- A specialist needs the task kind or two word hits. If specialists of different kinds tie, or the kind is `mixed`, the generic definition wins.
- Without a generic definition for the role, the call is refused with the candidate list.

The ranking is pure and deterministic, with no extra model call. It cannot add a candidate and never replaces a named agent silently. Agent-steward is always started by name.

**User choice.** The prompt requires the model to pass on an agent named by the user unchanged, with `user_named`. Code cannot prove that the model did so. `/agent use` and `--agent` stay the choices that do not depend on the model. They will accept short names and use the clamped roster definition.

**Limits.** `max_root_orchestrators = 1` also covers specialists directly below the UIA. A second one is refused with the running agent named.

## AS5 — Visibility

One selection record per start: chosen agent, origin, reason (`named`, `ranked`, `generic`, `continued`), task kind, matched words, next candidate and unsuitable candidates. It goes to

- the tool result,
- a structured log entry `agent.selection`,
- the existing `detail` of the `Admitted` event, which the agent view already writes to the child's trace (`harw-tui/src/agent_monitor.rs:823`). No protocol or TUI change is needed.

The runtime writes this record; a model-supplied field of that name is discarded.

## AS6 — Prompts

- `uia.md`, `agent-organization.md`: replace "only root" with the AS1 table. Name the delegation tool generally, because `transfer_to_*` is not offered above 8 targets; the sudo hint moves into the target list.
- `root-orchestrator.md`: prefer the specialised sub-orchestrator; no sub-orchestrator for a single worker task.
- `sub-orchestrator.md`: the client may be the UIA. Work outside its field is returned as a blocker.
- `agent-authoring.md`: `[selection]`, `requires`, `pass_on_tools` and the inheritance rules.
- Built-in orchestrator descriptions start with their purpose, because only 90 characters are shown.

## AS7 — Packages

Exact paths are in the package list; they do not overlap.

| Package | Content | After |
| --- | --- | --- |
| AS-A | DSL fields, inheritance, spawn matrix, compiler check | — |
| AS-B | Roster, origin, definition review, built-in definitions, prompts | AS-A |
| AS-C | Candidates, delegable rights, ranking, orchestrator position | AS-A |
| AS-D | Delegation tools, selection record, waves | AS-C |
| AS-E | Runtime wiring, `/agent use`, acceptance tests, design doc | B, C, D |

Other agents are editing files in four packages. Start each package only after those edits are committed:

- AS-A: `resolve.rs`, `ir_v2.rs`, `executable.rs`, `diagnostics.rs`, `tests/diagnostic_codes.rs`
- AS-B: `uia.md`, `embedded_agents.rs`, `config_agents.rs`
- AS-D: `turn_loop/mod.rs`, `round_context/mod.rs`
- AS-E: `assembly.rs`, `agent-definition-dsl.md`

`harw-runtime` compiles again only with AS-E, so build centrally at the end. Owner question 1 must be answered before the definitions in AS-B are written; question 2 is decision E1 in AS3.

## AS8 — Acceptance

1. With the bundled set installed, a coding task from the UIA starts coding-orchestrator; a mixed one starts root; a small one starts a UIA worker. A model that names root for a coding task gets the specialist back instead of a start.
2. An owner-defined coding orchestrator, in either orchestrator role, beats the built-in and bundled ones for the same kind. A repository definition with the same kind and more keywords does not.
3. Below a coding-orchestrator started directly by the UIA, the executor really has `shell.exec`; the orchestrator does not.
4. With a read-only sandbox the executor is shown as unsuitable and is not started.
5. No child or grandchild holds a tool, permission or grant outside its parent's delegable set, including after mode change, restart and remote start.
6. The same input gives the same choice, whatever the registration order.
7. Agent view and log show choice, origin and reason.
8. One matrix round runs with the real game-master definition and its declared targets; its model sees no seat role.
9. Root starts memory-steward, agent-steward (proposal mode) and an orchestrator with `[work_driver]`.
10. A UIA can block one orchestrator with `forbidden` and all child orchestrators with `[]`; neither can be reached again through root.
11. An orchestrator directly below the UIA uses the `root_orchestrator` model and effort; the same definition below root uses the `sub_orchestrator` ones.
12. `continue_from` without an agent continues the same role.
13. A definition that only adds `pass_on_tools` or `*` needs the user's confirmation.

## AS9 — Not included

- The runtime side of decision E1 (yes, option (a), 2026-12-22; `docs/planning/98-root-orchestrator-stability/README.md`, section 4). Written, but not built or tested: the reducer, the definitions, and in `harw-core` the cut of a child with its parent's delegable set and the check of required tools and permissions. Still open in AS-E (`harw-runtime/src/assembly.rs`): `delegation_target_info` has to fill in what a target requires, and an orchestrator that is itself the root session has to register its definition (`with_external_root_definition`); without that its pass-on list has no effect.
- cargo-worker as a target. It has no role constant, profile or reducer (`harw-registry-defaults/src/profile.rs:150`) and needs its own package.
- WorkDriver uses one configured worker role and builds its own sandbox (`harw-cli/src/job_worker_work_driver.rs:2734`). Both need a separate change.
- An agent picker for phone sessions. Hosted sessions without a UIA do get the orchestrator grants they lack today.
- A setting that lets repository definitions win automatically.
- Budget reservation between parallel siblings.
- Agent-steward started by a UIA appears to get an empty author ceiling (`child_controller.rs:9006`); reproduce this first. Until then, owners can add definitions as files.
