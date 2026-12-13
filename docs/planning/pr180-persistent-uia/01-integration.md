# 01 — Integration ledger and release gate

Status: local baseline reconciled. The first Linux compile gate passed for CLI with the Linux product profile, Node Listener, Session Daemon, Warden and Escalator, including managed terminal rollover and Internal Onion. Preserve the inherited [source closeout checklist](04-source-closeout.md) during verification. The branch includes #177 `6066f611` and selected #178 `cbb0dcce`. The local integration resolves exact #179 `bd234d17`. The PR targets `dev`.

## Wave I0 — Freeze and inventory
- Fetch dev and each source branch in an authenticated worktree. Record full head SHA, merge bases, signing/provenance, exact source trees and test evidence. Check for advances before and after each integration wave; never silently substitute a newer source.
- Compare complete trees from common ancestor 530c0bda9a365e1bcaef6aa211656a522ecd0c0f with git diff --name-status -M and git merge-tree --write-tree. API compare returns at most 300 files. Generate machine-readable full path ledger (source SHA, path, chosen behavior, reason, tests, owner, status).
- Review the additional ancestry of feature/owner-mobile52; #179 is not merely 19 commits relative to dev. Include dependent features deliberately and account for removals/renames. Preserve source branch heads and releases.
- Use the existing #180 branch in an isolated worktree. Merge `cbb0dcce` as a real parent, then start a true three-way merge of `bd234d17`. The full Git preview from the pinned snapshots found 185 conflicting paths, including 110 content and 75 add/add. Record the reviewed behavior for each resolved path and each security-sensitive auto-merge. Do not generate a synthetic merge with missing contents or force-push a source branch.
- Divide source resolution into eight disjoint lanes: CLI and provider/operator workflows; protocol and WS codecs; Android/native client; Onion and session-remote transport; SDK and fleet APIs; DoD and deployment; hosted session/store/runtime authority; TUI, context and WorkDriver presentation. The integrator owns shared seams, node listener, terminal, both lockfiles, packaging and final validation. One integrator stages the work and runs the controlled builds. Link each lane to named requirements in [the checklist](04-source-closeout.md).

## Wave I1 — Cross-cutting semantic conflicts (66 directly overlapping paths, not a conflict count)
| Area | Paths / ownership | Required behavior |
| --- | --- | --- |
| Approval lifecycle | harw-protocol/src/approvals.rs, session_wire.rs; harw-session-host/src/{approvals,durable_approvals,host,fanout,tool_host}.rs; harw-session-driver/src/bridge.rs; harw-session-store/src/approval.rs; harw-session-ws/src/{codec,upgrade}.rs; harw-tool-plan/src/{ask_user,provider}.rs | Combine #177 restart interruption and exact parked-turn binding with #179 deadline rejection, structured questions, replay across independent chats. No duplicate approval, no resolving on behalf of actor, no resuming unrelated turn. Independent requests survive restart. |
| Runtime and role resolution | harw-runtime/src/assembly.rs; harw-core/src/turn_loop/mod.rs | Preserve narrowing, existing role/spawner and approval paths; add no assistant behavior in the merge commit. |
| Remote route and terminal | harw-session-remote/src/{conn,connector,terminal}.rs and tests; harw-node-listener/src/terminal.rs; harw-onion/src/client/{mod,isolation}.rs; harw-terminal/src/{broker,launcher,local}.rs, launcher/cgroup.rs; harwness-sdk/src/terminal.rs; harw-tui/src/app/remote_terminal/mod.rs | Independent Hub trust, exact pinned publication, signed successor proof and retired-carrier receipt recovery; service-owned terminal attachment, exact writer revocation, actual PTY input byte acknowledgment, #179 echo timing and circuit isolation. Never reissue uncertain Open/input automatically. |
| DoD | Android DodAlertTracker, DodJournalTracker, DodNotifications, DodScreen; #177 nft rule readback and Warden gates | Preserve the exact single-rule reader, durable audit, read-only view, and explicit Polkit/receipt. Complete hook/table-state verification, VM enforcement and TCB review as a separate closeout item. |
| Android orchestration | MainActivity, HarwConnection, HarwConnectionService, WorkspaceScreen, SessionConversation, AndroidCloudFilesSources, ConnectionScreen, strings and revocation tests | Keep Beta73 UI/navigation and foreground service lifecycle; port transport capabilities without coupling Activity to service-owned attachments. Keep exact source generation in callbacks. |
| Native / dependency graph | Cargo.lock; mobile/rust/Cargo.toml, Cargo.lock, src/{core,lib,projection,types}.rs, core/{route,cloud_files}.rs; harw-mobile-core/src/lib.rs | Resolve manifests before regenerating both lockfiles; validate actual feature matrix and generated UniFFI. No stale binary or reused bindings if ABI changes. |

