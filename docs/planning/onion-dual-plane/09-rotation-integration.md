# Rotation integration and rollout

## Server and runtime
Replace ONION_LOCATOR OnceLock projection with redacted per-service state view from coordinator; legacy config.get reports committed client locator only, no candidate metadata to ungranted peers. Move fixed harw-session backup into service-keyed adapter with current path compatibility. Extend OnionSupervisor with explicit stop/join and generation fence; separate candidate startup from published admission, fresh probe with independent client, verify wrong port and distinct host. Enforce max 3 publishers and global budgets incl temporary service; no unchecked duplicate state dirs. Same canonical SessionHost/Job owner throughout. Secure manifests/receipts in one durable journal; CAS commit, immutable decision, no resurrection. Protocol capability negotiation (e.g. onion_rotation_v1) default off until real end-to-end path. Existing clients use old endpoint until migrated; no forced cutover by default. Revocation reads remain current. Local trusted admin operation only; CLI preview/status and exact plane/service ID, no model authority. Readiness reports publication vs reachability vs authenticated probe, per-device stage counts without leaking addresses.

## Android and other clients
ValidatedProfile currently validates one v3 onion and one NodeTransport pin; DeviceStore uses AtomicFile server-profile.json, independent CloudFilePins rejects changed identity tuples. Introduce canonical versioned route-pin record keyed by stable deployment/service/plane/node + pinned fingerprint + tenant scope, not by locator. Legacy profile import as trusted generation 1; stage pending record with signed offer, high-water and commit receipts; write atomic durable before ack; use OS no-backup directory plus authenticated storage (Keystore-backed integrity/encryption), crash recovery; backup restoration must not lower trusted high-water, require signed current chain or recovery when local counter lost. DeviceStore profile and file source pins become views of common owner-scoped record, not duplicate mutable trust decisions. Do not treat all matching NodeId strings across tenants as same authority. Preserve independent owner-status Hub pin, no cascading replacement to other services. QR schema migration explicit. Kotlin stores verified record but Rust verifies wire signatures/continuity before FFI commit; one owner for persistence with CAS and synchronized runtime generations; confirm durable write via explicit callback. No generic edit ServerProfile from remote response.

Candidate dial uses ProtectedOnionClient when VPN active, same protected relay provider, separate rotation isolation scope and bounded one-flight probe; never unprotected fallback. RoutePreference::Onion remains Onion; current same_route_authority direct consent invalidation preserved; direct modes require new explicit consent where appropriate. Stage after signature verification, verify new pinned connection and proof, commit only matching signed decision. Old route retained until commit; pending candidate may fetch decision if old unreachable. Atomic swap in channel manager; cancel superseded reconnect attempts and fence late results by route generation. No blind resend of mutation. Chat retains session ID and actual replay cursor; DoD notification background read reconciles own cursors; cloud file source reopens with new route and rechecks scope, old tickets invalid; terminal/job operations reconcile. Update all separately stored owner-matched views via canonical record. No app UI change of tenant/tier/permissions. No unnecessary user confirmation for each routine authorized rotation after enrollment consent; show last verified generation, pending/committed/recovery-needed; notify only meaningful issue. If older APK lacks protocol, keep marked incompatible until explicit upgrade/retirement decision. Desktop/SDK clients use same route store and proof API. Headless workers persist pins in private state, not embedded build profile; ephemeral job workers get current pinned manifest from already authenticated parent, no authority inheritance by locator.

## Failure matrix
| Failure | Expected behavior |
|---|---|
| Candidate bootstrap/publication/probe fails | Old remains active, bounded retry then pre-commit abort |
| Candidate locator same host different port | Reject: no identity rotation |
| Wrong Node key, plane, service, tenant or signer | Reject without pin change |
| Old-route offer replay / competing offer / stale generation | Refuse, reconcile signed lineage, never reset high-water |
| Device dies after staged disk write before ack | Recover pending, re-probe/receipt idempotently |
| Server dies after durable commit before sends | Replay same immutable signed commit on restart |
| Device dies after committed write before ack | Recover new primary, reconnect/re-send receipt; old not restored |
| Old dies before offer received | Independent trusted recovery or manual re-pair |
| New fails after commit | Recover committed generation or forward rotate, no automatic rollback |
| Offline device misses overlap | Signed catch-up via pre-pinned recovery or verified manual pairing |
| Key compromise | Revoke exact scope; emergency stop; separately trusted recovery |
| App/host backup rolled back | Detect with high-water/authority recovery, no stale pin acceptance |
| Multiple nodes rotate same logical service | Durable owner/CAS conflict deny |
| Candidate and old sockets still alive | One logical owner, no duplicate execution; old rejects new operations after cutover |
| Supervisor restarts retired service | Desired-state/tombstone fence denies launch |
| Missing rotation capability | Do not advertise support or auto-retire needed client |

