# PR177 completion and parallel integration

**Goal:** Complete PR177's Detect/Defend, authenticated Onion terminal, separately authorized operator commands and remote tools, common clients and acceptance, while continuing the existing movable-fleet plan.

**Authority:** User explicitly requested a parallel subagent wave for PR177 and continuation of the existing work. All new subagents use GPT-6.2-Sol. The user's parallel instruction overrides the earlier sequential implementation preference.

**Specification:** The six documents at `docs/planning/dod-onion-terminal/` in PR177 head `3bc6815dff7f3a94d4dd7eec04e6a121c5c1420e`, plus the referenced PL97/100/65/99 and R18 contracts. The original fleet plan remains active.

**Refreshed specification:** User requested a fresh review after additional upstream work. Pin 793a383579bd36d738525fe4a27ca885cf3d63f3 adds 22 commits (26 total), 63 changed files, mobile programme06, owner deployment limits07 and `docs/planning/tui-context-wave-2/`. All 22 now have disjoint source-audit ownership (12 server, 7 mobile, 3 context); see [refresh and open work](../../architecture/audits/2026-11-30-pr166-onward/pr177-refresh-793a3835.md). Source review does not satisfy runtime or release gates.

The refreshed DodWatch/InboxPage/DispatchJournalPage/recent_records APIs supersede the preparation's parallel feed proposal and invented v3 sensor fallback. Extend the existing owner. D3 now includes the validated full-attribution, descriptor/host trust, monotonic gap recovery, host-global lifecycle, actual model completion and readiness corrections. U1 includes the mobile MA1–MA6 link/navigation/native generation/answer recovery/notification/paging corrections. Preserve current protocol compatibility through explicit negotiation.

**Final checked pin:** f19d155cb9f2991b67585ec860c14f9bc983bb5d adds four context/TUI commits: 30 total, 26 after the original pin and 83 changed delta files. All 26 have source dispositions. Unified admission and rendered-byte accounting supersede the earlier dedup/unit gaps; local file snapshots and root TUI diagnostics are partial additions. Sonar currently lists 20 CODE_SMELL records (9 server, 6 mobile, 5 core/instruction/TUI/architecture). All original runtime/release gates remain.

The user explicitly reconfirmed completing the entire PR177 programme. Current source, remaining implementation, reviewed slice and executed acceptance are distinct states. Keep every required package open until its actual delivery and evidence are complete.

## Binding constraints

- Bei Cargo-Builds und -Tests kein Log-Tailing und keine regelmäßigen Statusabfragen. Auf das Prozessende warten. Erst bei einem Fehler die relevante Fehlermeldung einmal gezielt lesen.
- Preserve unsafe_code=forbid, the Warden TCB, independent human approval and existing signing-purpose restrictions.
- Human terminal, operator command, agent tools, security read and defense approval are separate grants. Owner or Cloud Files access grants no terminal authority.
- Linux terminal starts under an explicitly configured non-root account. No client-supplied UID, executable, environment or root path; no implicit root/sudo. No first-party unsafe/pre_exec.
- Authenticate exact tenant, node, device/key, session and policy generation; revoke active and detached resources. Preserve original-worker session and file authority.
- Terminal input is never automatically replayed after ambiguous disconnect. Output/input are bounded with consumed offsets, one writer and explicit output gaps.
- No PTY pipes fallback. Attach/verify the exact owned cgroup before user code. Cleanup cannot target a reused numeric PID.
- Feature advertisement requires mounted, usable and authorized composition. No successful placeholder endpoints or fake readiness.
- DoD remains independent of model/terminal authority. No automatic defense, broad isolation or live privileged deployment. VM acceptance uses disposable delegated cgroups.
- No production deployment or APK publication before PR177 V1 acceptance. Private keys and terminal bytes never enter logs/model context by default.
- Each lane uses an isolated worktree. Parent integrates reviewed commits; agents commit only their lane. No nested subagents.
- Focused regression tests during work, appropriate affected suite once per finished slice, no repeated workspace suites. Preserve exact test evidence and limits.

## Parallel lanes and interfaces

