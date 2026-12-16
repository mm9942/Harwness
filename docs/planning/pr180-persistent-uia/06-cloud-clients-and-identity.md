# 06 — Cloud-wide personal UIA: shared identity, protocol and clients

Status: PROPOSED. Builds on 02/03 and 05. No new public listener or cross-device identity implementation claimed. Inspected #180 b8ebdd4c; #179 bd234d17 mobile sources where relevant.

## C0. Verified foundation and gaps

| Surface | Existing source | Delta |
| --- | --- | --- |
| DSL / local CLI | harw-cli/src/uia_bootstrap.rs, cli/uia.rs, examples/agents/uia-mia; role uia.md | Existing explicit creation/activation and native build. CLI currently UiaAction::New only; add cloud binding and personal chat commands without changing ordinary local TUI. |
| Local runtime | harw-runtime/src/assembly.rs resolve_active_uia; harw-local-host/src/lib.rs | Tui/OneShot UIA resolution, SessionHost different entry. Explicit persistent UIA entry and service composition needed. |
| Device & user identity | harw-session-host/src/membership.rs; harw-cli/src/admin/membership.rs | VerifiedUserMembership binds user_id, tenant, device, node, key fingerprint, issue revision. Local registry evidence, not bearer token or authority across hubs. Build on exact revalidation, not username or admin login. |
| Shared room | harw-session-host/src/cloud_assistant/shared.rs | Separate opt-in clean room bound to verified tenant-local user, exact device proofs and join approval, no legacy room fallback. Use this admission pattern, not room content/privileges. |
| Legacy Cloud Assistant | docs/setup/cloud-assistant.md, harw-session-host/src/cloud_assistant.rs | Explicit provider, bounded completed text turns and device-scoped encryption; docs describe legacy lack of account above devices, later shared room adds local membership. No tools/jobs, not a general streaming personal service. |
| Cloud placement | harw-cloud/harw-cloud-gateway/src/owner_directory.rs | Durable single Root-Hub generation authority for session owner fences, not auth or general location cache. Reuse concept and reviewed mechanism where applicable; assistant owner mapping is new domain, not a reinterpretation of SessionId. |
| Session transport | harw-protocol/src/session_port.rs, harw-session-remote/src/port.rs, harwness-sdk/src/remote.rs | Existing authenticated ports, replay/cursor, idempotency, job overview. SDK send assumes one active sender and docs note loss ends send; multi-client personal chat must explicitly test reconnect/concurrent input, not assume parity. |
| Web | harw-web/src/router.rs, identity.rs, harw-cli/src/web.rs | Registry-only OperationMeta routes, SO_PEERCRED/SecurityHub, explicit web start. Remote browser identity not established by local bridge UID alone. |
| Web UI | webui/app/(chat)/chat/_lib/chatOperations.ts; webui/lib/generated/operations.ts; webui/lib/sse.ts | Master/session UI already exists. Header comment about empty registry is stale: generated routes have real operations, but master chat history/send are not declared in inspected generated list. SSE currently operation-completed/heartbeat + gap detection, not a scoped durable chat stream. |
| Android | mobile/rust/src/core/cloud_assistant.rs, mobile/rust/src/uia.rs; #179 HarwConnection, HarwConnectionService, CloudAssistantScreen | Existing FFI, model discovery, room UI, exact target/generation checks and service notifications. Reuse presentation/transport seams; no Kotlin inference/scheduler. |

## C1. Stable identity across all connected devices

A device enrolled in cloud is not automatically authorized for every assistant. An owner creates a persistent instance explicitly, bound to verified tenant-local user identity at a designated authority and an enrolled coordinator. The user sees the same assistant identity on each approved device, not one instance per connection/server. Existing VerifiedUserMembership is trusted evidence only for the mounted local registry. Federation must either query that authoritative membership on the pinned path or use a short-lived, explicitly audience/scope/epoch-bound assertion verified by the coordinator. Do not accept a same-named user on another gateway, a caller JSON user ID, an admin tier, or a stale directory row as proof. Bind issuer/trust root, tenant, stable user, device/node/key and membership revision, current assistant grant revision and coordinator epoch. Separate human device membership, human operator approval and UIA service agent principal.

Proposed discovery entry: assistant instance identifier, safe display metadata, coordinator node/pinned route reference, config revision, availability and feature set. Only return authorized rows. Locator rotates without changing instance identity; use existing signed client/Hub successor proof/cutover, no silent network fallback. Status Hub is observation-only, cannot submit messages or approve. Remote peer access uses authenticated Client plane; inter-agent result/dispatch uses existing role/agent admissions and typed purpose-specific channels. Do not tunnel arbitrary assistant commands on internal sealed-child endpoints. A local CLI using Unix credentials must map to exact same owner through trusted policy, not imply remote membership. Browser bridge maps authenticated web login/session to explicit user/device grant at server; it does not gain access merely by running as a local Unix user. Require CSRF protection, origin check, short-lived secure session cookie, reauth for grant/config/approval, no provider keys or reusable node private key in browser JS. No exposure of local socket, no raw remote browser connection to an unpinned Onion route.

