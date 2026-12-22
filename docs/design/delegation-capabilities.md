# Delegation capabilities and the local organization graph

> Status: implemented · Last reviewed: 2026-12-22

## Purpose

An organizational role is a global security ceiling, but neither an agent
catalog nor a model-facing surface. An agent may only know and request target
agents for which its own, already-verified definition issues a concrete
delegation capability at runtime.

This contract prevents two distinct classes of error:

1. A model could guess an existing role not meant for its position, or infer
   one from an error message.
2. A blanket `ChildOrchestrator → ChildOrchestrator` permission could become,
   by accident, an unbounded recursive delegation authority.

## Terms

- **Organizational role**: a closed category (`UserInterface`,
  `RootOrchestrator`, `ChildOrchestrator`, `Worker`, `UiaWorker`,
  `AgentSteward`). The role matrix is only a necessary upper bound.
- **Agent definition**: a versioned, trustedly-embedded specialization with
  role, tool surface, budget, and spawn contract.
- **Delegation capability**: a concrete authority, transferred from a parent,
  to start exactly one target definition within tighter bounds.
- **Child lease**: the runtime resource created after successful admission of
  a child. A lease is never created directly from model JSON.

## Visibility

A target is **granted** if it is in every one of these sets:

```text
  workers the caller's own definition declares
∩ role matrix
∩ child-orchestrator grants (exact names; `*` is expanded to exact names)
∩ child-orchestrator grants of the parent
− targets the root denies with `transfer_to_<name>`
```

The first line concerns workers, the grants concern child orchestrators. A UIA
that declares no targets is limited by the role matrix alone. The list a model
sees, every start path and the admission ask the same check, so they cannot
drift apart.

A granted target can still be unable to start right now: remaining depth,
orchestration limits, plan mode, a tool the caller cannot pass on, or a
permission it does not hold. Budget and the number of running children are
checked only when an agent starts.

| Target | What the caller sees |
| --- | --- |
| Granted and startable | the target |
| Granted, but an orchestration limit is reached or a tool or permission is missing | the target as unsuitable, with the reason |
| Granted, but held back by plan mode | a refusal that says so |
| Not granted | nothing; a start gets one neutral refusal that names no agent |

With no remaining depth there is no delegation surface at all.

The intersection is monotone: no child may hold more authority, context, network
or filesystem access, tool rights, budget, or remaining depth than its parent.

## Passing on tools

An orchestrator often starts agents that need a tool it must not call itself.
`pass_on_tools` states these tools. What an agent may hand on is its
**delegable set**:

```text
child tools      = child definition ∩ role ceiling ∩ delegable set of the parent
delegable set    = (own tools ∪ pass_on_tools) ∩ delegable set of the parent
child's grants   = its own child-orchestrator grants ∩ those of the parent
```

Passing a tool on never makes it callable for the agent that passes it on. The
sandbox stays the hard limit: permissions are cut on their own, and a tool
without its permission does not help.

A definition can state tools it cannot work without (`requires`). If one of
them does not reach the child, the child does not start. Other lost tools are
only reported in the detail of the admission event.

## Temporary rights

A running orchestrator can get a right to pass on for a while, without a
restart and without a change to its definition. There are two layers and one
calculation:

1. **Permanent:** `[delegation]` in the definition (`targets`,
   `pass_on_tools`).
2. **Temporary:** entries in a book that `ManagedAgentSpawner` keeps in memory.
   No definition and no stored session ever holds one.

```text
what may reach this worker = permanent list ∪ valid temporary rights for this worker
```

The target list and the admission use the same result. The definition of the
worker still limits what it gets, and the orchestrator can pass the right on but
never use it itself.

**Who gives.** Only the root assistant, with `agent.grant`, and only to a
running orchestrator of its own tree. Orchestrators between the two see the
right as "in transit" and cannot use it for their own workers. No child is ever
offered `agent.grant` or `agent.revoke_grant`, nor is a root chosen with
`--agent`, a one-shot run, a job or a gateway.