Review all non-overlapping changes too; these are merely the first hotspots. Compare against both parents, not just dev. Keep source commit signing intact; new integration commit must meet repo signing policy.

## Wave I2 — Baseline acceptance before new feature work

| Integrated evidence | Exact scope |
| --- | --- |
| Linux compilation | `e4ad06ee` compiled CLI with the Linux product profile, Node Listener, Session Daemon, Warden and Escalator, including managed terminal rollover and Internal Onion. |
| Carrier regression | `carrier_retirement_closes_idle_dedicated_io` passed with managed Onion, terminal and operator-command support. |
| Android native compilation | `8a7586e6` passed the ARM64 NDK compile check with Local Llama, Android VPN, Fleet Hub publication and the private UIA vault bridge. Kotlin/JVM tests, APK packaging and physical-device acceptance remain open. |

- Use [the source closeout checklist](04-source-closeout.md) as the validation ledger. Record per-package, exact-SHA and real-environment results before claiming source-plan closure.
- Use exact integrated SHA. cargo fmt --all -- --check; cargo metadata --locked; cargo check/test workspace with supported platform feature matrix; existing xtask architecture/edge/spawn/privilege/dependency/Warden/native-build/operator-decision gates; existing clippy/quality/Sonar workflows. Discover exact repo commands; do not invent green results. Preserve forbid(unsafe_code) baseline and reviewed existing FFI boundaries.
- Run targeted session-host/store/driver, WorkDriver lane/recovery, TUI PTY, plan dialog, protocol codec compatibility, SDK/remote reconnect, node-listener/rollover/Hub proof, DoD/terminal suites. Compare with existing source test evidence (not additive test counts).
- Live: authenticated Tor dual publication, real signed Client cutover, independent Status Hub read and current publication fence, stale Hub must not stop chat, terminal receipt recovery on disposable VM with separate accounts and delegated cgroup v2, actual DoD VM authorization and rule readback.
- Android: regenerate native library and UniFFI against integrated tree, debug/release ARM64, test local/remote multiwindow and approval replay on real Tor, app background/force-stop/rotation/reconnect, Android 9/10 credential handoff, current handset, stable update signature and migration from Beta73. Verify feed and artifact hash before controlled release; no deployment from this plan.
- GitHub Actions billing lock is a blocker for required CI; local evidence can aid debugging but does not silently waive required gates.

## Wave I3 — PR structure
Separate commits for integration, regression fixes, identity/entry policy, model config, observation, durable orchestration, mobile settings, mobile Inbox, tests. Keep each runnable. Include migration ledger with PR/source SHA, code/tests and status. Re-evaluate current heads before merge; if source PRs continue, explicitly incorporate their newer commits or document exclusion with owner approval. Do not mark ready, merge dev, close PRs, publish OTA, or restart live services until actual acceptance and operator review.

The multi-parent integration ref preserves exact source ancestry for review. GitHub accepted updates to that candidate under its configured exception. The `dev` landing requires the normal signed, linear review path. If the approved method is a squash or an equivalent linear transfer, record and verify the source SHA and accepted integrated-tree mapping to `dev`, and rerun required exact-head gates before retiring the original PRs.

## First personal UIA implementation

- Rust tests passed for the UIA wire vocabulary, memory routing, persona schema, durable trigger persistence and exact-approved Intent Cycle handoff. The handoff leaves execution and durability to the existing JobStore and worker.
- The Web typecheck, production build and 148 tests passed with Next 16.5.1, TypeScript 7.0.2 and Vitest 5.1.2. The personal assistant entry shows the absence of an authorized selection. Its authenticated backend remains a separate integration gate.
- The first host and runtime contract binds a personal instance to one canonical transcript, a coordinator and the exact approved model route. The attached caller supplies fresh authority for each turn. The transport must mount a live grant provider and deliver verified receipts before the personal conversation acceptance matrix is complete.
- The architecture gates passed after duplicate package policies and obsolete process exceptions were reconciled in `8c3c056c`.
- The host history regression passed before `95ed9475`. It covers a separate ReadConversation grant, config revision fencing and append-stable pagination. `cca3ceaa` compiled the protocol, WebSocket and Node Listener test targets for the dedicated Onion reader. `8e1e2557` adds the pinned, visit-scoped SDK reader.
