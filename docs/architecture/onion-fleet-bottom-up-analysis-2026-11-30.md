# Onion fleet and movable hub — remaining implementation

Source baseline is `a6da2591d5f6de605b2a994f6061d95d794c90d9`. The root workspace declares 181 packages. This review traces the Onion, authenticated transport, session, SDK, terminal, fleet, execution and Android integration paths. Three focused subagent reviews were consolidated and key findings checked against the source.

This is a static integration analysis. Acceptance cases below describe the evidence required from implementation. Earlier work established real-Tor coverage for the existing file/chat connection fixes.

## Target behavior

A central hub coordinates explicitly enrolled workers. The operator can choose the currently used device as hub through the SDK, CLI/TUI or Android. A worker keeps executing its sessions and jobs while the coordination role moves. Every surface reports the confirmed hub, execution owner, connection route and outcome of a pending handover.

The current draft proposes an explicit **Use this device as hub** action. Takeover while the previous hub is offline remains an open product decision. The shared connection and SDK work can proceed independently of that decision.

## Current capability

The existing path is usable for an individually selected authenticated server.

```text
Arti Onion stream
  → TLS and pinned ML-DSA node authentication
  → WebSocket upgrade and session.hello
  → RemotePort / SessionPort
  → existing session operations
```

The ordinary CLI composes this path. Android also has a shared outbound Arti client. The stable SDK currently selects a Unix socket. Existing cloud components supply particular owner reports, placement lookup and proof exchanges. Full fleet enrollment, routing and hub-role handover still require composition and new authority state.