V1 coordinator fixed per assistant, preferably always-on host rather than phone. Cloud-connected device may be client and/or separately authorized worker. Offline home: display last verified state and drafts only; do not start a second coordinator. Explicit future migration: stop new writes, export authenticated state checkpoint and key custody under owner authorization, transfer epoch/fence, target validates sealed snapshot/references, revoke old authority before accepting new writes; lost handover remains blocked unless verified fencing/quorum. No automatic multi-primary or HA claim. Root-Hub directory may advertise location; it never replaces direct owner proof/grants. Account/device revocation invalidates streams, pending authority and sensitive caches; already-admitted jobs follow explicit cancel/revocation policy and owner receipts. Removing one device must not silently delete owner assistant or other devices' access.

## C2. Shared Rust domain and composition boundaries

First implement existing crate modules, then extract only if dependency graph demands.
- harw-types: reusable typed IDs only where truly shared; assistant-specific state not in generic foundation.
- harw-protocol: optional negotiated PersistentUiaV1 vocabulary and narrow port; request/receipt/version types, no Tokio/transport/business logic; prefer separate AssistantPort over widening SessionPort if it avoids incompatible implementers. Existing cloud_assistant_* RPCs continue unchanged.
- harw-session-host: authenticated ingress/connection grant validation, attachment/replay/arbitration, typed service port; do not add harw-runtime reverse dependency (manifest currently has protocol/store/job-core, not runtime). Inject coordinator trait/service from composition. Existing session store remains transcript/job owner; additional assistant instance metadata, event/outbox adapter at application layer. No private room store used as universal transcript.
- harw-runtime: RuntimeSpec purpose and explicit role resolution, context/policy/role routing, durable action/turn adapter; depends on core/ops/plan/memory/knowledge, not UI/client. harw-cli gateway/local-host compose service on selected profile and own process lifecycle. Audit exact feature combinations and all EntryKind matches. Safe Rust baseline, no new privileged DoD dependency.
- harw-session-remote: authenticated port adapter, negotiated feature, bounded stream/reattach and exact message receipt reconciliation; harwness-sdk wraps typed Rust API for all client callers. Shared projection/read model in Rust, no policy in TypeScript/Kotlin.
- harw-ops: typed operations with metadata and approval policy. CLI/TUI, Web adapters reference same domain service, not duplicate mutation logic. WebRuntime uses existing registry and identity enforcement; bridge invokes authenticated coordinator. Android UniFFI exports same model and service client.
- harw-cloud: enrollment, location/routing and transport, not memory/task/agent semantics. No new dependency from generic harw-job-core or Warden to assistant.

Proposed port operations (illustrative names, validate against method/registry tables; a single semantic implementation for each):
| Operation | Typed inputs and result | Authority |
| --- | --- | --- |
| assistant.instances / status | bounded cursor / instance, availability, feature, config revision | verified owner/read grant |
| assistant.attach / history | instance/thread, cursor+epoch, max records; snapshot, frame stream, replay gap | conversation read |
| assistant.submit / receipt | client message ID, expected revision, body or attachment ref; durable receipt/state | conversation send; not execution grant |
| assistant.config.get / set | revision CAS, definition/provider/model/effort, policy and limits; effective config | separate configure grant, step-up for sensitive delta |
| assistant.watch / activity / inbox | source ref, condition, cursor, activity IDs, freshness | observe, scoped task/approval metadata |
| assistant.task.list / action | exact goal/work ref, revision, request ID; links to existing store transition | separate steer/delegate/cancel; existing human approval |
| assistant.memory.list / propose / correct / forget | scoped record/ref, revision, source and outcome | owner, personal-memory scope; no raw admin search |
| assistant.device.grant / revoke | exact device membership proof, assistant cap set, expiry, revision | explicit owner step-up |
| assistant.trigger.list / set / cancel | schedule or event condition, timezone/limits and CAS | owner standing policy or exact approved trigger |

Separate user message, assistant response, lifecycle event, task update and approval events in durable journal. Proposed envelope: schema version, instance/thread, stream epoch+sequence, event ID, cause/message/goal refs, committed time, payload kind and visibility scope; authorization enforced before delivery. Token deltas are transient, snapshot/replay includes durable user-facing output, no provider chain-of-thought. ACK/dedupe idempotently; bounded frame size/page/queue, unknown kinds neutral, lag -> authorized resync. Do not leak count or titles of hidden events via global cursors; use viewer-scoped projection/opaque cursor or explicit verified visibility gaps. Read-only attachment does not hold a session writer lease.

Web methods through Surface::Web and generated WEB_ROUTES (cargo xtask webui types --check). Existing /events stream is not sufficient for assistant transcripts; implement authenticated assistant-scoped streaming/replay behind reviewed web adapter or use bounded cursor polling as first slice. GET/query vs POST input contract must fit current web adapter; extend typed route/result schema deliberately where current OpOutput text-only surface is insufficient. No arbitrary raw fetch, untyped path or generic remote operation invocation.

