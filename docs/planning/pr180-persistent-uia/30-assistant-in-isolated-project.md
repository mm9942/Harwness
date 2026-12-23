# Personal assistants in isolated projects (PM-C, PR 180) - final plan

Basis: source at HEAD e68ace7f plus uncommitted edits of other teams, read only. Nothing was built, run or tested. Line numbers move while others edit; the names count.

This plan completes plan 24 (`24-project-memory.md`, K0 to K12) for hosted personal assistants. "Isolated project" means a project with its own memory. "Assistant" means a hosted personal assistant (an instance under `personal-uia/instances/<id>`).

## Result for the user

- You open an isolated project inside a personal assistant and talk to it there. Name, style, model, budget and rights of the assistant stay the same.
- What it learns there goes only into the memory of this project for this assistant.
- All side settings are off at first: read general knowledge, include entries of unknown origin, read other projects, release this memory to other projects.
- If you turn a switch on, only the project conversation reads more. Rights never get wider.
- When a release ends, facts learned with its help disappear, and the model no longer sees that part of the chat. You can still read it.
- If you delete the project memory and keep the chat, the chat stays readable. The model starts fresh.
- Functions that are not safe there yet are refused with a clear text. They never use the normal memory instead.
- The general conversation, named conversations and all existing data stay byte-identical.

## What exists and is reused

| Need | Existing part |
| --- | --- |
| A second conversation of one assistant | Named threads: `thread_id` in submit v2, history v2 and live; `harw-session-host/src/uia_catalog/threads.rs`; `Provider::thread` (`harw-cli/src/session_serve_remote/personal_uia/live.rs:1199`); `Submission::for_thread` (`submission.rs:96`) |
| Own folder for the transcript | `session_part`, `bind_session` (`harw-session-store`), folder `.isolated/<PartId>/` |
| Policy, part and rights | `resolve_project_memory`, `UiaPrincipal::Hosted`, `ProjectMemoryContext::{reads, recheck, allows_origin}` |
| Memory | `ProjectPartStore` (`harw-memory/src/project_part.rs`), `prepare_project_home`, `bind_new_session`, `open_session_fact_stores(..).project` (`harw-runtime`) |
| Stop a running turn | `AssistantSubmitHorizon::restrict` (`harw-session-host/src/host/persistent_uia/writer/submit_horizon.rs:32`). The writer runs it before each model call and before the reply is stored. |
| Tools of one turn | `PersonalToolAuthority`, `tools_next_turn` (`harw-runtime/src/assembly/personal_uia.rs:578`), at most two calls for each reply |
| Requests of the owner | `AssistantReview` table and `review_path!` |

There is no second store, no second catalog and no new writer key.

## One identity, one place

- **Principal.** `UiaPrincipal::Hosted` holds a tagged, length-prefixed digest of the complete `AssistantInstanceKey` (issuer, issuer key fingerprint, tenant, user, instance). A fixed test vector protects it. It never changes, because parts are found by it.
- **Part.** `<instance>/project-parts/<PartId>/`.
- **Conversation.** Thread ID `project-<PartId>`: 72 bytes, the limit is 96. A named thread is always `thread-<32 hex>`, so the two forms cannot collide.
- **Transcript.** `<instance>/transcripts/.isolated/<PartId>/`. The route is written before the first record.
- **Owner only.** The scope is the tenant of the shared profile and the membership of the host owner. An instance ID alone is not a full key: it is searched only in this scope, and an ambiguous or foreign one is "not found". Only projects inside the shared folders are listed.
- **One door.** Submit, history and live view select the conversation in `Provider::thread`. Nothing else opens it.

| Kind | Route of the session | Memory |
| --- | --- | --- |
| Canonical | none | assistant memory, unchanged |
| Named thread | none | assistant memory, unchanged |
| Project | exactly the expected part | project context only |

Any other combination is an error and never another conversation.

There are two accesses:

- **Read** (history, live view) works for a project in state `Isolated` and for a deleted part with a kept chat. Locked, deleting, unavailable, unknown and unverifiable are refused.
- **Turn** works only in state `Isolated`.

The context is resolved new for each turn. It is checked again after waiting in the queue, before each model call, before each tool call, before each write and before the reply is stored.

Difference from K6: no separate catalog file is needed, because the registry and the route already name project, part and session.

## Memory rules

| Content | When it can enter a project conversation |
| --- | --- |
| Persona, model route, rights, budget, policy | always |
| Facts of this project | always |
| General facts | only with "read general knowledge" |
| Entries of unknown origin | only with the extra choice under that switch |
| Lessons and notes of the assistant | only with "read general knowledge" and the extra choice, because their origin is not recorded |
| Facts of ordinary projects | only with "read other projects", selected, and only through the existing project mounts |
| Facts of released parts of the same assistant | only with "read other projects", selected, at the current release epoch |
| Unreleased parts, parts of another assistant | never |
| Look back, working context | never. They read whole transcripts and could bring back withheld content. |

