# Embedded transport profiles

Use existing DeploymentProfile/Service as process composition ceiling, not agent rights. Proposed transport profiles offline, client, agent-outbound, agent-peer, client-gateway, dual-plane, local-broker. Distinguish compiled availability, configured enablement, actual mounted/ready state, admission and authorization. Default off for new listeners. CloudHub never gains execution backend; Worker/Compile/Container lanes remain independently scoped. Generic profile contracts do not import agent DSL into harw-onion.

Compiler path: profile resolution from trusted build/deployment input → requirements derivation → feature selection in CompileUnit/NativeSpec → native generated Cargo manifest → embedded manifest/digest → RunnerCapabilities negotiation → RunnerContext/SDK composition → independent runtime admission. Existing NativeFlavor Runner links selected tool/interface features; Harw links full CLI. Extend both deliberately, no new features in default build without review. ExecutionRequirements distinguish broker access from network egress; compiled child closure does not automatically grant network. Version and hash new manifest; old artifacts retain compatibility or explicit version refusal. Existing BLAKE3 footer proves integrity only, not publisher; external signature and trusted artifact allowlist for remote enrollment. No private credentials in binaries/images.

Profiles: native full node dual plane; standalone worker agent-outbound or agent-peer; compile/worker/container hub only allowed internal services; Android client outbound; offline minimal. Use separate process for incompatible profiles. Persistent node identity created at operator enrollment; ephemeral worker runtime identity bound to job/attempt and short lifetime, no per-agent Onion by default.

Container paths: current ContainerPlan uses --network=none, read-only, cap-drop=all, no-new-privileges. Default isolated worker uses scoped local IPC broker via explicitly authorized per-job endpoint, not engine socket or generic proxy. Verify peer/attempt ownership and revoke on job end. Embedded Arti variant requires separate trusted network-enabled profile with explicit relay egress and observed enforcement; never silently relax existing container isolation. No rootful/privileged worker or host fallback. Provision credentials at runtime via protected channel, never image layers or argv. No shared writable keystore across instances.

On-demand boot (PL67): cold → admitted job → boot → provision → authenticated transport ready → execute → handoff → drain/stop. Job owner controls lifetime; single-flight boot; bound deadlines; no boot from model or merely compiled profile. Idle TTL policy operator-owned. AlwaysOn explicit. Readiness includes actual transport admission, not merely compiled features. Revocation fences old runtime and cancels owned work. Separate install units/OCI images generated from same crates; no mandatory external Tor daemon. Preserve platform-specific enforcement and MSRV 1.92 for Arti-bearing builds.


## Gateway capacity configuration (source implemented, not executed)

The existing opt-in `HARW_INTERNAL_PROBE_CONFIG` accepts optional capacity tables:
```toml
[capacity.client]
circuits = 40
streams = 40
streams_per_circuit = 8

[capacity.internal]
circuits = 16
streams = 20
streams_per_circuit = 4
```

Omitting a table keeps that lane's defaults (client 40, internal 24; eight
streams per circuit). Each supplied table is complete, strictly parsed and
positive; the pair may reserve at most 64 circuits and 64 accepted streams.
Unused capacity is not assigned to a third publisher. This does not enable
agent execution, change either peer policy or add an automated rollover.
