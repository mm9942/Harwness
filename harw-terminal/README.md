# Onion terminal service

The Linux terminal requires explicit composition. A gateway built with the `onion-terminal` feature selects a root-owned terminal broker configuration through `HARW_ONION_TERMINAL_CONFIG` and an enabled embedded Onion listener. The broker binds to the node ID proved by that listener. It accepts a session only through an authenticated Onion connection with a current separate terminal grant.

From a Linux source checkout, `make install HARW_FEATURES=onion-terminal` builds and installs the gateway and `harw-terminal-launcher` together. Select `onion-operator-command` for the gateway and `harw-operator-command-launcher`, or pass both feature names to install both launchers. `BINDIR` selects the destination. The launchers still require the account, delegated cgroup and explicit trusted configuration described below.

## Trusted startup configuration

The broker configuration is a JSON object with `node`, `state_dir`, `state_dir_identity`, `grant_file` and `profiles`. Each entry in `profiles` supplies `id`, `account` (the displayed OS account), `launcher_uid` and `socket`. Use a distinct non-root UID per profile, separate from the gateway's UID. The gateway state directory must already exist, be canonical, be owned by the gateway UID, and grant no group or other access. Both startup configurations require `state_dir_identity` with integer `device` and `inode` values from their own provisioned directory. Obtain them with `stat -c '{"device":%d,"inode":%i}' /absolute/state/directory`. When upgrading, quiesce the service, preserve the current state directories and journals, and pin the existing directories in the root-owned configuration. Inspect unresolved custody before switching to a new directory. A missing or mismatched identity refuses startup.

The optional `limits` object in the broker configuration sets the session limits. Every field is optional. A missing field, or a missing object, keeps the default. A value outside its bounds refuses startup with an error naming the field and the bounds. Unknown fields and values that are not non-negative integers also refuse startup. Clients cannot change limits and see the effective values in the Ready reply. Restart the gateway to apply a change, which ends its open terminals.

| Field | Default | Bounds | Meaning |
|---|---|---|---|
| `lifetime_secs` | 28800 | 60 to 28800 | Total age at which a session closes. The launcher enforces the same eight-hour ceiling. |
| `idle_secs` | 900 | 60 to 28800 | Time without input, resize or reattachment before an attached session closes. |
| `detached_grace_secs` | 3600 | 60 to 28800 | Time without output or CPU activity before a detached session closes. |
| `sessions_per_device` | 4 | 1 to 8 | Live sessions for one device. |
| `sessions_per_node` | 8 | 1 to 8 | Live sessions for the whole node. |
| `output_buffer_bytes` | 262144 | 16384 to 1048576 | Output retained in memory per session. |

```json
"limits": { "lifetime_secs": 14400, "idle_secs": 600 }
```

The strictest limit wins: a session never outlives `lifetime_secs`, and a device never exceeds `sessions_per_node`. Gateways from before this field refuse a configuration that contains `limits`, so remove it before returning to one.

The separate grant file is a JSON object with increasing `revision` and `grants`. Each grant has `profile`, `expires_unix_secs` and `identity`. The identity contains `tenant`, `device`, `peer_node`, `key_fingerprint` (a JSON array of 32 decoded BLAKE3 key fingerprint bytes) and `node` (the target). Publish a strictly increasing grant revision by atomically replacing the file in its fixed root-owned parent chain. Quiesce the service before changing any ancestor directory. COMMIT watches the selected grant file and its parent chain for changes across the enrollment check and compares exact publication snapshots. It refuses to commit if the watch cannot be established or read. Device enrollment, the device key pin, and grant membership are all required.

Run `harw-terminal-launcher --config <path>` as the selected profile UID. Its JSON configuration has `uid`, `gateway_uid`, `account`, `program`, `args`, `probe_args`, `workspace`, `cgroup_root`, `state_dir`, `state_dir_identity`, `socket` and `trampoline`. The program and trampoline must be canonical, root-owned immutable paths. `harw-job-exec` supplies the trampoline. Both JSON startup files and the grant file require root-owned, non-writable parent directories and regular, non-writable files. The launcher workspace root and state directory each require a canonical directory owned by the launcher UID with private permissions. Each lease receives a fresh private workspace beneath that root. HOME, cwd and TMPDIR point to this directory. The launcher disables default shell history and suppresses Bash startup files. Set `probe_args` to a bounded, side-effect-free invocation of the same configured executable that exits successfully, such as `["-c", "exit 0"]` for Bash. Place the socket in a dedicated directory accessible to the gateway. The socket is mode `0660` and both processes check the configured peer UID with `SO_PEERCRED`.

