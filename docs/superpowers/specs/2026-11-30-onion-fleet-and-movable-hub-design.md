# Onion fleet integration and a movable central hub

Implementation basis following the owner's instruction to implement the reviewed bottom-up analysis with subagents. Source baseline is `a6da2591d5f6de605b2a994f6061d95d794c90d9`.

Implementation ruling on 2026-11-30: implement cooperative handover between reachable enrolled candidates. Requests with an unavailable current authority remain pending or fail with a typed availability error. Offline takeover requires a separately agreed authority/quorum mechanism and must never be inferred from a timeout. This ruling preserves the complete movable-hub objective while making the initial recovery behavior explicit.

## Requested outcome

One central Harw hub coordinates explicitly enrolled worker servers over Onion. The owner can choose the currently used device as the active hub. SDK, CLI, TUI and Android expose the same verified fleet state and handover operation. Existing sessions continue on their execution workers through a hub change.

The proposed interaction is an explicit **Use this device as hub** action. Android is included as a candidate platform. The behavior of takeover while the previous hub is offline awaits the owner's choice.

## Bottom-up source findings

| Layer | Working code | Integration gap |
| --- | --- | --- |
| Onion runtime | `harw-onion` provides shared Arti clients, verified Onion ingress, bounded stream lifetimes and service supervision. | Ordinary CLI attachment launches a new Arti client for each connection against the selected profile's Tor directories. Fleet connections need one owned client per storage/runtime context. |
| Authenticated node transport | `harw-node-transport` authenticates a TLS channel using pinned ML-DSA identities and supports arbitrary async streams. | Connection lifecycle accounting needs to follow upgraded I/O, including the node transport's own connection permit. |
| Session client | `harw-session-remote` has Unix sockets, authenticated node WebSockets, backoff and resume primitives. | Endpoint selection exposes TCP socket addresses, while ordinary Onion setup lives in callers. Resume state is keyed by a bare session ID and needs source-bound ownership. |
| Trust/profile exchange | Enrollment emits public v1 JSON with node ID, raw public-key pin and optional Onion/direct locators. Mobile validates and normalizes this document. | SDK and CLI need the same reusable validation and profile import. CLI aliases alone contain a locator and expected node ID. |
| Stable SDK | `harwness-sdk` exposes remote session operations with SDK-owned public types. | `RemoteBuilder` only calls `connect_unix`. Onion identity, profile, connection ownership and fleet operations lack public entries. |
| CLI/TUI | `harw attach --host` and `gateway control --host` authenticate an Onion server. Alias storage supports multiple records. | Profile management, fleet selection and reconnect redial are missing from the ordinary terminal flow. The current attach picker can create a session while choosing a target. |
| Worker ownership | Durable `OwnerFence`, owner observation, process proofs and controlled placement already exist. | Worker reports are bound to one hub at process startup. This channel must be replaceable independently of the running SessionHost. |
| Workload selection and execution | `harw-placement-model` describes fresh worker offers and sandbox dimensions. Runtime cloud placement and local agent, process and compile job owners implement specific admission paths. | Fleet routing needs the corresponding worker-side workload admission, durable attempts and effect reconciliation. Each workload keeps its own existing execution owner and sandbox/approval checks. |
| Central routing | The cloud packages implement selected owner lookup, reports and proof exchanges. | General forwarding returns HTTP 501. General fleet enrollment, session routing and authorization need executable composition. |
| Hub authority | The current owner directory stores per-session execution ownership in a locally locked file. | A movable hub needs its own durable authority generation, handover receipts and worker-side fencing. |
| Android | The phone has a device signer, an outbound Arti client and foreground service support. | Hub candidacy needs an inbound supervised Onion service, separate hub-role credentials, durable fleet state and a VPN-compatible publisher runtime. |

## Connection and identity model

Reuse the public enrollment v1 profile across all clients. Import validates its node ID, exact ML-DSA public key and canonical v3 Onion locator before connecting. Profiles contain public connection information. Local signer handles resolve private credentials through the existing platform key custody.

A shared connector owns the Arti runtime, cancellation and reconnection policy. Each peer connection retains its own authenticated identity, capability negotiation and session state. Session references in fleet operations carry fleet, tenant, pinned worker identity, session ID and expected placement generation. Repeated session IDs on different workers remain distinct.

The stable SDK gains additive, SDK-owned profile, identity, connection and fleet types. The Unix-socket builder and the feature-enabled Onion builder expose the same SessionPort operations. CLI and TUI consume the common connector and the same profile validation.

Onion route selection is explicit. Peer-key replacement requires an owner-approved trust update. Errors distinguish unknown identity, pin mismatch, unavailable peer, expired authority and uncertain operation outcome.

## Fleet roles and routing

A stable fleet ID identifies the enrolled group. Each worker and hub candidate has its own pinned node identity and Onion endpoint. Membership grants specify worker and candidate roles and the tenant scope. Administrative authority is checked on the current authenticated device.

The central hub owns fleet coordination, worker selection and the authoritative placement directory. Workers own session execution, transcripts and jobs. Placement decisions bind the selected worker and current session fence. Worker admission checks the originating client's rights and current fleet authority before a state-changing operation.

The proposed data path uses the hub to resolve and authorize placement, then maintains an authenticated session channel to its pinned execution owner. Worker reports and control exchanges reach the active hub over Onion. This allows an existing worker session channel to continue during a hub handover. Transparent hub relaying, where required, must carry the same checked caller scope and destination pin through its entire path.

Workload dispatch uses the existing agent, process and compile job owners. Each worker checks operation identity, caller and tenant, selected worker instance, immutable inputs where required, sandbox, approvals and durable attempt identity at execution admission. Placement offers describe current capability and reachability; the workload-specific admission path issues the execution authority.

