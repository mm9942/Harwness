# Verification and acceptance gates

No tests are considered run just because a fixture is written. Pin exact commit, toolchain, command, result and CI URL in the ledger. Do not merge this draft until baseline and new behavior are verified. Preserve original PR #177's VM/device/DoD/PTY gates.

## Build and static gates
- cargo fmt --all -- --check
- cargo check --locked -p harw-core -p harw-instructions -p harw-tui -p harw-runtime -p harw-session-driver -p harw-provider-http
- cargo test --locked -p harw-core -p harw-context -p harw-instructions -p harw-provider-http -p harw-tui -p harw-session-driver
- cargo clippy --workspace --tests -- -D warnings; workspace doctests and existing architecture/privilege gates; feature matrix per CI, platform verification.
- No new dependencies/lockfile by default; review any new edge and public API/trace changes. Unsafe forbidden.

## Regression matrix
1. Context: no program with open/closed ceiling, program with no ceiling, exclusion/must-include, deterministic dedup, trust preservation, section/total limits, skill reconciliation and typed references.
2. Wire: Chat, Responses, Anthropic, local templates and provider-specific adapters. No loss of admitted context, no escalation of unadmitted data, preserve native tool IDs and opaque replay.
3. Prompt: golden role/mode snapshots, compact/full schemas, correct tool calls, plan-only, organization routing and return contracts.
4. Session: cancel during model/tool/approval, host permit/sudo/child approval, park/recover, fork, disconnect/reconnect, queued input, rate limit, live/replay matching.
5. UI: portrait/wide layouts, keyboard and scroll, terminal RAII, localization, unchanged approval arming, jobs/agent monitor, context inspector.
6. Remote: tenant/grant boundaries, per-node placement, revocation, Onion only, no implicit host fallback; original DoD/PTY tests.

## Measurement protocol
Compare baseline f0a811f0 to exact candidate using same task fixtures, routes, model versions and tool settings. Record input estimated and observed, output and reasoning, cached read/write (unknown is not zero), number of model/tool calls, first-token and turn latency, compactions, completion success and evidence quality, errors and refusals. Include simple chat, local coding, large repo exploration, agent waves, plan-only, active skills, attachments, long history, remote and DoD observation. Use paired repetitions and report distributions; no synthetic numbers described as results. Initial engineering objective: reduce avoidable static input and redundant context work without a regression in safety, correctness or task completion; no arbitrary percentage release gate before measuring. Any security/replay failure blocks rollout regardless of token savings.

