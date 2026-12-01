# Owner root execution and DoD dispatcher — proposed extension

Status: design proposal, not implemented or activated. This is separate from the already active device Owner role and bounded mobile DoD read grant.

## Requested outcome

The operator identified their phone as `phone-efce17fa6e840442e9c895ba3a853990`, selected access to `/root`, and requested the necessary Owner DoD setup. The phone must use the connected server's Commands, interactive Shell and DoD owner views. Other devices, model tools and automatic approvals do not inherit this access.

## Verified baseline

The exact phone is active Owner in tenant `mobile` with one valid pinned ML-DSA-65 key. Canonical `harw device set-tier ... owner --yes-owner` confirms that no role change is necessary. Identity proof and the complete public key fingerprint are stored privately in `/root/harw-verification/phone-owner-root-dod/identity-proof.json`.

The gateway runs as UID 0. Existing TerminalService and OperatorCommandService reject UID 0 gateways, require separate nonroot launcher UIDs and isolate jobs in fresh workspaces. `harw-job-exec/src/terminal.rs` rejects `/root` as a workspace. A terminal grant cannot turn that implementation into a root host shell.

A verified current CLI is now installed. The gateway has the exact phone-bound DoD READ grant. Sentinel exports protected v1 findings under `/var/lib/harw-dod/export`; its October binary has no health export or v4 origin/cursor support. The source must continue displaying this missing coverage. DoD owner dispatch and ANSWER are not enabled. The installed owner dispatcher requires a separate nonroot UID; it cannot safely be enabled inside the present root gateway.

## Approaches

1. A separate nonroot gateway with ordinary launchers is supported by current code. It can provide isolated terminals and a DoD owner, but does not meet the selected `/root` shell requirement and requires another pinned phone profile.
2. Moving the entire existing gateway to a new UID changes state, secret access and root file exports; it still does not make the isolated terminal a root shell.
3. Recommended extension: explicit human-only host execution through a privileged broker, plus a separate unprivileged DoD dispatcher connected privately to the existing gateway. This preserves the current phone/server identity and keeps DoD processing separate from root administration.

The third approach is a proposed implementation choice, not a decision already made by the operator.

## Authority and execution

Introduce an explicit, default-off Owner host execution configuration. Load it only from a protected root-owned local file. Do not remove or relax the UID/workspace checks of ordinary isolated terminal/command profiles.

Only an authenticated human with current Owner tier, the exact enrolled device/tenant/peer node/key pin, and a separate explicit host-execution grant may open this backend. Recheck enrollment, key pins, grant revision and expiry before execution, input/control, status and cancellation. An Owner tier without that grant, an agent identity, a different device, or a stale/revoked key is refused. Lowering the phone's tier also withdraws access. Existing model job permissions and approval mode stay independent.

Advertise an unmistakable `owner-root` terminal profile with displayed account `root` and initial cwd `/root`. This proposal grants a real UID 0 administration shell: `/root` is its starting directory, not a filesystem boundary. The operator can access the host beyond `/root`, change local authorization and create persistent effects. Approval of this proposal must cover that host-wide authority. Use the existing authenticated terminal protocol and explicit phone confirmation where compatible. A privileged host supervisor owns the PTY, records each operation and process/cgroup identity, handles exit, disconnect and cleanup, and reports uncertain results honestly. The host shell is administrative access, not an isolated sandbox. Never kill unrelated root processes or claim that cancellation rolls back completed host changes.

Commands remain fixed, explicitly advertised argv profiles; the interactive shell is the route for arbitrary manually typed commands. Choose useful initial fixed Owner profiles during implementation and display their actual argv before confirmation. Command output and PTY content do not enter model context automatically and are not written into metadata journals. Do not introduce model output caps or automatic mutation retries.

The broker's local transport is private and authenticates its caller. The existing gateway remains the authenticated node ingress. No unauthenticated listener, shared bootstrap token, fake readiness, wildcard device grant, or implicit fallback to host execution is permitted. Backend selection and host scope must be covered by configuration validation and profile identity so a reviewed isolated profile cannot silently become a host profile.

## DoD owner

Upgrade Sentinel to a matching source-verified producer and verify actual protected findings/health exports. Preserve telemetry and existing evidence. Report unavailable sensors, origin gaps, failed probes and missing netlink honestly; do not fabricate health or events.

Run the DoD dispatcher under its own dedicated nonroot UID, distinct from Sentinel, with only the intended export-reader access and protected private owner state. It receives no root shell rights, raw probe spool access or Warden authorization. Adapt the gateway's current concrete DoD owner handle to an authenticated private local service boundary for snapshots, inbox, journal and answers, with typed errors and explicit startup readiness.

Both mobile READ and ANSWER grants bind the exact same current phone identity and pinned key. Answer commit must freshly revalidate gateway authority, ticket owner epoch, finding digest/revision and receipt identity across the service boundary. Define a generation-bound, single-use prepare/commit lease and a durable commit decision. Revocation or connection loss ordered before that decision must abort the mutation. Loss after a committed decision must lead to reconciliation of that exact outcome, not a fabricated denial or duplicate application. The implementation must specify the authority/commit linearization point and crash recovery; an IPC callback immediately before saving is insufficient for an absolute fencing claim. Preserve idempotent answer receipts and crash/restart reconciliation; do not acknowledge an uncertain mutation as completed.

Start with explicit notify mode. Current notify mode creates no new answerable tickets; an empty inbox does not verify ANSWER readiness. Validate the answer protocol on an isolated fixture or a separately configured triage route. Live answer readiness requires a real ticket and successful phone roundtrip. Model triage is separately configured; missing model routing remains visible and must not silently use the chat model. Keep Warden/enforcement disabled unless independently configured and authorized.

## Validation and rollout

Use focused regression checks for the new host backend and IPC authority boundary. Prove ordinary isolated profiles remain unchanged; Owner without a host grant, other devices, agents, downgraded/revoked identities and changed pins are refused. Prove an enrolled granted Owner can open a real PTY in `/root`, run `id`/`pwd`, perform a bounded file roundtrip under a disposable `/root` test directory, and clean up its own execution records. Check cancellation, disconnection, daemon restart and uncertain execution receipts.

Verify real Sentinel exports and DoD inbox/answer roundtrips with valid epochs, exact retry receipts and negative authority cases. Exercise the public Onion route on matching SDK and Android clients. A phone-side action/install is not proven by a server manifest or successful build.

Build only the changed server components and required tests. No Cargo log tailing or regular status polling; wait for completion and read the relevant error once if needed. Reuse the shipped APK only if the existing wire/UI accurately displays host scope and confirmation; otherwise build a new matching signed APK and distribute it through the authorized Stable OTA flow.

Before activation, save the existing executable/configuration and owner journals. Enable one exact phone grant and verify readiness before announcing access. Roll back configuration and executable on startup failure, preserving private state and unresolved receipts. Record the active source revision, grants, producer health and device/Onion evidence.

## Independent builder check

A Sol 6.2 reviewer checked this proposal against the current source. The review required explicit host-wide UID 0 semantics, notify-mode ticket limitations and a defined IPC commit/revocation boundary. These clarifications are incorporated above. Implementation, deployment and real phone validation remain pending.
