# 24 — Project memory: isolated parts, read settings and release

Status: PROPOSED; nothing here is implemented. Extends 13, 15, 16 and 18. Inspected PR180 `178d986ba5585033cbbc75a8e512faab5219cb3d` by reading source, without building or running it.

## K0 — Product contract

By default a project has no memory of its own. What a UIA learns there goes into its normal memory, as today. "Normal memory" means today's stores together: `<project>/.harw/memories`, profile facts, the UIA's HOT/WARM/COLD tier, profile knowledge and the personal memory spaces.

Only while creating a new project can the owner choose **own isolated memory**. Harwness never isolates automatically, infers it or converts an existing project.

- An isolated part belongs to exactly one (UIA, project) pair. New knowledge goes only there.
- It has two read settings, both off at first and changeable later: **may read general memory** and **may read knowledge of other projects**. They never affect writing.
- It has a separate switch, off at first: **other projects may read this isolated project** (the release). Without it no other project can select or read the part. It permits reading only, never across UIAs.
- Persona (name, style) stays available. Personal facts about the user are general memory.

**New project** means that Harwness knows nothing about the folder or its repository. Creation of an isolated project is refused, and the existing project named, if one of these exists in any profile:

- a registry entry, a project-local Harwness directory or a session for the folder;
- the same for the main checkout or any worktree of the same Git common directory;
- the same for any folder below it;
- a known project above it, of which the folder would only be a subfolder.

The search below the folder follows no symlinks, stays on one file system and visits at most 50,000 entries. If the limit is reached, isolation is refused for that folder. A fresh clone qualifies; a new worktree of a repository already used with Harwness does not.

Out of scope for this PR: copying single entries out of an isolated project, archive, export and replication between nodes.

## K1 — Current evidence

| Source | Today | Consequence |
| --- | --- | --- |
| `harw-home/src/project.rs:340`, `:261-298` | `project_key` is a path hash; worktrees share an anchor derived from the Git common directory | The key changes on move; a new worktree must be checked against its repository |
| `harw-home/src/project.rs:407-437` | `ProjectHome` holds memories, plans, goals and state in the repository folder, shared by every UIA working there | Cannot hold a (UIA, project) part, but is one common injection type |
| `harw-runtime/src/assembly.rs:2309`, `:2361-2396`, `:3354`, `:738-761` | Assembly opens project facts, profile facts, one knowledge store, plans, goals and findings | One injection point |
| `harw-ops/src/memory.rs:243`, `:467` | `/memory` rediscovers paths; recall ignores `global_enabled` | Must use the resolved context |
| `harw-memory/src/promote.rs:255`, `harw-knowledge/src/artifact.rs:119` | Promoted facts name their source project; artifacts name their source session | Part of the old shared memory is provably project knowledge |
| `harw-cli/src/chat.rs:803-806`, `:709-740` | `-r <id>` and `/resume` load any session of the profile into the runtime of the current folder | The session, not only the folder, must decide |
| `harw-cli/src/session_serve.rs:343-348` | If a session's folder cannot be resolved, the gateway's own folder is used | Must never happen for an isolated session |
| `harw-runtime/src/dream_run.rs:114`, `harw-cli/src/gateway.rs:1099` | The gateway dream reads all `*.jsonl` directly in the profile's session folder | Isolated transcripts must lie elsewhere |
| `harw-runtime/src/handoff.rs:5`, `harw-home/src/paths.rs:310` | Compaction leaves a handoff in the project folder; TUI input history is one file for the whole home | Both leak outside the part |
| `harw-cli/src/lib.rs:2046-2071`, `harw-cli/src/job_worker_kanban.rs:143-146` | One worker context per profile: service folder, ledger, transcripts, knowledge store | Isolated jobs need their own context |
| `harw-session-host/src/host.rs:5348` | A project change updates metadata only | The loaded core keeps old stores |
| `harw-session-host/src/uia_catalog.rs:349-354`, `:445-453`; `harw-cli/src/personal_uia_grant.rs:944-952` | A hosted UIA has exactly one fixed session; any other is revoked | Project conversations need a catalog extension |
| `harw-cli/src/personal_uia_memory/spaces/model.rs:112-189`, `spaces/store.rs:230` | Personal spaces are one sealed state that rejects unknown fields | New data must not go into that state |

## K2 — Identity

Add one owner-private `<home>/project-registry.v1`, using the file handling of the trust store (`harw-home/src/trust.rs`) plus a lock. It is home-wide, so another profile cannot miss an isolation choice. A record holds a random `ProjectId`, name, owner UID, canonical root, device/inode, canonical Git common directory, revision and one policy per UIA. Ordinary projects are registered when a source label or selection needs an ID; this isolates nothing.

