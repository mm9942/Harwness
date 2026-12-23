# PR 180 — Runtime, transport, Android and the persistent personal UIA

**Draft integration, 21 December 2026.** The [GitHub and ancestry check](01-integration.md#source-recheck-on-21-december) found the open heads of #177, #178 and #179 in #180 at `65cd7375`. The branch targets `dev`. All 29 final acceptance chains remain open.

Use the [release dependencies](20-unified-delivery-ledger.md#source-release-dependencies) to schedule [#177 server and CLI](04f-177-closeout.md), [#178 gateway and Onion](04e-onion-closeout.md) and [#179 Android](04d-android-closeout.md). The source plans still require independent review, disposable Linux VM and physical phone evidence. The first combined trial uses [two devices and separate Owner and phone starts](20a-acceptance.md#ac-02).

Start with [the outstanding work for #177–#179](04-source-closeout.md), [the conflict decisions](01a-merge-decisions.md) and [the delivery ledger](20-unified-delivery-ledger.md). The [29 acceptance chains](20a-acceptance.md) require evidence on the integrated revision. [The first working-assistant milestone](v0-walkthrough.md) is a normal conversation with explicitly authorized recall, one independently approved background job, conversation during execution, restart recovery and review of the same result from two authorized clients.

The [hosted gate history](01-integration.md#integrated-checkpoint-9ef55019) and the [later analysis and local checks](01-integration.md#later-checkpoints-after-f5993e8a) identify their exact commits. The [reviewed Persona editor](../../design/personal-uia-persona-disclosure.md) and [read-only WorkDriver status](../../design/personal-uia-workdriver-observation.md) have distinct authorization and acceptance paths.

The goal is one or more independently persistent, user-defined personal UIAs visible by selected name in the APK, configurable in Settings, capable of long-horizon thinking, authorized cross-server and cross-session monitoring, delegation and durable execution. Preserve private local/cloud/shared rooms as distinct trust boundaries.

[The signed Beta 79 candidate](04c-dod-android-evidence.md#signed-beta-79-candidate) from `ba0bf5bc` passed 717 JVM and 408 mobile-core tests, both mobile Tor cases and the preflight against Stable 61 and Beta 78. The [handset procedure](../../../mobile/PHONE-TEST-BETA-79-DE.md) separates manual acceptance from public OTA delivery.

[Beta 78](04c-dod-android-evidence.md#signed-beta-78-and-ota-delivery) shipped from `27a9919c`. Both saved Onion addresses can be inspected before connecting. Reopening an ordinary chat can recover a pending question or answer. The optional prepared work request requires independent approval. See the [phone checklist](../../../mobile/PHONE-TEST-BETA-78-DE.md) and [operating evidence for separate Chat and Hub services](04b-gateway-evidence.md#static-owner-deployment-on-16-december). The remaining work is grouped by [#177](04f-177-closeout.md), [#178](04e-onion-closeout.md) and [#179](04d-android-closeout.md).

[Beta 77](04c-dod-android-evidence.md#signed-beta-77-and-ota-delivery) shipped on 16 December from `ca958f3a`. It adds personal history continuation and stricter handling of stale approvals and Hub status. The [handset checklist](../../../mobile/PHONE-TEST-BETA-77-DE.md) covers the upgrade, independent model choices and both Onion addresses.

[Beta 76](04c-dod-android-evidence.md#signed-beta-76-and-ota-delivery) shipped on 16 December 2026 from `2829e87c` with selection of device and server UIAs without a file. The signed release passed 671 JVM tests, 385 Linux mobile-core tests, two real Tor fixtures and a public Beta download. The update event moved from 75 to 76 while Stable stayed at 61. [Physical upgrade and handset checks](android-walkthrough.md) remain open.

The [15 December CLI run](04-source-closeout.md#repeated-on-15-december) exercised three PTYs. [Live Tor runs](04b-gateway-evidence.md#personal-gateway-runs-on-15-december) covered profile changes, recall, Goal overlap and signed Client cutover. The [Beta 76 source](04c-dod-android-evidence.md#mobile-candidate-on-2829e87c) passed both Tor fixtures and [SonarCloud](https://github.com/mm9942/Harwness/runs/153011051563). Managed status, physical installs and privileged VM tests remain separate gates.

The [16 December runs](04b-gateway-evidence.md#personal-gateway-runs-on-16-december) demonstrate two authorized clients reading the same Goal and Intent Cycle outcomes after restart, denial on a third device and independent static Hub status. [Further cutover runs](04b-gateway-evidence.md#further-signed-cutover-and-recovery-runs) passed signed Internal rotation and a Client switch during detached work on separate revisions. [Recovery checks](04b-gateway-evidence.md#recovery-checks-on-0de71191) passed managed status, recall, lost acknowledgment and Internal attempt binding on `0de71191`. [Desktop replay and Internal cutover](04b-gateway-evidence.md#paired-cutover-checks-on-0223f844) both passed using the `0223f844` build. The candidate proof fixture still lacked a signed offer. [SonarCloud](https://github.com/mm9942/Harwness/runs/153127093877) passed on `d2fc3ffd`.

The [21 December Owner chat trial](04b-gateway-evidence.md#owner-conversation-grant-on-21-december) exercised a grant until revocation during a parked Goal over Tor. The [offline updater trial](04c-dod-android-evidence.md#offline-publisher-check-on-21-december) used signed packages in a disposable feed. The public manifests still offered Stable 61 and Beta 78 when checked.

## Source pins rechecked on 2026-12-21
| Ref | exact inspected head | role |
| --- | --- | --- |
| dev | 42b85317b15bc2baef362ebd00b51239d7c89324 | final integration target |
| #177 feature/dod-onion-terminal | 6066f611e657aa2255490c3cec7cdcc481623427 | runtime, WorkDriver, DoD, terminal, approvals |
| #178 inherited by #180 | bf43d8ab586ae95044c58e848ee0f3e626856b71 | actual ancestry before consolidation |
| #178 selected for consolidation | cbb0dcce7fddcccd93abc597c90fd3091d4b0d11 | three additional Owner/Hub commits integrated |
| #179 feature/android-workspace-redesign | bd234d170a3c954be53828e905aa33d5faa4134f | workspace, foreground service, private Assistant, Beta 73 |
| #179 base | 85f8ce9b2e56906b0c3827f808799c9129e2d4dc | owner-mobile52 |
| #178/#179 merge base | 530c0bda9a365e1bcaef6aa211656a522ecd0c0f | three-way integration |

The [21 December check](01-integration.md#source-recheck-on-21-december) found the same source heads and bases as the 16 December review of `47746be4`. The selected tips also remain ancestors of `65cd7375`.

The selected #178 tip contains exact #177 and entered #180 in signed merge `34724298`. The four plan documents are present at `ebd104fe`. Merge `e4ad06ee` integrated the full #179 head using base `530c0bda`. The three-way preview identified 185 conflicting paths (110 content, 75 add/add). Full Git diffs of the source PR ranges count 392 / 178 / 156 paths and 66 direct overlaps. The path-overlap measure uses the PR bases. The conflict measure uses the actual merge base and includes divergent #179 ancestry.

## Plan compartments
- [26-owner-approvals.md](26-owner-approvals.md): device access requests answered from an owner phone, the TUI or one short command.
- [25-agent-selection.md](25-agent-selection.md): automatic choice of the best defined agent per role and strict inheritance of rights.
- [24-project-memory.md](24-project-memory.md): optional isolated memory for new projects, its read settings and the release to other projects.
- [23-adaptive-defense-and-isolated-incident-analysis.md](23-adaptive-defense-and-isolated-incident-analysis.md): live containment, evidence custody, isolated incident analysis and a separate future verified shield lifecycle.
- [21-unified-endpoint-control-and-diagnostics.md](21-unified-endpoint-control-and-diagnostics.md): bidirectional authorized endpoint management, mobile remote diagnostics, independent capture/subscription leases and UIA incident investigation.
- [22-assigned-uia-dod-and-decision-learning.md](22-assigned-uia-dod-and-decision-learning.md): optional DoD assistant assignment, incident orientation, decision preferences and independent authority.
- [20-unified-delivery-ledger.md](20-unified-delivery-ledger.md): reconciled architecture decisions, implementation dependencies and release evidence.
- [16-reflective-definition-and-user-learning.md](16-reflective-definition-and-user-learning.md): scoped reflection, field bindings and user understanding.
- [17-multi-uia-fleet-and-cooperation.md](17-multi-uia-fleet-and-cooperation.md): independent persistent assistants, owner-managed groups and governed peer work.
- [18-adaptive-learning-pipeline.md](18-adaptive-learning-pipeline.md): incremental observations, preference resolution, reflective field updates and evaluation.
- [19-collaborative-work-and-coordination.md](19-collaborative-work-and-coordination.md): team contributions, scoped peer admission, budget reservations and recovery.
- [01-integration.md](01-integration.md): ancestry, overlap resolution, gates, migration ledger.
- [04-source-closeout.md](04-source-closeout.md): inherited requirements, gaps, test evidence and acceptance for #177–#179.
- [02-persistent-uia.md](02-persistent-uia.md): persistent UIA lifecycle, authority, model roles and orchestration.
- [03-android-monitoring.md](03-android-monitoring.md): Android monitoring, settings and UIA projection. Existing room and session boundaries remain enforceable during integration.
- [05-personal-uia-experience.md](05-personal-uia-experience.md): continuous personal identity, conversation, learning and intent routing.
- [06-cloud-clients-and-identity.md](06-cloud-clients-and-identity.md): shared identity, protocol and CLI/TUI, Android and Web clients.
- [08-cognitive-workbench.md](08-cognitive-workbench.md): personal notebook, prospective memory, durable triggers, reminders, recurring web research and long-horizon work. These features remain proposals.
- [09-proactive-personal-interaction.md](09-proactive-personal-interaction.md): owner-controlled spontaneous conversation, scoped Dream candidates, persona-consistent composition and durable delivery.
- [10-named-uia-navigation.md](10-named-uia-navigation.md): selected UIA name in navigation, shared identity/settings and all-client presentation; legacy private rooms stay separate.
- [11-conversation-first-and-capability-parity.md](11-conversation-first-and-capability-parity.md): conversational freedom, role overlays and governed CLI tool parity.
- [12-personal-uia-turn-engine.md](12-personal-uia-turn-engine.md): purpose-aware context assembly, independent conversation/work/event lanes, exact approval ownership and background-result integration.
- [13-federated-memory-and-private-spaces.md](13-federated-memory-and-private-spaces.md): independent device/cloud/server/private memory spaces, scoped read/write profiles, explicit grants, destination checks, local inference with remote recall and device-private isolation.
- [14-assistant-guided-system-setup.md](14-assistant-guided-system-setup.md): assistant-guided bootstrap, system configuration, verification and recovery.
- [15-living-uia-definition-and-evolution.md](15-living-uia-definition-and-evolution.md): typed persona DSL, versioned identity evolution, user-controlled learning and deterministic birthday/age projection.

## Source anchors before integration
- [Runtime Assembly active UIA resolution](https://github.com/mm9942/Harwness/blob/c7b4ac1d19341d2a1bd67259d7c91e5cf44e8ef6/harw-runtime/src/assembly.rs#L4847): only Tui/OneShot; [runtime entry profile](https://github.com/mm9942/Harwness/blob/c7b4ac1d19341d2a1bd67259d7c91e5cf44e8ef6/harw-runtime/src/spec.rs#L314) ordinary SessionHost has different ceiling. Do not silently elevate all SessionHosts.
- [LocalHost](https://github.com/mm9942/Harwness/blob/bd234d170a3c954be53828e905aa33d5faa4134f/harw-local-host/src/lib.rs): one RuntimeAssembly per hosted session, note explicitly calls out UIA gap.
- [Local room](https://github.com/mm9942/Harwness/blob/bd234d170a3c954be53828e905aa33d5faa4134f/mobile/rust/src/uia_room.rs): local GGUF, no tools or context providers. [UIA profiles](https://github.com/mm9942/Harwness/blob/bd234d170a3c954be53828e905aa33d5faa4134f/mobile/rust/src/uia.rs): existing DSL definitions, active_uia_definition.
- [Cloud Assistant](https://github.com/mm9942/Harwness/blob/bf43d8ab586ae95044c58e848ee0f3e626856b71/harw-session-host/src/cloud_assistant.rs): separate authenticated room/model boundary, no SessionPort/tools/jobs; explicit model routes and recall. [Existing protocol](https://github.com/mm9942/Harwness/blob/bf43d8ab586ae95044c58e848ee0f3e626856b71/harw-protocol/src/session_port.rs): optional cloud assistant features incl shared room, model choice, manual Cloud work. Keep these contracts; new explicit capability for persistent UIA, never reinterpret room APIs as orchestrator grants.
- [Worker role routing](https://github.com/mm9942/Harwness/blob/c7b4ac1d19341d2a1bd67259d7c91e5cf44e8ef6/harw-runtime/src/uia_worker_routing.rs): independent provider/model pins; existing running workers retain route.
- [Host single writer](https://github.com/mm9942/Harwness/blob/bf43d8ab586ae95044c58e848ee0f3e626856b71/harw-session-host/src/lib.rs), [JobStore fencing](https://github.com/mm9942/Harwness/blob/c7b4ac1d19341d2a1bd67259d7c91e5cf44e8ef6/harw-session-store/src/job_store.rs), [durable agent jobs](https://github.com/mm9942/Harwness/blob/bf43d8ab586ae95044c58e848ee0f3e626856b71/harw-runtime/src/agent_job_wiring.rs), [overview](https://github.com/mm9942/Harwness/blob/bf43d8ab586ae95044c58e848ee0f3e626856b71/harw-session-host/src/overview.rs), [knowledge](https://github.com/mm9942/Harwness/blob/c7b4ac1d19341d2a1bd67259d7c91e5cf44e8ef6/harw-knowledge/src/lib.rs).
- Historical source changes include [#177 exact nft rule readback](https://github.com/mm9942/Harwness/commit/6066f611e657aa2255490c3cec7cdcc481623427), [#178 managed Client listener-bound successor proof](https://github.com/mm9942/Harwness/commit/bf43d8ab586ae95044c58e848ee0f3e626856b71), [#179 live Tor approval replay with second chat](https://github.com/mm9942/Harwness/commit/bd234d170a3c954be53828e905aa33d5faa4134f).

## Non-negotiable invariants
1. No cross-tenant access, implicit inheritance of device/operator grants, automatic approval, private-room leakage or unverified transport fallback.
2. One authoritative UIA coordinator per tenant/profile/instance and one writer per session; devices are clients. A partition cannot create two active authorities. No claim of transparent HA until a durable quorum or explicitly fenced transfer exists.
3. Actual work uses existing durable jobs, plan/goal stores, Intent Cycles, WorkDriver and registry; no duplicate Android agent engine, scheduler or memory DB.
4. Existing cryptographic pins, independent Hub/Client trust and receipt recovery, DoD TCB, least privilege and safe Rust baseline survive consolidation.
5. Every new wire feature is optional/negotiated; old clients/servers remain compatible. Private local model never silently falls back to cloud. Existing Beta update signing and storage migration remain intact.

## Implementation ledger

Start integrated acceptance with the [working assistant walkthrough](v0-walkthrough.md). The [29 acceptance cases](20a-acceptance.md) distinguish source, fixtures and actual delivery on one revision. Use the [isolated VM procedure](vm-walkthrough.md) for AC-18–23 and the [physical Android walkthrough](android-walkthrough.md) for the signed upgrade, local chat and two-device checks.
- [x] Retrieve PR metadata, compare ancestry, retrieve full PR path lists, inspect exact latest commit diffs and targeted source contracts.
- [x] Start integration branch at pinned #178 HEAD (includes #177).
- [x] Add source closeout criteria and record the full merge preview.
- [x] Record the persistent UIA and Android monitoring designs in their own plan documents.
- [x] Integrate #179 with both parents retained and map all 185 conflicts in [the decisions](01a-merge-decisions.md) and [the path inventory](integration-paths.tsv).
- [x] Record the initial Linux and ARM64 compile results and distinguish source-branch runs from integrated runs.
- [x] Compare every automatically merged path against both parents and trace high-risk changes through the [source review](01-integration.md#automatic-merge-review).
- [ ] Verify the integrated behavior, migrations, quality gate and signing requirements on the final candidate.
- [ ] Complete the working personal UIA milestone on the actual gateway, model route and second client. Keep bounded status observation distinct from delegation, approvals and provider disclosure.
- [ ] Close each subsequent package in [the delivery ledger](20-unified-delivery-ledger.md) or record an explicit owner decision.
- [ ] Independent review, exact merged-tree CI, upgrade/migration/release acceptance; only then ready-to-merge into dev.
- [ ] Verify the accepted source content and signed tree mapping through the policy-compliant dev landing before closing or retargeting the original PRs.

The [managed Status path](04b-gateway-evidence.md#current-managed-owner-status-path) included in Beta 74 requires separate commissioning and explicit opt-in. Open acceptance includes exact-tree CI, signed Client cutover, independent Status Hub access on the enrolled handset, physical Android rotation and approvals, and disposable VM terminal and DoD tests. GitHub Actions reported an account billing lock for the source PRs. Beta 73 and the 540 Android debug unit tests cover the published #179 source revision.
