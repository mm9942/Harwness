# PR 181 — Simple settings, provider management and agent design

> **Status: PLANNED. Do not start.** Work begins only after PR #180 is merged
> into `dev`. Until then this branch holds this plan and nothing else.
>
> **First step after the merge:** rebase on the new `dev` and check every
> statement under "Current state" again, because PR #180 changes some of these
> files.

Source for the current state: `dev` at `42b85317` (read, not run).

## Why

The owner asked for this on 22 December 2026: settings must be easy to find and
easy to change. Today the menu prints long lists and expects typed names, and
adding a provider means knowing API dialects, URLs and secret references.

On the same day the owner added a second part: a menu of its own for agents.
Creating an orchestrator or a worker must be possible from everywhere: CLI,
TUI and app, in the app both for the phone itself and for the cloud.

## Current state

- `harw config` (alias `harw settings`) without a subcommand opens a numbered
  text menu: providers, default model, permissions, session title model
  (`harw-cli/src/settings.rs`, `run_interactive`).
- "Providers" offers list, add, enable, disable and remove. The list prints one
  line per provider with **every model ID** joined by commas
  (`list_providers`). Enable, disable and remove ask for the provider name as
  free text, so the owner has to copy it from that list.
- "Add" asks for name, API dialect, base URL, secret reference and model IDs,
  one after another (`interactive_add_provider`).
- A simpler path already exists but the menu does not use it: a built-in
  catalog with fixed addresses (`harw provider catalog`, `add-known`) and the
  plan and apply functions in `harw-ops/src/provider`.
- The same area is reachable through several commands: `harw config`,
  `harw provider`, `harw model`, `harw auth`, and in the TUI `/settings`,
  `/provider`, `/models` and `/model`.
- The TUI has reusable parts: `overlay_view`, `choice_dialog`, `model_picker`
  and `settings_view` in `harw-tui/src`.

## Goal

One settings menu with the same structure in CLI and TUI, operated with arrow
keys and Enter. Nobody has to type a provider name, a dialect or a model ID for
a common task.

```text
Settings
├─ Providers      pick a provider → pick an action
├─ Models         default model, model per role
├─ Permissions    default mode, rules
├─ Agents         orchestrators, workers, assistants: view, create, edit
├─ Devices        access and approvals from PR #180
├─ Interface      language, theme, display
└─ Search         find any setting by name
```

## Scope

### S1 — One settings model

- One list of settings with title, short explanation, current value, origin
  (default, profile, project), allowed values and write path. CLI and TUI
  render the same list.
- Writes keep going through the existing validated write paths. No second
  configuration store.

### S2 — Provider picker

- Opening "Providers" shows one short row per **configured** provider: name,
  on or off, sign-in state, number of models. No model IDs.
- Enter opens the actions for that provider: test the connection, choose
  models, change the key or sign in again, enable or disable, edit details,
  remove.
- Models appear only inside a provider, with search and paging.
- Removing a provider names what still uses it, for example the default model,
  and asks once.

### S3 — Add a provider

1. Pick a known provider from the catalog, or "Other".
2. Sign in, or enter a key without echo. The key goes to the existing secret
   store and never into a config file, a log or the command history.
3. The connection is tested and the models are read from the provider.
4. Pick models. A sensible default is preselected.

"Other" asks only for the address and the key. The API dialect is suggested and
can be changed under "details". Nothing is saved before the last step, and
cancelling at any point leaves the configuration unchanged.

### S4 — Remaining settings

- Default model and model per role by picker instead of typed IDs.
- Permissions: explain each mode in one sentence and edit rules in a list.
- "Devices" links to the device approvals that PR #180 introduces. This PR adds
  no second approval path and changes no right.

### S5 — Commands

- `harw settings` opens the menu. `harw settings providers` and the other areas
  open it at that place, and the TUI commands lead to the same views.
- Existing commands and flags keep working for scripts, with unchanged output.
  Without a terminal the menu does not open, and the command says which flags
  to use.

### S6 — Agents

**Status: idea agreed, design open.** The owner wants to think this through
again after PR #180. The points below are fixed as wishes, not as a design.

- An "Agents" area in the settings of the CLI, the TUI and the app. In the app
  it exists for agents on the phone (local) and for agents on the server
  (cloud), and it always says which of the two it changes.
- It lists every agent by role (assistant, orchestrator, worker) with its
  purpose, model, origin and state, and says why a definition was skipped.
