# 04e — #178 Onion closeout on the integrated tree

This source review compares the [original plan](../onion-dual-plane/README.md) and its [verification ledger](../onion-dual-plane/06-verification.md) with `6a85b5985f349377e719c18ee229e6468630e88a`. [04b](04b-gateway-evidence.md) retains the baseline, historical results, failure cases and [ENC and EE gates](04b-gateway-evidence.md#encrypted-communication-and-delivery-gates). No new runs are recorded here. Fixture names below describe assertions in source.

## Which results carry forward?

- [0223f844](04b-gateway-evidence.md#paired-cutover-checks-on-0223f844) covers separate Client and Internal transitions, including a test Internal controller, desktop transcript replay and a managed Hub listener task restart at the same signed checkpoint. The managed case starts above genesis.
- [2207eb13](04b-gateway-evidence.md#lost-acknowledgment-and-dual-source-checks-on-2207eb13) covers two SDK sources reusing a session ID. The candidate test failed first on missing handover and then on its lost ACK expectation. `47026b05` revised the expectation. Record a successful rerun with exact durable readback.
- [e96da2e6](04b-gateway-evidence.md#reviewed-device-start-and-lost-reply) covers static Chat plus workspace publication. [e2d6aea7](04b-gateway-evidence.md#remaining-178-transport-gates) covers static and managed admin route tests. These runs leave physical enrollment and combined publisher cases open.

## Admission and capacity

For DON-01–03 and ROT-03, [publication provenance](../../../harw-onion/src/publication.rs), [listener admission](../../../harw-node-listener/src/lib.rs) and [CLI startup](../../../harw-cli/src/session_listener.rs) preserve the Client `harw-session` identity and WebSocket contract. Internal requires its own identity, state/cache roots, registry, policy and pinned ServiceHandshake. Client enrollment grants no peer rights. `HARW_INTERNAL_PROBE_CONFIG` selects the probe with optional `HARW_AGENT_INTERNAL_ROLLOVER_CONFIG`. The fixed `HARW_AGENT_INTERNAL_CONFIG` Tools service is a separate alternative.

The [manager](../../../harw-onion/src/server/manager.rs) allows three publishers per process with aggregate limits of 64 circuits and 64 accepted streams. [Inventory checks](../../../harw-cli/src/session_listener_internal_probe.rs) apply both dimensions. Exercise each row separately with disposable identities. The Hub is a separate process.

| Requested publications | Expected admission and fixture anchor |
| --- | --- |
| Client + probe | Default 40 + 24. A candidate splits its lane. Queue both proposals in both orders. Only one physical candidate can run. Hold a predecessor stream and check that promotion waits for release. See `last_control_stream_half_holds_identity_paths_and_process_budget`. |
| Client + probe + Fleet **or** workspace | Reserve 24 for the third service. Try 24 + 16 + 24 with no candidate. Keep all handlers closed on partial startup per `probe_pair_waits_for_the_third_publisher_before_dispatch`. |
| Same triple plus either candidate | Require refusal even with spare circuits and streams per `custom_capacity_accounts_for_a_third_publisher_and_both_physical_limits`. Fixed Internal, Fleet and workspace also exclude each other. |
| Client + Client candidate + workspace, no probe | Try 20 + 20 + 24 per `workspace_leaves_room_for_the_exact_client_rotation_budget`. Verify cancellation, joined shutdown and safe reuse. |

Fail each publisher in turn with the other authenticated visit active. Refuse aliased roots, duplicate hosts, wrong plane, port, key or registry, stale policy and revocation after upgrade. Record redacted per-service bootstrap, descriptor, reachability and application health separately. A published Client locator alone establishes none of the other service's health.

## Installed Internal controller

The ignored [CLI test](../../../harw-cli/src/onion_rollover/internal/live.rs) `installed_internal_cutover_preserves_one_client_job_and_cursor` needs Linux, `onion-internal-probe`, explicit `HARW_TEST_LIVE_INTERNAL_ONION=1` and three disposable Tor publishers. It calls `AgentProbeTrial` directly with fixture keys and a synthetic peer at 40 + 12 + 12.

- [Client](../../../harw-cli/src/onion_rollover/internal/live/client.rs) keeps a generation-one Chat attached, submits once and checks the same cursor, host epoch and one leased job through completion.
- [Recipient](../../../harw-cli/src/onion_rollover/internal/live/recipient.rs) checks pinned candidate proof, staging, retirement of the old channel while the publisher still lives, generation-two readiness, denial of a repeated stage, ACK miss, write and readback after promotion.
- [Fixture](../../../harw-cli/src/onion_rollover/internal/live/fixture.rs) checks registry and anchor mismatch separately. It reopens the controller journal after shutdown with a supplied checkpoint. The peer stages its pin and saves separate handover and receipt files.

The [installed controller run on 6c6a1508](04b-gateway-evidence.md#independent-readers-and-internal-proof-recovery-on-6c6a1508) passed separately from the earlier test controller. Add full recipient Commit and independent floor persistence before ACK, interrupt each write and reopen both peers in fresh processes. Hold real Internal work across Client rotation and test both queued proposals with old mutations fenced. Record [cutover](20a-acceptance.md#ac-13) and [job continuity](20a-acceptance.md#ac-14) independently.

## Signed continuity · ROT-01–10

**Rollout acceptance remains open.** The [rotation plan](../onion-dual-plane/09-rotation-integration.md#acceptance-and-dependency-order) requires DON-01–03 and places [ENC-02 transport enforcement and ENC-03 signing policy](../onion-dual-plane/07-encrypted-communication.md#delivery-sequence) before accepting ROT-04/05. Verify these on both services and record local build, architecture and ROT-10 end-to-end results before enablement. Use disposable identities only. The [verification ledger](../onion-dual-plane/06-verification.md) excludes legacy `onion-rotate` from rollout. Mark clients missing the rotation capability as incompatible. Require an explicit upgrade or retirement decision for required peers.

The [Client](../../../harw-cli/src/onion_rollover/runtime.rs) and [Internal](../../../harw-cli/src/onion_rollover/internal.rs) controllers keep node identity stable, use a dedicated ML-DSA-87 authority for [signed handovers](../../../harw-protocol/src/onion_rollover.rs), consume aborted generations and support one recipient. The [publication fence](../../../harw-cli/src/onion_identity/publication_fence.rs) protects a local managed profile. Signed history queries and [private exports](../../../harw-cli/src/onion_rollover/recovery_export.rs) support catch-up.

Complete the [failure matrix](../onion-dual-plane/09-rotation-integration.md#failure-matrix) on both services.

1. Reserve durable intent and capacity before generating a key. Current controllers accept provisioned candidates and expose offers before recipient proof. Verify authenticated reachability before offering. Prove exclusion across processes and different journals.
2. Define required peers, offline deadlines, quorum, scheduling, pause and emergency retirement. Test incompatible and revoked recipients. Crash at prepare, stage, decision, confirmation, drain and stop. Abort before Commit or recover forward after Commit. Reject retired keys on every restart.
3. Archive signed decisions before the 32-entry limit including Aborts. Deliver recovery independently. Replace raw identity backups with service-specific encrypted backups binding the generation. Exercise restore with a missing floor, an old key and a changed signing authority.

## Owner Status and recovery

[Four-report coverage](../../../harw-cli/src/session_serve_remote/tests/four_reports.rs) uses independently pinned loopback links. The Owner reports four existing sessions on staggered ten-second schedules with 30-second freshness. Require exact placement, current membership, Observe grant and fresh process proof. Reports cannot assign sessions.

- After Hub-only restart require fresh reports. Check the [gateway confirmation transition](04b-gateway-evidence.md#report-confirmation-and-recovery-on-16-december) separately from the authorized handset read. A crash or reboot alone leaves the epoch unchanged. Each automatic or manual Owner restart that advances the durable counter consumes one epoch, even if a later step fails. A restarted NetSec store also needs fresh live confirmation. An old static pin disables reporting and proof. Authorized Chat can reconnect independently. A future pin blocks startup.
- [Preparation](../../../harw-cli/src/owner_hub/preparation.rs) supports planned v2 refresh and static v3 recovery after one or two intervening starts. Exercise `recovery_advances_four_exact_rows_once_after_one_or_two_unplanned_starts`, partial completion and stale retries. Check each previous row and pin digest, next-epoch NetSec and independent Owner authorization. A completed v3 row cannot be replayed. Reconcile all four before issuing matching process pins for one startup. Keep grants separate.
- For [managed Status](04b-gateway-evidence.md#current-managed-owner-status-path), advance a signed Client Commit and the Hub's [independent observer floor](../../../harw-cli/src/owner_hub/observer_floor.rs) across a supervised process replacement. Withdraw authority during reporting and during the reserved read. Require expiry without refresh and no effect on a sibling Chat.

## Enrollment and multiple profiles · ROT-06, ROT-09, AC-17

[Admin enrollment](../../../harw-cli/src/admin/enroll/client_route.rs) checks static locator consistency or verifies retained managed history with the same configuration and readable private journal. A pending journal write blocks issuance. A candidate or Abort cannot supply a new address. Exercise [enrollment fixtures](../../../harw-cli/src/admin/enroll/client_route/tests.rs) before and after Commit and restart. A fresh link carries the current locator. It does not enroll a new managed recipient. Prove a new phone joining at generation two can enroll independently for generation three while existing devices preserve their original genesis and pins.

[Android managed roles](../../../mobile/rust/src/core/route/managed.rs) index both node identities and keys plus genesis. The role binds tenant and authority separately. A conflicting role at the same index is refused. [SessionProfileCatalog](../../../mobile/android/app/src/main/kotlin/dev/harw/mobile/SessionProfileCatalog.kt) holds up to 16 profiles with one active selector. [Files](../../../mobile/android/app/src/main/kotlin/dev/harw/mobile/AndroidCloudFilesSources.kt) keeps a separate catalog. Generic pairing conveys no Hub authority. [StatusHubLink](../../../mobile/android/app/src/main/kotlin/dev/harw/mobile/StatusHubLink.kt) reviews a separate QR or file on the original phone for a disconnected, Onion-only non-Worker profile without a Hub. Match the exact Owner ID, key digest and Onion address. Linking alone cannot verify a visit or grant Observe.

Extend `SessionProfileCatalogTest`, `StatusHubLinkTest` and `StatusHubQrTest` with [phone checks](../../../mobile/PHONE-TEST-BETA-78-DE.md). Check existing cases on device, including identical Owner keys with different Hub pins, reused node IDs across tenants, stale picker results and deletion. Reconcile Files, DoD, Chat and Status against one owner and tenant route without inheriting direct consent. Exercise [SDK](../../../harwness-sdk/src/rollover.rs) and [CLI](../../../harw-cli/src/attach_cmd/hosted/rollover.rs) aliases, Keystore loss, old APK restore and VPN rebind under [AC-17](20a-acceptance.md#ac-17).

## Remaining channels and deployment · OCH, AIP, EOP

[Routing](../../../harw-protocol/src/channel.rs) keeps control and approval on Session with separate Files, DoD and Assistant carriers. Terminal and OperatorCommand have dedicated paths. Run [the parked question fixture](../../../harw-node-listener/tests/listener_identity/live_desktop_chat_cutover.rs) `desktop_chat_keeps_the_parked_approval_actor_across_signed_cutover` for retired caller refusal, exact actor and one decision. Add concurrent Files ticket renewal, independent DoD receipts, command reconciliation and Terminal VM recovery without input replay.

Finish or explicitly defer SessionQuery, Attachments, JobControl, JobEvents, Library and DoDAction. Map each [Internal family](../onion-dual-plane/02-channels.md) to its own grant and bounded queues. Probe, scoped RemoteTools, ChildInfo and Fleet cover limited operations. Account for PeerControl, AgentControl, AgentMessages, AgentEvents, AgentHandoff, WorkControl, Artifacts and OwnerCoordination separately. Verify [message and work admission](../onion-dual-plane/03-agent-internal.md) at the destination, then exercise all seven [profiles](../onion-dual-plane/04-embedded-profiles.md) across applicable native and brokered container starts using [worker mounting](../../../harw-runtime/src/deployment/worker_mount.rs) as the Linux reference. Require one authorized launch per attempt, no host fallback and no Hub execution. Record concurrent latency, queue bytes and items, memory, reconnect failures and handset energy per [04b](04b-gateway-evidence.md#remaining-178-transport-gates).
