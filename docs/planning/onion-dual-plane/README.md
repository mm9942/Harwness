# Onion dual plane and embedded transport profiles

Status: DRAFT, incremental implementation. Baseline #177 `f19d155cb9f2991b67585ec860c14f9bc983bb5d`, stacked on feature/dod-onion-terminal. Integrate the stack in order; retarget only after comparing the merged base. No Comnet changes.

## Outcomes
* Preserve the existing client Onion identity and WebSocket session contract. Separate physical authenticated streams for sessions, files, DoD, terminal, jobs, tools, assistant/library and attachments.
* Independently provisioned internal Onion for runtime peers; no client-device enrollment implies internal access. Initially no production internal execution.
* Generic embeddable Onion transport, separate profile composition and runtime provisioning, native and brokered container workers.
* Reuse the existing job, spawner, session, authority and placement contracts; no competing scheduler or Warden ingress.

## Documents
- [Current state and architecture](00-baseline-architecture.md)
- [Onion core, services, identities](01-onion-core.md)
- [Channel admission, recovery and budgets](02-channels.md)
- [Internal runtime protocol](03-agent-internal.md)
- [Embedded profiles, compiler and deployment](04-embedded-profiles.md)
- [Client and cloud integration](05-integration.md)
- [Verification and ledger](06-verification.md)
- [Encrypted communication and key lifecycle](07-encrypted-communication.md)
- [Make-before-break Onion rotation](08-onion-rotation.md)
- [Rotation integration and rollout](09-rotation-integration.md)
- [E2EE architecture and endpoint matrix](10-e2ee-architecture.md)
- [E2EE credentials, wire and rekey](11-e2ee-keys-protocol.md)
- [Encrypted queues and objects](12-e2ee-queues-artifacts.md)
- [E2EE rotation and recovery](13-e2ee-rotation-recovery.md)
- [E2EE delivery gates](14-e2ee-delivery-gates.md)

## Dependency sequence
DON-01 generic scope/service provenance → DON-02 multi-service ownership and identity → DON-03 separate ingress and peer policy → OCH-01 channel admission and manager → OCH-02 files and DoD → OCH-03 session/terminal/jobs/tools; EOP-01 profiles can proceed alongside DON-01, EOP-02 compiler and runner after profile contract; AIP-01 internal authenticated probe only after DON-03, AIP-02 messaging and AIP-03 remote jobs after independent destination admission. Comnet is explicitly out of scope; generic transport must not import Harw domain crates.

ENC/ROT are cross-cutting tracks: ENC-01 inventory and typed policy, ROT-01 pure locator constraints can start immediately; signed handover and rotation require DON multi-service provenance, dedicated signing policy, durable pin store, real probe and exact receipt/recovery gates. No legacy destructive rotation in automated rollout.

EE expands ENC-04/05/07/08 into direct endpoint protection, optional inner authenticated TLS, signed single-recipient HPKE envelopes, durable receipts and reviewed object encryption. Locator generation and endpoint key/connection/owner epochs remain independent. Do not make the root hub a generic relay.
