# PR 180 — Consolidate runtime, transport and Android; persistent UIA

Status: DRAFT / planning only. No #179 merge, build, deployment, release or implementation is claimed.
Owner goal: one or more independently persistent, user-defined personal UIAs visible by selected name in the APK, configurable in Settings, capable of long-horizon thinking, authorized cross-server and cross-session monitoring, delegation and durable execution. Preserve private local/cloud/shared rooms as distinct trust boundaries.

## Baseline (2026-12-12)
| Ref | exact inspected head | role |
| --- | --- | --- |
| dev | 42b85317b15bc2baef362ebd00b51239d7c89324 | final integration target |
| #177 feature/dod-onion-terminal | 6066f611e657aa2255490c3cec7cdcc481623427 | runtime, WorkDriver, DoD, terminal, approvals |
| #178 inherited by #180 | bf43d8ab586ae95044c58e848ee0f3e626856b71 | actual ancestry before consolidation |
| #178 selected for consolidation | cbb0dcce7fddcccd93abc597c90fd3091d4b0d11 | three additional Owner/Hub commits to incorporate |
| #179 feature/android-workspace-redesign | bd234d170a3c954be53828e905aa33d5faa4134f | workspace, foreground service, private Assistant, Beta 73 |
| #179 base | 85f8ce9b2e56906b0c3827f808799c9129e2d4dc | owner-mobile52 |
| #178/#179 merge base | 530c0bda9a365e1bcaef6aa211656a522ecd0c0f | three-way integration |

The selected #178 tip contains exact #177. The observed #180 planning tip `4bb280d4` has two documentation commits on `bf43d8ab`. The preview bringing in the three additional #178 commits is clean. The following three-way preview with #179 from `530c0bda` has 185 conflicting paths (110 content, 75 add/add). Full Git diffs of the actual source PR ranges count 392 / 178 / 156 paths and 66 direct overlaps. The path-overlap measure uses the PR bases. The conflict measure uses the actual merge base and includes divergent #179 ancestry. Review both. _Preview only. No merge result has been published._

## Plan compartments
- [23-adaptive-defense-and-isolated-incident-analysis.md](23-adaptive-defense-and-isolated-incident-analysis.md): live containment, evidence custody, isolated incident analysis and a separate future verified shield lifecycle.
- [21-unified-endpoint-control-and-diagnostics.md](21-unified-endpoint-control-and-diagnostics.md): bidirectional authorized endpoint management, mobile remote diagnostics, independent capture/subscription leases and UIA incident investigation.
- [22-assigned-uia-dod-and-decision-learning.md](22-assigned-uia-dod-and-decision-learning.md): optional DoD assistant assignment, incident orientation, decision preferences and independent authority.
- [20-unified-delivery-ledger.md](20-unified-delivery-ledger.md): reconciled architecture decisions, implementation dependencies and release evidence.
- [19-collaborative-work-and-coordination.md](19-collaborative-work-and-coordination.md): team contributions, scoped peer admission, budget reservations and recovery.
- [18-adaptive-learning-pipeline.md](18-adaptive-learning-pipeline.md): incremental observations, preference resolution, reflective field updates and evaluation.
- [17-multi-uia-fleet-and-cooperation.md](17-multi-uia-fleet-and-cooperation.md): independent persistent assistants, owner-managed groups and governed peer work.
- [16-reflective-definition-and-user-learning.md](16-reflective-definition-and-user-learning.md): scoped reflection, field bindings and user understanding.
- [15-living-uia-definition-and-evolution.md](15-living-uia-definition-and-evolution.md): typed persona DSL, versioned identity evolution, user-controlled learning and deterministic birthday/age projection.
- [14-assistant-guided-system-setup.md](14-assistant-guided-system-setup.md): assistant-guided bootstrap, system configuration, verification and recovery.
- [13-federated-memory-and-private-spaces.md](13-federated-memory-and-private-spaces.md): independent device/cloud/server/private memory spaces, scoped read/write profiles, explicit grants, destination checks, local inference with remote recall and device-private isolation.
- [11-conversation-first-and-capability-parity.md](11-conversation-first-and-capability-parity.md): conversational freedom, role overlays and governed CLI tool parity.
- [12-personal-uia-turn-engine.md](12-personal-uia-turn-engine.md): purpose-aware context assembly, independent conversation/work/event lanes, exact approval ownership and background-result integration.
- [09-proactive-personal-interaction.md](09-proactive-personal-interaction.md): owner-controlled spontaneous conversation, scoped Dream candidates, persona-consistent composition and durable delivery.
- [10-named-uia-navigation.md](10-named-uia-navigation.md): selected UIA name in navigation, shared identity/settings and all-client presentation; legacy private rooms stay separate.
- [01-integration.md](01-integration.md): ancestry, overlap resolution, gates, migration ledger.
- [04-source-closeout.md](04-source-closeout.md): inherited requirements, gaps, test evidence and acceptance for #177–#179.
- [02-persistent-uia.md](02-persistent-uia.md): persistent UIA lifecycle, execution and authority.
- [03-android-monitoring.md](03-android-monitoring.md): Android settings, monitoring and E2E.
- [05-personal-uia-experience.md](05-personal-uia-experience.md): continuous personal identity, conversation, learning and intent routing.
- [06-cloud-clients-and-identity.md](06-cloud-clients-and-identity.md): shared identity, protocol and CLI/TUI, Android and Web clients.
- [08-cognitive-workbench.md](08-cognitive-workbench.md): personal notebook, prospective memory, durable triggers, reminders, recurring web research and long-horizon work. All new features are proposed, not implemented.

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
- [x] Add source closeout criteria and record the full merge preview.
- [ ] Specify the new persistent UIA and Android monitoring work in their own design compartments.
- [ ] Real three-way merge #179 (and any deliberately selected later heads) into integration branch, preserve both ancestries. Record conflict resolutions and tests.
- [ ] Build/test merged baseline before assistant changes; carry forward physical Android / Tor / VM gates.
- [ ] Implement authenticated persistent UIA service, per-UIA model settings, bounded observer, cross-node job orchestration and mobile projection; tests per compartment.
- [ ] Independent review, exact merged-tree CI, upgrade/migration/release acceptance; only then ready-to-merge into dev.
- [ ] Verify the accepted source content and signed tree mapping through the policy-compliant dev landing before closing or retargeting the original PRs.

Known blockers: GitHub Actions account billing lock reported on #177/#178/#179; signed real Client cutover, actual Status Hub activation and original handset, physical Android rotation/multiwindow/approval tests, disposable VM terminal/DoD acceptance, latest focused regressions not all evidenced. Published Beta 73 and 540 debug unit tests are #179 evidence, not integrated build evidence. Connector inspection is targeted, not exhaustive line-by-line for all 700+ diff entries or full local Git checkout. Final integration needs a real authenticated Git worktree and CI. A non-interactive git ls-remote in the current execution environment failed to resolve github.com; the GitHub connector can inspect/write individual files but does not expose a safe branch-to-branch merge/conflict-resolution worktree. No synthetic merge commit was created. PR #180 remains draft; the source PRs are unchanged.
