# Onion fleet and movable hub implementation plan

> **For agentic workers:** Use superpowers:subagent-driven-development to implement this plan task by task. Progress and review evidence live in this plan's SDD workspace.

**Goal:** Connect enrolled Harw workers over Onion from the public SDK, CLI, full TUI and Android, and move the active central hub to an enrolled local device while preserving worker execution.

**Architecture:** Reuse the pinned node handshake and SessionPort across a shared profile/connector. Keep execution and session identity at each worker. Add a revisioned fleet authority with cooperative, durable, fenced handover and consistent transfer of coordination state, then expose the same operations through all clients.

**Tech stack:** Rust, Tokio, Arti, TLS and pinned ML-DSA node authentication, Hyper/WebSockets, existing AuthHub and job/session owners, Kotlin/Compose and Android foreground services.

**Spec:** `docs/superpowers/specs/2026-11-30-onion-fleet-and-movable-hub-design.md`

**Source analysis:** `docs/architecture/onion-fleet-bottom-up-analysis-2026-11-30.md`

## Global constraints

- Bei Cargo-Builds und -Tests kein Log-Tailing und keine regelmäßigen Statusabfragen. Auf das Prozessende warten. Erst bei einem Fehler die relevante Fehlermeldung einmal gezielt lesen.
- Preserve existing Unix sockets, direct connection selection, public v1 enrollment JSON and installed client compatibility.
- Onion-only routes must not fall back to direct networking. Identity mismatches, revoked grants and stale authority fail before state-changing admission.
- Persist independent device, hub-role and execution-owner identities. Private keys remain with their custodians and use existing signing abstractions.
- Keep session placement generations, worker owner epochs, fleet hub generations and job leases distinct.
- Preserve worker processes, sessions, transcripts, cursor positions and accepted jobs during coordinator handover.
- Scope profiles, operation IDs, sessions, receipts and authority by fleet, tenant and exact source as applicable.
- Cooperatively transfer to reachable prepared candidates. An unavailable old hub does not authorize offline takeover.
- Give uncertain operations stable IDs and durable outcome lookup. Never blindly replay a possibly executed mutation.
- Android hub authority is owned by a supervised foreground service, independently of visible screens and client auto-connect preferences.
- Root Cloud Files remain Owner-only. Reuse existing caller and tenant authorization at each integration boundary.
- Work on `feature/onion-sdk-hub` in the existing isolated worktree. No production service restart or release publication as part of intermediate tasks.
- Implementers do not spawn agents. The controller dispatches implementation and review, sequentially for mutation tasks.
- Run focused tests during iteration, with one appropriate affected-suite check before task completion. Do not repeatedly run broad suites.

## Review focus

1. A successful HTTP upgrade keeps the actual authenticated stream alive after the HTTP handler exits. Capacity follows actual I/O. Connection-bound proof witnesses retain their documented invalidation boundary, including intentional invalidation on upgrade.
2. A dropped connection with unread frames must replay from application-consumed progress, including equal session IDs on different workers.
3. A lost acknowledgment must resolve the original request, including client restart, payload mismatch and simultaneous retry.
4. A candidate crash, response loss or competing promotion must never produce two accepted active coordinators.
5. A frontend attached to a remote worker must promote the device actually running that frontend, with an independent ready incoming hub service.

## File responsibilities and boundaries

- `harw-node-transport/src/server.rs` and a focused internal I/O guard module own authenticated stream lifetime and connection capacity.
- `harw-session-remote/src/profile.rs`, `connector.rs` and `reconnect.rs` own validated public targets, route policy, client runtime ownership, failures and recovery.
- `harwness-sdk/src/remote.rs` and focused `remote/` modules expose SDK-owned public types and source-bound handles.
- `harw-cli/src/attach_cmd.rs`, profile commands and `gateway_control_cmd.rs` compose the common connector with AuthHub signing.
- `harw-tui` owns display and interaction over SessionPort and the public fleet client, with no independent authority store.
- A focused fleet core, placed beside existing cloud crates, owns revisioned membership, authority records, durable handover receipts and transfer validation. Reuse NetSec/DeviceRegistry trust and tenant decisions.
- Gateway/listener modules own authenticated fleet HTTP admission and actual runtime composition. Worker hub links remain separate from SessionHost/job ownership.
- Existing runtime/job owners retain workload-specific execution admission, stable attempts, approval and reconciliation.
- Mobile Rust owns portable hub composition and Kotlin owns role persistence, foreground lifecycle and UI.
- Packaging declares supported features and acceptance verifies the actual shipped public entry points.