- **Ceiling.** Memory grants, pinned profile, inference rights and expiry stay in force. The switch filters; it never adds a right.
- **Automatic recall.** General facts are searched only if the assistant has its canonical memory profile with automatic recall (`recalling`, `harw-cli/src/personal_uia_memory/spaces/recall.rs:292`). Without it the switch delivers nothing. The project section of the prompt and the settings text say so.
- **Filter first.** The origin filter runs before ranking and before counting. A hidden entry does not change the visible number.
- **Origin.** A source in an ordinary project counts as that project. A profile fact counts by its label, without one as unknown. An own record without derivation counts as general. A derived record takes the strictest origin of its sources. What cannot be proved is unknown.
- **Limits.** At most 8 foreign hits and 1,024 tokens for each turn, as for local isolated projects (`harw-runtime/src/project_memory.rs:65`). If a limit is reached, the section says so.
- **Learning.** Three tools: remember, search, forget. No argument names a project, path or area. If the owner policy captures no memory, remember is refused. If a write fails, the assistant says "not saved".
- `SessionFactStores::shared` and `.global` are never used for a hosted assistant: `shared` reads profile facts directly and would pass by the grants.

Project facts are private plain files, as K10 allows. They are not sealed.

## Released sources and the end of a release

- Only the project conversation reads a released part. The general conversation and named threads do not.
- It reads base facts only, with `FactStore::open_existing`, by list and search. It writes no counters into the source. Conditional areas of the source are never read, so a release is not passed on.
- Order for each source: `record_reader` in the source part, then the ledger, then delivery to the model.
- **Ledger** `conversation.v1` in the part: source project, part, epoch, first item and, when closed, last item. It is written durably before delivery. Item positions are stable, because the transcript only grows.
- What the assistant learns while an interval is open goes into a conditional area for exactly this set of sources and epochs.
- At the start of a turn, intervals with a source that is no longer readable are closed. Their items are withheld from the model. The owner still sees them.
- A summary covers items by digest (`PersonalCheckpoint::view`). If a withheld item lies in the covered part, the digest no longer matches and the summary is not used. The stored summary is then deleted, because it can contain the withheld content.
- An interrupted turn can only leave an interval that is too large. A missing ledger with a non-empty transcript withholds all older items. A damaged ledger allows no turn.
- Turning off a switch stops new reads. General knowledge already in the chat stays there, and the settings text says so.

## Refused functions

Fixed text: "This is not available in a project with its own memory yet. Use the general conversation."

Refused: reminders and wishes, notebook, topics, look back, research, web and other general tools, attachments, setup, defence answers, contact settings, preference capture, persona learning, teams and background work. Also `/recall`, `/recall+persona`, `/recall-spaces` and `/recall-spaces+persona`, because they open the assistant memory directly. `/persona` works.

This satisfies K11.12: a refused function does not fall back.

## Protocol

- The names `assistant.project.v1` and `assistant.project.bind` stay (`harw-protocol/src/channel.rs`, `methods.rs`; fixed in `harw-protocol/tests/session_wire_compat.rs`). The shape changes, because no client or host uses it yet.
- Actions: `List`, `Open`, `StartEmpty`. `List` needs the right to read, the other two the right to send.
- Difference from K7: the channel is not bound to one project. Submit, history and live view already carry `thread_id`, so one channel serves all conversations and a wrong bind cannot happen.
- Settings use the existing `project.*` methods with `instance_id`: create, view, sources, update, delete.
- **Relink has no `instance_id`** (`ProjectMemoryRelinkParams`, `harw-protocol/src/project_memory.rs:460`). It acts on the whole project and covers the parts of all assistants.
- Old clients see no new function. Old hosts do not offer it.

## Move, delete, backup and handover

- **Move.** A hosted project session stores no folder. It is left out of the metadata rewrite, because `meta::relink_sessions` would derive metadata for it. The two refusals for hosted parts are removed. Starting a relink locks the project, so a running turn stops at its next check.
- **Delete.** The part is created first if it was never used; otherwise the operation cannot finish (`finish_delete`, `harw-home/src/project_registry/operations.rs`). A restart continues an interrupted delete: the host derives the principal of each existing instance, because the digest cannot be reversed. The summary lies in the part and goes with it. Chats are deleted only if you choose that.
- **Backup.** It leaves out project memories and their chats and names their number. Without such projects it is byte-identical.
- **Restore.** It never touches `project-parts` and keeps the project chats, in one step that can be repeated after a crash.
- **Handover.** It takes the locks of project conversations too and includes them in the checkpoint. Without such projects the checkpoint is byte-identical. On the new computer the project stays locked until you connect its folder.
- **Retirement.** The export list names kept project memories.

## Leaks outside the conversation

These functions can look into an isolated project today. "Cannot be verified" counts as isolated.

