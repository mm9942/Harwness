# 20a — Acceptance chains for PR 180

All 29 chains remain **OPEN**. The source review covers `9ef5501969e08cedef0e39b731bd0436f28b0dc4` (base tree `193f49801dcd461aa3567376803e1cc15fb51010`) and the Managed Owner Status path in `ebbd6c2e070ea37f61cef6d89e0ef00e779c5f6b`. This is source evidence. Successful execution on the final integrated candidate requires separately recorded results. Earlier executions retain their actual source and scope in the [Gateway evidence](04b-gateway-evidence.md#executed-evidence) and [DoD and Android evidence](04c-dod-android-evidence.md#recorded-executions).

Use a disposable profile with synthetic records, two named UIAs and read/write, read-only and unauthorized clients. For the offline checks use cached dependencies, `cargo test --locked --offline`, loopback fixtures, and a fresh temporary data root per execution. A named fixture must report at least one executed test. A skipped fixture or a test filter matching zero tests is open evidence. Wait for Cargo commands to exit before inspecting failures. Run live Tor, device, CI and privileged VM gates separately. Capture the full candidate commit and tree, clean worktree status, features, environment, exact command or actions, and the redacted outputs and receipts of both positive and negative checks. Mark a chain passed only when the integrated candidate's full procedure is repeatable and its rejection checks also pass.

## Runtime

<a id="ac-01"></a>
### AC-01 — Personal UIA starts an authorized job

**OPEN · source and offline fixture.** [The trigger bridge](../../../harw-plan-bridge/src/trigger_cycle.rs) binds a reviewed scope and exact receipt to deterministic work; [the job ledger](../../../harw-session-store/src/trigger.rs) records the durable handoff. Run `cargo test --locked --offline -p harw-plan-bridge trigger_cycle` and then provision an enrolled UIA in the disposable profile. Approve one bounded read-only job under the UIA's owner and observe the actual worker from the ordinary UIA flow. Require one WorkId, immutable payload, owning instance, job admission and terminal receipt. A changed input, missing approval, wrong owner or stale revision must create zero jobs.

<a id="ac-02"></a>
### AC-02 — Job survives Android close

**OPEN · device gate.** [The detached runner](../../../harw-cli/src/chat_work_driver.rs) and [exact job observation](../../../harw-session-store/src/trigger/status.rs) support independently retained work. Enqueue a deliberately paused fixture job from Android, capture its WorkId and owner, then close and force-stop the app after the owner confirms the job is running. Release the barrier on the owner and reopen the same app profile. Require continued server execution and the original receipt/cursor with one dispatch. Switch Android to another account or profile and require no visibility or control of that work. Closing the app must not become cancellation or enqueue another job.

<a id="ac-03"></a>
### AC-03 — Normal conversation during WorkDriver

**OPEN · client and worker integration gate.** [Foreground turn assembly](../../../harw-runtime/src/assembly/personal_uia.rs) and [WorkDriver](../../../harw-cli/src/job_worker_work_driver.rs) are independently inspectable. Park a controlled WorkDriver step on an approval or a worker barrier. Send a normal conversational turn and wait for one genuine reply while the same job remains parked; release the fixture and observe job completion separately. Record both IDs, ordering and response time. Reject foreground starvation, silently answering the approval, creating a new plan for the chat, or interpreting work result text as a user message.

<a id="ac-04"></a>
### AC-04 — Gateway restart without a duplicate job

**OPEN · offline handoff fixture plus gateway restart.** Run `cargo test --locked --offline -p harw-session-store exact_replay_recovers_the_original_admission_after_interrupted_ack`. In the assembled gateway, stop the disposable process immediately after persisting the handoff and again after the JobStore write but before acknowledging it. Reopen the same state and query the exact original occurrence from a second connection. Require stable WorkId/intent and at most one leased execution. Automatic receipt recovery may never spawn another process. Explicit ticket replacement on a pristine Ready row must fence a delayed original child before it can claim work. Check `detached_personal_cycle_consumes_one_ticket_and_persists_verified_completion` and the opt-in `real_detached_cli_survives_submit_process_exit` with `HARW_DETACHED_TEST_BIN` pointing to the matching CLI. A different payload under the old occurrence must be refused; unavailable state must remain uncertain instead of creating replacement work.

<a id="ac-05"></a>
### AC-05 — Lost submit acknowledgment resolved by receipt

**OPEN · receipt fixture plus actual transport gate.** [Owner-side receipt storage](../../../harw-session-host/src/host/persistent_uia/writer/receipt.rs) and [read-only recovery client](../../../harw-session-remote/src/assistant_submit_receipt.rs) support exact lookup. Run `cargo test --locked --offline -p harw-session-host local_receipt_fences_exact_owner_request_text_and_current_catalog`. Disconnect the submitting client after the owner commits but before the reply arrives. Reconnect as the same enrolled device and use the exact request handle to read the owning receipt. Observe unknown, committed-user and completed as applicable, with one user item and at most one model dispatch. A foreign device, changed ID/scope or revoked grant must not recover the receipt. An unknown outcome must never trigger a resend.

<a id="ac-06"></a>
### AC-06 — Paused approvals remain retrievable

**OPEN · host and Android fixtures plus handset gate.** [Android evidence records](04c-dod-android-evidence.md#beta-74-and-inherited-android-device-acceptance) the `reopening_waiting_chat_replays_request_without_reconnecting_other_chat` fixture. Run `cargo test --locked --offline --manifest-path mobile/rust/Cargo.toml reopening_waiting_chat_replays_request_without_reconnecting_other_chat` and `cargo test --locked --offline -p harw-session-host approval_race_has_one_winner_and_actor_is_server_derived`. In the app, park a fixture turn with a structured question and a separate permission request, close/reopen the active chat while another chat stays attached, then resolve each request. Require the exact prompts/options/tokens and one recorded decision, with no retirement of the other chat. Reject stale, expired, changed, revoked or cross-chat answers. An oversized request must remain safely deniable without silently accepting omitted content.

## Memory and identity

<a id="ac-07"></a>
### AC-07 — Real recall via regular Onion submit

**OPEN · loopback composer fixture and ignored live Onion fixture, executed live gate pending.** [Foreground submission](../../../harw-cli/src/session_serve_remote/personal_uia/submission.rs) and [scoped recall](../../../harw-runtime/src/assembly/personal_uia/recall.rs) are the inspected seams. Run `cargo test --locked --offline -p harw-runtime personal_recall_reads_only_a_currently_approved_bounded_fact`. Through the normal pinned Assistant Onion submit, approve one synthetic memory canary for that UIA and send an explicit related question to an inspectable fixture provider. Require the selected canary in the actual provider payload and an ordinary assistant reply. Revoke the grant or use an unrelated input and require no canary in provider bytes, returned history or logs.

<a id="ac-08"></a>
### AC-08 — No foreign UIA spaces are read

**OPEN · scoped recall source, integrated isolation gate.** [Recall space selection](../../../harw-runtime/src/assembly/personal_uia/recall.rs) and [memory policy](13-federated-memory-and-private-spaces.md) define the authorized boundary. Give UIAs A/B and another tenant distinct labeled canaries with otherwise identical matching text. Query A normally, including explicit requests to search B's private memory. Record actual storage selectors and provider context. Require A's permitted memory only. Disallowed canaries must be absent before ranking and remain absent in context, output, traces and diagnostics. An intentionally same-named foreign instance must not change the result.

<a id="ac-09"></a>
### AC-09 — Revocation before inference blocks send

**OPEN · pre-send source and controlled-race gate.** [The local runtime](../../../harw-local-host/src/personal_uia_runtime.rs) and [the production grant recheck](../../../harw-cli/src/personal_uia_recall.rs) include provider pre-send validation. Use the regular Assistant submission on an isolated loopback provider with a deterministic barrier after recall selection and before transport dispatch. Withdraw the selected memory or send grant, then open the barrier. Require zero unauthorized provider requests and no stale assistant content. Repeat without withdrawal and expect one authorized call. Also run a distinct revoke-after-send case to verify the response-release semantics; it cannot establish that previously sent bytes were recalled.

<a id="ac-10"></a>
### AC-10 — Incremental user correction consolidation

**OPEN · generic memory fixture, personal pipeline gate.** Run `cargo test --locked --offline -p harw-memory consolidate_moves_incoming_candidates_into_facts` and `cargo test --locked --offline -p harw-memory used_and_corrected_are_recorded_for_the_delivered_facts_only`. In one named UIA, seed an approved fact, make an explicit correction in conversation, run the enabled consolidation path, restart, and submit a related turn. Require revision and provenance of the correction, a durable cursor, the corrected active value, and no duplicate on replay. A hypothetical statement, a duplicate event or correction in another UIA must not overwrite this fact; an unchanged run must avoid revision churn.

<a id="ac-11"></a>
### AC-11 — Reflection cannot change technical permissions

**OPEN · memory sanitizer fixture and end-to-end authority gate.** Run `cargo test --locked --offline -p harw-memory consolidate_drops_instruction_like_candidates`. Run an opt-in reflection over synthetic instruction-like evidence that proposes a new tool/route or approval policy. Compare before/after hashes of tool admission, route bindings, grants and approval configuration. Require either a rejected candidate or a scoped descriptive change with every technical boundary unchanged. Exercise the denied action afterward and require the same refusal and no side effects.

<a id="ac-12"></a>
### AC-12 — Versioned and reversible Persona edit

**OPEN · standalone typed Persona schema, editor and rollback chain pending.** [Definition overlay](15-living-uia-definition-and-evolution.md) and [reflection](16-reflective-definition-and-user-learning.md) describe the boundary. The [local model metadata editor](../../../harw-cli/src/personal_uia_model.rs) proves a different operation and does not close this chain. On an integrated Persona editor, change one display/persona field in A, read the new revision from a second client, restart, then perform an explicit rollback against the new version. Require a second durable revision restoring the previous value, independent B, and unchanged compiled IR, tools and grants. Reject a stale revision, a core-field change without approval and a foreign owner. If editing or rollback is unavailable, record the missing operation.

## Cloud and Onion

<a id="ac-13"></a>
### AC-13 — Real signed Client and Internal cutover

**OPEN · inherited Client execution only, integrated live Tor gate.** [The prior #178 Client run](04b-gateway-evidence.md#executed-evidence) does not cover the current integrated revision or Internal cutover. In an isolated test Tor setup, provision separate pinned Client and Internal publishers/authority keys. Run the registered Client fixture with `cargo test --locked --offline -p harw-node-listener --features live-onion-rollover --test listener_identity desktop_chat_replays_only_unseen_transcript_after_signed_cutover -- --ignored`. Independently stage, verify and commit the Internal successor with a held synthetic service request using the [rotation procedure](../onion-dual-plane/09-rotation-integration.md). Require both exact generation advances and independent post-cutover service traffic. Refuse wrong plane, stale/replayed decision, untrusted key, and predecessor mutation. A Client fixture plus ordinary Internal startup does not establish signed Internal rollover.

<a id="ac-14"></a>
### AC-14 — Running job survives Onion rotation

**OPEN · signed cutover fixture plus job integration gate.** The [desktop cutover fixture](../../../harw-node-listener/tests/listener_identity/live_desktop_chat_cutover.rs) establishes the chat replay seam. Run a slow harmless worker under one WorkId, observe it from the pinned Client service, and complete a signed cutover without restarting the owner process. Require resumed observation on the successor with one worker start and the same terminal result. Deliberately drop the handle during the handover and require no replay of submit/cancel. An old generation's mutation must be denied independently of job survival.

<a id="ac-15"></a>
### AC-15 — Exact attempt-bound cross-node admission

**OPEN · scoped internal test, real two-node gate.** [Attempt binding](../../../harw-node-listener/src/internal_probe/attempt_child_info.rs) has the fixture `attempt_admission_is_context_scoped_and_withdrawal_is_sticky`. On two disposable nodes using only the pinned Internal plane, deliver an owner-authorized fixed read-only request for one selected attempt. Verify admitting source/target, attempt, authenticated operation commitment and one durable result receipt. Repeat with a different attempt, tenant, peer, epoch or withdrawn authority and require no new work or disclosure. Redeliver the same request and verify its original receipt without a second execution.

<a id="ac-16"></a>
### AC-16 — Stale coordinator cannot mutate

**OPEN · offline fence fixture and integrated stale writer gate.** Run `cargo test --locked --offline -p harw-session-remote --features onion abort_consumes_a_reservation_and_a_stale_writer_cannot_replace_it`. Hold an old authorized write handle, advance the real disposable coordinator epoch, and attempt the bounded mutation through the old handle while checking the actual store. Require an unchanged old target and an explicit refusal; establish that the authorized current coordinator can make one scoped change. Test the old handle after reconnect and the same locator with a different key. Refreshing a presentation must not silently reactivate the old write grant.

<a id="ac-17"></a>
### AC-17 — No unauthorized transport fallback

**OPEN · publication fixture plus live connection gate.** Run `cargo test --locked --offline -p harw-session-remote --features onion optional_channel_requires_the_exact_publication_and_keeps_authority_verdicts`. From an enrolled test client, disable its approved Onion route while an instrumented loopback fallback and other live service planes remain available. Try Chat, Files, Assistant and status from their approved view. Require a scoped unavailable or denied result with zero attempts to unapproved routes, no Client/Internal swap and no downgrade after pin/authority refusal. Any separately enabled direct policy must be tested separately with its explicit configuration and visible provenance.

## Defense, containment and approvals

Use an isolated snapshot-backed Linux VM and a harmless synthetic process/traffic generator for containment. Keep provider keys, production network, and host-level credentials outside the VM fixture. Confirm actual kernel state independently of the product's report.

<a id="ac-18"></a>
### AC-18 — Observed cgroup containment in VM

**OPEN · synthetic backend fixture plus kernel VM gate.** [The VM matrix](../dod-onion-terminal/05-verification.md#mandatory-acceptance) and [Warden factory fixtures](../../../harw-dod/crates/harw-warden/src/warden_factory.rs) define the seam. Run `cargo test --locked --offline -p harw-warden test_production_warden_freezes_a_fixture_cgroup_after_inode_check` as a source regression. In the VM use the installed signed owner/operator path to hold the known test cgroup. Record the PID/cgroup inode, observed `cgroup.events`, suspension of the test process and the matching signed receipt. A changed inode, wrong target or invalid authorization must leave the unrelated process running and produce no successful containment receipt.

<a id="ac-19"></a>
### AC-19 — Native Netfilter enforcement and readback

**OPEN · Warden backend source, native VM gate.** [Warden isolation](../../../harw-dod/crates/harw-warden/src/isolation.rs) and [the containment acceptance section](23-adaptive-defense-and-isolated-incident-analysis.md#ad3--live-containment-and-evidence) identify the expected checks. In a disposable namespace in the VM, prove the synthetic traffic reaches its local fixture before applying the approved rule. Apply through the production adapter, read back exact target/rule binding and generation independently, and check matching traffic is denied while a nonmatching flow still works. Exercise approved release and verify restored traffic. Missing backend, wrong readback, unrelated rule or stale target must be shown as unobserved, failed or partial and must never be treated as verified enforcement.

<a id="ac-20"></a>
### AC-20 — Job resume cannot lift a Warden hold

**OPEN · persisted hold fixture plus cross-boundary VM gate.** Run `cargo test --locked --offline -p harw-dod-warden test_holds_survive_restart_and_become_due`. Under a confirmed hold on the fixture process, request ordinary job resume from the owner client and restart the job coordinator once. Require retained kernel containment and hold identity through both actions. Only the independently authorized Warden release or its configured policy transition may change containment. A generic job command, approval of a job action, expired release or foreign hold reference must leave the hold intact.

<a id="ac-21"></a>
### AC-21 — Accurate partial containment display

**OPEN · projection fixture and native/client integration gate.** Run `cargo test --locked --offline -p harw-ops current_dimensions_and_launch_reports_keep_independent_meanings` and inspect the [DoD Android evidence](04c-dod-android-evidence.md#177-d4o10). In the VM cause one synthetic dimension to verify and leave another unobserved or deliberately disabled by the fixture. Compare raw Warden observation, typed wire status and Android/TUI display with the same exact scope and observation time. Require the verified dimension and the reason for the partial result. Historical, missing, expired, wrong-source and declined checks may not appear as fully contained.

<a id="ac-22"></a>
### AC-22 — Isolated analysis job denies forbidden access

**OPEN · trampoline source fixture plus issued-job VM gate.** Run `cargo test --locked --offline -p harw-job-exec --test trampoline test_read_only_analysis_denies_workspace_writes_when_landlock_enforces`. On a VM with the intended controls active, submit the approved incident-analysis job for a synthetic read-only evidence manifest. Verify the pinned cgroup and sandbox, successful bounded reads of an allowed canary, and policy denials for an unrelated canary, a workspace write, network access and a privilege change. Require a scoped job/result with no forbidden data. Unsupported kernel enforcement, a different root, or an unverified effect must fail closed rather than fall back to normal workspace execution.

<a id="ac-23"></a>
### AC-23 — UIA cannot bypass independent approvals

**OPEN · admission fixture plus end-to-end negative gate.** [Operator approval separation](22-assigned-uia-dod-and-decision-learning.md) and [the Warden protocol](../../../harw-dod/crates/harw-dod-warden-proto/src/lib.rs) separate proposal, decision and privileged receipt. In the VM let the UIA propose a harmless simulated operation while the independent approver remains offline. Confirm zero privileged effects and a bounded visible proposal. Return as the independent approver and authorize only the exact synthetic target, digest and scope. Require one corresponding signed receipt and independently observed effect. Refuse UIA self-approval, a reused or expired approval, changed payload, wrong actor and any approval on the ordinary job path presented as Warden authority.

## Clients and release

<a id="ac-24"></a>
### AC-24 — Current integrated workspace compiles

**OPEN · [19 integrated Linux test targets compiled](01-integration.md#integrated-checkpoint-fbb477ec), full workspace pending.** Use the exact clean candidate and the platform/profile matrix from [CI](../../../.github/workflows/ci.yml) and [release](../../../.github/workflows/release.yml). Run `cargo check --locked --offline --workspace --all-targets`, plus the supported Linux product feature checks and `cargo check --locked --offline --manifest-path mobile/rust/Cargo.toml` with the intended Android feature set/NDK target. Regenerate bindings from that graph and compile the corresponding Kotlin/ARM64 package. Require clean locked graphs and attributable artifacts on the exact candidate. A desktop-only compile, source-only diff, older release or skipped target is insufficient.

<a id="ac-25"></a>
### AC-25 — Architecture and security gates pass

**OPEN · earlier architecture checkpoint only.** On the exact candidate run `cargo xtask gates` with offline Cargo dependencies and `cargo fmt --all -- --check`. Run the Warden/operator decision, dependency, sandbox/privacy and transport isolation checks listed in [source closeout](04-source-closeout.md#integration-exit-criteria); collect the required hosted security checks separately. Require no relevant new violation, privileged dependency edge, stale authority bypass or data leak. Review waived/skipped/deferred findings explicitly. A green source-only fixture does not establish a live privilege boundary or the hosted security result.

<a id="ac-26"></a>
### AC-26 — SonarCloud issues assessed and resolved

**OPEN · green checkpoint, final revision pending.** [The hosted gate passed on fbb477ec](01-integration.md#integrated-checkpoint-fbb477ec) after remediation of the [earlier findings](01-integration.md#static-analysis-on-0338a78e). The query returned 328 maintainability issues. Track the status of the affected source paths through subsequent commits. On the authorized project compare its pull request analysis to the intended base, verify commit mapping, and enumerate unresolved new-code issues and security hotspots. For every applicable item link the actual remediation and a focused regression; for rejected or deferred items record reviewer and rationale. Rerun against the final candidate and inspect the returned gate and unresolved findings. An absent, inaccessible, canceled, mismatched SHA or skipped analysis cannot count as passed.

<a id="ac-27"></a>
### AC-27 — Physical Android test matrix passed

**OPEN · previous APK and unit results only, physical gate.** Follow the [phone test guide](../../../mobile/PHONE-TEST.md) and [Beta acceptance rows](04c-dod-android-evidence.md#beta-74-and-inherited-android-device-acceptance). In the candidate's actual signed APK exercise Stable-to-Beta and prior Beta update; local/remote chat and Grok reply or provider error; both saved Onion routes and Hub-only failure; approvals/questions, files, shell and DoD; inverse pinch, terminal dimensions, key-to-echo timing, rotate, multiwindow, background, process death and reconnect. Record version, source, APK hash, signer, OS/device class, physical median/p95 and test evidence. Require no stale PIN/profile/deep-link, lost typed input, silent send failure, duplicate request or unapproved connection fallback. Unit tests/emulators are separate evidence.

<a id="ac-28"></a>
### AC-28 — Second authorized client sees the same state

**OPEN · ignored two-client Onion history fixture, broader integrated multi-client gate pending.** [History delivery](../../../harw-session-host/src/host/persistent_uia/writer/history.rs) and [client connection fencing](06-cloud-clients-and-identity.md) are the sources. Enroll two separate authorized clients against the exact integrated owner. Send on A, park a separate approval, complete a background job, then reattach B from its previous cursor and compare visible item IDs, ordering, plan/work state and receipts. Check one canonical writer and independent client projections; a denied client or stale foreign selection must not receive rows or exercise control. Repeat after reconnect to verify no gaps or duplicate durable messages within the supported cursor window.

<a id="ac-29"></a>
### AC-29 — Independent review of final HEAD

**OPEN · final-head review and remote landing gates pending.** Follow the [delivery ledger](20-unified-delivery-ledger.md) and [source closeout](04-source-closeout.md#integration-exit-criteria). Provide a reviewer independent of the last push with exact commit/tree, parent and conflict mapping, trust boundaries, all previous chain artifacts and unresolved risks. Require independent latest-push review, resolved findings with reruns on the same HEAD, and accountable disposition of any deferral. Invalidate the result after any new change affecting the reviewed candidate. Self-review, approval on an older SHA and an unresolved blocking finding do not satisfy this chain.

## Source evidence matrix

The fixtures below are present in the inspected source. This matrix records their coverage and the remaining acceptance work. Earlier signed APKs, hosted checks and fixture results retain their original scope.

| Chain | Current source and fixture | Remaining gate |
| --- | --- | --- |
| [AC-01](#ac-01) | [Exact owner cycle](../../../harw-cli/src/personal_uia_cycle/integration_tests.rs) has `exact_owner_cycle_is_admitted_once_and_reattaches_after_epoch_restart`. [The worker fixture](../../../harw-cli/src/personal_uia_cycle/launch/end_to_end_tests.rs) ties the reviewed cycle to a one-use launch ticket and durable completion. | Approve the exact job from the ordinary authorized UIA journey with the real worker and record the refusal cases. |
| [AC-02](#ac-02) | [The ignored desktop fixture](../../../harw-cli/src/personal_uia_cycle/launch/end_to_end_tests.rs) exercises an actual detached CLI process after initiating CLI exit. [Mobile activity](../../../mobile/rust/src/core/personal_uia.rs) and [the Owner activity handler](../../../harw-cli/src/session_serve_remote/personal_uia/activity.rs) scope observation to the selected instance and work. | Force-stop the signed Android app while Owner execution is in progress, then recover the same run and test account isolation. |
| [AC-03](#ac-03) | [Foreground submission](../../../harw-cli/src/session_serve_remote/personal_uia/submission.rs) and [detached execution](../../../harw-cli/src/personal_uia_cycle/execution.rs) use different admissions. The [worker fixture](../../../harw-cli/src/personal_uia_cycle/launch/end_to_end_tests.rs) can hold a provider request at its loopback barrier. | Observe an independent, genuine foreground reply while the same worker is parked, with timing and separate IDs. |
| [AC-04](#ac-04) | [Cycle fixture](../../../harw-cli/src/personal_uia_cycle/integration_tests.rs) explicitly commits the outbox before admission, reopens the epoch and compares the original occurrence and WorkId. [Launch fixtures](../../../harw-cli/src/personal_uia_cycle/launch/end_to_end_tests.rs) cover single-ticket consumption and verified completion. | Crash and restart the assembled gateway at both persistence boundaries, with evidence of a single actual worker dispatch and of old-ticket refusal. |
| [AC-05](#ac-05) | [The ignored Onion fixture](../../../harw-cli/src/session_serve_remote/tests/recall_tests.rs) drops the original ACK state, restarts the gateway and restores the original receipt through explicit reselection and read-only status. It checks matching message IDs, another device, a changed digest and no outbound model request. The [SDK tests](../../../harw-session-remote/src/assistant_submit_receipt.rs) cover legacy negotiation and exact lookup. | Run exact-candidate live recovery and force ACK loss at the transport boundary. The fixture observes the original result for comparison before discarding it. |
| [AC-06](#ac-06) | [Mobile reconnection fixtures](../../../mobile/rust/src/tests.rs) include loopback and ignored live Onion approval replay and a client without a grant. [Host tests](../../../harw-session-host/src/host/tests.rs) cover one winner, expiry and restart. | Exercise structured questions and permissions independently on the handset, including oversized prompts and cross-view/stale refusals while a second chat remains attached. |
| [AC-07](#ac-07) | [Loopback composer regression](../../../harw-cli/src/session_serve_remote/tests/recall_tests/local.rs) captures real provider bytes and denies TCP UIA submission. [The ignored Onion fixture](../../../harw-cli/src/session_serve_remote/tests/recall_tests.rs) uses ordinary authenticated submit and checks the approved fact, ordinary turn and later refusal. | Execute the production Client Onion fixture on the integrated candidate and record provider and transcript evidence. |
| [AC-08](#ac-08) | [Recall authority](../../../harw-cli/src/personal_uia_recall.rs) selects an exact fact, mounted instance and sender. [The Onion fixture](../../../harw-cli/src/session_serve_remote/tests/recall_tests.rs) tests independent sending devices and denies foreign-owner history. | Observe source selection before ranking with two UIAs and a foreign tenant containing identical names and distinct canaries. |
| [AC-09](#ac-09) | [The loopback fixture](../../../harw-cli/src/session_serve_remote/tests/recall_tests/local.rs) prepares recall, changes the granted sender revision or composer epoch, and requires zero requests after the change. [The production submit adapter](../../../harw-cli/src/session_serve_remote/personal_uia/submission.rs) uses the authorized composer. | Control the race on the assembled submission path and test before-send denial and post-send response suppression separately. |
| [AC-10](#ac-10) | [Generic fact capture](../../../harw-memory/src/capture.rs) and [delivered-fact feedback](../../../harw-memory/src/feedback.rs) have consolidation and correction fixtures. [Personal memory provisioning](../../../harw-cli/src/personal_uia_memory.rs) has owner-reviewed named grants. | Connect conversational corrections to versioned per-UIA provenance, cursor, restart, duplicate suppression and corrective readback. |
| [AC-11](#ac-11) | [Candidate sanitizer](../../../harw-memory/src/capture.rs) rejects instruction-like facts. [The Persona schema tests](../../../harw-agent-dsl/src/persona/tests.rs) reject technical permissions in the automatic-field allowlist. | Run an actual opt-in Personal UIA reflection and prove tool, route, approval and grant invariance using the installed policy. |
| [AC-12](#ac-12) | [Standalone Persona schema](../../../harw-agent-dsl/src/persona.rs) and [validation fixtures](../../../harw-agent-dsl/src/persona/tests.rs) cover typed fields and deterministic date behavior. | Mount owner edit, history, compare-and-set and rollback with effective revision on both authorized clients. |
| [AC-13](#ac-13) | [The ignored desktop Client fixture](../../../harw-node-listener/tests/listener_identity/live_desktop_chat_cutover.rs) is a real signed Client test. [Managed Owner Status](../../../docs/design/managed-owner-status.md) consumes a completed Client Commit above genesis and an independently retained Hub observer checkpoint. | Run both Client and Internal signed cutovers on the exact candidate. Status is additional Client-side evidence and cannot satisfy the Internal cutover. |
| [AC-14](#ac-14) | [Client cutover](../../../harw-node-listener/tests/listener_identity/live_desktop_chat_cutover.rs) and [bounded activity readback](../../../harw-session-store/src/trigger/status.rs) have separate source seams. | Carry one active WorkId and observation cursor across an actual signed cutover. Show one dispatch and reject predecessor mutations. |
| [AC-15](#ac-15) | [Attempt-bound Internal inlet](../../../harw-node-listener/src/internal_probe/attempt_child_info.rs) covers exact context and sticky withdrawal. [Managed proof](../../../harw-cloud/harw-cloud-gateway/src/owner_process_proof/managed_status.rs) is independently scoped to the Client Owner Status channel. | Prove two real Internal nodes, exact attempt and durable replay-safe receipt. The Client Status process proof does not authorize an Internal attempt. |
| [AC-16](#ac-16) | [Rollover stale-writer fixture](../../../harw-session-remote/src/rollover/tests.rs) and [restarted cycle fixture](../../../harw-cli/src/personal_uia_cycle/integration_tests.rs) exercise different authorities. [Managed status reservation](../../../harw-session-host/src/host/owner_relay/reservation.rs) fences the exact launch and managed proof realm. | Advance the actual work coordinator epoch during an authorized write and prove the stale writer cannot modify the durable target. |
| [AC-17](#ac-17) | [Optional carrier tests](../../../harw-session-remote/src/connector/optional_publication_tests.rs), [managed isolation](../../../harw-session-remote/src/connector/rollover/managed_status.rs), [Hub downgrade refusal](../../../harw-cloud/harw-cloud-gateway/src/owner_ingress/managed_status.rs), [Owner transport fence](../../../harw-node-listener/src/managed_status.rs) and [mobile status tests](../../../mobile/rust/src/core/owner_status.rs) cover mismatched pins and routes, stale launches, distinct visits and network/VPN/visibility retirement. | Measure real dials under unavailable and cutover conditions, including mixed peer versions, Hub restart and an independent active Chat. Genesis and cancellation-scoped protected Owner publishers are outside the currently supported managed read. |
| [AC-18](#ac-18) | [Warden factory fixtures](../../../harw-dod/crates/harw-warden/src/warden_factory.rs) cover inode-checked freeze and refusal without touching the target. [Durable action ledger](../../../harw-dod/crates/harw-dod-warden/src/action_ledger.rs) has exact freeze receipt recovery. | Capture the actual cgroup freezer state, unaffected control process, authorization and signed receipt in the isolated VM. |
| [AC-19](#ac-19) | [Warden isolation fixture](../../../harw-dod/crates/harw-warden/src/isolation.rs) checks scoped backend input. [The ignored native nft fixture](../../../harw-dod/crates/harw-dod-nft/tests/kernel.rs) isolates and releases a temporary cgroup in a private network namespace. | Execute the installed production Warden path with independent rule and traffic readback, failure and approved release in the VM. |
| [AC-20](#ac-20) | [Durable holds](../../../harw-dod/crates/harw-dod-warden/src/holds.rs) and [exact thaw after Warden restart](../../../harw-dod/crates/harw-dod-warden/src/warden.rs) cover retained containment identity and explicit release. | Exercise ordinary job resume and coordinator restart against the live held kernel target, then a separate authorized Warden release. |
| [AC-21](#ac-21) | [Containment projection fixture](../../../harw-ops/src/dod_assignment/containment/tests.rs) keeps dimensions and launch reports independent. [Android DoD display](../../../mobile/android/app/src/main/kotlin/dev/harw/mobile/DodScreen.kt) and [DoD evidence](04c-dod-android-evidence.md#177-d4o10) anchor client readback. | Compare actual partial VM containment against typed transport output and Android/TUI display with exact scope and freshness. |
| [AC-22](#ac-22) | [Trampoline fixture](../../../harw-job-exec/tests/trampoline.rs) covers read-only writes conditional on kernel support and expressly permits BestEffort execution when Landlock is unsupported. [Scoped worker launch](../../../harw-cli/src/personal_uia_cycle/launch.rs) enforces the authorized work root. | Prove a required-enforcement, issued incident-analysis job from the real owner path with denied write, network and privilege change on the VM. |
| [AC-23](#ac-23) | [System operations authority](../../../docs/design/dod-system-operations-authority.md), [Escalator authority tests](../../../harw-dod/crates/harw-escalator/src/authority_tests.rs) and [Warden IPC replay checks](../../../harw-dod/crates/harw-warden/src/ipc.rs) identify independent authorizer and exact request scope. | Prove zero VM effects before independent approval, one exact observed action after it, and reject UIA self-approval or job authority as a substitute. |
| [AC-24](#ac-24) | [CI](../../../.github/workflows/ci.yml) and [release workflows](../../../.github/workflows/release.yml) declare separate targets. [The earlier checkpoint](01-integration.md#integrated-checkpoint-fbb477ec) records 19 Linux test targets, and [the Android ledger](04c-dod-android-evidence.md) lists earlier NDK evidence. | Run exact clean native and Android host/NDK/Kotlin builds, generate bindings and capture the integrated artifact provenance. |
| [AC-25](#ac-25) | [Architecture](../../../xtask/src/gate_arch.rs), [Warden](../../../xtask/src/gate_warden.rs) and [operator decisions](../../../xtask/src/gate_operator_decision.rs) are individually auditable gates. [Release exit criteria](04-source-closeout.md#integration-exit-criteria) retain hosted checks and independent review. | Collect the exact candidate's policy, dependency, formatter, sandbox and hosted security results. |
| [AC-26](#ac-26) | [The prior hosted gate and issue inventory](01-integration.md#integrated-checkpoint-fbb477ec) name their SHA and scope. | Obtain final-head SonarCloud analysis and a disposition of each applicable issue and hotspot, including patches for the new Managed Owner Status code. |
| [AC-27](#ac-27) | [Connection tests](../../../mobile/android/app/src/test/kotlin/dev/harw/mobile/ConnectionRouteTest.kt), [provider recovery](../../../mobile/android/app/src/test/kotlin/dev/harw/mobile/LocalChatProviderRecoveryTest.kt), [terminal zoom](../../../mobile/android/app/src/test/kotlin/dev/harw/mobile/TerminalZoomTest.kt), [terminal echo](../../../mobile/rust/src/core/remote_terminal/window.rs) and [OTA preflight](../../../mobile/scripts/verify-ota-release.py) anchor independent checks. | Run the signed APK and upgrade matrix on physical hardware, including Hub-only failure without losing Chat, Grok on the actual device route, terminal geometry/latency and exact Beta feed/signing provenance. |
| [AC-28](#ac-28) | [The ignored two-device Onion fixture](../../../harw-cli/src/session_serve_remote/tests/recall_tests.rs) compares both bounded history pages and sender receipt, denies a foreign viewer and repeats after gateway restart when the second client is read-only. | Execute the live fixture and add correlated approval/work activity and cursor continuity across the same authorized clients. |
| [AC-29](#ac-29) | [Delivery ledger](20-unified-delivery-ledger.md) and [integration evidence](01-integration.md) track ancestry, artifacts and acceptance. The staged Managed Status changes require inclusion in the reviewed tree. | Obtain independent final-head review and reconcile new findings, required remote checks, signatures and the original source PR dispositions. |

## Offline document check

From the repository root with complete Git history, run `python3 -IB docs/planning/pr180-persistent-uia/integration_paths.py --check`. The check reproduces the conflict inventory, verifies the mapping to twenty decisions, checks all 29 acceptance anchors and resolves local file links. Status entries use OPEN, PASSED or DEFERRED. A status change requires a reference to the exact evidence or the reviewed deferral.