## C3. CLI and TUI

Keep normal harw chat and local coding workflow. Proposed command grammar (not implemented):
    harw uia list --cloud
    harw uia connect --instance <id>
    harw assistant chat
    harw assistant send --stdin
    harw assistant status
    harw assistant activity --follow
    harw assistant tasks
    harw assistant watch --session <scoped-ref>
    harw assistant model set --provider <id> --model <id> --effort <level>
    harw assistant pause
    harw assistant memory review
Use existing remote-profile selection and authenticated transport. Exact coordinator explicitly selected and cached as authorized ref, never a global auto connect. Commands with sensitive text stdin, redacted logs/history, typed JSON option for automation; no secrets on command line. Existing gateway control assistant history/send remains legacy room API; no alias that silently changes semantics. TUI add persistent Assistant pane or selectable workspace surface, separate ordinary chat sessions, same durable conversation and background activity/approval inbox. Command completion and help reflect negotiated capabilities. TUI PTY parity, reconnect and context-prompt tests.

## C4. Android / future apps

Assistant becomes natural landing chat (if configured/authorized), not just monitoring; Chat, Activity, Tasks, Monitor, Memory and Settings are drill-down surfaces. Avatar/name/presentation and model/provider state originate from effective instance config. Show background work as compact progress or completion linked to real work. Reply/attachment/picker reuses existing Compose chat, route generations and HarwConnectionService; use native Rust projection/UniFFI, no second state machine. Existing PIN/biometric/private room/library stay separate; explicit import with preview and scope, never auto copy. Support selected text/images/files via bounded authorized artifact references, provider capability check, optional later multimodal adapter. No background Android service requirement for hosted thinking; service reconnects and receives notifications when OS permits. Push opaque wake id + scoped link, fetch current authorized payload on open, redact lock-screen text by default. Local-only assistant mode remains available even without cloud.

## C5. Web UI

Reuse existing master ChatView route and composer/turn list, session chat stays separate. Bind master chat to explicit AssistantInstanceId/thread in route and server-verified membership; use generated operations for history/send/config/activity/watch/memory/tasks. Add Assistant navigation, compact background activity, model picker, Inbox and reconnect indicator. Never treat missing route as success: show unsupported or not connected, no fake frontend data. Authentication bridge design must be verified before exposing remote Web; local Unix-socket web is not proof of cloud browser parity. No credentials in browser storage, user selects encrypted cache behavior; logout/revoke clears sensitive local state. Same normalized events/order/revision as native client.

## C6. Cross-device state and deployment
One authoritative state root per instance: transcript in session store, goal/plan/job stores as existing, personal knowledge and settings scoped and encrypted, trigger and outbox records atomic/replayable. Never store duplicate canonical copies in each client. Derive indices/projections; crash between stores uses durable intent/receipt outbox and reconciliation rather than pretending cross-file atomicity. Use reviewed authenticated storage and key custody from existing Harw/CryptGuard integration; verify format, nonce/key lifecycle, backups/rollback protection and threat model before release. Existing room key and private vault not reused implicitly. Encryption at rest/transport is not E2E from inference provider; show data destination, provider receives approved context only. No raw private transcript in telemetry. Export/import only explicit, owner-verified, scoped and versioned; do not bulk copy legacy chat histories.

One shared API contract and conformance fixtures for in-process, Unix/CLI, authenticated Onion remote, Android UniFFI, Web operation adapter. Old client/server feature mismatch disables new feature, never falls back to another room. Rolling update order coordinator/gateway feature off -> migrations validated -> client/SDK update -> opt-in -> exercise -> enable. Mixed version testing, rollback from consistent encrypted backup plus source/authority revision floor; no stale snapshot becoming live writer.

## C7. Acceptance matrix
- Three enrolled devices across CLI, APK, Web attach to same instance, send in sequence and concurrently; exact same durable order, no duplicate IDs/jobs, switch device with stream active, reconnect from cursor.
- Same username in another tenant/registry, unenrolled peer, revoked membership/key, forged payload user/assistant ID, stale epoch and wrong pin all refused. Authorized user on different server discovers same coordinator, not auto-provision. No admin bypass.
- Phone force-stop and laptop exit while server job runs, later Web opens correct activity and user-visible result. Disconnect one client does not stop assistant. Coordinator unavailable does not spawn a replica.
- Signed Onion cutover reattaches correct instance; stale Hub cannot authorize mutation; exact receipt resolves lost acknowledgment. Other sessions/terminal unaffected.
- Model, personality revision, memory setting, watch and quiet hours changed on one client visible on others; CAS conflict handled, no silent provider switch.
- Web generated route gate, real authenticated bridge, CSRF, scope isolation and logout tested; Android real Tor/rotation/notification deep link/upgrade; CLI PTY and SDK integration. No declaration of full parity based on UI mock or unit tests alone.
