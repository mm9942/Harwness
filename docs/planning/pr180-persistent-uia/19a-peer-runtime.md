# 19a — Peer review and remote worker commissioning

This is an operator guide to the opt-in Linux paths in [19](19-collaborative-work-and-coordination.md) and [04e](04e-onion-closeout.md). It describes code paths and the evidence they produce. Real peer publication, restart, partition, latency, resource and device acceptance remain separate work. The sample commands below change durable state.

## Bilateral team review

Use a build with `onion-internal-probe`, an existing local owner, an enrolled device and two running Personal UIA coordinators. Each device needs its own current DelegateTasks approval. Each coordinator must issue its own catalog for the same tenant and user. Each side needs a separate Internal identity and key, distinct from both Client identities. The origin must own the exact ready plan step. The two owners separately inspect and stage identical UTF-8 bytes.

On each host retain the existing `HARW_INTERNAL_PROBE_CONFIG` with its service, locator, publisher directory and fixed peer key list. Add the following section **on the origin** using that device and the recipient's pinned Internal service. The outbound directory is private and has its own `state` and `cache` directories.

```toml
[peer_work]
device = "origin-owner-device"

[[peer_work.destinations]]
node = "recipient-internal"
service = "recipient-service"
locator = "<exact-recipient-onion-locator>"
locator_generation = 1
outbound_directory = "/private/review-outbound"
```

On the recipient, independently pin the origin Internal key and enable intake.

```toml
[peer_work]
device = "recipient-owner-device"
receive = true
```

Each direction needs its own explicit selection. The authenticated connection must negotiate peer review before application data. A probe-only service, managed candidate, different key or stale publication cannot acquire this permission. Memory selection uses a different grant.

Both owners inspect the same [grant JSON](../../../harw-cli/src/personal_uia_team/peer/grant.rs), up to 8192 bytes. The field names below refer to serialized values.

| Field | Required value |
|---|---|
| `purpose` | `text_review_v1` |
| `request` | A [ContributionRequest](../../../harw-plan-bridge/src/team_contribution.rs) with team, project, plan ID and revision, step, contribution revision, occurrence, both current instance references and config revisions, origin approval revision and artifact digest plus `max_bytes` |
| `source` | Origin Internal `node` and `key_fingerprint` |
| `destination` | Recipient Internal `identity` in the same form, its `service`, `locator_generation` and `locator_digest` over the canonical locator text |
| `recipient_grant_revision`, `expires_at` | Current recipient device approval revision and an expiry within both approvals |
| `team_bytes`, `team_parallel` | Fixed team limits, at most 16 MiB and eight active contributions. Each artifact is at most 256 KiB. The same aggregate limits apply per local owner. One local instance can hold up to four active contributions across teams. |
| `allow_origin_cancel` | Explicit boolean controlling remote cancellation by the origin. The recipient always retains local stop. |
| `goal` | Optional, only for `assistant_work_v1`. The ID of the active goal that is handed over. Then `request.plan_id` and `request.step` are both `goal`, `request.plan_revision` is the revision of the goal, the brief begins with its statement and the criteria are its acceptance criteria in order. |

Run one authorization on each machine in the relevant profile. The recipient can authorize before the origin requests admission. No local evidence path crosses the wire.

```sh
# On the origin
harw --json uia team --device "$origin_device" peer --spec "$grant" authorize --side origin --from "$source_file"
# On the recipient
harw --json uia team --device "$recipient_device" peer --spec "$grant" authorize --side recipient --from "$recipient_file"
# On the origin after both approvals
harw --json uia team --device "$origin_device" peer --spec "$grant" request
harw --json uia team --device "$origin_device" peer --spec "$grant" execute
```

The [origin journal](../../../harw-cli/src/personal_uia_team/peer/journal.rs) commits the reservation and unresolved action before dispatch. The [recipient](../../../harw-cli/src/personal_uia_team/peer/jobs.rs) admits one deterministic JobStore work ID, one attempt, zero model tokens, zero tool calls and at most 300 seconds. Execution requires the placement returned by admission. The recipient marks the read boundary durably and commits the job outcome before returning the receipt. The origin requires its own prior execution request and independently recomputes the digest, byte and line counts, longest line in bytes, lines with trailing whitespace and final newline. No source text, model output or private context is in a receipt. A superseded plan suppresses findings. This operation grants no workspace edits, external actions, subordinate delegation or plan completion.