### Task 1: Keep node transport capacity through upgraded I/O lifetime

**Files:** `harw-node-transport/src/server.rs`, a focused private I/O guard module if needed, `harw-node-transport/tests/upgrade_loopback.rs` and stream-intake coverage.

**Interfaces:** Preserve existing `NodeTransportServer` public signatures. Both TCP `serve_upgradable` and generic `serve_upgradable_io` must retain capacity until upgraded I/O is dropped. Existing connection-bound proof liveness must be checked for the same lifetime issue.

- [x] Add a failing behavioral regression using `max_connections = 1`, a live authenticated upgraded connection and a second connection attempt. Prove the first stream remains usable during refusal and capacity becomes available after it closes.
- [x] Cover generic established I/O as well as TCP, split upgraded handles and dropped/aborted handlers. Exercise an existing connection-bound witness if the HTTP upgrade currently invalidates it.
- [x] Implement lifetime ownership in the real socket path, including handshake failures and cancellation. Avoid changing wire protocol or spawning an unbounded waiter per stream.
- [x] Run `cargo test -p harw-node-transport --test upgrade_loopback` and any focused stream/witness tests touched by the implementation. Record RED and GREEN evidence, self-review, commit.

### Task 2: Shared validated profile and authenticated Onion connector

**Files:** `harw-session-remote/src/profile.rs`, `connector.rs`, `lib.rs`, `Cargo.toml`, `harw-cli/src/attach_cmd.rs`, `gateway_control_cmd.rs`, `harw-node-transport/src/identity.rs` for read-only exact-pin consistency, public-profile tests.

**Interfaces:** Add `ConnectionProfile` as the validated public v1 node profile, `RoutePolicy`, `ConnectStage`, `ConnectFailure`, `OnionConnector` with reusable Arti ownership and a connection wrapper retaining its runtime. Constructors accept the existing local signing and peer-verification abstractions. Expose a connector operation producing `RemoteConnection`; final signatures must be recorded in the ledger for downstream tasks.

- [x] Test normalization and validation for exact node ID, ML-DSA key length, Onion v3 host/port, explicit direct address, conflicting endpoints and profile limits. Preserve exported v1 JSON compatibility.
- [x] Test two independently selected peers, route-policy enforcement, pin mismatch classification, cancellation and retention of runtime ownership after builder drop.
- [x] Reuse existing Arti and TLS/node/session composition. Keep one Arti client per connector storage/network context, with per-target and Session/Files purpose isolation.
- [x] Replace duplicated CLI attachment and gateway-control connection composition with the common connector while preserving profile-scoped pins and AuthHub custody.
- [x] Run focused profile/connector tests and compile the affected CLI feature paths once. Commit and record exported signatures.

### Task 3: Stable public SDK Onion entry and source-bound handles

**Files:** `harwness-sdk/Cargo.toml`, `src/remote.rs`, focused public profile/credential modules, `src/error.rs`, SDK integration tests/examples, `harw/Cargo.toml`, `harw/src/lib.rs` where facade reexports are appropriate.

**Interfaces:** Extend `RemoteBuilder` additively to choose a validated Onion target plus SDK-owned signer configuration. Expose SDK-owned connection stage and failure types. Bind sessions and observations to exact source identity. Preserve `.socket(...).connect()`.

