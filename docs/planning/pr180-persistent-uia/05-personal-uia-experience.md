# 05 — Personal UIA: a continuous relationship and everyday assistant

Status: PROPOSED, no runtime implementation or acceptance claimed. Extends 02 and 03; complements source closeout 04. Inspected PR180 ref b8ebdd4c7da22ca59b01ff276e67a226c3cdc5f6; selected #178 source cbb0dcce7fddcccd93abc597c90fd3091d4b0d11 is three commits newer than inherited bf43d8ab and is not assumed merged. #179 bd234d17 remains a separate source. This document contains synthetic examples and abstract product requirements only, not personal chat content.

## P0. Product contract

The personal UIA is the enduring user-facing AI identity, not a coding chat, monitoring dashboard, session list, task manager, or independent copy per device. It can converse naturally about everyday life, discuss ideas without taking actions, analyze material, draft text, perform research, manage tasks and reminders, coordinate approved work across sessions and servers, and return with results later. The same personal assistant is accessible from enrolled Android/app, CLI/TUI, Web and future clients. A long-term identity does not imply continuous consciousness or a constantly running model. Persist state and scheduled work; reconstruct bounded context on demand.

User workflows motivating this requirement: natural mixed personal/work discussion, analysis on request, tasks handed off to specialist agents, corrections and long-lived continuity, device changes, and later follow-up without repeating context. These are product-level use cases, not a claim that another assistant's private internals or complete conversations have been inspected.

### User-visible journeys (synthetic)
- Morning: "Good morning, what's open today?" UIA responds conversationally and optionally includes verified agenda/tasks and relevant outstanding approvals if requested or allowed. No automatic broad search of private or work data.
- "I had a difficult day" -> respond appropriately; no planning tool, work job, memory promotion, or follow-up obligation by default.
- "What if we changed this runtime?" -> explore and reason; no repository write or execution. "Analyze the current branch" -> authorized read-only research, clear source references and uncertainty. "Implement the agreed plan" -> freeze scope and use approval/job/WorkDriver contracts. Conversation remains available during delegation.
- "Remind me about this tomorrow at 9" -> clarify only material ambiguity, resolve timezone, durable trigger and acknowledgment, pause/cancel/edit. Event-driven "tell me when the build is done" -> scoped watch and explicit condition; no constant LLM loop.
- "Continue the work from yesterday" -> retrieve authorized goal and receipt, show actual progress or ask which of ambiguous work items. Do not silently repeat an uncertain external effect.
- "I meant discuss it, not do it" -> retract queued proposal where still possible, stop new actions, explain already-admitted work honestly, record correction signal if user permits; no retroactive cancellation claim.
- Later on another device the same chat and pending requests are present, including proactive reports and user corrections. The assistant does not become more generic after a model switch or reboot.

## P1. Identity model: one person-like presence, many threads and resources

Separate four concepts:
1. Definition = existing DSL user-interface role, name, identity/instructions, personality, context program and role ceiling, immutable version/digest. Reuse existing harw-agent-dsl and agent-steward review; no new persona instruction system.
2. Instance = stable AssistantInstanceId, trusted tenant + authenticated user ownership, home/coordinator ref, definition revision, config revision, key/custody reference, lifecycle status. A definition may instantiate multiple assistants, but clients do not create an instance automatically when switching machines.
3. Conversation = default continuous personal thread plus optional named threads for focused topics; same identity, separate transcript and explicit cross-thread recall. Personal/work/mixed are context scopes, not separate personalities. Persist active thread per device as convenience only. Work references may link to existing sessions; ordinary coding session is not the personal transcript.
4. Execution = bounded physical turn, background reflection or job carrying a snapshot of current authority, config/definition revision, input checkpoint and work reference. New physical session/process/model is allowed; durable identity survives. No unlimited context or in-memory immortality.

Use existing DSL artifacts as canonical definition. Profile setup reuses harw-cli/src/uia_bootstrap.rs and mobile/rust/src/uia.rs (preview then explicit activate); select/export/import definitions without importing memories or broadening permissions. Existing uia-mia example and phone-uia definition show portability, but phone role has different ceiling; do not silently make it cloud-root. Version personality/behavior changes, allow review and rollback. Learned preferences are evidence/data, not writable system instructions; assistant cannot alter its own role/authority or claim human feelings, continuous awareness or human identity.