Use the same grant and occurrence on loss of contact. The following are separate actions.

| Command after `peer --spec "$grant"` | Effect |
|---|---|
| `receipt --side origin` or `receipt --side recipient` | Inspect the local projection, outstanding mutation and accounting. |
| `accounting --side origin` or `accounting --side recipient` | The original enrolled owner can inspect only held and settled bytes and status flags locally after pause, expiry or revocation. |
| `reconcile` | Query the original placement or outcome on the recipient. A missing reply or unseen job retains the reservation. |
| `hand-over --to NODE` | For `assistant_work_v1` only. Hand the approved plan step or goal to the node named in the grant, once. Repeating it returns the same receipt. Delivery and lookup continue in the background. The recipient can decline or let it wait. |
| `cancel` | Persist an origin stop request and ask the recipient to cancel the precise occurrence if permitted. The answer is the real remote state, which can also be completed or failed. For handed-over work an unanswered request is repeated in the background. |
| `stop` | Fence one occurrence locally as recipient, including after grant expiry. No result disclosure follows from stop. |
| `revoke --side origin` or `revoke --side recipient` | Permanently withdraw that local authorization. A revocation does not prove that the remote job stopped. |
| `recover --side origin` or `recover --side recipient` | Following an epoch change, explicitly authorize observation and cancellation of the old attempt while the same grant and device binding remain valid. Fresh execution stays fenced. |

An unresolved read retains its full charge. A verified review charges actual bytes once. Confirmed cancellation before work releases the unused reservation. Conflicting receipts, changed peers or changed grant bytes cannot replace the original occurrence. A team shares one plan and budget per local owner, with at most 256 journal entries. Independent disconnected owners have no common global spending pool. Keep the owner journal and its separate checkpoint together in backups. A missing or mismatched checkpoint blocks new spending. Each Internal operation journal also checks its own digest against a checkpoint retained with the local job.

## Internal attempt channels

The following services use a separate direct attempt enrollment. A [typed operation](../../../harw-protocol/src/internal_probe/runtime.rs) has its own negotiated route, request scope, sequence and local permission on both sides. A [direct receiver](../../../harw-cli/src/session_listener_internal_probe/child_info_recipient/direct.rs) holds the signing material for this exchange. It cannot accept sealed ChildInfo delivery. Existing sealed and broker delivery have separate credential purposes and custody. Neither accepts direct operations. Scoped RemoteTools continues to use its own method policy.

| Family | Available grant and return |
|---|---|
| PeerControl | `inspect_peer` returns the selected Owner credential digest. |
| AgentControl | `inspect_lineage` confirms the owner lease commitment. `start_worker` belongs only to the native worker policy below. |
| AgentMessages | `ask_parent` selects one pre-authorized question and at most eight possible answers. Only the matching choice index can return. `worker_questions` belongs only to the native worker policy. `worker_messages` also belongs only to that policy and carries the lookup and acknowledgement of parent messages. |
| AgentEvents | `read_events` selects a fixed cursor. The response has up to 16 events or a gap with retention bounds. `worker_progress` belongs only to the native worker policy. |
| AgentHandoff | `handoff_digest` requires the exact digest of the local completed answer. `worker_result` and `worker_body` belong only to the native worker policy. |
| WorkControl | `verify_artifact` rechecks a single object using fresh, independently scoped read-only admission and returns the job and lease evidence. |
| Artifacts | `read_artifact` names one digest and byte count. The receiver verifies the complete object before publishing it. |
| OwnerCoordination | `reconcile` names an earlier one-based grant sequence. It can recover an existing receipt and cannot submit the effect. |