## Acceptance and dependency order
ROT-01 pure locator shape + generation/identity constraints; ROT-02 durable per-service identity and controller journal + compare-and-swap; ROT-03 independent publisher manager with stop/join/probe + global resource cap; ROT-04 signed canonical offer/commit/abort + key-purpose/recovery anchor review; ROT-05 server admission and receipts; ROT-06 mobile/CLI/SDK canonical pin store, migration and reconnect fencing; ROT-07 domain channel drain/reconciliation; ROT-08 encrypted backups and emergency recovery; ROT-09 operator scheduling/status; ROT-10 live multi-client and failure-injection acceptance. Depends on DON-01/02/03 for service-bound provenance and explicit multi-publisher ownership; does not depend on remote execution. ENC-02 transport enforcement and ENC-03 signing policy precede ROT-04/05. Enable only after end-to-end acceptance and local build/architecture gates.

Test pure locator shape incl nonzero/overflow/same host/stale generations. Wire golden vectors, wrong signature/recipient/key purpose, malformed frames, duplicate/canceled/skipped generations, signed chain continuity, time skew, conflicting decisions, receipt replay, property/fuzz tests. Storage failure injection at every fsync/rename/decision/send/stop; restart against both disk states; old backup cannot resurrect service. Test active chat while rotation + file transfer, DoD alerts, VPN handover and process death; pinned old+candidate coexist and independently authenticated, old no new traffic after fence, direct fallback never used. Rotate each plane separately, confirm untouched plane remains usable, max aggregate 3 publishers and bounded memory/circuit/stream budgets. Measure bootstrap, overlap, p95 interactive latency, failed reconnect, battery and recovery success; no fixed performance promise. Use temporary Arti dirs in ignored live tests and actual Android device after local compile; no production domain rotation during development.

## Signed Desktop Terminal cutover fixture

Use a disposable Linux VM with Tor reachability, a writable and correctly delegated cgroup v2 subtree, DevPTS, and the same launcher and `harw-job-exec` trampoline build as the test. The test binary runs under a dedicated non-root gateway UID. Launch `harw-terminal-launcher --config <fixture config>` under a different non-root UID. Set the test environment values to the launcher's Unix socket and numeric UID.

The launcher config uses `account: "fixture-launcher"`, canonical root-owned paths for `program` and `trampoline`, and a root-owned startup file readable by the launcher. Use the VM's canonical `sleep` binary, `args: ["2700"]`, and `probe_args: ["0"]`. The launcher UID needs a private writable `workspace` and `state_dir` outside one another and the socket. Give the gateway UID permission to traverse the socket's parent and connect through the launcher's shared socket group. The broker owns its separate temporary state and enrolls only the test's authenticated fixture identity.

Run under the non-root gateway account:

```sh
export HARW_TEST_TERMINAL_LAUNCHER_SOCKET=/run/harw-fixture/terminal.sock
export HARW_TEST_TERMINAL_LAUNCHER_UID=12345  # Replace with the fixture launcher UID.
cargo test --locked -p harw-node-listener --features live-onion-terminal-rollover \
  --test listener_identity \
  live_desktop_terminal_cutover::desktop_terminal_recovers_only_the_original_open_on_the_signed_successor \
  -- --exact --ignored
```

The final `Revoked` receipt must include a process signal. The production launcher sends that outcome after it verifies termination of the owned cgroup, reaps the child, and completes workspace cleanup. The implementation retains the verified cgroup directory as a tombstone. An independent VM check can inspect its `cgroup.events` from the exact launcher's account and verify `populated 0`.

## Linux Client controller

For an operator-controlled candidate, see [scheduling, staging, retirement and recovery](../../guides/supervised-onion-rollover.md) and [additional Client recipients](../../guides/managed-client-recipients.md).

