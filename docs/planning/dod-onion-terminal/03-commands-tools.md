# C1 / R1 / R2: commands and distributed tools

## CURRENT
harw-tui/src/app/operator_shell.rs handles !/!! locally and reports after completion via harw-tool-shell OperatorCommand. shell.exec is sandbox/permission-bound; job_spec uses job runtime. harw-ops command_meta resolves remote allowlisted commands; HostedOps and PhoneReadOps are separate limited adapters. harw-protocol ToolPort has list/call/cancel. harw-tool-remote RemoteToolProvider consumes gateway descriptors, with cancellation and no local fallback. Its existing design assumes NoTools plus remote-only registry. Current session_serve_remote.rs explicitly disables ToolHost in shared-profile composition. These are separate paths.

## C1 human commands
Add typed operator command port, separate from terminal and agent ToolPort. User explicitly selects local or remote node/profile; remote selection pinned to canonical identity and workspace grant. Prefer exact argv and bounded cwd selector; explicitly labeled shell expression mode only within independently authorized account/profile. Stream stdout/stderr with offset, terminal result, exit status, cancellation. Reuse OperatorCommand semantics and job runtime where compatible; do not use unrestricted operator executor for agent calls. Exact command digest, attempt/request binding, idempotent submission ledger and ambiguous result status. Never retry a mutation automatically on another host. User may explicitly attach bounded sanitized output to chat; default no implicit model context for terminal data. Harw slash commands still route via SessionPort/Operations to the selected session owner and negotiated allowlist, not shell.

## R1 remote tool host
Complete R18 with minimal read-only registered tool providers first. Reuse ToolRegistration, ToolHost, WorkspaceGatewaySandbox, ToolPort and RemoteToolProvider; server authenticates agent principal, tenant, session and exact grant. Human device enrollment does not by itself create an agent principal. Define issuance/revocation through trusted local owner/session authority, using existing node identity and scope constraints, before mounting. No anonymous or device-as-agent bypass. Review host composition and existing R18 tests. Explicit operator enablement, feature negotiation, unavailable backend refuses. Add fs.read/list in separately scoped read-only workspace first; shell.exec only after destination sandbox, approvals and job cancellation proven. No host.sudo_exec, terminal input, arbitrary cloud administration or Warden endpoint in agent grants.

## R2 mixed placement
Extend composition instead of replacing all local providers. Keep registry profiles and activation ceilings; route selection explicit, typed target handle, collision resolved by deterministic scoped registration, not ambiguous name or arbitrary model-supplied host. Reuse ToolPlacement::Gateway with node identity and existing placed results; review whether additive target vocabulary is required. Model sees compact catalog with known/available/enabled/authorized separated; static tool.index is not permission. Bind target, tool descriptor, args, workspace, caller and grant revision before execution. Preserve cancellation and ResultTrust, reject unsupported tool/schema, no automatic fallback. For local GGUF default lean mode, only expose supported tool calls after model capability and context budget checks. No change to sealed Private Assistant/Cloud Assistant boundaries. Use same operations in CLI/TUI/UniFFI/SDK; Android selects target in a separate control, never just prompt text.

Compile/worker/container workloads remain the governed typed lanes of PL-65; remote shell is not a replacement for approved immutable artifact admission or job placement.

## Use the read-only Workspace CLI

The Unix gateway needs the `onion-agent-tools` feature and the Unix client
needs `onion-agent-tools-client`. Use the gateway account and its active
profile. Resolve the `r18-*` names below under `<profile>/session-host/remote/`.

### Choose how to publish the Workspace

| Gateway setup | `service_nickname` in `r18-agent-tools.toml` | Workspace directory |
| --- | --- | --- |
| Keep an existing standalone Workspace with chat Onion off | Omit the field | `r18-agent-tools-onion/` |
| Start a separate Workspace, with or without chat Onion | `"harw-workspace"` | `r18-workspace-onion/` |

The new directory gets its own Onion address. This choice never migrates the
standalone identity. Keep `r18-agent-tools-onion/` and its sibling
`r18-agent-tools-onion.identity-backup/` intact. Plan a client target
update before switching an existing installation. When chat Onion is enabled,
omitting the field prevents gateway startup. Explicit `"harw-session"` and
other nicknames are invalid.

Keep the chat Onion directory and its backup separate from both Workspace
directories and their backups. Leave the existing chat pins and `onion_dir`
unchanged. In one gateway process, chat reserves up to 40 circuits and 40
streams and the paired Workspace reserves 24 of each. This leaves no space
for Fleet or the fixed Internal service. A separately sized Internal probe
can share the gateway if its limits plus the Client limits total at most
40 circuits and 40 streams. In that case the three services occupy all
publisher slots, so neither the Client nor the probe can stage a rotation.
Without the probe the Client can still rotate inside its allocation. The
`harw admin onion-rotate` and `harw admin onion-internal-identity` commands
manage other identities. Neither is part of Workspace setup or recovery.

### Set up a fresh Workspace on the gateway

1. Use an enabled global `[session_listener]` and working `[infrastructure]`
   AuthHub. For parallel chat, keep `onion = true` in `[session_listener]`.
   Select an existing nonterminal hosted session with its exact tenant and
   workspace IDs. The read-only sandbox must be available. Choose an existing
   directory inside the gateway working directory for `workspace_root`.
   Keep the gateway profile, keys and backups outside this directory.
2. Verify two independent AuthHub node identities in `harw.node-identity`.
   The gateway owns the Workspace listener key and the selected client
   profile owns the agent key. Keep their IDs and keys distinct from the
   human listener and enrolled devices. Keep both nodes out of
   `node-devices.conf` and `node-peers.conf`. Resolve any rejected device
   records first. Exchange only public pins through a trusted channel.
   Public keys are 1,952 raw ML-DSA-65 bytes encoded as 3,904 hex digits.
   Each fingerprint is the full BLAKE3 digest of those raw bytes, in 64 hex digits.
