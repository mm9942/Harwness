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

Set `HARW_ONION_ROLLOVER_CONFIG` to the private controller JSON on a Linux gateway with the `onion` feature and `onion = true`. The independently prepared publications must have private state and cache directories and their configured locators must match the existing keys. The configuration supplies the exact Client scope and recipient transport pin, the locator authority directory and public key, the journal directory, the genesis locator, and an independently retained journal checkpoint. First-time provisioning and recovery of a previously marked write use the explicit `provision` and `reconcile` settings respectively. When the isolated Internal role is configured alongside the managed Client controller, both publishers share one capacity inventory and release ingress only after both are live. Each lane with a configured candidate splits its capacity between the current publication and its candidate. Both lanes queue for the shared slot before writing a fresh signed reservation and keep serving their current receipts while waiting. The running candidate holds the slot until its shutdown or promotion is confirmed.

An optional proposal names a pre-provisioned locator, its offer lifetime and the drain budget. `commit_on_staged` explicitly authorizes switching after the exact enrolled recipient's candidate proof has been durably staged. The predecessor stops admitting new effects at cutover and retains admitted reply delivery until the signed drain deadline. On restart the controller verifies the pinned journal and publishes its committed locator. An unfinished reservation with a stage proof from an earlier process is signed closed.

An optional private, separate `recovery_directory` receives the verified, ordered offer/decision history as `client-recovery-<scope commitment>.json`. A successful startup checkpoint check, a durable commit, or an abort refreshes the artifact. The running controller retries a failed export while the journal remains verifiable. Distribute this signed artifact through the enrolled recipient's independent recovery channel. Live acceptance is pending.

## Linux Internal controller

`HARW_INTERNAL_PROBE_CONFIG` supplies the Internal locator, ServiceHandshake identity and independently pinned peers. An optional `[rollover_probe_policy]` binds the deployment, tenant, recipient, enrollment revision and policy revision. Its `peer_registry_digest` is the BLAKE3 digest of the compact JSON array of configured peers, in list order, with each record encoded as `node` followed by `public_key_hex`. Changing the probe file withdraws the installed peer admission.

`HARW_AGENT_INTERNAL_ROLLOVER_CONFIG` can then name a separate private, signed Internal journal configuration. An optional candidate reserves a new identity before publication. A matching `commit` policy explicitly authorizes cutover after the exact ServiceHandshake proof is durably staged. The configured read-only readiness endpoint follows the committed locator. Internal and Client authorities, pins and recovery artifacts remain separately provisioned. The Internal controller writes an exact signed decision and a recovery bundle to its private exchange directory. The old Internal publication is withdrawn at its signed deadline before promotion.
