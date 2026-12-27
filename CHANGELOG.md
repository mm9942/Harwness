# Changelog

All notable changes to this workspace are recorded here. Format follows
[Keep a Changelog](https://keepachangelog.com/) and this project uses
Semantic Versioning within the 0.x pre-release range.

## [Unreleased]

### Fixed

- **Security watch: way back to the previous version.** The checkpoint of the
  installed DoD owner no longer writes newer fields that carry nothing, so the
  previous version can read such a state. When recorded gaps or remembered
  verdicts are present, `harw-dod-owner rollback` previews and `harw-dod-owner
  rollback --confirm DIGEST` rewrites the state for the previous version.
  Source position, open rows, attempts, questions and receipts are kept. Older
  states stay readable.

- **Root-orchestrator stability** (PL-98, see
  [docs/planning/98-root-orchestrator-stability](docs/planning/98-root-orchestrator-stability/README.md)):
  - Lost native reasoning (Responses encrypted reasoning, Chat `reasoning_content`,
    Anthropic signed thinking) no longer aborts the turn with "continuity
    unavailable". Replay caches are bounded per agent identity (64 rounds,
    1024 total) instead of 64 rounds per provider for the whole agent tree,
    and the default policy degrades (logged as `HARW-REPLAY-002`/`-004`);
    `[capabilities] reasoning_replay = "strict"` restores the hard error
    (`ModelError::ReplayUnavailable`, `HARW-REPLAY-001`). A round that cannot
    be retained no longer discards the paid response (`HARW-REPLAY-003`).
  - MaxTokens auto-continuations count consecutive truncations only; the
    continuation instruction no longer sticks to every later round. Tool calls
    truncated after the retry are dropped and the model is asked to split them
    instead of ending the turn.
  - Every rejected delegation admission is a tool error (`HARW-ORCH-001` for
    unknown kinds) instead of aborting the turn.
  - `continue_from`: the durable job submitter keeps the predecessor's handoff;
    the handoff ledger quota is per parent; a continued orchestrator inherits
    its predecessor's children; unknown predecessor sandboxes are refused before
    admission; rejections carry `HARW-CONT-001…004`; failed background children
    tell the parent how to continue them (`HARW-CONT-010`).
  - Orchestrator children receive the completion notices of their own background
    children and wait for running ones before finishing.
  - Child approval relay accepts generated delegation tools (field report F6);
    interaction modes keep the base network scope (F8); orchestrator read budget
    12 (warning from 10), orientation (`fs.list`, `explore.tree`) is free (F10).

### Changed

- Default `[agents] max_sub_orchestrators` 2 → 3 (the root orchestrator has
  three child orchestrators).
- Model runtime profiles resolve provider-prefixed IDs and newer members of
  curated families (`glm-5.x`, `gpt-5.x`/`gpt-6.x`, `claude-*-5-x`, …) instead
  of falling back to the conservative default (`max_child_fanout` 2).
- An explicit orchestrator root (`--agent root-orchestrator`) mounts
  `delegate_wave`.

## [0.11.0] — Upcoming

The PR #180 development version includes the changes from the unreleased
0.10.0 milestone. [Integrated acceptance](docs/planning/pr180-persistent-uia/20a-acceptance.md)
and release approval are pending.

### Added

- Persistent personal assistants with a shared conversation across clients,
  device-specific grants, pause and handover controls, and independent
  background work.
- Further named conversations with the same assistant, next to the main one,
  in the terminal, the web page and the Android app.
- Suggestions under a message, for example for a note, a reminder or a plan.
  They do nothing until you confirm them.
- Reviewed notebook, memory, learning and outreach controls in the CLI,
  Android app and web client.
- Reminders, page checks, research over several sources, watches and a daily
  look back. The look back and decisions after a watched event are off by
  default.
- Tools in the assistant's conversation, such as web pages, other chats and
  approved files or commands on your hosts. Each class is off until you
  [switch it on](docs/setup/personal-uia-chat.md#werkzeuge-im-gespräch) (guide
  in German).
- `harw uia local` for conversations that are kept on this device or not
  stored at all, and an optional encrypted offline copy of the newest
  messages. The mode `private` needs a build with the local model engine.
- `harw uia team` for shared plans, comparisons and bounded requests between
  assistants, `harw uia budget` for a shared daily limit on background work
  and `harw uia policy` for the limits of one assistant.
- `harw uia lifecycle backup` and `restore` for one encrypted backup file of
  a paused assistant.
- Projects with their own memory, in the terminal and the Android app. You
  choose this when you create a project; existing projects are not converted.
