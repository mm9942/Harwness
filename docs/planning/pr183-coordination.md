# PR #183 — Integration and ownership ledger

**Target:** `draft/presentation-app-adapters-runtime-config` → `dev` (draft only).  
**Baseline:** `ed1c1b50b612fe62fea101429b3510fb17dbb168` (dev after #180).  
**Last reviewed integration parent:** `707cf3a53a9cbbec5cff2400659b16d915a61c71`.  
**Updated:** 2026-12-26 22:02 UTC.

This is the shared source-of-truth for parallel contributions, including independently working contributors. Do not equate an isolated test with full integration or production acceptance.

## Active ownership and handoff

| Workstream | Primary write scope | Current source/evidence | Next handoff |
| --- | --- | --- | --- |
| App Adapter SDK and private translation jobs | `harw-app-adapter/`; narrowly claimed existing host registry/job/authority integration points | SDK `2990f91fcee9c2f6f68ed013c7a0bca3e73c9c28`: ARM64 native library + Kotlin bindings built, synthetic tests; `6be16f9809ee913c5e552bdf975c04dc3fec1f36`: sparse reader coverage regression (7 private-job tests reported passing) | Zero ambient-tool authority and durable idempotent piece reservation/receipt through existing Job System; Android runtime/packaging still needs evidence |
| TUI presentation and startup | `harw-tui/` and `docs/planning/tui-presentation-latency/`; narrowly identified bootstrap hot path, claim shared files before edits | Initial source integrated at `707cf3a5`; 136 standalone focused tests and CLI build reported; synthetic startup benchmark | Before/after startup measurement, reviewable isolated change and combined regression |
| Runtime configuration expansion | Existing local CLI settings mutation/schema/validation paths; no renderer, SDK or transport ownership | P0 CLI typed configuration and pre-save validation in progress; 4 integration tests written, build/result pending | Isolated reviewed patch; exact changed paths and completed proof, preserve remote allowlist |
| Onion/Arti transport lifecycle | Existing transport lifecycle, connection deadline and bootstrap/dial paths; no TUI/SDK/settings ownership | Local focused implementation in progress; expired deadline must not initiate bootstrap or dial | Isolated reviewed patch and deterministic tests, no live relay or device claims |
| Browser/reader clients | Independent application repositories; only public shared API/contract changes belong in this PR | Client integration ongoing; no public client-specific source or private data in this repository | Share SDK revision and capability/error/ABI evidence; track feature gaps independently |
| Additional configuration work following #180 | Contributor claims precise domain and paths before implementation | Reconcile against current branch, do not assume pending work has landed | On verified handoff, integrate without overwriting existing changes |

## Collaboration protocol

1. **Before editing:** read the current PR head and this ledger. Record the intended requirement, narrow file/crate scope, source base SHA, contributor/workstream and expected acceptance test in the PR discussion or ledger. Coordinate any overlapping file with its current owner first. Changes to shared registry, macros, root Cargo files, provider or authority policy require explicit cross-workstream coordination.
2. **During implementation:** keep independent worktrees/branches and small reviewable commits. Use parallel subagents only for disjoint bounded read/plan/edit work. Subagents must not execute shell/process/Cargo/test/build/compiler/install/debugger. No one tails or streams debug/build logs; the main task agent alone runs the necessary builds and tests and reads completed outputs and exit codes. Avoid duplicate builds on unchanged inputs.
3. **Handoff:** provide base/head SHA, exact changed paths, requirement coverage, reviewer findings, exact command/results and remaining limits. Explicitly label source-only, compiled, fixture-tested, integrated, physical-device/live-runtime verified, or blocked. Include only public-safe repository material; exclude credentials, private application content, private conversations, user data and unpublished results.
4. **Integration:** merge/cherry-pick the reviewed narrow delta into the current draft head, never overwrite another contributor's changes and never force-push. Re-read the head immediately before updating. If a changed file overlaps or the expected ref is stale, reconcile with the owner before retrying. Keep the public branch current after each reviewed milestone; announce the resulting SHA in this ledger/PR so other contributors can fetch it and continue.
5. The common draft is a coordination surface, not a release. No merge to dev or deployment until explicit acceptance. All #180 acceptance chains and new feature gates remain independently tracked. Use the existing Harw authority, job, workbench, transport and cryptographic systems rather than parallel substitutes.

## Integration evidence

- `707cf3a5`: reviewed TUI overlay on SDK `2990f91f`; no combined build claim.
- `6be16f98`: regression-only source delta, `harw-app-adapter/tests/private_job.rs`. Sparse confirmed reader coverage does not increase when background translation advances. Conservative prefix projection is distinct from exact membership. Seven private-job tests reported by the SDK workstream; combined draft build and production host dispatch are still open.

## Current exact claims — 2026-12-26 21:26 UTC

- Runtime configuration P0: `harw-cli/src/cli/settings.rs`, `harw-cli/src/settings.rs`, `harw-cli/tests/typed_settings.rs`. Local review `ad214b6114f76cad698736de7c96703a90773f5c`; patch applicability and formatting checked; five CLI integration tests written, package build and test receipts pending. Broad CLI claim overlap explicitly raised, waiting for confirmation/reconciliation before integrating.
- Onion/Arti: only `harw-onion/src/client/retry.rs`. Local review `0672174`, four isolated module tests passed; package test still pending. No new claim on other transport files.
- Startup: `harw-agent-dsl/src/lower_v2.rs`, `harw-agent-dsl/tests/ir_v2.rs`, `harw-registry-defaults/src/config_agents.rs`, `docs/planning/tui-presentation-latency/{pty_fixture.py,startup_probe.py,test_startup_probe.py,startup-profile.md}`. Optimized local CLI reportedly built, three Python tests passed, paired measurements/Rust tests pending. No shared job/host wiring claimed.
- SDK: `harw-app-adapter/harw-host/` and narrowly scoped registry/AgentTool/macro files (exact list pending). Current local host changes not yet integrated or fully tested. Existing published pin `6be16f98` with unchanged ARM64/Kotlin ABI from `2990f91f`.
- External contributor's [base claim](https://github.com/mm9942/Harwness/pull/183#issuecomment-8103352860) and [host/job follow-up](https://github.com/mm9942/Harwness/pull/183#issuecomment-8103507007) are acknowledged in the [exact scope reply](https://github.com/mm9942/Harwness/pull/183#issuecomment-8103678093). Do not edit their claimed runtime assembly/job wiring, CLI job-worker/recovery or verification paths without scope handoff and explicit coordination. The published branch does not claim their local work has merged. 

## SDK host review source — 2026-12-26 21:31 UTC

SDK branch commit `06bb1b4f64191df643f810953c6e4acef524d1e8` adds the no-tools projection-only authority profile and reducer, bounded value parser and encrypted operation reservation/receipt journal. Actual paths: `harw-app-adapter/harw-host/{Cargo.lock,Cargo.toml,README.md,src/{journal.rs,lib.rs,store_test.rs,value.rs}}`, `harw-core-bridge/src/agent_tool.rs`, `harw-macros/src/operation.rs`, `harw-macros/tests/compile_fail/08_unknown_authority_reducer.stderr`, `harw-registry-defaults/src/{authority.rs,profile.rs}`. All 12 paths are disjoint from the previous draft delta and the listed server claims. **Review source only; combined host/registry/macro build and tests pending.** Generic invocation of the host-only role/reducer is denied, and `translate` still returns Unsupported after preflight. There is no production job dispatch, provider execution, account-wide budget, authenticated stable operation index or app capability activation yet. The host nested lockfile changed substantially; dependency build/review remains open. Android preview ABI remains pinned to `2990f91f`/test revision `6be16f98`.

## Serialized build and test policy — 2026-12-26 21:46 UTC

One build, compiler or test invocation in total at any time per physical environment. Worktrees or separate target directories do not count as separate environments. Only the main agent may run a build/test, with an exclusive environment-level lease and nonblocking shared lock; no retries on contention, no tailing or live log polling. Separate completed output and exit receipt before releasing the slot. Use existing compatible build artifacts, toolchains and a bounded local sccache for compiler outputs, and mold only for supported Linux host linker configurations; preserve verified Android NDK toolchain compatibility. Avoid duplicate builds, unnecessary target copies, and broad cache cleanup. APK and shared dependency work receive priority slots; other contributors can continue isolated source review/edit tasks. Do not claim successful compilation, test or device verification from static source review.

## SDK recovery follow-on — 2026-12-26 21:46 UTC

Review pin `179a64dc1aed4e83a81a29446f77dd91fcd4a998` changes only `harw-app-adapter/harw-host/{Cargo.toml,README.md,src/{journal.rs,lib.rs,store_test.rs}}`: stable host work and logical operation row key, recovery with reauthorization and unresolved reservations reported as AckUnknown, optional bridge feature for isolated journal/schema tests. Source review passed; compilation and race tests remain open. No production translation, provider or replay permission; existing Android ABI unchanged. Full host descriptor checks remain necessary with default bridge enabled. Do not resume prior fixture-format rows without migration. No overlapping file changes from other workstreams.

Other open contributors: [#184](https://github.com/mm9942/Harwness/pull/184) mobile/UIA/memory source review and [#185](https://github.com/mm9942/Harwness/pull/185) remaining #180/#182 source work remain separate drafts. Await the explicit shared co-operation branch and confirmed exact base/claims before changing integration target. No dev merge.

## Arti deadline review — 2026-12-26 21:53 UTC

Local review commit `0672174dafb5b38796304873f967623792baf46a` (base `ed1c1b50`) changes only `harw-onion/src/client/retry.rs`: return ConnectTimeout before polling bootstrap or dial when the shared deadline is already expired, keeping existing error and successful live-deadline behavior. Exact reviewed blob `b6268a08c81c1b076abd99a81a428834c2c2455a`, base matches prior draft. Main-agent package test `cargo test --locked --quiet -j 3 -p harw-onion --features vpn-client --lib client::` reported exit 0: 23 passed, 0 failed, 16 filtered; four isolated tests also passed. No live circuit, device or battery measurement. Build slot released. Combined draft regression remains open.

## SDK host admission and quarantine review — 2026-12-26 21:57 UTC

SDK pin `e5396a1469598ac9e3863f2e14155f0d654b04bf` changes the four host files `harw-app-adapter/harw-host/{README.md,src/{journal.rs,lib.rs,store_test.rs}}`: live stored JobPlan/evidence reauthorization before reserve/settle, pinned model and budget checks; immutable encrypted used-key marker separate from mutable status to prevent replay after status quarantine. Regression tests for denied keys, model mismatch, capacity, stale revision, quarantine. Review source only, tests and build pending. Production `Unsupported` gate remains; no inference/dispatch or absolute rollback resistance claimed. Android ABI unchanged; 16 KiB ELF alignment of the future preview artifact must be verified before APK delivery, not merely ZIP alignment. No new compile without exclusive slot.

## Startup review integration — 2026-12-26 22:02 UTC

Local review `59f2df1df72df5a8bd305a59c5297a82f5a709ce` contains three verified source blobs: `harw-agent-dsl/src/lower_v2.rs`, `harw-agent-dsl/tests/ir_v2.rs`, `harw-registry-defaults/src/config_agents.rs`. Immutable source IDs are indexed once as diagnostic/lookup hints; actual resolved identity, instruction loading and permissions are still evaluated on every call. Reference comparison test includes malformed unrelated source and fresh/changed/missing instructions. Local optimized CLI build Exit 0; three focused DSL/Registry/TUI test commands Exit 0 (final reported three TUI tests passed); formatted/Unicode/control-filter fixture passed. The paired startup performance result is not yet available because the loaded environment exceeded startup limits. Earlier baseline measured 8,316 ID calls and 3.935 s of 7.492 s before terminal takeover. No speedup claim, no production or combined draft build claim.

## Coordinated typed Settings handoff — 2026-12-26 22:26 UTC

The shared [Co-Op #186](https://github.com/mm9942/Harwness/pull/186) at `991cc3bd` includes #185 `9ea968d6`, 53 commits and 297 changed paths; combined build is not verified. The [owner handoff](https://github.com/mm9942/Harwness/pull/183#issuecomment-8104666956) and [acknowledgment](https://github.com/mm9942/Harwness/pull/183#issuecomment-8104792409) allow the two independent P0 settings paths from reviewed local commit `ad214b61` before tools/rights stacks its changes. Exact `harw-cli/src/settings.rs` blob `1773fe38b996325151109815d75574135dbdf3ab` replaces `e227d96b2666a7175a6b88c192343fafc6028287`; new `harw-cli/tests/typed_settings.rs` blob `5b8dcdfcfe5484b0ce87851c43f7d8f184bf2a69`. Typed known-field values, candidate validation before persistence, and coordinated locked set/unset with existing writer; five CLI regression tests written. **Source review only; compile and tests remain open.** Reserved `harw-cli/src/cli/settings.rs` (help text only in this patch) is excluded until its owner confirms. No new settings rights, no build, no direct shared branch change, no dev merge. Tools/rights can stack its agreed separate change afterward.

### Remaining CLI help handoff — 2026-12-26 22:29 UTC

Claude's [updated ownership confirmation](https://github.com/mm9942/Harwness/pull/186#issuecomment-8104815029) releases all three P0 paths. The original source-only change in `harw-cli/src/cli/settings.rs` is one help-text line; exact baseline `737d0213e76393b4cb01a05581ed22e79f500db9`, target `78fd7eec9198c13fe1f0517c4f289d5817d462c0`. It documents the already integrated typed implementation without changing parser behavior. Include both #183 settings commits in the next agreed shared merge. Compile and tests remain open. No direct shared branch change.

## Paired TUI startup measurement — 2026-12-26 23:01 UTC

The main agent completed one serialized bounded benchmark invocation (exit 0) using already compiled Debug binaries before/after source-index change `59f2df1d` and the same PTY loopback fixture. Six A/B pairs with alternating order: 12 CLI starts, 24 synthetic model requests, zero failures. No additional build or tests.

| Metric | Baseline p50 | Indexed p50 | Baseline p95 | Indexed p95 |
|---|---:|---:|---:|---:|
| Greeting | 5.225 s | 2.134 s | 6.158 s | 3.377 s |
| Ready for input | 5.239 s | 2.140 s | 6.165 s | 3.389 s |
| First simulated response | 66.4 ms | 76.5 ms | 170.8 ms | 165.7 ms |

Every paired local startup improved; median greeting latency fell 59.2%. With six samples per variant p95 is the observed maximum, not a population estimate. No consistent first-message benefit; no live Tor, real inference, release binary, Android device or combined #186 startup measurement. Keep affected source and fixture/sample provenance separate from production performance claims. The originally reported one-off baseline and this paired result are distinct measurements.

## Typed Settings regression fixture correction — 2026-12-26 23:53 UTC

Isolated `ad214b61` compile completed in 19m56s; 1200s timeout exit124 after one test pass, one failure, three incomplete. Targeted cached executable retry of inline siblings completed exit101 in 1.51s, with sibling value byte-for-byte unchanged and only `config_version = 1` appended. Source inspection confirms existing CLI startup migration (before settings dispatch) treats missing config version as 0, backs up and writes 1; current version returns without write. This predates P0. Initialize both inline and reset fixtures with current marker so strict byte comparison measures denied settings mutation rather than independent startup migration. Exact old test blob 5b8dcdfcfe5484b0ce87851c43f7d8f184bf2a69, new a9ae22a12064cedcc7b0153a0369b27d6cfdbd8b; production source unchanged. Corrected tests not yet built or executed. Legacy migration behavior remains separate. No config authority or validation relaxation; no combined #186 verification claim.

## Settings backup-test contract and isolated SDK receipt — 2026-12-26 23:58 UTC

Corrected versioned Settings fixtures compiled in 4.14s and ran in 11.51s, exit 101: four passed (inline siblings, denied values/backups, project destination, busy writer/invalid reset), one failed the backup index assertion. Existing migration starts at bak.0, writer preserves previous bytes and increments highest backup index; bak.1 precedes first settings write, bak.2 precedes second write. Test-only source corrects the expected index to bak.2 and strengthens the negative test to compare every backup filename and byte content before/after each rejection. Existing byte comparison unchanged, production source unchanged, exact new blob df69390eb93bbb52672888c769bcf619a4c45bf8; corrected test execution pending.

SDK e5396a14 isolated host `--no-default-features` tests passed all five, exit 0, compile 85s/tests 1.85s (CryptGuard 3.1.0, harw-secrets, JobStore). Covered job lease/authority, concurrent reservations/recovery/quarantine, closed operation surface, embedded command refusal and bounded output schema. Agent-bridge deliberately disabled, actual default bridge and production dispatch remain gated. See #183 comment 8106840707. No combined build acceptance.

## Host-owned managed dispatch review — 2026-12-27 00:01 UTC

Review patch from e5396a14, exact four host source paths only: new `dispatch.rs` ca1d0dc4f7c8f3a7a3f89276bd5b392e6cf503c9, `journal.rs` 2e568d2e920329edc3d536fff5ba56819c55dac4, `lib.rs` fb6a6422cc56ad6e1fd1a19c8df4a9288983f209, `store_test.rs` 3674c971e3e445f9c6c5572a0a4c34a4fee22900. Exact three existing baselines match e5396a14; new path absent. Private one-piece worker contract only: validate assigned job ID/attempt/scope/token/holder, refresh live admission and worker assignment around reserve/execute/settle, durable reservation before effects, validate actual cost/result/batch receipt, recover AckUnknown rather than replay. Bound capacity in journal v2 and preserve marker keys; legacy incompatible status rows fail closed. Synthesized fault tests for stale lease, revocation, model mismatch, cost overrun and unknown outcomes. No authenticated production ManagedWorker implementation; atomic owner budget/receipt transaction and bridge/runtime assembly remain separately owned/open. Public translate remains Unsupported. **Source review only for this patch, no build or tests yet.** Prior five no-default tests apply only to e5396a14. No registry, server runtime, mobile ABI change or paid inference. Next default agent-bridge isolated host test and security proof require separately authorized slot.

## Verified scoped Settings and host allocation/recovery — 2026-12-27 00:35 UTC

Runtime CLI: exact corrected test blob df69390eb93bbb52672888c769bcf619a4c45bf8 from 418c4e67 and unchanged reviewed settings production files; all 5 integration tests passed (compile 5.60 s, tests 18.13 s). See #183 comment 8107472077. Default-feature `harw-host` agent-bridge at 421c0407: 6/6 passed, exit 0, compile 59.26 s/tests 5.51 s; comment 8107511751.

R2 allocation and recovery patch b44abdeb6481ed07be8bd731c38db96a8f51ba9d3321c7b7f90ced6aa3d1cac0: exact host files `dispatch.rs` 5af2daebc75e0e3cf6b75567a3878c8071f011bb, `journal.rs` 3379182159f41a34c36a6cf7ba5c1f45a157dec9 and `store_test.rs` 1a917638550828fd8ae0c90084f9d604e683f6bd. Default-feature isolated host test passed **8/8**, none ignored, exit 0 (compile 4.41 s; test 11.13 s). Allocation-ID marker prevents repeated local allowance use; owner settlement must match validated result and current claim; generic public recovery is Unsupported; mutation helpers narrowed; old stores without authenticated v3 format proof remain closed and preserved, no migration assumed. Fixture provisioning only. Production remains Unsupported until the authenticated server worker, atomic owner budget/receipt authority across all required budget dimensions, and owner/journal-bound production provisioning with authoritative old-state reconciliation are implemented and verified. Do not equate fixture marker with custody proof; no paid inference, ABI change, combined #183/#186 build, or release acceptance.