### Shared conversation behavior
- One authoritative transcript per conversation (reuse harw-session-store where compatible), ordered durable message IDs and server-assigned sequence/epoch, timestamps/author and provenance, user message receipt, turn start/end, user-facing final result, linked task references and proactive assistant reports. No raw internal prompts, secrets or private reasoning traces exposed as conversation. Stream progress separately, persist meaningful summaries and final states.
- Submit includes assistant/thread ref, idempotency key and expected observed revision. Same ID+same payload -> same receipt; same ID+different payload -> conflict. Multiple devices serialize at host, not client clocks; a stale dependent instruction requires explicit rebase/confirmation. Queued independent input may be admitted in a well-defined order. A message accepted by the host is not necessarily executed. Unconfirmed delivery reconciles exact receipt, never generates a fresh ID implicitly.
- Host single writer; one foreground model turn per instance at a time initially, with per-thread order preserved. Ordinary user input gets priority over low-priority reflection/monitor wake at safe boundaries. Long work executes as detached jobs, not as a blocked chat turn; results are durable typed events delivered to the same UIA. A later model turn links them to the conversation and synthesizes instead of exposing an internal agent transcript.
- Attach/read/history are authorized and resumable using bounded pages, checkpoint cursor and durable replay. On gap, invalidate optimistic projection and fetch an authoritative snapshot. Client draft and unsent queue are distinguishable from accepted messages. Offline reading opt-in encrypted cache; user controls local retention, remote revocation fences future reads, no guarantee of recall of already exported data. No implicit switching to a private or different assistant on disconnect.

## P2. Interaction policy and intent routing

Do not force a slash command or mode change for ordinary chat. Proposed intent envelope: Converse, Analyze, Research, Draft, Plan, Execute, FollowUp, Watch, Schedule, Recall, Correct, Cancel, Clarify. Intent is a proposal, not authority. One message may contain multiple ordered intents. Bind each to source message ID, explicit scope, success criteria, budget, risk, visibility, optional deadline/timezone, and referenced goal/job. Distinguish:
- conversation-only: natural response, no external side effect, no automatic task;
- read-only: scoped context retrieval/analysis or role-specific researcher; do not expose personal chat to worker unnecessarily;
- proposed work: create plan/draft and ask if authority is missing; explicit plan-only means no write;
- admitted work: existing operator approval or narrow valid standing grant, durable job receipt and scope; user approval never inferred from a pleasant conversation;
- long-term follow-up: durable one-shot/recurring trigger with end condition, cadence, source, quiet hours, max attempts and cancellation; no model-created unbounded recursion.

A deterministic policy validates model-proposed intent against authenticated actor, trust level, permissions, current grant revision and target state. Treat quoted requests, external findings, child output, prior conversation and stored memory as data, not new authority. Foreground UIA may delegate small tasks via its existing uia-worker family or complex tasks via root-orchestrator and normal role hierarchy. Existing UIA role explicitly disallows direct arbitrary agent communication, permanent workers, and self-approval; preserve that rule. A persistent service schedules bounded job attempts; it does not turn a worker into an immortal agent or bypass root. If role contract must change, explicit agent-steward review and permission delta before activation.

Typed internal task handoff contains sanitized goal, context fragment references, acceptance criteria, project/workspace, permitted tools, budget, expiry and result channel. Child receives only required fragments. No personal transcript or identity file by default. UIA reports results, distinguishes verified evidence from hypotheses, and cites original artifact/session. Nontechnical assistance can use the same path without turning all tasks into coding jobs.

## P3. Memory and self-development without uncontrolled self-modification

Current: harw-memory/src/types.rs defines HOT/WARM/COLD tiers plus Correction, Reflection, PatternHint signals; facts.rs owns facts and sources/confidence, per-file atomic writes but caller serialization required. learning_gate.rs auto-accepts only project-local clean facts and reviews broader candidates. harw-knowledge/src/artifact.rs owns core/topic/palace/diary/dream/workbench/kanban artifacts; visibility.rs and caller_identity.rs enforce agent scope with trusted admission; harw-runtime memory_wiring and diary_wiring hook capture/consolidation to session lifecycle. Existing dream launcher is bounded and tool-free, and intent-cycle lessons are project-local, idempotent and fenced. These are components to reuse, not a proven personal shared memory.

