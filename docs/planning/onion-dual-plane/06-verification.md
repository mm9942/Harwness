# Verification and migration ledger

Status definitions: planned; source-implemented/unverified; verified only with executed evidence at exact commit. No production enablement, release, or merge until gates.

| Work | State |
|---|---|
| DON-00 pinned baseline | done |
| DON-01 scope/provenance foundation | initial source slice, unverified |
| DON-02 service ownership and identity | initial contracts; durable identity and supervised lifecycle pending |
| DON-03 independent internal ingress | planned |
| OCH channel manager/admission/domain migration | planned |
| AIP internal messaging/remote work | planned |
| EOP profiles/compiler/provisioning/container broker | initial profile vocabulary; integration planned |

Run cargo fmt --all -- --check; cargo test --locked -p harw-onion --no-default-features; cargo test --locked -p harw-onion --features client; cargo test --locked -p harw-onion --features service; unix vpn-client feature checks; protocol/listener/remote/CLI and Android UniFFI+Gradle; existing architecture/TCB gates; manually dispatched CI only after local build per repository policy. Live Tor ignored tests use temporary state: two distinct identities, actual service provenance, stable independent restart, wrong port and cross-plane refusal, active chat under bulk and internal activity. Negative tests: wrong pins, duplicate keys/paths, cancellation and upgrade lifetime, budget exhaustion, revoked peer/attempt, no TCP/unprotected fallback, no old tickets/terminal replay, stale cursor/epoch, crash and reconnect. Verify actual Linux sandbox/container enforcement and physical Android VPN handover. Baseline p50/p95 dial/interactive latency, memory, queue bytes and battery before target thresholds. No tests run by this authoring environment (Rust toolchain unavailable).