| Lane | Ownership | Outputs and acceptance |
| --- | --- | --- |
| Existing connector/fleet | `/root/harw-wt/chat-file-attachments`, `feature/onion-sdk-hub` | Finish Task2 review corrections, then public SDK/reconnect/TUI and fleet authority from the existing plan. Its shared profile, pinned connector and typed failures are the common client integration boundary. |
| PR177 DoD | `/root/harw-wt/pr177-dod`, `feature/pr177-dod-completion` | D1–D4, starting with exact-head F6/F7/F8 verification and remaining sensor truth/health. Continue event coverage, durable triage owner and independent Escalator/Warden composition. Own DoD crates, DoD observation adapters, privilege/architecture gates and deployment source. No terminal/protocol/client edits. |
| PR177 terminal | `/root/harw-wt/pr177-terminal`, `feature/pr177-terminal-completion` | T1/T2 real PTY backend, scoped grant/admission, bounded typed protocol/stream, revocation/recovery and service composition. Own terminal modules/crate, protocol terminal module, focused job-exec extensions and terminal listener adapters. Preserve existing file/chat APIs. |
| PR177 commands/tools/clients | scheduled as a slot frees | C1/R1/R2, then T3/U1 via separate tasks with clear frontend/backend ownership. Consume terminal/source contracts and existing R18 owners. Include CLI/TUI/SDK/UniFFI/Android, explicit local/remote selection and read-only Security Center. |

Shared manifest/lock edits occur only in each lane's isolated checkout; parent resolves them during integration. New public interfaces and wire fields must be written to the shared reports directory before dependent work begins. No competing implementation of the common Onion connector.

## Work queue and completion evidence

- [ ] A0. Integrate all 30 PR177 commits and reviewed corrections against the existing branch. Preserve the 448-commit original audit and full 30-commit addendum (478 historical commits). Source audits are complete through f19d155c; all latest 26 are integrated at acb4223a, followed by D3 b056, four mobile fixes and reviewed C04. Combined remote/tool/core focused checks pass. Further reviewed terminal, local DoD and clients remain in isolated lanes before full graph acceptance.
- [ ] D1. Correct rejected-history/deletion witness, runtime container transitions, target-aware TCB checks, safe fanotify boundary, genuine metrics/verdict/Warden evidence and advisory freshness. Verify each named negative case; privileged foundation stays disabled until real kernel proof.
- [ ] D2. Existing real sensor and application metadata events reach rules/export with attribution and overflow accounting. No terminal keystrokes or credential capture.
- [ ] D3. One durable bounded DodWatch/triage owner, exact digest-bound verdicts, cursor/retry/restart and notify behavior without an explicit model. No model-issued defense authority.
- [ ] D4. Independent Escalator UID/service, root-owned policy and independent presentation/approval; replay/expiry/target checks; approved nft backend with atomic readback/reconciliation and VM/syscall evidence. Protected cgroups never targeted.
- [ ] T1. Safe real PTY, controlling terminal/process group, resize/signals/EOF, cgroup-before-exec, quotas/backpressure, one writer, output gap and restart-lost semantics.
- [ ] T2. Negotiated Onion-only terminal routes, explicit current grants, identity/revocation, source selection, detached lifetime and verified cleanup. Existing clients work with feature absent.
- [ ] T3. CLI raw-mode RAII, real rich TUI terminal ownership and Android VT/ANSI emulator/lifecycle, safe escape handling, multiple source-bound windows, exact resize/reconnect without input replay.
- [ ] C1. Separate human operator-command port with exact target/argv/cwd admission, bounded streamed results, durable request digest/outcome, cancellation and explicit result-to-chat action.
- [ ] R1. Trusted issuance/revocation of genuine agent principals, read-only scoped ToolHost/R18 first; no device-as-agent bypass or privileged endpoints. Shell lane only after actual sandbox/approval/cancellation proof.
- [ ] R2. Mixed local/remote registry composition with scoped deterministic descriptors and schema projection, no fallback, model capability/budget checks and unchanged private-room boundaries.
- [ ] U1. Common source/security/client views and trustworthy job/process correlation; unknown association stays unknown. Independent defense presentation remains distinct.
- [ ] V1. Exact-head tests/gates, independent code/security review, Linux VM kernel/process/PTY/defense acceptance and physical Android concurrency/lifecycle matrix. Reconcile all branches and artifact provenance before any authorized release.

The goal remains incomplete until all queue items and their evidence are satisfied. Partial patches, disabled features or compile-only fixtures do not establish finished terminal/defense behavior. Agent reports must identify actual implemented behavior, test results, open dependencies and exact public interfaces.