Set `HARW_ONION_ROLLOVER_CONFIG` to the private controller JSON on a Linux gateway with the `onion` feature and `onion = true`. The independently prepared publications must have private state and cache directories and their configured locators must match the existing keys. The configuration supplies the exact Client scope and recipient transport pin, the locator authority directory and public key, the journal directory, the genesis locator, and an independently retained journal checkpoint. First-time provisioning and recovery of a previously marked write use the explicit `provision` and `reconcile` settings respectively. When the isolated Internal role is configured alongside the managed Client controller, both publishers share one capacity inventory and release ingress only after both are live. Each lane with a configured candidate splits its capacity between the current publication and its candidate. Both lanes queue for the shared slot before writing a fresh signed reservation and keep serving their current receipts while waiting. The running candidate holds the slot until its shutdown or promotion is confirmed.

An optional proposal names a pre-provisioned locator, its offer lifetime and the drain budget. `commit_on_staged` explicitly authorizes switching after the exact enrolled recipient's candidate proof has been durably staged. The predecessor stops admitting new effects at cutover and retains admitted reply delivery until the signed drain deadline. On restart the controller verifies the pinned journal and publishes its committed locator. An unfinished reservation with a stage proof from an earlier process is signed closed.

An optional private, separate `recovery_directory` receives the verified, ordered offer/decision history as `client-recovery-<scope commitment>.json`. A successful startup checkpoint check, a durable commit, or an abort refreshes the artifact. The running controller retries a failed export while the journal remains verifiable. Distribute this signed artifact through the enrolled recipient's independent recovery channel. Live acceptance is pending.

## Linux Internal controller

Use the [local operator workflow](../../guides/supervised-onion-rollover.md) with the separate [Internal recipient](../../setup/onion-internal-recipient.md). For fixed services see [encrypted backups](../../guides/fixed-onion-backups.md).

`HARW_INTERNAL_PROBE_CONFIG` supplies the Internal locator, ServiceHandshake identity and independently pinned peers. An optional `[rollover_probe_policy]` binds the deployment, tenant, recipient, enrollment revision and policy revision. Its `peer_registry_digest` is the BLAKE3 digest of the compact JSON array of configured peers, in list order, with each record encoded as `node` followed by `public_key_hex`. Changing the probe file withdraws the installed peer admission. The policy field `additional` names up to three further required peers.

`HARW_AGENT_INTERNAL_ROLLOVER_CONFIG` can then name a separate private, signed Internal journal configuration. An optional candidate reserves a new identity before publication. A matching `commit` policy explicitly authorizes cutover after the exact ServiceHandshake proof is durably staged. The configured read-only readiness endpoint follows the committed locator. Internal and Client authorities, pins and recovery artifacts remain separately provisioned. The Internal controller writes an exact signed decision and a recovery bundle to its private exchange directory. The old Internal publication is withdrawn at its signed deadline before promotion.

