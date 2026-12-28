# Session training trajectory contract

This standalone Rust consumer uses actual `harw-protocol::TurnEvent` and `harw-types` rather than a second transcript format or a model-driven logging pipeline. It extends the design of the opt-in closed-label research corpus (PR #205); it does not register a collector or replace the owner authorization, versioned dataset, split custody, erasure or staging mechanisms there. Default operation remains unchanged. No live session was opened, no model/service called and no private data exported by these tests.

## Flow

1. An explicit, revocable opt-in grant binds tenant, workspace, subject, session, dataset, recipient, consent generation, source revision and exact admitted registry digest. A durable, authenticated session owner must resolve and verify the source event slice and grant at both projection boundaries. This crate accepts that verified owner interface; test mocks do not constitute production enforcement.
2. Project a completed, failed or aborted turn using an immutable request ordinal. Paired tool completions can finish in any order. Duplicate, foreign, unknown or incomplete successful chains fail closed. Aborted/failed attempts preserve the number of uncompleted calls. The closed tool taxonomy and observed status are not proof of authorization or committed effects.
3. The default projection contains no message bodies, arguments, result values, raw provider blocks, streamed or raw reasoning, attachment references, node names, task text, IDs, timings or secrets. It does not derive explanations from hidden chain-of-thought. A separately authored, concise user-visible decision explanation can be added as an explicitly reviewed field. Actual admissions, execution receipts, readback and replay effects are separate evidence; the owner must verify them before labelling an effect `Verified`.
4. A trusted review service can supply reviewed redacted user requests, visible answers, decision summaries, arguments/results with exact local ordinals, and effect labels. The review receipt binds the entire payload to scope, turn, source revision and consent generation. Content source classification, rights and redaction must be independently checked by the owner; the enum alone cannot detect secrets or prove a text's origin. No automatic extraction or recirculation of protected/private content. A review does not grant tool authority or cross-session access.
5. Export returns bounded JSON bytes locally, after fresh authorization and review receipt verification. No sink, HF upload, training process, network or filesystem access is implemented. Production integration must put approved bytes into the existing owner-controlled corpus/snapshot path, use family-level splits, keep held-out data outside training, and enforce revocation and purge of derivatives. The owner must hold an authority fence across publication; the callbacks in this standalone consumer are not a transactional lock.

## Next production slice

- Attach a read-only projection adapter to the durable session/turn owner, only when session training opt-in is enabled. Never consume `ReasoningDelta`, `ReasoningItem.raw_content` or `OpaqueReasoning.blocks` for training; use explicitly reviewed public summaries or independently authored labels.
- Expose an owner UI with categories per session (intent, model/tool selection, argument assembly, observation, continuation, verification, correction, retrieval/ranking); default off, pause/withdraw, preview exact redacted payload, approve selected data and show dataset/model recipient. Per-purpose scope, no blanket harvesting of unrelated memories/books/audio/credentials. Preserve tool schema versions, actual dispatch/admission/replay receipts and family lineage in owner-only metadata.
- Link to PR #205's review/freeze/staging contract after expanding its current two closed label families. Add revocation propagation, authenticated source evidence and end-to-end owner tests. Run streaming capture out of the TUI/render path with a bounded queue and independent jobs; never block user output on research export.
- Begin with fictional tasks/replay fixtures and authorized human-labelled examples. Data quantity does not substitute for evidence, deduplication, train/held-out lineage isolation and blinded evaluations.

## Verification

`cargo test --locked --offline --manifest-path examples/harw-training-trajectory/Cargo.toml -- --test-threads=1` executed against Harwness `1c70f915392ff0d184f37e5ca141953384076e24`; five synthetic integration tests passed. The isolated lock carries 56 registered dependency packages at identical versions and checksums to the workspace lock (no registry updates). Initial fresh offline resolution encountered a yanked existing serde version; the subset lock preserves the reviewed workspace pin. This is a leaf contract, not production capture or collection approval.

Durable integration evidence: `harw-core/src/state_store.rs::save_background_result` writes `TurnItem` as `RecordKind::Item`, while `record_usage` writes a `UsageRound` as `RecordKind::Turn`. The live `AgentSession::emit(TurnEvent)` stream is not the same log. Therefore, a historical SessionStore reader must not invent `TurnStarted`, stable turn links or completed effects. Use `TranscriptStore::snapshot_reader`, `snapshot_is_current`, and `confirm_snapshot_durable` as the bounded snapshot authority, correlate against explicit owner turn/dispatch/JobStore receipts, mark incomplete historical chains instead of guessing, and append only a sanitized structured projection for future consented sessions at the authoritative event boundary. Do not copy raw reasoning from the item payload.

## Live runtime tap (opt-in mount)

`harw-core::training_capture` now provides a bounded metadata tap with private turn/call identifiers only. `AgentSession::set_training_event_tap` mounts a matching owner-supplied tap only while idle; replacing or detaching it revokes old emitter clones. The authoritative session FSM records turn start, the successful canonical user-message persistence path records its marker, and `LiveEmitter` passes only closed tool classes, tool observation outcomes, placements, assistant markers and terminal states. The training tap does not trigger provider streaming, copy arguments/outputs/message text/hidden reasoning or inherit to children. Unknown tools and bounded queue overflow invalidate capture instead of silently publishing gaps. The authenticated owner must still resolve active consent, source rights, exact live registry, receiver lifecycle and durable receipt evidence; a live terminal marker alone does not certify effects or a completed durable snapshot. No automatic mount, persistence, network call, training or real session extraction is performed. The four focused harw-core tests passed, including an actual synthetic tool-running turn without a UI observer, exact request/result ordering, session binding, queue overflow and stale-emitter revocation.

## Shared raw-free capture projection

The owner-local `harw_protocol::training::Shape` contract is now shared with the live tap. It deliberately has no Serde implementation for the shape carrying private IDs. `project_capture` pairs the exact already sanitized request/completion records directly, requires the authoritative persisted user marker and terminal, and calls the separate `CaptureAuthority::verify_capture` before and after projection. This requires the real owner to verify complete capture state and authenticated source/receipt binding, not merely permit a caller-constructed vector. Successful terminal with missing calls, duplicate/cross-turn records, missing user marker and denied authority are rejected; incomplete failed/aborted runs remain distinct. No effect is inferred from a successful tool outcome. The standalone consumer passed seven integration tests, the actual core capture path passed four focused tests, including the actual synthetic tool-running turn. Production opt-in, durable staging, independent source/effect review and encrypted export remain open.

### Owner-local consent fence

The core capture path now consumes one explicit, independently reviewed
consent generation per session through `ConsentLedger`. The binding covers
tenant/workspace/subject/session/dataset, source and consent revisions, exact
registry/recipient pins, fresh review receipt and a bounded monotonic lease.
The owner verifier receives the exact class map and duration at registration;
the stored map cannot be substituted at mount. Revocation, replacement,
expiry and ledger drop retire old clones and already queued rows. The
owner can recheck the full current binding and exact receiver under its
authority before consuming or publishing. The ledger remains default-off,
in-memory only, with no wire decoder and no implicit renewal, and is not
authentication or independent proof of source/effect receipts. Production
owner approval UI, persistent consent/audit state and encrypted reviewed
staging are still needed. The actual synthetic tool-running core turn now
uses the consent-ledger mount, and six focused core tests passed, including
exact binding, frozen classes, single mount, expired queued records and
revocation. No actual user session data was captured.

The local Workbench now has a dedicated `TrainingReview` effect rather than
a generic model tool. It derives subject, tenant, workspace and session from
the authenticated local human Owner context, binds exact dataset/source/
generation/registry/recipient, class map and duration to a fresh review
nonce and current Workbench revision, and records the distinct
`workbench.training-consent.v1` approval payload. Only the exact one-shot
approval under the same live owner and revision can register in
`ConsentLedger`, with independent source-rights revalidation at issuance
and decision. Model/maintainer, rejected, generic approval, swapped digest,
stale revision and withdrawn source evidence fail closed. Three focused
Workbench effect tests passed, including existing paired application review
regressions. A trusted presenter/source-owner implementation must still
call this local API; no automatic capture, persistent consent storage,
network route or real user session export has been enabled.

The live owner now has `ConsentLedger::next_closed_turn`: a bounded, nonserializable `ClosedCapture` can only be issued by consuming the exact mounted receiver. It rejects duplicate or cross-turn rows, missing user markers, unmatched or duplicate completions, a successful terminal with pending calls, queue gaps and mixed raw-drain/closed-consumption modes. A failed or aborted turn is explicitly distinct. `closed_shapes` rechecks the exact mounted generation, expiry and revocation. This is live metadata provenance only: the independent durable archive/source-rights/effect receipts and encrypted staging are still required before either review or export.

The successful-turn source reconciliation now binds a privately captured user ItemId and committed journal cursor at canonical persistence, accepted assistant ItemIds, exact tool names/IDs/classes and success/error outcomes, and the final committed cursor before compaction. The concrete durable TranscriptStateStore checks the same archive/thread and bounded contiguous record window, then confirms the pinned snapshot under the transcript writer lock. The synthetic runtime test rejects both a same-class tool-name substitution and a rewritten tool result. This proof is owner-local metadata provenance at the instant of verification; it does not attest raw text, hidden reasoning, tool placement, effects, source rights, or authorize export. Unsupported stores/missing anchors fail closed; encrypted review staging remains separate.

Owner-local `harw_ops::workbench::app_effect::training_stage::TrainingStageVault` now stages only ID-free metadata candidates from a real `ClosedCapture` after current authenticated human-owner consent, exact recipient pin, independent source rights, and the actual durable transcript reconciliation (rechecked before publication). It uses the existing strongest V3 per-record encrypted envelope and atomic no-clobber record store in an owner-private directory. Stable dataset/session/source/turn identity prevents restaging under renewed consent or a different recipient. No source text, message/call ID, tool name, hidden reasoning, placement or effect assertion is serialized into the staged payload. The actual synthetic runtime test verifies decryption contains only user/assistant/terminal markers, rejects duplicate staging, wrong key and revoked consent. This is private candidate staging only; durable reauthorization, retention/erasure, and a separately reviewed training/export path remain open. No user data or external upload is performed.
