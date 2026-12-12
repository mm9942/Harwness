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

The Unix client needs the `onion-agent-tools-client` feature. The listener
uses the `onion-agent-tools` feature and explicitly enables
`HARW_R18_AGENT_TOOLS=1`. Its owner supplies `remote/r18-agent-tools.toml`
under the listener state directory. The listener uses an independent AuthHub
node and Onion locator. The configured grant binds one agent public key to the
exact tenant, session, and workspace root and lists the permitted tools
(`fs.read`, `fs.list`, or both).

On the client, save the following as a private regular TOML file in an
owner-private directory. Use the independent listener's Onion locator, gateway
node and public key. Use the enrolled agent node and key fingerprint from the
AuthHub identity of the selected client profile. Copy the exact session from
the listener's grant.

```toml
onion = "<agent-tools Onion locator>"
gateway_node = "<listener node ID>"
gateway_public_key_hex = "<listener public key in hex>"
agent_node = "<enrolled agent node ID>"
agent_fingerprint_hex = "<32-byte agent fingerprint in hex>"
session = "<granted session ID>"
```

```sh
harw tool remote list --target "$WORKSPACE_TARGET"
harw tool remote read --target "$WORKSPACE_TARGET" notes.txt
harw exec --remote-workspace "$WORKSPACE_TARGET" 'Summarize notes.txt in the selected remote workspace'
```

The local TUI can use the same target file and direct read-only operations.
Quote target or workspace paths that contain spaces.

```text
/remote-workspace list /private/workspace-target.toml
/remote-workspace read /private/workspace-target.toml notes.txt
/remote-workspace list-dir /private/workspace-target.toml docs
/remote-workspace cancel
```

The TUI displays the selected gateway and session with each result. A result
stays in the current view and is excluded from session history, exports and
the model's context.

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