`PartId` is a digest of `ProjectId` and the UIA principal: hosted assistant instance, or profile plus local UIA definition, or the profile root when no UIA is active. Another UIA working in an isolated project gets its own empty part with all switches off.

**The session decides first.** A session bound to a part keeps that part for life. Only an unbound session takes its project from the working directory:

1. The nearest registered root above the directory wins. Below an isolated root this covers nested repositories and submodules added later.
2. If an unregistered nearer root below an isolated root has its own Harwness directory, the folder is **locked** until the owner says whether it belongs to the isolated project or is an ordinary one.
3. Otherwise the same canonical Git common directory, so later worktrees share the project.
4. Otherwise today's discovery, as an ordinary project.

If session and folder disagree and either side is isolated, start, resume, attach and history are refused, naming the right folder. This check sits in `RuntimeAssembly::build` and therefore covers chat, `-r`, `-r --all`, `/resume`, Telegram, web, host and jobs. A bound session whose folder is missing never falls back to another folder. A gateway or worker service refuses to start inside an isolated project.

`.harw/state/project-id` is a hint that can only restrict. If it names an isolated project that does not match the registered root or inode (moved, copied, replaced), the project is locked until the owner relinks it or declares it new. Names, slugs and Git remotes never link projects.

**Relink** is one recoverable operation: check the new folder, write a journal, update the registry root, rewrite folder, root and key in the metadata of every session on the part's list, move the owner-side settings to the new key in each profile, and require a new trust decision. The project stays locked until all steps are complete.

## K3 — Storage and compatibility

Existing formats under new roots:

- Local UIA: `<home>/profiles/<p>/project-parts/<PartId>/` with `memories/`, `plans/`, `goals/`, `state/`, `tier/`, `knowledge/` (diary, dreams, workbench, kanban), `learn/`, `skills/`, `index/`, `input_history` and its own job ledger. For an isolated project the resolved `ProjectHome` points here, so facts, plans, goals, findings and handoff move together.
- Local transcripts: `<sessions root>/.isolated/<PartId>/`. Metadata, titles, leases and approvals follow. `harw-session-store` resolves the location from (root, session ID) at its path functions through a route written before the first record. Existing callers keep their signature. Listing code sees ordinary sessions unless it asks for a part.
- Hosted UIA: `<instance>/project-parts/<PartId>/`, with its own transcripts, spaces, notebook, reminders and custody keys.
- `part.v1` holds state (active, deleting, deleted), revision and the IDs of all sessions bound to the part or marked as its readers. This list is authoritative.

No existing data moves. Absence of a registry means "all ordinary", unless part directories exist; then it counts as damaged.

**Origin.** Three classes exist: **general** (learned outside any project), **project X** and **unknown**. New entries in shared stores carry `project:<ProjectId>` or `project:none`: in facts as a reserved item of `sources`, because old parsers keep that list; in artifacts through `Frontmatter.extra`; in diary entries as a metadata line; for tier lines in a sidecar keyed by line digest. Labels, and selections of released sources, for personal records go into a separate sealed file beside the space state, keyed by selector, revision and digest; the state format itself does not change. Only trusted runtime code sets labels; they are stripped from user, model and repository input.

Old entries are never rewritten. `promoted_from:` or a source session with a project makes an entry project knowledge. A missing label or sidecar entry means unknown, never general. User-written `USER.md` is general.

**Older binaries.** Their dream, resume, session list, job worker and memory commands do not look into parts. Creation and relink also write `[memory] isolated_project` into the owner-side project `settings.toml` of every profile and known root; older binaries reject that field (`memory_toml.rs:34`) and do not start there. Not covered: an older binary opening a moved folder, a nested root, a later worktree, or the folder under a profile that was created by an older binary. It then works as in an ordinary project: it cannot read the part, but new knowledge goes to normal memory. An older dream can also read an ordinary chat that used a released source. The creation and release dialogs advise updating and restarting all Harwness services first.

## K4 — Read rules

One resolved `ProjectMemoryContext` (project, part, policy revision, one write root, filtered read roots) is carried by `ResolvedHomeContext`. Consumers stop discovering memory paths themselves.

| Active project | Own part | General | Ordinary projects | Another isolated part |
| --- | --- | --- | --- | --- |
| None | – | as today | as today | never |
| Ordinary | – | as today | as today | if released and selected |
| Isolated, both off | yes | no | no | no |
| Isolated, setting 1 | yes | yes | no | no |
| Isolated, setting 2 | yes | no | entries of project origin; facts in folders of trusted ordinary projects | if released and selected |

