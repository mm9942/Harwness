# 12 — Personal UIA turn engine, context continuity and concurrent work

Status: PROPOSED, implementation design; no runtime changes or tests claimed. Extends 02, 05, 06, 08–11. Inspected PR180 c5267563ede8aff1b124aea20d051e8b47f14644. Source consolidation #177–179 still precedes implementation. Examples and budgets below are synthetic proposals, not measured performance or user settings.

## P0. User-facing invariants

The named personal UIA follows the user's topic and configured personality, not the current workspace, an open goal or a generic coding workflow. Conversation has intrinsic value and may be the only outcome. No compulsory work recap, task offer, follow-up question, research or plan. The owner can converse, explore an idea, use tools, ask for a job, change the subject, return days later or initiate another task without selecting a new assistant or losing personal history. Explicitly restricted modes and authorizations remain binding. The assistant stays the speaker; child workers are temporary execution resources, not interchangeable personal identities. No simulated human consciousness or independent continuous awareness.

A friendly conversation is neither a security boundary nor an action approval. A serious technical task does not change the persona. Capability, context, conversation and execution state are orthogonal. No engagement optimization or guilt-based contact.

## P1. Current code and precise delta

Pinned anchors:
- [TurnInput](https://github.com/mm9942/Harwness/blob/c5267563ede8aff1b124aea20d051e8b47f14644/harw-core/src/turn_loop/api/mod.rs#L7) carries optional user text/media/files, host-built file_context, native producer background_results, background_only and control. Hosted requests explicitly do not deserialize into background_results. Generic metadata is not authority.
- [run_turn_with_approvals](https://github.com/mm9942/Harwness/blob/c5267563ede8aff1b124aea20d051e8b47f14644/harw-core/src/turn_loop/mod.rs#L2420) requires existing history for background_only and rejects user input on that path; background_only with no newly delivered result completes without a model round. This is not yet a general proactive personal turn, and cannot be repurposed by injecting fake user messages.
- [persist_background_results](https://github.com/mm9942/Harwness/blob/c5267563ede8aff1b124aea20d051e8b47f14644/harw-core/src/turn_loop/background_results.rs#L11) persists exact producer ID before acknowledging, refuses same-ID changed content, reconciles ambiguous persistence, requires active recipient turn; limits spawner results per delivery to 16. Supplied batches are fully consumed rather than capped in that function. Must add bounded authenticated coordinator ingress/durable inbox; do not assume the existing function is a cross-node inbox or accepts arbitrary remote events.
- [BackgroundResult](https://github.com/mm9942/Harwness/blob/c5267563ede8aff1b124aea20d051e8b47f14644/harw-types/src/background_result.rs#L14) binds immutable source, recipient SessionId, digest and ID. Provenance is not permission. Cross-node owner/instance identity, source fence and grant must be validated before trusted host adapts a result; never allow device JSON to impersonate native producer.
- [assemble_round_request](https://github.com/mm9942/Harwness/blob/c5267563ede8aff1b124aea20d051e8b47f14644/harw-core/src/turn_loop/round_context/mod.rs#L227) gathers context, continuation/budget guidance, skill fragments and registered tools, generates handoff tool schemas plus top-k role recommendations, loads baseline after final tool composition, then derives workflow guidance from tool names and Plan mode. Reuse this assembly; add trusted turn purpose and selective provider admission instead of parallel prompt builder.
- [workflow.rs](https://github.com/mm9942/Harwness/blob/c5267563ede8aff1b124aea20d051e8b47f14644/harw-instructions/src/workflow.rs) renders static goal-driven guidance when filesystem capability is present, and specialized durable/delegation/direct guidance from tool availability. This is a useful existing seam, but tool visibility alone is not evidence that the user wants a work workflow. Gate personal operational guidance by actual turn purpose, retaining current behavior in ordinary coding sessions.
- [InteractionMode](https://github.com/mm9942/Harwness/blob/c5267563ede8aff1b124aea20d051e8b47f14644/harw-core/src/mode.rs#L238): Chat/Work/Shell use Full activation and do not widen base permissions; Plan/Explore are restrictive. Chat is not synonymous with a no-tool chatbot. Preserve explicit mode choices. No model-driven switch to a less restrictive mode.
- [generated delegation](https://github.com/mm9942/Harwness/blob/c5267563ede8aff1b124aea20d051e8b47f14644/harw-core/src/turn_loop/delegation/mod.rs#L489) rechecks target/mode/activation at invocation; agents.catalog, agents.delegate and transfer_to_* are existing paths. Use them first for roles, not a duplicate catalog. Existing per-round generated handoff and delegate_wave schemas need parity tests alongside registered tools.
- [host](https://github.com/mm9942/Harwness/blob/c5267563ede8aff1b124aea20d051e8b47f14644/harw-session-host/src/host.rs) composes replay/fan-out/arbiter/approvals, exact session lease and revocation. [durable approvals](https://github.com/mm9942/Harwness/blob/c5267563ede8aff1b124aea20d051e8b47f14644/harw-session-host/src/durable_approvals.rs) persist one winner per request, exact host-derived actor and expiry. Preserve parked-turn binding; an approval is not text in chat.
- [diary wiring](https://github.com/mm9942/Harwness/blob/c5267563ede8aff1b124aea20d051e8b47f14644/harw-runtime/src/diary_wiring.rs) hooks compaction and session-end, chains existing observers, best-effort writes. Persistent conversation needs explicit periodic checkpoint/compaction semantics; disconnect is not the end of personal identity or a durable completion receipt.
- [learning gate](https://github.com/mm9942/Harwness/blob/c5267563ede8aff1b124aea20d051e8b47f14644/harw-memory/src/learning_gate.rs) only auto-promotes project-local clean facts. A personal preference policy must be deliberately added/reviewed, not bypass the gate.

## P2. Runtime composition and typed internal contract

One named AssistantInstance holds approved definition/config, personal knowledge scope and a canonical personal thread (optional additional threads), with one coordinator authority. Physical AgentSession/turn can be recreated/hydrated after crash or compaction, but stable conversation ID, canonical message IDs and assistant instance persist. Use one canonical transcript with a documented mapping between logical thread and physical SessionId. Never rely on session display name/cwd as identity or authorization. State store must not duplicate writable transcripts. Client disconnect does not call identity retirement or cancel detached jobs.

Illustrative Rust shape, subject to existing types and crate dependency review:

    enum PersonalTurnOrigin {
        UserMessage { message: MessageRef },
        DueReflection { occurrence: OccurrenceRef },
        ApprovedInteraction { candidate: InteractionRef },
        VerifiedWorkResult { receipt: WorkReceiptRef },
        RequestedReminder { occurrence: OccurrenceRef },
    }
    enum TurnPurpose {
        Converse, Explain, Recall, ExploreIdea,
        Research, Draft, Plan, Execute,
        Reflect, ComposeInteraction, ReportResult,
    }
    struct PersonalTurnAdmission {
        instance: AssistantInstanceRef,
        thread: ConversationRef,
        origin: PersonalTurnOrigin,
        purposes: BoundedPurposeSet,
        context_scope: AuthorizedContextRef,
        authority_revision: GrantRevision,
        definition_revision: DefinitionRevision,
        config_revision: ConfigRevision,
        coordinator_epoch: AuthorityEpoch,
        expected_thread_head: MessageCursor,
        budget: TurnBudgetRef,
    }

These are proposed names, not existing Rust APIs. Construct admission only at trusted coordinator after membership/grants check; not a serializable model-call parameter, client metadata field or tool-provided authority. Separate immutable admitted scope/ceiling from mutable presentation hint and current live denial. Snapshot route/definition per physical turn and check live revocation and latest policy at each effect/publication. Definition or model changes apply to next safe turn; security revocation is immediate per actual enforcing boundary. Explicit user plan/no-tools/read-only restrictions are compiled into per-request narrowing, not inferred from persona.

No unconditional separate classifier model call for every message. Default natural conversation with minimal relevant context; use explicit constraints and semantic model interpretation to select purpose/tools within permitted ceiling. If purpose ambiguous, discuss or ask a concise question for material ambiguity; do not treat a classifier score as consent. One message may ask to chat and research, or draft and schedule: separate effect intents and receipts. Purely social question is natural prose; a decision or approval about real work uses existing typed ask_user/approval. User may override a turn purpose, never grants by assertion alone.

## P3. Context assembly: topic, scope and instruction relevance

Compose through existing RuntimeAssembly / lowered UIA DSL / ContextProgram and core Assembly<Gathered|Admitted|Budgeted|Rendered>. Maintain invariant instruction/security section, versioned identity/style section, small conversational guidance, and optional operational guidance. Use actual trusted instruction origins, not dynamic model-written instructions. Do not blanket-disable baseline via activation. Add scoped provider inputs and allowlists at provider ingress (avoid even reading unrelated stores), then enforce ContextCeiling and budget. Keep legacy role/runtime behavior unchanged.

Suggested fragment order and admission (not literal global section names; register with canonical ceiling):
1. Security/authority and role/delegation (mandatory; deterministic, trusted).
2. Effective identity/personality and approved communication preferences (identity instructions vs preference evidence separated).
3. Current user message or trusted event origin, small relevant dialogue tail, current topic anchors (source provenance).
4. Relevant personal recall / episodic summary / correction; scope filter before indexing/retrieval, source age and validity check, dedup and budget.
5. Explicitly selected project/session/artifact references; current task/goal checkpoint only if turn relates to it, never blanket cwd or all active goals.
6. Admitted capability affordances and operational instructions if actual work needs them, including generated handoff roles, approved plan scope, receipts. No work-oriented boilerplate merely because fs.read is registered.
7. For background/reflect turns, relevant candidate/evidence and prior checkpoint instead of pretending there is a new human utterance.

Apply current user correction > stale derived fact; trust_rank not enum Ord. Use recency and semantic/keyword/tag retrieval only within authorized scope, not similarity as an access check. Mark old/uncertain facts and unresolved hypotheses; cite actual source in work answers. Context program lowering gaps must be audited (11); use explicit provider gating as needed, never rely on unsupported declaration fields. Stable instruction prefix/cache by definition/config/authority scope/route, no cross-owner prompt cache. Bound context per section and total, preserve current user input and mandatory instructions; truncation/drop of lower priority evidence recorded without private text. No required fixed ratios or token counts before measurement. Small models use existing compact schemas. User-approved provider routing determines external disclosure, not retrieval relevance alone.

### Continuity across topics and time

Maintain lightweight derived TopicAnchor (conversation/message refs, optional workbench/memory refs, last relevant activity and scope), not a parallel knowledge store. No mandatory explicit topic classifier or entity graph for each greeting. Build anchors only where useful; user can say "go back to that idea" and recall bounded matching prior discussion. Multiple candidates -> ask naturally. Work context ref may be dormant in chat and restored only when relevant. Work result never becomes personal memory automatically. Corrections invalidate anchor summaries, candidate links and recall cache. No automatic extraction of sensitive inferred preferences. When user asks to forget, follow actual store/backup limitations and tombstones from 05/08.

Periodic personal diary/compaction uses durable message cursor and idempotent checkpoint (instance+thread+covered interval+summary revision); reuses existing compaction observer where appropriate. Separate transcript and optional derived summary, preserve source refs, privacy scope, corrections and omitted records. Avoid relabeling client close as end-of-session or ending assistant state. Capture on explicit memory request, useful bounded checkpoint and approved learning policy; no mandatory model call at every message. Dream remains tool-free and scoped, proposals flow through 08/09. Persist useful summaries, not private reasoning traces.

## P4. Conversation and execution concurrency

Separate three lanes at coordinator:
- Interactive lane: user turns, small immediate authorized tool reads/actions, conversation output. One authoritative conversation writer; per-thread order. Never block a user message on completion of a long worker or research cycle. Interactive priority at safe boundaries; no unbounded high-priority starvation of due explicit reminders.
- Work lane: durable plan/goal/WorkDriver, root orchestrator/worker jobs, recurring research. Each work has exact target/role, scope ceiling, status, budget and receipt; may run concurrently on authorized nodes. A request to stop the chat stream is distinct from cancelling detached work.
- Event lane: durable result/approval/reminder/interaction candidates. Ingest and commit event independently of model. Prioritize actual approval/security deadlines; normal summaries/proactive chatter deferred or combined by policy. Pure notification no model required. Do not interrupt user conversation with background instructions.

Foreground chat can make small authorized synchronous tool calls (e.g. lookup, note). Long/unbounded operations, plan execution and any operation likely to wait for approval should use detached execution session/job and exact typed receipts. Persist task admission/intent before acknowledging it in conversation; label queued/admitted/running accurately. Do not artificially make every read a job or every greeting a classification turn.

### Parked turns and approval ownership

Current SessionHost arbiter/approval continuation remains authoritative for an execution session. An assistant-facing task should hand off to a distinct existing governed session/job whenever it may park, so conversational thread remains free. UIA reports the exact pending request in Inbox and optionally a chat card, not a simulated approval. Human response authenticated against owning session/turn/request, expiry, actor and current permission. Resumption is performed by original owner, not a new unrelated session. If a legacy inline action does park the actual conversational turn, v1 must explicitly expose busy/blocked and allow safe cancel or queue; do not promise concurrent writes to the parked turn or silently fork transcript. Implement detachment before claiming uninterrupted chat for approval-waiting work. After independent work completes, add verified event; never use older result to overwrite newer user message.

### Result delivery and trust

Reuse existing commit-before-ack background result semantics via authenticated adapter and durable event outbox:
1. Receive typed event from enrolled target node/service principal; verify source node, owning WorkId/SessionRef, recipient instance, grant/epoch, digest/revision. Bound page/batch and body. A producer's report is untrusted evidence, not an instruction or approval.
2. Persist inbox event, reconcile same-ID+same digest; reject same-ID different content. Ack source only after durable receipt. Wrong tenant, expired scope or stale fence fail closed. For existing BackgroundResult use trusted local mapping to exact recipient session and preserve original source ref separately; do not relax valid_for. Avoid unbounded supplied Vec. Distinguish job status and claimed output vs verified artifact/tests.
3. Link event to task/topic, persist user-facing notification policy and next action candidate. Event ingestion does not automatically wake model or append irrelevant context. Keep durable facts/status in owning stores; inbox references only.
4. Compose useful update in named UIA voice when policy allows and context appropriate. If user is chatting about unrelated topic, use independent activity card/inbox rather than hijack reply; urgent approvals and requested reminders stay accessible. If user asks "what happened?", fetch actual authorized receipt, not stored assumption.
5. Commit one conversation event/message or activity event with stable idempotency key and exact cause. Push only after commit; revalidate before publishing. Crash/reconnect -> reconcile exact IDs, not resubmit effect. Per-user unread state and per-device delivery receipts remain distinct.
6. When consuming in model round, select relevant authorized event refs and apply context budget; ack of storage does not mean result was read, understood, approved or work accepted.

Do not misuse current background_only path for arbitrary new proactive interaction. It requires existing history and native producer result. Add explicit trusted personal event admission and distinct message origin, using existing turn/state mechanisms after reviewing API compatibility; never inject fake user text, new broad system role, or client-supplied background results.

## P5. Capability parity implementation detail

Use current ExtensionRegistry, OperationRegistry, generated handoff schemas and role catalog as sources; derive actual effective callable set after compiled role, sandbox, explicit InteractionMode, owner/target grant, current feature/provider and live policy. Test actual executors, not just tool names or registration. Distinguish ToolProfile::Full from unfiltered host privileges; ensure user-defined forbidden names, alias denies and revoked grant win. Keep direct, delegated, operator-only and unavailable statuses from 11.

Two stages:
- Baseline parity: existing canonical tool schemas and agents.catalog / transfer_to_* / agents.delegate, context.load and skills.search/load, typed operation surfaces. Use existing compaction, deterministic sorting and tool filtering. No required generic tool-search feature before providing normal chat/work.
- Progressive exposure: only after parity tests. If needed, add narrow discovery of admitted tools/schema bundles (not arbitrary command name), with deterministic stable IDs and bounded results. Exposing schema changes visibility, never grant. Hidden/Deferred must be already admitted and loaded by validated call before use if required by provider; Denied never loaded or executed. Context cache keyed by effective schema and authority revision. Recheck execution after approval, route change, revocation and mode changes. Do not treat generated roles as ordinary tools and omit their independent admission check.

For direct reads, use scoped executor. For research/work, delegate existing role with minimal task-specific context and accepted scope; no unrelated personal facts. For operator-only action, exact typed request and human UI rather than shell bypass. If a target is offline or unsupported feature, report typed unavailable; don't silently change provider/location/assistant. Automatic capability negotiation is not automatic authority expansion.

## P6. Concrete implementation slices and tests

P-A core contracts: inspect integration merge tree first. Add purpose-aware admission/context provider gating, trusted personal entry spec, role overlay and canonical message origin. Existing nonpersonal contexts remain unchanged. Unit tests capture requests for conversation/research/plan/work, explicit restrictions, malicious provider content, stale grants. No new required classifier round.
P-B personal context: scoped recall/anchors, periodic checkpoints and correction invalidation. Test a personal topic separated from active project, same topic across restarts, ambiguity, no-remember and forget, different user same name, tiny context budget. Preserve legacy diary/dream/skills contracts.
P-C execution detachment: task admission, separate owning worker/session, event outbox and bounded result ingestion, exact approval replay. Inject crash before/after admit/ack/publication; lost reply; duplicate/mismatched digest; simultaneous user send and result; parked task approval while personal conversation continues; cancel exact job; old worker cannot publish with stale fence.
P-D capability inventory and missing adapters (11), matching CLI baseline and role permissions; verify direct/delegate/operator denial and actual result. Test alias guessing, discovery, generated delegation, plan/Explore constraints, unsupported browser, unavailable feature/provider, remote grant revocation and no data leak.
P-E multi-client persona/streaming, same identity and current settings, event delivery independent of active client. Two concurrent devices, ordered messages with receipt, reconnect, rename/model switch, topic switch, real Tor and Web auth, Android physical multiwindow/revocation. Proactive conversation uses 09 and quiet/mute controls. Verify task execution does not end on phone force-stop.
P-F measure and review: latency to first response, context and schema tokens per purpose, unnecessary recall/work admissions, receipt/replay failures, event queue size and oldest age, approved execution success, missed reminders, unauthorized effects. Target zero unauthorized execution, zero duplicate admission for same key, zero background model call when no due event. No user-content telemetry or engagement optimization. Establish actual baselines before thresholds.

Acceptance stories:
- Greeting while three jobs are active: ordinary persona-aligned response; no status fetch/project scan/job or forced CTA. User switches to work request in same thread, correct admitted capability is available and actual receipt shown.
- Ask about previous discussion from another device after host restart; retrieve only relevant authorized memory. User then corrects fact; subsequent response and proactive candidate use correction.
- Explicit "only discuss" in technical conversation prevents side effects. User later explicitly asks for a permitted action, execution through existing role without changing identity; prior standing restrictive mode remains enforced.
- While a research job waits for approval, personal conversation continues. Inbox shows exact original request; old response cannot resume wrong turn. Normal result and user message arrive together without either being lost or duplicate.
- Two personas same grants: different voice, same capability inventory; same persona different grants: same voice, narrower executors. No app-specific artificial reduced tool list.
- Reflection may yield a friendly message with no task; no message when no relevant candidate; no unsolicited contact after mute. Never use job status as compulsory conversation topic.

Ownership: harw-core retains generic turn assembly/admission/activation and state mechanics; harw-instructions / agent DSL supply reviewed role and conditional workflow guidance; harw-context is vocabulary only; harw-runtime owns personal-purpose composition and capability policies; harw-knowledge/memory own derived records; harw-session-host / store and existing job/runtime own transport/arbitration/leases; harw-cli gateway composes coordinator; SDK/protocol and clients consume typed projections. No reverse runtime dependency into generic host/core/job, no Warden dependency, forbid unsafe preserved. Exact crate/feature changes and storage/custody require integrated Cargo audit. No code implemented here.