## Explicit hub handover

The fleet stores a separate active-hub generation and a confirmed hub identity. Session owner epochs and placement generations keep their existing meanings.

1. The selected local device prepares its hub-role signer, durable state and inbound Onion service.
2. The SDK submits a unique handover request against the expected current hub identity, generation and membership revision.
3. The authority protocol transfers the fleet's membership, placement, policy and pending-operation records and records the transition durably.
4. Exclusive control authority for the previous hub is fenced before the replacement is declared active. Workers check the current authority on state-changing operations.
5. The replacement establishes its worker channels and receives fresh liveness reports. Each worker exposes whether it has adopted the confirmed hub generation.
6. A disconnected requester queries the same handover request ID to determine its outcome. Repeating an uncertain request preserves its identity.

A worker's SessionHost continues running through the transition. Replacing the worker's hub link retains the worker instance, session owner epoch, transcript cursors and in-flight work.

Each candidate retains its own cryptographic identity. The phone's client role and hub role use separate credentials so the existing independent client/hub/owner proof checks remain meaningful on one physical device.

## Offline takeover decision

The owner has been asked whether hub selection must also succeed when the previous hub is offline.

A cooperative handover can obtain the previous hub's durable surrender and transfer receipt. A takeover during a partition requires an agreed reachable authority or quorum, durable generations and worker-side admission that excludes stale authority. Worker reachability and current authorization must be reported separately. An isolated worker can continue its existing execution while additional control waits for verified authority.

The next design revision will specify the selected takeover mechanism, its deployment prerequisites and recovery behavior. The local OwnerDirectory serializes placement writes on one host. Fleet-wide handover decisions require the selected authority protocol.

## SDK and user interfaces

The SDK exposes verified fleet status, enrolled workers, session placement and an idempotent transfer-to-local operation. Candidate preparation returns a handle bound to the local signer, fleet and reachable Onion service.

CLI management belongs under `harw cloud fleet`. Proposed operations cover status, worker enrollment/list/revocation and `hub use-this-device`. The TUI exposes a fleet/server selector and a local **Use this device as hub** action. An attached session's execution host is displayed alongside the active coordinator.

Android gains a Fleet settings surface with the same status model and explicit local promotion action. Its hub service owns a foreground-service lifecycle and durable state independently of the visible screen. Inbound publication uses the appropriate relay-socket protection when Harw VPN is active.

Hub state distinguishes preparing, waiting for handover, outcome unknown, active and withdrawn. Worker rows distinguish membership from reachability and confirmed hub generation. The UI displays active hub status only after authenticated durable confirmation and local service readiness.

## Implementation order

1. Extract shared profile validation and a reusable authenticated Onion connector with lifecycle ownership and typed errors.
2. Expose Onion connections in the stable SDK and add CLI profile management and source-bound TUI selection/reconnect.
3. Implement fleet membership, placement/control authorization and the selected durable hub-authority protocol.
4. Replace the worker's startup-bound hub channel with a fenced, replaceable connection while preserving local execution.
5. Compose the hub runtime and administration through SDK, CLI and TUI.
6. Add Android hub candidacy, role credentials, supervised publication and foreground-service integration.
7. Complete the cross-entry-point verification and owner-approved rollout.

## Acceptance evidence

Verification follows the touched layers and their normal public entry points. Cargo steps wait for the process-exit event. Diagnosis reads the relevant error once after failure.

- Connect through the public SDK and CLI to two independent Onion workers using their exact enrollment profiles. Exercise equal session IDs and confirm every action reaches its selected owner.
- Demonstrate a long-lived chat through idle periods, file activity, cancellation and reconnect with the shared connector.
- Reject changed keys, revoked membership, wrong tenants, stale placement fences and stale hub authority before admitting state changes.
- Hand over the hub between two devices while a worker session continues. Recover an interrupted handover response using its request ID.
- Verify the chosen offline behavior under old-hub failure, partition, restart and delayed worker reports.
- Verify TUI selection and local promotion against the actual local device while attached to a remote session.
- On Android, verify inbound reachability, VPN socket protection, service lifecycle, process restart, separate role keys and the visible confirmed hub state.

## Source anchors

- Stable SDK connection entry is `harwness-sdk/src/remote.rs` and its `remote` feature in `harwness-sdk/Cargo.toml`.
- Existing CLI connection composition is `harw-cli/src/attach_cmd.rs`.
- Session endpoints, aliases and cursors are in `harw-session-remote/src/conn.rs`, `alias.rs` and `reconnect.rs`.
- Mobile public profile validation is `mobile/rust/src/identity.rs`.
- Normal listener registration and Onion intake are in `harw-node-listener/src/lib.rs`.
- Worker hub composition is `harw-cli/src/session_serve_remote/owner_placement.rs`.
- Session fences, durable ownership and liveness are in `harw-cloud/harw-cloud-gateway/src/route_admission.rs`, `owner_directory.rs` and `owner_liveness.rs`.
- The current generic proxy is `harw-cloud/harw-cloud-gateway/src/proxy.rs`.
- Placement and job integration are in `harw-placement-model/src/lib.rs`, `harw-runtime/src/deployment/cloud_placement.rs`, `harw-runtime/src/agent_job_wiring.rs` and `docs/planning/65-cloud-sessions/CLOUD-WORKLOAD-HANDOFF-GAPS.md`.
- Existing cloud contracts are `docs/planning/65-cloud-sessions/CLOUD-HOME-HUB-PROFILES-V2.md` and `docs/planning/99-cloud-hub-mtls-tor/owner-placement-listener.md`.