With both settings on, both columns apply. Entries of unknown origin are never shown to an isolated project by either setting alone. When setting 1 is switched on, the client states their number and offers one extra choice, off at first: include older entries of unknown origin, which may contain knowledge from other projects.

Selection names one exact project and pins its release epoch. Only active, released parts of the same UIA are listed; anything else is "unavailable", like an unknown ID. Ending a release raises the epoch, so releasing again requires a new selection. For hosted UIAs these rules are a ceiling: exact read, inference and expiry grants still apply.

Filtering happens before ranking, counting or output. With setting 1 off, `USER.md`, profile diary, topics and TUI input history stay out; `identity.md` and `Personality.md` stay. Instructions and installed skills are configuration, not memory.

## K5 — Writes, jobs and released sources

An isolated project has exactly one write root. `--global`, promotion, agent, UIA and `USER.md` edits, profile skill commits and instance-wide persona learning are refused there. Capture, extraction, consolidation, intent-cycle lessons, reflection, diary, notebook, plans, goals, research findings, kanban, skill proposals, indexes, handoff and input history use the part. A dream of the part runs only on explicit request.

**Jobs** of an isolated project live in the part's own ledger. The worker service opens one worker context per active part with that part's ledger, transcripts, knowledge store and plan services and the registered project folder. Existing limits on parallel work apply across all contexts. Other projects' job lists and older workers do not see these jobs. A worker resolves the context again and refuses a job whose part does not match.

Only the owner sees and controls these jobs. They are listed as `<ledger>:<id>`, so a cancel or retry reaches only the ledger in which the job was seen. If a project is closed or cannot be read, the list says so instead of showing no work. The agent graph does not show them.

Children receive the context from trusted admission, never from model arguments, and can only narrow it. Policy is rechecked before start, each model call and each write. Children still get no automatic facts (`assembly.rs:4045`).

**Reading a released part.** Before the first delivery, the reading session is recorded in the source part.

- Learning continues. From that point on the conversation's memory writes, manual ones included, go to a reader area of the source part, separate for each reading project. They are visible only to that reading project, and only while every source used is still released and selected. The source project never sees them. Isolated readers write to their own part, with the same visibility condition.
- Results that cannot carry such a condition, namely persona learning, skill commits and `USER.md` edits, are not made from this conversation. Profile dreams skip it.
- Background work from an ordinary conversation of this kind uses a job kind that older workers leave untouched (`job_worker.rs:1112-1126`).
- The chat header shows "Learned here belongs to: …". A new conversation without that source learns into normal memory as today.

**Ending a release** is effective before the call returns. Mounts, caches, indexes and the reader area are closed; running work fails at its next check. For open conversations the model history is rebuilt from before the first delivery; later items and their summaries stay visible to the owner but are no longer sent to a model. Data already sent cannot be recalled.

## K6 — Conversations

A conversation has none or one active project. Only the owner changes it. Changing between ordinary projects drops the cached core through `forget_driver_state`. Moving a session into or out of an isolated project is refused, with an offer to start a new chat. Forks stay in the project.

**Hosted UIAs.** The catalog gains a project-conversation record, keyed by (instance, `PartId`), with its own session and the existing session reservation. This deliberately relaxes the rule of one transcript per instance: one canonical conversation plus one per isolated part.

- The record is a separate catalog file, so the instance record and older binaries are unaffected.
- The catalog derives a read-only view: the live instance record with only the session replaced. Turn, delivery and exact-record checks accept the canonical session or an active project conversation, under the same lock. The view can never be written back.
- Transcript writers are keyed by instance and optional part. A new project conversation is mounted while the gateway runs.
- Definition, model route, grants and persona come from the instance.
- A handover commits to all project transcripts. On the receiving host project conversations are locked until the owner relinks the project there.

In a hosted UIA the canonical conversation may name an ordinary project, which only labels new records. Choosing an isolated project opens its own conversation. The canonical conversation cannot select plans, goals or team work of an isolated project.

## K7 — Protocol