- [x] Add public-consumer tests for profile import, malformed pins, explicit route selection and source isolation with equal session IDs.
- [x] Add optional `onion` feature, retain SDK semver boundary and avoid exposing internal `harw-*` types without `unstable-internals`.
- [x] Wire the builder to Task 2's connector and implement source-bound session references. Add an additive feature-gated facade entry if promised by existing facade conventions.
- [x] Verify existing Unix remote tests and an external-style Onion consumer fixture. Include two independently authenticated sources and terminal pin errors. Commit.

Task 3 source and focused corrections through 233d994e have a clean independent review. Actual positive Tor execution remains a final integration gate; its public fixture was compiled and explicitly ignored. Automatic redial and durable scope/recovery remain Task4.

### Task 4: Actual reconnect, consumed cursors and durable operation outcomes

**Files:** `harw-session-remote/src/{conn,reconnect,port}.rs`, `harw-protocol/src/session_wire.rs`, relevant session-client/host receipt modules, `harwness-sdk/src/remote.rs`, focused tests.

**Interfaces:** A connection manager retains exact authenticated source/tenant and cancels redial explicitly. Resume progress records application-consumed/applied cursors per source and session. Mutations carry stable IDs and expose outcome lookup where replay is unsafe.

- [ ] Demonstrate connection loss with unread frames, revocation during backoff, caller cancellation and independent peers. Assert no missing events or cross-source cursor reuse.
- [ ] Add a real redial/hello/resubscribe path with bounded backoff and terminal identity/authority failures. Keep old transport teardown scoped to its peer.
- [ ] Add durable create/submit/control receipt semantics where current specialized receipts leave gaps. Bind repeated IDs to source and payload; return conflict for changed payloads.
- [ ] Test lost acknowledgment after commit, client restart and duplicate retries. Resolve original attempts and expose unknown external outcomes explicitly. Update SDK recovery and run affected session tests. Commit.

### Task 5: CLI profile management and full TUI remote backend

**Files:** CLI grammar/dispatch and profile command module, `harw-tui` entry/runtime/attach and selection modules, CLI/TUI tests and docs.

**Interfaces:** `harw cloud fleet` is the fleet namespace. Profile import/list/select/forget uses existing alias/trust stores and validated public profiles. The full TUI obtains sessions through a selected remote SessionPort and the same connector/manager as SDK and CLI.

- [ ] Test command parsing, trust conflict on replacement, no direct fallback and profile-scoped selection.
- [ ] Add profile management and clear route/peer/recovery diagnostics without exposing private keys or full secret endpoints in unrelated logs.
- [ ] Integrate actual remote sessions into the rich TUI with worker/session picker, explicit New Session, execution-source display and independent failure state.
- [ ] Test selecting two sources with equal session IDs, read-only discovery and reconnect. Preserve ordinary local entry behavior and standalone attach compatibility. Commit.

### Task 6: Onion-only logical listener lifecycle and supervised hub publisher

**Files:** `harw-node-listener/src/lib.rs` and lifecycle tests, `harw-cli/src/session_listener.rs`, `owner_hub.rs`, cloud gateway `owner_placement_listener.rs`.

**Interfaces:** Logical registration/admission is independent of TCP bind. Incoming Onion provenance is preserved through APIs promising Onion-only admission. A publisher becomes ready after pre-launch identity verification and supervised service health.

- [ ] Add Onion-only start/disable/revoke/shutdown tests, plus rejection of a wrong publisher identity before service activation.
- [ ] Reuse ordinary gateway supervision for hub publication, passing expected locator into startup. Withdrawal cancels recovery and active streams according to existing policy.
- [ ] Verify connection-bound proofs use established authenticated Onion intake where required. Keep generic transports available for endpoints whose policy permits them.
- [ ] Run focused listener/publisher suites, record readiness and recovery behavior, commit.

### Task 7: Revisioned fleet membership and authenticated status

**Files:** focused fleet core crate/module, workspace manifests, NetSec/registry adapters, fleet tests, gateway fleet routes.

**Interfaces:** Versioned `FleetId`, membership revision, enrolled worker/client/hub-candidate grants, exact key/endpoint bindings and tenant scope. `FleetSnapshot` separates membership, reachability, service readiness and accepted hub generation.