The launcher requires a delegated cgroup v2 subtree with CPU, memory and process controllers. Place the launcher in a management leaf so it can enable these controllers on the execution subtree. The launcher checks actual child placement, native `cgroup.kill`, pidfd, PTY setup, narrow Landlock ABI V6 enforcement, seccomp and kernel trace-exec confirmation of the configured program before serving. Startup recovery kills independently verified leaves before checking permission to create new leaves or configure controllers. The launcher also probes workspace cleanup by draining a private directory with no permission bits. Cleanup uses a fixed number of descriptors regardless of depth, and restores owner access only to pinned directories in that workspace. It manages a per-job leaf with 512 MiB memory, one CPU and 64 task limits. Each shell has access to its workspace, system executables and its own terminal. It runs with a fixed environment and a restricted syscall set that excludes network sockets and host process control. Linux x86-64 is the kernel-tested target. A launch that cannot prove the required controls fails closed.

An active launcher unit is not proof of readiness: the launcher keeps listening after a failed startup probe and refuses new work. A ready launcher is not proof of an admitted device. For the Owner host services, `harw dod doctor` run as root shows both separately. It probes each configured launcher and counts the profiles that have an unexpired grant for the configured node. It does not check current device enrollment, and its output grants nothing. The isolated launchers have their own rows. They answer only the gateway account, so run `harw dod doctor` as that account to ask them. For everyone else, root included, their `ready` and `admitted` stay `unknown`, which does not mean no.

## Terminal links and recovery

Use a separate Terminal-purpose Arti circuit and the fixed `/v1/terminal-ws` path over the authenticated node transport. The upgrade offers `harw.terminal.v3, harw.terminal.v2, harw.terminal.v1`. An older gateway selects v2 or v1. The client then refuses a chosen start folder before it sends anything, and ordinary terminals open as before. Match the Hello feature to the selected subprotocol. Session and Files routes retain their own circuits and grant decisions. PTY bytes are bounded and kept in the gateway's in-memory ring for live delivery. Recovery journals contain metadata only.

| Selected subprotocol | Hello feature | Input and resizing |
|---|---|---|
| `harw.terminal.v1` | `terminal_v1` | Wait for each receipt, including the resize receipt, before sending more input. |
| `harw.terminal.v2` | `terminal_v2` | Short input blocks may be in flight together. One resize can follow them, with an ordered result confirming the new or unchanged grid. |
| `harw.terminal.v3` | `terminal_v3` | As v2, and `open_in` starts a new session in an absolute folder on the host. |

