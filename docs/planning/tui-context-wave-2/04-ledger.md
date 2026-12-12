# Migration ledger

Baseline: f0a811f07ae7fb92653eacccd08673288588eb50. Draft; no build or runtime acceptance recorded by this authoring session. This is additive to the DoD/Onion migration ledger.

| Work package | State | Notes |
|---|---|---|
| C01 | implemented-unverified (initial slice) | Shared RequestSizeBreakdown and RequestDiagnostics, tracing and completed-round ContextUpdated projection. Exact provider benchmarks and mixed-provider aggregate normalization pending |
| C02 | implemented-unverified (initial slice) | Default program under explicit ceiling; preserve no-ceiling compatibility; cap typed costs by request context allowance. Suppress empty rendered trust blocks; report rendered bytes separately from fragment costs |
| C03 | implemented-unverified (initial slice) | One admission/dedup/total+section budget for normal and triggered fragments, then separate cache-aware rendering. Reserve mandatory fragments globally before optional. Ledger matches actual selected fragment identity and cost, not just label; typed ledger omissions retain exact source and content identity; legacy path remains label-based. Full wire fixtures and CI pending |
| C04 | partial, unverified | TUI @file snapshots use existing TurnInput/UserMessageItem file_context with relative path, byte count and ContentDigest; original text remains separate and history rendering applies canonical untrusted-data framing for both local and hosted files. Parent correction uses a pinned workspace descriptor, no-follow relative opens, checked file witnesses and native path components; 20 actual-module tests passed. Background notices, typed transport references, full crate and platform verification remain pending |
| C05 | partial, unverified | Baseline uses final tool schemas rather than duplicated registry inventory; concise workflow; additive semantic fragment-ID hook retains legacy activation. Provider-specific IDs and golden evaluation pending |
| C06 | partial | Additive authored model spec seam with exact callable-contract validation; heuristic prose truncation removed, fs.read/fs.list help authored. 16 focused source-module tests passed; locked affected core compact and actual provider suites passed; registry projection fixture also passed. Authored #[tool] help and unit/stateful provider forwarding pass35 generator and6 expansion tests; full common macro build, wider catalog/discovery and model-choice measurements pending |
| C07 | partial, unverified | Complete output declarations project activated, admissible source sections. Pinned plans and session workbenches reuse bounded bytes under the exact runtime session and role, actor, workspace, profile, route, mode, context program, ceiling and source revision. Revision checks guard reuse, each retry and HTTP send, and native GGUF dispatch. Memory selects using the current user text, repo tree refreshes the model projection, and other source contracts remain in place. Focused source tests await execution. |
| C08 | partial, unverified | Captured loopback requests cover Chat Completions, Responses, Anthropic Messages and llama-compatible Chat. Fixtures compare wire bytes, effective tool schemas, typed context placement and scripted cache-usage fields. Codex, canonical Azure Foundry and native GGUF fixtures exercise their production serializers without provider login or inference. Actual provider cache-hit and latency measurements remain pending. |
| U01 | partial, unverified | Redacted per-round RequestDiagnostics carried by optional ContextUpdated field; root TUI controller and shared /status, /usage formatter show byte categories, tool/fragment counts, observed cache/output/reasoning usage; old senders omit metrics. Hosted controller/Android views and detailed omission reason projections pending |
| U02 | planned | TUI state ownership |
| U03 | planned | Session driver convergence |
| U04 | planned | Shared projections/operation metadata |
| U05 | planned | Cloud Files, Terminal, DoD |
| V01 | pending | Exact-head CI, benchmarks and device/VM acceptance |

Do not mark complete without source and executed verification evidence. Distinguish implemented-unverified, verified, partial, and planned.
