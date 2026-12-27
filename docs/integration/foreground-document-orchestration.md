# Foreground translation: IR, scopes and execution coordinator

## Contract

The WebView remains the browser/rendering authority. A user-triggered translation captures only already-loaded eligible public text; no crawler, no new website requests and no model access to WebView, credentials, DOM selectors, browser commands or private data. The typed design-language projection identifies each local source slot (document surface, visit, revision, semantic role, protected inline group, source digest). The model sees only the compact ordered semantic groups and literals. The original source mapping never leaves the local compiler.

A deterministic orchestrator is preferable to an extra model call: the compiler already knows group boundaries, section semantics and exact request budget. One ordinary document remains one translation task/request; if model context/output constraints require a split, create only the necessary independent scopes. Do not manufacture one request per node or one agent per label.

## Pipeline and ownership

1. **Capture / lower:** isolated renderer inventories the loaded document and produces typed slots. Line-break boundaries and protected inline spans remain in the renderer; no reconstructed HTML or executable replacement.
2. **Plan:** `harw-frontend-ir::document::compile_document` partitions contiguous groups using explicit model metadata or conservative bounds. Exact input/output estimate, model role and total request count are reviewed once. Scope index/range is local, immutable, disjoint, and never an input token.
3. **Dispatch:** `DocumentExecution` is the pure in-process translation graph. It admits a bounded number of independent tasks, each with a single immutable budget batch. On-device local API workers share one admitted backend and one Tokio runtime: the same provider-wide concurrency limit, provider/model rate-limit buckets, cancellation tree and total deadline apply. Existing Harwness `ProviderBudgetRegistry` and `ExactRequestAdmission` enforce per-effect dispatch. An ordinary one-task document does not spin up other agents. The external authenticated account remains serialized until its owner actually supplies an approved concurrency budget; no invented external limits or duplicate account connection.
4. **Join:** results can finish in any order. The coordinator accepts a task only once, against its exact graph and frozen source snapshot; validates count, type and literal safety; orders by native scope. Invalid, foreign, stale, duplicate or interrupted receipt revokes the whole candidate and stops undispatched work. Already issued requests may incur usage; no blind retries. No worker ever writes individual DOM nodes.
5. **Compile / commit:** only the complete ordered vector passes the shared IR compiler. The owning renderer rechecks the exact source identities and current user authority, then applies one atomic patch (or none). Restore uses captured original text, not a second model call. New navigation, real source mutation, privacy change or ownership loss revokes the graph; cosmetic presentation changes do not authorize any extra literals.
6. **Observability:** expose reviewed number of calls, concurrency width, pending/running/completed tasks, distinct failure phase, reported/unknown usage, source coverage and one final result. No private text or credentials in logs, durable global memory or UI job events.

## Existing Harwness execution integration

For a genuinely paired or remote owner job, use `harw-app-adapter::private_job::JobPlan` (Purpose::TranslationOnly, ordered PieceRef, graph revision, exact role resolution stamps, retention/permission and deadline) plus StageRequest/Reservation/StageResult through the existing authenticated host worker and Job/WorkDriver/Cycle infrastructure. `harw-cli/app-adapter-worker::Stage::review_commitment` seals user-reviewed ordered pieces and budget/role. Do not treat the local `DocumentExecution` schedule as an authenticated remote grant, invent a second durable scheduler, or grant the orchestrator direct provider/renderer execution rights. Map each admitted translation scope to existing Role::Translate, retain exact operation/claim/reservation and deliver typed results, with one owner-controlled final render patch.

Optional role-specific calls (ResolveTerms, ExtractRelations/continuity, VerifySeam, Retrieve) must use an explicit configured role with actual authenticated owner/budget, frozen scope and dependency stamps; they may run concurrently only when independent. Deterministic validation is always on. Extra AI verification/terminology calls are not a hidden default multiplier. If a user-approved glossary is already available, freeze only necessary bounded context; no cross-work reuse or guesswork. Chat is a separate role and does not receive browser content or translation context by default.

### Agents-as-tools topology

The existing `harw-app-adapter/harw-host/src/lib.rs` declares `private_translate` via `#[operation(... agent_tool(child="private_translator", authority="reduce_to_projection_only", budget="4k_tokens,0_tool_calls,30s"))]`. Its exported host preflight currently returns Unsupported after checking the claim, so a descriptor or successful preflight is **not proof** of production managed-agent dispatch. Wire the eventual authenticated effect through the existing `AgentToolAdapter` / managed worker rather than exposing a general model-call endpoint.

- **Context preservation / boundaries**: freeze inline and paragraph groups deterministically; optional narrow read-only context tool returns only the previous/next authorized IR group (never a new page load or general browsing).
- **Terminology / relationships**: an optional separately budgeted ResolveTerms or ExtractRelations child sees only the approved scope and bounded glossary. Publish an immutable typed fact proposal; a translation child gets the resulting approved context snapshot, not another agent's mutable scratch state.
- **Translate**: exact role-resolved model, one scope, no tool/write/credential authority; all independent planned batches can execute within the admitted provider cap. No hidden helper model calls in the one-shot on-device path.
- **Verify seam**: deterministic identity, count, source digest, order and plain-text validation always; optional separately budgeted VerifySeam AgentTool can compare adjacent candidate groups or reject a semantic mismatch, without patching the source or silently purchasing retries.
- **Commit**: owner collects receipts by scope identity, not arrival order. Only the owner renderer performs the final atomic write. Rejected/uncertain operations are not automatically repeated.

This separates parallel document segments from parallel specialist tools. A runtime may schedule independent context/terminology stages ahead of dependent translation, but the coordinator must show all planned model calls and enforce the single approved total budget. Do not translate each literal separately or force a specialist invocation when no additional issue exists.

## Required proof

- Normal 80-slot synthetic page: one request, one task, one atomic patch. No additional origin HTTP.
- Multi-batch fixture across a known context budget: out-of-order task completions merge by typed native range, provider/model cap is honored, no duplicated calls or per-node sends; test observed concurrency rather than simply counting tasks.
- Actual changed source, navigation, cancelled or stale provider/account assignment: no further dispatch and no render candidate. Failed task, malformed vector, cross-plan receipt, duplicate completion: fail closed, no partial write or automatic retry.
- External owner: same compiler and exact output mapping, deliberately serial unless verified account capacity is available. Tests must distinguish synthetic compiler/API evidence from live provider/device acceptance.
- No new application release until integrated Browser stabilization gates are met.