`open_in` takes the same grant, Owner and quota checks as `open`. The folder is absolute UTF-8 of at most 1024 bytes without control characters and without `.` or `..` parts. It belongs to the request, so the same request ID with another folder is refused. The session journal keeps the folder. Audit events, logs and session lists do not. Isolated profiles refuse every chosen folder: each lease gets a new empty workspace that no client can name in advance, and the other folders under the workspace root belong to other leases or to their tombstones. [Explicit Owner host execution](#explicit-owner-host-execution) describes the checks for the host terminal.

After an incomplete write or uncertain acknowledgment, stop the writer. Never replay unconfirmed keystrokes. For a lost Open reply, find the original request ID with `harw terminal --host lab list --request-id ID`. Reattach using the returned handle and the last output offset actually applied on that client. An output gap means the retained ring has moved past that offset.

The broker prepares a stopped trampoline with the launcher and journals its assigned lease ID before committing under the current grant and enrollment. It receives the PTY only after the kernel confirms exec. A broker restart closes lease sockets. The launcher kills the exact owned cgroups, reaps its children by pidfd and empties the private workspaces through verified descriptors. Its cleanup worker also handles leases that failed before the broker received an ID. On startup it attempts every independently verified cgroup termination before reporting unresolved custody. Journal I/O stays on the locked directory descriptor after any path change. A detected replacement fences readiness, closes live leases and keeps recovery bound to the original directory. The broker reports a prior live session lost only after receiving cleanup proof from the same launcher custody or detecting a different system boot. Existing PTYs cannot be reattached after a broker restart.

The launcher retains each verified-empty workspace and cgroup with its completed journal record. These tombstones avoid unlinking a directory by a name that could have changed since verification. A profile holds up to 64 records, including probe and active lease records. At capacity, it returns unavailable. Keep workspace mutations confined to their active leases. Quiesce profile processes before performing host maintenance inside workspace trees. To reclaim capacity, confirm the record is complete, the recorded workspace and cgroup root and leaf identities match, the workspace is empty and the cgroup is unpopulated, then remove the completed tombstones and corresponding records. Preserve unresolved records and the exact directories for reconciliation.

Applications carrying terminal WebSocket bytes select `harw-session-ws/terminal-wire` in every build profile. This compiles payload and close-frame debug logging out of the locked WebSocket dependency by capping the `log` facade at INFO. Project `tracing` remains available for terminal lifecycle metadata.

## Human operator command service

Build the gateway with `harw-cli/onion-operator-command` and select a root-owned startup file using `HARW_ONION_OPERATOR_COMMAND_CONFIG`. A client-only CLI uses `harw-cli/onion-operator-command-client`. The SDK entry point is `NodeContext::operator_commands` with `harwness-sdk/operator-command`. The command route uses the pinned client Onion service, `/harw/operator-command/v1`, and subprotocol `harw.operator-command.v1`. Deploy a separate nonroot `harw-operator-command-launcher --config <path>` for each configured execution profile. Reuse the kernel, custody and trusted-path requirements above with dedicated workspace and state directories and cgroup delegation for command jobs.

The gateway file uses `node`, `state_dir`, `state_dir_identity`, `grant_file` and `profiles`. Each profile uses `launcher_uid`, `socket` and `info`. Isolated command profiles also require `custody`, the nonzero 32-byte JSON array printed by the configured launcher after its startup probe. Keep the existing custody pin when upgrading. If provisioning it for the first time, verify the expected launcher and its provisioned state, workspace and cgroup directories before recording the array in the root-owned profile. Owner Host profiles use a root-owned private socket and can also configure an explicit `custody` pin. The `info` object contains `id`, `account`, `cwd` and `argv`. `cwd` is a short selector for a fresh private workspace. `argv` contains the exact absolute canonical executable path and its configured arguments. The launcher file uses `uid`, `gateway_uid`, `profile` (the same `info` object), `workspace`, `cgroup_root`, `state_dir`, `state_dir_identity`, `socket` and `trampoline`. The launcher's startup checks run the trusted `/usr/bin/true` probe. A request can only select the single exact argv vector and cwd advertised by its profile. Stdin is `/dev/null`. The launcher hands off distinct nonblocking read descriptors for stdout and stderr only after containment and traced exec are verified.

Use a separate grant file with `"capability": "operator_command"`, `revision`, and `grants`. Grants use the same identity fields as the terminal schema. The command launcher binds peers by configured UIDs and accepts its own private protocol only. The gateway checks current enrolled identity, key pin and command grant revision both before staging the traced exec and before allowing the verified image to execute. Cancellation, authority loss, timeout or loss of the gateway's launcher socket triggers exact pidfd/cgroup cleanup. The launcher measures its 30-second execution deadline from image release. It reports a launcher deadline separately from the time needed to confirm cleanup. An interrupted or unproven execution remains uncertain in the durable ledger. Status and cancel address the exact receipt and expose metadata to the original currently granted identity. Metadata lookups remain available while the launcher is offline. Each active stream holds at most 64 KiB per output channel for the original connection. The gateway retains up to 4096 receipt records and refuses new reservations at capacity to preserve idempotency. Output bytes are never stored in the ledger.

```text
harw command profiles --host lab
harw command run --host lab --execution-profile diagnostics --workspace scratch -- /usr/bin/printf '%s\n' sample
harw command status --host lab RECEIPT
harw command cancel --host lab RECEIPT
```

The example assumes the installed `diagnostics` profile advertises the exact shown vector. The CLI writes a versioned receipt bound to the original node, server pin, and enrolled device key before submission. Save the whole receipt for status or cancellation. A verified locator change for the same identities preserves that binding. The CLI sanitizes output before rendering it. The CLI never submits that intent again after a lost reply. Verify the command capability in a disposable Linux VM with the intended delegated cgroup, kernel and service-manager account setup before enabling it on a live gateway.

### Shell expression profiles

A gateway file can offer shell expressions beside its fixed profiles. This is off unless the file has an `expressions` object with its own `grant_file` and `profiles`. No template or provisioning script creates it. Each expression profile needs its own ID, launcher account, launcher process, socket and state. It never shares them with a fixed profile, and both kinds together stay within eight profiles. Its `info` object contains `id`, `account`, `cwds` and `interpreter`. `interpreter` is a fixed argument vector that ends in `-c`, for example `["/usr/bin/bash", "--noprofile", "--norc", "-c"]`. `cwds` lists the selectors the user may choose from. In the isolated scope each one starts a fresh private workspace. An Owner Host profile accepts only `/root`. The launcher file uses `expression` with the same object in place of `profile`. A launcher file with both or neither is refused.

The separate grant file uses `"capability": "operator_expression"`. A grant for fixed commands never covers an expression, and the peer must also be a human Owner in both execution scopes. Fleet and agent paths cannot reach these profiles. The user sees the full text, node, profile, account and folder before each run. The request binds these exact values, and the launcher passes the text as one argument after `-c`. Containment, the 30-second limit, output bounds, receipts, cancellation and uncertain outcomes are the same as for fixed commands. The ledger records the mode and never the text.

```text
harw command expression --host lab --execution-profile shell --workspace scratch -- 'df -h | sort'
```

An older client or gateway keeps working with fixed commands. A gateway build from before this mode refuses to start on a ledger that holds expression records, so do not downgrade such a gateway.

## Isolated launcher recovery fixture

[The disposable guest runner](tests/isolated_vm.py) uses the installed launchers and a [non-root broker test executable](tests/isolated.rs). It requires a dedicated disposable Linux VM. Build the three binaries and select the executable for the `isolated` test target from the final command's compiler artifacts.

```sh
cargo build -p harw-job-exec --bin harw-job-exec
cargo build -p harw-terminal --features operator-command --bins
cargo test -p harw-terminal --features operator-command --test isolated --no-run --message-format=json
```

In the guest image, stage `harw-job-exec`, `harw-terminal-launcher`, `harw-operator-command-launcher` and the test executable named `isolated` under `/opt/harw-pr180/terminal`. Use root-owned directories and executables with mode `0755`. Place the runner in that directory as `guest.py` with mode `0644`. The accounts are `pr180work` (2001), `pr180review` (2002) and `pr180gw` (2003), each with its own matching primary GID.

The guest must identify itself as `HarwPR180-Disposable` and boot with `harw_pr180_disposable=1 harw_pr180_suite=terminal harw_pr180_terminal=1`. Run the following in the root observer unit `harw-pr180-observe.service` with `Delegate=yes` and `DelegateSubgroup=observer`.

```sh
/usr/bin/python3.13 -I -S -B /opt/harw-pr180/terminal/guest.py
```

The observer creates fresh grants, directories and cgroups. It launches the broker as UID 2003, the PTY launcher as UID 2001 and the fixed command launcher as UID 2002. It replaces a grant during Open, revokes a detached PTY, interrupts the broker and launcher separately and checks process exit through pidfds and `cgroup.events`. When a launcher dies before reaping its children, the same-boot restart must refuse new work despite empty leaves. The observer retains unresolved records until guest shutdown.

For commands, the observer witnesses a file written inside the real lease workspace. It interrupts one reply after the final receipt is durable and another while the command is still running. A retry must return only the original receipt, with no second lease. The runner also checks independent output offsets, truncation, cancellation and offline receipt access. Require a zero exit and a final `HARW_ISOLATED` event of `complete`. These checks exercise the local services. Authenticated Onion transport, desktop terminal restoration, Android and explicit sharing still require client exercises.

## Isolated launcher deployment

[`deploy/isolated-launchers/`](../deploy/isolated-launchers/) holds the units, accounts, directories and configuration templates of one isolated Terminal launcher and one isolated Commands launcher. `scripts/provision-isolated-launchers.py` installs them. No package installs or enables them, and the Owner profile stays separate. The unit sandbox and the cgroup setup follow from the source and the kernel's rules and have not been run yet, so try them in a disposable Linux VM first.

| Part | Terminal | Commands |
|---|---|---|
| Account and group | `harw-isolated-terminal` | `harw-isolated-commands` |
| Profile in grants | `isolated-shell`, an interactive Bash | `isolated-command`, one fixed argument vector |
| Launcher unit | `harw-isolated-terminal.service` | `harw-isolated-commands.service` |
| Custody unit | `harw-isolated-terminal-cgroup.service` | `harw-isolated-commands-cgroup.service` |
| Socket directory | `/run/harw-isolated-terminal` | `/run/harw-isolated-commands` |
| Workspaces | `/srv/harw-isolated/terminal` | `/srv/harw-isolated/commands` |

Configuration, grants and enable markers are in `/etc/harw-isolated-launchers`, journals in `/var/lib/harw-isolated-launchers` and binaries in `/usr/local/lib/harw-isolated-launchers`.

There is no systemd socket unit. The launcher binds its own socket and refuses one that somebody else already listens on. The gateway also requires the launcher's UID as the peer, and a socket created by systemd would report root. Each launcher therefore gets a private runtime directory that only its account and group can enter.

The custody unit holds the delegated cgroup below which every job runs. The launcher records that cgroup's inode, so the cgroup must survive a launcher restart. Stopping the custody unit ends every session and blocks the launcher until the next reboot. Both units share one slice. A job moves itself from the launcher's cgroup into its own leaf, and the kernel allows that only with write access to `cgroup.procs` of the slice. The custody unit gives the launcher account that one file in a single step that runs as root. Neither launcher ever runs as root or holds a capability.

You need cgroup v2, systemd 254 or later, Python 3.11 or later and a gateway that runs as a nonroot account. Create a manifest with `source_revision` (40 hex digits) and `sha256` for exactly `harw-terminal-launcher`, `harw-operator-command-launcher` and `harw-job-exec`. Place it next to these three files with mode `0555`, below `/root` or the protected directory named by `--input-root`. Then run as root from the source checkout, with `manifest`, `gateway` and `node` set to your manifest path, gateway account and node ID:

```sh
systemd-sysusers "$(pwd)/deploy/isolated-launchers/harw-isolated-launchers.sysusers.conf"
usermod -aG harw-isolated-terminal,harw-isolated-commands "$gateway"
python3 -B scripts/provision-isolated-launchers.py --preview \
  --manifest "$manifest" --gateway-user "$gateway" --node "$node"
python3 -B scripts/provision-isolated-launchers.py --install \
  --manifest "$manifest" --gateway-user "$gateway" --node "$node"
python3 -B scripts/provision-isolated-launchers.py --enable --digest DIGEST
```

The preview changes nothing. It prints every file and one digest over the files, their modes and the binaries. The identities of the state directories are still `null` there, and enabling checks them against the host. `--command-argv` sets the fixed command as a JSON list, by default `["/usr/bin/id"]`. `--terminal-limit NAME=VALUE` sets a limit from the table above, and later runs keep it. Pass the same options to the preview and the installation.

The installation writes the files, prints a rollback receipt and leaves everything disabled. It refuses while a launcher is active or enabled. Enabling refuses any digest other than that of the installed files. It then starts the launchers and records the custody value of the Commands launcher in `commands-gateway.json`. If a launcher does not start, it is disabled again.

The first grant files hold no grants. To admit a device, write a complete new policy with a higher `revision` and move it into place:

```sh
install -m 0640 -o root -g "$(id -g "$gateway")" new-grants.json \
  /etc/harw-isolated-launchers/terminal-grants.json.new
mv -T /etc/harw-isolated-launchers/terminal-grants.json.new \
  /etc/harw-isolated-launchers/terminal-grants.json
```

Then point the gateway at the files, restart it so that it also picks up its new groups, and run `harw dod doctor` as the gateway account:

```text
HARW_ONION_TERMINAL_CONFIG=/etc/harw-isolated-launchers/terminal-gateway.json
HARW_ONION_OPERATOR_COMMAND_CONFIG=/etc/harw-isolated-launchers/commands-gateway.json
```

Each variable names one file, so a gateway uses either the isolated or the Owner profile for that service. Set the Commands variable only after enabling. Without the custody value the gateway refuses the file, and a new installation removes the value until you enable again.

A reboot gives the custody cgroup a new inode, which changes the custody value. The gateway then treats the Commands profile as unavailable. Run `--enable` with the same digest and restart the gateway to renew it. `--only commands` limits this to the Commands launcher, and `--only terminal` works the same way.

To switch off, run `--revoke`. It removes the enable marker, publishes an empty grant policy with the next revision, waits for open sessions to end, disables and stops the launcher and kills whatever still runs in its job cgroups. It attempts every step even if one fails, reports the failures and exits with 1. The custody unit keeps running. `--rollback /absolute/path/to/receipt.json` restores the previous unit and configuration files after a revoke. It keeps grants, journals, workspaces, releases and accounts, and it refuses to overwrite a file that was changed independently.

A launcher that was stopped before it finished a cleanup leaves an unresolved record. In the same boot it refuses new work, and `--enable` refuses to start it. Reboot, and never delete such a record. Every start also adds one record for its probe, and a launcher holds at most 64. [Terminal links and recovery](#terminal-links-and-recovery) describes how to reclaim completed ones. After three starts within five minutes systemd refuses the next one, so that a broken setup does not use them up. This also counts the starts by `--enable`. After fixing such a failure, wait five minutes or run `systemctl reset-failed` for the launcher unit, for example `harw-isolated-commands.service`, before you run `--enable` again.

## Explicit Owner host execution

Set `"execution_scope": "owner_host"` in the protected gateway startup file, the corresponding launcher startup file and its separate grant policy. Files without this field use `isolated`. Owner host execution needs a current human Owner and an unexpired grant for the exact tenant, device, peer, pinned key, target and profile. Terminal and command grants remain independent.

The host terminal profile is `owner-root` with account `root`. Fixed Commands reserve `owner-root` and `owner-root-<suffix>` for account `root` and cwd `/root`. The configuration sets `launcher_uid`, `uid` and `gateway_uid` to `0`. Omit `workspace` from the launcher configuration. Use dedicated canonical state directories and private socket parents with mode `0700`. Socket files use mode `0600`; both sides verify the peer's UID. Provision a separate writable cgroup v2 subtree per launcher and keep its identity stable across launcher restarts.

Owner profile provisioning selects `/bin/zsh`, with `/bin/bash` as the fallback when Zsh is absent, and records the canonical executable path. Interactive Zsh loads the owner startup files, including `/root/.zshrc`. Startup probes and the Bash fallback skip user startup files.

The provisioning script writes the terminal `limits` with a repeatable `--terminal-limit NAME=VALUE`, for example `--terminal-limit idle_secs=600`. It checks the same bounds before installing anything. Later runs keep the installed limits unless the option changes them. `NAME=default` removes one. Pass the same options to `--prepare` and `--apply`.

Both services start the process at `/root` with host-wide UID 0 authority. Only the terminal can start elsewhere, in the folder that an `open_in` names. The launcher opens that folder without following a link in any part of the path, and the child compares the device and inode of its working directory before the shell starts. HOME stays `/root`. A missing folder, a file or a link is refused with its own error. If the folder is replaced during the launch, the open fails as unavailable. There is never a fallback to `/root` or another folder. The launcher leaves the host capabilities and resource policy in effect. It checks the traced process, cwd, stdio and cgroup attachment before releasing the approved image. Lease cleanup acts on the exact tracked process and cgroup. Host files and effects persist after the lease ends. Empty verified cgroup tombstones count toward the existing launcher journal capacity and can be retired during quiesced maintenance.

Update the gateway, `harw-terminal-launcher` and `harw-job-exec` together. An older launcher keeps serving ordinary sessions and answers a chosen folder with the notice that the terminal service needs an update. An older gateway refuses to start on a session record that contains `directory`. Before returning to one, quiesce the service and retire those records.

The root process tests in `harw-terminal/tests/owner_host.rs` require a disposable writable cgroup v2 subtree in `HARW_OWNER_HOST_TEST_CGROUP_ROOT`, a private root-owned `/root/harw-owner-native-fixture-<nonce>` directory in `HARW_OWNER_HOST_TEST_DIR` and the matching root-owned `harw-job-exec` binary in `HARW_OWNER_HOST_TEST_TRAMPOLINE`.
