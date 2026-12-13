# 20 — Unified delivery ledger and architecture decisions

Status: PROPOSED; integration and implementation OPEN. Planning baseline a5bd7629e68ed13717267cb2e3f8aa4bfc8bae36; source PRs rechecked: 177 6066f611e657aa2255490c3cec7cdcc481623427, 178 cbb0dcce7fddcccd93abc597c90fd3091d4b0d11, 179 bd234d170a3c954be53828e905aa33d5faa4134f. All three open/unmerged at inspection. No local merge, Cargo execution, CI or deployment performed here. This ledger coordinates existing plans rather than superseding source closeout or silently dropping features. Owner acceptance of design direction is not release approval or runtime authority.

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

For each item store status (open/implemented-unverified/verified-exact-SHA/explicitly-deferred), source refs, test command, features/platform, fixture, actual receipt/output, observed limitations and reviewer. Current status all new runtime work OPEN.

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

Existing PR description reports unavailable authenticated Git checkout and Actions billing lock; these were not independently retested in this planning pass. Connector file edits are not a safe full three-way merge. Need real checkout and full conflict ledger (earlier preview 185 paths, not a fresh count), exact source build/CI, physical Android/real Tor/VM/Web auth acceptance. Need review of encrypted per-instance stores, key custody, migration, atomicity across stores, provider destination/retention, actual role/effect gates, schedule and field schema, source cursor and budget instrumentation, generated client contracts. Proposed defaults: fixed coordinator v1, no peer grants until enabled, no implicit shared memory, review core identity, opt-in low-risk learning and outreach, no required local model except strict offline. These are reviewable design defaults, not activated settings.
