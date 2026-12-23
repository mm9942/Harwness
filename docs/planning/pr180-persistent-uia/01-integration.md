# 01 — Integration ledger and release gate

All three source heads are in the integration branch. The [source checklist](04-source-closeout.md) retains the acceptance work for each original PR. The delivery packages I0 and I1 in [chapter 20](20-unified-delivery-ledger.md) cover the inventory and the integrated baseline respectively.

## Wave I0 — Freeze and inventory

| Record | Pinned Git evidence |
| --- | --- |
| #177 → #178 | `6066f611e657aa2255490c3cec7cdcc481623427` is the base of #178 and an ancestor of its selected head `cbb0dcce7fddcccd93abc597c90fd3091d4b0d11`. |
| #178 → #180 | `34724298d18628cbaa85d2e627b1c73c32a09836` joins `470ce177` and the selected #178 tip. |
| #179 → #180 | `e4ad06eeac8dbc4e69afd581284c4ce5008eb200` joins `e56e29568b8061f046cb1df63a7d0faf78e4720c` and `bd234d170a3c954be53828e905aa33d5faa4134f`. The merge tree is `2c6a668b15f7388a7bd7508a1d3a98e199a78fbd`. |
| Reviewed candidate | `0338a78e04f62c7a664e89dbddfad1776992de7a` has tree `52da5a1431d563ed9997b3acf44016e55ea7f972`. The #179 merge commit is unsigned. Keep the candidate's provenance and the signed, linear landing requirement distinct. |

[The inventory](integration-paths.tsv) includes 1,059 unique paths across the three PR ranges and the full histories on both sides. The direct diffs cover 392, 178 and 156 paths, with 66 overlapping paths. The #179 base on `owner-mobile52` contributes a further comparison of 792 paths from the actual common ancestor `530c0bda`. These ranges overlap.

Reproduce the inventory from the repository root with a complete Git object store.

```sh
python3 -IB docs/planning/pr180-persistent-uia/integration_paths.py --check
```

The check compares mode and object ID, both parents, merge base, complete ranges and the recorded three-way preview. The initial review column stays pinned to `3d5200d1`. Rebuilding this table for a later candidate would erase the distinction between the integration choice and subsequent repairs. See [the decision matrix](01a-merge-decisions.md) for all 110 content and 75 add/add conflicts, associated changes through `faa14273` and the remaining tests. Of these 185 paths, 33 retained the first parent, 47 the second, and 105 combine changes. The 67 clean automatic merges still need behavioral verification wherever authority, recovery or compatibility crosses modules.

### Source recheck on 21 December

The GitHub PR records and Git refs agreed on the following open heads on 21 December 2026. All three source heads passed `git merge-base --is-ancestor` against the published #180 snapshot `65cd737521acfeb591509887e81602a5f7a0fe5b`, tree `e4ac864d9e074274e56d679b04774742bde193c6`. The two merge commits and their original path inventory still apply.