The generic gateway proxy returns HTTP 501. The rich TUI starts through the local runtime, while remote attach has its own single-host terminal loop. [CLI connector](../../harw-cli/src/attach_cmd.rs#L387), [SDK builder](../../harwness-sdk/src/remote.rs#L147), [proxy](../../harw-cloud/harw-cloud-gateway/src/proxy.rs#L19), [terminal dispatch](../../harw-cli/src/lib.rs#L941)

## 1. Durable identities and role credentials

AuthHub supports a sealed persistent store. Its default store is in memory. Fleet provisioning must select a durable store and verify the actual signing key against the independently enrolled pin on startup. This is a deployment prerequisite to check per node. The default alone does not establish the configuration of an existing installation. [Key-store configuration](../../harw-auth-hub/src/config.rs#L232), [sealed-store restart coverage](../../harw-auth-hub/tests/hub.rs#L491), [signer check](../../harw-cli/src/session_listener.rs#L439)

Android already wraps a device signing seed with its keystore. A device hosting the hub also needs a separately enrolled hub-role identity. The current owner-status protocol requires distinct client, hub and execution-owner identities. Candidate promotion must preserve those bindings. [Device store](../../mobile/android/app/src/main/kotlin/dev/harw/mobile/DeviceStore.kt#L23), [role checks](../../mobile/rust/src/core/owner_status.rs#L25)

Required work includes durable role-key provisioning, explicit enrollment and revocation, key rotation, key-loss recovery and persistent Onion service identities. Profiles carry public pins and endpoints. Platform signer handles provide private signing operations.

Acceptance requires restart of AuthHub, the candidate hub and workers with the enrolled identities restored. A changed or unavailable key must be surfaced as an identity problem before activation.

## 2. Shared profile, route and connector

There are useful implementations to consolidate. Enrollment exports public v1 JSON containing node ID, exact public key and optional Onion/direct endpoints. Mobile validates and normalizes it. CLI attachment resolves an alias, selected profile, local AuthHub signer and peer-pin registry. The remote Endpoint type exposes Unix and a TCP socket address. [Profile export](../../harw-cli/src/admin/enroll.rs#L740), [mobile validation](../../mobile/rust/src/identity.rs#L147), [alias record](../../harw-session-remote/src/alias.rs#L30), [endpoint](../../harw-session-remote/src/conn.rs#L75)

The shared connector needs to own the validated public profile, selected route, local signer, expected peer identity, deadlines, cancellation and connection lifetime. A profile import must bind node ID, key and locator to the trusted home/profile/fleet scope. Rotation and replacement need explicit trust updates.

Ordinary CLI Onion attachment launches an Arti client for each connection using the same profile storage paths. Mobile already owns a shared client. Multiple peers need one Arti owner per independent storage/network context and separate authenticated links per target. The existing circuit-purpose isolation should be carried through the shared connector. [CLI runtime ownership](../../harw-cli/src/attach_cmd.rs#L399), [mobile dialer](../../mobile/rust/src/core/route.rs#L83), [circuit groups](../../harw-onion/src/client/isolation.rs#L17)

Acceptance requires two imported worker profiles connected concurrently, independent cancellation and recovery, rejection of a changed key, and enforcement of the selected route. Existing Unix and explicit direct connections also need compatibility coverage.

## 3. Connection and listener lifetime

The recent Onion fix holds accepted-stream capacity until the actual upgraded I/O ends. The lower node-transport layer has its own capacity permit tied to the HTTP handler. Its upgradable path releases that permit when Hyper returns after the upgrade, while the WebSocket can still be active. This is a separate code-inspected lifetime gap. [Node transport permit](../../harw-node-transport/src/server.rs#L300), [HTTP handling](../../harw-node-transport/src/server.rs#L429), [Onion lifetime implementation](../../harw-onion/src/server/accept.rs#L200)

The node-transport permit needs lifetime ownership spanning the upgraded socket, its split halves, cancellation and handler failure. A targeted regression should first demonstrate the gap with transport capacity one and an active upgraded connection.

Normal SessionHost registration is also coupled to starting a TCP listener. The Onion intake checks that registration. A logical listener lifecycle must support Onion-only startup and carry enable, disable, revocation and shutdown through the accepted streams. [Listener lifecycle](../../harw-node-listener/src/lib.rs#L489), [intake gates](../../harw-node-listener/src/lib.rs#L538), [gateway setup](../../harw-cli/src/session_listener.rs#L482)

The dedicated owner-placement hub currently validates its locator after publisher launch and waits for shutdown. Its path needs the existing pre-launch identity check, service health monitoring and recovery supervisor. An active-role claim must depend on verified identity and service readiness. [Hub configuration](../../harw-cli/src/owner_hub.rs#L133), [publisher](../../harw-cloud/harw-cloud-gateway/src/owner_placement_listener.rs#L122), [ordinary gateway pattern](../../harw-cli/src/session_listener.rs#L560)

Where an endpoint promises Onion-only admission, its API must carry the sealed accepted-Onion provenance. The Files path already does this. The generic established-stream owner-proof path needs an explicit route-admission contract. [Accepted Onion intake](../../harw-node-listener/src/lib.rs#L571), [generic intake](../../harw-node-listener/src/lib.rs#L586)

## 4. Typed failure and actual reconnect

Onion and node-handshake errors contain typed information. The ordinary remote connector flattens several errors into text. Mobile retry classification also uses textual details. The shared connector should preserve connection stage and distinguish transient network failure, pin mismatch, denied authority, revocation and uncertain operation outcome. [Onion errors](../../harw-onion/src/error.rs#L67), [ordinary connector](../../harw-session-remote/src/conn.rs#L840), [existing identity-error mapping](../../harw-session-remote/src/conn.rs#L872), [mobile classification](../../mobile/rust/src/core.rs#L2315)

Current backoff and resume helpers are primitives. SDK and terminal reattach use the existing port. Terminal EOF and transport errors end the attach loop. The required connection manager must redial the original authenticated source, negotiate again, revalidate current authority and restore the appropriate subscription. [Reconnect primitives](../../harw-session-remote/src/reconnect.rs#L16), [terminal loop](../../harw-tui/src/attach.rs#L579), [SDK reattach](../../harwness-sdk/src/remote.rs#L490)

Resume state needs source, tenant and session scope. The remote connection currently advances a resume cursor when a frame is queued, ahead of application consumption. Durable reconnect needs the last cursor the application has actually accepted or applied. [Queued cursor](../../harw-session-remote/src/conn.rs#L245), [frame consumption](../../harw-session-remote/src/conn.rs#L385)

Acceptance includes a connection loss with unread frames, two workers with identical session IDs, peer revocation during backoff, cancellation, draining and a coordinator change while a worker session remains active.

## 5. Lost acknowledgments and operation identity

Ordinary session creation has no operation ID. Specialized empty-create/resolve and fork paths already carry identities. Some terminal submission IDs are process-local. A general reconnect loop needs a defined retry and outcome-resolution contract for every mutating operation. [Ordinary create](../../harw-protocol/src/session_wire.rs#L970), [empty create/resolve](../../harw-protocol/src/session_wire.rs#L984), [terminal submission](../../harw-tui/src/attach.rs#L378)

Required work includes stable request IDs, binding to payload and source, durable acceptance/result receipts where applicable, bounded retention and explicit outcome lookup. Reconciliation must address the original execution owner. Session creation, prompt submission, approval, cancellation, dispatch and hub transfer each need the appropriate rule.

The acceptance case is a disconnect after an operation takes effect but before its response arrives. Recovery must resolve the existing attempt or expose an uncertain outcome. External effects require their own reconciliation evidence.

## 6. Public SDK integration

The documented stable embedding surface is harwness-sdk. Its RemoteBuilder currently requires a socket and calls connect_unix. RemoteHarwness owns one port. Public remote operations use SDK-owned types and a session ID scoped implicitly to that server. [SDK contract](../../harwness-sdk/src/lib.rs#L3), [builder](../../harwness-sdk/src/remote.rs#L85), [connection](../../harwness-sdk/src/remote.rs#L147)

Required additions are a feature-enabled Onion connection builder, validated public profile and signer-handle configuration, typed connection state/errors, source-bound session handles and fleet APIs for membership, placement, candidate readiness and handover outcome. The Unix and Onion builders should use the same session operations.

The harw facade also needs an explicit feature/export decision. It currently exposes runtime and extension modules. External examples should demonstrate supported entry points through harwness-sdk and through any promised facade reexports. [Facade](../../harw/src/lib.rs#L24), [existing example test](../../harw/tests/sdk_example.rs#L14)

Acceptance must exercise a consumer importing the public SDK alone, two pinned Onion workers, existing Unix sessions and the declared feature combinations. Tests that bypass the public builder only validate a lower layer.

## 7. CLI and full TUI

The CLI already attaches to one authenticated Onion alias and offers per-host gateway inspection. Alias storage supports CRUD. First-party management still needs profile import/list/selection/forget, rotation-conflict handling, profile-scoped trust and useful connection diagnostics. [Alias storage](../../harw-session-remote/src/alias.rs#L234), [attach](../../harw-cli/src/attach_cmd.rs#L387), [gateway control](../../harw-cli/src/gateway_control_cmd.rs#L41)

The ordinary rich TUI starts through the local runtime. Remote attach is a separate, single-host terminal implementation. Adding a fleet requires actual remote backend integration, a worker/session selector, current coordinator and execution-owner display, read-only discovery, reconnect state and operation errors scoped to the selected source. [Normal entry](../../harw-cli/src/lib.rs#L941), [remote attach](../../harw-tui/src/attach.rs#L532)

The current attach picker creates a session on an empty host. Fleet discovery should call list; an explicit New Session action should call create. Existing command semantics need compatibility coverage. [Picker](../../harw-tui/src/attach.rs#L636)

The available namespace is harw cloud fleet. Proposed commands cover status, worker enrollment/revocation and hub use-this-device. A local promotion action must prepare the candidate on the device running the frontend, including when a remote session is selected. The confirmation should identify that candidate explicitly. [Current cloud grammar](../../harw-cli/src/cli/cloud.rs#L9)

## 8. Fleet membership and effective authority

Existing building blocks include NetSec node topology/lifecycle, device registries, pinned peer keys and verified user-device-tenant membership. Fleet integration should reuse those authorities and add the fleet identity, membership revision, candidate eligibility and role-specific policy they do not currently model. [Node model](../../harw-netsec/src/model.rs#L154), [device registry](../../harw-node-listener/src/identity.rs#L65), [user membership](../../harw-cli/src/admin/membership.rs#L34)

A usable enrollment flow needs invitation/approval, explicit worker and candidate roles, exact key/endpoint bindings, durable acceptance, revocation propagation and rotation recovery. Workers must apply the resulting current authority at admission.

Diagnostics need authenticated evidence. Current cloud.status returns unknown service installation, running and readiness fields. Registry active describes enrollment. Fleet state needs distinct membership, reachability, service readiness and hub-generation adoption observations. [Current status evidence](../../harw-cloud/harw-cloud-ops/src/status.rs#L27), [enrollment view](../../harw-cloud/harw-cloud-ops/src/enrollments.rs#L90)

## 9. Central placement, session routing and worker execution

The current hub has fixed report, lookup and proof routes. Full session listing, create/resolve, attach/control and workload dispatch need authenticated composition. The proposed first data path resolves placement through the hub, then connects to the exact pinned execution owner. A promised transparent relay would additionally require its forwarding implementation and caller-authorization chain. [Placement listener](../../harw-cloud/harw-cloud-gateway/src/owner_placement_listener.rs#L218), [proxy placeholder](../../harw-cloud/harw-cloud-gateway/src/proxy.rs#L19)

Fleet session references need fleet, tenant, worker identity, session ID and expected placement generation. Worker admission must recheck the caller, capability and current placement. Equal session IDs on different workers are a required case.

Workload offers and placement recommendations already exist. Agent, process and compile work have different local admission paths. The fleet must connect each advertised operation to its correct worker-side owner and validate input identity, worker instance, sandbox, budget and approvals. [Placement model](../../harw-placement-model/src/lib.rs#L1), [runtime placement](../../harw-runtime/src/deployment/cloud_placement.rs#L475), [agent jobs](../../harw-runtime/src/agent_job_wiring.rs#L588), [process claim](../../harw-job-runtime/src/coordinator/runner.rs#L653), [compile preflight](../../harw-runtime/src/deployment/cloud_compile_handoff.rs#L1)

A distributed dispatch needs a stable workload ID and durable worker acceptance/result lookup. Agent submission currently allocates a new WorkId on each submission. Reconnect and handover must reconcile the existing attempt before another dispatch can be accepted. [Agent submission](../../harw-runtime/src/agent_job_wiring.rs#L606), [job store](../../harw-job-store/src/job_record_store.rs#L56), [job leases](../../harw-job-core/src/lease.rs#L11)

Acceptance requires a real successful execution for each advertised workload and refusal of stale offers, wrong tenants, wrong worker instances, changed input digests and missing enforcement/approval evidence.

## 10. Movable hub authority and handover

The following generations have different scopes.

| State | Meaning |
| --- | --- |
| Fleet hub generation | The coordinator currently allowed to issue fleet control. This authority state needs implementation. |
| Membership revision | Current enrolled identities and role grants. The fleet-wide view needs implementation over the existing authorities. |
| Session placement generation | The durable mapping of a session to its execution owner. |
| Worker owner epoch | An activation/process epoch within an exact worker/instance. |
| Job lease epoch and nonce | The current accepted executor of a particular job attempt. |

The existing OwnerDirectory serializes local placement writes. Its records describe session owners. A fleet-wide hub decision needs its own durable generation, accepted-candidate binding and effective rejection of obsolete authority on workers. [OwnerFence](../../harw-cloud/harw-cloud-gateway/src/route_admission.rs#L40), [directory](../../harw-cloud/harw-cloud-gateway/src/owner_directory.rs#L110)

A cooperative handover needs a prepared reachable candidate, a request bound to the expected old hub/generation/membership revision, durable old-hub surrender, worker fencing and a committed result receipt. Simultaneous candidates and lost responses require compare-and-set and request-ID readback.

The new hub needs a consistent versioned transfer of membership, revocations, policy, placements, highest accepted generations and pending/completed operation receipts. Worker reachability is rebuilt from fresh reports. Service connections and execution continue under their own live owners. [Durable directory](../../harw-cloud/harw-cloud-gateway/src/owner_directory.rs#L113), [liveness](../../harw-cloud/harw-cloud-gateway/src/owner_liveness.rs#L109)

Workers currently load one hub pin, locator, custody and assignment set at startup. The hub channel must become replaceable after a confirmed handover while the SessionHost and job owners continue executing. [Startup binding](../../harw-cli/src/session_serve_remote/owner_placement.rs#L210), [reporter](../../harw-cli/src/session_serve_remote/owner_placement.rs#L415)

Offline takeover remains undecided. Supporting a partitioned old hub requires a previously agreed reachable authority or quorum and enforcement at every affected worker. A worker awaiting fresh authority can continue its accepted local execution while new control waits. This choice affects the handover/recovery protocol; shared transport and public client integration can be implemented first.

## 11. Android as the active hub

Android has an outbound Onion client and a workspace foreground service. The existing mobile feature enables the client. A hub candidate needs incoming authenticated Onion publication and a portable hub backend. [Mobile features](../../mobile/rust/Cargo.toml#L26), [client route](../../mobile/rust/src/core/route.rs#L319)

Remaining work covers five connected pieces.

1. Persist a separate hub-role signer, Onion identity, fleet membership, accepted authority generation and uncertain handover requests.
2. Start a supervised inbound Onion listener and expose readiness only after authentication, identity and reachability checks.
3. Provide a publisher runtime whose relay sockets use the required VPN protection when Harw VPN is active.
4. Own the hub lifecycle in a foreground service across screen changes, backgrounding and process restart, with explicit start, withdraw and recovery behavior.
5. Add a Fleet screen using the same status and handover API as the terminal and SDK. Scope routes, notifications and open sessions to their execution workers.

The current VPN route-ownership flag and the Settings Hub route have existing local meanings. Fleet authority needs its own confirmed state. [VPN client runtime](../../harw-onion/src/client/vpn.rs#L50), [workspace service](../../mobile/android/app/src/main/kotlin/dev/harw/mobile/HarwConnectionService.kt#L147), [settings routes](../../mobile/android/app/src/main/kotlin/dev/harw/mobile/SettingsHub.kt#L55)

Acceptance requires an independent worker reaching and authenticating the phone over Onion, with VPN on and off, network changes, backgrounding, process kill, restart, denied service startup and explicit withdrawal. The client and hub roles on one phone must satisfy the existing independent-key checks.

## 12. Packaging and cross-entry-point verification

The generic release workflow builds harw-cli without selecting optional features. CLI default features are empty. Product and target build profiles must select the promised Onion client/publisher/fleet capabilities and verify them from the packaged binary. Custom mobile and server builds have their own feature selections. [.github release build](../../.github/workflows/release.yml#L122), [CLI features](../../harw-cli/Cargo.toml#L25)

The required acceptance topology has one current hub, two independent workers and a second hub candidate. Include an Android candidate for the mobile milestone. Test through the public SDK, packaged CLI and actual TUI.

The verification matrix needs concurrent workers with equal session IDs, old/changed keys, tenant boundaries, revocation, connection loss with unread frames, lost acknowledgments, actual workload execution, handover during execution, crashes around every durable transfer boundary and the selected partition policy. Show per-worker failure and adoption state in all frontends.

Existing SDK remote tests exercise Unix sockets and multiple clients on one host. Existing live Tor fixtures cover two file sources, concurrent chat/files and Owner-root access. The fleet and public SDK/CLI/TUI scenarios need their own end-to-end coverage. [SDK tests](../../harwness-sdk/tests/remote_session.rs), [Tor fixtures](../../harw-node-listener/tests/listener_identity/live_files.rs#L375)

Cargo verification should wait for process completion and inspect the relevant error once after a failure. Work should be verified at the touched crate and public-entry-point level before a broader release check.

## Delivery order

| Stage | Deliverable | Completion evidence |
| --- | --- | --- |
| 1 | Durable role identities, shared public profile/connector, typed errors, upgraded-I/O capacity, logical listener lifecycle and supervised hub publication. | Two authenticated Onion peers with independent connection lifetimes, stable keys across restart and effective resource limits. |
| 2 | SDK Onion API, facade decision, CLI profile management, real redial, source-scoped cursors and terminal remote selection. | External SDK example and packaged CLI/TUI use two workers, recover a dropped connection and keep session sources distinct. |
| 3 | Revisioned fleet membership, placement/session routing and workload-specific worker admission with durable outcomes. | Enrollment/revocation, caller scopes and actual advertised work succeed through the central flow. |
| 4 | Durable active-hub authority, handover receipts, consistent state transfer and replaceable worker hub channels. | A confirmed hub switch preserves running worker sessions and rejects obsolete control; interrupted requests resolve by identity. |
| 5 | Android role custody, inbound publisher, VPN integration, foreground lifecycle and Fleet UI. | The phone becomes the confirmed hub through the same protocol and remains reachable under the stated lifecycle conditions. |
| 6 | Product feature profiles, public examples, diagnostics, recovery instructions and release acceptance. | Shipped artifacts pass the declared topology and failure matrix. |

The first implementation work should address the shared authenticated connector and lifetime accounting. The largest architectural dependency is fleet-wide active-hub authority. The largest platform dependency is Android hosting an incoming hub service. The offline-takeover choice can be resolved while the common foundation is being built.

The earlier [movable-hub design draft](../superpowers/specs/2026-11-30-onion-fleet-and-movable-hub-design.md) remains the proposed product contract. This report identifies the implementation still required at the pinned baseline.