1. Keep the two [enrollments](../../../harw-cli/src/session_listener_internal_probe/child_info_local.rs) in separate owner-only directories. The owner pins the sender transport key, `issuer.pub`, `sender.credential`, `recipient.credential` and `recipient-signing.seed`. The sender pins its own and the route's transport keys, the same issuer and endpoint credentials, plus `sender-signing.seed`. The endpoint issuer must explicitly enroll the Runtime and Owner for Direct use. Service signing keys stay under AuthHub. Each direct exchange requires endpoint signatures bound to the current authenticated transport, exact attempt and owner epoch.
2. On the owner, set `HARW_INTERNAL_ATTEMPT_DIRECTORY` to an existing private root. After the child and lease exist, install an owner-approved `grant.toml` atomically in one of the slots `0` through `15`. Its top level provides `job_root`, `lease_commitment` and `channels` with the absolute path of the separate operation manifest. Its `[grant]` section binds the precise runtime credential, owner credential, child, parent, root, owner job, attempt, tenant, workspace, grant revision, policy revision, validity and owner epoch. The grant revision is the held lease epoch. The job store lives under `job_root/jobs`. The direct handler needs no recipient decryption seed or sealed ledger. A rejected slot requires a fresh file installation. Removing the slot retires its authority.
3. For an independent local JobStore worker, set `HARW_WORKER_ATTEMPT_DIRECTORY` on the sender. Before the selected claim, prepare the private subdirectory `<digest-of-local-work-id>/<attempt>-<lease-epoch>`. The sender writes a single `lease.json` with the local job session, public attempt commitment and expiry under the live lease. It waits up to 60 seconds inside its existing execution budget for the operator's `grant.toml`. An unselected local job does not wait. A selected slot with invalid material blocks the job. The [sender grant](../../../harw-cli/src/job_worker/child_info_sender.rs) carries that exact `runtime`, the local `execution_session`, the Owner's `lease_commitment` and scope, Direct route and the path `channels`. The same independent `runtime` is part of both operation policies. Each host checks its own JobStore. A lease nonce never leaves its store.
4. Each private operation manifest has a local `directory` and identical `[policy]` on both sides. The policy binds the shared authenticated context, revision, owner lease commitment, optional separate runtime proof, root, parent, child, owner work ID, attempt, owner epoch, expiry and at most 16 enumerated grants. The policy commitment covers their order. Stage artifacts as private files in `directory/artifacts/<digest>` on the owner and pre-create `directory/received` on the sender for approved reads. Transfers use 64 KiB chunks with a 256 KiB total limit. Streams have a 32-request ceiling. The [journal](../../../harw-cli/src/session_listener_internal_probe/attempt_journal.rs) retains 32 recent events and bounded operation observations.
5. The existing `HARW_WORKER_CHILD_INFO_CONFIG` and `HARW_SEALED_CHILD_INFO_CONFIG` can select an already provisioned exact configuration. Startup recovery on the sender uses the configured original path, the still-live claim and a separately granted receipt lookup. With `channels` absent, sealed delivery retains its own mandatory ledger, checkpoint floor, keys and freshness checks. Never combine operation channels with receipt-only or broker grants.

## Embedded transport profiles

The deployed profile, compiled features and integrity-bound artifact manifest must agree. For native network entries set `HARW_EMBEDDED_TRANSPORT_PROFILE`, `HARW_EMBEDDED_TRANSPORT_CONFIG` and the separate `HARW_EMBEDDED_PUBLISHER_KEY` path. Use absolute private directories and single-link owner files. The [deployment JSON](../../../harw-runtime/src/deployment/network.rs) carries version 1, deployment `coding`, the exact profile, bundle and running executable digests, agent ID, publisher key digest, expiry in Unix milliseconds and a closed `entry` object. Place the detached ML-DSA-65 signature in `artifact.sig` beside the deployment file. The publisher signs the exact bytes produced by `publisher_statement(profile, bundle, executable, agent)`. Replacing a retained file requires fresh admission. Network deployment never grants Hub execution.

| Profile | Entry and required authority |
|---|---|
| `offline` | Existing offline execution without network commissioning. |
| `local-broker` | Existing Linux brokered worker mount and authenticated local IPC for the approved native or container runner. |
| `client` | Native UIA `attach --host` with the exact selected alias, local caller key, remote node, Onion-only locator and pin-file digest. |
| `client-gateway` | Always-on foreground `gateway` with an existing pinned Client identity, locator generation and peer file. |
| `dual-plane` | The gateway also pins its Internal settings digest. Both isolated publications must be live. Only an explicit child policy enables the remote backend. |
| `agent-outbound` | Native one-turn CLI worker, Outbound Internal only, with the Owner and exact job lease. |
| `agent-peer` | The same one-turn worker plus a separate approved Internal peer publication with independent identity, keys and state. Its published surface is the authenticated probe. |