- Feature `project_memory_v1`: `project.create`, `project.memory.get`, `.update`, `.sources`, `.relink`, `.delete`. Creation carries name, memory choice, two read settings, release and request ID; it returns the real `project_key`, which `session.create_in` does not. It commits part, route, protection entries and marker before it activates the registry record and the first session.
- Changes use revision compare-and-set. Widening access, relink and delete need owner confirmation; agents and model tools cannot call these methods.
- `ProjectSummary` and `SessionRow` gain optional memory fields; both tolerate unknown fields. Strict parameter structs stay unchanged.
- Assistant feature `assistant.project.v1` lists and opens the conversations of one assistant in isolated projects (plan 30). No channel is bound to a project. Existing requests keep their shape.
- Without the feature, the host omits isolated projects and sessions and denies `create_in`, project assignment, attach, submit and history for them.

## K8 — Clients

Creation dialog:

```text
Memory for this project
(x) Normal memory – knowledge is shared as usual
( ) Own isolated memory – new knowledge stays in this project
    [ ] May read general memory (including facts about you)
    [ ] May read knowledge of other projects
    [ ] Other projects may read this isolated project
```

The three switches appear only after the second choice. If isolation is refused, the dialog names the reason and the existing project. Ordinary projects offer only the list of released projects. Every chat header shows the project and, if applicable, "Isolated memory", "Reads: …", "Learned here belongs to: …" or "Locked".

- CLI: `harw project new`; `harw project memory show|set|select|release|relink|delete`.
- TUI, local and hosted: creation and settings dialog, `/project memory`, header badge. In a chat started locally, `/project` works on the projects of this computer. The first chat of a new project is started with the command that the dialog shows, the running chat is not switched. New projects are created in `[session_listener] share_new_project_root`, or next to the current project if that is not set.
- Web: project list, creation, settings and project conversations.
- Android: new-project dialog, project page and chat header, in all four languages; phone-local projects use the same registry format.

## K9 — Delete

Deleting an isolated memory requires the project name. It records the intent, ends release and jobs, then removes part, reader areas, keys, indexes and job payloads. A restart completes an interrupted deletion. Chats stay unless the owner also selects them. The project stays isolated; continuing needs a new empty part. The dialog names backups and provider copies as out of reach.

## K10 — Limits and failure

Per home: 1,024 registry records, 64 isolated projects. Per project: 16 selected sources. Per turn: eight foreign hits, 1,024 tokens. Reaching a limit gives a visible error, never a silent omission. Existing store limits apply per part.

- Registry unreadable or damaged: no project memory is read or written, dreams do not start, and projects with a marker or bound sessions accept no turn.
- Policy, part, route or label unverifiable: that source is unavailable, with no fallback to normal memory.
- Part not writable: the client reports "not saved".
- Logs, telemetry and audit records stay home-wide. They are operational data and never model context.
- Isolation is not an operating-system boundary: local memory remains private plaintext files, which an agent with unrestricted shell access could read.

## K11 — Acceptance

1. Defaults change no path or prompt and add only labels; existing projects stay ordinary after upgrade. Personal spaces with labelled records remain readable by the previous version.
2. A canary learned in an isolated project appears in no other project, UIA, dream, diary, skill, index, plan, goal, handoff, input history, job list or hosted conversation.
3. All setting combinations match K4, checked by file access as well as output. A promoted old fact needs setting 2; an entry of unknown origin needs the extra choice.
4. An unreleased part is neither listed nor readable by exact ID, old epoch, mount or job payload.
5. After a release ends during a turn, child, job or compaction, no later model call contains it.
6. An ordinary conversation that used a released source keeps learning; those entries disappear when the release ends and never reach normal memory.
7. Isolation is refused for a new worktree of a known repository, a parent of a known project and a subfolder of one; none of them changes. Later worktrees, submodules, bare repositories, move, copy and path reuse follow K2.
8. `-r <id>`, `-r --all`, `/resume`, Telegram workspace change and a missing folder never combine an isolated session with another project, in either direction.
9. Every job kind started in an isolated project runs in its folder with its part, including kanban, plan nodes and work driver.
10. A crash during create, relink or delete leaves no unprotected state. After relink all chats appear under one project.
11. Old clients, workers and binaries fail closed for isolated projects except for the gaps named in K3, and work elsewhere.
12. A hosted UIA serves its canonical and two project conversations in parallel without shared history, spaces, notebook or reminders.
13. All clients show the same state for one project.

## K12 — Coding packages