| Place | Today | After |
| --- | --- | --- |
| `personal_uia_workbench/watches.rs:331` (`Sight::owns`) | checks tenant and canonical session only | source is gone, no name shown |
| `personal_uia_workbench/diagnosis/requester/alerts.rs:197` (`hosted`), `requester.rs` | tenant and canonical session only | not found, no alert |
| `personal_uia_cycle.rs:813` (`resolve_workspace`) | checks trust only | refused before the sandbox; stored permissions fail at the next use |
| `personal_uia_team.rs:507` (`plan_location`), `personal_uia_team/groups.rs:1279` (`project_root`) | trust and key only | refused. `personal_uia_team/peer.rs` calls `plan_location` first, so it needs no own change. |
| `personal_uia_workbench/planning/selection.rs:94` (`Roots::open`) | trust only | refused |
| `personal_uia_memory/spaces/mounts.rs:74,94` | lists each trusted project | never listed, never read |

`personal_uia_capabilities.rs:821` and `personal_uia_tasks/job.rs:75` already refuse with `runtime_entry::refuse_isolated`. The same function is used here.

## Special cases

| Case | Behaviour |
| --- | --- |
| Registry damaged or lost while only assistants have parts | No project conversation and a clear error. The general conversation works. `ProjectScope::records` (`profile_index.rs:1062`) must load with all hosted part folders; today a lost registry looks like "no projects". |
| Folder moved or replaced | "Locked". No turn and no history until you decide. |
| Switch, release, delete or move during a turn | The next check stops the turn. |
| Two assistants, one project | Two separate memories. |
| Two devices | The existing queue orders the messages. |
| Unknown, foreign or not opened `project-...` ID | "Not found", never another conversation |
| Memory cannot be written | The assistant says "not saved". |
| More than 16 sources or 64 projects | Visible error, nothing is cut silently |
| Chat deleted with the memory | The conversation starts empty |
| Assistant retired | Takes no message |
| Same instance name in another tenant or for another user | "Not found" |

Folder trust is not part of the lock state. A project conversation never opens the folder.

## Packages

| Package | Content | Waits for |
| --- | --- | --- |
| PC-A | Background functions, mounts, backup, handover | nothing; only `mounts.rs` waits for memory-remember-host |
| PC-B | Identity, protocol, management | isolated-project-jobs and local-project-tui (`profile_index.rs`); agree the export lines in `harw-protocol/src/uia.rs` with memory-remember-host and intent-proposals-host |
| PC-C | Conversation, own memory, switches, end of a release | PC-B, memory-remember-host (`spaces*`), intent-proposals-host (turn files) |
| PC-D | Terminal, web, phone | PC-B, PC-C, threads-clients, session-control-clients, local-project-tui |

PC-A and PC-B share no file. PC-C takes over `personal_uia_project.rs`, its tests and `providers/project.rs` from PC-B after PC-B is in.

K numbers: PC-A K1, K3, K5, K6, K9, K10, K11. PC-B K2, K3, K6, K7, K9, K10. PC-C K0, K3, K4, K5, K6, K10, K11. PC-D K0, K7, K8, K11, K12.

**Release condition.** Phone and terminal already request `PROJECT_MEMORY_V1` (`mobile/rust/src/core.rs:3895`, `harw-tui/src/hosted/mod.rs:49`). Isolation can be released when PC-A, PC-B and PC-C are in. If a release happens before that, take these two request lines out for that release. PC-D is needed to talk from the devices.

## Acceptance

1. An assistant without isolated projects has byte-identical prompts, files, backup and checkpoint.
2. A canary text from an isolated project appears in no other conversation, memory, summary, alert, watch, title, log or backup.
3. The general conversation and two project conversations run in parallel without mixing.
4. All switch combinations are proved by file access and by output.
5. A release that ends during a turn stops the turn. The next turn does not see the withheld part.
6. Conditional facts disappear with the release and return only at the same epoch.
7. A crash after each step of open, delete, move, restore and release leaves the project usable or locked, never open to the normal memory.
8. Terminal, web and phone show the same state and the same texts.

Release tests run once, centrally, after all packages. The coding agents write tests and do not run builds.

## Coders must check

- Fields and order of each per-kind table of `AssistantReview`; the compiler finds the exhaustive matches, not the lists.
- That a restored tree keeps the route files next to the transcripts exactly as `session_part` expects them.
- What the submit receipts of a chat answer after that chat was deleted with its memory. A repeated message ID must not show old text.
- That the restriction callback only reads files. It runs under the writer gates and must not block, call the host or take an authority lock.

## Not in this plan

- The phone's own local host (`mobile/rust/src/home.rs`) has its own path.
- In the web you can list projects and talk. Creating and changing settings stays in the terminal and on the phone.
- Side finding for the intents team: `intents-v1.sealed` (`harw-cli/src/personal_uia_intents/storage.rs:34`) is missing in the backup and retirement tables.
