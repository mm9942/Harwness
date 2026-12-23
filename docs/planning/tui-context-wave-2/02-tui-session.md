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

### Desktop migration entry

`harw attach --in-process [SESSION]` selects the local desktop host in the
current profile and working directory. It opens no listener and uses no
host alias. A configured model provider is required. The fullscreen UI
opens the same session chooser as hosted attach. Use `/new` to create a
session. The line client follows its existing zero, one or multiple session
selection rules. A supplied session ID or unambiguous prefix must resolve
within this workspace.

The [source](../../../harw-cli/src/attach_cmd/hosted/in_process.rs) keeps
one writer lock through runtime shutdown. Host records, approvals,
transcripts and pending operation receipts live below the active profile
in `local-tui-v1/<workspace digest>/`. The process checks the effective UID,
profile, workspace and directory identities. A change fences subsequent
actions and model dispatch. Local operator rights apply. Gateway control,
shell, file export services and remote enrollments are unavailable through
this connection. Use the existing specialized clients for those actions.

Use `/detach` to leave the view. Closing the local process drains this
host. On restart select the same workspace and session, inspect history
and use `/continue` for interrupted work. An uncertain mutation leaves a
pending record. Inspect `/receipts` in fullscreen mode and acknowledge
only the reviewed ID using `/review ID`. The client never resends input
or an approval when it reconnects.

The existing `harw chat` path remains available, retaining its original
stores and local-only operations. This opt-in entry performs no import or
rewrite of direct-chat or daemon sessions. The
[source fixtures](../../../harw-cli/src/attach_cmd/hosted/in_process/tests.rs)
cover a line-to-fullscreen reopen, receipt recovery, terminal selection
and directory replacement. Cross-platform terminal and parity acceptance
remain pending.

## U04 — shared read models and operations
Reuse harw-protocol SessionEvent/TurnEvent, harw-core AgentEvent, harw-activity reducer, harw-plan, harw-step-list and job model. Define versioned read-only projections for conversation, agent graph, job lifecycle, goal/plan/kanban, context usage, workspace and approval requests. Preserve unique IDs, scope, revision, timestamps and cursor semantics; clients render their own widgets. OperationRegistry and CommandAdapter remain application boundary; TUI completion/local intercepts derive metadata rather than generating independent business rules. Keep approval kinds, actor identity, expiry, arming, and response semantics distinct; never merge tool approval with DoD verdict authority. No model invocation for deterministic UI/control operations.

## U05 — Cloud Files, Onion Terminal, DoD
Use PR #177's existing DoD and terminal programme, not an overlapping service. Cloud Files use existing individually revocable exports/authorized SessionPort calls. Terminal/PTY only after admission, revocation, per-session identity, byte/resize bounds and transport tests pass. Operator shell and agent remote commands remain separate authorized mechanisms; no shell privilege from an LLM or UI flag. TUI/Android use existing snapshot/questions and notification paths only with membership checks and audit. Security dashboard projects sensor health, findings, decisions, question states and evidence without granting Warden actions. Preserve independent human authorization, Warden TCB, local sandbox and Onion-only constraints.

## U01 — Context inspector
Extend existing context usage events and operation surface instead of embedding prompt logic in UI. Show estimated input by category, actual provider usage/cache when known, active tool/skill IDs, inclusion/omission counts and reason codes, compaction state, ceiling utilization and revision. Default to metadata only, redact sensitive labels where needed. Separate last round from session cumulative totals, missing from zero. Do not dump raw prompts or secret material. Shared view contract for Android/web later.