| Key | Scope | Owned paths | After |
| --- | --- | --- | --- |
| PM-A | Registry, policy, part, session routes, labels, wire types | `harw-home/src/{lib,paths,project,error,scaffold,project_registry,project_memory}.rs`; `harw-memory/src/{lib,facts,promote,capture,file_store,project_part}.rs`; `harw-knowledge/src/{lib,artifact,diary,store}.rs`; `harw-session-store/src/{lib,store,meta,lease,approval,title_seed,session_route}.rs`; `harw-config/src/{memory_toml,merge,scope}.rs`, `harw-config/tests/config_scope_exhaustive.rs`; `harw-protocol/src/{lib,methods,session_wire,session_port,channel,project_memory,uia}.rs`, `harw-protocol/src/uia/project.rs`, `harw-protocol/tests/session_wire_compat.rs` | – |
| PM-B | Runtime, operations, local entry points | `harw-runtime/src/{lib,assembly,project_memory,memory_wiring,children,services,config,dream_run,diary_wiring,handoff}.rs`; `harw-ops/src/{lib,memory,learn,dream,dream_run,workbench,knowledge_common,context_proposal,project_memory}.rs`; `harw-registry-defaults/src/{palace_tools,diary_tools,workbench_tools,kanban_tools,memory_tools,skill_proposal_tools,agent_definition_tools}.rs`; `harw-cli/src/{chat,chat_work_driver,resume,runtime_entry,runtime_web,op_bridge,session_ops,session_cmd,lens}.rs`, `harw-cli/src/plan_status/sources.rs` | A |
| PM-F | Jobs, workers, gateway services | `harw-ops/src/{memory_job,learning_job,intent_cycle,retention_job}.rs`; `harw-cli/src/{lib,gateway,session_serve,runtime_jobs,job_worker,job_worker_kanban,job_worker_memory,job_worker_learning,job_worker_retention,job_worker_intent_cycle,job_worker_intent_cycle_learning,job_worker_work_driver,job_worker_work_driver_writer}.rs`, `harw-cli/src/gateway/{telegram_session,embedded}.rs`; `harw-plan-bridge/src/{cycle_job,trigger_cycle}.rs` | A, B |
| PM-D | Host, UIA catalog and writers, wire enforcement, SDK, CLI | `harw-session-host/src/{host,index,driver,overview,archived_fork,uia_catalog,uia_grants}.rs`, `harw-session-host/src/uia_catalog/`, `harw-session-host/src/host/{project_memory,persistent_uia,archived_import,profile_journals}.rs`, `harw-session-host/src/host/persistent_uia/`; `harw-session-driver/src/bridge.rs`; `harw-session-ws/src/dispatch.rs`, `harw-session-ws/src/dispatch/project_memory.rs`; `harw-session-remote/src/{lib,port,assistant_project}.rs`; `harw-local-host/src/{lib,projects}.rs`; `harwness-sdk/src/{adapter,remote,assistant_presentation}.rs`, `harwness-sdk/src/remote/{control,views,project_memory}.rs`, `harwness-sdk/src/assistant_presentation/project.rs`; `harw-cli/src/{profile_index,session_serve_remote,session_listener,project_trust,gateway_control_cmd}.rs`, `harw-cli/src/project_trust/memory_cmd.rs`, `harw-cli/src/cli/project.rs` | A, B |
| PM-C | Hosted UIA conversations, spaces, notebook, learning | `harw-cli/src/personal_uia_{memory,recall,cycle,workbench,outreach,persona,capabilities,lifecycle,result,team}.rs` and their directories; `harw-cli/src/personal_uia_grant.rs`; `harw-cli/src/session_serve_remote/personal_uia.rs` and directory; `harw-runtime/src/assembly/personal_uia.rs` and directory | A, B, D, F |
| PM-E | TUI, Web, Android | `harw-tui/src/{lib,runtime_root,session_lifecycle,status_line,input_history,project_memory_view}.rs`, `harw-tui/src/app/{mod,render}.rs`, `harw-tui/src/app/composition/mod.rs`, `harw-tui/src/hosted/{mod,driver,personal}.rs`; `harw-cli/src/web.rs`, `harw-cli/src/web/projects.rs`; `webui/lib/projects.ts`, `webui/app/(sessions)/projects/page.tsx`, `webui/app/(sessions)/_components/SessionList.tsx`, `webui/app/(assistant)/assistant/_components/{AssistantWorkspace,MemoryPanel}.tsx`; `mobile/rust/src/{core,types}.rs`, `mobile/rust/src/core/project_memory.rs`; Android `{HomeChat,MainActivity,HarwConnection,ProjectsScreen,SessionConversation,ProjectMemoryScreen}.kt`, `res/values{,-de,-es,-fr}/project_memory_strings.xml` | C, D |

No client may offer isolation before PM-A, PM-B, PM-F, PM-D and PM-C are integrated. The local TUI and web entry points also need their PM-E changes to input history and plan services first.