Before the first ClientGateway or DualPlane deployment, provision the node signing key in the local AuthHub and select its node ID and private Onion directory in the gateway configuration. A plain Onion-enabled `harw admin onion-client-identity provision` creates the Client identity offline, pins its first locator and writes the encrypted backup. This command accepts only fresh directories and refuses Agent Tools, restore and rotation. Use the resulting `locator` and generation 1 when commissioning the gateway and the client. Never copy a service signing key to a client.

### Remote child and worker start

For a DualPlane parent, pin the private child-policy file digest as `entry.child_policy` and set `HARW_EMBEDDED_REMOTE_CHILD_POLICY` to that file. Set up the live attempt directory above. The [child policy](../../../harw-cli/src/gateway/embedded/children.rs) fixes version 1, a one-use revision, tenant, device, caller node and key, hosted root, workspace, isolated job root, child role, worker node and key, one `start_worker` permit, a wall-clock limit and expiry. Pre-create private `jobs`, `workspace`, `dispatch` and `dispatch/jobs` subdirectories under the job root. Keep time for enrollment inside the parent limit. The permit selects the worker profile, signed agent and artifact, digest of one pre-staged task, maximum tokens and maximum run seconds. The owner limit must be larger than the worker run and fit the parent budget.

The [supervisor ceiling](../../../harw-mcp-server/src/supervisor.rs) also applies here. The owner has at most 600 seconds in total and 200,000 tokens. For example, grant the worker 360 seconds inside a 600-second parent and complete commissioning and initial negotiation during the first 240 seconds. A smaller artifact or parent budget remains binding.

The gateway requires a revalidated human device with the matching tenant, node, key and Operator ceiling. The [dispatch queue](../../../harw-runtime/src/deployment/network/dispatch.rs) is private to the selected root. The durable delegate job uses the device actor and a single attempt. The gateway admits the exact worker through JobAdmissionService, binds the existing root and live child to the held claim and reserves usage. Reusing the policy revision cannot start a second child for that occurrence. Replacing the device or changing its role withdraws that grant. A stored delegate snapshot alone cannot start a worker after restart.

The owner writes a private `worker_reserved` sidecar, including the public work and lease commitments needed to finish enrollment. The reserved owner claim can also be supplied independently by a trusted Worker job with exactly one `embedded_worker` field. That path requires a separate private `HARW_EMBEDDED_OWNER_ATTEMPTS/<digest-of-work-id>.json` matching version 1, tenant, workspace, submitter, work ID, attempt, expiry and permit. Its required `lineage` pins the root, parent, child, runtime node and runtime key. An invalid or unrecognized worker claim fails closed.

Three grants are required in order on the Owner and native worker, namely `start_worker`, `reconcile` with subject 1, then `worker_result`. They can be followed, in this order and each at most once, by `worker_body` (`bytes`, at most 262144), `worker_progress` (no fields), `worker_questions` (`seconds`, at most 600, and the boolean `approvals`) and `worker_messages` (no fields). Both independently installed policies, the Owner's operation manifest and `[policy]` in `worker.toml`, must list identical grants because the policy commitment covers them and their order. The policy with only the three required grants stays valid. With `worker_body` the worker sends the answer text in pieces before the handoff. `worker_progress` allows droppable status lines, at most one per 30 seconds. The present tool-free worker sends no question or approval request, so `worker_questions` has no effect yet. An answer would never change the worker's rights. With `worker_messages` the worker looks up at most 16 text messages of its parent agent per attempt, each at most 4 KiB, and records their ids durably. They are agent text, never human input or an approval, and change no lease, budget or right. A message is queued, admitted, delivered and consumed, and at the end it can be not consumed or uncertain. An open question of the child is answered instead. The present worker has one model round, so a message reaches at most admitted and ends as not consumed; no model reads it. Without the grant, and before the child has started or after it ended, the parent's message is refused and nothing is queued. For an ended child this describes the mailbox: an `agent.message` without `message_id` to a child that completed and can be resumed starts a continuation instead. Both sides need a version that knows the grant, because an older one rejects the policy. A native worker has no separate local JobStore lease. Its deployment `entry.settings` pins the digest of [worker.toml](../../../harw-runtime/src/deployment/network/worker/identity.rs). Beside that file install the approved UTF-8 `task.txt` of at most 16 KiB, issuer public key, both credentials, route transport public key and sender signing seed. Pre-create private `directory/state`, `directory/cache` and `directory/session` subdirectories and provide AuthHub access for the selected service key. Reserve `directory/session` exclusively for this worker's home and working directory. History is ephemeral. The worker has one model round, no tools and no project or memory context. Start the selected native CLI worker without a prompt, listener, child-protocol override or degraded-mode switch.

