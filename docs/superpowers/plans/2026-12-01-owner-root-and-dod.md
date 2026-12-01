# Owner host execution and DoD services implementation plan

> **For agentic workers:** Use superpowers:subagent-driven-development. ROOT alone runs Cargo, native tests, builds, host mutations and rollout. Workers edit only their isolated source checkout.

**Goal:** Make the selected gateway-mobile Commands/Terminal source actually usable by the exact Owner phone, including the requested /root access, and complete the separate DoD owner service setup.

**Architecture:** Add an explicit default-off owner_host execution scope without relaxing ordinary isolated profiles. Authenticate current human Owner plus the exact device/key-bound grant on the existing Onion routes. Keep DoD owner processing in a separate unprivileged process through a private authenticated local protocol; gateway identity and phone pins remain unchanged.

**Tech stack:** Existing Rust/rustix Linux process and PTY/cgroup/trampoline stack, existing authenticated node WebSockets and serde metadata, systemd, existing Sentinel producer.

**Spec:** ../specs/2026-12-01-owner-root-and-dod-design.md. The operator repeatedly requested Owner for Commands, Shell and terminal source, explicitly /root, and supplied both unavailable-service screenshots. Continue the requested server wiring; do not ask for Owner confirmation again.

## Global constraints

- Exact phone node/device phone-efce17fa6e840442e9c895ba3a853990; tenant mobile; target gateway-mobile. Resolve its current complete key fingerprint from the trusted registry.
- No global tier raise, generic root fallback, agent access, model approval bypass, or silent change of isolated execution semantics.
- Do not cap model/Harw output. Stream terminal/command bytes through existing bounded transport backpressure and truthful gap reporting.
- No Cargo log tailing or regular status queries. Wait for process completion; read the relevant error once on failure.
- Source workers run no Cargo/tests/builds, no host/config/process/tmux/network mutations, no nested agents. Each first submits a test-only commit; ROOT runs the RED gate against the unchanged implementation, then permits implementation.
- Preserve keys, existing Onion identity, profiles, telemetry and receipts. Build only changed components and required meaningful checks. No workspace-wide repetition.

## Review focus

1. Root host execution is opt-in and denied to an Owner without the separate grant, other devices, agents and stale keys.
2. Profile review cannot change from isolated to host execution under the same reviewed identity.
3. Revocation/disconnect/restart has explicit commit ordering and truthful unknown outcomes, without killing unrelated host processes.
4. An unavailable private DoD service cannot silently fall back to a root local owner or report healthy/answer-ready.
5. The deployed phone must receive real ready profiles, and actual PTY/command/DoD roundtrips must be distinguished from successful compilation.

## Task 1 — Explicit Owner host execution

**Owner:** Sol source agent A. Own harw-terminal/, harw-job-exec/ and harw-node-listener/{terminal,operator_command}.rs and their focused tests. No harw-cli or harw-runtime edits.

**Interfaces:** Optional protected configuration field execution_scope, snake-case isolated (default) or owner_host. Export a small ExecutionScope type where appropriate. TerminalService::requires_owner() and OperatorCommandService::requires_owner() inform admission. Existing public service methods and mobile wire remain compatible if they honestly expose root scope; otherwise report the necessary protocol/client change before choosing a fallback.

- [ ] Write existing-API JSON configuration tests that fail because explicit Owner host configuration is currently rejected. Submit test-only commit to ROOT; pause production edits for RED.
- [ ] Implement a distinct owner_host launch path with explicit root-owned startup configuration and host cwd /root, leaving isolated UID/Landlock/workspace behavior unchanged. Reuse trusted PTY/cgroup/trampoline/custody machinery where appropriate. Host cleanup never drains /root or unrelated files/processes.
- [ ] Enforce current human Owner on both routes and all currentness callbacks; maintain exact independent grants, key pins, profile binding, cancellation and receipt recovery.
- [ ] Add targeted negative authority/profile-swap tests and Root host execution smoke cases. Publish config schema and needed binary names early to the deployment worker.
- [ ] ROOT runs focused tests and a disposable /root file roundtrip before any production activation.

## Task 2 — Separate nonroot DoD owner