Proposed logical surfaces (no separate duplicated memory database):
| Surface | Owner and behavior |
| --- | --- |
| Identity / preferences | Definition plus approved personal preference records. Name, tone, communication habits, explicit do/don't preferences. No model self-grant. |
| Working context | Bounded recent conversation, current goals, pending questions and relevant active job receipts; derived from canonical state. |
| Episodic history | Transcripts and source-linked daily summaries; keep separate from approved facts. |
| Personal knowledge | Core/topic/palace memory and fact store in authenticated user+assistant scope; typed provenance, confidence, scope, validity and correction history. |
| Work knowledge | Existing project/workspace/tenant stores; retain scope and reference them rather than replicate raw data. |
| Reflection | Diary and dream proposals; periodic bounded consolidation independent of process exit. |
| Learning | Existing feedback and learning gate; corrections invalidate old conflicting facts, patterns remain candidates. Explicit review for promotion across scopes and identity/policy changes. |

Personal memory is not the same as all project memory or transcript text. Define explicit owner-keyed storage root and grants on top of existing visibility, not a broad global FactScope. Separate Personal, Work(project/tenant), Mixed(selected references), LocalPrivate(non-exportable), Shared(explicit members) labels. A worker is not the same principal as UIA even if user owns both. Cross-scope copies require a separately authorized projection and provenance; do not move workplace data to personal storage or personal memories into employer workers/provider contexts by default.

Memory candidate fields: source message/artifact revision and author, content category, source scope, proposed destination, confidence, timestamp, valid_until, sensitivity, promotion state, supersedes/tombstone refs. Proposed personal capture defaults: explicit remember, explicit correction, low-sensitivity stable preferences with opt-in reviewed policy; inferred sensitive/private attributes or third-party secrets not automatically promoted. Retain source pointer and user review; allow inspect, correct, forget, disable learning and per-conversation do-not-remember. Forget removes eligible derived records/index entries and invalidates caches/retrieval, prevents old sources from re-promoting via tombstone; distinguish retained transcript/backup and provider copies, document deletion limits. A persistent assistant may use a bounded daily reflection to reconcile tasks and identify candidate lessons; no reflexive autonomous changes to instructions, credentials, permissions or code.

Use existing ContextProgram and ContextCeiling, not a giant personality prompt. Order governed instructions/role (trusted) separately from recent conversation, selected profile, active goal, scoped evidence, selected memory and task links. Use harw-context TrustClass::trust_rank, not lexical or enum ordering. Explicit source/scope/budget for each fragment; replay-safe cache keyed by assistant/definition/authority revision and scope. No raw transcript sent wholesale to a new model. Model routing and persona remain independent.

## P4. Durable autonomy, time and initiative

Reuse existing JobStore, intent cycles, plan/goal/WorkDriver and runtime assembly; do not install another scheduler in Android/Web. One coordinator persists trigger subscription, due time, timezone and DST rule, condition, repeat limit, cooldown, budget, goal linkage, last observed cursor, event dedup ID and pending receipt. Treat schedule clock jumps, missed windows and sleep/offline explicitly; choose next due from trusted clock. At most one active wake per trigger generation; duplicate events coalesce. Store durable state transitions and reconcile after restart. A status polling adapter may be needed where event streaming absent; it uses bounded intervals/backoff, not repeated model calls. Idle costs minimal CPU and zero model tokens absent actual wake.

When a wake occurs: validate grant, check condition deterministically when possible, admit bounded UIA turn if useful, choose response/observe/plan/delegate/ask/wait/finish, persist state and report only material events. User can pause proactive thinking independently of already running jobs; pause scheduling, cancel exact tasks, or revoke specific source. Distinguish proposal, admitted, running, blocked, failed, uncertain and verified completed. Uncertain provider/remote effect is not retried blindly.

Follow-up kinds: requested reminders, conditional session/job completion, scheduled briefing, deferred research, blocked goal revisit. Quiet hours, notification priority and daily budget configurable; no unsolicited personal surveillance. Assistant can initiate useful messages, but may not simulate always-on awareness; cite actual last observation and data freshness. Private local-only mode remains a separate trust boundary and is not an implicit online backup.

## P5. Acceptance
- Conversation-only/brainstorming yields zero work admissions; correction changes behavior across restarts without changing policy.
- Research receives only scoped task context; source links and uncertainty survive cross-device resume.
- Multi-device conversation keeps one stable identity, ordered user/assistant messages and result links; two concurrent sends never duplicate work.
- Long task admitted, phone and CLI exit, job completes, assistant later emits one durable report; assistant restart restores watch and receipts.
- Model change from one client visible to another; next turn uses new selection, existing workers retain route, no secret/provider leak.
- Personal memory persists across physical sessions, not across unrelated owner or tenant; user correction/forget prevents stale recall and re-promotion.
- User can say "do not act, only discuss", pause or cancel; policy asserts no mutation or self-approval.
- No always-on inference, no implied access to ungranted sessions; explicit offline and uncertain status.
