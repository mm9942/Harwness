# PR 181 / S7 — System Broadcast & Maintenance Plane

**Status: PLAN ONLY — no implementation before #180 is merged into dev and this branch is rebased.**  
Source review: 2026-12-23, PR #180 head [66972669b24f82cd1676068f086b9e99069cdabe](https://github.com/mm9942/Harwness/tree/66972669b24f82cd1676068f086b9e99069cdabe). Existing #181 baseline: b39fe7c85b0ac89e0a84ac6ec335f758fde4a11c. This is a proposed design, not an implementation or release acceptance. Revalidate every integration point after rebase.

## 1. Intent and invariants

The Owner of a Harwness host should be able to publish understandable service announcements to all authorized users of the affected host/fleet, whether they have a session open, are using the TUI, Web or app, or are offline. A planned restart, host reboot, release update, rollback or maintenance window should automatically publish a corresponding lifecycle announcement when requested through an authorized Harw maintenance path. Manual informational/warning announcements are also supported.

* System message ≠ assistant message ≠ turn event ≠ telemetry ≠ command.
* Notice publication never grants the right to reboot, update, change policy, start an agent, or consume a protected resource.
* A user can receive system messages without owning a UIA, opening a chat or granting a UIA access to notices.
* Durable truth is an Owner-scoped operation and notice ledger. Transports, push, UI banners and status caches are projections, not authorities.
* Preserve fail-closed transport and membership boundaries, existing session/job identity, feature negotiation and the privileged DoD TCB. No model invocation, provider dependency, new network fallback or implicit permission widening.
* Distinguish expected downtime, observed outage, actual recovery, and unknown. Never infer completion from elapsed time or a successful reboot command.
* No surprise reboot of other hosts; no implicit upgrade of OS packages, unattended upgrades or security drivers. No requirement that every offline user be online before maintenance may proceed.

## 2. CURRENT: bottom-up and sideways review

Repository-wide static mapping: 186 root workspace member manifests, 1,056 local directed normal-dependency edges (union of optional and target-specific entries), no cycle in that normal graph. The root Cargo.lock holds 1,073 package entries, including 186 source-less workspace packages and 773 distinct external dependency names. The lock includes test/build/optional resolution and is not one target's active graph. Android's harw-mobile-ffi is a separate workspace. See the accompanying `system-broadcast-dependency-map.csv` for direct, forward-transitive and reverse-transitive counts and paths for every root member. This mapping is manifest analysis, not a feature-resolved cargo metadata invocation or a line-by-line audit of every crate; source tracing below follows the relevant producers, consumers and adjacent mechanisms.

### 2.1 Foundation, durable records, runtime

| Current crate / boundary | Verified observations and implication |
|---|---|
| harw-digest, harw-types | Shared typed IDs, ContentDigest, timestamp/security vocabulary. Types has 147 reverse-transitive normal consumers; don't add signing, transport or disk I/O here. |
| harw-fsutil | Private descriptor-relative file operations and owned/pinned file checks. 84 reverse-transitive consumers. Reuse primitives for storage, not a new general notification system in this leaf. |
| harw-job-core/src/lifecycle.rs; harw-job-store/src/record_store.rs | Closed lifecycle transitions; RecordStore supports per-record locks, checked writes, sidecars and paging. Store is cap-std rooted, atomic/fsync-backed. Reuse the durability pattern; do not make catalog of announcements depend on a job runtime, or pretend multiple files constitute a DB transaction. |
| harw-job-runtime, job-exec, platform executors, harw-job-tokio | Runtime attempts and leases are independent of observers. Maintenance should stop admitting affected new work, then allow bounded cooperative shutdown; no bulk retry of jobs with uncertain effects. Do not promise all running turns can checkpoint/resume. |
| harw-session-store, harw-retention, harw-observe | Session history, retention and telemetry are adjacent concerns. Maintenance notices need their own retention/access rules and bounded receipts. Observability may count states but must not be a message source of truth. |
| harw-operations / harw-ops / harw-runtime | Typed operations and adapters are broadly consumed; runtime depends on 111 normal local crates. A new low-level notice type must not pull the runtime or tools back in. Human-only apply operations must not automatically become model-callable because of the shared operation registry. |

