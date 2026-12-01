# Baseline and target

Pinned source: f19d155cb9f2991b67585ec860c14f9bc983bb5d. Read source before relying on old planning ledgers. #177 adds bounded terminal vocabulary (no endpoint), scoped mobile DoD reads/answers and durable dispatcher journal, TUI context admission and diagnostics. Base a6da2591 contains dedicated cloud-file streams, VPN protected sockets and Arti stream lifetime permits.

| Current source | Delta |
|---|---|
| harw-onion/client/isolation.rs: Session/Files | opaque local isolation scope, target + purpose, protected parity |
| harw-onion/server/mod.rs: one publisher per runtime | managed independent services, explicit identity generations |
| harw-onion/server/supervisor.rs: stable locator restart | service-bound provenance across restart, status and shutdown |
| harw-cli/onion_identity.rs: hardcoded nickname | per-service backup/restore/rotation; preserve old path |
| harw-node-listener: DeviceRegistry and LiveConnections | separate internal mapper; channel and scope binding |
| harw-session-ws: bounded queues, hello, RPC dispatch | explicit plane/channel admission and aggregate limits |
| mobile/rust/core: active session link; Cloud Files OnceCell | common manager, independent DoD, reconnect fencing |
| harw-core/child_comms.rs, child_backend.rs | remote adapter, existing bounded messaging semantics |
| harw-agent-runner: stdio child protocol | separate network protocol, no implicit rights |
| harw-runtime/deployment.rs | profile tables exist but not enforced process composition |
| harw-agent-compiler/backend/native.rs | native feature selection and artifact embedding; add infra requirements |

## Boundaries
Generic harw-onion owns bytes, runtime, isolation, service identity provenance and admission mechanics. NodeTransport owns TLS1.3 hybrid X25519MLKEM768 and ML-DSA-65 peer authentication. Listener owns plane/peer and channel admission. Domain owners independently decide operations. Client plane retains current session contract; agent plane is a separate address, identity, listener, pins, protocol and authority. Existing owner-placement proof service stays independent until reviewed; not automatically moved to either plane. No Arti dependency in privileged DoD TCB. First-party unsafe forbidden.

Client → Client Onion → node auth → channel route → Session/Files/DoD/Terminal/Jobs. Runtime → Internal Onion → independently pinned node auth → runtime admission → agent/work/tool domain ports. Local adapters need no Tor. Session owner remains single writer; root hub is not an execution host. No inferred identity from locator or placement hint.
