# Harw-DoD (Detect · Orient · Defend)

> Source guidance updated 2026-12-22. Installed acceptance remains open. See the [disposable VM checklist](../planning/pr180-persistent-uia/vm-walkthrough.md).

Harw-DoD monitors host activity around agent operations, including process
starts, network connections, configured integrity watches, authentication
and resource pressure. Independent Linux operators can provision a separate
path for a timed Freeze and optional early Thaw. Requests to isolate a
target's network, lift that isolation or end all of its processes exist
behind further opt-ins. Ordinary installation leaves every one of these
paths off.

The suite uses its own Makefile, service accounts and system directories.
Its crates live under `harw-dod/` in the root Cargo workspace. The ordinary
[Harwness installation](install.md) and this privileged package have
separate installation procedures.

**Naming.** "Harw-DoD" is the name of the suite in human-facing text. Crate
names (`harw-dod`, `harw-dod-*`), binary names (`harw-sentinel`,
`harw-probe-*`, `harw-warden`), FHS paths (`/etc/harw-dod`,
`/var/lib/harw-dod`, …), socket paths, groups, config keys and unit file
names keep their existing spelling; renaming them would break every
installation for no functional gain (see the
[facade charter](../design/harw-dod-charter.md#2-the-name)).

See [Read DoD evidence on one host](dod-observations.md) for sensor coverage,
job identity, application events and independent containment readback.
For optional owner-scoped incident observations and isolated metadata checks,
see [Assign a DoD incident to a Personal UIA](dod-assistant.md).

## Operator flow (PL-97)

The short path from a fresh host to `harw dod status` reporting a running,
harw-aware suite. Each step links to the details further down.

1. **Install the suite** (once, as the unprivileged operator, not as
   root): `make dod-install` ([Installation](#installation)) builds as the
   invoking user and then escalates by itself (`sudo -E`) for the file
   install and the enable step; `build` refuses to run as root, so
   `sudo make dod-install` fails. Alternatively `make dod-build`, then
   `sudo make -C harw-dod install-existing`, which installs the already built
   artifacts and skips the enable step. `install` ends
   by running `scripts/service.sh enable`, which validates
   `/etc/harw-dod/config.toml` first; on a fresh host without a chosen
   `active_profile` that last step refuses and nothing is started (the
   files, accounts and units are installed by then).
2. **Give harw a delegated cgroup root** so its jobs land in
   `harw-job-<attempt>` cgroups: run harw under `harw service install`
   (`harw-serve` user unit) or `deploy/systemd/harw-control.service`, or
   start it with `systemd-run --user --scope -p Delegate=yes harw …`, or
   set `[jobs] cgroup_root` ([Observe harw jobs](#observe-harw-jobs-pl-97-e3)).
3. **Generate the profile** as the harw user: `harw dod config suggest`
   prints the `[profiles.harw-jobs]` stanza for the resolved root plus the
   matching `[dod] allowed_cgroup_prefixes` for harw's own config. The
   stanza is filled in only when `[jobs] cgroup_root` is set or
   `HARW_CGROUP_ROOT=<root>` is exported; otherwise `config suggest` prints
   the `<R>` template and lists the service-unit cgroups
   (`system.slice/harw-control.service`, `…/app.slice/harw-serve.service`)
   as candidates. `harw dod doctor` falls back to a delegated service-unit
   cgroup, `config suggest` does not;
   `harw dod config suggest --drop-in` prints the sentinel and probe
   drop-ins. Merge the profile into `/etc/harw-dod/config.toml` (root-owned,
   not group/world-writable) and check it with
   `sudo harw dod config check`.
4. **Enable**: `sudo harw dod enable` (the same steps as
   `make -C harw-dod enable`: config check, `systemctl daemon-reload`,
   `systemctl enable --now harw-dod.target`). This leaves any independent Warden activation unchanged.
5. **Read the posture**: add the operator to `harw-dod-readers`
   ([Exports read by harw](#exports-read-by-harw)), log in again, then
   `harw dod status`, `harw dod doctor` (prerequisites, the three
   cgroup-root checks and the execution chain table), `harw dod findings
   -n 5` and `harw dod sensors`. In the TUI: `/dod status` and `/dod view`;
   models get the read-only tools `dod.status`, `dod.findings` and
   `dod.sensors` and, on first use, the bundled `harw-dod` skill.
   `harw doctor` adds one `chain/<stage>` check per readiness stage
   (`installed`, `configured`, `running`, `ready`), warnings only.

**Running as root (euid 0).** `harw dod enable|disable|restart` and
`harw dod warden enable|disable` require euid 0 and otherwise exit `3`
("refused") without changing anything; `enable` and `restart` also exit
`3` without a valid `active_profile`. The read-only actions run as any
user. Under `sudo`, the harw home is the one of root's environment unless
you pass `--home`, so `[jobs] cgroup_root` of the operator's config is not
seen; run `config suggest` and `doctor` as the harw user. As euid 0 harw
never treats its own cgroup as a delegated root (resolver step 3), and
`harw dod doctor` reports the cgroups of the harw service units (looked up
for `SUDO_UID`) only as candidates with the reason "root can write every
cgroup".

Use `harw dod findings --job JOB_ID` in the project containing the job
records. Current findings need the exact observed cgroup and launch identity
for job attribution. A matching path alone cannot establish that association.
See [job identity and retained counts](dod-observations.md).
The chat command `/dod config suggest` supplies a static template. Use the
CLI for local root resolution and `harw dod doctor` for the execution chain.

## Purpose

An agent harness that can execute arbitrary commands needs a way to answer
"what did this actually do to the machine, and can I stop it". DoD is that
answer, split into two halves:

- **Observation** — a set of *sensors*, each reading exactly one host
  source (a `/proc` file, a sysfs directory, cgroup v2 accounting, netlink
  audit records, or a kernel event via eBPF) through exactly one
  capability, and turning it into a typed reading or security event.
- **Escalation and enforcement** — turning a sensor's findings into rule
  evaluations, and, if a signed authorization says so, into an enforcement
  action (freeze a cgroup, cut network egress, kill a process tree). This
  half is shipped but **disabled** in every default install; see
  [Warden](#the-warden-shipped-but-disabled).

## Components

The DoD domain (`harw-dod/crates/`, part of the root workspace) has 34 crates.
Grouped by role, with what each one is responsible for (the list below
names the main ones):

**Access and data vocabulary** (shared foundations, not sensors themselves)
- `harw-dod-cap` — the capability/read-scope vocabulary every sensor is
  built against (`Capability`, `ReadScope`, `SensorHandle`, …).
- `harw-dod-signals` — the reading/event vocabulary (`Sensor` trait,
  `SensorReading`, `SecurityEvent`, `HostSample`, …).
- `harw-dod-readfs` — the single filesystem seam unprivileged sensors read
  through; no sensor opens a path itself.
- `harw-dod-fixtures` — the shared fixture/test harness all sensor crates
  inherit from.

**Sensors** (each owns exactly one host source and one capability)
- `harw-dod-cpu` (`/proc/stat`), `harw-dod-memory` (`/proc/meminfo`),
  `harw-dod-thermal` (`/sys/class/thermal`), `harw-dod-gpu`
  (`/sys/class/drm`), `harw-dod-blockio` (block device stats in sysfs),
  `harw-dod-netcounters` (`/proc/net/dev`), `harw-dod-cgroup` (cgroup v2
  accounting), `harw-dod-listener` (open listening sockets with cgroup
  attribution), `harw-dod-workspace` (structural drift in this repo's own
  Cargo dependency graph), `harw-dod-scanreport` (reads third-party
  scanner reports; never invokes a scanner itself), `harw-dod-authlog`
  (login events via `auid`, backed by `harw-dod-netlink`),
  `harw-dod-fsmon` (fanotify-based file-write watcher, library half of
  `harw-probe-fs`), `harw-dod-procmon` (process start/exit via eBPF,
  library half of `harw-probe-bpf`).

**eBPF and translation infrastructure**
- `harw-dod-bpf` — the eBPF loading layer behind a trait, shared by
  `-procmon` and `-flow`.
- `harw-dod-flow` — translates raw eBPF connection events into
  `SecurityEvent`s (TCP connect observation).
- `harw-dod-netlink` — the netlink transport `-authlog` reads audit
  records through.

**Evaluation**
- `harw-dod-rules` — turns observations into `Finding`s: rules, baselines,
  severity.
- `harw-dod-sentinel` — the unprivileged collection point: holds sensors,
  polls them, tracks health, buffers what they produce. Contains no
  source-parsing logic itself.

**Escalation and enforcement**
- `harw-dod-escalate` — the one place a `Finding` becomes an authorized
  action.
- `harw-dod-warden-proto` — the wire protocol between escalation and the
  enforcer.
- `harw-dod-warden` — the enforcer (library half): freeze/release cgroups,
  cut network egress, kill process trees.
- `harw-dod-netpolicy` — a pure data type describing which egress rules
  should apply for a scope; applies nothing itself.

**Facade and running processes**
- `harw-dod` — the curated facade intended for the rest of the workspace;
  a consumer that wants "observe the host" or "evaluate a finding" should
  depend on this, not on individual sensor crates (no workspace crate
  depends on it yet).
- `harw-sentinel` — the unprivileged binary: runs the sensors and the
  collection loop.
- `harw-probe-fs` — the compatibility command for the unavailable
  filesystem sensor. The shipped unit has no capabilities and is skipped.
- `harw-probe-bpf` — the privileged (`CAP_BPF`, `CAP_PERFMON`) eBPF probe
  binary; push-only, no receive path.
- `harw-warden` — the enforcer binary, listening on a systemd-activated
  `SOCK_SEQPACKET` socket.

## Data flow

```
   unprivileged                      privileged (per-probe capability)
 ┌───────────────┐   /proc,/sys,    ┌───────────────┐
 │  harw-sentinel │◄── cgroup v2 ────│                │
 │ (poll loop,    │   netlink        │                │
 │  no source     │                  │                │
 │  parsing)      │◄── sentinel.sock ┤ harw-probe-bpf │  eBPF (CAP_BPF, CAP_PERFMON)
 │                │                  │                │
 └───────┬────────┘                  └───────────────┘
         │ readings / SecurityEvents
         ▼
 ┌───────────────┐
 │ harw-dod-rules │  findings, baselines, severity
 └───────┬────────┘
         │ Finding
         ▼
 ┌────────────────┐   signed authorization required
 │ harw-dod-escalate│─────────────────────────────┐
 └────────────────┘                               │
                                                    ▼
                                          ┌───────────────┐
                                          │  harw-warden   │  freeze/release cgroup,
                                          │ (own user,     │  cut egress, kill tree
                                          │  socket-       │
                                          │  activated,    │
                                          │  DISABLED by   │
                                          │  default)      │
                                          └───────────────┘
```

`harw-sentinel` is the unprivileged collection point. The eBPF probe and
the opt-in audit netlink probe use push-only connections to its socket.
Each probe holds only the capabilities needed to observe its source.

## Privilege model

- **System accounts** (`deploy/sysusers.d/harw.conf`, installed via
  `systemd-sysusers`, no login shell, no home directory), one per binary:
  `harw-sentinel`, `harw-probe-fs`, `harw-probe-bpf`, `harw-warden`. The
  Warden never runs as `root`.
- **Groups:** `harw-dod-config` gives the sentinel and the eBPF probe
  read-only access to `/etc/harw-dod`; `harw-ipc` lets the sentinel create,
  and admitted probes connect to, `/run/harw/sentinel.sock`;
  `harw-warden-clients` (empty by default) may connect to
  `/run/harw/warden.sock` — add the escalation client explicitly;
  `harw-dod-readers` (empty by default) may read the sentinel exports in
  `/var/lib/harw-dod/export` — see
  [Exports read by harw](#exports-read-by-harw).
- **Capabilities, per binary, and nothing beyond them:**
  `CapabilityBoundingSet`/`AmbientCapabilities` are empty for
  `harw-sentinel` (no elevated capability at all); `CAP_BPF CAP_PERFMON`
  for `harw-probe-bpf` (the loader refuses to attach tracepoint/FEntry
  programs without both); empty capability sets for the unavailable
  `harw-probe-fs`; and `CAP_DAC_OVERRIDE` for
  `harw-warden` (writing the root-owned `cgroup.freeze`/`cgroup.kill`
  files). `CAP_NET_ADMIN` (running `nft` for network isolation) is not in
  the shipped unit; it is added only by a `harw-warden.service.d/isolation.conf`
  drop-in when `warden.toml` allows `isolate-network`/`lift-isolation`,
  and without it the warden then refuses to start (`NetAdminMissing`).
- **Root-owned files and FHS directories** (default prefix `/usr/local`;
  `PREFIX=/usr` for a distribution package):
  - programs: `/usr/local/libexec/harw-dod`
  - eBPF objects + manifest: `/usr/local/lib/harw-dod/bpf`
  - configuration: `/etc/harw-dod`
  - state/telemetry: `/var/lib/harw-dod`, `/var/log/harw-dod`
  - sentinel exports: `/var/lib/harw-dod/export` (`findings.jsonl`,
    `health.json`)
  - runtime sockets: `/run/harw/sentinel.sock`, `/run/harw/warden.sock`
    (`/run/harw` is created by `deploy/tmpfiles.d/harw.conf`; the
    infrastructure daemons use `/run/harw/infra/`)
- Each systemd unit additionally sets `NoNewPrivileges=yes`,
  `ProtectSystem=strict`, `ProtectHome=yes`, `PrivateTmp=yes`,
  `SystemCallFilter=@system-service` (plus the few syscalls the binary
  needs, e.g. `bpf`, `perf_event_open`, Landlock), and
  scopes its writable paths to exactly what that process needs
  (`ReadWritePaths`).
- The package **never** installs into a user's `~/.harw` tree, and never
  runs as, or touches files owned by, a regular user account.

## How it integrates with harw

The main Harwness config carries a `[dod]` section
(`harw-config/src/dod_toml.rs`) that holds advisory escalation settings for
display and the doctor (not binding policy) — separate from DoD's own `/etc/harw-dod/config.toml`,
which is the system-level sensor/profile configuration DoD itself reads.

> **The escalation keys of `[dod]` are advisory.** `kill_requires_human`,
> `auto_freeze`, `proof_key_dir` and `allowed_cgroup_prefixes` authorize,
> enable or disable no action. The binding TCB policy lives only in
> root-owned files under `/etc/harw-dod/` (see the end of this section).
> Today only `allowed_cgroup_prefixes` is read outside config loading (by
> the doctor, for its cgroup-root checks); `kill_requires_human` and
> `auto_freeze` are validated or merged at load time and used for nothing
> else (the doctor does not show `auto_freeze` today). `export_dir` is
> different: harw's read-only posture and display path consumes it
> (`harw-runtime/src/assembly.rs`, via the security-signals context
> provider) to locate the sentinel exports. `findings_window_hours` is
> validated at load time; no consumer outside config loading was found in
> the code today, so it is configuration for that same display path.

The [configuration reader](../../harw-config/src/dod_toml.rs) defines accepted
keys. The [PL-100 plan](../planning/100-dod-ai-integration/README.md) also
describes proposed interfaces. Check installed paths below before using a
planned operation.

The `[dod]` section's defaults are deliberately restrictive
("secure/off"):

- `kill_requires_human` — must be `true`; rejected in every configuration
  layer if set to `false`. Advisory: it documents that a kill is never
  taken without a human, but it is not what enforces that.
- `auto_freeze` — **advisory only; no action depends on it** (default
  `true`). It does not control automatic freezes: nothing freezes
  automatically. A repository layer can only keep it at `true`, never
  turn it off.
- `proof_key_dir` — where the keys for `SignedAuthorization` verification
  live; never inherited from an untrusted config layer. Advisory; the
  Warden/escalator use their own root-owned policy.
- `allowed_cgroup_prefixes` — which cgroup path prefixes the escalation
  chain may address at all; an untrusted layer may only narrow this list,
  never widen it. Advisory; only the doctor reads it, the Warden/escalator
  use their own root-owned policy. The one canonical form is an absolute path strictly
  below the cgroup2 mount (`/sys/fs/cgroup/<…>`, trailing `/` optional);
  a relative entry is rejected. `harw_config::dod_toml::warden_cgroup_id`
  converts an entry to the Warden's relative `CgroupId`
  (`/sys/fs/cgroup/user.slice/harw.slice` → `user.slice/harw.slice`).
- `export_dir` — explicit directory of the sentinel exports that harw
  reads (absolute path). Unset (default): `/var/lib/harw-dod/export` if
  readable, else `<HARW home>/dod/export`. Like `proof_key_dir`, never
  taken from an untrusted (repository) layer — a repository must not be
  able to point harw at fabricated posture.
- `findings_window_hours` — how far back harw summarizes exported findings
  (default `24`, must be at least `1`); set by trusted layers only.

These invariants are checked while the `[dod]` table is loaded: a `[dod]`
table in any layer — trusted or not — with `kill_requires_human = false`, a
blank or non-canonical (relative, outside `/sys/fs/cgroup`)
`allowed_cgroup_prefixes` entry, a relative `export_dir` or
`findings_window_hours = 0` makes harw's config loading fail with a
`[dod]: …` error instead of starting with that value.

Enforcement itself lives entirely in the escalation/warden binaries, and
their binding policy is **not** this section. It comes from root-owned
files that harw cannot change:

- `/etc/harw-dod/config.toml` — sensor/profile configuration, loaded with
  `load_system_config` (requires root-trusted ownership of the path).
- `/etc/harw-dod/warden.toml` supplies the Warden proof policy, permitted
  actions, scope prefixes and additional deny rules. The built-in deny
  rules still apply. The Warden loads policy at service startup.
- `/etc/harw-dod/escalator.toml` sets the independent reviewer and service
  identities, exact target, evidence spool group and one opt-in each for
  early Thaw, network isolation, its lift and ending processes. All four
  default to off.
  Each pending review rechecks the applicable policy and original requester.

### Owner settings and activation

Use trusted home or active-profile configuration. A repository cannot
select the triage model or opt into dispatch. The dispatcher is off by
default. Set `[dod.dispatch] owner = true` only for the designated host
owner. Its protected lease prevents two homes from dispatching concurrently.
See the [local owner prerequisites](../planning/dod-onion-terminal/07-dod-watch-deployment.md#explicit-opt-in).

- `[dod.watch] mode` accepts `off`, `notify` and `triage`. The configured
  default is `triage`. Without a triage model, the effective mode is
  `notify`. The gateway publishes deterministic notices and cannot borrow
  a model from the chat session. The parsed `autoconnect` setting defaults
  to true. It cannot itself create a running service or grant access.
- `[dod.triage]` accepts `model = "provider/model"`, `effort`, `max_tokens`
  and `max_parallel`. Use `harw dod model show`, `set` or `clear` as the
  home owner. Review provider locality with `harw dod doctor`. A remote
  provider can receive bounded evidence. The gateway also checks the
  active profile's egress readiness before starting model triage.
- The separate installed Owner profile uses `HARW_DOD_OWNER_CONFIG` on
  its root gateway and a private socket to the independent service account.
  Its notify-only service cannot generate a new answerable question.
  Connected phones can still receive direct notifications. Optional
  [FCM wakes](../planning/dod-onion-terminal/07-dod-watch-deployment.md#optional-background-wake-notifications-m6)
  require a dedicated non-root gateway running the local dispatcher.
  Choose one supported setup and retain the original socket permissions.
- `[dod.approve] tui_tty` is a parsed preference. It does not create an
  approval requester or give a TUI, model or assistant control over a
  Warden action. The supported approval helper uses a separate login.

#### Hand existing dispatcher state to the Owner service

This step is optional and explicit. The daemon, `--prepare`, `--apply` and
`--rollback` never start it. Stop the gateway and `harw-dod-owner.service`, run
`provision-owner-profile.py --dod-handoff --manifest PATH` for a preview, then
repeat with `--confirm-digest DIGEST`. If a confirmed run is interrupted,
repeat the same command before restarting either service. Once either owner has
gone on, the rerun can be refused with `installed DoD owner already has its own
state`, and the legacy source stays unmarked. The full procedure is in the
[Owner profile guide](phone-owner-profile.md#hand-over-existing-dodwatch-state-optional).

#### Return the Owner service to the previous version

The previous version refuses a state that contains recorded gaps or remembered verdicts, and its security watch then does not start. Rewrite the state before you install the previous version, with the `harw-dod-owner` of the version that is still installed. Replace `RELEASE` with the release directory from `ExecStart` in `harw-dod-owner.service`:

```sh
systemctl --user stop harw-gateway.service
systemctl stop harw-dod-owner.service
runuser -u harw-dod-owner -- RELEASE/harw-dod-owner rollback
runuser -u harw-dod-owner -- RELEASE/harw-dod-owner rollback --confirm DIGEST
```

The first `rollback` call is a preview. It reports counts and a digest and does not change the state. Pass that digest in place of `DIGEST`. The result is `rewritten`, or `already-readable` when nothing has to change. If a confirmed call is interrupted, repeat it. Do not start this version again before installing the previous one, because it can record new gaps. If it did run, repeat both calls.

The source position, open rows, attempts, questions, receipts and the journal are kept, so no reported finding is lost or repeated. Dropped are the details and totals of recorded gaps, the memory of earlier model verdicts, the count of "treat normally" answers, and overrides that `human_overrides_total` has not counted yet. The mark for an open gap stays. The previous version also forgets which activities were already known within one boot, so a new occurrence of such an activity can be asked about or triaged again.

The command refuses to run as root, while the service runs, without a state, and when the state belongs to another Sentinel export. It also refuses with `DoD answer is still staged`. In that case start this version once so that it settles the answer, stop it and repeat the preview. Do not restore an older copy of `state.v1`: that would repeat findings.

### Independent approval of a timed freeze

The Linux Escalator package includes an opt-in independent approval path
for one 30-second freeze of a configured cgroup. The dedicated approver
runs `/usr/local/libexec/harw-dod/harw-dod-approve <spool-id>` from their own terminal session outside
harw control. The helper displays the finding, exact cgroup, kernel ID,
duration, deadline and proposal digest. It asks for the first 12 hex
digits of the digest, then the Escalator requests polkit `auth_admin` for
the exact proposal. The audit identifies the requesting UID. Polkit's
`pkcheck` response does not include the administrator's UID.

The package installs both socket-activated units and the polkit action in
the system polkit action directory. These units require a root-owned
`/etc/harw-dod/escalator.enable` file. Removal prevents new approvals and
revokes pending confirmations, including while the service is running.
Root provisions `/etc/harw-dod/escalator.toml` with `schema_version = 1`,
distinct nonzero `escalator_uid`, `sentinel_uid`, `gateway_uid`,
`approver_uid` and `warden_uid`, `spool_gid` for `harw-findings`, and the
exact `cgroup` path relative to the cgroup v2 mount. Enroll the dedicated
human account in `harw-dod-approvers` and the Escalator UID in Warden policy.
The installed systemd service takes the `escalator` proof credential from
the root-controlled Warden key directory. Warden policy separately limits
the allowed action and target.

Sentinel retains its private `spool` by default. An explicit
`HARW_DOD_ESCALATOR_SPOOL_GID` setting in the Sentinel unit selects
`/var/lib/harw-dod/escalator-spool`. Use the numeric GID of `harw-findings`.
The package's tmpfiles rule provisions this distinct setgid reader spool
and preserves its mode across boots and upgrades. Sentinel produces
enforcement records only for complete unique trigger origins. Historic
and incomplete records remain available for review.

Run the same command with the same spool ID to read its existing receipt,
including after a service restart. An unresolved intent is retained and
reconciled against the Warden's durable action ledger by exact nonce and
authorization. A missing terminal record leaves the outcome unresolved,
including after the displayed deadline. A recovered execution receipt records historical execution.
The 30-second hold may already have expired.

Root can opt in to an independent early Thaw with
`allow_early_thaw = true` in the Escalator policy and the Warden's own
`thaw-cgroup` grant. The same dedicated approver runs
`/usr/local/libexec/harw-dod/harw-dod-approve <spool-id> --thaw`.
The helper displays the original Freeze approval and scheduled release
before requesting separate administrator authentication. The Warden
checks the exact original Freeze, live Cgroup identity and still-active
timed hold before it thaws the Cgroup. It continues to own the automatic
timer. Repeating the command retrieves the independently recorded Thaw receipt.

The independent approver listener requires Linux socket-bound peer pidfds
(`SO_PEERPIDFD`). This keeps the approval bound to the connecting process
through confirmation and administrator authentication.

Before upgrading an older Warden to the native nftables backend, use the
installed Warden to lift its existing network isolations. Stop the old
Warden socket and service after those releases. The package installer
checks the prior table without changing it and refuses replacement if
the table still contains objects or its state cannot be verified.

The TUI can display evidence and authorized Inbox actions. A decision about
triage never enters the independent approval process. Use the separate
helper and administrator challenge below for any supported action.

For a policy with `allow_early_thaw = true`, the same enrolled requester
can run the helper with the original Freeze spool ID and `--thaw`. It
shows the original approval digest and scheduled thaw and requires a
fresh typed confirmation and Polkit authorization. Warden independently
checks the original hold. Otherwise leave the Warden timer to release it.
A repeat of the same invocation retrieves a retained receipt when
available. An unresolved receipt means the effect is uncertain. Check
the existing receipt and the cgroup state before considering any new
request. The packaged helper accepts the spool ID and at most one of
`--thaw`, `--isolate-network`, `--lift-isolation` and `--kill-process-tree`.

The Escalator publishes bounded outcome history in
`/run/harw-escalator/audit/outcomes.json` for `harw-dod-readers`.
The active journal owner checks exact Warden receipts between approvals
and refreshes the projection while idle. Consult [the readback guide](dod-observations.md)
for independent expiry and unknown fields. Android **Decisions** shows
recorded history. Once the history contains a network or process request,
the projection uses a newer version. Older clients reject that report and
show the audit as unverifiable. A history of Freeze and Thaw stays readable.

### Isolating, releasing or stopping a target

The same helper can request three further actions for the configured
cgroup. All of them are off after installation. Only the enrolled human
approver can request them in an independent terminal. No assistant, client,
model or triage verdict can create, prefill or approve a request.

| Request | Effect | Undo |
|---|---|---|
| `harw-dod-approve <spool-id> --isolate-network` | Cuts inbound and outbound traffic. Open connections are lost. There is no timer | `--lift-isolation` with the same spool ID |
| `harw-dod-approve <spool-id> --lift-isolation` | Removes the isolation that the same requester approved for this spool ID | A new isolation from a new finding |
| `harw-dod-approve <spool-id> --kill-process-tree` | Ends every process in the cgroup and below it. Unsaved work is lost | None |

Root has to opt in twice, and for the network also a third time:

1. In `/etc/harw-dod/escalator.toml` set `allow_network_isolation = true`
   together with `allow_isolation_lift = true`, or
   `allow_process_tree_kill = true`. The Escalator refuses a policy that
   allows isolation without its lift.
2. In `/etc/harw-dod/warden.toml` add `isolate-network` together with
   `lift-isolation`, or `kill-process-tree`, to `allowed_actions`. The
   Warden's default allows Freeze and Thaw only.
3. For the network actions also give the Warden `CAP_NET_ADMIN` through a
   `harw-warden.service.d/isolation.conf` drop-in. The shipped unit still
   lacks this capability. The repository file
   `harw-dod/packaging/warden-isolation.example.conf` shows the lines. It
   is documentation only and is never installed or activated.

Removing an opt-in withdraws a pending request, also after the prompts.

The helper shows the exact cgroup, its kernel ID, the consequence and
whether it can be undone. It asks for the short proposal digest as usual.
Isolation and ending processes then ask for a second, separate phrase
that names the kernel ID. Only this typed phrase becomes the signed
irreversible acknowledgement. A mismatch cancels the request. Afterwards
each action needs its own Polkit administrator authentication.

A request starts only from a finding that is less than five minutes old,
directly observed and of severity `critical`. **No shipped rule reports
`critical` today, so isolation and process requests are refused until a
rule does.** The escalation stage is never lowered to make them pass.
Another active timed hold on the same cgroup from a different finding also
refuses the request.

Only one isolation per target can be outstanding. Its approval record is
kept until a lift is recorded, regardless of age. A lift also works after the
cgroup itself is gone and then removes only the remaining rules. It is
refused while another cgroup occupies the same path, for example after a
service restart or a reboot.

In that case the approval record of the old kernel ID stays, and it keeps
one of the 256 retained isolation slots. Any native rules that remain for the
old kernel ID do not affect the new cgroup. They make a new isolation at the
same path fail, however, because the Warden names its rules after the path.
Stop the replacing unit until the path is empty and request
`--lift-isolation` with the original spool ID. This also closes the record
when the rules are already gone. If the path cannot be emptied, check for
rules of the old kernel ID on the host and remove them there. The record
stays until a lift succeeds.

An outcome is reported as observed only from evidence: the Warden's own
rule readback for the network, or an empty or removed cgroup directly after
the Warden's reply for ended processes. Otherwise the receipt says that the
Warden recorded the execution, or that the outcome is unresolved. An
unresolved request is never sent again. Release an unresolved isolation with
`--lift-isolation`. A lift that verifiably did nothing can be requested
again with a new proposal and authorization. An unresolved lift cannot. In
that case check the Warden's ledger and the native rules on the host.

### Component availability

| Component | State |
|---|---|
| `[dod.triage]`, `harw dod model`, dispatch and `[dod.watch]` | Local gateway path with explicit owner and model selection |
| `harw dod verdicts` | Read-only access to retained verdicts |
| Independent Escalator, `harw-dod-approve` and Polkit | Opt-in timed Freeze. Separately enabled early Thaw, network isolation, its lift and ending processes |
| `warden.toml`, Warden deny rules and network backend | Implemented in source. Installed kernel acceptance remains open |
| `harw dod status`, `sensors`, `warden status` and `inbox` | Read-only views. Inbox uses the local gateway and separate grants |
| `harw dod assistant` | Optional owner-scoped observation and isolated analysis on supported builds |
| TUI approval, generic proposals, `harw dod frozen` and `/dod tune` | Outside the installed approval path |

### Observe harw jobs (PL-97 E3)

harw runs every job in its own `harw-job-<attempt>` cgroup below one
**delegated cgroup v2 root** `R`. The same `R` drives harw's executors,
the DoD profile and the Warden prefixes. harw resolves it in this order
(`harw_job_runtime::host::resolve_delegated_root`):

1. `[jobs] cgroup_root` in harw's home or profile config (an untrusted
   repository layer cannot set it). It applies to the interactive and
   one-shot `harw` paths (chat, TUI) and to the verify runner; `harw serve`
   and `harw web` do not read it yet and use the next steps;
2. the `HARW_CGROUP_ROOT` environment variable (the verify runner still
   accepts the deprecated `HARW_VERIFY_CGROUP_ROOT`);
3. the cgroup harw itself runs in (its parent when harw sits in the
   `harw-main` leaf, see below), when there is real delegation evidence:
   writable cgroup2 plus systemd's `user.delegate`/`trusted.delegate`
   xattr, or, outside a user manager, a cgroup systemd handed to the
   unit's `User=`. Write access alone is not enough (every cgroup below
   `user@<uid>.service` belongs to the user, so a terminal's `app-*.scope`
   would pass), and this step never applies as euid 0. The `harw-serve`
   user unit (`harw service install`) and
   `deploy/systemd/harw-control.service` both set `Delegate=yes`.
   `harw dod config suggest` and `harw dod doctor` skip this step: the CLI's
   own cgroup (a terminal scope or the sudo session) is never harw's job
   root. Without steps 1–2 they list the service roots as candidates;
4. none: jobs run without their own cgroup, and harw logs the hint to
   start it under `systemd-run --user --scope -p Delegate=yes harw …` or
   from one of those units.

`R` must be an absolute path strictly below `/sys/fs/cgroup`; anything
else is refused. Both units also set `DelegateSubgroup=harw-main`: on
systemd 254 or later harw itself runs in the leaf `R/harw-main`, `R` holds
no process, and the memory/pids controllers can be enabled for the job
cgroups. Older systemd ignores the key with a warning. harw then lives in
`R` itself, so the kernel's "no internal processes" rule can keep the
memory/pids controllers off for the job cgroups: membership, kill and
observation work, and the limits may only be partial. The same holds for
the `systemd-run --user --scope -p Delegate=yes` route (scopes have no
`DelegateSubgroup=`); to get limits there, point `[jobs] cgroup_root` or
`HARW_CGROUP_ROOT` at a child cgroup of the scope that holds no process.

On installs where `harw-job-exec` (the job sandbox trampoline) does not sit
next to `harw`, set `[jobs] trampoline = "/abs/path/harw-job-exec"` (trusted
layers only; same paths as `[jobs] cgroup_root`, `harw serve` and
`harw web` look next to `harw`). `harw doctor` warns when the trampoline is
missing.

`harw dod config suggest` prints, for the resolved `R`, the DoD profile
and the matching harw entry:

```toml
[profiles.harw-jobs]
scope = "cgroups"
cgroup_paths = ["/user.slice/user-1000.slice/user@1000.service/app.slice/harw-serve.service"]
include_descendants = true
sensors = ["exec", "tcp-connect"]

# harw's own config:
[dod]
allowed_cgroup_prefixes = ["/sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service/app.slice/harw-serve.service"]
```

The profile's `cgroup_paths` are relative to the probe's `--cgroup-root`
(the cgroup2 mount, `/sys/fs/cgroup`) with a leading `/`; harw's
`allowed_cgroup_prefixes` use the canonical absolute form. Values are
printed as TOML strings with escaping, so systemd escapes in cgroup names
(`\x2d`) survive. Without a resolved root the command prints the template
with `<R>` placeholders, the service roots that exist on this host, and
the probe ordering requirement below.

`harw dod config suggest --drop-in` prints two systemd drop-ins:

- `harw-sentinel.service.d/harw-jobs.conf` resets `ExecStart=` and adds
  `--cgroup-root <R>`, so the sentinel's cgroup sensor reports the
  `harw-job-<attempt>` cgroups (the direct children of `R`).
- `harw-probe-bpf.service.d/harw-jobs.conf` handles ordering. **`R` must
  exist before `harw-probe-bpf` starts**: with a `scope = "cgroups"`
  profile the probe refuses to start while no configured cgroup root
  resolves. When `R` belongs to a system unit (for example
  `/system.slice/harw-control.service`) the drop-in adds
  `BindsTo=<unit>`, `PartOf=<unit>` and `After=<unit>`. The probe resolves
  cgroup ids once at start, and every start of the unit creates `R` anew:
  `BindsTo=` stops the probe when the unit stops or fails (no silent watch
  on a stale cgroup), `PartOf=` restarts it with the unit. After a crash
  and automatic restart (`Restart=on-failure`) run `sudo harw dod restart`.
  When `R` belongs to the user manager or to a transient scope, systemd
  cannot order the probe after it. Start harw first
  (`systemctl --user start harw-serve`), then run `sudo harw dod restart`,
  and run it again after **every** `harw-serve` restart (`Restart=always`,
  `harw update`): each restart gives `R` a new cgroup id. New job cgroups
  below `R` are picked up by the probe's rescan (every 2 s) without a
  restart.
- The sentinel `ExecStart=` argument doubles `\` and `%`, so systemd
  passes `R` verbatim (no unescaping, no specifier expansion).

`harw dod doctor` adds three checks, all warnings only: `cgroup-root`
(`R` resolves), `profile-root` (the active profile has a `cgroup_paths`
entry at or above `R` with `include_descendants = true`, or observes the
host) and `allowed-prefixes` (every `allowed_cgroup_prefixes` entry lies
within `R`).

**Out of scope:** harw does not pass `allowed_cgroup_prefixes` to the
Warden's `ProofPolicy`. That wiring belongs to the v2 proof path
(PL-96 W01); the Warden still verifies v1 proofs. Starting services stays
an explicit operator action: installing harw starts nothing.

### Exports read by harw

The sentinel writes two files for harw to read. `harw-security-hub` can
also read `findings.jsonl` (its `[findings] path`), but only after its
service has been granted the reader group — on a stock install it cannot
(see [Letting `harw-security-hub` read the findings](#letting-harw-security-hub-read-the-findings)).
Both are optional sentinel flags; the shipped unit enables both:

| File | Flag | Written | Content |
|---|---|---|---|
| `/var/lib/harw-dod/export/findings.jsonl` | `--findings-export <abs path>` | appended per **reported** finding (repeats inside the dedup cooldown are not written); rotated at 16 MiB (`--findings-export-keep`) | one JSON object per line: `finding_id` (UUIDv4), `host`, `rule_id`, `severity`, `summary` (escaped, ≤ 512 bytes), `observed_at` (time of the triggering observation), `schema_version: 3`, an optional `scope` (cgroup path) plus `scope_obfuscated`, and the v3 fields `instance` (UUIDv4 per sentinel start), `seq` (from 1; a gap means a lost line), `kind`, `hardness`, `dedup_key`, `occurrences`, `first_seen`, `cgroup_kid?`, `record_digest?` (BLAKE3 of the spooled record), `evidence_card?` (≤ 4 KiB: event counts, agreeing `uid`/`destination`/`path`/`process{pid,comm}`, all escaped), and `origin?` (what all triggering observations share: `sensor`, `listener{protocol,address,port,socket_uid,owner}` for a new listener, `process{pid,name}`, and `several_sources: true` when they differ in a fact, which is then left out; dropped when the line would exceed 16 KiB; not covered by `record_digest`) |
| `/var/lib/harw-dod/export/health.json` | `--health-export <abs path>` (default: `health.json` next to the findings export) | replaced atomically (temporary file + rename) every poll cycle | `schema_version: 1`, `written_at`, `config_digest`, `profile` (both `null` on built-in defaults), `sensors[]` (`id`, `health` = `bound`/`retrying`/`degraded`/`not_present`, `degrade_reason?`, `last_ok_at?`, `readings_total`, `errors_total`), `ipc` (`probes_connected`, `events_total`, `dropped_total`, `peers_rejected_total`, `events_last_cycle`, `dropped_last_cycle`, `events_last_60s`, `dropped_last_60s`), `ring` (ring entries evicted before the rules saw them: `overflow_{samples,events}_{total,last_cycle,last_60s}`), `windows` (`last_cycle_ms`, `last_60s_ms`), `spool` (`null` without a spool; else `state` = `ok`/`degraded`, `degrade_reason`, cumulative and last-60-s counters), `landlock` (`outcome` = `fully_enforced`/`partially_enforced`/`not_enforced`/`failed`, `requested_abi`, `effective_abi` — the kernel's level, `null` without Landlock), `listener_history` (`state` = `ok`/`degraded`, `degrade_reason?`, `keys`, `primed`) |

Versions 2 and 3 of the findings line are additive: a line without
`schema_version` is version 1, and every reader ignores unknown fields, so
old and new lines parse alike (roll out readers before the sentinel). The
`health.json` additions keep `schema_version: 1`. Neither file contains raw
events, configuration contents or secrets; the evidence card carries only
escaped, bounded summaries.

`not_present` means that this machine has no such hardware, for example no
temperature sensor in a virtual machine. Only the thermal and GPU sensors can
report it, and only after the sentinel listed the parent directory completely
and found no matching device. It counts neither as an error nor as degraded,
raises no finding, and is checked again every hour. `degrade_reason` is
`virtual_machine` when DMI or the CPU flags prove one. A missing or unreadable
directory, or a source that disappears while the sentinel runs, stays
`degraded`.

**Spool and dedup state** (not exports, owner-only, PL-100 WP0.4/WP0.12).
With `--findings-export` the sentinel freezes one `FindingRecord` per
reported finding (triggering events plus up to 32 ring events as context,
≤ 64 KiB) into `<--home>/spool` (`/var/lib/harw-dod/spool`, `0700`,
written by a bounded writer thread). The spool keeps 14 days and at most
1 GiB, including records nobody consumed. `<--home>/finding-throttle.json`
(`0600`) persists the dedup cooldown per `dedup_key` across restarts.
`<--home>/listener-history.json` (`0600`) persists the listeners the
`listener-new` rule already knows. The first cycle learns quietly when
both the history and its installation witness are absent. The Sentinel
syncs `<--home>/listener-history-installed` before persisting the baseline
and backfills it on the first cycle after an upgrade with valid history.
If established history is missing or either file is rejected, the Sentinel
evaluates listeners against an empty prepared history before learning. It
also records a `sensor-degraded` event and exports the reason under
`listener_history` in `health.json` for that process. Finding export and
spool counters describe delivery separately. Keep both files in the
protected Sentinel state directory.

**Startup checks of the sentinel (PL-100 owner review).**

- *Destinations.* Before any writer opens, the sentinel compares every
  file it writes by resolved identity (canonical directory plus file name):
  the findings export and its rotations `<name>.N`, the health document
  and its temporary sibling `.<name>.tmp`, the throttle state
  `<--home>/finding-throttle.json` with its `.finding-throttle.json.tmp`,
  the listener history `<--home>/listener-history.json` with its
  `.listener-history.json.tmp`, the installation witness and its temporary sibling, and the IPC socket (`--socket`, default
  `<--home>/sentinel.sock`), which is unlinked and re-bound at every start.
  `--socket` must be absolute; a socket in a directory that does not exist
  yet is not compared (binding there fails anyway). Independently, the bind
  only ever removes an existing *socket*: any other entry at the socket path
  (a state file, a directory) is left alone and the IPC receive path stays
  off for that run.
  If two of them alias each other (also through a symlinked directory), or
  a directory cannot be resolved, the sentinel refuses to start and exits
  with "refusing to start: export and state destinations are unsafe". Keep
  the exports out of `--home` itself; the shipped layout
  (`--home /var/lib/harw-dod`, exports in `/var/lib/harw-dod/export`)
  passes.
- *IPC after Landlock.* The sentinel binds `sentinel.sock` before its
  Landlock self-restriction but starts the accept and receive threads only
  afterwards, so every thread that parses probe messages runs inside the
  sandbox. A probe that connects in between waits in the socket backlog.
- *Undecodable probe messages.* A message from an admitted probe that is
  not a valid event or exceeds the receive buffer is discarded and counted.
  The sentinel logs the first occurrence, then a count at most once an hour,
  then the recovery (never the payload). Every poll cycle with such messages
  updates the meta-metric `sensor_parse_errors_total` (expected: `0`).

**Non-Linux builds.** The sentinel's IPC path and Landlock are Linux-only;
on other Unix targets the binary still compiles and runs without them
(no probe socket, Landlock reported as not enforced). Check that build
with

```sh
rustup target add x86_64-unknown-freebsd
cargo check -p harw-sentinel --target x86_64-unknown-freebsd
```

Build scripts of dependencies with C or assembly parts may need a C
compiler for the target (`CC_x86_64_unknown_freebsd`). Non-Unix targets
(Windows) are out of scope: workspace crates the sentinel depends on
(`harw-fsutil`, `harw-home`, the spool in `harw-dod-sentinel`) are
Unix-only.

### Logging and disk use

At the shipped level `--log info` the DoD services write to the journal:

- their start and configuration lines
- per rule and severity the first finding, then a count at most once an hour
- a repeated failure as its first occurrence, then a count at most once an
  hour, then the recovery. This covers the Sentinel, the Warden, the
  Escalator and the probes. Some conditions have no recovery line, for
  example refused peers of the Warden's socket
- the lines of each approved Warden action
- one statistics line per hour from the audit netlink probe (opt-in)

The lines name rules, reasons and counts, never the observed paths,
destinations or command lines. Every reported finding is in
`findings.jsonl`, and the Sentinel's counts are in the telemetry and in
`health.json`. The BPF probe's loss counts appear only in its log lines, where
each line gives the sum since the previous one. The audit netlink probe's
counts also appear only in its log lines, as totals since its start. A quiet
journal is not a sign of missing findings. Use `--log debug` only for a short
diagnosis: it writes several lines per poll cycle and event.

The larger files the services write themselves have these limits:

| File | Limit |
|---|---|
| telemetry | 10 MiB active plus 20 rotated files (`--telemetry-max-files`), about 210 MiB; never more than 256 MiB in total, whatever the flag |
| findings export | 16 MiB for the active file and each kept one: 32 MiB as shipped, at most 64 kept files (`--findings-export-keep`) |
| `health.json` | one file, replaced every poll cycle |
| dedup state | 4096 keys, at most 2 MiB |
| listener history | at most 1 MiB |
| `spool` | 14 days and 1 GiB, applied at most once a minute; at most 65,536 records of 64 KiB (4 GiB) if deletion fails |
| `escalator-spool` (opt-in) | the same limits as `spool`, in addition to it |
| DoD owner history (`history.v1` in `/var/lib/harw-dod-watch/owner/watch-v1`) | 512 entries and 4 MiB; the oldest entry leaves first. A damaged file is kept once as `history.v1.damaged`, at its own size |
| Warden action ledger | no size limit. It grows with each action; its hash chain is checked at every start, so never truncate or rotate it by hand |

**Journal limit per service.** Every service file under `deploy/systemd` sets
`LogRateLimitIntervalSec=600` and `LogRateLimitBurst=300`: journald drops what
a service writes beyond 300 lines in 10 minutes and notes how many lines it
dropped. To change the limit, run
`sudo systemctl edit harw-sentinel.service` and add:

```ini
[Service]
LogRateLimitIntervalSec=600
LogRateLimitBurst=1000
```

This limit bounds the journal. Do not rely on it for `/var/log/syslog`: a
syslog daemon may receive the messages before the limit applies, so that
file needs its own limit.

**Limit the system log.** For the journal, create
`/etc/systemd/journald.conf.d/size.conf` and restart `systemd-journald`:

```ini
[Journal]
SystemMaxUse=1G
```

For rsyslog, replace the stock line that writes `/var/log/syslog` with an
output channel that rotates by size (943718400 bytes are 900 MiB):

```text
$outchannel syslog_cap,/var/log/syslog,943718400,/usr/local/sbin/rotate-syslog
*.*;auth,authpriv.none :omfile:$syslog_cap
```

`/usr/local/sbin/rotate-syslog` must be executable for the rsyslog account,
which also needs write access to `/var/log`:

```sh
#!/bin/sh
mv -f /var/log/syslog /var/log/syslog.1
```

The active file and one archive then stay below 2 GB together. Remove
`/var/log/syslog` from the logrotate configuration, so that only one of the
two rotates it. logrotate alone is not enough: it checks the size only when
it runs, and a flood can fill the disk in between.

### Sentinel flags added by PL-100 Phase 0

| Flag | Default | Meaning |
|---|---|---|
| `--finding-cooldown-secs <n>` | `[sentinel] finding_cooldown_secs`, else `600` (0 … 604800) | a repeat of the same `dedup_key` (rule, uid, cgroup, coarse subject such as /24 or /64 plus port) inside this window only raises `occurrences`; stronger hardness, higher severity or a clock jump back report it again |
| `--probe-peer-user <name\|uid>` | `[sentinel] probe_peer_users`, else `harw-probe-bpf`, `harw-probe-fs` | accounts whose processes may submit events over the IPC socket (`SO_PEERCRED`; repeatable, replaces the configured list and the default). uid 0 is always allowed; other peers are closed unread and counted in `ipc.peers_rejected_total` |
| `--workspace-root <abs dir>` | none | the workspace drift sensor and its Landlock read root run only with an explicit absolute directory; `/` and relative roots are refused |
| `--container-sensor <auto\|on\|off>` | `[sentinel] container_sensor`, else `auto` | container sensor (PL-100 WP1.8): `auto` and `on` run one sensor per known layout (`libpod-*.scope` below `/sys/fs/cgroup/machine.slice`, `docker-*.scope` below `system.slice`), even when no runtime is detected at start (rootful Podman is daemonless, and the sentinel starts before the first container); `off` runs none. With `auto` on a cgroup v2 root, a cgroup directory that does not exist yet (systemd creates `machine.slice` only with the first container) is an empty reading, never a degraded sensor; without a cgroup v2 root the container sensors report themselves degraded at the first poll. With `on`, a layout whose runtime was detected neither by its socket (`/run/podman/podman.sock`, `/run/docker.sock`) nor by a running scope at start and that has no cgroup directory reports the sensor as degraded. Docker with the `cgroupfs` driver (`/sys/fs/cgroup/docker/<id>`, no `.scope` names) is not supported: with `auto` and `on` the sentinel checks for it each poll and reports `sensor-degraded` on entry into an impaired episode (sensor `container-docker-cgroupfs`). Health distinguishes a detected layout from a failed check. Every container scope is reported only as `container_unowned_<id>` (the sentinel has no list of containers harw started) |
| `--advisory-db <abs dir>` and `--advisory-lockfile <abs file>` (repeatable, at most 64) | none | offline RustSec advisory sensor (`harw-dod-advisory`, PL-100 WP1.8, O11 source "Advisory"): runs only with both flags. It checks every crates.io package of the given `Cargo.lock` files against a local `rustsec/advisory-db` checkout and reports vulnerable or informational versions as `structure-drift` findings. Each lockfile becomes its own read-only Landlock file rule (never its project directory), the database a read-only directory rule. A separate offline-sensor updater maintains the checkout and its update witness. Missing, invalid and stale update evidence report `sensor-degraded` |
| `--print-sandbox` | off | prints the effective Landlock read/read-write roots, refused roots with their reason, the state files below `--home` (`state-file`), where the probe accounts come from (`ipc-peer-source`: `command-line`, `dod-config` or `built-in`), the admitted IPC peer uids and the container switch with its source, layouts and their availability rule (`container-sensor`, `container-layout` … `on-demand`/`required`) and unsupported layouts (`container-unsupported`), then exits (run it with the same flags as the unit) |

**Sentinel settings in `config.toml` (PL-100).** The optional table
`[sentinel]` of `/etc/harw-dod/config.toml` sets the two values above
without editing the unit; a command-line flag always wins, and without flag
and key the built-in default applies:

```toml
[sentinel]
probe_peer_users = ["harw-probe-bpf", "harw-probe-fs"]   # at most 32; [] admits uid 0 only
finding_cooldown_secs = 600                              # 0 ... 604800
container_sensor = "auto"                                # "auto", "on" or "off"
```

The table is additive (`schema_version` stays `1`), but readers built before
it refuse a file that contains it — update every DoD component (sentinel,
probes, harw) before adding the table. The shipped files show it commented
out.

**Optional kernel Audit authentication coverage.** When using the separately
packaged `harw-probe-netlink` service, include its dedicated account by name in
the effective `probe_peer_users` list alongside any other enabled probes.
Sentinel uses its existing Unix socket and kernel-verified peer UID. The
`audit-auth-ipc` row in `health.json` reports `bound` after a fresh authentication
observation, `stale` without any such observation in the past hour,
`unsupported` if the dedicated account or the IPC listener is unavailable,
and `probe_degraded` after a probe fault until a newer observation arrives.
The last three are `degrade_reason` values. Quiet hosts can show `stale`.
The row reports evidence observed from the probe. It does not attest that
every kernel Audit record was delivered.

**Sysfs alias roots (PL-100 WP1.10).** The entries of `/sys/class/thermal`,
`/sys/block` and `/sys/class/drm` are symlinks into `/sys/devices`. The
thermal, blockio and GPU sensors therefore read them through alias roots
(one symlink level per class entry into `/sys/devices`), and the sentinel's
Landlock ruleset grants `/sys/devices` read-only; `--print-sandbox` lists it
as `landlock\tread\t"/sys/devices"`. Fixture roots outside `/sys` stay plain
roots. `/proc` remains a read root.

#### Filesystem coverage

The released filesystem probe uses the compatibility command and a skipped,
unprivileged unit. `coverage.filesystem` is `unsupported` in Sentinel health.
Existing `[probe_fs]` configuration remains parseable. The host installer
(`sudo make -C harw-dod install-existing`) stops a running legacy probe and
verifies that its unit is inactive before replacing the package files.
When upgrading through another installer, stop `harw-probe-fs.service` and
verify it is inactive before replacing the files. The compatibility unit
follows target stops and its start condition handles old `target.wants` links.

Re-enabling collection requires a descriptor-free source with metadata-only
scope and Linux VM evidence. The kernel fixture must demonstrate that a
write to an operator-selected root-owned `0600` file produces a bounded event
and the probe cannot obtain a readable event descriptor or read its content.

#### Advisory database coverage

The opt-in Sentinel reads the checkout and scans the specified lockfiles.
A separate account should refresh an administrator-controlled database
directory outside the Sentinel's writable state, then atomically replace
`.harw-advisory-updated-at` there with a UTC RFC3339 timestamp followed by a
newline. Write the witness to a temporary regular file in the same directory
and replace it only after the installed snapshot refresh succeeds. A fetch
without an installed snapshot update leaves the witness untouched.

Sentinel health distinguishes `disabled`, `missing`, `degraded`, `stale`
(at 14 days), and `fresh`. This is update evidence from the separate updater,
independent of sensor poll success and finding delivery. Path errors and
future or malformed witnesses never imply freshness. Older readers ignore
the optional schema-v1 `coverage` object.

**Rule configuration of the host (PL-100 WP1.6).** Before its Landlock
self-restriction the sentinel builds the configuration of the path and
listener rules: the canonical `--workspace-root` (starts below it are an
`exec-writable-path` anomaly), every distinct home directory from
`/etc/passwd` that is not already a fixed location (`/home/<name>`, `/root`,
`/var/home/<name>`, `/var/roothome`) or a system directory (`/`, `/usr/…`,
`/bin`, … are skipped; at most 256), and the ephemeral port range from
`/proc/sys/net/ipv4/ip_local_port_range` (default `32768 60999`). Home
directories are never canonicalised (that would walk every path component
and could trigger an automount or hang on a stale NFS server before the
first poll); only a symlink directly below `/` (for example
`/home -> var/home`) is read with `readlink` and the home is added in that
resolved spelling as well. The journal shows only counts (`rule
configuration resolved`), never a home path. On `warn`, a finding carries only its rule id, severity and
`occurrences`; summaries (which may contain escaped paths with account
names), ids, the dedup key and the scope are on `debug` only.

The egress rule uses the active profile's `egress_allow_cidrs` as its
allowed network scope; with an empty list every egress flow is a High
finding (a loopback destination is Low). `harw dod doctor` therefore
reports `egress-allowlist` as missing while `[dod.watch] mode = "triage"`
is in effect and the list is empty.

**Permissions.** `deploy/tmpfiles.d/harw.conf` creates the export directory
as `2750 harw-sentinel:harw-dod-readers` (setgid, so the files inherit the
group) and the state directory as `0710 harw-sentinel:harw-dod-readers`
(members may traverse to `export/`, not list the state directory). The
files themselves are `0640`. The group `harw-dod-readers` is **empty by
default**; to let a user's harw read the posture:

```sh
sudo usermod -aG harw-dod-readers <user>   # takes effect at the user's next login
```

(`harw dod` has no `--grant-read` option; group membership stays a manual
step.)

#### Letting `harw-security-hub` read the findings

`harw-security-hub.service` runs as `harw-security-hub:harw-security` and
is **not** a member of `harw-dod-readers`; the shipped unit grants no
supplementary group, so the group stays memberless by default. Until you
grant it, the hub cannot even traverse `/var/lib/harw-dod`: reading its
export fails with `EACCES`, and `GET /v1/posture` reports its DoD part as
`"status": "unavailable"` with no findings.

The hub has no built-in findings source: `[findings]` is off unless
`/etc/harw-security-hub/config.toml` names it, `path` is required, and
validation refuses `[findings]` without `[server] host`, the correlation key
that must equal the `host` field the sentinel writes (its `--findings-host`,
or the kernel hostname from `/proc/sys/kernel/hostname` when that flag is
not set). Add both before the drop-in, then check the file:

```toml
# /etc/harw-security-hub/config.toml (excerpt)
[server]
host = "host-a"   # same value as the sentinel's `host` field

[findings]
path = "/var/lib/harw-dod/export/findings.jsonl"
```

```sh
sudo harw-security-hub --config /etc/harw-security-hub/config.toml --check
```

To grant read access to the hub service only (not to the hub account at
large), add a drop-in and restart the hub:

```sh
sudo mkdir -p /etc/systemd/system/harw-security-hub.service.d
printf '[Service]\nSupplementaryGroups=harw-dod-readers\n' \
  | sudo tee /etc/systemd/system/harw-security-hub.service.d/dod-readers.conf
sudo systemctl daemon-reload
sudo systemctl restart harw-security-hub.service
```

The group must exist (it is created by `systemd-sysusers` from
`deploy/sysusers.d/harw.conf` during the DoD install); with the drop-in in
place and the group missing, the hub service fails to start. Remove the
drop-in before deleting the group (see [Uninstalling](#uninstalling)).

**Where harw looks.** The shared resolver (`harw-dod-client`, PL-97 D2)
picks the export directory in this order: `[dod] export_dir`, then
`/var/lib/harw-dod/export` if it is a directory this process can list,
then `<HARW home>/dod/export` only when the system path is absent (missing,
a symlink or not a directory). A
system export directory that exists but cannot be listed is reported as
unreadable (with the hint to join `harw-dod-readers`), never replaced by
the home fallback. Only the system export counts as verified; findings from
`export_dir` or the home fallback are labelled `UNVERIFIED`. The CLI, the
`/dod` command, the `dod.*` model tools, the TUI and the opt-in
`[memory] security_signals` context source all use this resolver.

## Installation

DoD is built and installed from `harw-dod/`, or via the root `Makefile`'s
delegation targets (`make dod-build`, `make dod-install`, `make
dod-enable`, `make dod-uninstall` — thin wrappers around `make -C harw-dod
<target>`; run `make -C harw-dod help` or `harw-dod/README.md` for the complete
target list).

1. **Prerequisites.** `make -C harw-dod doctor` gives a read-only report of what
   is present. Building the eBPF artifacts needs `clang`, `bpftool`, and
   `llvm-objdump` at versions pinned in `harw-dod/bpf/toolchain.lock.toml`
   (checked fail-closed by `harw-dod/bpf/scripts/verify-toolchain.sh`), plus a
   kernel exposing BTF (`/sys/kernel/btf/vmlinux`). `make -C harw-dod
   ensure-bpf-toolchain` locates these tools (searching `PATH`, then
   `/usr/sbin`, `/sbin`) and, only when one is genuinely missing and
   `apt-get`/root privileges are available, installs it — this is the
   first step of both `build` and `install`.

2. **Build.**
   ```sh
   make dod-build         # from the repo root, or: make -C harw-dod build
   ```
   Builds the release host binaries (`harw-sentinel`, `harw-probe-bpf`,
   `harw-probe-fs`, `harw-probe-netlink`, `harw-warden`,
   `harw-escalator`, and the `harw-dod-approve` helper) and the pinned eBPF artifacts
   (`bpf/exec.bpf.o`, `bpf/exit.bpf.o`, `bpf/tcp_v4_connect.bpf.o`,
   `bpf/tcp_v6_connect.bpf.o`, `bpf/manifest.json` — build outputs, never
   checked in). Must run unprivileged; it refuses to run as root.

3. **Install.**
   ```sh
   make dod-install   # unprivileged, from the repo root, or: make -C harw-dod install
   ```
   Run it as the unprivileged operator, not with `sudo`: `install` depends
   on `build`, which refuses to run as root, and escalates by itself
   (`sudo -E`, one prompt) for the file install and the enable step.
   Rebuilds (to avoid installing stale artifacts), then installs files and
   creates the system accounts (`systemd-sysusers`), runtime
   directories (`systemd-tmpfiles`), and systemd units — all taken from
   the repository's `deploy/` tree (see
   [below](#systemd-units-and-the-deploy-tree)) — and reloads the
   systemd daemon. Unit files of the old layout (`harw-dod-sentinel.service`,
   `harw-dod-bpf.service`, `harw-dod-warden.*`, `harw-dod.conf`) are
   removed. As its last step `install` runs the enable action of step 5
   (`scripts/service.sh enable`), which validates the config first: without
   a chosen `active_profile` it refuses, so on a fresh host nothing is
   started and `install` reports that failure after the files are in
   place. `sudo make -C harw-dod install-existing` installs already built
   artifacts without the enable step. `DESTDIR=/path/to/stage make -C harw-dod
   stage` builds and installs the artifacts into a staging root with no host
   service operations.

4. **Configure.** Copy the shipped example and choose exactly one profile:
   ```sh
   sudo cp /etc/harw-dod/config.toml.example /etc/harw-dod/config.toml
   sudo editor /etc/harw-dod/config.toml
   ```
   Add exactly one `active_profile = "…"` under `[profiles.<name>]`.
   `scope = "host"` (observe the whole machine) is never selected
   implicitly — you must write it explicitly if that's what you want.
   Shipped example profiles (`harw-dod/packaging/config.example.toml`):
   - `selected-services` — `scope = "cgroups"` over named systemd service
     cgroups.
   - `user-workloads` — `scope = "cgroups"` over `/user.slice`.
   - `host` — `scope = "host"`, the entire machine.
   All three default to `sensors = ["exec", "tcp-connect"]` and an empty
   egress allowlist. `make -C harw-dod install` preserves an existing
   `/etc/harw-dod/config.toml`; only `config.toml.example` is
   installed/replaced.

5. **Enable.**
   ```sh
   sudo harw dod enable    # or: make dod-enable / make -C harw-dod enable (as root)
   ```
   Runs the explicit configuration/profile validation first and refuses to
   enable without a chosen `active_profile` (`harw dod enable` exits `3`). This starts and enables
   `harw-sentinel.service` and `harw-probe-bpf.service` under
   `harw-dod.target`. Warden activation remains a separate operator action.

### The Warden — shipped but disabled

`harw-warden.service` and its `SOCK_SEQPACKET` activation socket are
installed by `make dod-install` but have **no `[Install]` section**, no
dependency from `harw-dod.target`, and an additional
`ConditionPathExists=/etc/harw-dod/warden.enable` gate. Normal install,
enable, restart, and observation-target operations never start or enable
either unit. To opt into enforcement explicitly:

```sh
sudo harw dod warden enable   # or: sudo make -C harw-dod enable-warden
```

This creates `/etc/harw-dod/warden.enable`, reloads systemd, starts the
static socket and checks whether it is active. The marker alone does not
start it at boot. If the start fails, check `harw dod warden status` and
the system journal. The marker can still be present.

Activation means the endpoint is armed. It cannot prove the Warden loaded
a given policy, applied a hold or released a target. Consult the exact
receipt and current independent observations. A stopped service may leave
an earlier effect in place. The observation target does not start the
independent Escalator.

### Opt-in Escalator setup and exercise

Use a disposable systemd Linux VM for the first exercise. It needs cgroup
v2, Linux support for socket-bound peer pidfds (`SO_PEERPIDFD`), the
installed DoD package, and Polkit with an authentication agent available
to the separate approver login. Use a disposable fixture cgroup outside
Harw's own cgroups. Keep the fixture, the administrator login, the
Escalator, and the Warden out of one another's cgroups.

1. Copy the packaged `/etc/harw-dod/escalator.toml.example` to
   `/etc/harw-dod/escalator.toml` as root. Keep the file root-owned,
   readable by `harw-dod-config`, and writable only by root. Fill in the
   actual distinct nonzero UIDs for the Escalator, Sentinel, gateway,
   approver and Warden. Set `spool_gid` to the numeric GID of
   `harw-findings`, and set `cgroup` to the exact path relative to
   `/sys/fs/cgroup`, without a leading slash. For the fixture below that
   path is normally `harwfixture.slice/harw-dod-fixture.service`.
   Confirm it against the cgroup path returned by systemd. Enroll only
   the dedicated approver in `harw-dod-approvers` and start a fresh
   login so the group applies. Leave `allow_early_thaw`,
   `allow_network_isolation`, `allow_isolation_lift` and
   `allow_process_tree_kill` at their default `false` for the first run.

2. Set the Warden's `schema = 1` and `escalator_user = "harw-escalator"`
   in its root-owned policy. Use only the fixture cgroup path as
   `allowed_cgroup_prefixes` for this VM and
   `allowed_actions = ["freeze-cgroup", "thaw-cgroup"]`. The Warden's
   key directory must be `/etc/harw-dod/warden-keys` for this unit.
   Provision the root-only key named `escalator.key` there once:

   ```sh
   sudo install -d -o root -g root -m 0700 /etc/harw-dod/warden-keys
   sudo /usr/local/libexec/harw-dod/harw-warden keygen --key-id escalator
   ```

   Use the existing key if one is already provisioned. The unit passes
   this file to the Escalator via systemd's credential store. Keep the
   key material out of user homes and Harw configuration.

3. In the Sentinel profile, select the fixture cgroup and turn on the
   `exec` sensor. Add a Sentinel systemd drop-in containing the actual
   numeric GID from step 1:

   ```ini
   [Service]
   Environment=HARW_DOD_ESCALATOR_SPOOL_GID=<numeric-harw-findings-gid>
   ```

   The package provisions `/var/lib/harw-dod/escalator-spool` as mode
   `02750` and Sentinel-owned with group `harw-findings`. Keep the
   Sentinel state directory at the standard `/var/lib/harw-dod`.
   Its separate private spool remains mode `0700`.

4. **Create the scope before starting the probes.** On a clean disposable
   guest, choose a dedicated unprivileged test user with no access to the
   approval sockets or protected data. The example uses `pr180work`.
   Use an executable guest `/tmp`. The transient unit waits inside its
   final cgroup until the observer creates a one-way marker. Keep a second
   independent comparison workload outside that cgroup for a full exercise.

   ```sh
   fixture_dir=$(sudo mktemp -d /tmp/harw-dod-fixture.XXXXXX)
   sudo install -m 0755 /usr/bin/sleep "$fixture_dir/hold"
   sudo chmod 0755 "$fixture_dir"
   sudo systemd-run --unit=harw-dod-fixture --slice=harwfixture.slice \
     --property=User=pr180work --property=NoNewPrivileges=yes \
     --property=RuntimeMaxSec=600 --expand-environment=no \
     /bin/sh -eu -c 'while [ ! -e "$1/go" ]; do /usr/bin/sleep 1; done
     exec "$1/hold" 300' fixture "$fixture_dir"
   systemctl show -p ControlGroup --value harw-dod-fixture.service
   ```

   Compare the exact systemd cgroup and its inode to the configured scope.
   A mismatch means stop this exercise without arming either socket.

5. Start the scoped observation services and check Sentinel and probe health
   before enabling the independent endpoints.

   ```sh
   sudo systemctl daemon-reload
   sudo systemctl start harw-dod.target
   sudo systemctl is-active harw-sentinel.service harw-probe-bpf.service
   sudo cat /var/lib/harw-dod/export/health.json
   ```

   Continue only after verifying the selected scope and live exec telemetry.
   The two sockets have no install target. Start each explicitly and check
   the actual activation state. The final marker triggers a benign re-exec
   in the same cgroup for the `exec-writable-path` rule.

   ```sh
   sudo install -o root -g root -m 0644 /dev/null /etc/harw-dod/warden.enable
   sudo systemctl start harw-warden.socket
   sudo install -o root -g root -m 0644 /dev/null /etc/harw-dod/escalator.enable
   sudo systemctl start harw-escalator.socket
   sudo systemctl is-active harw-warden.socket harw-escalator.socket
   sudo install -o root -g root -m 0644 /dev/null "$fixture_dir/go"
   sudo ls -1 /var/lib/harw-dod/escalator-spool | tail -n 3
   sudo tail -n 5 /var/lib/harw-dod/export/findings.jsonl
   ```

   A sleeping process checks journal and freezer integration only. Use a
   synthetic heartbeat target and a separate control for independent
   progress measurements in [AC-18](../planning/pr180-persistent-uia/vm-walkthrough.md).

   Find the fixture's fresh finding (`rule_id` `exec-writable-path`) in the
   export lines. A spool file name without `.json` is the spool ID,
   `<20-digit sequence>-<digest>`. Its digest must equal the `record_digest`
   of that export line, both written as 64 lowercase hexadecimal characters.
   If no record matches, check the selected profile, the exec probe and the
   dedicated spool before proceeding. Use the existing spool ID.

6. From the separate approver login, start a review for that spool ID
   once and cancel at the confirmation prompt. Verify the fixture remains
   unfrozen. Start the review again and approve only after verifying the
   target and digest in both prompts:

   ```sh
   /usr/local/libexec/harw-dod/harw-dod-approve '<spool-id>'
   ```

   From the other terminal, observe the fixture with
   `grep '^frozen ' /sys/fs/cgroup/harwfixture.slice/harw-dod-fixture.service/cgroup.events`.
   An applied Freeze should report `frozen 1` during the hold and return
   to `frozen 0` after Warden releases it. Check the Escalator and Warden
   journals and the bounded defense audit. For a separate early-Thaw
   exercise, enable `allow_early_thaw` in the Escalator policy before a
   fresh Freeze. While its hold is active, run
   `harw-dod-approve <spool-id> --thaw` from the same approver login
   using the original Freeze ID and complete the new authorization.

### Withdrawing approval and stopping Warden

Remove the Escalator marker first. Then stop its socket and service.

```sh
sudo rm -f /etc/harw-dod/escalator.enable
sudo systemctl stop harw-escalator.socket harw-escalator.service
```

This withdraws new and pending approvals. An already dispatched request
can still have taken effect. Keep Warden available until every hold has
settled and each affected workload is independently confirmed unfrozen.
Check network state and other controls separately. Never use job resume
or a direct freezer write to clear a Warden hold.

`sudo harw dod warden disable` stops both static units and removes the
opt-in file only after the stop succeeds. `sudo harw dod disable` stops
observation and any installed independent units while preserving the
Warden marker. Both paths check for the approval marker and socket first.
They take an exclusive, nonblocking lock on the private Warden state
directory and hold it through the service stop. A running request or
reconciliation, outstanding hold, replacement, containment record,
protective marker or unreadable state prevents withdrawal. A package
without Warden state, opt-in or sockets can still stop observation.

On installations with the private state directory, `harw dod warden enable`
and `make -C harw-dod enable-warden` hold a shared lock while arming and
checking the socket. Concurrent withdrawal prevents activation until the
maintenance operation ends. Existing holds do not prevent normal Warden
activation for independent recovery. Activation leaves every hold in place.
If the stop succeeds but guard removal fails, verify the flag and socket
again before treating activation as withdrawn.

Use a matching Warden and maintenance client. Earlier binaries cannot
participate in the new lock. Confirm earlier versions are inactive and
all prior effects settled before upgrading. The package maintenance scripts
also require `/usr/bin/python3` for the bounded state check. Direct systemd
commands bypass these checks. A refusal never releases a target. Keep the
original ledger for independent review and wait for normal timer recovery.

After the VM exercise, stop only the synthetic fixtures. Remove the
temporary copy and the test Sentinel drop-in after the relevant IDs,
effects and recovery have been recorded. Restore the disposable snapshot.

## Security view in the phone app

This section is described from the source. It has not yet been tested on a
phone or a virtual machine.

The view has six tabs: Overview, Sensors, Findings, Incidents, Decisions and
Inbox. A swipe moves one tab. Swiping back from Overview goes to Cloud, and
nothing follows Inbox.

### States and what to do

| State | Colour | What to do |
|---|---|---|
| New reports are not being checked (stopped) | red | Run `harw dod doctor` on the server, then restart Harw there. For the reason `state_not_durable`, check the free storage space first. |
| Waiting for the next check | neutral up to 5 minutes or with no start time, amber over 5 minutes, red over 1 hour; amber if the server clock was set back | If it stays, run `harw dod doctor`. |
| Sensor report is old | amber, red after 1 hour | If it stays, run `harw dod doctor`. |
| Source, age of the sensor data or state of the check not confirmed | amber | If it stays, run `harw dod doctor`. |
| Older reports not fully checked (open gap) | amber | Nothing to do now. Look again later. |
| Closed gap | neutral | Nothing. It is a sentence about the past. |
| Old server that gives no reasons | amber | Update Harw on the server. |
| Not set up | neutral | Run `harw dod config suggest`, then `sudo harw dod enable`. |
| No automatic check | neutral | The app shows no advice. |
| Working | green | Nothing. |

**Hide on this phone** hides the warning box only. A status line with **Show
details** stays. The warning returns for another cause, for a more serious
level, or for a new start time more than one hour after it was hidden. Hiding
changes nothing on the server. A red state can raise a phone notification
under the existing notification categories.

### History of reports

The server keeps the file `history.v1` in the dispatcher's state directory
(for the Owner profile `/var/lib/harw-dod-watch/owner/watch-v1`). An entry is
a dispatcher group, else a repeated activity, else a single report. For the
limits and what is removed first, see
[Logging and disk use](#logging-and-disk-use). The entry whose newest report
is the oldest leaves first.

- The app shows up to 32 entries per page; **Show older** continues.
- The history follows the export itself, also while the dispatcher is stopped.
  At the start, and again after a gap, it is filled from the retained export
  (at most 32 MiB or 16384 lines).
- An entry from the dispatcher journal whose report is gone shows **Details no
  longer stored**.
- Unreadable lines are counted. A list that is still being filled or could not
  be saved is marked as possibly incomplete.
- A damaged file is moved once to `history.v1.damaged`. If that name is taken,
  both files are left as they are and the new history is not saved.
- Without a history from the server, the app lists only what the dispatch log
  still holds.

### Origin of a report

The app can show computer, sensor, user, program, service, container, port,
connection type, local address, contacted address (outgoing only) and file.
Each fact is one of these:

- observed;
- derived (service and container come from the cgroup path);
- not known, with a reason: no permission, process ended, not recorded,
  several sources, withheld or unverified source.

An unverified export gives only the reason "unverified source". Older lines
count as not recorded. No sensor reports the remote address of an incoming
connection.

The program that uses another user's port is usually not visible:
`harw-sentinel` runs as its own user without capabilities and cannot read
another user's `/proc/<pid>/fd`. For a new port, the user shown is the owner
of the port. That does not prove which program opened it.

Names, addresses and file paths go over the session to devices that have the
DoD read right. The cgroup path itself does not. For the export field
`origin`, see [Exports read by harw](#exports-read-by-harw).

### Sensors, rollback and versions

- A virtual machine may lack thermal and GPU sensors. Only these two can be
  `not_present` (see [Exports read by harw](#exports-read-by-harw)). The app
  lists them under **Not available on this device**, not as a fault.
- After returning to an older sentinel, ports it already knew under entries
  that the newer one had replaced are reported once again. Upgrading does not
  report known ports again.
- New app, old server: the app requests no origin and no history, uses what it
  has and says what is missing.
- Old app or terminal client, new server: it keeps working and ignores the
  added answer fields.
- New gateway, old owner service: a read is repeated once without the new
  fields. Answers are never repeated.

### Acceptance of the security view

A point is changed only after someone has checked it on the phone and on a
virtual machine.

| # | Point | Status |
|---|---|---|
| 1 | Each tab shows its own content on the first screen, in four languages and with large font. | not yet tested |
| 2 | A stopped dispatcher says since when, why and what to do, also when it cannot save its own state. After hiding, the status line stays and the warning returns on a change. | not yet tested |
| 3 | On a virtual machine without a thermal sensor nothing is red because of it, and Sensors lists it as not available. | not yet tested |
| 4 | A new open port shows user, address, port and program, or why the program is not known. | not yet tested |
| 5 | On a server that only notifies, every stored event is reachable, down to the oldest. | not yet tested |
| 6 | Swiping follows the described order, also in the header, with TalkBack and over horizontal lists. | not yet tested |
| 7 | An old server with a new app, and the reverse, show useful pages. | not yet tested |
| 8 | No name, address or path appears in the text log or in a notification. | not yet tested |

## Current status and limitations

- **Observation is the default.** The Escalator and Warden require
  separate Linux provisioning. Watch and triage settings affect the
  local advisory path. The TUI preference grants no enforcement authority.
- **Network and process requests are off and not yet accepted.** They exist
  in source behind the opt-ins described in
  [Isolating, releasing or stopping a target](#isolating-releasing-or-stopping-a-target).
  No shipped rule reports the required `critical` severity. An independent
  security review and an installed exercise are still open.
- **Binary integration boundary.** Both observation units pass the
  configuration explicitly: `harw-sentinel --config
  /etc/harw-dod/config.toml --home /var/lib/harw-dod --socket
  /run/harw/sentinel.sock --findings-export …/export/findings.jsonl
  --health-export …/export/health.json` and `harw-probe-bpf --config …`.
  With an explicit `--config`, a missing, untrusted (wrong owner,
  group/world writable, symlink) or invalid configuration makes the
  sentinel refuse to start; only when started **without** `--config` (by
  hand) does it fall back to built-in defaults if
  `/etc/harw-dod/config.toml` does not exist, with a warning. The planned
  separate `--state-dir --telemetry-dir --runtime-dir` flags do not exist;
  `--home` is the state directory. Verify current behavior against
  `harw-dod/crates/harw-sentinel/src/{cli,main}.rs` and
  `harw-dod/crates/harw-probe-bpf/src/main.rs` before relying on a specific CLI
  surface.
- **eBPF artifacts are never checked into the repository**; they must be
  built locally (or by your packaging pipeline) with the pinned toolchain
  before `install` will proceed — `install` refuses to run until they
  exist.
- **`stage-test`** (`make -C harw-dod stage-test`) checks the packaging
  contract statically, without building or installing anything — useful
  for CI that can't run eBPF builds.

## systemd units and the deploy tree

`deploy/` at the repository root is the **single** source of every Harwness
system unit (Crypto Masterplan v2 §22, H10); there is no second copy under
`harw-dod/`:

| Path | Content |
|---|---|
| `deploy/systemd/harw-dod.target`, `harw-sentinel.service`, `harw-probe-bpf.service`, `harw-probe-fs.service`, `harw-warden.service`, `harw-warden.socket`, `harw-escalator.service`, `harw-escalator.socket` | DoD (installed by `make -C harw-dod install`) |
| `deploy/systemd/harw-infra.target`, `harw-control.{socket,service}`, `harw-auth-hub.{socket,service}`, `harw-netsec.{socket,service}`, `harw-security-hub.{socket,service}` | infrastructure daemons (not installed by the DoD package) |
| `deploy/polkit/org.harw.dod.policy` | independent administrator authorization, one action each for Freeze, early Thaw, network isolation, its lift and ending processes |
| `deploy/sysusers.d/harw.conf` | all system accounts and groups |
| `deploy/tmpfiles.d/harw.conf` | `/run/harw`, `/run/harw/infra`, DoD state/log directories, the sentinel export directory |

The same files are compiled into `harw` byte-identically (`harw-install`
parity tests fail on any drift). To inspect exactly what is shipped, with
the default install paths substituted:

```sh
harw install --print-systemd                      # every unit
harw install --print-systemd harw-warden.socket   # one unit
```

`harw-dod/scripts/install.sh` substitutes the `@LIBEXECDIR@`, `@BPFDIR@`,
`@SYSCONFDIR@`, `@STATEDIR@` and `@LOGDIR@` placeholders from its own
variables and refuses to install a unit with an unresolved placeholder.
The independent operator socket is `/run/harw-escalator/approver.sock`.
Other runtime sockets live at fixed paths: `/run/harw/` for DoD,
`/run/harw/infra/{control,secure,network,security}.sock` for the
infrastructure daemons. Every infrastructure daemon is socket-activated
(`--systemd-socket`): `harw web` behind `harw-control.{socket,service}`,
`harw-auth-hub`, `harw-netsec` and `harw-security-hub`. Only systemd
creates sockets in `/run/harw/infra`, so the directory is `0755 root:root`;
access is set per socket unit (mode `0660` plus a client group such as
`harw-control-clients`).

## Uninstalling

```sh
sudo make dod-uninstall   # from the repo root, or: sudo make -C harw-dod uninstall
```

Before uninstalling, follow [the withdrawal procedure](#withdrawing-approval-and-stopping-warden).
The host installer checks Warden state before stopping units and removing
manifest-owned files. An active or uncertain state requires independent
review. A staging operation under `DESTDIR` never controls host services.

The installer preserves configuration, journals, runtime evidence and
service accounts. Retain the protected records for reconciliation and
follow the host's data-retention policy for any later cleanup. Check
separately for independently configured readers, gateway grants and
service drop-ins.

## Troubleshooting

- `make -C harw-dod doctor` — read-only report of what prerequisites are
  present/missing.
- `make -C harw-dod check-config` — validates `/etc/harw-dod/config.toml`
  (or `CONFIG=<path>`) and prints the selected profile without touching
  any service.
- `make -C harw-dod status` / `make -C harw-dod logs` — inspect the observation
  services (`CONFIG=<path>` to check a non-default config file first).
- `install refuses to run` — most commonly means the eBPF artifacts
  haven't been built yet (`make -C harw-dod build-bpf`) or a pinned toolchain
  tool is missing/wrong-version (`make -C harw-dod doctor`,
  `bpf/scripts/verify-toolchain.sh`).
- `enable refuses to run` — no `active_profile` selected in
  `/etc/harw-dod/config.toml`; see [Configure](#installation) above.
- `make -C harw-dod smoke` — an explicit, operator-triggered live smoke check
  (`SMOKE_CONFIRM=1`); it is never part of ordinary install/enable/tests.