**Owner:** Sol source agent B. Own harw-runtime DoD owner/proxy/service code plus harw-cli runtime_gateway, gateway, session_listener, session_serve_remote and dod_session_view glue and their tests. No harw-terminal/job-exec edits.

**Interfaces:** A public DoD owner handle abstracts existing local Arc<DodWatch> and an explicit private remote owner. HARW_DOD_OWNER_CONFIG selects a protected client configuration; absence preserves current behavior. A harw-dod-owner service entry point runs under its distinct nonroot UID, independent from a full gateway/default provider. Publish config schemas and binary placement early.

- [ ] Add an existing mount_dod_watch API regression: explicitly requested malformed remote owner configuration must fail, rather than silently mount nothing. Submit test-only commit; await ROOT RED.
- [ ] Add private bounded typed IPC with canonical protected socket paths and exact peer UID checks, distinct Sentinel/owner accounts and protected installed state. No root-owned dispatcher fallback.
- [ ] Preserve snapshots/inbox/history/answers and durable receipt semantics. Implement a generation-bound prepare/commit authority lease and a defined durable decision/reconciliation boundary; do not rely on an uncoordinated bool callback immediately before a cross-process mutation.
- [ ] Provide the private authority callback/coordinator integration needed to revalidate current enrolled Owner, exact pins, read/answer grants, operation identity and disconnect before the decision. Refuse unavailable/ambiguous service readiness.
- [ ] Notify is the initial explicit mode. Its lack of new answerable tickets stays visible. Validate answers through a separately configured isolated triage fixture; do not claim a live phone answer without a real ticket.
- [ ] Add focused real Unix-process peer/IPC/restart/authority tests. ROOT runs targeted tests and matching actual producer/service checks.

## Task 3 — Deployment preparation and Sentinel upgrade

**Owner:** Sol source agent C. Own a dedicated operator provisioning script and deployment documentation/tests in a separate checkout. No host actions and no edits in A/B source paths.

- [ ] Implement default prepare-only configuration generation from the exact active Owner and full key pin. Refuse unknown/ambiguous/revoked/non-Owner identities before any activation.
- [ ] Consume the actual A/B schemas; generate protected separate grants, service units, private state paths and rollback data. Existing mode and other devices retain their permissions. Protect /root from workspace cleanup.
- [ ] Describe a dedicated nonroot DoD owner account in harw-dod-readers, the matching Sentinel health/v4 producer and unchanged disabled Warden.
- [ ] Expose explicit install/apply steps only after ROOT verifies built immutable binaries and tests. Do not start services or alter the host as a source worker.
- [ ] Add meaningful installer preflight/negative identity checks; ROOT validates and applies, preserving old executable/configs and journals.

## Task 4 — ROOT integration and verification

- [ ] Cherry-pick test-only changes onto the authoritative main checkout, run one targeted RED build/test lane with saved full logs; keep that checkout frozen until terminal.
- [ ] Allow workers to implement in their independent checkouts, review and integrate completed changes without rewriting unrelated work.
- [ ] Build/test the changed terminal/job-exec/node-listener/runtime/CLI pieces and required Sentinel/launcher binaries using the retained warm target. Do not repeat unchanged Android native or 490 Kotlin tests.
- [ ] Verify ordinary isolated profiles still refuse root, and explicit host profiles require the current exact Owner plus separate grants.
- [ ] Stage and verify root host PTY and fixed command against a disposable root-owned test directory; test return data and cleanup/cancellation/receipts.
- [ ] Verify real Sentinel findings/health ownership, private nonroot DoD service readiness, scope/epoch/answer receipt cases and negative identities.

## Task 5 — ROOT activation and phone delivery

- [ ] Apply reviewed configs and immutable binaries with source/digest provenance and rollback backups; enable only the exact phone grants.
- [ ] Restart necessary services in controlled order, retain the current Onion identity and verify listeners/readiness. Roll back on startup failure.
- [ ] Verify authenticated public Onion requests, report actual profile IDs, and request a phone action only when needed to prove device-side behavior.
- [ ] Reuse APK51 when protocol/display compatibility is proven; if client changes are necessary, build/sign the next version and use the explicitly authorized Stable OTA + push flow.
- [ ] Report active and unverified portions honestly; never equate Owner assignment or a green build with a working terminal or DoD answer.