The controller field `recipients` holds one role for each entry in `additional`, in the same order. The controller retains the enrolled roles as `required-internal-recipients-v1.json` in the primary journal directory and refuses a configuration that differs from them. See [additional Internal peers](../../guides/supervised-onion-rollover.md#additional-internal-peers) for adding, rotating and removing one.

### Recover one direct ChildInfo receipt

Use this when the sender still holds an unresolved delivery and the recipient
still owns the same running attempt. On Linux, the session listener needs
`onion-internal-probe`, `onion = true` and the independently enrolled
`HARW_INTERNAL_PROBE_CONFIG`. Point `HARW_SEALED_CHILD_INFO_CONFIG` at the
absolute path of the recipient's owner-only TOML file in its private directory.
The [recipient](../../../harw-cli/src/session_listener_internal_probe/child_info_local.rs)
reopens the existing grant, journal and protected checkpoint floor. Keep the
original endpoint credentials and keys in place. Changing pinned files while
the listener runs can withdraw admission.

1. Before registration, set `receipt_only` at the top level beside `job_root`
   and `lease_commitment`, before `[grant]`. Use a quoted, nonzero 64-digit
   hexadecimal BLAKE3-256 digest of **all original signed, sealed frame bytes**
   from the sender's outbox. Hashing just the payload, context or message ID
   selects the wrong bytes. Keep the frame and enrollment material private.
2. Omit `[broker]` for this registration. Combining the table with
   `receipt_only` fails configuration. Omitting `receipt_only` keeps the
   ordinary delivery policy. With the digest set, the [direct handler](../../../harw-cli/src/session_listener_internal_probe/child_info_recipient.rs)
   refuses every delivery, including the selected frame, and refuses receipt
   queries for all other frames. Peer, owner epoch, tenant, workspace, work
   attempt, lease and endpoint checks still apply.
3. Use the sender's [`DirectChildInfoSender::reconcile_pending`](../../../harw-session-remote/src/internal_probe/child_info.rs)
   on the same outbox. It queries with the original bytes. Never resubmit or
   reseal the message to recover a missing response. Only a verified signed
   `Consumed` or `RejectedAfterReservation` resolves the outcome. Consumption
   requires the exact committed transcript item and result digest on every
   lookup. A pending, denied or unavailable response leaves the outcome open.

For deliveries recorded by this recipient, receipt eligibility ends at the
earliest of the grant deadline, either endpoint credential's expiry, or ten
minutes after the frame's delivery deadline. Revocation or loss of the live
attempt can end access sooner. The extra time permits lookup only. Expiry
does not prove rejection or immediate erasure of stored bytes.

#### Protect the receiver checkpoint before upgrading

Direct and broker recipients both [retain the first published signature](../../../harw-session-remote/src/endpoint_credentials/replay/retained.rs)
for an eligible outcome. A lookup can therefore write local state even in
`receipt_only` mode. The first publication upgrades the bare `floor-v1.json`
checkpoint to include the active slot and its digest. Older readers reject
this format. Upgrade all readers of that floor before publication. A retry
of an already published outcome verifies and returns its original signed
bytes while the evidence and authorization remain current.

Keep `grant.checkpoint_floor` and `grant.journal` in separate private,
non-nested directories with absolute paths. Exclude the entire floor from
journal backups and restores. Protect its latest consistent contents
independently, including `floor-v1.json`, any recovery records and both
`child-info-receipts-a-v1.json` and `child-info-receipts-b-v1.json` when present.
Publication writes the inactive slot before switching the floor. An interrupted
write may leave an unselected file. Never choose by timestamp, promote a slot
manually, reset the checkpoint or restore an older floor with the journal.

If the [journal and floor](../../../harw-session-remote/src/endpoint_credentials/replay.rs)
disagree, or the selected receipt set is missing or fails its digest check,
preserve the outbox and both receiver directories for reconciliation. Direct
startup requires matching checkpoints. A failed receipt read gives no
authority to sign a replacement or to start another attempt.

**Acceptance status.** The [earlier live Internal check](../pr180-persistent-uia/04b-gateway-evidence.md#paired-cutover-checks-on-0223f844)
at `0223f844` verified the running-attempt restriction. Independent node
admission, refusal of delivery and second-frame queries, crash handling on
both sides of the slot switch, and byte-identical replay of a published
receipt after restart still need acceptance on the upgraded receiver.

## Opt-in desktop client-plane path

The v1 rollover transcripts use an independently provisioned ML-DSA-87 locator authority. The desktop client journal binds the signed reservation and decision to the exact enrolled service, transport keys, recipient, policy and prior route record. Aborts consume the reserved generation. A returning device can import an ordered signed abort chain. The journal requires an independently retained checkpoint on reopen, caps retained history at 32 decisions, and blocks writes and channel acquisition during uncertain recovery. Reconciliation resolves the original write outcome from the verified disk image. Production provisioning still needs a trusted checkpoint owner and a history retention policy.

The opt-in managed client reads the journal before acquiring a channel. Commit requires a fresh authenticated challenge response from the candidate locator over its own Arti client. The challenge binds the exact staged pin checkpoint. The cutover retires that journal's ready channels and in-flight dials and preserves other scopes and the network generation. The channel manager does not replay application operations.

On Linux, `HARW_ONION_ROLLOVER_CONFIG` selects a private local controller configuration. It binds one independently enrolled recipient and the exact installed NodeTransport and ML-DSA-87 locator authority pins. The authority reads an already provisioned `locator-authority.pk8` from its separate private directory and signs only this controller's reserved offers and decisions. The configuration supplies the generation-one record, dedicated authority and journal directories, independently retained controller checkpoint, and explicit generation storage and locators with matching existing Arti keys. A proposal specifies one candidate, bounded offer and drain windows, and whether to commit after the required peer stages. Client and controller checkpoints must be retained independently of the directories and backups they protect. A checkpoint kept with a restored journal provides no rollback floor.

The controller reserves the candidate before starting its supervisor. The fixed state and probe paths require the currently enrolled recipient on actual client-plane Onion ingress with a sealed transport key witness. The probe derives generation and route from that publication. The controller durably records the peer's exact staged checkpoint and challenge before signing a commit. It rechecks current enrollment and policy at decision time. The membership registry's global revision serves as the policy epoch, so an unrelated membership edit can conservatively invalidate a pending handover. Existing application rights remain with their current owner. After cutover, the prior publisher stops admitting new work and drains accepted replies to the signed deadline. A restart reads the committed locator from the journal. A pre-commit restart with staged evidence cancels its original reservation because the prior candidate process can no longer prove that observation.

The managed Session upgrade checks authenticated publication provenance for generations beyond one. SDK consumers explicitly mount a `ManagedRolloverTarget` on their existing `NodeContext` with a separate authority pin, private journal and independently implemented `CheckpointOwner`. They select it with `RemoteBuilder::managed_onion`. The same scope supplies Files and DoD. A live managed Session checks for signed handovers on a bounded cadence. The new connection retains the same logical source. Original application mutations and receipts stay with their existing owners.

CLI attach opts in per alias through a private file under the active remote profile's `onion-rollover-clients` directory. The filename is the lowercase BLAKE3 digest of the alias UTF-8 bytes followed by `.json`. Its fields bind the existing alias and genesis locator, exact route scope, independent authority public key, journal path, independent checkpoint directory and mount mode. Keep the checkpoint directory outside the profile and journal and preserve it in a separate restoration domain. `harw attach --host ALIAS --rollover-preflight` reports the local generation and authenticated controller counts and drain deadline for an existing mount. It sends no stage, commit or confirmation. Ordinary SDK builders and aliases still use their v1 route.

The client retains its new checkpoint independently before making an authenticated commit acknowledgment over the exact active candidate. The controller durably records the original receipt and reports the confirmed required peer count. A client recovering a lost response looks up that receipt before submitting the same acknowledgment if absent. This path does not start another rotation or resend application work. The old publisher drains to the signed deadline. The controller reports whether its required recipient confirmed before retirement.

An explicitly managed desktop target also supplies dedicated Terminal and operator command connections. Each fresh connection uses the verified generation and the same Arti owner. The normal Terminal, OS and fixed command grants are checked at the receiving service and again before effects. The cutover closes that target's old local sockets. Previously recorded terminal Open requests and command receipts are recovered by their original identifiers on a fresh authorized connection.

Fleet Worker application routes can use that same target for hosted turns and fixed processes. The Worker’s logical placement and original receipt selectors keep their genesis route. Its separately pinned control publisher uses the existing aggregate publication budget alongside the old and candidate client services. The Hub coordinator pin is independent. A saved process receipt continues to use the original Worker after a Hub handover.

Independent recovery distribution for offline peers remains a rollout gap. The state GET exposes the exact current reservation or last decision. Longer catch-up chains still need independent distribution. Live acceptance with real Terminal, fixed command and Fleet grants across a cutover remains pending.

## Android opt-in client role

The Android connection screen accepts a separate public rollover role for the selected, enrolled profile. The operator document uses version 1 and carries `genesis_locator`, `scope` and `authority_public_key_hex`. The app shows the full locator-authority fingerprint, deployment, tenant and recipient for explicit comparison before saving the role. The imported profile and its enrolled node key remain the logical identity.

Android stores the role and signed journal in its private no-backup directory. An independent Android Keystore opt-in marker and checkpoint watermark bind the exact profile, enrolled phone and locator authority. It retains a new marker before removing the old one. After interruption, the newest of two consecutive markers is checked against the signed journal. A lost or ambiguous floor requires recovery for that profile. A journal directory left behind before the first floor was retained requires operator recovery.

Managed Session, Files, DoD, Terminal and fixed commands use the phone's currently selected Arti owner and its existing channel manager. When VPN owns the route the probe, receipt and application dials all use the same protected Arti provider. Terminal and command sessions retain their own grants and read-only recovery of their original receipts. Older application inputs are never replayed during a reconnect. The original source visit and profile pin remain in place. The managed route has no direct fallback. Physical Android acceptance, protected producer rotation and independently distributed offline catch-up remain open.
