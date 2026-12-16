# Merge decisions for PR #180

This matrix records the decisions accepted in `e4ad06ee` and reviews their state at `faa14273`. The two merge parents are `e56e2956` (P1, the integrated CLI, gateway and Onion stack) and `bd234d17` (P2, PR #179). The common base is `530c0bda`. The [path ledger](integration-paths.tsv) pins paths, modes, object IDs and source ranges, with `3d5200d1` as its intermediate review snapshot. This document maps its 110 content conflicts and 75 add/add conflicts to semantic decisions. Explicitly related automatic merges and subsequent repairs appear in the matrix.

The evidence column identifies fixture anchors and joined acceptance still due for this scope. A fixture name or a committed repair establishes source coverage. Signed artifact identity, a running deployment, and physical-device behavior require separate evidence in the [closeout](04-source-closeout.md) and [delivery ledger](20-unified-delivery-ledger.md).

## Decision matrix

| ID | Accepted semantic decision | Verification to preserve or finish |
| --- | --- | --- |
| M01 | Preserve the union of explicitly enabled crate and release dependencies while keeping Linux product, terminal, remote client, Android native and privileged DoD feature graphs independently bounded. Use the existing platform-specific packages and archive member sets. | I1 covers locked Linux/client and Android graphs, architecture/spawn gates and archive producer/consumer parity. Run exact-source package and rollback fixtures, including incomplete manifest, wrong archive member and independent changes during rollback. |
| M02 | Keep the inherited deployment, rollover and ledger contracts as separate reviewable plans with explicit route roles, context attribution and source-scoped gates. | Keep I0 source links current. Exercise each linked deploy/runtime recipe before recording acceptance. |
| M03 | Route terminal and operator commands through their own pinned listener and launcher. Bind original terminal open and command receipt to the exact device, owner, request and eligible successor. | Exercise exact receipt recovery after a lost response and reject a foreign successor, revised grant or expired offer. Existing broker tests cover replay without another shell and revocation during final registration. Run true cgroup/PTY cases for one writer, cleanup and input/resize acknowledgments. |
| M04 | Use the scoped Owner-host execution profile for the broker, command runner and trampoline. Keep typed launch plans, independent terminal/command sockets and exact cgroup identity through cleanup and restart. | Exercise verified process exit, PID/cgroup reuse, uncertain cleanup, stale route revocation and receipts across launcher restart in a disposable delegated Linux VM. |
| M05 | Keep Escalator, Warden and Sentinel separately provisioned with exact target/device/policy binding. Choose Warden's native nftables path only under explicit network policy, using generation-checked exact-pair readback and rollback. | VM evidence remains due for signed caller/nonce/digest/expiry, signed kernel cgroup identity, stale/reused cgroup, tentative ACK, unrelated nft state, Polkit confirmation and preexisting legacy state. Offline readback and receipt fixtures anchor these checks. |
| M06 | Separate DoD observer reads and verdict history, the authenticated owner decision socket, advisory triage and historical defense audit. Use the split owner/egress-gated triage composition and disclose defense rows only for a verified projection. | Test wrong peer, pin, lease, device or scope, expiry after staging, first-writer wins, exact receipt after disconnect/restart, unavailable source and alert routing. Managed handset verification must record distinct audit missing/invalid/stale status, verified outcomes, muting, deadline and correct Inbox deep-link. |
| M07 | Keep fixed Chat Onion and separately pinned Status Hub identities, signed successor proof and durable observer floor. Preserve static Hub access independently of optional managed successor routing. | Run live dual-address and Hub-only failure cases, static and restarted signed-successor owner cases, rollback and old owner proof refusal. Managed and protected-VPN Android STATUS remain separate gaps. |
| M08 | Preserve exact signed publication, route role and current device pin across independently negotiated Client lanes. Optional visits may share a verified control poll while authorization and I/O retirement remain visit-local. | Exercise held and idle optional channels across rotation and platform network changes while the primary waiting chat stays live. Verify old visit/epoch retirement, wrong role/pin, fresh follow-up acquisitions and no repeat Files/PTY/command effect. |
| M09 | Keep direct-owner placement and scoped SDK/agent admission bound to verified issuer, device, endpoint and actual publication. Preserve separate Owner and Fleet command receipts, and keep sealed child evidence isolated from general routes. | Verify exact updater/peer binding, isolated proof intake, owner-process restart, sealed wrong-recipient refusal and replay/digest custody after restart. A live Tor listener test remains separate from fixture loopback. |
| M10 | Preserve the CLI's actual pinned and managed Chat attach entry points alongside independent DoD, Files, terminal and command workspaces. Reconnect from the durable displayed cursor and preserve unresolved sends for explicit reconciliation. | Test the real piped CLI entry alongside fullscreen, signed successor and changed host epoch; prove unknown submissions stay one-use and piped DoD access stays denied. |
| M11 | Keep explicit selected provider, operator scope, runtime role and launch policy from the CLI through the listener and app. Keep WorkDriver detached with existing goal/plan admission, concurrent terminal mounts, adaptive cycle bounds and its LIVE window. | Run Plan and Goal from established entry points and observe the third window through grant/refusal, resume after restart, bounded cycles, stopped work and explicit agent-view precedence. Existing LIVE geometry fixtures cover layout. |
| M12 | Use one exact tool source per alias, authored model-facing schemas and live activation/revocation. Preserve context omission attribution, owner/recipient evidence, context version and provider pre-send currentness in the same model request. | Exercise selected source retirement during discovery and model queue waits; verify misbound schema, wrong recipient, duplicate alias, old context and absent remote source. Check compact request size where a provider lacks authored projection and verify model stream/terminal error handling independently. |
| M13 | Preserve sealed child evidence and typed detached job completion with original recipient, tenant, workspace and receipt. Preserve durable background authority and exact JobStore attempts at the effect boundary. | Exercise wrong parent/child, same ID and different digest, old attempt epoch, cross-workspace decline and restart/replay with exact original recipient. Confirm completion surfaces from the normal detached worker entry. |
| M14 | Keep exactly one approval publication and expiry after persisting the exact parked turn. Authenticated device answers and reconnect replay use the original request and decision window; oversized descriptions project incomplete replay while chat stays attached. | Run question and permission flows on one real enrolled phone/Onion chat while another chat stays attached. Include revoke, timeout, dismissal, re-entry, incomplete replay, explicit credentials and post-restart continuation/refusal. |
| M15 | Keep bounded and separately negotiated Session, Files, DoD, Assistant and standalone agent wire surfaces. Preserve typed authority, compatibility projection and guard private bytes at response custody. | Run channel method negatives, pre-hello refusal, mixed capabilities, stale carrier, revoked blocked response and detached compatibility. Verify one large approval cannot retire unrelated chats. |
| M16 | Keep the Android managed/VPN driver, ordinary Tor, activity callbacks and UniFFI route projections scoped to their exact channel and device. Rotate optional mobile I/O on the active default-network change, preserving Chat and control. | Run Android network-change, idle/in-flight optional stream, process/phone restart, VPN ownership and exact SDK JNI opt-in on a handset. Keep pinned chat and approval observation live while optional routes change. |
| M17 | Preserve the Android app's established connection/editor, device auth and saved-profile state. Show independently verified Chat Onion and Status Hub values from the selected profile, with guarded document import and coarse reachability. | Run exact route profile switch and chooser cancellation, physical dual-address presentation, stale marker and unavailable Hub. Compare Home and Project action artwork and placement on a device with Beta 73 and verify local/private versus Cloud Assistant navigation. |
| M18 | Keep one native turn-context projection and its matching Android resource/JVM contract. Preserve Android terminal controls, inverse pinch, acknowledged grid bounds and immediate writer-ticket input from the inherited terminal implementation. | Record actual handset grid, rotation, IME, failed resize, alternate screen and no uncertain-input replay. Measure median and p95 tap-to-echo on physical Tor and compare the bottom-right and zoom visuals. |
| M19 | Preserve TUI views and context geometry across the hosted, local and detached job integrations. Show active WorkDriver phase in the compact LIVE body and preserve deliberate agent selection. | Verify PTY/small viewport rendering, independent workloads, context role, hosted indicator, focus and explicit takeover/pin behavior. |
| M20 | Keep the user-facing remote SDK error/event/source contract exact across attachment, cursor paging and reconnect. Keep separate command and terminal receipt recovery without widening ordinary chat authority. | Run signed desktop cutover, reject a foreign scope or receipt source, exercise stale transcript cursor and preserve old server/legacy request behavior. |

## Repairs and explicit gaps at the reviewed source

| Decision | Commit and source disposition | Remaining evidence |
| --- | --- | --- |
| M01 | `9d3cbf1f` first removes the duplicated `harw-session-driver` `serde_json` dependency from the root lock. `8c3c056c` removes duplicate architecture policy declarations introduced by automatic integration and updates spawn/containment checks. The policies and locks were reviewed at `faa14273`. | Locked matrix, crate boundaries, exact release artifacts and deployment evidence remain independently tracked. |
| M05 | `4a9907f3` corrects obsolete Warden subprocess and installer-capability documentation. The unit directives are unchanged by that commit. `faa14273` adds protected input-root walks and owner-only staged executable permissions for Owner-host tools. | Run authorized rollback and native Warden under actual systemd/Landlock/seccomp. The original plan requires independent historical audit reads. Default installation of the standalone quiescent Escalator audit CLI remains an optional packaging decision. |
| M06 | `62db56ac` restores verified Android defense rows and preserves producer health schema. Current gateway triage expects a matching configured route, dispatcher owner and read grant when the legacy advisory flag is set. | Verify flag-only refusal, matching read-only triage, notify-only fallback and installed VM-to-handset Decisions evidence. Full disconnected FCM and scoped multi-node overview remain open. |
| M07, M17 | `6770ae00` displays saved Chat Onion and Status Hub addresses and independently verified Hub health. `7f139a45` restores the separate Local Assistant entry and explicit on-device chat start. `e2a46497` adds guarded per-chat model selection after local failure. | Run a paired device with both enrolled routes, Hub-only failure, selection changes and actual local provider login/fail-and-retry. Signed Hub currently advances through controlled restart and startup proof; same-process hot switching requires its own delivery evidence. |
| M08, M16 | `187aabd8` connects Android network changes to the independent managed optional epoch without retiring Chat/control. `23c9c02f` shares overlapping managed Files control refresh while preserving exact visit custody. | Exercise signed real-device cutover, process/network change and concurrent handshakes. Independently validate a protected VPN and continued primary chat. |
| M10 | `0338a78e` updates TUI/host test fixtures after interface changes. `fa97952f` restores the production piped managed Chat successor path alongside the command workspace. | Run the actual piped CLI with signed successor and unresolved send. A passing helper fixture alone cannot establish that entry-point behavior. |
| M11, M19 | `8f00003d` brings forward the LIVE WorkDriver presentation. `2b0621fc` keeps its phase visible in the one-row body. | Verify detached plan/goal launch and adaptive cycles through real TUI and worker lifecycle, with terminal and command ingress independently available. |
| M12 | `afd9a9f3` retains a final GGUF partial stop-marker tail. `0e268197` completes streamed Chat reply handling and bounds error bodies. `eb039e75` refreshes the running Android provider after key rotation. | Run actual installed provider, failed key or model and one explicit reattempt; verify stop handling, context budget, nonterminal stream behavior and exact user data sent. |
| M14, M15 | `7ad304b6` keeps the chat carrier attached for oversized live approvals. `69035a61` removes the duplicate request/timer creation left by the merge. `889002b8` orders later Personal UIA response custody and provider dispatch against revocation. `fab02817` adds explicit read-only reconnect receipt recovery. | Run joined question, approval, assistant history and receipt negative cases with two authenticated device/carrier visits. Passive endpoint diagnostics remain internal, and there is no completed approval-on-handset claim from this source review. |
| M18 | `8a7586e6` removes the duplicate native `TurnContext` definition. `3d5200d1` sets Android Beta 74 to `0.4.20-beta.13`. `961e51ac` adds an offline provenance verifier that checks continuity against installed Stable and Beta signers. | Exact-source ARM64 and UniFFI builds, a signed APK with exact provenance, Beta feed visibility and a Stable/Beta upgrade retaining saved profiles, PIN, local transcript and provider login require artifact and installed-device evidence. |

## Exact conflict mapping

The table gives the stable decision ID for each conflict and the Git-level choice made by `e4ad06ee`. **P1**, **P2** and **combined** mean an exact first-parent choice, exact second-parent choice and synthesized content, respectively, as recorded in the path ledger. The last column names the latest committed change to the path after `3d5200d1` when its tree object differs at `faa14273`. An em dash means the path object is unchanged between those two snapshots. Paths with earlier repairs still appear in the matrix above.

| Path | Decision | Conflict | Merge choice | Latest later path change |
| --- | --- | --- | --- | --- |
| `Cargo.lock` | M01 | content | combined | — |
| `Makefile` | M01 | content | P2 | — |
| `harw-cli/Cargo.toml` | M01 | content | combined | — |
| `harw-node-listener/Cargo.toml` | M01 | content | combined | — |
| `harw-session-remote/Cargo.toml` | M01 | content | combined | — |
| `harw-session-ws/Cargo.toml` | M01 | content | P2 | — |
| `harw-terminal/Cargo.toml` | M01 | add/add | combined | — |
| `harw-tui/Cargo.toml` | M01 | content | combined | — |
| `harwness-sdk/Cargo.toml` | M01 | content | combined | — |
| `mobile/rust/Cargo.toml` | M01 | content | P2 | — |
| `xtask/spawn-policy.toml` | M01 | content | combined | — |
| `docs/planning/onion-dual-plane/09-rotation-integration.md` | M02 | content | combined | — |
| `docs/planning/tui-context-wave-2/04-ledger.md` | M02 | content | combined | — |
| `docs/setup/dod.md` | M02 | content | combined | — |
| `harw-cli/src/cli/terminal.rs` | M03 | add/add | P2 | — |
| `harw-cli/src/operator_command_cmd.rs` | M03 | add/add | combined | — |
| `harw-cli/src/operator_command_cmd/receipts.rs` | M03 | add/add | P1 | — |
| `harw-cli/src/terminal_cmd.rs` | M03 | add/add | combined | — |
| `harw-cli/src/terminal_cmd/open_receipts.rs` | M03 | add/add | P2 | — |
| `harw-node-listener/src/operator_command.rs` | M03 | add/add | combined | — |
| `harw-node-listener/src/terminal.rs` | M03 | add/add | combined | — |
| `harw-protocol/src/operator_command.rs` | M03 | add/add | P2 | — |
| `harw-protocol/tests/operator_commands.rs` | M03 | add/add | P2 | — |
| `harw-session-remote/src/operator_command.rs` | M03 | add/add | P2 | — |
| `harw-session-remote/src/operator_command/tests.rs` | M03 | add/add | P2 | — |
| `harw-session-remote/src/terminal.rs` | M03 | add/add | combined | — |
| `harw-session-remote/src/terminal/tests.rs` | M03 | add/add | P1 | — |
| `harw-terminal/README.md` | M03 | add/add | combined | — |
| `harw-terminal/src/broker.rs` | M03 | add/add | combined | — |
| `harw-terminal/src/broker/tests.rs` | M03 | add/add | P2 | — |
| `harw-terminal/src/lib.rs` | M03 | add/add | P2 | — |
| `harw-terminal/src/operator_command.rs` | M03 | add/add | combined | — |
| `harw-tui/src/app/operator_shell.rs` | M03 | content | P2 | — |
| `harw-tui/src/app/remote_terminal/mod.rs` | M03 | add/add | combined | — |
| `harwness-sdk/src/operator_command.rs` | M03 | add/add | combined | — |
| `harwness-sdk/src/operator_command/receipt.rs` | M03 | add/add | P2 | — |
| `harwness-sdk/src/operator_command/receipt/tests.rs` | M03 | add/add | P2 | — |
| `harwness-sdk/src/terminal.rs` | M03 | add/add | combined | — |
| `harw-job-exec/src/lib.rs` | M04 | content | P2 | — |
| `harw-job-exec/src/plan.rs` | M04 | content | P2 | — |
| `harw-job-exec/src/terminal.rs` | M04 | add/add | P2 | — |
| `harw-job-exec/src/trampoline.rs` | M04 | content | P2 | — |
| `harw-terminal/src/launcher.rs` | M04 | add/add | combined | — |
| `harw-terminal/src/launcher/cgroup.rs` | M04 | add/add | P2 | — |
| `harw-terminal/src/launcher/operator_command.rs` | M04 | add/add | combined | — |
| `harw-terminal/src/local.rs` | M04 | add/add | P2 | — |
| `harw-terminal/src/operator_command/local.rs` | M04 | add/add | P2 | — |
| `harw-terminal/src/state.rs` | M04 | add/add | P2 | — |
| `deploy/systemd/harw-escalator.service` | M05 | add/add | P1 | — |
| `deploy/systemd/harw-escalator.socket` | M05 | add/add | P1 | — |
| `deploy/tmpfiles.d/harw.conf` | M05 | content | combined | — |
| `harw-dod/crates/harw-dod-nft/src/netlink.rs` | M05 | content | combined | — |
| `harw-dod/crates/harw-dod-nft/src/transport.rs` | M05 | content | combined | — |
| `harw-dod/crates/harw-dod-rules/src/finding.rs` | M05 | content | P1 | — |
| `harw-dod/crates/harw-dod-sentinel/src/spool.rs` | M05 | content | P1 | — |
| `harw-dod/crates/harw-dod-warden-proto/src/receipt.rs` | M05 | add/add | P1 | — |
| `harw-dod/crates/harw-dod-warden/src/action_ledger.rs` | M05 | content | combined | — |
| `harw-dod/crates/harw-dod-warden/src/warden.rs` | M05 | content | combined | — |
| `harw-dod/crates/harw-escalator/Cargo.toml` | M05 | add/add | P1 | — |
| `harw-dod/crates/harw-escalator/src/journal.rs` | M05 | add/add | P1 | — |
| `harw-dod/crates/harw-escalator/src/service.rs` | M05 | add/add | combined | — |
| `harw-dod/crates/harw-sentinel/src/findings.rs` | M05 | content | combined | — |
| `harw-dod/crates/harw-warden/src/ipc.rs` | M05 | content | combined | — |
| `harw-install/src/deployment.rs` | M05 | content | P1 | — |
| `harw-install/tests/staged_install.rs` | M05 | content | combined | — |
| `harw-cli/src/attach_cmd/hosted/dod.rs` | M06 | add/add | combined | — |
| `harw-cli/src/attach_cmd/hosted/dod/journal.rs` | M06 | add/add | P2 | — |
| `harw-dod-client/src/findings.rs` | M06 | content | P2 | `62db56ac` |
| `harw-dod/packaging/escalator.example.toml` | M06 | add/add | P1 | — |
| `harw-protocol/src/dod.rs` | M06 | content | combined | `62db56ac` |
| `harw-runtime/src/dod_watch.rs` | M06 | content | combined | — |
| `harw-session-host/src/dod_read.rs` | M06 | content | combined | — |
| `harw-tui/src/app/hosted_dod.rs` | M06 | add/add | combined | `62db56ac` |
| `harw-tui/src/hosted/dod.rs` | M06 | add/add | combined | — |
| `harwness-sdk/src/dod.rs` | M06 | add/add | combined | — |
| `harwness-sdk/src/dod/types.rs` | M06 | add/add | combined | `62db56ac` |
| `mobile/android/app/src/main/kotlin/dev/harw/mobile/DodScreen.kt` | M06 | content | combined | `62db56ac` |
| `mobile/rust/src/dod.rs` | M06 | content | combined | `62db56ac` |
| `harw-cli/src/onion_rollover.rs` | M07 | add/add | P1 | — |
| `harw-cli/src/onion_rollover/runtime.rs` | M07 | add/add | combined | — |
| `harw-cli/src/onion_rollover/store.rs` | M07 | add/add | P1 | — |
| `harw-cli/src/owner_hub.rs` | M07 | content | combined | — |
| `harw-node-transport/src/authhub_signer.rs` | M07 | content | P2 | — |
| `harw-protocol/src/onion_rollover.rs` | M07 | add/add | P1 | — |
| `harw-protocol/src/onion_rollover/tests.rs` | M07 | add/add | P1 | — |
| `harw-node-listener/src/rollover.rs` | M08 | add/add | P1 | — |
| `harw-node-listener/src/rollover/admission.rs` | M08 | add/add | P1 | — |
| `harw-onion/src/client/isolation.rs` | M08 | content | P2 | — |
| `harw-onion/src/client/mod.rs` | M08 | content | combined | — |
| `harw-onion/src/client/vpn.rs` | M08 | content | P2 | — |
| `harw-onion/src/error.rs` | M08 | content | P1 | — |
| `harw-onion/src/lib.rs` | M08 | content | combined | — |
| `harw-onion/src/publication.rs` | M08 | add/add | combined | — |
| `harw-onion/src/rotation.rs` | M08 | content | P1 | — |
| `harw-onion/src/server/manager.rs` | M08 | add/add | combined | — |
| `harw-onion/src/server/mod.rs` | M08 | content | combined | — |
| `harw-onion/src/server/supervisor.rs` | M08 | content | P1 | — |
| `harw-session-remote/src/channel_manager.rs` | M08 | add/add | P1 | `187aabd8` |
| `harw-session-remote/src/conn.rs` | M08 | content | combined | — |
| `harw-session-remote/src/connector.rs` | M08 | add/add | combined | — |
| `harw-session-remote/src/connector/rollover.rs` | M08 | add/add | combined | `187aabd8` |
| `harw-session-remote/src/connector/rollover/platform.rs` | M08 | add/add | combined | — |
| `harw-session-remote/src/lib.rs` | M08 | content | combined | — |
| `harw-session-remote/src/port.rs` | M08 | content | combined | — |
| `harw-session-remote/src/rollover.rs` | M08 | add/add | combined | — |
| `harw-session-remote/src/rollover/managed.rs` | M08 | add/add | combined | `23c9c02f` |
| `harw-session-remote/src/rollover/store.rs` | M08 | add/add | P1 | — |
| `harw-session-remote/src/rollover/tests.rs` | M08 | add/add | P1 | — |
| `harw-session-remote/tests/client_loopback.rs` | M08 | content | P2 | — |
| `harwness-sdk/examples/onion_sessions.rs` | M08 | add/add | P1 | — |
| `harw-cli/src/session_listener.rs` | M09 | content | combined | — |
| `harw-cli/src/session_serve_remote.rs` | M09 | content | combined | — |
| `harw-cloud/harw-cloud-gateway/src/owner_placement_listener.rs` | M09 | content | P1 | — |
| `harw-cloud/harw-cloud-gateway/src/route_admission.rs` | M09 | content | P2 | — |
| `harw-node-listener/src/identity.rs` | M09 | content | P2 | — |
| `harw-node-listener/tests/listener_identity.rs` | M09 | content | combined | — |
| `harw-node-transport/src/identity.rs` | M09 | content | P1 | — |
| `harw-session-remote/src/agent_tools.rs` | M09 | add/add | P2 | — |
| `harw-cli/src/attach_cmd.rs` | M10 | content | combined | `fa97952f` |
| `harw-cli/src/attach_cmd/hosted.rs` | M10 | add/add | combined | `fa97952f` |
| `harw-cli/src/attach_cmd/hosted/rollover.rs` | M10 | add/add | combined | — |
| `harw-cli/src/cli/attach.rs` | M10 | content | combined | — |
| `harw-tui/src/attach.rs` | M10 | content | combined | `fa97952f` |
| `harw-cli/src/admin/mod.rs` | M11 | content | combined | — |
| `harw-cli/src/chat.rs` | M11 | content | combined | — |
| `harw-cli/src/cli/mod.rs` | M11 | content | combined | — |
| `harw-cli/src/gateway_control_cmd.rs` | M11 | content | combined | — |
| `harw-cli/src/lib.rs` | M11 | content | combined | — |
| `harw-core/src/activation.rs` | M12 | content | combined | — |
| `harw-core/src/turn_loop/mod.rs` | M12 | content | combined | — |
| `harw-core/src/turn_loop/round_context/mod.rs` | M12 | content | combined | — |
| `harw-fsutil/src/walk.rs` | M12 | content | combined | — |
| `harw-llama/src/provider.rs` | M12 | content | combined | — |
| `harw-runtime/src/assembly.rs` | M12 | content | combined | — |
| `harw-tools/src/executor.rs` | M12 | content | combined | — |
| `harw-core/src/child_comms.rs` | M13 | content | P1 | — |
| `harw-core/src/turn_loop/background_results.rs` | M13 | add/add | P1 | — |
| `harw-runtime/src/job_wiring.rs` | M13 | content | P1 | — |
| `harw-session-host/src/replay.rs` | M13 | content | combined | — |
| `harw-protocol/src/approvals.rs` | M14 | content | P1 | — |
| `harw-session-driver/src/bridge.rs` | M14 | content | combined | — |
| `harw-session-host/src/host.rs` | M14 | content | combined | — |
| `harw-session-store/src/approval.rs` | M14 | content | P1 | — |
| `harw-node-listener/src/lib.rs` | M15 | content | combined | — |
| `harw-protocol/src/channel.rs` | M15 | add/add | combined | — |
| `harw-protocol/src/lib.rs` | M15 | content | combined | — |
| `harw-protocol/src/methods.rs` | M15 | content | combined | — |
| `harw-protocol/src/session_wire.rs` | M15 | content | combined | — |
| `harw-session-ws/src/codec.rs` | M15 | content | P2 | — |
| `harw-session-ws/src/conn.rs` | M15 | content | combined | — |
| `harw-session-ws/src/dispatch.rs` | M15 | content | combined | — |
| `harw-session-ws/src/lib.rs` | M15 | content | P2 | — |
| `harw-session-ws/src/upgrade.rs` | M15 | content | P2 | — |
| `harw-mobile-core/src/lib.rs` | M16 | content | combined | — |
| `mobile/android/app/src/main/kotlin/dev/harw/mobile/AndroidOnionRollover.kt` | M16 | add/add | combined | — |
| `mobile/android/app/src/main/kotlin/dev/harw/mobile/HarwConnection.kt` | M16 | content | combined | `187aabd8` |
| `mobile/android/app/src/test/kotlin/dev/harw/mobile/AndroidOnionRolloverTest.kt` | M16 | add/add | P1 | — |
| `mobile/rust/src/android_vpn_jni.rs` | M16 | content | P2 | — |
| `mobile/rust/src/core.rs` | M16 | content | combined | `187aabd8` |
| `mobile/rust/src/core/cloud_files.rs` | M16 | content | combined | — |
| `mobile/rust/src/core/route.rs` | M16 | content | combined | `187aabd8` |
| `mobile/rust/src/core/route/managed.rs` | M16 | add/add | combined | `187aabd8` |
| `mobile/rust/src/lib.rs` | M16 | content | combined | — |
| `mobile/android/app/src/main/kotlin/dev/harw/mobile/ConnectionScreen.kt` | M17 | content | combined | — |
| `mobile/android/app/src/main/kotlin/dev/harw/mobile/MainActivity.kt` | M17 | content | combined | — |
| `mobile/android/app/src/main/res/values-de/strings.xml` | M18 | content | P2 | — |
| `mobile/android/app/src/main/res/values/strings.xml` | M18 | content | P2 | — |
| `mobile/android/app/src/test/kotlin/dev/harw/mobile/SessionContextUsageTest.kt` | M18 | add/add | P2 | — |
| `mobile/rust/src/projection.rs` | M18 | content | combined | — |
| `harw-tui/src/app/agent_messages.rs` | M19 | content | P2 | — |
| `harw-tui/src/app/background_agents.rs` | M19 | content | P2 | — |
| `harw-tui/src/app/background_agents/tests.rs` | M19 | content | P2 | — |
| `harw-tui/src/app/mod.rs` | M19 | content | combined | — |
| `harw-tui/src/app/tests/mod.rs` | M19 | content | P2 | — |
| `harw-tui/src/lib.rs` | M19 | content | combined | — |
| `harw-tui/src/mention.rs` | M19 | content | combined | — |
| `harw-tui/src/runtime_root.rs` | M19 | content | combined | — |
| `harwness-sdk/src/error.rs` | M20 | content | P2 | — |
| `harwness-sdk/src/event.rs` | M20 | content | P1 | — |
| `harwness-sdk/src/lib.rs` | M20 | content | combined | — |
| `harwness-sdk/src/remote.rs` | M20 | content | P2 | — |
| `harwness-sdk/src/remote_error.rs` | M20 | add/add | P2 | — |
| `harwness-sdk/src/remote_node.rs` | M20 | add/add | combined | — |
| `harwness-sdk/tests/node_session.rs` | M20 | add/add | P2 | — |
| `harwness-sdk/tests/node_session/fixture.rs` | M20 | add/add | P2 | — |
