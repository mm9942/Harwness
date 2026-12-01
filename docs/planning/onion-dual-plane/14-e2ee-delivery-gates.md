# E2EE implementation ledger and gates

Status: draft. Source implementation does not imply executed verification or security certification. Build on #178; no Comnet, no live key/domain rotation, no new privileged API.

| Wave | Deliverable | Dependencies / exit |
|---|---|---|
| EE-00 | Source map + actual communication boundary inventory | ENC-01; record uncovered connects/listens/IPC/egress; current vs planned |
| EE-01 | Pure bounded sealed-control header shape and negative tests — source implemented/unverified | harw-protocol/src/e2ee.rs; no crypto or capability advertised; draft canonical encoding; compile and review pending |
| EE-02 | Endpoint credential canonical encoding and trusted issuer/recipient resolution, KMS purpose review | ENC-03/DON-03, AuthHub exact key version/namespace, existing policy gates |
| EE-03 | Direct endpoint transport policy and fresh full handshake lifecycle | NodeTransport, authenticated service/plane binding, no fallback; ensure no plaintext remote constructor |
| EE-04 | Optional opaque inner TLS stream adapter | explicit constrained broker admission, endpoint runtime proof and grant, no arbitrary tunnel; live test relay cannot decrypt |
| EE-05 | Single-recipient signed HPKE control envelope | pinned CG version/suite, audited AAD/signature vectors, exact key version, non-Clone secrets, bounded parse |
| EE-06 | Durable scoped mailbox/receipts/queue | ChildComms and job idempotency, persistent replay, crash consistency, independent recipient admission |
| EE-07 | Object transfer | direct/inner stream first, separate reviewed encrypted object manifest/chunk and DEK wrap before durable objects |
| EE-08 | Runtime/worker encrypted IPC and embedded profiles | EOP, job-scoped enrollment and kernel peer checks, no Warden dependency |
| EE-09 | Rotation/rekey/recovery integration | ROT-02..07, atomic pin generation, fresh TLS, independent endpoint epochs, no old restore |
| EE-10 | Android/CLI/TUI/SDK/DoD/Files/Job/Agent integration | domain-specific ports, active connection migration, diagnostics |
| EE-11 | Security review and release | test evidence exact commit, no downgrade, fuzz/interop, resource and device gates |

## Required negative tests
* Wrong sender signature/key purpose, recipient credential/key version, tenant/workspace, plane, role, owner fence, job attempt, context, or channel; header/ciphertext substitution, truncation, appended bytes, oversize, unknown version/suite, downgrade and replay.
* Relaying inner TLS via terminating outer TLS must not provide relay payload key; adversarial relay modifies bytes, swaps endpoint record, routes to wrong runtime, replays handshake; receiver rejects. Verify relay memory/log/queue only sees permitted metadata and ciphertext. No claim hides timing or lengths. Credential issuer revocation and recovery anchor tests.
* HPKE base seal/open known-answer/interop (pinned draft), independent signature verify; wrong AAD fails, wrong private key fails, body signature fail precedes decrypt; no unauthorized KMS decrypt/sign oracle. Key/nonce reuse tests, exact suite profile match, secret wrapper non-Clone and zeroizing owner. Fuzz binary parser and bounds, no panic/unbounded allocations.
* Crash at every stage (receive, decrypt, receipt/admission fsync, dispatch, effect, ACK, key rollover, queue expiration), duplicates same bytes vs changed bytes, clock skew and expiry equality, out-of-order/gap, stale restored high-water. No duplicate job effect from new envelope for same operation; uncertain result explicit. Revocation between validation and effect prevents new effect.
* Dual plane: A/B/C overlap, C fresh hybrid TLS and inner proof, unchanged B, old reject new mutation post-commit, lost device ack reconciliation, offline recovery, VPN network handover, process death, no unprotected/direct fallback, separate key/locator epochs, compromised key emergency no old trust. File tickets/cursors/PTY input/approval behavior preserved. No production domains in tests.
* Performance: measure p50/p95 handshake, token stream latency, file throughput, signature/decap CPU, memory/queue bytes, idle power, rotation disruption on actual device. Enforce bounded per-node/tenant/peer/channel allocations, reserved control capacity. Proposed limits are hypotheses not measurements.
* Run existing cargo fmt/check/test, lockfile, architecture/TCB gates; focused harw-protocol, node-transport, AuthHub, CG, session host and Android builds. Verify Warden/probe transitive dependency unchanged. Run ignored live Tor tests and real Android instrumentation. No feature advertisement before complete endpoint proof, grant and recovery test coverage. No public security claims until review. Rollout opt-in with explicit compatibility denial, no silent fallback to plaintext or weaker route.

EE-01 source: fixed 149-byte HWE1 header, explicit plane/profile, nonzero opaque selectors, checked time/lifetime and 60 KiB inner envelope bound (reserves framing/signature overhead; final 64 KiB whole-wire check pending). Six unit tests added, not executed. No authentication or decryption code and no feature advertisement.