- [ ] Test invite/approval/enrollment, role eligibility, tenant separation, replayed revisions, rotation and revocation. Reuse existing membership verification and avoid a second unrelated trust authority.
- [ ] Implement durable atomic membership changes and authenticated snapshot reads. Existing active registry entries remain enrollment evidence only.
- [ ] Add worker-side admission adapters using current grants and verified caller identity.
- [ ] Verify restart persistence, rejected stale/revoked grants and status evidence freshness. Commit.

### Task 8: Durable cooperative hub authority and consistent state transfer

**Files:** fleet authority/receipt/snapshot modules, gateway fleet transition routes and tests.

**Interfaces:** Separate `HubGeneration`, expected old hub/generation/membership revision, prepared candidate binding and stable handover request ID with payload hash. Receipt lookup returns pending, committed, rejected or outcome unknown with durable evidence.

- [ ] Write crash/retry tests for each durable transition boundary, simultaneous candidates, payload mismatch, stale expected generation and lost final response.
- [ ] Implement prepare, old-hub durable surrender, versioned consistent snapshot/deltas, atomic candidate import and committed receipt. Persist highest accepted generation and prevent old snapshot replay.
- [ ] Transfer membership/revocations, policy, placements and pending/completed operation receipts; retain private keys and execution state at original custodians.
- [ ] Fail closed for unavailable old authority and report the resulting availability state. Verify at most one accepted coordinator under duplicate requests and crashes. Commit.

### Task 9: Replaceable worker hub channel and stale-control fencing

**Files:** `harw-cli/src/session_serve_remote/owner_placement.rs`, fleet worker runtime/admission adapters and report paths, worker continuity tests.

**Interfaces:** Authenticated committed handover replaces hub channels atomically, persists maximum accepted hub generation and keeps SessionHost/process/job owners alive. Every exclusive fleet-control path checks authority and originating caller scope.

- [ ] Test switching hubs during a running session and job, delayed old-hub commands/reports, reconnect and worker restart.
- [ ] Replace startup-fixed hub composition with a supervised role-channel owner. Preserve worker instance, owner epoch, transcript cursor and accepted job attempts.
- [ ] Require worker adoption acknowledgment before reporting effective authority for that worker. Surface lagging/unreachable workers separately.
- [ ] Verify stale/revoked authority rejection and continued worker execution, commit.

### Task 10: Central placement/session routing and real workload dispatch

**Files:** gateway fleet/session routing, placement/runtime adapters, existing agent/process/compile job owners, end-to-end worker fixtures.

**Interfaces:** Hub resolves authorized placement, client connects to exact pinned execution owner. Session references include fleet, tenant, worker, session and placement fence. Typed workload requests bind stable attempt, immutable inputs, worker instance, sandbox, budgets and approvals.

- [ ] Exercise list/create/resolve/attach/control through hub placement with two real workers and equal session IDs.
- [ ] Wire each advertised workload to its actual local admission/execution owner. Persist acceptance/result lookup and reconcile the existing attempt after response loss or handover.
- [ ] Test wrong tenant, changed input, stale offers/instances/fences, absent approvals and duplicate attempts.
- [ ] Demonstrate actual successful agent, process and supported compile execution through central routing. Advertise only runnable lanes with enforced admission. Commit.

### Task 11: Fleet SDK, CLI and TUI control surfaces

**Files:** public SDK fleet module, CLI `cloud fleet` dispatch, rich TUI fleet UI, examples and frontend tests.

**Interfaces:** All clients use the same verified snapshot, candidate preparation, handover request and outcome lookup. `hub use-this-device` prepares the process's actual local host, independently of the selected remote execution worker.

- [ ] Add public tests for enrolled worker discovery, placement, candidate readiness and idempotent transfer readback.
- [ ] Implement status/worker enrollment/list/revoke and local hub promotion in CLI and TUI. Display pending/unknown/active/withdrawn and per-worker adoption accurately.
- [ ] Test remote attachment plus local promotion, interrupted responses and candidate startup failure. Show candidate identity before initiating transfer.
- [ ] Run public SDK, CLI grammar/command and TUI interaction fixtures against the same multi-node topology. Commit.