3. Save the policy below as `r18-agent-tools.toml` (maximum 16 KiB). Replace
   every placeholder. Use a private directory (`0700`) and a regular file
   (`0600`) owned by the gateway account, without symlinks or hard links.
   Grant only the operations required. Each tool may appear once. The
   gateway runs granted reads without a separate approval prompt.

```toml
service_nickname = "harw-workspace"
listener_node = "<Workspace listener node ID>"
listener_fingerprint_hex = "<Workspace listener key fingerprint>"
agent_node = "<agent node ID>"
agent_public_key_hex = "<agent public key in hex>"
agent_id = "workspace-reader"
tenant = "<hosted session tenant ID>"
session = "<hosted session ID>"
workspace = "<hosted session workspace ID>"
workspace_root = "<absolute path to the permitted directory>"
tools = ["fs.read", "fs.list"]
```

Set `HARW_R18_AGENT_TOOLS=1` in the gateway service environment and start
or restart the gateway. Let it create the new service and backup directories.
After startup succeeds, obtain the Workspace address privately from
`r18-workspace-onion/locator`. For parallel chat, verify that the chat
address still matches its existing pin. A locator file can survive a failed
startup. Confirm access with the enrolled client before relying on it.

### Verify the client target

Save the following as a private regular TOML file (maximum 12 KiB, mode
`0600`, single link) in a client-owned directory (`0700`). Set
`WORKSPACE_TARGET` to its absolute path. Match the gateway fields to the
Workspace listener and copy the exact agent and session IDs from its grant.
Use the client profile whose AuthHub holds the enrolled agent key.

```toml
onion = "<Workspace locator including port>"
gateway_node = "<Workspace listener node ID>"
gateway_public_key_hex = "<Workspace listener public key in hex>"
agent_node = "<agent node ID>"
agent_fingerprint_hex = "<agent key fingerprint>"
session = "<hosted session ID>"
```

Check the returned tool list against the policy. Run only the checks covered
by your grant. Choose harmless sample files relative to the granted directory.

```sh
WORKSPACE_TARGET=/private/workspace-target.toml
harw tool remote list --target "$WORKSPACE_TARGET"
# With fs.list
harw tool remote list-dir --target "$WORKSPACE_TARGET" docs
# With fs.read
harw tool remote read --target "$WORKSPACE_TARGET" notes.txt
```

### Restart, recover or withdraw access

- Keep a protected copy of `r18-workspace-onion/` and its sibling
  `r18-workspace-onion.identity-backup/` from the same stopped deployment.
  The backup record `harw-workspace.v1` contains the private Onion key.
  Never send it to a client.
- On restart the gateway restores a missing key from that service's own
  matching record. It rejects conflicting pins, mismatched keys and empty
  or damaged backup directories. Stop the gateway and recover the verified
  matching pair before retrying. Never rename or copy the chat or standalone
  keystore into the new location. If all identity records are missing, startup
  can create a new address. Restore the original records first to retain the pin.
- A detected policy edit or removal retires the Workspace. Restoring the file
  alone does not reactivate it. Review the policy and restart to apply changes.
  To disable Workspace access on subsequent starts, unset
  `HARW_R18_AGENT_TOOLS` or set it to `0` and restart. Keep the chat settings.

### Use the verified target

For an optional model-assisted run, choose a file whose contents may be
shared with the selected model.

```sh
harw exec --remote-workspace "$WORKSPACE_TARGET" 'Summarize notes.txt in the selected remote workspace'
```

The local TUI can use the same target file and direct read-only operations.
Quote target or workspace paths that contain spaces.

```text
/remote-workspace list /private/workspace-target.toml
/remote-workspace read /private/workspace-target.toml notes.txt
/remote-workspace list-dir /private/workspace-target.toml docs
/remote-workspace cancel
/remote-workspace use /private/workspace-target.toml
/remote-workspace status
/remote-workspace stop
```

The TUI displays the selected gateway and session with each result. A result
stays in the current view and is excluded from session history, exports and
the model's context.

`/remote-workspace use` offers the folder to the agent of this chat as `remote_workspace.read` and `remote_workspace.list`, starting with the next message. What the agent reads goes to the model of the chat. Only the operator selects the folder. The selection ends with the connection, with `stop`, and when the chat is replaced by `/new` or `/resume`; nothing reconnects by itself and no call falls back to a local path. Plan and Explore mode hide the tools. In a local terminal chat with a chosen agent (`--agent` or `active_agent_definition`) the two tools are not available yet, because that agent sees only the tools its definition names; `use` then answers that the rules do not allow it and does not connect. One-shot runs and hosted sessions do offer them when the agent may use `fs.read` or `fs.list`. In a hosted session `use` takes an absolute path, returns at once, and `status` shows the result.

Rust embedders can enable `harwness-sdk/remote-workspace`. Construct a
`WorkspaceAgentTarget` from the exact listener Onion address, independent
listener key and granted session. Supply the enrolled agent's `NodeCredentials`
and the application's private Tor storage to `WorkspaceAgentClient`. A
connection lists the currently granted operations and can be consumed by
`read` or `list_dir`. The SDK exposes each returned value as untrusted data.

In the one-shot run, the selected model must declare tool calling and a context
window. The run exposes each admitted read under a separate
`remote_<scope>_fs_read` or `remote_<scope>_fs_list` name. Local reads retain
their normal names. The approval policy and activation profile apply to the
original tool and alias. The remote names stay bound to the selected workspace
when the connection closes.
