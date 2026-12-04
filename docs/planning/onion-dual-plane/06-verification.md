# Verification and migration ledger

Status definitions: planned; source-implemented/unverified; verified only with executed evidence at exact commit. No production enablement, release, or merge until gates.

| Work | State |
|---|---|
| DON-00 pinned baseline | done |
| DON-01 scope/provenance foundation | generic isolation scope and launch-bound accepted-stream provenance with service ID, plane, locator generation and retirement source-implemented/unverified; expected plane routing and independent admission pending |
| DON-02 service ownership and identity | immutable two-publisher preflight implemented/unverified: distinct pinned hosts, directory roots and checked aggregate limits. opt-in pair launch, independent recovery and explicit shutdown implemented/unverified. Durable identity management and operator wiring pending |
| DON-03 independent internal ingress | planned |
| OCH channel manager/admission/domain migration | planned |
| AIP internal messaging/remote work | planned |
| EOP profiles/compiler/provisioning/container broker | planned; profile vocabulary/integration not yet implemented |
| ENC-01 inventory / ENC-02..10 encryption policy, E2EE, rekey, IPC | source-grounded design; inventory not exhaustive, implementation planned |
| ROT-01 locator generation constraints | pure shape API and negative tests source-implemented/unverified; no durable allocator, signature or publisher integration |
| ROT-02..10 managed publishers, signed handover, pins, drain, recovery | planned; no live rotation |

Run cargo fmt --all -- --check; cargo test --locked -p harw-onion --no-default-features; cargo test --locked -p harw-onion --features client; cargo test --locked -p harw-onion --features service; unix vpn-client feature checks; protocol/listener/remote/CLI and Android UniFFI+Gradle; existing architecture/TCB gates; manually dispatched CI only after local build per repository policy. Live Tor ignored tests use temporary state: two distinct identities, actual service provenance, stable independent restart, wrong port and cross-plane refusal, active chat under bulk and internal activity. Negative tests: wrong pins, duplicate keys/paths, cancellation and upgrade lifetime, budget exhaustion, revoked peer/attempt, no TCP/unprotected fallback, no old tickets/terminal replay, stale cursor/epoch, crash and reconnect. Verify actual Linux sandbox/container enforcement and physical Android VPN handover. Baseline p50/p95 dial/interactive latency, memory, queue bytes and battery before target thresholds. No tests run by this authoring environment (Rust toolchain unavailable).

Rotation adds a three-publisher maximum, authenticated candidate probes, signed continuity, durable receipts, stale/retired generation refusal and crash-injection gates in 09-rotation-integration.md. Source-implemented is not verified. Do not execute legacy onion-rotate for rollout.

E2EE EE-00..11: detailed design added; inventory incomplete; EE-01 pure header shape and six tests source-implemented/unverified in harw-protocol/src/e2ee.rs; EE-02..11 planned; no live encryption path added.