- New orchestrators and workers can be created there, and own ones can be
  edited, copied, switched off and removed. Built-in agents can be copied, not
  overwritten.
- Tools are shown as two separate lists, because they are two separate rights:
  **may use itself** and **may pass on to its children**. An orchestrator may
  pass on a tool that it cannot run itself. A child never gets more than its
  parent may use or pass on.
- **Steward chat:** a chat with the agent-steward can be started from the menu,
  from the TUI and from the app. The owner describes the agent they want, the
  steward asks back and shows the definition as it develops. Nothing is saved
  before the owner has seen the result with all its rights and confirmed it.
- Menu and steward use the same definition files, the same checks and the same
  confirmation as PR #180. There is no second format and no way around the
  rights check.

To decide before the work starts:

- How much the form shows at once, and what belongs under "details".
- Whether an agent made on the phone can be copied to the server and back, and
  what happens to tools that only exist on one side.
- Whether the steward may start a trial run of a new agent before it is saved.
- Which devices may create or change server agents. Suggested: owner devices.

## S7 — System broadcasts and planned maintenance

The Owner requested a host-level system message plane on 23 December. See [the standalone S7 design and source review](system-broadcast.md) and [the pinned whole-workspace dependency map](system-broadcast-dependency-map.csv). This is an additive plan, not implementation. System messages, maintenance authority and offline delivery remain independent of UIA chats and agent/tool permissions. Rebase and review after #180 merges; packages J–P and their acceptance matrix are defined in S7.

## S8 — Structured Python toolkit and Workbench job execution

On 24 December the Owner requested an internal Python tool family alongside
shell.exec, with composable object-oriented builders, typed plans, integrated
Harw macros, PyO3 + pyo3-async-runtimes, and Workbench-driven execution through
the existing Job System. The principal goal is understandable and enforceable
approval rather than opaque Python heredocs.

- [Standalone S8 architecture, IR, tools, macro/Builder and authority design](python-toolkit.md)
- [S8 implementation plan and acceptance ledger (packages Q–AB)](python-toolkit-implementation.md)

The S8 source baseline is the now-merged #180 dev commit 60d06a42, not the
older branch base used by this README. S8 is documentation only; rebase and
verify the integration seams before any implementation. Existing A–I and S7
J–P remain unchanged. No Python execution, host privilege, DoD authority,
dependency install or change to the default role grants is introduced here.

## Not included

- Anything from PR #180, in particular approving, renewing and adding devices.
- New provider protocols.
- The Android settings that PR #180 changes. Only the area "Agents" is new there.
- Changes to agent rights, sandboxing or the secret store. S6 edits rights
  inside the existing model only. S7 proposes separately scoped human system-message
  and maintenance rights without widening any agent or tool's authority. S8 uses
  existing authority and job enforcement, and does not widen default grants.

## Packages

| Package | Content | After |
| --- | --- | --- |
| A | S1: settings list, origin and write paths | PR #180 merged |
| B | S2: provider picker and actions | A |
| C | S3: guided adding of a provider | A |
| D | S4: models, permissions, link to devices | A |
| E | S5: commands, TUI entry points, guides, all ten TUI catalogs | B, C, D |
| F | S6: written design, decided with the owner | PR #180 merged |
| G | S6: agent list and editor for CLI and TUI | A, F |
| H | S6: steward chat for CLI and TUI | F |
| I | S6: agent list, editor and steward chat in the app, local and cloud | G, H |

Exact file lists are fixed after the rebase, so that packages do not overlap.
S7 J–P and S8 Q–AB are separately tracked in their linked design and implementation plans.

## Acceptance

1. With ten providers and several hundred models, "Providers" shows one row per
   provider and no model list.
2. Adding a known provider needs a choice and a key or sign-in, nothing else.
3. A wrong key is reported before anything is saved.
4. Every action works with arrow keys, Enter and Esc, also in an 80 × 24
   terminal and over SSH.
5. No key appears in the output, logs, config files or shell history.
6. CLI and TUI show the same value and origin for the same setting.
7. Existing scripts that use the current commands and flags still work.
8. A new worker and a new orchestrator can be created from the CLI, the TUI and
   the app without editing a file, once by form and once with the steward.
9. No agent is saved with a right that its creator may not pass on, and every
   right was shown before the confirmation.

## Open questions for the owner

- Which settings do you change most often? They should be at the top.
- Should the shortened list also replace the plain `harw provider list` output?
  The plan keeps that output for scripts.