### Task 12: Portable Android hub runtime, keys and protected publication

**Files:** mobile Rust hub module/features/bridge, persistent role storage, portable publisher runtime, Kotlin keystore/bridge adapters.

**Interfaces:** A separately enrolled hub-role identity, durable Onion service and fleet store; start/readiness/status/withdraw/recover bridge using the same fleet core as desktop. Protect publisher relay sockets when Harw VPN is active.

- [ ] Test distinct device/hub/owner keys, durable restart, revoked role and key-loss handling.
- [ ] Compose portable inbound authenticated hub publication and role authority on Android. Keep private role seed under platform custody and ensure no-backup state handling matches existing credentials.
- [ ] Implement protected relay networking and route changes for inbound service, separate from the outbound session dialer. Bind ordinary Android network callbacks and native dial attempts to a network generation; cancel stale/lost-network attempts without discarding unrelated peer connections. Preserve typed stage/failure information across the bridge.
- [ ] Verify mobile Rust feature/bridge paths and independent inbound authenticated worker fixture, with VPN routing adapters exercised. Commit.

### Task 13: Android foreground lifecycle and Fleet UI

**Files:** Android role foreground service, manifest/service declarations, role state store, Settings/Fleet Compose screen and navigation, lifecycle/UI tests.

**Interfaces:** Service owns hub runtime independently of chat auto-connect and visible screen. Fleet UI consumes the common verified state and exposes local promotion/withdrawal and outcome recovery.

- [ ] Test backgrounding, process recreation, explicit withdrawal, denied service startup and persisted uncertain transition.
- [ ] Implement service notification and restart/recovery behavior with confirmed role readiness. Scope open sessions, routes and notifications to execution workers.
- [ ] Fix existing backup recovery gaps before shipping the mobile changes. Apply divergent-history assignment filtering even when no current chat-uias.json exists. Preserve local original-file attachment bytes/manifests needed by restored chats within the encrypted backup's explicit bounds, or reject an incomplete backup with an actionable result. Keep private role credentials and vault data excluded. Test fresh-install restore, conflicting local history with absent assignments, attachment round-trip, limits and older backup compatibility.
- [ ] Add Fleet UI for workers, active hub, local candidacy and per-worker adoption, using existing design components.
- [ ] Verify Android build and connected-device behavior when a device is available. Record physical verification separately from emulator/static evidence. Commit.

### Task 14: Product feature profiles and public end-to-end acceptance

**Files:** `.github/workflows/release.yml`, `Makefile` release recipes, CLI/SDK/mobile feature manifests, deployment/user docs, multi-node acceptance fixtures and examples.

**Interfaces:** Packaged client/worker/hub products expose declared Onion capabilities on supported targets. Diagnostics identify actual version, peer, route and confirmed authority without disclosing credentials.

- [ ] Select correct target features in release builds and test the actual packaged binary's supported commands.
- [ ] Ship the Linux harw-cloud-files administration helper through make install, release package staging, bundle verification and binary/source installation. Verify the packaged Cloud Files administration entry point and preserve supported older archive compatibility. Include the helper in build, update and rollback contracts where applicable.
- [ ] Run a topology containing current hub, two independent workers and second candidate through public SDK, CLI and TUI. Include Android candidate lifecycle and inbound networking in the mobile milestone.
- [ ] Cover identity change, tenant/revocation, unread events, lost acknowledgments, actual workloads, handover during execution and crash recovery. Verify Owner-only root files remain enforced.
- [ ] Complete branch review, exact change validation and usage/recovery documentation. Build/sign release artifacts only after implementation acceptance and preserve the established OTA channel/signing identity for the authorized rollout.

## Completion audit

Keep every task open until its implementation, relevant public entry point and acceptance evidence are verified. The analysis report remains the scope checklist. Foundational commits alone do not complete the fleet, Android or movable-hub objective. Record unresolved deployment or physical-device checks explicitly and keep the goal active until required evidence exists.
