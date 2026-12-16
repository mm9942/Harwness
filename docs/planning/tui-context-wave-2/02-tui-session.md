# TUI ownership, session convergence and control plane

## U02 — internal ownership
Keep terminal RAII and layout in harw-tui. Split ChatApp into cohesive private owners with explicit methods and a small effect runner. Avoid new crates and trait-per-struct. Preserve public import paths while migrating. Start with ConversationUi (history, final reply, live stream), InteractionUi (editor, keymaps, mention completion, local command intent), TurnUi (queue/cancel/active identity), ApprovalUi (display and response routing), MonitoringUi (agents, jobs, recency, mission), SessionUi (picker, export, settings), ViewportRenderer (render and scroll). Each owns its invariant; no shared mutable catch-all and no duplicate runtime authority. Inventory state reads/writes before moving a field. Extract deterministic reducers for UI effects; terminal, timers, I/O remain adapters. Preserve busy/idle key priority, approval arming, localized labels, terminal restoration, frame coalescing, scroll anchors and child updates.

## U03 — shared session control
Current ChatGateway exposes mutable AgentSession/store/model. The interactive driver starts run_turn; hosted CoreTurnDriver drives run_turn_durable. Do not simply replace the call: map pending controller changes, child resume, parked approval, cancel/interrupt, rate-limit retry, turn completion, title jobs and persist boundaries first. Add a typed client facade over existing SessionPort and local host. Run it in-process without a socket for local sessions. Keep direct path behind explicit migration compatibility until local/hosted transcript and interaction parity passes. Stage:
1. Define command/event mapping and error categories using protocol types; preserve original IDs and sequence cursors.
2. Extract pure event reducer from live TUI and hydrate history using the same semantic inputs. Dedup replay/live by session and sequence, recover gaps, preserve tool pairs.
3. Route read-only session queries/settings through shared ports; keep UI-only actions local.
4. Migrate submit/cancel/approval/child continuation with durable handoff and explicit ownership; preserve local-specific sudo/host permit dialog services via trusted local adapters, never remote privilege escalation.
5. Migrate resume/fork/export/title and shutdown with hosted ownership, detach vs cancel semantics, and migration rollback.
6. Retire direct mutable gateway only after parity tests pass on Linux/macOS, terminal and hosted/Android.

## U04 — shared read models and operations
Reuse harw-protocol SessionEvent/TurnEvent, harw-core AgentEvent, harw-activity reducer, harw-plan, harw-step-list and job model. Define versioned read-only projections for conversation, agent graph, job lifecycle, goal/plan/kanban, context usage, workspace and approval requests. Preserve unique IDs, scope, revision, timestamps and cursor semantics; clients render their own widgets. OperationRegistry and CommandAdapter remain application boundary; TUI completion/local intercepts derive metadata rather than generating independent business rules. Keep approval kinds, actor identity, expiry, arming, and response semantics distinct; never merge tool approval with DoD verdict authority. No model invocation for deterministic UI/control operations.

## U05 — Cloud Files, Onion Terminal, DoD
Use PR #177's existing DoD and terminal programme, not an overlapping service. Cloud Files use existing individually revocable exports/authorized SessionPort calls. Terminal/PTY only after admission, revocation, per-session identity, byte/resize bounds and transport tests pass. Operator shell and agent remote commands remain separate authorized mechanisms; no shell privilege from an LLM or UI flag. TUI/Android use existing snapshot/questions and notification paths only with membership checks and audit. Security dashboard projects sensor health, findings, decisions, question states and evidence without granting Warden actions. Preserve independent human authorization, Warden TCB, local sandbox and Onion-only constraints.

## U01 — Context inspector
Extend existing context usage events and operation surface instead of embedding prompt logic in UI. Show estimated input by category, actual provider usage/cache when known, active tool/skill IDs, inclusion/omission counts and reason codes, compaction state, ceiling utilization and revision. Default to metadata only, redact sensitive labels where needed. Separate last round from session cumulative totals, missing from zero. Do not dump raw prompts or secret material. Shared view contract for Android/web later.