**Who agrees.** The user, for each right. The runtime checks the call first; an
invalid one is refused without a question. The runtime also writes the question,
and only the quoted reason is the agent's. In full mode there is no question, but
the check is the same. No answer means that nothing is given.

**How long.** One worker start within 15 minutes, unless the call states another
number of starts, a time, or "until the run ends". The first limit reached counts,
and a right never outlives the run of its receiver.

**What can be given.** Tools the assistant may use itself or may already have
passed on, workers the role matrix allows, and the permissions these tools need,
if the assistant's own sandbox holds them. Further network hosts must be named
one by one. Never: the two grant tools, detached work (`job.start`, `job.resume`,
`work_driver.enqueue`), writing or committing definitions and skills, gateway
changes, `host.sudo_exec`, and tools whose permission is not known. Budget, depth
and model are not rights in this sense and stay as they are.

**Taking back.** `agent.revoke_grant` or `/agent revoke <id>` ends a right at
once. Workers started with it are cancelled, together with everything below them;
the orchestrator and its other workers go on. `/agent grants` shows the rights and
the open requests. There is no command for giving: the user asks the assistant.

**Asking.** A refused start carries `missing_rights.request_id`. The orchestrator
sends it with `parent.message` (`kind: "right_request"`) and goes on with other
work; if nothing is left to do, it waits for the answer for a bounded time. The
assistant answers with `agent.grant {request_id, reason}`, which may narrow the
request, or refuses it with `agent.revoke_grant {id}`. The rights come from the
record of the runtime, never from the text of the message.

| Case | Rule |
| --- | --- |
| Continuation | A new run starts without temporary rights. |
| Restart of harw | The book is empty. Permanent rights stay. |
| Remote worker | Allowed; it gets the same calculated rights. |
| Remote orchestrator | Refused with a reason. |
| Plan mode | `agent.grant` is not offered and only reading targets start. The time of a right keeps running. |
| `delegate_wave` | Its narrower sandbox is not widened. The refusal points to `agents.delegate`. |
| Leaving full mode | Active rights stay until their end, visible and revocable. |

## Role projections

| Role | May know via delegation |
| --- | --- |
| UIA | UIA workers, the root orchestrator, the child orchestrators it is granted, and the agent steward. No workers. |
| Root orchestrator | Its own concrete worker and subtree capabilities, plus responsibility for goal, budget, and synthesis. |
| Sub-orchestrator | Only its delegated subtree, local workers, and explicitly passed-down subtree capabilities. No siblings or root-exclusive targets. |
| Worker | No persistent delegation and no agent catalog. |
| `uia-worker` (`UiaWorker`) | Its own, fully encapsulated organizational role; only the UIA may spawn it, and it has no persistent delegation or agent catalog of its own. |
| `agent-steward` (`AgentSteward`) | An internal agent that explicitly owns and applies knowledge of agent definitions; both the UIA and the root orchestrator may spawn it, and it has no persistent delegation or agent catalog of its own. |

## Recursive sub-orchestration

`ChildOrchestrator → ChildOrchestrator` in the role matrix does not mean every
child orchestrator can start further child orchestrators. Such an admission
additionally requires an exact target definition that

1. is declared in the parent's own definition,
2. was actually passed down to this parent's run, and
3. lies within every remaining ceiling.

The runtime treats a nonexistent target as invisible. On rejection it must not
disclose names, roles, or other properties of further registered agents.

## UIA routing

The UIA is a local, interactive entry point. It hands work to one of three
places:

```text
UIA → UIA worker                       small, clearly bounded help
UIA → specialised child orchestrator   a task in one field
UIA → root orchestrator                mixed or unclear work
```

The root orchestrator is the generic choice: it starts specialised
orchestrators and workers itself. If a model names it for a task that a
specialist fits, it gets the specialist named instead of a start, unless the
user asked for the root orchestrator.

`UIA → Worker` stays forbidden. The only exception is the fixed list of
read-only seats the runtime itself starts for `/matrix`; no model sees them.

