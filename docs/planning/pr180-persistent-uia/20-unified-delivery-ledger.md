# 20 — Unified delivery ledger and architecture decisions

#180 is a draft integration branch. Its [Git inventory](01-integration.md) establishes ancestry for #177 `6066f611`, #178 `cbb0dcce` and #179 `bd234d17` at the reviewed candidate `0338a78e`. They were still open when rechecked on 2026-12-13. The earlier planning snapshot `a5bd7629` predates the actual integration. This ledger retains the original [source obligations](04-source-closeout.md) and tracks implementation separately from tested and released behavior.

## Current implementation and next evidence

The next acceptance target is [the working personal UIA walkthrough](v0-walkthrough.md). Keep the original three PRs open through verification. Record the exact tested commit, platform, capabilities and observations against [AC-01 through AC-29](20a-acceptance.md). Each package below keeps its exit conditions from section 2.

| Package | Source present in the integration | What still needs to be established |
| --- | --- | --- |
| I0 | The two real merges retain the selected parents. [All 185 conflicts](01a-merge-decisions.md) map to 20 decisions and Git objects. | Re-evaluate future upstream changes, sensitive automatic merges and the signed landing tree. |
| I1 | The [fbb477ec checkpoint](01-integration.md#integrated-checkpoint-fbb477ec) passed SonarCloud and the 19-package Linux check including test targets. The [gateway](04b-gateway-evidence.md) and [DoD and Android](04c-dod-android-evidence.md) rows separate the prior branch evidence. | Rerun the supported build matrix, tests, architecture and quality gates on one revision. Resolve outstanding CI results and test on hardware. |
| V0 | Android foreground submission and receipt lookup use the canonical host writer. The gateway can resolve a named fact against live disclosure authority. A confirmed turn can be exported for a separately reviewed read-only cycle. The existing trigger outbox and JobStore retain its identity. The owner launch ticket binds the detached worker to the original unclaimed job and the result receipt binds the completed checkpoint. Android retains a selected instance and one unresolved lookup in enrollment-bound encrypted storage. [Explicit reselection](v0-walkthrough.md#lost-foreground-acknowledgment) can recheck one completed historical receipt. [Expired worker leases](v0-walkthrough.md#lost-worker-after-claim) have a separate unknown outcome. | Demonstrate one complete run with two enrolled clients, a concurrent chat, lost ACK, handset close, coordinator restart, independent status and an approved result discussion. Include wrong-device, changed-fact and stale-attempt negatives. |
| V1 | A private catalog binds installed definitions, session and model revisions. The profile admits up to eight named instances with distinct grants and stores. The typed persona has validation and age projection. | Complete DSL and compiler round-trips, per-field ownership, reversible overlay, lifecycle pause and transfer with a single fenced coordinator. Check compatibility of existing profiles. |
| V2 | Conversational turns have no direct execution budget. The local work surface reuses TUI, role, tool inventory, Plan, Goal, approvals and WorkDriver. The owner can separately admit a scoped read-only Intent Cycle using its original chat receipt. | Verify actual tool parity and role limits, stopped and delayed approvals, cancellation, execution provenance and job visibility during chat. The TUI filters activity by launch origin. The model cannot access general job tools or stop work by ID alone. Add an exact job authorization at the effect before enabling those model operations. |
| V3 | Owner review covers one bounded dedicated fact, its device, revision, processor destination, canonical conversation audience and expiry. A verified completion summary can be approved separately for the same flow. | Add authorized selection and writes across multiple spaces, derived provenance, correction and forget, encrypted custody, device-only policy and offline tests. A past model answer can still disclose a fact after future use is revoked. |
| V4 | Existing notebook, goal, plan and scheduling stores remain authoritative for their data. Trigger admission uses a reviewed single occurrence. | Integrate the instance workbench, reminders, recurring schedules, scoped research and change tracking. Prove deduplication after restart without an idle model loop. |
| V5 | Generic Dream, diary, learning gates and feedback exist. The read-only cycle verifier distinguishes observed files from confirmed checks. | Bind observations to committed events and specific instances, persist a cursor, evaluate corrections and apply reversible descriptive changes under their own grant. Keep private spaces outside a profile-wide Dream sweep. |
| V6 | Operator-triggered status recovery and explicit result review are available as source paths. | Add opt-in spontaneous contact, durable delivery cursors, quiet hours, deduplication and withdrawal. Explicit reminders require their own policy. |
| V7 | Multiple selected instances and bounded local team contributions use exact grants, reserved budgets and receipts for a specific shared artifact. | Demonstrate separately authorized peer requests, cross-node placement, attempt-bound effect receipt, partition reconciliation and independent cancellation. Local integrity checking covers a narrower operation. |
| AD | The Warden factory selects native network isolation through explicit policy. The mobile projection conveys producer schema and independently verified defense history. | Run [the VM cases](20a-acceptance.md#ac-18). Independently gate incident assignment, bounded evidence, isolated analysis and recovery. No new enforcement rights are derived from learning. |
| V8 | Provisioning, model selection, named device grants, revocation and reference export have local entry points. | Exercise cold setup, credential failure recovery and plan confirmation without a working model. Prove each setup effect at its actual endpoint. |
| V9 | Android uses the native client for named selection, chat, reference export and authorized activity. The CLI provides explicit owner operations, the TUI supports interactive work, and the SDK can import an exact activity handle and read it over its own authorized carrier. Web has a selection entry. | Complete equivalent SDK-backed controls for all clients. Verify process death, stored reference recovery, migration, privacy, localization and revocation on actual handsets and authenticated Web. |
| V10 | The published #179 Beta 73 and its 540 Android tests are historical release evidence. | Verify the integrated APK, signing and migration, real Tor and Linux VM behavior, CI, independent review and deployment authority. |

## 1. Decisions and resolution of earlier wording

| ID | Binding target design | Reconciles |
| --- | --- | --- |
| A01 | Any number of explicitly provisioned named UIAs; one authority per instance, one canonical conversation writer per thread; distinct instances may run in parallel. No built-in persona. | 02/05/06/10/15/17: earlier singular UIA describes an instance, not a global singleton. |
| A02 | Persona/definition, instance, conversation boundary, runtime host, model route, memory read mounts, write target, synchronization, grants independently selected. | 13 overrides earlier local=GGUF language; only strict zero-egress requires local inference. |
| A03 | Static compiled DSL/IR and approved mutable per-instance descriptive overlay; deterministic calendar projection; one canonical representation and derived export. | 15/16/18: reflective update is not compiler mutation or arbitrary prompt rewrite. |
| A04 | Same persona for casual chat, work, setup and proactive conversation; no compulsory backlog or plan; operational instructions relevant to purpose; security always active. | 11/12; current UIA work contract must be scoped, not deleted. |
| A05 | CLI parity of actual authorized capabilities on equivalent host/role; direct/delegated/operator-only/unavailable distinctions. | 11/12/14: not unconditional model access or privileged command parity. |
| A06 | One existing job/runtime foundation, durable scoped triggers, separate conversation/work/event lanes; no continuous inference or new scheduler for each assistant. | 08/09/12/18/19; bootstrap deterministic journal before runtime exists, exact handoff. |
| A07 | Source-owned federated spaces; filter before rank, check destination before release; private derived state inherits source boundary. | 13/16/18; no automatic shared user profile. |
| A08 | User-configurable field learning, opt-in eligible automatic updates, pinned owner fields and core changes reviewed. | 15/16/18; legacy full-document tool remains approval-required. |
| A09 | Multi-UIA cooperation is owner-authorized application-level task admission; run-local organization and one root per execution tree unchanged. | 17/19; no unrestricted peer bus, no implicit inheritance. |
| A10 | Optional outreach independent of research/work grants; no productivity or engagement objective. | 08/09/11; explicit reminders independent of conversational contact. |
| A11 | No model/provider dependency for initial installation/recovery; secrets outside chat; operator-only changes preserve exact existing approval. | 14; named UIA assists after minimum bootstrap. |
| A12 | First-party safe Rust; no reverse compiler/storage dependencies; no privileged DoD TCB expansion. | all plans; actual dependency audit and native builds required. |

## 2. Sequenced delivery

Each package starts with a real source inventory and ends with a reviewable commit plus evidence. Keep feature negotiation fail-closed and existing private rooms intact; feature flag until acceptance. Packages may be split into reviewable commits or owner-approved stacked PRs, but never silently omit requirements.

| Package | Dependencies | Primary implementation seams | Required exit evidence |
| --- | --- | --- | --- |
| I0 source consolidation | none | 01/04; actual Git worktree, full path ledger | merge selected 178 then 179, exact source parents, conflict resolution and semantic review; no synthetic merge |
| I1 integrated baseline | I0 | Cargo/xtask, CI, existing mobile, transport and DoD tests | exact SHA/tree, supported feature matrix, source regressions and actual blockers recorded |
| V0 first vertical slice | I1 | runtime spec/assembly, session host/store, protocol/SDK, CLI and native mobile adapter | one named authorized instance, real chat + model choice, durable transcript, scoped recall, one detached job and reattach from second client; no implicit privilege |
| V1 identity/definition | V0 | DSL/IR/compiler, setup, runtime overlay, context provider | 10/15/16 static typed persona + owner edit/CAS, neutral defaults, age projection, independent instance storage; old artifacts compatibility |
| V2 purpose and capabilities | V0/V1 | core activation/round context, instructions, registries, roles, durable approvals | 11/12 actual CLI inventory direct/delegate/operator dispositions, ordinary chat while work parks, exact approval/result receipts |
| V3 memory federation | V0/V1 | memory/knowledge, authorized async mounts, native store, protocol | 13 local and remote inference independent, no implicit sync, source/destination grants, correction and private isolation |
| V4 cognitive workbench | V2/V3 | knowledge/ops, job admission and gateway, existing Dream schedule | 08 note + reminder without LLM, restart-safe trigger, recurring bounded web research with provenance/standing grant, meaningful change detection |
| V5 reflection and learning | V1/V3/V4 | 16/18 observer adapters, scoped records/cursors, Dream and field gate | empty field filled, evidence-supported corrections, scoped preference precedence, no-change no churn, opt-in auto and rollback, private separation |
| V6 proactive interaction | V4/V5 | 09/12 personal compose, event outbox, transcript/inbox | actual unsolicited relevant conversation with opt-in, no fake user message, no work agenda, quiet/mute/dedup/revoke |
| V7 fleet and team work | V2/V3/V5 | 17/19 directory, exact peer grant, job admission, WorkDriver and receipts | two independent instances and revisions, owner-direct parallel jobs, explicit team read-only contributions, then governed peer request and reservation/recovery |
| V8 guided setup | V0/V2/V3 | 14 install/doctor/config/onboarding/steward/enroll | deterministic cold start and no-model recovery, typed setup plan and exact verified effects, local memory with approved remote model |
| V9 full client parity | V0 and incremental V1–V8 | Android UniFFI/Compose, CLI/TUI, Web auth/SDK, notifications | same selected name/settings/history on authorized clients; private sources remain device-bound; offline/reconnect/unsupported states and deep links |
| V10 release acceptance | I1/V1–V9 | integration, security/privacy, physical phone/Tor/VM and CI | all open ledger items closed with named evidence or owner-approved explicit deferral; no unverified release |

V0 must be a working vertical prototype, not a UI mock, before adding broad behavior. V1–V9 can overlap after dependency contracts stabilize. No merge to dev based on planning commits or source-only tests.

See [Adaptive defense and isolated incident analysis](23-adaptive-defense-and-isolated-incident-analysis.md#ad7--delivery-and-ownership) for the DoD-specific AD-A onward delivery and acceptance gates. They follow source closeout; the optional live-protection work is separate from baseline containment and incident analysis.

## 3. Shared contract boundaries

Use existing IDs where semantics match; new typed references must include authenticated owner/issuer and appropriate authority/space/instance binding. Reuse shared vocabulary only where genuinely cross-crate. Runtime/application owns instance coordination, effective profiles, admission and field evolution; DSL owns static declarations; memory/knowledge own evidence and existing stores; job store owns work lifecycle; protocol/SDK expose optional typed operations; clients project state. Do not introduce reverse deps or broaden privileged TCB. Exact storage encryption, schema negotiation and Cargo graph are implementation review items, not assumed complete.

Unified admission order: authenticated actor and target -> current instance/membership/grants and epoch -> purpose and explicit restrictions -> source/memory/visibility and destination -> capability/role/sandbox and live revocation -> bounded budget and required owner approval -> durable intent/idempotency -> existing execution -> actual evidence/receipt -> authorized publication. A model-proposed intent, reflection or peer message is never authority.

## 4. Acceptance matrix and evidence ledger

For each item store status (open/implemented-unverified/verified-exact-SHA/explicitly-deferred), source refs, test command, features/platform, fixture, actual receipt/output, observed limitations and reviewer. Source coverage is recorded above. The acceptance chains remain open until an exact result is recorded.

- Identity and chat: arbitrary persona, neutral defaults, rename/model/device switch, normal chat no work agenda, two same-name instances independent, birthday fake clock and optional event.
- Scope and custody: source before rank, destination before inference, local storage with remote model, strict offline zero-egress, separate private logs/index/backup, revoke/forget invalidation and no cross-tenant/instance leakage. Actual storage/key/retention review.
- Jobs and recovery: foreground chat while detached job parked, exact approval, cancellation, stale fence, duplicate or ambiguous receipt, crash/restart/partition, no automatic multi-primary, bounded queues and actual budgets.
- Workbench: note/write destination, deterministic reminder, recurring research with sources and no-change result, unauthorized domain/prompt injection rejected, no idle model call.
- Learning: explicit vs situational preference, independent evidence, empty self-description, core field pin, no-change no churn, correction/forget, duplicate and stale patch, rollback preserves grants, no learned instruction elevation.
- Fleet: same base distinct instances; owner-direct concurrent work; explicit shared artifacts and peer grant; no confused deputy, cycles or budget multiplication; exact source revision and attribution.
- Setup: no model/provider bootstrap, secrets never in prompt, operator-only selections, target proof, verified config vs actual connection, partial transaction/recovery, optional maintenance.
- Clients: current name and config, real provider/transport, multi-device ordering and unread replay, old client negotiation, Android process death/rotation/multiwindow, no stale deep link or private push.
- Source closeout: all 04 items including DoD/terminal/Onion, old-client and real physical/VM evidence. Existing source PRs are not integrated evidence.

## 5. Open blockers and explicit decisions

The authenticated checkout and the complete three-way merge are available. At `0338a78e`, GitHub returned no Actions runs and SonarCloud reported a failed quality gate with C ratings for security and reliability. The [analysis table](01-integration.md#static-analysis-on-0338a78e) tracks each returned bug and vulnerability. The [subsequent scan](01-integration.md#integrated-checkpoint-07b41539) on `07b41539` retained security C with two open path findings. Earlier branches reported a billing restriction. Confirm the current CI condition at the candidate revision, review every affected rule and verify the rerun before claiming resolution.

Keep actual physical Android, signed Tor cutover, disposable VM, authenticated Web, migration and independent release evidence separate. Retain the single coordinator, explicit grants, destination review and disabled-by-default outreach. A network timeout alone never grants another coordinator authority. Resolve all remaining [source obligations](04-source-closeout.md) and [integrated behavior checks](20a-acceptance.md) or record an explicit owner decision with scope and release consequences.