## Refreshed context and TUI programme

Track these additive upstream requirements using their existing IDs. They share the original SDK/reconnect/TUI/fleet interfaces and PR177 client/authority boundaries.

| Package | Current source | Required completion |
| --- | --- | --- |
| C01 | Initial estimates and optional root diagnostics | Provider/aggregate acceptance and complete shared metadata views |
| C02 | Initial explicit-ceiling/default program path | Provider wire, mode and compatibility verification |
| C03 | Initial unified admission and exact ledger identity | Execute wire/selector/priority/mandatory/legacy and skill reconciliation acceptance |
| C04 | Partial local snapshots and untrusted replay framing | Race-free scoped reads, typed references and background notices across clients |
| C05 | Partial final-tool baseline/identity hook | Real semantic identities and provider/mode golden behavior |
| C06 | Planned | Concise authored schemas and governed discovery with unchanged admission |
| C07 | Partial complete-label skipping | Ceiling/section/revision-aware retrieval and cache invalidation |
| C08 | Planned | Provider cache/prefix/replay correctness and observed measurements |
| U01–U02 | Partial root diagnostics; ownership migration planned | Hosted/Android inspector, detailed omissions and cohesive private TUI state owners |
| U03–U04 | Planned | Common in-process hosted-session facade, durable operations and projections |
| U05 | Partial remote Android DoD | Combine independently authorized Files/Terminal/DoD through common clients |
| V01 | Pending | Exact merged graph, provider fixtures, measured comparisons and platform parity |

M6 per-device FCM remains gated by explicit consent and relay/deployment review; the shared update topic carries no security evidence. M7 multi-node views depend on original fleet source isolation. M8 defense outcome presentation depends on independent Escalator/Warden. Do not equate phone unlock, routing answers or model output with defense authorization. Source-level Sonar CODE_SMELL work (9 server, 6 mobile, 2 instruction/architecture) is tracked alongside functional corrections.

## Added PR178: dual planes and embedded profiles

On 2026-12-01 the user explicitly requested full implementation of PR178 alongside177. It remains one active goal; no177 package is dropped. Live GitHub pin is eac466f9bb5e007bbeef5476e4e120af469ebe2f, two commits on f19d155c,13 changed files, draft with no comments/review threads when checked. Root read both commits and all eight new planning documents in docs/planning/onion-dual-plane. The small generic-isolation source patch is not a completed dual-plane or compiler/runtime implementation.

| Required programme | Ownership / concrete next work | State |
| --- | --- | --- |
| DON01 | pr178_dual_plane_sol: integrate generic local scope without losing reviewed Terminal isolation; neutral stream cannot counterfeit Files/Terminal/plane provenance; actual launch-bound sealed publication | In progress |
| DON02 | Same transport lane: independent service/runtime/key/storage identity, aggregate reservation, expected locator, protected backup/restore, stop/join/restart and aliases | In progress |
| DON03 | Same lane plus R1: separately provisioned/pinned internal probe, explicit service/plane policy and real instance/agent admission; client device is not internal authority | In progress |
| OCH01–03 | Common acquisition/admission/recovery manager with trusted full key, independent class streams, bounded counts/bytes/lifetimes and network generation; actual Files/DoD/Terminal/Jobs/Tools/Assistant/Library migration | Required, transport foundation in progress |
| AIP01–03 | Probe then bounded direct parent/child messaging and independently admitted remote jobs/artifacts/attempts, existing ChildBackend/Comms/job authority and durable reconciliation | Required, R1 interface coordinated; further implementation open |
| EOP01–02 | Deployment/transport profile ceiling through compiler feature derivation, versioned manifest/digest, RunnerCapabilities and SDK composition; default offline graphs and old artifacts preserved | Required, not implemented |
| EOP provisioning/container | Operator/job-owned single-flight boot/provision/ready/drain, per-job scoped IPC broker by default, network-none/read-only/no capabilities containers, separately authorized network profiles, external artifact authenticity | Required, not implemented |
| PR178 acceptance | Exact composed tests, two actual Tor identities/provenance/independent restart, Linux enforcement and physical protected Android, measured latency/resource baselines | Open |

