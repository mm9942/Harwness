# PR 166 onward — implementation audit including PR177

Reviewed all eleven PRs **166–176**, **448 unique commits** and **270 discussion records** against `47be19e20b2a9c983126d43605803d67ac8638af`. The history begins after PR166's base `78b224088bfbdb3ae0a0560c7f85a4fb0d055485`. Three scoped subagent audits, controller review and exact SHA-set validation cover the complete inventory without duplicate assignments.

This is a static integration audit. It examines substantive diffs, merge resolutions, current source paths, requirements and test fixtures. Historical execution results keep their original commit and scope. No Cargo, Gradle, device or deployment tests were run for this historical audit.

All eleven PR heads are already ancestors of the audited branch. GitHub lists166–170 as merged and171–176 as open. Further cherry-picking those heads would duplicate integrated history. PR state, connected source, tested runtime behavior and shipped artifacts have separate evidence.

## Latest PR177 addendum

**Final checked pin: f19d155cb9f2991b67585ec860c14f9bc983bb5d.** The PR has30 commits; all26 after the original pin have [source dispositions](pr177-refresh-f19d155c-commits.csv), covering83 changed delta files and an expanded478-commit historical inventory. The [follow-up report](pr177-refresh-793a3835.md) marks newer context corrections that supersede the earlier snapshot's unit/dedup gaps. Current Sonar snapshot:20 CODE_SMELL records. Runtime and release acceptance remain open. The next paragraph retains the earlier snapshot.

**Refreshed pin: 793a383579bd36d738525fe4a27ca885cf3d63f3.** PR177 now has 26 commits. The [22-commit refresh](pr177-refresh-793a3835.md) and [full-SHA dispositions](pr177-refresh-793a3835-commits.csv) cover all 63 additional changed files through disjoint server/mobile/context ownership. The expanded historical inventory contains 474 unique commits. New DoD owner/mobile correctness gaps, 17 Sonar maintainability records and the still-planned context/TUI programme are recorded separately from execution evidence. No refreshed-head runtime checks or rollout are claimed.

