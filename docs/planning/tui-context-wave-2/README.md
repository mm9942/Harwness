# TUI, session and context architecture — Wave 2

Status: implementation programme in draft PR #177. Baseline `f0a811f07ae7fb92653eacccd08673288588eb50` on feature/dod-onion-terminal, stacked on feature/onion-cloud-files (a6da2591); includes #174's module extraction. Independent #173/#175/#176 changes must not be presumed merged. Preserve the existing DoD/Onion programme in ../dod-onion-terminal.

## Objective

Reduce model input, redundant context generation, and surface-specific orchestration without reducing correctness, user control, authority enforcement, or replayability. Use the existing Rust crates and contracts before adding a crate. Optimize the whole vertical path, not just file length. Separate user intent, retrieved evidence, trusted instructions, and execution authority.

## Current anchors

- harw-tui/src/runtime_root.rs, gateway.rs, app/mod.rs: RuntimeAssembly mounts services; TUI borrows AgentSession, StateStore and ModelProvider and polls run_turn inside its own event loop.
- harw-session-driver/src/bridge.rs, harw-session-host/src/driver.rs, harw-protocol/src/session_port.rs, harw-local-host/src/lib.rs: hosted durable turn/attach/replay path already exists.
- harw-tui/src/session_controller.rs: pending mutations applied to live AgentSession at turn boundaries. Operations and local intercepts share user commands but not a single UI registry.
- harw-core/src/turn_loop/round_context/mod.rs: gather -> instructions -> tools -> delegation -> ModelRequest -> skill append -> preflight. Existing V1/V2 paths differ; V1's context field is not read by the HTTP wire builders. V2 has a typed ceiling, detail modes and omission reasons. Skill append currently spends from total remainder but reuses original section caps.
- harw-instructions/src/baseline.rs and workflow.rs: baseline repeats tool names/families and guidance; final tool surface is available in collect_tools and workflow_capabilities.
- harw-tui/src/mention.rs: text expansion up to 64 KiB/file, 256 KiB/turn and eight files; attached file text becomes UserMessage text. Background notices also append to the user turn.
- harw-context, harw-context-ledger, harw-lens, harw-memory, harw-knowledge, harw-plan-bridge, harw-activity: foundations already exist. Preserve their domain ownership.

## Work packages and order

| ID | Owner | Deliverable | Depends on |
|---|---|---|---|
| C01 | core/observe | Request accounting by part; redacted metrics and provider usage | — |
| C02 | core/runtime/provider | Typed context for every session with an admitted ceiling; explicit missing-ceiling compatibility; wire coverage | C01 |
| C03 | context/core | Shared total/section budget across ordinary and skill context; provenance/omission accounting | C02 |
| C04 | protocol/core/TUI/host | Typed attachments and background messages; evidence trust, immutable digests, explicit full reads | C02 |
| C05 | instructions/registry | Stable semantic instruction identity; compact baseline and capability-specific guidance | C01 |
| C06 | tools/macros/registry | Short authored tool descriptions, progressive visibility with admission unchanged | C05 |
| C07 | runtime/context | Preflight provider relevance, revisions, selective retrieval, cache invalidation | C02 |
| C08 | provider-http/llama | Stable prefix and provider-specific replay/cache correctness | C05,C07 |
| U01 | TUI | Shared context inspector and measured breakdown, not raw prompt logging | C01 |
| U02 | TUI | Real private UI state owners, one input/effect/reducer loop | U01 |
| U03 | session-driver/host/client | Converge local TUI onto shared hosted session contracts | U02 |
| U04 | protocol/activity/clients | Live/replay projections, operations and approval inbox | U03 |
| U05 | session/DoD/workspace | Bind cloud files, PTY, remote tools and DoD views | U03,U04; DoD/PTY gates |
| V01 | CI/bench | Compare quality, tokens, cache, latency, replay, security and feature parity | All |

See [context](01-context.md), [TUI and session](02-tui-session.md), and [acceptance](03-verification.md). Track implementation status in [ledger](04-ledger.md). C02 must not widen a closed or absent ceiling. No generic executor may gain DoD verdict authority. No PTY endpoint is enabled by this programme. Existing PR #177 gates remain mandatory.

