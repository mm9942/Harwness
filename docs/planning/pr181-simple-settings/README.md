# PR 181 — Simple settings and provider management in CLI and TUI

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

## Not included

- Anything from PR #180, in particular approving, renewing and adding devices.
- New provider protocols.
- The Android settings, which PR #180 changes.
- Changes to rights, sandboxing or the secret store.

## Packages

| Package | Content | After |
| --- | --- | --- |
| A | S1: settings list, origin and write paths | PR #180 merged |
| B | S2: provider picker and actions | A |
| C | S3: guided adding of a provider | A |
| D | S4: models, permissions, link to devices | A |
| E | S5: commands, TUI entry points, guides, all ten TUI catalogs | B, C, D |

Exact file lists are fixed after the rebase, so that packages do not overlap.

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

## Open questions for the owner

- Which settings do you change most often? They should be at the top.
- Should the shortened list also replace the plain `harw provider list` output?
  The plan keeps that output for scripts.
