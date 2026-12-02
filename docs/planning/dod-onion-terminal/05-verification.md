# Verification and migration ledger

| Work | Status | Evidence / next gate |
|---|---|---|
| A0 baseline pinned | done | a6da2591, stacked base, dev unchanged |
| D1 F6 | source patch + tests written | cargo test -p harw-sentinel listener_history and listener_state; actual results pending |
| T1 terminal wire contract | source committed, unverified | Reuse the APK branch's existing versioned control and block codec; no endpoint or feature advertisement on this branch |
| D1 F7 | source patch + tests written | bounded runtime layout watch; CI/real host pending |
| D1 F8 | source patch + tests written | resolved target/build TCB allowlist and native dependency hull; full gate pending |
| D1 other findings/D2 | planned | review F1/F3, fixtures, real host |
| D3 | planned | dispatcher consumer + durable verdict tests |
| D4 | planned | Escalator, polkit, Warden factory, architecture gates, VM |
| T1 PTY/T2/T3 | planned | dependency and privilege review, Linux e2e |
| C1/R1/R2 | planned | independently admitted command and agent paths |
| U1 | planned | typed clients and negative scope tests |
| M2 DoD snapshot | source committed | 26bcd021: bounded typed read, exact startup grant, pinned Onion ingress; tests pending |
| M4 Android read view | source patch + UI | UniFFI, generation-fenced read, third home destination, real sensors/findings; no answer/feed yet |
| M1 stored model verdicts | source patch + tests written | separately negotiated bounded verified VerdictStore page, Android Decisions; not dispatcher journal |
| M1 Sentinel cursor replay | source patch + tests written | bounded pages and explicit gaps, independently negotiated feed; no dispatcher journal |
| M5 connected notifications | source committed; isolated JVM smoke 5/5 | foreground connection service polls bounded verified replay; generation-scoped private notifications, no durable phone cursor/FCM; Android integration pending |
| M3 exact question contract | source patch + tests written | persisted dispatcher occurrence revision, digest-bound resolve, expiry, stale/reopened/duplicate answer tests; no remote authority |
| M1 dispatch source attribution | source patch + tests written | v4 only when all triggers agree on sensor; explicit uid/loopback, v1-v3 still readable; no inferred attribution |
| M3 inbox/answer DTOs | source patch + tests written | bounded explicit owner epoch, exact question ticket, typed answer and durable-receipt contract; no Warden authority |
| M1 durable owner | source patch + tests written | one owner per canonical home; protected installed export, bounded cursor+dispatcher+receipt atomic state, explicit gap, restart/idempotency tests; no triage executor or host-global lock yet |
| M2/M3 host inbox and answer route | source patch + tests written | separately negotiated read inbox and typed answer, exact independent startup grant, live identity revalidation before durable commit, no Warden |
| M3/M4 mobile operator inbox | source committed | typed UniFFI, scoped Compose answer UI, Android device confirmation, exact retry and durable receipt reconciliation; no privileged authorization |
| M5 question alerts | source committed; isolated JVM smoke 5/5 | open-question baseline, revision dedup, expiry/withdrawal, scoped deep link; real Android pending |
| M1/M4 dispatcher journal | source committed + tests written | atomic bounded 256-event history, 64-row cursor pages with explicit gaps; recent incident membership and routing timeline, no full audit history |
| M5 dispatcher alerts | source committed; isolated JVM smoke 5/5 | connected replay of new starvation events and history gaps, no historical storm; real Android pending |
| M1 remaining triage worker / M6–M8 | open | restricted child executor and terminal verdict lifecycle, host-global coordination, TUI owner integration, FCM, multi-node, independent defense |
| V1 | not run | CI, physical Android, VM acceptance |

## Verification evidence
At head 961a7949, five isolated Kotlin tracker tests passed on the JVM.
The tested tracker and test sources matched Git blobs
63cd6914bd83d98d1f6aca62eca3fca5aceaf752 and
aca959cff9873045a2b07a69ea1865ed83edf59a byte-for-byte. The harness
used small local stubs for UniFFI records and JUnit assertions; it did
not compile Android, generate UniFFI bindings, or test real notifications.
No Rust toolchain was available; no CI check-runs were reported for that
head.

Five additional isolated Kotlin question-tracker tests passed on the JVM at source blobs
b8b41bf084d8b052b221f85d189a454f8d75ab9c and
e8be5f71beb6ae79091a5bdcce3a4f7ffcd1350b, byte-identical to Git.
The harness used local JUnit assertion/annotation stubs, not Android or generated bindings.
Five additional journal-tracker tests passed with the same isolated harness at
source blobs 00d4c18352a155d5c0d585494aa7056643d8c1c1 and
bf3ca7b2572144c0a108004dec6e02e19af0ea41, byte-identical to Git.
They cover initial baseline, bounded continuation, gaps, stale source and epoch changes.
This round: 10/10 isolated Kotlin tests; not a full Gradle or integration test.
The repository intentionally uses manual workflow_dispatch after local build; no CI run
was launched from this environment. No Rust toolchain or Android SDK available here.

## Verification commands (run at exact PR head)
cargo fmt --all -- --check
cargo test --locked -p harw-protocol terminal
cargo test --locked -p harw-sentinel listener_history
cargo test --locked -p harw-sentinel listener_state
cargo test --locked -p harw-sentinel unsupported
cargo test --locked -p harw-dod-rules listener_new
cargo check --locked -p harw-cli
cargo test --locked -p harw-dod-dispatch
cargo test --locked -p harw-dod-client
cargo test --locked -p harw-protocol dod
cargo test --locked -p harw-runtime dod_watch
# Generate UniFFI bindings using the repository's existing mobile build procedure,
# then run Android unit tests and build the APK before physical acceptance.
Then repository-native xtask architecture/privilege/operator-decision gates and existing CI workflows (discover exact command from current xtask docs). cargo deny, target/feature dependency review. No claims of green until logs exist.

## Mandatory acceptance
- Old client works against new server with terminal feature absent; no route advertised until mounted and authorized.
- Wrong pin, foreign tenant, missing grant, device demotion/revocation, stale generation and expired session refuse. Cloud Files grant alone is insufficient. Model principal cannot use human terminal; human device cannot fabricate agent principal; no default root.
- PTY resize/alternate-screen/SIGINT/EOF, input backpressure, output gap, bounded memory, multiple streams, no unsafe first-party code. Network switch and abrupt disconnect never replay input. Revocation terminates active and detached process, verified cgroup cleanup. Restart cannot target reused PID/cgroup. Real VM tests, no live host mutation.
- Command duplicates/ambiguous ack, cancellation and result placement; no execution on alternate target. Remote tools cannot widen sandbox or invoke privileged defense. No unapproved secret recording.
- Sentinel loss/overflow/degraded status visible; corrupted baseline emits finding before learning; fixture and kernel verification. Warden cannot target protected cgroup; stale target/nonce/digest/approval refuses; freeze/thaw/isolation/kill separately verified with disposable cgroups; rollback and audit failure tests.
- Physical Android: chat + Cloud Files + terminal concurrently, app background/foreground, rotation, reconnect, keyboard/resize, revoke, no stale window data. Test Linux CLI/TUI raw mode restore.
- Review PR diff, verify all tests, reconcile stacked base, independent security review; only then ready-to-merge. Do not automatically deploy or enable.

## Open decisions
PTY foundation and terminal emulator after dependency inspection; explicit non-root account mapping; exact session lifetime and quota defaults; root access excluded from v1; independent mobile defense approval deferred; trusted agent identity issuance; definitive protocol minor/feature only when route mounts. All proposed defaults are reviewable, not existing configuration.
