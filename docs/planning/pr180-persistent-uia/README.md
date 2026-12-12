# PR 180 — Consolidate runtime, transport and Android; persistent UIA

Status: DRAFT / planning only. No #179 merge, build, deployment, release or implementation is claimed.
Owner goal: one persistent personal UIA visible in the APK, configurable in Settings, capable of long-horizon thinking, authorized cross-server and cross-session monitoring, delegation and durable execution. Preserve private local/cloud/shared rooms as distinct trust boundaries.

## Baseline (2026-12-12)
| Ref | exact inspected head | role |
| --- | --- | --- |
| dev | 42b85317b15bc2baef362ebd00b51239d7c89324 | final integration target |
| #177 feature/dod-onion-terminal | 6066f611e657aa2255490c3cec7cdcc481623427 | runtime, WorkDriver, DoD, terminal, approvals |
| #178 feature/onion-dual-plane-profiles | bf43d8ab586ae95044c58e848ee0f3e626856b71 | managed transports, independent Hub trust, cutover, profiles |
| #179 feature/android-workspace-redesign | bd234d170a3c954be53828e905aa33d5faa4134f | workspace, foreground service, private Assistant, Beta 73 |
| #179 base | 85f8ce9b2e56906b0c3827f808799c9129e2d4dc | owner-mobile52 |
| #178/#179 merge base | 530c0bda9a365e1bcaef6aa211656a522ecd0c0f | three-way integration |

#178 is 97 ahead and zero behind #177; #178 is 279 ahead and zero behind dev. #179 is 528 ahead and zero behind dev at the earlier same-baseline comparison; against current #178 it is 404 ahead and 155 behind. PR change lists: 392 / 176 / 156; 66 paths directly overlap between #179 diff and the union of #177/#178 diffs. The compare API caps file output at 300, so this is not a full conflict count or complete integrated tree inventory. No blanket ours/theirs, no synthetic merge parent without a real integrated tree.

## Plan compartments
- [01-integration.md](01-integration.md): ancestry, overlap resolution, gates, migration ledger.
- [02-persistent-uia.md](02-persistent-uia.md): lifecycle, runtime assembly, memory, jobs, authority, federation.
- [03-android-monitoring.md](03-android-monitoring.md): APK, settings, monitoring, typed interfaces and E2E matrix.