- `harw device add` and `join` connect a new phone or computer, and
  `harw device approve` answers access requests. A device role can have an
  end. See [Devices](docs/cli.md#devices-harw-device).
- `harw diagnose` shows where a hanging chat is stuck, after you allow access
  to the endpoint.
- Temporary rights for a running agent: `/agent grants` lists them and
  `/agent revoke` takes them back.
- `harw features` lists the optional capabilities of the installed build.
- Server files in the Android app: read, edit, upload, copy, delete and
  restore from the trash, with encrypted transfers that can be resumed.
  Sharing gives reading only; writing is a separate right. See
  [Cloud Files](mobile/CLOUD-FILES.md).
- Android app: a terminal with tabs, a temporary chat without history, an
  optional VPN with rules per app (Android 10 or later) and a notice when the
  server is older than the app.
- An assistant page in `harw web`. The security page there now lists open
  permission requests, and the local owner can decide them.
- Supervised Onion endpoint changes with signed recipient confirmations
  and separate recovery procedures for client and internal traffic.
- Encrypted [backups of fixed Onion addresses](docs/guides/fixed-onion-backups.md)
  with separately kept local keys.
- DoD incident and question views with independent answer authority and
  optional, per-device Firebase wake notifications.
- `harw dod assistant` assigns security findings to a personal assistant. It
  can explain and recommend, but it cannot approve or carry out containment.
  See [Assignments](docs/setup/dod-assistant.md).

### Changed

- Linux binary archives require a [release layout](docs/setup/install.md)
  identifying the included launchers, job trampoline and Cloud Files helper.
  Android APKs retain their independent version sequence.
- Source installs on Linux build the `linux-product` feature profile by
  default instead of `onion`. `HARW_FEATURES` still selects another set.
- `harw update` has the channels `stable` and `beta` and asks the Harwness
  update service first. `stable` falls back to the latest GitHub release. All
  installed executables are replaced together, and `--rollback` puts the
  previous set back.
- Telemetry and the logs of a detached gateway and of background workers now
  have [size limits](docs/setup/logs.md). Older files that are too large are
  shortened and keep their newest part.
- The limit of ten images per message in the terminal and per round of tool
  calls is gone. Size limits remain.
- `[admin] restart_gateway` no longer has an effect. The gateway is not
  restarted automatically after a device approval.

### Fixed

- Reconnecting to a chat right after a reply finished no longer shows that
  reply as still running.
- A permission request that is too large for the connection no longer closes
  the chat. A notice appears instead.
- Images opened by tools and refused by the provider are not sent again with
  later messages.
- Choosing an assistant model in the terminal keeps the chosen provider when
  several providers offer the same model.
- Replies of a local GGUF model no longer lose their last characters when
  they end like the beginning of a stop marker.
- If a new API key cannot be saved in the Android app, the previous key stays
  in use.
- Stopping the gateway now also ends a waiting Telegram request.

### Upgrading

- Before the first start, stop harw and copy the Harw home (`~/.harw` by
  default) if you may want to go back. Keep the old executables as well.
- For the first update from a version before 0.11.0, use the current binary
  installer or `make install`. The old `harw update` does not install the new
  launchers. See [Installation](docs/setup/install.md#installing).
- Update the server and the app together. An older server lacks services that
  the app asks for.
- A gateway with a fixed Onion address from an earlier version does not
  publish it until you run `harw admin onion-client-identity migrate` once on
  the stopped gateway. Keep the new `.onion-identity-custody` directory in
  the Harw home and never replace it with an older copy. See
  [Fixed Onion identity recovery](docs/guides/fixed-onion-backups.md).
- If you used an earlier 0.11.0 preview, confirm these again where you need
  them: the daily look back for named conversations, `share --access manage`
  of a team for creating grants, `--new-plans` for goals, and an older right
  to create assistants from a device. Withdraw a standing permission between
  assistants and allow it again so that it works without separate grants.
- Some switches of earlier previews now cover more. The web tool also sends
  search words to the service in `[web.search]`, DuckDuckGo by default.
  `manage` for contact also covers topics and the look back, and `manage` for
  security assignments also covers automatic checks and learned preferences.
  A planning release for a goal now also shows its criteria, due date, priority
  and dependencies. An approval of the working context for goals now also sends
  the priority, due date and first criteria. Switch them off if you do not want
  that.

### Going back to an older version

- `harw update --rollback` swaps the executables, not the data. It cannot undo
  an update made by an older `harw` or from source.
- Versions before 0.11.0 ignore the end of a device role. Before you go back,
  revoke devices whose role has an end if they must not keep access.
- Older versions refuse to start in projects with their own memory. Do not
  remove the protection entry in the project settings to get around this.
- A cloud room with a stored summary, a recall or a chosen model cannot be
  opened by an older gateway. See
  [Downgrading the gateway](docs/setup/cloud-assistant.md#downgrading-the-gateway).
- An older gateway writes an unencrypted copy of a fixed Onion key again. Run
  the migration once more after the next update.
- Earlier 0.11.0 previews refuse files with newer entries, such as pinned
  memory profiles, notebooks with goals or a watched server, new kinds of
  suggestions, security incidents with a model answer or a containment plan,
  the daily look back after a new report, and the chat state of a device whose
  terminal has opened an assistant on a server. Nothing is converted, so use
  the copy you made before the update, but keep the current
  `.onion-identity-custody` directory.
- Before you go back to an earlier preview, switch off the host files and host
  commands of the conversation. A gateway that does not know them cannot read
  the chat settings.
- An older gateway does not start with terminal sessions that were opened in
  a chosen folder or with records of shell expressions. See
  [Terminal and operator command setup](harw-terminal/README.md).

## [0.10.0] — Unreleased milestone

PRs #154–#157 merged into `dev` after the published v0.9.1 release.

### Added

- Profile-scoped `/settings` panel and typed `show|set|reset` interface preferences
  for language, theme, reasoning, child streaming and status expiry. English is
  the default; catalogs support `en`, `de`, `es`, `fr`, `pt`, `ja`, `zh-CN`, `ko`,
  `vi` and `hi`. Settings, dialogs/pickers/help/setup, main chrome, typed control
  feedback, history/tool/activity wrappers and agent/Mission Control views are
  localized. Remaining app/async/background/view translation groups are open;
  backend details and historical/user/model/tool content retain their language.
  See [TUI interface settings](docs/cli.md#tui-interface-settings-settings).

- PL-97 (merged PR #154; ledger `MIG-016` … `MIG-020`):
  - **Harw-DoD through harw.** `harw dod status|doctor|findings|sensors|config check|config suggest|enable|disable|restart|warden …`
    (`--json`; exit code 3 = refused: not root or no valid `active_profile`),
    the `/dod` command and the read-only, auto-approved model tools
    `dod.status`, `dod.findings` and `dod.sensors`, all through the new
    read-only `harw-dod-client`. Only the system export
    `/var/lib/harw-dod/export` is verified; other sources are labelled
    `UNVERIFIED`. The sentinel unit now writes `health.json` next to
    `findings.jsonl` (findings line `schema_version: 2`, additive); new empty
    group `harw-dod-readers`. Bundled `harw-dod` skill with triggers. See
    `docs/setup/dod.md` ("Operator flow") and `docs/cli.md`.
  - **Skill triggers per turn.** Matching skill sections are injected as
    `skills.triggered` fragments within per-turn and per-session budgets
    (`[skills]`, on by default). `harw skill list|show|preview|validate`
    and `/skills preview|validate` show the selection without a model call.
  - **Tool landscape.** `fsread.*` and `git.*` (auto-approved) and `sys.*`
    (asks) are registered; `harw tool list|describe` and the model tool
    `tool.index` show every tool with its linked skill.
  - **TUI Mission Control.** Separately bordered Agents, Jobs,
    Finished/Failed and LIVE windows in portrait and landscape; `Alt+J`,
    `Alt+F`, `Alt+L`; `p` pins an agent to LIVE; `x` stops a job through
    `/jobs stop <id>` after a confirmation; `/dod view` and the `⛨ n high`
    status mark; inline activity-ranked live cells in the chat; edit/read
    loops and job lifecycles update one history cell.
  - **Execution chain.** Sandboxed jobs run in their `harw-job-<attempt>`
    cgroup, inside Bubblewrap, with Landlock, `NO_NEW_PRIVS`, a capability
    drop and rlimits (`BwrapTrampoline`); per-job write scopes fail closed.
    `harw doctor` gains `chain/<stage>` checks and `harw dod doctor` the
    execution chain table (`execution_chain` in `--json`).
  - **Jobs ↔ DoD findings (PL-97 E4).** The sentinel attributes findings to
    the job cgroup that caused them and exports that `scope` (export
    `schema_version 2`, additive). `harw dod findings --job <id>`,
    `/dod findings --job` and the `dod.findings` tool filter by job, and
    the TUI Jobs window shows `⛨ n` for high/critical findings of a job.
    Attribution needs a delegated cgroup root; without one jobs carry no
    cgroup proof and nothing is correlated.

### Changed

- `shell.exec` and `job.start` run through the sandbox chain by default
  (child agents get the parent workspace root but stay unconfined): `[sandbox] execution = "chain"` is the default and
  `[sandbox] execution = "legacy"` keeps the previous `prlimit … -- bwrap …`
  path (profile scope; a repository layer cannot set it). The chain sets
  RLIMIT_NPROC (`process_count_max`) through the trampoline or `prlimit`
  next to the job cgroup's `pids.max`. Because the kernel exempts real uid
  0, `CAP_SYS_ADMIN` and `CAP_SYS_RESOURCE` from RLIMIT_NPROC, such an
  identity never reports the process count as enforced, and with
  `require_rlimits` (the `shell.exec` default) the job is refused unless
  the job cgroup's `pids.max` covers it. On the chain (every backend) a
  root harw therefore needs a delegated cgroup root whose `pids.max` covers
  `nproc`; the legacy `shell.exec` path and the LaTeX tools (`latex.build`,
  `latex.check`) have no job cgroup and need an unprivileged harw or
  `require_rlimits = false`. `host.sudo_exec` is unaffected (its target runs
  as root after `sudo`, so RLIMIT_NPROC never binds it; it logs a warning),
  and so is the approved host path of `shell.exec`, which also warns.
- Reasoning summaries in the TUI render as readable, expanded markdown
  blocks; `[tui] reasoning = "collapsed" | "hidden"` restores a compact view
  or hides them.
- A second `Ctrl+C` while a turn or a managed job runs is now an emergency
  stop (managed jobs through the job manager, job cgroups through
  `cgroup.kill`, exit code 130); with nothing running it stays the normal
  quit.
- `harw-control.service` and the `harw-serve` user unit set `Delegate=yes`
  and `DelegateSubgroup=harw-main`; `harw-job-exec` ships with every
  release path, and `[jobs] cgroup_root` / `[jobs] trampoline` select the
  delegated cgroup root and the trampoline (interactive and one-shot
  `harw`; `harw serve` and `harw web` do not read them yet).

- Delegation through the turn-loop handoff (`transfer_to_<role>`, via the agent
  job submitter or the host background launcher, e.g. the TUI) is now
  background-only: it returns ids at once, results arrive as notifications,
  and a missing executor is an immediate error. Not yet converted, still
  inline (blocking join on the child): `AgentToolAdapter::invoke` (explore /
  research tools), fan-out, and `delegate_wave`. Follow-up: `TODO(PL-90
  background-only)`. See `docs/guides/background-agents.md`.

### Fixed

- Busy command completion now uses a neutral localized header; configuration-only
  UIA effort/worker model results retain their next-session timing, warnings and
  save details without an incorrect next-turn claim.
- Interface updates preserve unrelated TOML/comments and profile boundaries;
  pre-commit failures retain old live state, while post-commit durability warnings
  keep disk/live preferences consistent.
- The shared `MemoryPitfallAdvisor` keeps resolved pitfall hints per session
  (`SessionResolvedSet`, bounded); a success in one session no longer hides
  the hint in another. The default `PitfallAdvisor::resolved_in_session` no
  longer forwards to the unbound `resolved`.

## [0.9.1] — 2026-10-06

### Fixed

- Clarified host-lease approval: the confirmation click grants approval; a
  supplementary guardian notice alone is not a rejection.
- Packaging metadata now states the workspace license (`MIT OR Apache-2.0`)
  instead of a stale single `MIT`: the Homebrew formula uses
  `license any_of: ["MIT", "Apache-2.0"]`, `webui/package.json` carries the
  SPDX expression, and the container image sets the
  `org.opencontainers.image.licenses` label and ships `LICENSE-MIT` and
  `LICENSE-APACHE` under `/usr/share/doc/harw/`.
- New `harw/tests/license_coherence.rs` fails when a workspace member stops
  inheriting the workspace license, a license text goes missing, or the
  packaging metadata drifts. `cargo deny` skips private crates, so nothing
  checked this before.
- `harw-tool-job`: concurrent job starts no longer exceed `[jobs] max_running`.
  The capacity check and the insertion of the job were separate steps, so
  several agents starting jobs at the same time all saw free capacity (with
  `max_running = 1`, 7 or 8 of 8 simultaneous starts succeeded). `start`,
  `start_with_warnings`, `start_with_origin` and `start_piped` now reserve a
  slot atomically; a failed launch gives the slot back. `check_capacity`
  stays an early, advisory check.
- `curl -fsSL https://get.harw.dev/harw/install.sh | bash` no longer fails
  with a bare 404 on `Harwness-main.zip`. Without an argument it still
  builds from source. `--binary` (opt-in) reads the mirror instead of the
  private GitHub releases, refuses systems without glibc, runs the new
  `harw --version` in staging before replacing anything (an incompatible
  release leaves the old installation intact) and sets up `PATH` like the
  source path. Missing files fail with a clear message.
- `install.sh --binary` no longer aborts with `work_dir: unbound variable`
  at exit after a successful install.
- The installer's source path builds from the release's versioned
  `harwness-<version>-source.tar.gz` (checked against `SHA256SUMS`) and only
  falls back to `Harwness-main.zip` when the mirror has none.
- The mirror publishes `version.json`, a release manifest (version, tag,
  source and per-target tarballs with sha256) written by
  `scripts/release-manifest.sh`; the installer takes the tag from it before
  falling back to `latest`, and seeds `~/.harw/version.json` with the
  installed version.
- The release `mirror` job also uploads `harwness-<version>-source.tar.gz`
  (listed in `SHA256SUMS`) and `Harwness-main.zip`.
- Version alignment: workspace bumped from 0.8.0 to 0.9.1 to match the
  internal 0.9.x state; path-dependency version pins updated
  (`harw-tui` → harw-home, `harw-registry-defaults` → harw-tool-doc,
  harw-tools).
- `harw pr-review`: argument bridge fix in `harw-cli` dispatch (PrReviewArgs
  rebuilt from CLI args).

### Added
- Tool gateway, round R18a (contract
  `docs/planning/65-cloud-sessions/contracts/R18-tool-gateway.md`):
  - Tools execute in the gateway inside the sandbox; only a UIA agent
    principal is admitted to `tool.call`, sub-agents reach tools only
    through delegation that can only narrow rights. Admission is
    fail-closed in a fixed order and never falls back to host execution;
    sessions belong to their owning agent.
  - `harw-protocol`: `tool.*` / `gateway.*` wire (wire minor 2),
    `ToolPlacement`, `ToolPort` / `GatewayPort`.
  - `harw-session-host`: tool host, agent registry with cascading
    narrowing and revocation; `harw-session-ws` routes the new methods
    behind the caps granted at hello.
  - New crate `harw-tool-remote`: remote tool proxy; runtime mode without
    local tools.
  - `gateway.*` operations for the UIA: nine reads without approval (incl.
    `gateway.health` and `gateway.logs`), five mutations that always ask;
    key operations keep no model surface.
  - WorkDriver: `work_driver.report` replaces free-text parsing, writable
    workspace scope for command-only criteria, central artifact
    verification, role instructions, judge retry then escalate, lane size
    from config, the UIA may enqueue (with approval).
  - TUI: `Shell(...)` instead of `Bash(...)`, placement badge (host /
    sandbox / gateway), `Job(name)` labels, plan cells show only the delta,
    job failure reasons and originating tool call.
  - Auto-mode classifier retries once on an empty reply, then falls back to
    the main model, otherwise asks with a named cause.
- Session control plane, W00 round 1 (PL-65, contract
  `docs/planning/65-cloud-sessions/contracts/W00-websocket-control-plane.md`):
  - `harw-protocol`: `session_wire` (cursor, caps, frames with an additive
    `Unknown` fallback, typed params/results for the closed method table)
    and `session_port` (`SessionPort`/`FrameSource`, std futures only).
  - New crate `harw-session-host`: single writer of hosted sessions with
    tenant/capability admission, durable records and restart recovery,
    transcript replay by cursor, a live ring with snapshots, bounded
    per-attachment queues with coalescing and `Lagged`, compare-and-swap
    input arbitration with idempotent `client_msg_id`, first-writer-wins
    approvals with host-derived actors, presence, revocation and drain.
  - New crate `harw-session-ws`: `harw.session.v1` WebSocket transport
    (upgrade validation incl. `Origin` refusal, codec and limits, hello
    gate, request correlation, a fair frame multiplexer that keeps
    responses ahead of delta floods).
  - Arch gate: `[[forbidden_crates]]` rules (tungstenite only in ring A;
    no transport crates in `harw-protocol`).
  Not wired into `harw gateway`/TUI yet (W04–W06).
- Tailscale access: `harw tailscale status` and `harw web --tailnet
  [--tailnet-port]`. The control plane listens on the node's tailnet
  address only, admits peers that `tailscaled` identifies via `whois`, and
  gives every tailnet device the tier Operator through a dedicated
  `tailnet.sock` (new crate `harw-tailscale`, `ForwardedPeerResolver` in
  `harw-web`). See `docs/setup/tailscale.md`.

### Changed
- Removed the blocking `job.wait` tool. Delegated work runs only in the
  background: job progress and completion arrive as notifications, and
  `job.status` gives a non-blocking snapshot.
- `shell.exec` documents POSIX `/bin/sh` and steers file edits to `fs.*`.

### `harw update` installs updates

- `harw update` checks the latest GitHub release and installs it: tarball
  plus `SHA256SUMS`, checksum-verified, binaries replaced by rename with the
  previous ones kept as `<name>.old`. Without a published release it updates
  from the recorded sources (`git pull --ff-only` + `make install`, or the
  archive's `scripts/install.sh`).
- `--check` only checks (exit code 10 = newer release), `--yes` skips the
  question, `--dismiss` hides the start notice for the known version.
- The chat start names a newer version from `~/.harw/version.json` and, at
  most every 20 hours, checks in the background (`HARW_NO_UPDATE_CHECK=1`
  turns this off).

## [0.8.0] — 2026-09-28

### One systemd source of truth (Crypto Masterplan v2 H10)

- `deploy/` is the only source of system units, `sysusers.d` and
  `tmpfiles.d`. `dod/packaging/{systemd,sysusers.d,tmpfiles.d}` are gone;
  `dod/scripts/install.sh` installs from `deploy/` and refuses unresolved
  `@PLACEHOLDER@`s.
- **Breaking for DoD hosts:** units are renamed (`harw-dod-sentinel` →
  `harw-sentinel`, `harw-dod-bpf` → `harw-probe-bpf`, `harw-dod-warden` →
  `harw-warden`; `harw-dod.target` stays), every binary has its own system
  account (the Warden no longer runs as root: `CAP_DAC_OVERRIDE
  CAP_NET_ADMIN`), and the sockets live in `/run/harw/` instead of
  `/run/harw-dod/`. Re-run `sudo make dod-install` and `make dod-enable`;
  the old unit files are removed, the old accounts are left for manual
  cleanup.
- New infrastructure units: `harw-infra.target`, socket-activated
  `harw-auth-hub` and `harw-netsec` (`.socket` + `.service`, run with
  `--systemd-socket`), and the self-binding `harw-control.service`
  (`harw web`) and `harw-security-hub.service`; all sockets under
  `/run/harw/infra/`.
- `harw-install` embeds every `deploy/` file in production code;
  `harw install --print-systemd [UNIT]` prints them.

### One Cargo workspace (PL-60)

- The DoD crates under `dod/crates/` are now members of the root Cargo
  workspace. `dod/Cargo.toml` (the nested `[workspace]`) and `dod/Cargo.lock`
  are gone; the root `Cargo.lock` is the single resolution record, and
  `exclude = ["dod"]` was removed. `semver` moved into the root
  `[workspace.dependencies]`. CI, `dod/Makefile`, `xtask gates` and the docs
  build DoD from the root with `-p` selections. See
  `docs/architecture/dod-workspace-merge-plan.md`.

### Publication cleanup

Preparing the repository for its first public release under
`MIT OR Apache-2.0`:

- Added `LICENSE-MIT` and `LICENSE-APACHE`, and set `license`/`repository`
  on the root and `dod/` workspaces and all member crates.
- Added `CONTRIBUTING.md`, `SECURITY.md`, `CODE_OF_CONDUCT.md`, issue and
  pull request templates.
- Translated the documentation under `docs/` to English, added
  `docs/README.md` as a documentation index, and added a status header
  (implemented / partially implemented / proposal) to design and
  architecture docs.
- Documented `harw kill` / `process.kill` (engine: the standalone
  `harw-killer` crate — pidfd-based identity, immediate SIGKILL, a second
  SIGKILL for survivors, no SIGTERM phase) in the README and linked
  `harw-killer/README.md`.
- Removed internal working material not meant for a public repository
  (session transcripts, planning and remediation notes, internal round/wave
  labels and ledger references) from the tracked tree.

## History

The sections below summarize development before the public release, in
roughly chronological order. They are condensed from internal working notes;
internal round/wave numbering, agent nicknames, and session references have
been dropped in favor of the underlying change.

### Round 7 — background orchestration polish

- `transfer_to_*` now respects the spawning agent definition's token budget,
  synchronously and in the background, with a wrap-up pass at 80% and a
  handoff summary at the budget end.
- Orchestrators self-read at most a handful of times before they must
  delegate to a worker wave (configurable, root session exempted).
- A provider error now always produces a short summary instead of ending a
  run with no result at all.
- `agent.status` reports live token usage and context occupancy for a
  running child; repeated polling within a short window is called out.
- The auto-mode classifier is now told the originating child agent's actual
  task, so an explicitly requested action is no longer misclassified as
  off-task.
- Background agents survive a new message arriving mid-start. Optional tool
  arguments sent as the literal string `"null"` are dropped; child agents
  with small context windows get compact tool schemas.
- Added a LaTeX report skill and template with report/business-paper/manual
  scaffolds, a `latex.template` tool (never overwrites) and a `latex.check`
  tool (validates class, packages, fonts and languages up front).
  `latex.build` now also builds without `latexmk`, and reports pages,
  overfull/underfull boxes, missing characters and hyphenation warnings.
- The matrix-game flow now runs through a dedicated background orchestrator
  (draft scenario from free text, get it approved, play it out, produce an
  after-action report); the interactive `/matrix` command became
  display-only (`show|list|replay|compare`), fixing a TUI hang.

### Round 6 — auto-mode, host commands, export

- A classifier `deny` becomes a question instead of a hard block whenever
  someone can be asked (TUI root, or a child with a relay channel back to a
  human); a hard deny remains only where nobody can be asked.
- The auto-mode classifier now knows about the active host-command lease and
  recent conversation context, so an explicit request against an active
  lease resolves to allow rather than ask.
- The deterministic prefilter recognizes file-moving commands
  (`mv`/`cp`/`rsync`/`install`) targeting outside the workspace as a
  distinct category.
- Denial counters now only count genuine denials, deduplicating identical
  calls within a short window, and the resulting message names the limit
  that was hit.
- `!`-prefixed operator commands (`!cmd`, `! cmd`, `!!`) now always run on
  the host rather than in the sandbox, with the real `$HOME`, generous
  limits, and an audit event — no approval needed, but `sudo`/`doas`/`pkexec`
  are still rejected (use the dedicated sudo window instead). They run
  immediately even mid-turn, with output delivered once the turn ends; Ctrl-C
  cancels a running one without losing partial output.
- The final answer of a turn is no longer lost when auto-compaction fires
  mid-turn. `/export` now also includes command output, `!` results, system
  lines, and background-agent completions.

### Round 5 — sudo approval window, tool surface, background orchestrators

- Pinned the Rust toolchain via `rust-toolchain.toml` so local and CI builds
  use the same compiler, `rustfmt` and `clippy`; added a CI path filter so
  documentation-only changes skip the Rust jobs, and `actionlint` for the
  workflows themselves.
- Added `host.sudo_exec {argv, reason}`: a dedicated approval window shows
  the exact command, cwd and worker; the password is entered there, masked,
  and never reaches the model, history, logs, traces or disk. Supports
  one-time or session-scoped approval (capped, cleared on new/resumed
  session, exit, or a wrong password). `shell.exec` rejects commands
  starting with `sudo`/`doas`/`pkexec` outright and points to this tool.
  Every decision is audit-logged without the secret.
- Added `fs.edit` for targeted string replacement (single match or
  `replace_all`) under the same approval and limits as `fs.write`.
- Added background orchestrators: an orchestrator started by the root agent
  in the TUI keeps running after the root's turn ends, with tools to query
  (`agent.status`, `agent.result`), message (`agent.message`,
  `parent.message`), and cancel it, plus configurable spawn-depth and
  fan-out limits, a token-budget reserve for a structured handoff near the
  budget end, and a per-child activity journal.
- Added a plan-mode tool surface (`plan.write`, `plan.exit`, `plan.enter`)
  and a plan graph (multiple named plans, `plan submit`/`step`), a
  structured `ask_user` tool, and TUI support for background-agent streaming,
  a goal marker in the status line, and a plan-mode key cycle.
- Numerous fixes: normalized credential input (stripped whitespace/CRLF),
  sessions without a user turn no longer saved, compaction keeps the last
  two user turns, `analyze` from a root session now spawns the correct
  explorer role, child response truncation preserves head and tail, and
  `shell.exec` timeouts now scale by command class.
- Documentation: added the background-agents guide
  (`docs/guides/background-agents.md`).

### Round 4 — knowledge surfaces, LaTeX worker, interrupts

- Reworked onboarding so switching credential source (interactive login vs.
  API key) replaces the provider's credential pool instead of only
  appending to it, fixing a startup failure after switching.
- Long tool output stays collapsed by default in the TUI, computed in
  wrapped screen lines with an expand toggle.
- A child agent's context window now comes from the model it actually calls
  (falling back to the parent's model rather than a fixed default); the
  token budget counts only new, uncached input plus output, with a wrap-up
  instruction near the limit and a graceful partial result at the limit.
- Added the knowledge surfaces: **Workbench** (pinned files/notes per
  session or project), **Kanban** (cards with comments, evidence and
  approval before a worker picks one up), **Diary** (an automatic per-agent
  log), **Palace** (a long-term memory graph with promote/supersede behind a
  review gate), and **Dream** (an idle-time reflection run that only
  produces proposals). All backed by cross-process file locks and read-only
  agent tools; nothing is written automatically without a review step.
- Interrupt and queueing model: Ctrl-C/Esc cancel only the running turn;
  already-sent messages and commands stay queued and are delivered right
  after. Commands during a turn are classified as immediate, staged (take
  effect next turn), or deferred until the turn ends.
- Added a LaTeX writer role and a sandboxed `latex.build` tool (runs only
  `latexmk`, no shell escape, fixed argv, per-call approval).

### Round 3 — matrix game, command tree, learning loop

- Added `/matrix`: an umpire-run multiplayer scenario with a deterministic
  Rust-side game master, sealed submissions, a replayable journal, and
  seats that see only their own projection.
- Added `--agent NAME` / `/agent use NAME` to pick the root agent
  definition, `/research` and `/research-deps` for bounded read-only
  research, and `/learn` for session-derived proposals that require
  explicit acceptance before anything is written to memory or skills.
- Reorganized the `harw` command line into task-grouped subcommands (`chat`,
  `exec`, `analyze`, `session`, `config`, `provider`, `model`, `auth`,
  `project`, `agent`, `knowledge`, `jobs`, `gateway`, `serve`, `web`,
  `service`, `mcp`, `channel`, plus system commands), with new global flags
  (`--profile`, `--cwd`, `--json`) and old command names kept as hidden
  aliases. Full old-to-new mapping in `docs/cli.md`.
- Added `harw project trust|untrust|status` to make loading a project's
  repo-local `.harw` configuration an explicit, per-project decision.
- Added `harw completions` (bash/zsh/fish/elvish/powershell), with install
  and uninstall of the canonical shell-specific completion location.
- Added persistent permission scopes (session / project / global) and
  `/permissions` to manage allow/deny rules with argument patterns at any of
  those scopes, plus project discovery and a per-project `.harw` state
  directory.
- Added session metadata (title, timestamps, project) for the session
  picker, an approval dialog with "always allow this exact call" and
  "switch to auto mode" options, `/export` to Markdown, and addressable
  long-term memory facts with confidence decay and secret-pattern redaction
  before write.
- Fixed a context-budget bug where a long tool-heavy turn could push the
  triggering user message itself out of the history sent to the model; the
  triggering message is now always preserved, with older tool results
  trimmed first. Raised the auto-compaction trigger from 120k to 500k input
  tokens.
- Security: closed a gap where the closed UIA/Root/Child/Worker spawn matrix
  was implemented but never actually consulted by the runtime, so a spawn
  request's organizational role was not checked; added an integration test.
  Added `#[serde(deny_unknown_fields)]` across configuration and wire-payload
  structs that deserialize untrusted input, closing a route for silent
  authority injection via extra keys. Removed two redundant, unnecessary
  `unsafe impl Send/Sync` blocks.
- TUI input hardening: grapheme-cluster-aware cursor movement (fixes
  corruption with combining diacritics and ZWJ emoji), display-width-aware
  line wrapping for wide glyphs, a stricter history-recall trigger, CRLF
  normalization on paste, and a taller, dynamically sized composer.

### [0.2.0] — 2026-07-16

First tagged pre-release. Highlights:

- **Command surface**: alias support and duplicate-registration detection in
  the operation registry; strict compile-time validation for the
  `FromRawArgs` derive macro.
- **Live session controls**: `/model`, `/provider` and `/effort` now switch
  the running session for real (validated against catalog and credential
  state, atomic fail-close on incompatibility) instead of only affecting the
  next session.
- **`harw` SDK facade crate**: re-exports the canonical public types from
  the runtime crates behind a single `harw::prelude`, with a runnable
  example.
- **Agent DSL**: compiled agent definitions gain a deterministic BLAKE3
  snapshot ID; DSL errors carry a field-path location.
- **Type consolidation**: shared ID newtypes (`ProviderId`, `ModelId`, ...)
  gained ergonomic string-like trait impls, replacing ad hoc `String`
  aliases across the model catalog.
- **Fixes**: an argument-tokenization bug that dropped the second token in
  multi-word subcommands; a long-lived session controller replacing a
  fresh-per-command one that was resetting state; a chat-turn failure (for
  example an expired credential) no longer hard-crashes the TUI process.
- **Known unstable** in this milestone: the fluent `Harness::builder()` API,
  a typed parent-child return pipeline, full IR-to-runtime consumption, the
  goal graph, `DurableJobRunner`'s CLI wiring, and the memory cognition
  loop's end-to-end wiring.

See `docs/migration/0.1.0-to-0.2.0.md` for the upgrade notes from the
previous, untagged state.
