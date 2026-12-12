# E2EE — actual endpoint protection

Status: proposed, protocol-shape implementation tracked separately. Baseline Harwness d726574d5a39dfec30701b10513390056b53b97d; CryptGuard d9c9417ab658373aa2840459fe3d1ed4f9b1bcf2. Complements 07-encrypted-communication.md, ROT, DON, OCH and EOP. No Comnet, no generic relay enabled by this PR.

## Goal and non-goals
Every inter-host link must be encrypted and peer authenticated; content protection extends to the actual authorized processing endpoint rather than an intermediate gateway. A blind broker may route opaque authenticated payloads, but never receives recipient private keys or traffic secrets. Do not promise anonymity, invisible metadata, delivery availability, protection from the intended recipient or a compromised endpoint/kernel/model provider. Encryption never substitutes for admission, sandboxing or human approval. A hub that must inspect content for a policy decision is a processing endpoint for that content, not a blind relay. Do not hide policy-relevant data from a required authorization component; move enforcement to the authorized destination or deny the route.

## Source and reuse
* harw-node-transport/src/tls.rs, handshake.rs, owner_process_channel.rs: existing hybrid TLS1.3, pinned ML-DSA65 transcript including exporter, no resumption; node auth not runtime/agent auth. Extend authenticated channel negotiation; reuse TLS and signer/verifier abstractions, not node signer for unrelated messages.
* harw-dod/crates/harw-dod-encrypt/src/{profile,frame,transcript,replay,purpose}.rs: existing stable suites 0x0201 and 0x0202, canonical length-prefixed sign bytes, purpose policy, HWSF header and replay bitmap. HWSF v1 does not bind full recipient, context, channel or key epoch. No reinterpretation of V1 fields; new versioned contract.
* harw-secrets/src/{envelope,dek_wrapper}.rs: fresh per-object DEK, hybrid HPKE wrap and exact key generation. Reuse pattern, not storage KEK or existing AAD/domain.
* harw-session-host/src/cloud_library.rs and cloud_assistant.rs: gateway-owned at-rest protection, not blind gateway. Current authenticated session transport protects bytes to host; host must read content for processing.
* crypt_guard/crates/core/src/pq_hpke.rs: HpkeEnvelope::seal, from_bytes, open_zeroizing; base mode, explicit suite/info/AAD, draft-ietf-hpke-pq-05 revision. Existing raw setup rejects private AEAD extensions. crypt_guard/crates/service/src/secret.rs: SecretBytes/SecretEgress non-Clone owners. No new KEM or AEAD implementation. Review pinned cargo 3.1.x API, vectors and backend before integration.
* harw-core child_backend/child_comms, harw-agent-runner child_protocol, harw-job-runtime, harw-session-host tool_host: reuse domain semantics, never treat ciphertext routing as authority.

## Three transport modes; not one cipher for all workloads
D — Direct endpoint: existing authenticated hybrid TLS over Onion (or explicitly authorized direct TCP / encrypted IPC). Data encrypted to real processor; no redundant inner crypto for a direct channel. NodeTransport authentication must be followed by exact runtime/tenant/channel/operation authorization.
S — Interactive E2EE stream: if an intermediate broker terminates the outer connection, carry an opaque bidirectional byte stream between final peers and run an independent inner TLS1.3 handshake with hybrid X25519MLKEM768, fresh handshake per stream/epoch, endpoint-specific pinned ML-DSA65 proof bound to inner exporter and runtime credentials. TLS raw key is not identity. No app frames before endpoint proof and grant. Do not invent a streaming record cipher, manually manipulate TLS nonces or use outer exporter as inner key. Inner TLS adapter can be reused over an admitted UnixStream or worker broker. No arbitrary target tunnel; the relay accepts a typed, scoped request to exact enrolled recipient and cannot open arbitrary sockets.
M — Sealed message/object: when store-and-forward or offline recipients need a durable ciphertext, use single-message hybrid PQ HPKE base envelope plus independent ML-DSA sender authentication. For large objects wrap one random DEK per immutable object/version, encrypt bounded chunks with an audited streaming/object construction; never send a KEM per token or terminal byte. Initial implementation only single-recipient small message, no custom chunk crypto until separate review. Sender must verify recipient key certificate and current grant before sealing. Relay cannot substitute destination key from an untrusted directory.

| Surface | Endpoint and mode | Scope |
|---|---|---|
| Session chat/reasoning/approval | actual session owner D/S | exact tenant/device/session, current owner fence, approval actor; original server processing unchanged |
| Parent-child/agent messages | destination runtime M or S | lineage, job/attempt, narrow channel grant; parent-only by default |
| Agent events and remote tools | destination runtime D/S | explicit target/agent principal, tool or event class, policy revision |
| Job submit/result | destination job owner D/S; M only for non-executing durable handoff | typed attempt, immutable work digest, budget, cancellation/receipt; no arbitrary commands from queue |
| Files/attachments/artifacts | producer and authorized consumer D/S; M for durable object | per-export grant or artifact digest/attempt; no broker plaintext or key |
| DoD | unprivileged authorized observer D/S; optional M for evidence | separate read/triage rights; no remote Warden effects or TCB growth |
| Terminal | operator and exact PTY host D/S | one writer, no durable input queue; no blind replay |
| Cloud Library/Assistant | gateway D while it processes; optional separate private backup object M | explicit user choice; no E2EE label on gateway-owned processing |
| Notifications | opaque wake/notification IDs; fetch protected contents | no plaintext prompt/evidence in push services |
| Providers/MCP | verified external TLS to provider; local protected endpoint when possible | provider sees authorized input; no claim of provider E2EE |

## Endpoint and relay ownership
harw-protocol: pure bounded untrusted wire shapes (no crypto/runtime deps). harw-onion: byte transport and service lifecycle only. harw-node-transport: authenticated stream adapters and sealed connection provenance; factor inner TLS handshake from transport mechanics as needed. Candidate harw-e2ee composition module/crate after workspace review: crypto integration, endpoint credential/record verification, key handles, policy-required verified endpoint session, object sealing/opening. Generic crypto remains CryptGuard. Harw authorization stays destination domain port; no new dependencies in Warden/probes. Do not add a parallel job scheduler, peer registry or key vault. Any new crate requires explicit architecture gate and Cargo.lock review.
 
## Dataflow
Sender obtains trusted recipient record → independent authorization → direct/inner endpoint authentication or sealing → bounded ciphertext route → endpoint verifies peer/sender and recipient context, current grant, expiration and replay → domain handler consumes plaintext → typed receipt. Broker can see minimal opaque route token, length bucket, TTL, queue state and timing; does not receive session history, prompts, tool args, paths or private keys. Route token is not grant; broker admission independent, no directory key substitution. Prefer direct owner routes already implemented in PL65/PL99. Forwarding is an optional future feature and must be independently admitted. No relay for privileged operations.

## Current vs intended
No inner TLS relay, E2EE agent messaging, recipient credential directory, encrypted broker or E2EE feature negotiation exists yet. The initial pure header contract must not be interpreted as any of those. Direct paths preserve current behavior. No public compatibility commitment before review and test evidence.