## Current anchors (pinned)
- [Runtime Assembly active UIA resolution](https://github.com/mm9942/Harwness/blob/c7b4ac1d19341d2a1bd67259d7c91e5cf44e8ef6/harw-runtime/src/assembly.rs#L4847): only Tui/OneShot; [runtime entry profile](https://github.com/mm9942/Harwness/blob/c7b4ac1d19341d2a1bd67259d7c91e5cf44e8ef6/harw-runtime/src/spec.rs#L314) ordinary SessionHost has different ceiling. Do not silently elevate all SessionHosts.
- [LocalHost](https://github.com/mm9942/Harwness/blob/bd234d170a3c954be53828e905aa33d5faa4134f/harw-local-host/src/lib.rs): one RuntimeAssembly per hosted session, note explicitly calls out UIA gap.
- [Local room](https://github.com/mm9942/Harwness/blob/bd234d170a3c954be53828e905aa33d5faa4134f/mobile/rust/src/uia_room.rs): local GGUF, no tools or context providers. [UIA profiles](https://github.com/mm9942/Harwness/blob/bd234d170a3c954be53828e905aa33d5faa4134f/mobile/rust/src/uia.rs): existing DSL definitions, active_uia_definition.
- [Cloud Assistant](https://github.com/mm9942/Harwness/blob/bf43d8ab586ae95044c58e848ee0f3e626856b71/harw-session-host/src/cloud_assistant.rs): separate authenticated room/model boundary, no SessionPort/tools/jobs; explicit model routes and recall. [Existing protocol](https://github.com/mm9942/Harwness/blob/bf43d8ab586ae95044c58e848ee0f3e626856b71/harw-protocol/src/session_port.rs): optional cloud assistant features incl shared room, model choice, manual Cloud work. Keep these contracts; new explicit capability for persistent UIA, never reinterpret room APIs as orchestrator grants.
- [Worker role routing](https://github.com/mm9942/Harwness/blob/c7b4ac1d19341d2a1bd67259d7c91e5cf44e8ef6/harw-runtime/src/uia_worker_routing.rs): independent provider/model pins; existing running workers retain route.
- [Host single writer](https://github.com/mm9942/Harwness/blob/bf43d8ab586ae95044c58e848ee0f3e626856b71/harw-session-host/src/lib.rs), [JobStore fencing](https://github.com/mm9942/Harwness/blob/c7b4ac1d19341d2a1bd67259d7c91e5cf44e8ef6/harw-session-store/src/job_store.rs), [durable agent jobs](https://github.com/mm9942/Harwness/blob/bf43d8ab586ae95044c58e848ee0f3e626856b71/harw-runtime/src/agent_job_wiring.rs), [overview](https://github.com/mm9942/Harwness/blob/bf43d8ab586ae95044c58e848ee0f3e626856b71/harw-session-host/src/overview.rs), [knowledge](https://github.com/mm9942/Harwness/blob/c7b4ac1d19341d2a1bd67259d7c91e5cf44e8ef6/harw-knowledge/src/lib.rs).
- Latest source changes: [#177 exact nft rule readback](https://github.com/mm9942/Harwness/commit/6066f611e657aa2255490c3cec7cdcc481623427), [#178 managed Client listener-bound successor proof](https://github.com/mm9942/Harwness/commit/bf43d8ab586ae95044c58e848ee0f3e626856b71), [#179 live Tor approval replay with second chat](https://github.com/mm9942/Harwness/commit/bd234d170a3c954be53828e905aa33d5faa4134f).

## Non-negotiable invariants
1. No cross-tenant access, implicit inheritance of device/operator grants, automatic approval, private-room leakage or unverified transport fallback.
2. One authoritative UIA coordinator per tenant/profile/instance and one writer per session; devices are clients. A partition cannot create two active authorities. No claim of transparent HA until a durable quorum or explicitly fenced transfer exists.
3. Actual work uses existing durable jobs, plan/goal stores, Intent Cycles, WorkDriver and registry; no duplicate Android agent engine, scheduler or memory DB.
4. Existing cryptographic pins, independent Hub/Client trust and receipt recovery, DoD TCB, least privilege and safe Rust baseline survive consolidation.
5. Every new wire feature is optional/negotiated; old clients/servers remain compatible. Private local model never silently falls back to cloud. Existing Beta update signing and storage migration remain intact.

## Implementation ledger
- [x] Retrieve PR metadata, compare ancestry, retrieve full PR path lists, inspect exact latest commit diffs and targeted source contracts.
- [x] Start integration branch at pinned #178 HEAD (includes #177).
- [ ] Commit remaining plan compartments and refresh source pin ledger.
- [ ] Real three-way merge #179 (and any deliberately selected later heads) into integration branch, preserve both ancestries. Record conflict resolutions and tests.
- [ ] Build/test merged baseline before assistant changes; carry forward physical Android / Tor / VM gates.
- [ ] Implement authenticated persistent UIA service, per-UIA model settings, bounded observer, cross-node job orchestration and mobile projection; tests per compartment.
- [ ] Independent review, exact merged-tree CI, upgrade/migration/release acceptance; only then ready-to-merge into dev.
- [ ] Close/retarget superseded PRs only after verifying content and ancestry landed; no original PR mutations during planning.

Known blockers: GitHub Actions account billing lock reported on #177/#178/#179; signed real Client cutover, actual Status Hub activation and original handset, physical Android rotation/multiwindow/approval tests, disposable VM terminal/DoD acceptance, latest focused regressions not all evidenced. Published Beta 73 and 540 debug unit tests are #179 evidence, not integrated build evidence. Connector inspection is targeted, not exhaustive line-by-line for all 700+ diff entries or full local Git checkout. Final integration needs a real authenticated Git worktree and CI.