| PR | Comparison base | Reviewed tip | Direct paths | Remaining obligations |
| --- | --- | --- | ---: | --- |
| [#177](https://github.com/mm9942/Harwness/pull/177) draft | `a6da2591` | `6066f611` | 392 | [DoD, Terminal, Jobs and CLI](04f-177-closeout.md) and [Wave 2](04-source-closeout.md#wave-2-context-and-session-closeout) |
| [#178](https://github.com/mm9942/Harwness/pull/178) draft | `6066f611` | `cbb0dcce` | 178 | [Publishers, channels, recovery and custody](04e-onion-closeout.md) |
| [#179](https://github.com/mm9942/Harwness/pull/179) | `85f8ce9b` | `bd234d17` | 156 | [Android, DoD, mobile approvals and release](04d-android-closeout.md) |
| [#180](https://github.com/mm9942/Harwness/pull/180) draft | `42b85317` | `65cd7375` | 1,684 | [Shared release dependencies](20-unified-delivery-ledger.md#source-release-dependencies) and [AC-01–29](20a-acceptance.md) |

Counts refer to each PR's own base. Do not sum overlapping ranges. To repeat the live comparison, fetch the integration branch and check out the published tip or a descendant with full history. Use the configured GitHub remote name in place of `github`.

```sh
python3 -IB docs/planning/pr180-persistent-uia/integration_paths.py --check --remote github
```

This optional read compares the three pull refs, their baseline branches and `dev` with the pinned revisions. It checks that #180 and its branch agree, retain the reviewed integration and are included in the checkout. The default `--check` remains offline. Confirm actual PR targets, open state, required checks and independent review on GitHub separately. When a base or source changes, review its new diff and update the dispositions before refreshing any pin. A linear transfer to `dev` needs the [separate landing check](#wave-i3--pr-structure).

## Wave I1 — Cross-cutting behavior

| Area | Paths / ownership | Required behavior |
| --- | --- | --- |
| Approval lifecycle | harw-protocol/src/approvals.rs, session_wire.rs; harw-session-host/src/{approvals,durable_approvals,host,fanout,tool_host}.rs; harw-session-driver/src/bridge.rs; harw-session-store/src/approval.rs; harw-session-ws/src/{codec,upgrade}.rs; harw-tool-plan/src/{ask_user,provider}.rs | Combine #177 restart interruption and exact parked-turn binding with #179 deadline rejection, structured questions, replay across independent chats. No duplicate approval, no resolving on behalf of actor, no resuming unrelated turn. Independent requests survive restart. |
| Runtime and role resolution | harw-runtime/src/assembly.rs; harw-core/src/turn_loop/mod.rs | Preserve narrowing, existing role/spawner and approval paths; add no assistant behavior in the merge commit. |
| Remote route and terminal | harw-session-remote/src/{conn,connector,terminal}.rs and tests; harw-node-listener/src/terminal.rs; harw-onion/src/client/{mod,isolation}.rs; harw-terminal/src/{broker,launcher,local}.rs, launcher/cgroup.rs; harwness-sdk/src/terminal.rs; harw-tui/src/app/remote_terminal/mod.rs | Independent Hub trust, exact pinned publication, signed successor proof and retired-carrier receipt recovery; service-owned terminal attachment, exact writer revocation, actual PTY input byte acknowledgment, #179 echo timing and circuit isolation. Never reissue uncertain Open/input automatically. |
| DoD | Android DodAlertTracker, DodJournalTracker, DodNotifications, DodScreen; #177 nft rule readback and Warden gates | Preserve the exact single-rule reader, durable audit, read-only view, and explicit Polkit/receipt. Complete hook/table-state verification, VM enforcement and TCB review as a separate closeout item. |
| Android orchestration | MainActivity, HarwConnection, HarwConnectionService, WorkspaceScreen, SessionConversation, AndroidCloudFilesSources, ConnectionScreen, strings and revocation tests | Keep Beta73 UI/navigation and foreground service lifecycle; port transport capabilities without coupling Activity to service-owned attachments. Keep exact source generation in callbacks. |
| Native / dependency graph | Cargo.lock; mobile/rust/Cargo.toml, Cargo.lock, src/{core,lib,projection,types}.rs, core/{route,cloud_files}.rs; harw-mobile-core/src/lib.rs | Resolve manifests before regenerating both lockfiles; validate actual feature matrix and generated UniFFI. No stale binary or reused bindings if ABI changes. |

Review non-overlapping changes against both parents. Preserve source commit signatures and follow the current signing policy for the landing.

## Wave I2 — Baseline acceptance

| Integrated evidence | Exact scope |
| --- | --- |
| Linux compilation | `e4ad06ee` compiled CLI with the Linux product profile, Node Listener, Session Daemon, Warden and Escalator, including managed terminal rollover and Internal Onion. |
| Carrier regression | `carrier_retirement_closes_idle_dedicated_io` passed with managed Onion, terminal and operator-command support. |
| Android native compilation | `8a7586e6` passed the ARM64 NDK compile check with Local Llama, Android VPN, Fleet Hub publication and the private UIA vault bridge. Kotlin/JVM tests, APK packaging and physical-device acceptance remain open. |

- Use [the source closeout checklist](04-source-closeout.md) as the validation ledger. Record per-package, exact-SHA and real-environment results before claiming source-plan closure.
- Use exact integrated SHA. cargo fmt --all -- --check; cargo metadata --locked; cargo check/test workspace with supported platform feature matrix; existing xtask architecture/edge/spawn/privilege/dependency/Warden/native-build/operator-decision gates; existing clippy/quality/Sonar workflows. Discover exact repo commands; do not invent green results. Preserve forbid(unsafe_code) baseline and reviewed existing FFI boundaries.
- Run targeted session-host/store/driver, WorkDriver lane/recovery, TUI PTY, plan dialog, protocol codec compatibility, SDK/remote reconnect, node-listener/rollover/Hub proof, DoD/terminal suites. Compare with existing source test evidence (not additive test counts).
- Live: authenticated Tor dual publication, real signed Client cutover, independent Status Hub read and current publication fence, stale Hub must not stop chat, terminal receipt recovery on disposable VM with separate accounts and delegated cgroup v2, actual DoD VM authorization and rule readback.
- Android: regenerate native library and UniFFI against integrated tree, debug/release ARM64, test local/remote multiwindow and approval replay on real Tor, app background/force-stop/rotation/reconnect, Android 9/10 credential handoff, current handset, stable update signature and migration from Beta73. Verify feed and artifact hash before controlled release; no deployment from this plan.
- Earlier branches reported a GitHub Actions billing lock. No workflow runs were returned for `0338a78e` on 2026-12-13. The cause for this revision is unconfirmed. Keep all required checks open until the service reports their results.

### Static analysis on `0338a78e`

The [PR quality gate](https://github.com/mm9942/Harwness/pull/180#issuecomment-7663663931) failed with security C and reliability C. This table maps the ten returned bug and vulnerability records to candidate repairs. The line numbers refer to the scanned revision. The later checkpoints below record the hosted follow-up and the remaining acceptance work.

| Reported rule and path | Sonar issue keys | Candidate change and regression |
| --- | --- | --- |
| `pythonsecurity:S8707` in `scripts/verify-owner-host.py` L71 and `scripts/provision-owner-profile.py` L120 | `AaJtAiO72JiwiDhID4zz`, `AaJtAiO22JiwiDhID4zv` | `faa14273` checks directory ownership and access on descriptor-relative reads. Test outside paths, symlink components and writable parents in [the owner fixtures](../../../scripts/tests/test_owner_profile_provision.py). |
| `python:S2612` in `scripts/verify-owner-host.py` L136 | `AaJtAiO72JiwiDhID4zy` | `faa14273` stages the verified artifact for its owner only. Verify permissions, digest and rejected inputs with the same fixtures. |
| `rust:S7493` in `harw-agent-runner/src/brokered_child.rs` L796 | `AaJtAiX92JiwiDhID40F` | `0989719f` awaits the private socket permission change before handing out a pin. Run `private_broker_is_restricted_before_accepting_the_owner_peer` under the Linux worker features. |
| `kotlin:S899` in `CloudFileHandoff.kt` L81–82 and `ChatFileRequests.kt` L93 and L140 | `AaJsdHpzKfqhY_KdLdhy`, `AaJsdHpzKfqhY_KdLdhz`, `AaJsdHouKfqhY_KdLdhs`, `AaJsdHouKfqhY_KdLdhr` | `dcf7251a` revokes the transfer grant and retires the owned private copy. Exercise revoked, delayed and failed handoffs. |
| `kotlin:S899` in `ChatFiles.kt` L164 and `ChatFilesTest.kt` L137 | `AaJsdHk0KfqhY_KdLdhJ`, `AaJsdHq3KfqhY_KdLdh8` | `dcf7251a` distinguishes absence from failed deletion and keeps failed cleanup pending. Run [ChatFilesTest](../../../mobile/android/app/src/test/kotlin/dev/harw/mobile/ChatFilesTest.kt) in both variants. |

### Integrated checkpoint `07b41539`

The [draft branch](https://github.com/mm9942/Harwness/commit/07b4153977d2c1b7378de251c849d82a413884cb) includes the three selected source heads and the first V0 implementation. GitHub accepted the update to the protected feature ref under its configured exception and identified unverified signatures, the direct update and pending or missing checks. The local architecture gates checked dependency edges, privilege rules, Warden dependencies, architecture, process creation and operator decisions. This is separate from the hosted review and production acceptance.

SonarCloud reported security C as the remaining failed condition on this checkpoint. The open bug and vulnerability query on 2026-12-13 returned `AaJtAiO22JiwiDhID4zv` and `AaJtcJj4As383l2ySyPy`, both `pythonsecurity:S8707`. Nine of the ten earlier records were absent from the returned open set. `b73c73ab` makes the installed and build-input readers use the same anchored traversal. They match directory entries under checked descriptors, reject special files and multiple links before opening, and compare the selected and opened inode. All 14 local Owner script tests passed, including replacement during open. The next hosted scan is recorded below.

### Integrated checkpoint fbb477ec

[SonarCloud passed](https://github.com/mm9942/Harwness/runs/150920422742) for [`fbb477ecdb55ecfcdcb2ad089879729600b515ce`](https://github.com/mm9942/Harwness/commit/fbb477ecdb55ecfcdcb2ad089879729600b515ce) on 2026-12-13. The open PR issue query returned zero bugs and zero vulnerabilities. The 328 remaining maintainability issues comprised 211 critical, 71 major and 46 minor findings. The largest categories were 123 Kotlin and Rust complexity findings, 73 Rust wildcard imports and 33 Rust redundant closures. Prioritize grant and receipt handling, request parsing, background job authority and Android lifecycle code. Recheck the gate and remaining issues on the eventual landing revision. GitHub returned no Actions runs for this commit.

The integration checkout also passed a locked offline Linux `cargo check --tests` covering the 19 packages below, including the live Onion test targets. This compiles test code. Executed tests and live environment results require separate evidence.

```bash
cargo check --locked --offline --keep-going -j2 --tests \
  -p harw-cli -p harw-runtime -p harw-local-host -p harw-node-listener \
  -p harw-session-host -p harw-session-ws -p harw-plan-bridge -p harw-tui \
  -p harwness-sdk -p harw-plan -p harw-memory -p harw-session-store \
  -p harw-session-remote -p harw-provider-http -p harw-protocol -p harw-core \
  -p harw-job-runtime -p harw-agent-runner -p harw-onion \
  --features harw-cli/linux-product,harw-cli/onion-agent-tools,harw-cli/onion-child-info-broker,harw-node-listener/live-onion-terminal-rollover,harw-node-listener/live-onion-internal
```

### Integrated checkpoint 9ef55019

The 20-package Linux check passed on [`9ef5501969e08cedef0e39b731bd0436f28b0dc4`](https://github.com/mm9942/Harwness/commit/9ef5501969e08cedef0e39b731bd0436f28b0dc4). Use the `fbb477ec` command above with `-j1` and an additional `-p harw-ops`. It includes test targets without executing them. The repository gates passed with 3,782 dependency edges, seven privilege checks, 55 Warden dependencies, 3,156 architecture checks, 2,436 spawn checks and 186 operator decisions. The inventory verified the recorded 20 decisions and all 29 acceptance links.

[SonarCloud passed on this exact revision](https://github.com/mm9942/Harwness/runs/150943586745) at 05:16:21 UTC on 2026-12-13. The open issues returned for this PR were all maintainability findings, with 201 critical, 70 major and 46 minor. Total findings dropped from 328 to 317. The severity mix still merits review. No workflow runs were returned by GitHub Actions for this SHA when checked at 05:31 UTC. The hosted Sonar result covers only this revision.

### Later integration evidence

At `55ecd6dcb6cbd5fa6d60358914da0c409c7e4190` the local architecture gates passed, including 2,456 spawn checks. The Owner provisioning suite passed 14 tests and the mobile script suite passed 23 tests. All 132 Android values XML files parsed. All 15 shell snippets in the V0, Persona and WorkDriver instructions passed syntax checks. The script changes through `ccb7c77b` passed 25 release, 3 simulated notification, 15 Owner provisioning and 24 mobile script tests. These results cover the helper scripts and local fixtures only. Signed APK, real update delivery and device behavior each require separate evidence.

### Later checkpoints after f5993e8a

- The [hosted analysis on `f5993e8a`](https://github.com/mm9942/Harwness/runs/150976936771) failed the new-code reliability threshold on December 13 at 07:21 UTC. The issue query for PR 180 returned two Rust S7493 findings, both blocking reads in the lost-acknowledgment transport fixture. Change `4eab880c` moves the reads to Tokio and enables its filesystem feature in test dependencies. Both subsequent hosted checks passed.
- On `d8eb0c689411bbaf3fac06515c06350f04ff0b87` (tree `10da5d6c8f8f39a3a2c778850748afa151ee034d`) the 24-package locked offline Linux `cargo check --tests` passed. The command below specifies the package and feature scope. This verifies compilation of test targets. It leaves test execution, remaining workspace members and other platform profiles open.
- [The hosted gate passed on `3487c162a1c5174b63e8f1ce83d8b7d13342585d`](https://github.com/mm9942/Harwness/runs/151028117188) at 10:19:55 UTC. The PR issue inventory contained 314 maintainability findings and zero open bugs or vulnerabilities.
- [The hosted gate also passed on `cb6c64e398ed222ac50baad6e70d17871d3ab219`](https://github.com/mm9942/Harwness/runs/151047802124) at 11:27:18 UTC. The PR query returned 316 maintainability findings (211 critical, 58 major and 47 minor), zero open bugs and zero open vulnerabilities. The separate hotspot query returned zero. GitHub returned zero Actions runs for this SHA. The branch update used an exception to repository rules, including the signature requirement. The draft remained blocked for landing. Keep signed final history, CI and independent review as separate requirements.
- On `cb6c64e3` (tree `f5c28c1c2eb6d86b1b9f3ef45d4b1825c01259fc`), adding `-p harw-dod-client` to the command below passed the check for 25 packages including test targets. All local architecture gates passed with 3,782 dependency edges, 3,156 architecture checks, 2,459 spawn checks, 186 operator decisions and 55 Warden build checks. The same 67 helper tests, 132 resource XML files, 30 shell blocks, 352 local planning links and path inventory passed. Retain the [release-specific checks](04c-dod-android-evidence.md#signed-beta-74-and-ota-delivery) at their own source revision.
- On `d201aa019ba60e99573962d6f5138622d816eb2f` (tree `a1ec84244634133ef3aed093cd60981dd2821d71`) all local architecture gates passed. They covered 3,782 dependency edges, 3,156 architecture checks, 2,459 spawn checks and 186 operator decisions. All 67 helper tests passed, including 25 release, 3 simulated notification, 15 Owner provisioning and 24 mobile tests. The inventory, 132 values XML files, 29 shell blocks and 345 local planning links passed their structural checks. See [the distinct mobile candidate results](04c-dod-android-evidence.md#mobile-core-execution-on-7f965f91).
- On `32d553b1137d4a27e439eb7607c50658748a1173` (tree `6ea174bab869283dfc737b89baaa6a568081c745`) the local architecture checks passed, including 3,782 dependency edges, 3,156 architecture checks, 2,457 spawn checks and 186 operator decisions. There were 25 release, 3 simulated notification, 15 Owner provisioning and 24 mobile script tests with no failures. The 132 Android values XML files parsed. The inventory, document links and 22 shell blocks in the VM, V0, Persona and WorkDriver guides passed their structural checks.

```bash
cargo check --offline --locked --keep-going -j1 --tests \
  -p harw-cli -p harw-runtime -p harw-local-host -p harw-node-listener \
  -p harw-session-host -p harw-session-ws -p harw-plan-bridge -p harw-tui \
  -p harwness-sdk -p harw-plan -p harw-memory -p harw-session-store \
  -p harw-session-remote -p harw-provider-http -p harw-protocol -p harw-core \
  -p harw-job-runtime -p harw-agent-runner -p harw-onion -p harw-ops \
  -p harw-agent-compiler -p harw-agent-dsl -p harw-registry-defaults -p harw-cloud-gateway \
  --features harw-cli/linux-product,harw-cli/onion-agent-tools,harw-cli/onion-child-info-broker,harw-node-listener/live-onion-terminal-rollover,harw-node-listener/live-onion-internal
```

### Directory and source review on 1d854b55

On 2026-12-15, the GitHub pull request and local Git objects agreed on `1d854b553418109946add175c74d0f76f050b0ff`, tree `b0b56486648b1805980f8fbc8d62776245db7d9d`. Git verified that each selected source head and the pinned `dev` were ancestors. All three source pull requests were still open. No source head or base had changed. The clean inventory run covered 1,059 unique paths, 66 overlaps, 185 conflicts, 67 clean automatic merges and 20 merge decisions. The checklist still has 29 acceptance chains.

The offline local `xtask gates` executable passed on that checkout with 3,782 dependency edges, seven privilege checks, 55 Warden dependencies, 3,156 architecture checks, 2,465 spawn checks and 186 operator decisions. The Warden native-build check retained its documented exceptions. All 67 Python tests passed across release (25), mocked notification delivery (3), Owner profile setup (15) and mobile tooling (24). Parsing covered 132 resource XML files and 391 local planning links. These checks do not measure runtime coverage. The [directory and pending approval tests](04c-dod-android-evidence.md#mobile-directory-tests-on-1d854b55) ran separately.

[SonarCloud passed](https://github.com/mm9942/Harwness/runs/152941811232) with zero open bugs, vulnerabilities or new hotspots. It reported 323 maintainability issues (216 critical, 59 major, 48 minor), 0.6% duplication and 0.0% measured coverage on new code. The Actions runs API returned zero workflows for this SHA. GitHub accepted the review-branch push under an existing exception and reported a protected ref, a PR-only rule, absent `copilot` deployment, pending code scanning and 16 unsigned commits since `388464f2`. Local signature inspection returned `N` for all 16. The [landing review](04-source-closeout.md#integration-exit-criteria) still applies.

### Integrated checks on 16 December

The Linux runs used the locked graph, debug symbols and incremental state disabled, isolated local state, and separate network-enabled [live Tor fixtures](04b-gateway-evidence.md#further-signed-cutover-and-recovery-runs). No private profile was part of the test input.

| Commit and tree | Observed coverage |
| --- | --- |
| `90417624440840abb8ff1c58df3a7052c6d0fe33` / `81973c7031f620ee15de8f682413f89a0c8443a0` | 4,612 library tests passed, 18 ignored across CLI, Cloud Gateway, Onion, Protocol, Runtime, Session Host, Remote, Store and TUI. Cold setup, three detached processes and three PTYs passed separately. [SonarCloud passed](https://github.com/mm9942/Harwness/runs/153077330000). |
| `89710b7da755de6cd6843b6229a8a841cf04cc13` / `49cbbb4e0d8c02ece073b9ddd6cf8c11a4ac89fb` | 3,384 library tests passed, 16 ignored across CLI, Cloud Gateway, Session Host and TUI. Cold setup, three detached processes and three PTYs passed separately. [SonarCloud passed](https://github.com/mm9942/Harwness/runs/153095269864). |
| `fa1a30f3001ff828ca9b11237a6657cae5dc1a06` / `d0292ec628f9b9590ab81515c2519fed5617df87` | Two failures in the extended local suite. The SDK accepted a malformed work identifier. A listener test tore down a connection before its shutdown finished. `448e3124` validates the work key separately from display text. `144edade` awaits the HTTP close after the expected refusal. |
| `0de711910f08b627a9322189e8c4b84ad2adc3fb` / `a27e77401aa83a2af304f2c2edd207ce903acfaa` | Local architecture gates passed for 3,782 edges, 7 privilege checks, 55 Warden dependencies, 3,156 architecture checks, 2,482 spawn checks and 186 operator decisions. Release, notification, owner provisioning and mobile scripts passed 70 tests. The inventory verified 185 conflict paths, 20 decisions and all 29 acceptance links. |
| `0223f844927e8a17b425c3288c6b674c18c597ef` / `afd0ff2b492b0cf24ab4d4dbd441eb5d58e1725e` | The same twelve-library set passed 4,831 tests with 19 ignored. Another 30 integration tests passed with eight ignored, plus three detached worker and three PTY scenarios. See [the Tor results](04b-gateway-evidence.md#paired-cutover-checks-on-0223f844) for separate network tests, failures and retries. |
| `d2fc3ffd46be67ec1f2e28a970c176c5f77cd6df` / `e8d09e27229443631105e4e9b6d93b4ead03176a` | Documentation changes only since `0223f844`. The [SonarCloud check](https://github.com/mm9942/Harwness/runs/153127093877) passed. |
| `2207eb131227172ab52760c1fac235d0349de70c` / `168d4ce8c3c80e5879178b8545b5b69e192ea37b` | 4,835 library tests passed with 20 ignored and 30 integration tests passed with eight ignored. The three detached-process cases and three PTYs passed. See [the additional Tor cases](04b-gateway-evidence.md#lost-acknowledgment-and-dual-source-checks-on-2207eb13). |
| `ca958f3ac14fbe7f00c7d5f4d6918d163d2c263d` / `8e8785d6b27fe672c9d874a52a0544195084cc81` | The same six local architecture counts as `0de71191` passed. The script suites passed 73 tests, including three checks of the WorkDriver pane matcher. The planning inventory verified 185 conflict paths, 20 decisions and all 29 acceptance links. |
| `e96da2e6381c98be62b182653b60713af46d3a54` / `1382d81fcb727d6f4d41607ce59e9d55cdf4c4fc` | 6,225 tests passed and 23 were ignored in 15 libraries. Another 32 integration tests passed with nine ignored, plus the four detached-process cases, three WorkDriver PTYs and two [real Tor cases](04b-gateway-evidence.md#reviewed-device-start-and-lost-reply). |
| `e2d6aea7f721756d2382fa0bfbea69f0be72e06e` / `5d18e8095528cbe5f40e45d349dba55bccf98472` | 6,237 passed and 24 were ignored in the same 15 libraries. The 32 integration tests, four subprocess cases and three PTYs passed again. Two [live Tor device starts](04b-gateway-evidence.md#reviewed-device-start-and-lost-reply) passed separately, including the deliberate loss of a start reply. |

The 15-library set adds Job Store, Ops and Telegram transport to the twelve below. Subprocess cases include a personal Goal parked for approval across gateway restart. The process fixture now correlates the exact tool result across trailing context frames and checks the resumed lease. The [hosted check on `6af45005`](https://github.com/mm9942/Harwness/runs/153213176829) reported Reliability C. The blocking file removal in the live test moved to asynchronous I/O in `bbb321ab`. Consult each later hosted run separately.

At `0de71191`, 4,829 tests passed and 19 were ignored in twelve libraries. The set extends the nine at `90417624` with Node Listener, Session WS and the SDK. Another 30 integration tests passed across the public history API, SDK node session, listener identity and the cold personal setup, with eight ignored. Three isolated worker cases and all three PTY scenarios passed. [SonarCloud passed](https://github.com/mm9942/Harwness/runs/153110937600). [The separate Tor runs](04b-gateway-evidence.md#recovery-checks-on-0de71191) include one failing desktop replay.

The local counts exclude separately launched process, PTY and real network tests. A passing inventory verifies the presence and consistency of the tracked decisions. Each acceptance chain still needs its own outcome.

### Hosted checkpoint on 1dbacc61

[SonarCloud](https://github.com/mm9942/Harwness/runs/153379897855) passed on `1dbacc6103edc8e348d82a381b7cb06ecf1e6ea4`. This checkpoint includes exact paused WorkDriver approval recovery, separate authorization for viewing a Persona revision and the static Hub recovery procedure. All three source tips remained ancestors. Branch policy exceptions reported at push and pending scan or deployment checks require independent review before integration.

The [signed Beta 78](04c-dod-android-evidence.md#signed-beta-78-and-ota-delivery) and [static Owner check](04b-gateway-evidence.md#static-owner-deployment-on-16-december) use earlier commits. Each entry names its own tested artifact.

### Linux, direct xAI and live network checks on 6c6a1508

The [hosted analysis](https://github.com/mm9942/Harwness/runs/153401062115) passed on `47746be4` before the next code changes. On that earlier revision 73 script tests passed and the architecture gates checked 3,782 dependency edges, 3,156 architecture items and 2,513 spawn sites.

The Linux matrix at `6c6a1508` compiled 17 library suites, the CLI and four integration test binaries. The initial compiler exceeded the isolated build group's memory limit. A single-job retry with a larger memory allowance completed. Of the ordinary library tests, 6,824 passed, three failed and 30 were ignored. The three failures were the host overview test's incomplete private launch and two CLI activity tests expecting a fresh claim following cancellation and retry. The [follow-up](https://github.com/mm9942/Harwness/commit/991a107520319fbf3f10ad88e02c78fda656d0f0) retains refusal of a missing private route and stale retries.

The four integration binaries passed 33 tests and skipped nine opt-in tests. Five separately enabled subprocess cases and all three WorkDriver PTY checks passed. The [eight live Tor cases](04b-gateway-evidence.md#independent-readers-and-internal-proof-recovery-on-6c6a1508) include one successful repeat after a failed initial dial.

The 511 passing HTTP provider tests include `device_chat_grok_46_omits_output_limits_only_on_direct_foreground_requests`. A test-only transport inspected serialized Chat and Responses bodies before dispatch. Direct xAI foreground requests omitted all three output limit fields with streaming enabled or disabled, including custom route names. Other destinations, child requests and summaries retained their budgets. No provider account, billable request or physical Android device was used.

### Repeat on 991a1075

On 16 December, the clean Linux checkout at `991a107520319fbf3f10ad88e02c78fda656d0f0` (tree `83bc567cca86e06e0519b2b5e64f425d9949d7e6`) passed all three previously failing cases in the same 17-library matrix. The ordinary suites passed 6,831 tests and left 32 opt-in cases disabled. Four integration binaries passed 33 tests and skipped nine. Five separately selected CLI subprocess tests and the three [WorkDriver PTY checks](04-source-closeout.md#foreground-and-detached-tests-on-16-december) passed. Keep the separately counted [Tor failures and successes](04b-gateway-evidence.md#tor-repeat-on-991a1075) with this revision.

The ordinary run included three new boundaries.

- [Account isolation](../../../harw-cli/src/personal_uia_recall/isolated_stores/dispatch/account_isolation.rs) checked which fact stores were touched, then the prompt and reply on a synthetic provider. An identically named UIA in the same tenant could not exchange grants or reuse a prepared disclosure across accounts.
- [Reflection](../../../harw-cli/src/personal_uia_cycle/reflection_evidence_tests.rs) took verified, instruction-like evidence through an explicit local review. A fresh read remained permitted, child admission stayed denied and the hashes of the technical decisions remained unchanged. This path does not use a model.
- [Four simulated Owner reports](../../../harw-cli/src/session_serve_remote/tests/four_reports/withdrawal.rs) lost observe authority after the Owner proof. The Hub refused the pending status and the next request. The unrelated Chat link remained live.

### Linux checks on dd7be216

On 16 December, the clean Linux checkout at `dd7be216f68c860d1b6874670751ea325eef43c7` (tree `498963fc4a77f1d9ea0f04897141cc5a30f1a400`) compiled the CLI, 17 library suites and four integration binaries using the locked offline graph. The selected CLI features included `linux-product`, `onion-agent-tools` and `onion-child-info-broker`.

| Scope | Observed result |
| --- | --- |
| Ordinary libraries | The first run passed 6,834 tests and failed the cold index read for 3,000 sessions at 313.459 ms against a 300 ms limit. Thirty-two tests were disabled. The same test passed five times in isolation and again in a full repeat of all 1,449 enabled CLI tests. The combined passing set covers 6,835 tests across the 17 libraries. The timing limits were unchanged. |
| Integration | `personal_uia_setup`, `node_session`, `listener_identity` and `assistant_history_api` passed 33 tests and skipped nine. |
| Process recovery | Five additional CLI tests passed. A detached submitter and a Goal launcher exited, a killed cycle worker stayed fenced, and two approval tests exercised coordinator restart and loss of a waiting process. |
| Terminal | Three detached WorkDriver PTY checks passed for decline, Goal and Plan. Four additional TUI PTY cases passed for busy input, stale chat and modal input, and release of a silent reader. Device echo latency remains unmeasured. |
| Local gates | The architecture tools checked 3,782 dependency edges, seven privilege entries, 55 Warden dependencies, 3,156 architecture items, 2,521 spawn sites and 186 operator decisions. The existing native build exceptions remained in effect. All 83 selected script tests passed. The source inventory still classified 185 conflicts and 67 automatic merges. |

The tests also repeated the [account, reflection and observe-grant checks](#repeat-on-991a1075) and the [direct xAI transport assertion](#linux-direct-xai-and-live-network-checks-on-6c6a1508). No production provider was queried. See [the distinct Tor runs](04b-gateway-evidence.md#profile-following-and-recovery-on-dd7be216) for the debug worker failure and the corrected path.

The [hosted check on 27d083b7](https://github.com/mm9942/Harwness/runs/153472093329) failed on synchronous file operations in asynchronous fixtures. [7d74c561](https://github.com/mm9942/Harwness/runs/153485309338) passed after moving those operations off the executor. A subsequent finding in the PTY helper led to explicit selection among the three supported cases. [2046cb67](https://github.com/mm9942/Harwness/runs/153503363450) passed. [dd7be216](https://github.com/mm9942/Harwness/runs/153545588748) also passed. The GitHub Actions query for this revision returned no runs. The integration branch accepted unsigned commits under a branch-rule exception. The landing tree and its independent review remain open.

### Linux repeat on c5d69dd8

The next clean checkout `c5d69dd8e8e14de494b02986fad551e68dffcc75` (tree `c98d39150d34b6068dbbc76854ed856ce7b7482e`) changed only the profile-following test. All 6,835 ordinary tests passed in the first run, including the cold index read. The 17 libraries left 32 cases disabled. The four integration binaries passed 33 tests and skipped nine. All five separately enabled CLI subprocess checks and seven PTY checks passed. The [extended receipt test](04b-gateway-evidence.md#saved-receipt-across-a-model-change) used a fresh Tor deployment. The other Tor results belong to the revisions recorded above.

### Automatic merge review

On `f5993e8a9b9e3af7daec937feb2cd473429cc97b` (tree `a5cb8b2e43e96f1fece90109fbedf38428fb2f9d`), compare the [inventory](integration-paths.tsv) with the pinned bases, both parents, merge `e4ad06ee` and initial review `3d5200d1`. The 67 automatically merged paths include 59 plain merges and eight with recorded adjustments. In the merge, 42 combined both parents, 17 matched the second parent and eight matched the first. On this checkpoint 41 remained identical to the merge and 26 had since changed. All 67 were compared at the source level using entries, declarations and lines added by the parents. The separate [conflict decisions](01a-merge-decisions.md) cover the 185 conflicts.

Manual tracing of potentially missing behavior covered Android chat file scope, structured questions, shell input and zoom, the two saved Onion addresses, file access and idle revocation. The removed TUI runtime accessor, HTTP admission check and Warden default adapter now have project-scoped, request-scoped and exact-target replacements respectively. A hosted approval could pass its deadline while waiting to write the ledger. Changes `91c853de` and `d8eb0c68` check the active host and the exact question and deadline during resolution. Repeat [AC-06](20a-acceptance.md#ac-06) on the candidate. A source comparison cannot establish device timing, recovery or live enforcement.

## Wave I3 — PR structure
Separate commits for integration, regression fixes, identity/entry policy, model config, observation, durable orchestration, mobile settings, mobile Inbox, tests. Keep each runnable. Include migration ledger with PR/source SHA, code/tests and status. Re-evaluate current heads before merge; if source PRs continue, explicitly incorporate their newer commits or document exclusion with owner approval. Do not mark ready, merge dev, close PRs, publish OTA, or restart live services until actual acceptance and operator review.

The multi-parent integration ref preserves exact source ancestry for review. GitHub accepted updates to that candidate under its configured exception. The `dev` landing requires the normal signed, linear review path. If the approved method is a squash or an equivalent linear transfer, record and verify the source SHA and accepted integrated-tree mapping to `dev`, and rerun required exact-head gates before retiring the original PRs.

## Earlier Personal UIA evidence

- Rust tests passed for the UIA wire vocabulary, memory routing, persona schema, durable trigger persistence and exact-approved Intent Cycle handoff. The handoff leaves execution and durability to the existing JobStore and worker.
- The Web typecheck, production build and 148 tests passed with Next 16.5.1, TypeScript 7.0.2 and Vitest 5.1.2. The personal assistant entry shows the absence of an authorized selection. Its authenticated backend remains a separate integration gate.
- The first host and runtime contract binds a personal instance to one canonical transcript, a coordinator and the exact approved model route. The attached caller supplies fresh authority for each turn. The transport must mount a live grant provider and deliver verified receipts before the personal conversation acceptance matrix is complete.
- The architecture gates passed after duplicate package policies and obsolete process exceptions were reconciled in `8c3c056c`.
- The host history regression passed before `95ed9475`. It covers a separate ReadConversation grant, config revision fencing and append-stable pagination. `cca3ceaa` compiled the protocol, WebSocket and Node Listener test targets for the dedicated Onion reader. `8e1e2557` adds the pinned, visit-scoped SDK reader.
- The Linux compilation gate for `c0e416e4` covered the CLI, Node Listener, WebSocket, Session Host and SDK test targets with the Linux product and both live Onion fixture features. The focused host, approval fanout, guarded WebSocket delivery and provider pre-dispatch tests passed for the changes captured in `889002b8`.
- The ARM64 NDK release-profile check passed with the native Personal UIA history and foreground send bindings from `2254f261`, plus Local Llama, Android VPN, Status Hub publication and the UIA vault bridge. Kotlin/JVM execution, APK packaging, installed upgrades and physical Tor acceptance remain open.