Which child orchestrators the UIA may start:

- `child_orchestrators` missing in its definition: all of them, as with `["*"]`
- `child_orchestrators = []`: none
- a list: exactly these

The grants are cut on the way down. What the UIA may not start, a root
orchestrator below it cannot start either. The same holds for a single target
the UIA denies with `forbidden = ["transfer_to_<name>"]`. Of the UIA's tool
table only these denials apply to the root session.

Other roots:

- **Personal UIA turn**: delegates nothing.
- **Hosted session without a definition**: acts as a root orchestrator and may
  start every child orchestrator. It is offered the tools for temporary rights
  and always asks, because it never runs in full mode. At present the spawner
  accepts only a user interface as the giver, so until it also accepts this root
  each such call is refused before any question.
- **Root chosen with `--agent`**: the definition runs in the form the agent
  roster admitted, clamped to its base role, as it would as a child. The full
  id and a unique short name both work. An ambiguous name is refused with the
  ids it could mean, and a definition the roster did not admit does not start.

## Selection and its record

The runtime ranks the granted targets that can start; it never invents one.
The keys a definition states for this, and their rules, are in
[`agent-definition-dsl.md`](agent-definition-dsl.md) §8.4 "Selection, pass-on
tools and child-orchestrator grants".

Each choice leaves one record: agent, origin of its definition, reason, task
kind, matched words, the next best agent, and the targets that could not have
started. It holds no task text. The runtime writes it to three places:

- the result of the delegation tool, also when a surface such as the TUI
  starts the child and resumes the parent later
- the log event `agent.selection`
- the detail of the child's admission event, which the agent view shows

## Root vs. sub-orchestrator: positional, not categorical

Project stance (a binding decision by the project owner, not the subject of
this analysis):

> A root orchestrator is an orchestrator that is only called that because
> there are sub-orchestrators below it.

The `RootOrchestrator`/`ChildOrchestrator` distinction is therefore
**positional** (place in the tree: does the agent itself have an orchestrator
parent, or is it the root of the current assignment), not **categorical**
(not a fundamentally different rights class with capabilities the other role
is categorically denied).

### Current deviations from the target architecture

The current code treats the two roles as categorically distinct in two
places. These are not bugs and not a justification for the distinction — only
the documented current state against the target above:

1. **Spawn matrix — `AgentSteward` only from `RootOrchestrator`.**
   `harw-agent-dsl/src/roles.rs`, function `can_spawn`: the
   `(RootOrchestrator, AgentSteward) => true` arm has no matching
   `ChildOrchestrator` arm, so `(ChildOrchestrator, AgentSteward)` falls
   through to `(ChildOrchestrator, _) => false`. A `ChildOrchestrator` cannot
   spawn `AgentSteward`, even when it positionally acts as the root of its
   own subtree.
2. **Weight and model follow only the first level.**
   `RoleEffortWeights::for_child_below` in `harw-core/src/child_controller.rs`
   gives a `ChildOrchestrator` directly below the UIA the root weights: it
   leads the whole task there. Everywhere else it gets `sub_orchestrator`. The
   configured model point follows the same rule
   (`RuntimeChildRegistryFactory::internal_point_for_request` in
   `harw-runtime/src/children.rs`). A `ChildOrchestrator` that is itself the
   root of a session, chosen with `--agent`, has no UIA above it and is not
   covered by this rule.

### No rework in this pass

Merging the two into a single orchestrator role with a positional marker
(instead of two separate `AgentRoleId` variants) is a **separate, not yet
started** piece of rework. It touches the spawn matrix (`can_spawn`) and its
tests in `harw-agent-dsl/src/roles.rs` directly, as well as
`RoleEffortWeights` in `harw-core/src/child_controller.rs`.

This unification is deliberately **not** done alongside the current
spawn-delegation fix: running both changes at once would make it impossible
to tell, if a problem surfaced, whether the cause was the delegation fix or
the role rework. The unification follows as its own, separately testable
step once the spawn-delegation fix is complete and verified.