A fresh GitHub check found [PR177](https://github.com/mm9942/Harwness/pull/177), created after the initial inventory. Its first four commits at `3bc6815d` add fixes for rejected listener baselines, runtime container layout observation and target/build-aware TCB checks, plus bounded terminal framing primitives and a full implementation programme. At that first additional head the inventory covered **12 PRs,452 distinct commits and271 discussion records**. PR177 is not an ancestor of the original pin.

The user explicitly authorized completing PR177 in parallel with the original fleet work, using GPT6.2-Sol subagents. Isolated DoD and terminal lanes are active. Full PTY service, independent defense, operator commands, remote ToolHost, common clients and VM/physical acceptance remain required. See the [PR177 completion plan](../../../superpowers/plans/2026-11-30-pr177-completion.md) and [four-commit addendum](audit-pr177.json).

## Findings by PR

| PR | Current source and remaining work |
| --- | --- |
| [166](https://github.com/mm9942/Harwness/pull/166) | KMS/user-crypto and comnet contracts. Unified KEK/provider migration, user crypt/key/unlock operations and the comnet channel remain separate implementation roadmaps. Sealed KMS storage already exists; its operator guide needs correction. |
| [167](https://github.com/mm9942/Harwness/pull/167) | Generic edge-adapter design. TLS/serve/config/domain/CLI/systemd components and dependency decisions remain. The shipped direct Arti transport has a different implementation contract. |
| [168](https://github.com/mm9942/Harwness/pull/168), [169](https://github.com/mm9942/Harwness/pull/169) | Orchestrator fixes and substantial DoD work are present. Nested recovery, handoff/replay persistence, headless delivery, production DoD composition and several kernel/observability issues remain. PR169 repeats the first12 commits of168. |
| [170](https://github.com/mm9942/Harwness/pull/170) | Android/cloud hosting, linking, local models and management exist. Gateway-owned SIWC identity remains partial. Physical mixed-peer and recovery acceptance remains open. |
| [171](https://github.com/mm9942/Harwness/pull/171) | Bounded recovery and gateway supervision exist. Independent authenticated reachability checks, ordinary Android network-generation cancellation and typed failures need completion. |
| [172](https://github.com/mm9942/Harwness/pull/172) | Protected Arti VPN and later feature recovery are integrated. Device traffic/isolation/lockdown/memory tests remain. Broader extension management is a separate roadmap. |
| [173](https://github.com/mm9942/Harwness/pull/173) | Backup/settings changes are integrated. Restore has a missing-assignment-file conflict case, and local attachment originals are excluded. Data-bearing restore and physical layout need acceptance. |
| [174](https://github.com/mm9942/Harwness/pull/174) | Module extraction and subsequent compiler/test-scope repairs are integrated. Deeper ownership decomposition and complete behavior/feature/target evidence remain. |
| [175](https://github.com/mm9942/Harwness/pull/175) | Local SDK/toolkit documentation exists. Public authenticated Onion/fleet SDK wiring remains part of the active implementation. |
| [176](https://github.com/mm9942/Harwness/pull/176) | Subsequent commits implement Linux Cloud Files, Android browsing/saving and Owner-only root exports. Standard helper packaging and exact-build multidevice acceptance remain. |

## Corrections entering the active fleet implementation

1. Finish the common authenticated connector, stable SDK, actual reconnect and full TUI remote path. Keep cursors, receipts, approvals and files bound to their exact execution source.
2. Implement revisioned enrollment and cooperative hub transfer with independent role keys, purpose-correct durable receipts, all-worker pre-fencing and consistent state import. Running work remains on its worker. An unavailable old authority does not authorize takeover.
3. Keep the device-to-worker channel independently authenticated and confidential. Routing, membership or a hub role grants no Cloud Files export access. Root exports continue checking the current Owner and explicit grant at each operation.
4. Add ordinary Android network-loss cancellation, a protected incoming hub publisher, foreground role ownership and confirmed candidate readiness.
5. Repair backup conflict filtering and original-attachment recovery before shipping another APK. Preserve encrypted bounds, legacy backup compatibility and private credential/vault exclusions.
6. Select Onion/fleet features in both Linux release recipes. Include `harw-cloud-files` through build, install, archive, updater and smoke checks on supported targets.
7. Tie exact source, native features, generated bindings, the packaged ELF after any stripping, APK signer and installed build into one verifiable release record. Complete the public multi-node and physical-device matrix.

The [implementation plan](../../../superpowers/plans/2026-11-30-onion-fleet-and-movable-hub.md) carries these corrections. Independent KMS/comnet, generic edge, extension management, deeper modularization and DoD roadmaps remain explicitly traceable in the detailed reports.

## Review-thread state

GitHub contains69 inline review roots,13 still marked unresolved. Source review distinguishes stale flags from current gaps. PR168's ten open flags contain five still-actionable findings, one partly superseded finding and four corrections in source or specification. Independent privileged deployment can remain unfinished after a specification correction. PR170's source implements two of its three historical findings; host-owned SIWC identity remains partial. This work changed no GitHub thread state.

## Evidence and reproduction

- [Complete commit coverage CSV](commit-coverage.csv), [immutable scope and PR heads](scope.json).
- [PR166–169 report](audit-pr166-169.md) and [160-commit/discussion ledger](audit-commits-early.json).
- [PR170–176 report](audit-pr170-176.md) and [230-commit ledger](audit-commits-mobile.json).
- [58 integration commits and release gaps](audit-integration.md), [ledger](audit-commits-integration.json) and [original assignment](commits-integration.json).
- [Discussion identifiers including PR177](pr-discussion-index.json), [69 review roots and resolution flags](review-thread-index.json), [PR168 source dispositions](audit-open-threads-168.json).

Detailed machine-generated hunk/path evidence is retained in deterministic compressed archives (`audit-details-early.json.gz`, `audit-details-mobile.json.gz`, `audit-details-integration.json.gz`). The readable JSON ledgers and CSV retain every commit and its disposition without duplicating all extracted source fragments.

The SHA sets were checked for duplicates, missing commits and cross-audit overlap. They equal the full448-commit inventory. Clean merges use remerge/combined-diff evidence and retain their reviewed parents; substantive merge resolutions have separate entries. Generated and metadata-only changes are identified in the ledgers.

## Work after the audit pin

The transport capacity fix at `47be19e2` has RED/GREEN regression evidence and56 affected passing tests. The shared connector was subsequently implemented in `41c82c29`; independent review requested four corrections to profile consistency and failure classification. Commits `b17afa35` and `ca3e04b0` implement those corrections, including safe uncertain-delivery handling. Focused checks and independent scoped re-review passed. Actual new-connector Tor execution and Rust1.89 execution remain acceptance gates. The complete fleet, SDK/TUI and Android hub objective remains active.