Parallel PR177 C1 human commands remain client plane with separate grant. R1/R2 genuine agent authority and internal ToolHost must use internal service provenance plus independently admitted instance/job/lineage, never the existing client Onion's enrolled device. Transport provenance establishes origin only; domain grants remain independent. No Comnet, Warden authority, direct fallback, shared writable Arti state, automatic workload execution from a compiled profile, or production enablement is introduced by this plan. The user authorized implementation choices and continuation; explicit deployment/publication gates remain.

## PR178 refresh: encryption and locator rotation

The user's next refresh on2026-12-01 found PR178 advancing during inspection. GitHub metadata first reported d726574d (four commits); the subsequent pull-head fetch obtained b430a10de64f6c366594d2ed371d47d2dcd82e1d (five commits). Preserve the immutable fetched tree, rather than calling the older API snapshot current. PR177 remains f19d155c. No inline review threads were returned for either PR; the Sonar summary is not functional acceptance.

The three added commits are0d8da101 (ENC and rotation plans), d726574d (pure locator/generation constraints) and b430a10d (E2EE architecture and delivery gates). Root read documents07–14. All requirements below are additive; the source rotation shape alone enables no rotation, forwarding or E2EE capability.

| Package | Concrete delivery | State |
| --- | --- | --- |
| ENC01–03 / EE00–03 | Actual machine-readable connect/listen/upgrade/egress/IPC inventory; typed observed transport admission and authenticated endpoint/service/plane negotiation; independently scoped signing/KEM credential purposes and pinned issuer resolution | Required; inventory and composition work open |
| ROT01–03 | Integrate bounded monotone locator source; durable per-service active/candidate/high-water/tombstones, one global candidate reservation, actual independent probe and joined stop/recovery | Pure source upstream; durable controller/probe acceptance open |
| ROT04–05 | Bounded canonical purpose-signed offer/commit/abort, trusted locator authority introduction/recovery, immutable durable decision and independently authorized device/peer receipts | Required; no node-handshake signing oracle |
| ROT06–09 | Common atomic route-pin owner across SDK/CLI/TUI/Android and Files views; pending/committed generations, late-result fencing, operation-specific reconciliation, encrypted service-key backups and explicit scheduling | Required; legacy pins remain trusted until verified migration |
| EE04–05 | Optional independently admitted opaque inner hybrid TLS stream and single-recipient signed HPKE control envelope, exact runtime/tenant/work/attempt/recipient binding and reviewed vectors | Required; no generic tunnel or handwritten record cipher |
| EE06–08 | Bounded persistent ciphertext mailbox and distinct recipient/domain receipts; direct/inner object transfer first, separately reviewed durable object construction; job-owned encrypted scoped IPC | Required; no queued terminal input, blind approvals or duplicated scheduler |
| EE09–10 / ROT07 | Independent locator, endpoint-credential, traffic, owner-attempt and object epochs; fresh handshake after replacement and exact channel cursor/receipt reconciliation in all clients | Required; never replay effects or restore retired trust |
| ENC10 / EE11 / ROT10 | Negative/fuzz/interop/crash/rollback cases, exact composed architecture gates, actual dual-plane Tor and Android handover, measured latency/resource/power and independent review | Open; publication and security claims remain gated |

The transport lane integrates the newest source and binds actual publisher provenance. Further ROT/ENC/E2EE implementation is separate work with the same canonical owners, not implicit authority from a locator, profile, model, ciphertext route or existing Owner role. Direct endpoint TLS remains the direct mode; only an intermediary path needs an additional endpoint layer. Keep candidate locator generation distinct from process-local publication generation and from every cryptographic/authority epoch.

The user also requested more parallel agents. This environment has four concurrent slots including the parent; keep three Sol-6.2 child lanes active and immediately schedule the next disjoint package when a lane finishes. Cargo remains serialized without log tailing or periodic status queries. Do not duplicate source ownership to simulate more concurrency.

A further user-notified refresh pins530c0bda9a365e1bcaef6aa211656a522ecd0c0f (six commits,24 files). This adds the dependency-free149-byte HWE1 sealed-control header and six source tests in `harw-protocol/src/e2ee.rs`. Root reviewed its actual bounds/encoding and delegated upstream integration through530 to the transport lane. EE01 is a draft untrusted wire shape, not endpoint trust, cryptography, replay admission or an enabled feature. All EE02–11, ENC, ROT and prior programme requirements stay open until implemented and verified.
