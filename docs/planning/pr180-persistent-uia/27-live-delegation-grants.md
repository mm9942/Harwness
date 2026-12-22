# Temporary delegation rights (PR 180) - final plan

Basis: source at HEAD 178d986b plus uncommitted edits. Nothing was built or run. AS-C to AS-E are still being written, so check names before coding.

## Result for the user

An orchestrator is running and its worker needs a right the orchestrator may not hand out. It asks, the assistant (UIA) requests a short-time right, the user says yes, and the same run continues. Nothing restarts and no definition changes. The orchestrator can pass the right on but never use it.

## Two layers, one calculation

1. **Permanent:** `[delegation]` of the definition (`pass_on_tools`, `targets`).
2. **Temporary:** entries in an in-memory `GrantBook` owned by `ManagedAgentSpawner`.

`may hand out to this worker = permanent list + valid grants for this worker`

The union is added where the target list, admission and child rights read the delegable set today, never in a second calculation. The worker's own definition still limits it.

## Who approves

- Full mode is `ApprovalMode::FullAccess` (`full`). Children follow the root's mode live. Hosted sessions (phone, web) are forced to `auto`, so they always ask.
- `agent.grant` joins `ALWAYS_ASK_TOOLS`: `ask` and `auto` always ask, even with an allow rule. In full mode it runs without a question, but a deny rule blocks it. Outside full mode a deny rule leads to the question, as for every tool.
- **Check before the question:** `check_approval` lets the spawner validate the request. An invalid request, or a session where nobody can answer, is refused with a reason and no question.
- **Check at activation:** the book activates only if the root mode is full at that moment or the user approved this exact call. All limits are checked again.
- **No answer:** after the existing 5 minutes nothing is granted. The run continues and is told.

## Who may give, and what

- Only the root UIA gives, to a running orchestrator below it. For a deeper one, those on the path hold the right "in transit": shown, but not usable for their own workers.
- **Tools:** what the UIA may itself use (served by its registry and enabled), or may already pass to an agent it can start itself. Everything else is refused, in full mode too.
- **Worker targets** inside the role matrix. Workers only, no orchestrators.
- **Sandbox permissions** a tool needs, only if the UIA's sandbox holds them. Worker ceiling = the orchestrator's sandbox plus exactly the approved permissions. Workspace and network hosts stay those of the orchestrator, unless the question lists more hosts.
- **Never:** the grant tools, detached work (`job.start`, `job.resume`, `work_driver.enqueue`), commit and definition-writing tools, gateway changes, `host.sudo_exec`, budget, depth, model, and tools without a known permission (for example MCP tools).

## Duration

- Default: one worker start within 15 minutes. Options: number of starts, minutes, or "until this run ends". The earliest end wins, and it never outlives the run.
- A failed start gives the use back. The worker's time budget is cut to the time left.
- A worker started with a grant gets no `job.start` or `job.resume`: jobs are separate processes that survive the worker and even harw. Normal `shell.exec` still works.

## Taking it back

`agent.revoke_grant` or `/agent revoke`, no extra approval because it only narrows. New starts stop at once. Workers started with the grant, and their children, are cancelled. The orchestrator and its other workers continue.

## Asking instead of failing

1. The runtime creates a request id when a start is refused, by the target list or at admission, and when a worker starts without a tool its definition admits. Unknown agent names get the same answer, so nothing hidden is revealed.
2. The orchestrator sends `parent.message {kind: "right_request", request_id, text}` and continues other work.
3. The UIA calls `agent.grant {request_id, uses?, minutes?, until_run_ends?, reason}`. It may narrow the request. `agent.revoke_grant {id}` with a request id says no. Without a request it names `run`, `tools`, `targets`, `workers`.
4. **If nothing else is left to do,** the run waits without model calls: up to 10 minutes for the UIA, plus the time an open question takes. It continues on the answer. If its time budget ends during this wait only, it finishes normally, not as cancelled.

Rights come from the runtime record, never from the model's text.

## How both sides see it

A short block, rebuilt from the book each round, shows the orchestrator its temporary rights and the time left, and shows the UIA open requests and active grants. This works in the TUI and hosted, and compaction cannot lose it. Target lists and tool schemas are already rebuilt each round.

## Special cases

| Case | Rule |
|---|---|
| Continuation | New run, no grants. A continued worker is checked against current rights. |
| Restart | The book is empty; permanent rights stay. |
| Remote worker | Allowed; it gets the same calculated rights. |
| Remote orchestrator | Clear refusal for now. |
| Plan mode | `agent.grant` is not offered; only read-only targets start; time keeps running. |
| Wave | Its narrower sandbox is not widened; the refusal points to `agents.delegate`. |
| Leaving full mode | Active grants stay until their end, visible and revocable. |

## The question

The runtime writes it: receiver and path, tools, permissions, hosts, workers, duration, and the reason (shortened, marked as the agent's words):

> research-orchestrator may start `executor` with `shell.exec`: one start, 15 minutes at most. Reason given by the agent: "reproduce the build error".

(The coding orchestrator already passes `shell.exec` on permanently: decision E1.)

It uses `dod_taint::pending_ask_reason`.

| Place | State | Needed |
|---|---|---|
| TUI | shows the reason, labelled "Security rule" | own label, long text readable |
| Phone, hosted | reason is part of `summary`, stored with the approval | check on the phone |
| SDK remote | `describe` keeps `summary` as the reason | nothing |
| Web | shows and answers requests of its own store | hosted sessions, through the session host |
| Telegram | starts no agents | nothing |

**Checked in TG-E:** A right request of a child wakes an idle hosted UIA for one background turn; a busy one gets the message in its next round. **Open:** the security page of the web client does not yet show or answer requests of hosted sessions. They lie in another store and are bound to another approver, and only the session host can resume the waiting turn. The answer has to go through that host.

## Audit

`harw::audit`: requested, approved (user or full mode), rejected, timed out, used, revoked, ended. Shown in `/agent grants` and the agent view.

## Reported problems

| # | Verdict |
|---|---|
| 1 Run ends before the answer | Real. Bounded wait. |
| 2 No call id in operations | Real. `agent.grant` is its own `ToolExecutor`, which receives the call. `OpContext` stays unchanged. |
| 3 "Held" checks nothing | Real. The proposed fix (served tools only) is too narrow: the rule says "use **or pass on**". Both are now checked. |
| 4 UIA widens itself | Real. Exception and owner question removed. |
| 5 No refusal before the question | Real. Check added. Rejected: making a deny rule block outside full mode, because every approval should follow the same path. |
| 6 Jobs survive | Real. Detached work is refused. Stopping jobs later would fail after a harw restart. |
| 7 Sandbox too wide | Real. Fixed as above. |
| 8 Missing file | Real for `delegation_rights.rs`. `session.rs` needs no change; its helper is reused. |
| 9 No request id in many cases | Real. All three cases covered. |
| 10 No `agent.status` when hosted | Real. The round block replaces it. |

**Also simplified:** no `/agent grant` command (you ask the assistant), no new approval storage (hosted requests already store their text), five packages instead of six.

## Packages

Start after AS-B to AS-E are merged. Order: TG-A, TG-B, TG-C, TG-D, TG-E. Paths do not overlap. TG-E also needs `shared-pending-approvals`.

## Done when

1. In `auto`, a running orchestrator is refused a worker, asks, the user approves, and the same run starts the worker, even if it had nothing else to do.
2. Without an answer nothing is granted and the run ends normally.
3. In full mode the same flow needs no question.
4. After the end or a revoke the next start is refused.
5. The orchestrator can never call the granted tool.
6. No definition or stored session holds a grant.