### 2.2 Existing maintenance entry points

* `harw-cli/src/lifecycle.rs::gateway_service` dispatches SystemdUser, Launchd or detached backend; gateway restart is an existing local service operation. There is no top-level general host reboot command in the checked CLI enum. The OS reboot and full Harw restart are separate proposed commands, not synonyms for gateway restart.
* `harw-cli/src/update_cmd.rs::run` confirms and installs the release before calling `services::after_change`. The latter discovers stale installed binaries in user units and detached gateway, can request `--restart`, restarts own unit last, and reports unclear states without repeating. Source update and rollback are separate branches. The code explicitly leaves system units and the computer untouched. Hook before disruptive changes (after validation/review), not simply after successful installation; check/dismiss/no-op updates must not publish planned outages.
* `harw-install/src/service.rs` and platform adapters expose service control; Linux `restart_bounded` validates unit names and bounds wait. Do not introduce blanket root shell or arbitrary systemctl arguments. `setup_cmd/maintenance.rs` today is a reviewed optional setup health snapshot, read-only, not a maintenance executor. 
* `harw-session-host/src/host.rs::drain` sets draining under decision/effect locks, cancels CloudAssistant activity, sends `SessionFrame::HostDraining { retry_after_ms }` to attachments, stops agents, cancels turns. `session_serve_remote.rs::shutdown_gateway` drains before closing listeners. `gateway.drain` already exists in protocol and dispatch. The existing drain is NOT a durable notice nor proof of graceful checkpoint; it closes attachments and refuses new admission. Announce and relay BEFORE drain; split pre-drain quiescing from actual hard drain if needed.

### 2.3 Authority

* `harw-node-listener` performs authenticated connection composition; `harw-session-host/src/identity.rs` distinguishes principals, tenant, zones, caps and agent tool grants. `membership.rs::VerifiedUserMembership` is host-internal evidence (tenant, user, device, node, key fingerprint, issued revision), not bearer authority.
* `harw-cli/src/admin/membership.rs::resolve_member` requires human mutual TLS from actual handshake fingerprint, active binding/current policy; `binding_is_current` and `with_endpoint_members` recheck under guards. `user_members` enumerates only same user's current devices and roles. `access_members` scans enrolled devices incl ended/barred fields; not blindly a broadcast list. Need a bounded, membership-fenced recipient selection port for affected audience, reject unreadable/ambiguous policy and never leak identities in announcements.
* AuthHub provides crypto worker/audit; node transport provides authentication. No grant to a raw FCM token, label, Onion address, session ID or UIA.
* Existing fleet owner directory `harw-cloud-gateway/src/owner_directory.rs` handles exact tenant/session ownership fences. `owner_liveness.rs` admits and rechecks against live Owner epoch. These are routing evidence, not fleet-global administrator authorization.

### 2.4 Protocol and real delivery

* `harw-protocol` is runtime-free (normal local dependency harw-types → harw-digest); 36 reverse-transitive normal workspace consumers. Add bounded independent protocol DTOs; avoid careless changes to closed enums on legacy routes.
* `harw-session-ws/src/dispatch.rs` uses installed typed ports and capability checks. `harw-node-listener` assembles separate accepted Client/other paths. `harw-session-remote` provides distinct connection/receipt/reconnect paths; normal graph 9 local transitives, so keep it a client adapter.
* `harw-node-transport/Cargo.toml` documents mutual TLS1.3, hybrid X25519+ML-KEM-768 and ML-DSA-65 transcript authentication bound to TLS exporter; `harw-onion` feature-gates Arti client/service, locked 0.48.0. Preserve carrier versus principal versus publication generation. Durable signature verification after transport closure requires its own scoped signing domain and key custody; TLS transcript proof alone is not a transferable signed announcement. Existing workspace versions include crypt_guard 3.1.0, crypt_guard_service, blake3, serde, jiff, rustix and cap-std. Reuse existing audited capabilities, not a custom signature format or fallback to plaintext IP.
* Session/turn frame fanout has non-disposable control frames. `HostDraining` already consumed in SDK `remote.rs`, TUI `hosted/driver.rs` / `attach.rs`, mobile Rust `projection.rs` and `core.rs`. It only tells attached clients to reconnect; it carries no notice ID, window, scope, recovery status or offline replay.
* Private assistant notices in `harw-protocol/src/uia/notices.rs` / `harw-cli/src/personal_uia_outreach/{notices,inbox,storage}.rs`: typed kinds, bounded pages, dedup keys, sealed journal, withdrawal, per-device projection and ack. `notices::Writer` requires assistant record, user membership, grant revision and custody locks; `host/persistent_uia/writer/delivery/review.rs` requires current UIA provider and delivery witness. Good pattern but wrong ownership: one assistant/writer/user must not be used to fake a host broadcast.