In `worker.toml`, select one [provider](../../../harw-config/src/provider_toml.rs) under `[provider]` and one [model](../../../harw-config/src/model_toml.rs) under `[model]`. Use the exact provider name and model ID from the signed worker's `[models]`. Supply a credential through `auth = "env:WORKER_TOKEN"` with that variable named in the artifact's `required_env`, or explicitly configure `auth_header = "none"` for a supported credential-free provider. Keep keys, literal headers and alternate providers out of this file. The [worker provider](../../../harw-runtime/src/deployment/network/worker/model.rs) uses a single dispatch with live HTTP admission. It reserves one token per estimated input byte before capping generation and requires measured prompt and output usage before settlement.

The independent worker verifies both the authorized launch and a current Owner receipt before admitting one exact turn. The owner accepts one boot nonce across restarts. Initial Onion dialing allows up to 120 seconds and an AgentPeer publication allows up to 240 seconds within the same total worker budget. Each renewal uses a fresh signed challenge bound to the boot nonce. The worker checks again before model dispatch. A stale proof, expired lease, revoked enrollment or disconnected owner stops execution. A successful handoff records the digest and charged token count. The parent receives the text once it matches the digest in the signed handoff. Without `worker_body`, above its size or after an incomplete delivery, a non-empty answer ends the child as failed with its measured usage and no text. A lost piece may be sent once more. The handoff itself is never repeated. A failed or interrupted handoff retains uncertain spend and cannot start another worker, execute a local child or run a command. Native network profiles do not start an unbrokered container.

#### Let the gateway start the worker

Without further settings the gateway reports `awaiting_worker` and an operator starts the worker, as described above. The child policy can instead name a launch profile with `launch = { path = "…", digest = "…" }`. The gateway then starts one container for each admitted attempt and removes it afterwards. The child cannot choose or change any value of the profile.

The private TOML or JSON file sets:

- `engine`, `socket` and optional `peer_uid` of the local container engine. Without `peer_uid` the engine must run as the user of the gateway.
- `image` by digest, `program` as the absolute path inside the image, and `network` (default `bridge`).
- `memory_bytes`, `pids`, `boot_seconds`, `drain_seconds` and `stop_grace_seconds`.
- `executable`, `publisher_key` and `signature` of the signed worker artifact, and `task`.
- `slot`, `state`, `issuer_directory`, `owner_node`, `owner_transport_key`, `worker_transport_key` and `worker_transport_seed`, plus the enrollment and policy revisions.
- `provider` and `model`, and the optional grants `body_bytes`, `progress`, `questions` and `messages`.
- `idle_seconds`, the time a verified image stays trusted. No worker keeps running for it.

Create the chosen slot directory below the attempt directory before the first start, private to the user of the gateway.

Every attempt gets new keys and credentials. They reach the container only over its standard input, never through the image, arguments or environment. The gateway writes the launch record before it contacts the engine. At the end it withdraws the grant, stops the worker and asks the engine to confirm that no container is left. Without that confirmation the record stays `uncertain`, the worker is not started again and no other worker starts. After a restart the gateway settles leftovers and starts nothing by itself.

Limits:

- Only the `agent-outbound` worker profile, without `worker_address`.
- No artifact with `required_env`. The provider needs `auth_header = "none"`, because a launched worker cannot read a provider token yet.
- One launched worker at a time per gateway.