### 2.5 Control plane and outage boundary

* The existing separate Owner Hub (`harw-cli/src/owner_hub.rs`, `owner_hub/managed_observer.rs`, `harw-cloud-gateway/src/owner_ingress`, `owner_liveness.rs`) uses enrolled pinned transport and managed client publication proofs. `harw-session-remote/src/owner_status.rs::OwnerStatusHubLink` is tied to live Owner observation/reservation. `harw-node-listener/src/managed_status.rs` refuses draining host captures. **It is not currently an independent offline inbox, nor proof that it is installed on another physical machine.** Use a separately negotiated notice relay on the already trusted hub candidate; do not relax existing status/proof semantics.
* Replication during planned outage must happen while Owner is available and before drain. If Hub shares the same OS, it cannot serve during machine reboot; isolated service helps only with gateway-process restart. For host-level continuity use separately provisioned failure domain, or client cached prior notice. No independent authority or writer election implied.
* Android existing `HarwPush.kt`: topic "updates" is for APK version fetch; DoD has device-only opaque wake. `session_serve_remote/dod_wake/relay.rs` uses fixed local guarded Unix socket with random hint/expiry rather than FCM event content. `mobile/dod-relay` is a distinct egress component. Reuse this pattern, not the DoD grant, topic or token as broadcast authority.

### 2.6 Upward to surfaces

| Surface | Relevant existing code and new attachment point |
|---|---|
| CLI | lifecycle/update and admin membership above; add root-level System menu/inbox and exact preview/apply service controls. |
| TUI | Existing hosted connection/drain recovery + notices slots under `harw-cli/src/attach_cmd/hosted/personal/slots`. Add global application shell banner/inbox (not UIA-specific). Plain CLI terminal and JSON consumers remain supported. |
| SDK | `harwness-sdk/src/assistant_presentation/reviews.rs` and `remote.rs`: distinct typed client APIs; system inbox independent of assistant review. |
| Web | `harw-web/src`, `harw-cli/src/web/assistant/slots/notices.rs`, webui app/components. Use same server authorization in independent route, no client-side trust; global banner outside chat. |
| Android | mobile/rust separate workspace, `core/personal_uia/slots/notices.rs`, `core/owner_status.rs`, UniFFI, Kotlin `HarwConnectionService.kt`, `PersonalUiaNotices.kt`, `DodNotifications.kt`, `HarwPush.kt`. Add dedicated server/profile-level state, verified read and notification channel, never tie to selected UIA. Local-only mode only shows its own local installation's events. |
| External channels | harw-channel/Telegram are optional delivery adapters, not membership or authority; explicitly opt in mapping to verified user/channel, no raw broad telegram post. V1 no mandatory external channels. |

Sideways exclusions: agent compiler/DSL/IR and role graph, workbench/dream/diary/memory, provider selection, cloud-library/files, terminal broker, VPN, Browser, tools and DoD privileged Warden do not own system notice publication. They may observe a verified availability projection or receive the existing drain/admission signals. They must not receive operator text as instructions, auto-execute a notice or copy it into model memory. DoD can produce a separately authorized redacted observation through an adapter, not widen its enforcement rights. Harw SDK/TUI/runtime's broad fan-in reinforces the need for low-level dependency isolation.

Pinned sources: [root manifests](https://github.com/mm9942/Harwness/blob/66972669b24f82cd1676068f086b9e99069cdabe/Cargo.toml), [gateway lifecycle](https://github.com/mm9942/Harwness/blob/66972669b24f82cd1676068f086b9e99069cdabe/harw-cli/src/lifecycle.rs), [update service phase](https://github.com/mm9942/Harwness/blob/66972669b24f82cd1676068f086b9e99069cdabe/harw-cli/src/update_cmd/services.rs), [host drain](https://github.com/mm9942/Harwness/blob/66972669b24f82cd1676068f086b9e99069cdabe/harw-session-host/src/host.rs#L1636-L1657), [membership](https://github.com/mm9942/Harwness/blob/66972669b24f82cd1676068f086b9e99069cdabe/harw-cli/src/admin/membership.rs), [notice wire](https://github.com/mm9942/Harwness/blob/66972669b24f82cd1676068f086b9e99069cdabe/harw-protocol/src/uia/notices.rs), [Owner Hub client](https://github.com/mm9942/Harwness/blob/66972669b24f82cd1676068f086b9e99069cdabe/harw-session-remote/src/owner_status.rs), [mobile push](https://github.com/mm9942/Harwness/blob/66972669b24f82cd1676068f086b9e99069cdabe/mobile/android/app/src/main/kotlin/dev/harw/mobile/HarwPush.kt).

## 3. TARGET and alternatives

A. Ephemeral WS broadcast (+ FCM topic): simple, but offline users miss it, drain itself disconnects everyone and transport success proves no reading. Reject as authority.  
B. Reuse UIA inbox: durable, but wrong tenant/assistant/grant scope and unavailable without assistant; rejects operational independence. Reuse mechanics only.  
C. **Owner-authoritative durable System Broadcast Plane + versioned maintenance coordinator + optional independent Hub relay**, lightweight event wake and replay. Recommended. A single immutable announcement/revision is stored once, with bounded sparse receipts, no chat session for each user. Owner authority, current membership and delivery are independent.

```text
Owner CLI / settings / reviewed operation
               |
       authority + target + approval
               |
  maintenance ledger -- atomic notice/outbox
          |                    |
  typed job/control         authenticated notices.v1
          |                    |              |
  local install/service       Client Onion   Owner Status Hub
  narrow OS adapter           or local       read-only relay
          |                    |              |
  observation & reconciliation+--------------+
                               |
       SDK -> CLI / TUI / Web / mobile FFI -> Android
                               |
                    optional opaque device wake
```

### 3.1 Proposed crate and ownership boundary

Start with `harw-system-notice` (portable pure types, state transitions, audience rules, bounded DTO validation; dependencies harw-types, serde/jiff, digest as needed). `harw-protocol::system_notice` reexports/negotiates those DTOs or owns wire DTO conversion, never storage. `harw-system-notice-store` (private locked transactional journal/outbox) depends only on types + suitable low-level fs primitives. Consider extracting generic RecordStore mechanics later if needed, not importing harw-job-core into a wire leaf. `harw-cli` composes Owner maintenance coordinator over existing harw-install and job/runtime ports; only extract another crate if ownership and feature graph justify it. Hub-side storage/read-only projection separate from write authority. Node listener gets explicit notice port, no dependency back to CLI. SDK/mobile consume typed ports; web consumes projections. All new crates classified in architecture gate; no widening of Warden/agent-compiler dependencies.

### 3.2 Event model

* `AnnouncementId`, `OperationId` (optional for manual information), stable `OwnerScopeId`, `PublicationEpoch`, monotonic owner-scope `Sequence`, per-announcement `Revision`; canonical encoding/schema, signed digest, previous revision and policy/audience revision. Route/onion generation never the identity.
* Types: Info, MaintenanceWindow, GatewayRestart, HarwRestart, HostReboot, HarwUpdate, Rollback, ServiceDegraded, Recovery, SecurityAdvisory (redacted). Severity Info/Warning/Critical independent of type; typed reason codes, affected logical nodes/services, expected start/end (optional), creation/update/expiry, localized safe template fields plus bounded plaintext operator note; no URLs/actions by default. Display provenance "System · Owner host".
* Lifecycle states: Draft (not visible), Scheduled, Announced, Quiescing, Applying, Verifying, Completed, Degraded/Failed, Cancelled, Unknown. One event can transition only via valid evidence; a manual announcement may be corrected/retracted without producing a maintenance job. Distinguish operational state from display expiration. Actual recovery event references same ID, never a new unrelated message.
* Immutable per-revision signed event, current snapshot and append-only history. Exact idempotency key (issuer, scope, operation, transition/digest); same key + changed body rejected. Atomic commit of notice + operation intent/outbox in one transaction or single fsynced journal record; reconciler repairs interrupted projections, never claims cross-file atomicity. Sequence allocated inside lock; durable cursor includes scope + log epoch + index, not wall-clock.
* Authoritative publication right: scoped owner/admin capability (explicitly new); distinct read, acknowledge, publish/withdraw, approve/execute maintenance, relay replicate. Owner of A cannot issue trusted B notices by knowing B's ID. Fleet-wide notice allowed only with an explicitly reviewed affected-set and fleet authority.
* Audience defaults to host-wide authorized active human membership of affected host, determined server-side, across tenants only for sanitized shared-service status and an explicit host-wide Owner policy. Tenant-private messages require exact tenant; avoid accidentally disclosing one tenant's outage reasons to another. Active windows can be discovered by newly authorized members; historical private notices only by eligible audience and current authorization. Define whether unassigned enrolled devices receive sanitized host status separately; never infer user membership from enrollment. Preview counts by class, no user list in broadcast.
* Receipt states: committed, replicated/available, client persisted, read by user (explicit UI action), optional acknowledgement (explicit). Separate device receipts and user read marker; dedup by stable ID/revision. At-least-once delivery with idempotent application. Never claim read by counting sockets or FCM acceptance. Revocation may stop future disclosure; cannot erase already observed plaintext.

### 3.3 Commands / operational semantics (illustrative, not present today)

```sh
harw system broadcast preview --severity warning --message "Maintenance at 22:00"
harw system broadcast publish --review <receipt>
harw system broadcasts list
harw system broadcasts ack <notice-id> --revision <n>
harw system maintenance schedule --at <timestamp> --window 10m
harw reboot --scope harw --in 2m --reason "Runtime update"
harw reboot --scope host --in 5m --reason "Kernel upgrade"
harw update --restart --announce --in 2m
harw system maintenance status <operation-id>
harw system maintenance cancel <operation-id>
```

* No ambiguous unqualified reboot: prompt for Harw vs host with exact targets; noninteractive invocation must pass explicit scope. Existing gateway restart/update scripts preserved; for explicitly configured shared Owner installation, automatically route disruptive apply through coordinator, with reviewed compatible command flags. Local development installs need no broadcast. Read-only `harw update --check` and declined/no-op updates publish nothing. 
* Planned operation review binds exact installation/profile, caller, targets, versions/release digest, anticipated impact, schedule, approval expiry. Persist review/approval and operation before visible announcement. Recheck authority/target/plan at apply; stale or changed spec requires new approval. Default configurable lead time e.g. 2 min Harw / 5 min host, urgent explicit review with reason. Cancel until irreversible dispatch; send correction immediately.
* Phases: validate + lock one operation/target → durable announce → wake + replicate with bounded deadline → stop new work admissions while keeping notices available → bounded wait for cooperative jobs/turns/terminal/client operations → record remaining / approval if force needed → invoke existing drain → apply exact backend once → boot/start reconciler observes expected identity → verified completion or partial/unknown/failed. 
* Distinguish `gateway restart` (one service), full Harw restart (reviewed set incl selected Hub/listeners/workers where appropriate), OS host reboot (Linux dedicated narrow adapter, local explicit privilege/polkit/systemd policy; no setuid/general shell and no blind sudo). For host reboot compare trusted boot identity before/after; service restart verify new process/owner epoch; update verify install manifest/version plus running processes, migration/readiness and negotiated transport. Kernel/OS package changes only via explicit reviewed typed maintenance wrapper; do not wrap arbitrary apt scripts.
* Existing hard drain can cancel turns. Avoid false promise of seamless continuation: use actual job receipt/lease on reconnect, recover allowed work only, never re-send unknown irreversible commands. Separate operation executor from restarted services, persist dispatch intent before effect, on unknown reconcile instead of repeat. Driver is host lifecycle control with job-based orchestration/receipts where safe; never let a generic agent Worker gain OS reboot right. Boot-time reconciler must run independent of model, restored UIA and gateway UI.
* If notice ledger unavailable refuse planned disruptive apply by default; emergency override local human explicit, record why and degraded warning (if durable storage failed, do not claim recorded). Relay unavailable: warn, persist local notice, owner explicitly chooses delay or proceed after bounded time. Do not wait for all offline devices. A lost ack or retry must not reboot again.

### 3.4 Protocol, independent hub and delivery

* Separate negotiated `system.notices.v1` on Client Onion and local authenticated control path, bounded one-shot query/ack and optional watch/hint. Publish/maintenance apply separate owner/control port. Use existing negotiation semantics; do not add mandatory session frame or assume unknown enum compatible. Old clients retain HostDraining; absence of feature is Unsupported, not zero unread.
* Read snapshot + paged deltas + cursor, window filters, compact resync after retention floor, exact ack by ID/revision. Revalidate current membership at fetch and transmission, separate from UIA grants; revoke/rotate close affected connections. Retention bounded e.g. 30d closed notices; active window retained; audit retention separate configurable; explicit history expired not silent clean inbox. Backpressure coalesces wake hints, never persists unbounded per-recipient messages or marks dropped rows delivered. 
* Independent Hub role: receive bounded signed notice projection and authorized recipient grants/expiry with monotonic owner scope/sequence under existing authenticated node path; exact replication receipt after durable commit. Dedicated verification pin/key purpose, domain-separated signatures, trust anchor and key rotation with continuity. Hub cannot sign as Owner or modify/resume/complete operation, schedule reboot or invent all-clear. Same-scope conflict/regression rejected, missing row gaps resync. Protect private payload at rest and in transit, per audience; avoid multi-tenant global key. Existing status observer remains unchanged.
* Offline authorization problem: no claim that a Hub knows live revocations when its Owner is offline. V1 offline-relay content is limited to sanitized non-sensitive host announcements and independently enrolled device with a short explicit offline read lease, bounded expiry and revocation floor propagated during normal operation. If policy too stale/unavailable fail closed for network disclosure; client may show last previously verified cached notice labelled "last known", no new privileged action. Tenant-private content withheld unless current authority is proven. Security-sensitive installations can disable offline relay. Never give the Hub writer failover or copy unrestricted membership registry.
* Before planned reboot, optionally ensure verified replica on independent physical host. FCM device-only opaque wake ("system_notice_wake", random hint, TTL, bounded dedup) is optional, uses separate registration purpose and relay, no message text/tenant/title/operation ID or private metadata to FCM. No public topic for private infrastructure. Push failure leaves normal pull/reconnect and local cached notice; receiving push cannot start arbitrary connection or grant permission.
* Crash/power cut or outside Harw OS reboot cannot reliably be announced in advance. Independent Hub may show a separately labelled observed connectivity loss with freshness and scope; after restart reconcile changed boot ID and actual readiness. No fake planned notice, no false recovered based on silence.

### 3.5 Presentation

Global banner independent of current chat and UIA. Example:
```text
⚠ Scheduled system maintenance • Main host
Today 22:00–22:05 • Runtime update
New jobs pause at 22:00. Active work may be interrupted.
[Details] [Read]
Last verified 21:58
```
At reconnect replace same row with actual outcome and new revision, not repeated toast cascade. On loss during window display "planned maintenance; last verified …" instead of generic transport error. CLI and TUI show current banner + inbox and machine-readable JSON; Web uses global authenticated shell; Android server list/profile and home show global badge, native channel for warnings, notification tap opens exact profile's system inbox even if no UIA; keep current chat text/history unchanged. Accessibility, localization via existing catalogs, bounded plaintext rendering (no HTML, shell escape/control sequences, markdown commands/deep-link execution). User can mute ordinary notices; critical operational status remains available on screen, OS notification permission respected. Show estimated times as estimates and unknown separately.

## 4. DELTA, delivery packages and acceptance

All packages follow #180 merge/rebase; no runtime changes in planning branch. Add separate packages J–P to existing A–I, independent of provider/agent-editor implementation except settings/navigation.

| Package | Scope / gate |
|---|---|
| J | Re-pin baseline; actual cargo metadata/tree feature matrix including separate mobile workspace; verify architecture/TCB gates; pure schema/IDs/transitions, validation and compatibility fixtures. |
| K | Durable ledger/atomic outbox, fenced membership projection and scoped rights, retention/cursor/ack behavior; crash/restart tests. |
| L | Owner-only preview/apply coordinator, existing drain and update/rollback/gateway hooks; mock backend + Linux disposable VM reboot and actual process/boot evidence. No arbitrary shell. |
| M | Versioned node-listener/WS/onion/local ports, direct tests; SDK remote cursor client; independent Hub read-only replica and separate scope keys with offline lease policy. |
| N | CLI/TUI global shell/inbox/settings, Web authenticated global view, mobile Rust/UniFFI and Android profile/inbox/notifications. No mutable assistant dependency. |
| O | Optional device wake egress and independently deployed Hub verification, full outage/reconnect/rollover matrix. |
| P | Multi-tenant/fleet integration, rollback/Mixed-version tests, end-to-end docs, architecture/connection/privilege gates and release acceptance. |

### Acceptance matrix
1. Local manual announcement visible to two users and two devices without UIA/chat; unauthorized/revoked/foreign tenant and agent cannot publish/read inappropriate contents. Host-wide sanitized message explicitly reaches all authorized affected tenant members. Ended and ambiguous rows never silently included.
2. Receipt lost before/after durable record: idempotent same operation/revision, conflict rejected, one visible item; corrupt/torn/out-of-space journal fails explicit; restart reconstructs ledger and outbox.
3. Scheduled update generates messages before mutation and drain; check/dismiss/no-op/declined update no false maintenance; install without restart stays "installed, old services running" where evidence supports. Rollback, partial restarts, update failure and forced cancellation independently verified.
4. Planned gateway restart closes sockets and reconnects via preserved client identity; old HostDraining behavior remains. Offline client reads latest notice/recovery after return, not a stale modal. No implicit turn/tool/OS effect replay.
5. Host reboot fixture: operation persisted before dispatch, new boot ID + service health evidence before recovery; process kill, failed reboot, lost response, same boot ID and missing readiness show unknown or failed. Colocated Hub goes offline; independent Hub with valid narrow lease returns signed safe statement; stale lease/private messages refuse. Hub cannot complete operation. 
6. Race tests: concurrent planned operations, membership change before transmit, key/pin/onion rotation, stale Owner epoch, revoked device, out-of-order/duplicate revision and cursor tampering, flood and retention gap; bound memory/storage/fanout; reject forged/replayed proofs. 
7. CLI/TUI/Web/Android all project same IDs/revisions, no duplicate read counts, notification permission denied or FCM unavailable does not lose inbox, local profile and remote profiles not mixed. Legacy clients/server negotiation safe. Android actual device, live Onion and independently hosted relay mandatory for production claims.
8. No new model capability; no UIA/Dream memory leakage; no Warden dependency change. Audit records actor, authority, exact effect, status evidence and publication digest without secrets/user enumeration. Use xtask gate_arch, gate_edges, gate_connections, gate_privileges, gate_operator_decision and gate_warden as applicable; check feature-specific closure and cross-platform targets, not only default builds.
9. Definition of Done: source, compiler, executed tests and live/deployed acceptance separate. Ledger delivery receipt ≠ client read; successful service-manager exit ≠ verified recovery. No release readiness until all mandatory chains attest actual entry points.

Open design decisions to review with Owner: host-wide sanitized maintenance across tenants default vs per-host opt-in; default lead and force behavior; independently deployed Hub availability and offline public-to-enrolled scope; whether explicit OS package management wrapper is V1 or follow-on. No actual code, reboot, notification, deployment or privilege change made.
