# 19 — Multi-UIA collaborative work: contracts, scheduling and evidence

This design extends 02, 06, 08, 12, 13, 16–18. See the [local team walkthrough](#local-team-walkthrough) for the implemented part of C-B. C1 describes the historical PR180 snapshot a5bd7629e68ed13717267cb2e3f8aa4bfc8bae36. The example uses synthetic names, budgets and tasks. Running the owner commands changes local state.

## C0. Purpose and invariants

An owner may have multiple independently persistent UIAs working concurrently, with different identities, learned work styles, models, memory profiles, and home coordinators. Each can converse freely with the owner while its jobs run. A selected UIA may request a scoped contribution from another only via explicit owner-authorized cooperation. A team is a temporary or durable grouping of instance references and approved work resources, not a new identity, shared memory root, or authority. Keep one root-orchestrator per execution tree and one authoritative coordinator per persistent instance. Do not mount arbitrary cross-agent communication, weaken role ceilings, or give one UIA control over another's personality, memory or settings.

## C1. CURRENT seams and gaps

- [WorkDriver](https://github.com/mm9942/Harwness/blob/a5bd7629e68ed13717267cb2e3f8aa4bfc8bae36/harw-plan-bridge/src/work_driver.rs) is a pure planning/supervision decision core with plan readiness, disjoint write scopes and bounded parallel work. It does not own cross-instance dispatch, transaction state, or identity.
- [JobAdmissionService](https://github.com/mm9942/Harwness/blob/a5bd7629e68ed13717267cb2e3f8aa4bfc8bae36/harw-core/src/admission.rs) resolves scope and budgets under trusted policy, has deterministic idempotency per actor/tenant/workspace/key and rate limiting. Its capacity queue is an asynchronous local mechanism, not distributed reservation or durable fleet scheduler.
- [RuntimeAgentJobSubmitter](https://github.com/mm9942/Harwness/blob/a5bd7629e68ed13717267cb2e3f8aa4bfc8bae36/harw-runtime/src/agent_job_wiring.rs) owns detached child work via the existing durable job ledger; [StoredJob](https://github.com/mm9942/Harwness/blob/a5bd7629e68ed13717267cb2e3f8aa4bfc8bae36/harw-job-core/src/stored.rs) holds resolved scope, input, lease and terminal outcome. Do not create another worker execution engine.
- [OwnerDirectory](https://github.com/mm9942/Harwness/blob/a5bd7629e68ed13717267cb2e3f8aa4bfc8bae36/harw-cloud/harw-cloud-gateway/src/owner_directory.rs) is the Root-Hub durable generation authority for one provisioned store; explicitly not an authenticator or location cache. Reuse its fencing principles, not an assumption that it already admits assistant instances.
- [Background results](https://github.com/mm9942/Harwness/blob/a5bd7629e68ed13717267cb2e3f8aa4bfc8bae36/harw-core/src/turn_loop/background_results.rs) persist producer-bound results before ACK. Cross-node/instance delivery must independently authenticate source and recipient; existing path cannot simply accept client-provided results.
- [Delegation policy](https://github.com/mm9942/Harwness/blob/a5bd7629e68ed13717267cb2e3f8aa4bfc8bae36/docs/design/delegation-capabilities.md), [organization](https://github.com/mm9942/Harwness/blob/a5bd7629e68ed13717267cb2e3f8aa4bfc8bae36/harw-agent-dsl/src/organization.rs) and [role](https://github.com/mm9942/Harwness/blob/a5bd7629e68ed13717267cb2e3f8aa4bfc8bae36/harw-registry-defaults/knowledge/roles/uia.md) prohibit unbounded peer communication and additional roots. Plan 17 adds owner-level application cooperation, not a role exception. [PL-90](../90-intent-driven-composed-agents/05-error-learning-and-run-isolation.md) keeps sibling contexts and lessons separated.

## C2. Typed team-work projection

Reuse existing Goal/Plan/WorkId and artifact references as canonical work state. Proposed coordination records, not duplicate job truth:
- CollaborationRef: owner-bound ID, participating instance refs and authorized coordinator for this particular goal, goal/plan ref + revision, task scope, evidence-sharing policy, overall budget and deadline, current authority epoch. Group membership alone grants nothing.
- ContributionSpec: stable plan-step ID and revision, recipient instance, intent/expected return schema, admitted workspace/artifact refs with revisions, dependency IDs, read/write partition, verification criteria, deadline, budget ceiling and delegated context selectors. A read-only independent review cannot silently become an implementation request.
- PeerGrant: exact requesting and receiving verified instance principal, owner/tenant, allowed purposes, target resources, operation/role ceilings, egress/disclosure policy, permitted budget and concurrency, expiry/revision, required review and cancellation behavior. Separate read of a shared artifact from authority to assign work. Initial same-owner only.
- ContributionReceipt: owning node/epoch, WorkId, immutable intent digest, grant/plan revision at admission, actual status and evidence refs. Status projection can be stale/unknown; actual owner JobStore is authoritative. Final result envelope contains bounded summary, verified artifact refs and digests, actual checks, limitations, unresolved questions and proposed next actions. No private transcript, hidden reasoning, raw role prompt or USER.md.
- BudgetReservation: root collaboration ID, contribution ID, authorized issuer and recipient, finite token/cost/wall/concurrency ceilings, reservation revision and consumption receipt. Work cannot exceed originating request or recipient's own policy. A reservation is accounting, not permission.

All model-authored parts are proposals or task data. Trusted admission resolves actor, target, rights, owner, coordinator epoch and actual scope, current membership and grants. No authority from name, freeform host, URI, role string, claimed user approval, or a peer's self-description. Use authenticated registered route and closed payload schema, negotiated version, byte/page limits, purpose and replay policy. Unknown or revoked target invisible or typed unavailable without exposing other owners.

## C3. Team execution and recovery

Owner selects participating UIAs and either directly assigns contributions or approves a coordinator for one goal. Coordinator decomposes intent into existing plan steps (analysis, independent review, implementation, verification); owner reviews consequential scope/permissions. Pure WorkDriver-like decisions can propose ready nodes based on actual dependency and partition evidence; trusted application admission, not the model, reserves budget and submits. Each UIA then coordinates its ordinary Root/worker tree for its contribution. Parallel read-only reviews need no shared mutable checkout. For write work use existing isolated worktrees/scopes and candidate/merge review, not two UIAs editing an overlapping live workspace. Cross-host file access uses admitted artifact refs, not path guessing. Revision changes invalidate affected dependent work before reuse; a completed result against an older revision is labeled stale until rechecked.

Durable dispatch:
1. Commit contribution intent, deterministic request key and bounded reservation at originating coordinator before outbound dispatch. Derive key from owner/instance + collaboration + contribution revision + logical occurrence, not display name or retry counter.
2. Receiving authority rechecks authenticated grant and actual compatible scope/role/route, rejects stale revision or cyclic ancestry, and admits into current JobAdmissionService/JobStore using trusted submitter and idempotency key. Acknowledge only exact durable receipt; same key/different digest conflict.
3. On lost ACK, reconcile same request/receipt with actual owner; never retry uncertain effects using a new WorkId. Different instance cannot claim existing work simply because a coordinator reconnects. Transport failure is not cancellation, completion or authority failover.
4. Actual execution can park on human approval. Owner acts in exact approval UI tied to owning session/turn/request, args digest, scope and expiration. Coordinator can display scoped pending request, not answer or synthesize approval. Personal chat remains independent.
5. Result commit before ACK with source/recipient identity, lease/epoch, digest and scope validation; coordinator links to plan node and evidence, verifies required checks, reports real outcome. No trusting a completion statement without verification. Duplicate delivery deduped; conflicting bytes rejected.
6. Explicit cancel/replan revokes unadmitted contributions, requests cancellation of exact admitted WorkId where authorized and reconciles final status; release unused reservation only after terminal/verified no-admission receipt. Unknown reservations remain held conservatively or require explicit reconciliation; never double-spend on timeout.
7. For overlapping updates, project owner or approved coordinator admits only compatible write partition; final artifact application follows existing WorkDriver/plan/cycle write admission and human approval. A team result can be partial or blocked, not automatically successful because all participants replied.

Per-collaboration and owner budgets: one admission authority reserves a finite pool, partition to contributions, reserve before dispatch, target may further narrow but cannot mint a new pool. Child budgets and retry usage accounted against originating contribution; avoid counting the same consumption twice in root summary. Reserve bounded amount while source offline; no unattended additional work on partition. Local-only independent instances cannot consume a shared remote pool without authenticated coordination. Proposed v1 conservative single-writer reservation ledger with no distributed multi-primary budget; verify actual token/cost instrumentation/provider unknowns and reject work that cannot enforce hard required ceilings. Global owner budget is only guaranteed within one configured authority domain; independent offline devices have independent explicit budgets, not fake global synchronization. Fair per-instance admission and foreground conversation priority; no arbitrary number of agents due to model output. Nested peer delegation off by default; future depth/cycle/causal caps require explicit design review.

## C4. Collaborative knowledge and learning

Owner chooses evidence per contribution: task brief, pinned source/revision, approved shared notes, output artifacts, actual findings/limitations. Each recipient gets its own scoped context via existing context providers; no concatenation of all assistant histories. Independent review can deliberately exclude the first result until reviewer forms initial findings to reduce anchoring. Synthesis then attributes evidence, disagreement, uncertainty and unresolved checks, rather than averaging model confidence. User sees who contributed and can ask each directly. Selected lessons may be promoted to shared Knowledge by explicit scope/grant, source and verification; recipient output is not direct owner feedback for another UIA's learned preferences. Every UIA learns independently via 18. Corrections/revocations invalidate future reuse and derived records within controllable storage. No automatic collective identity or personality merging.

Synthetic example:
- Owner asks personal UIA A for analysis of a pinned release. A requests authorized researcher B to inventory sources and reviewer C to identify risks independently. Read-only grant; each has finite separate contribution budget and exact source revision.
- A receives B/C receipts and findings; verifies sources, presents disagreement and suggests alternatives. No write operation or build triggered by analysis.
- Owner approves implementation on isolated branch. A requests governed execution through ordinary root/worker paths; reviewer evaluates resulting artifact and test receipt. If source branch changes, mark old review stale.
- During all of this the owner chats about unrelated everyday matters with A or B. User-facing replies follow that assistant's persona and relevant memory. Activity and Inbox keep work state, no forced task recap.
- B learns owner prefers exact evidence in research; C learns critique should distinguish uncertainty. Nothing is promoted globally without explicit share.

## C5. App and operations

Settings: manage UIA list and lifecycle (17), optional group, exact cooperation grant and budget, shared context preview, source/destination restrictions, pause/revoke. Activity: actual independent tasks and receipts, contribution graph/blocked reasons, last verified state and source links. Owner can assign, compare, request clarification, change plan via revision, cancel exact work. Ordinary chat remains default; team work view optional. All clients consume same authorized data, private device metadata excluded. Existing Agent Internal/Client planes retain purpose and pin checks; inspect actual merged protocol and grant paths before adding narrow versioned cooperation port. No unrestricted model-to-model messaging or raw RPC command bridge.

## C6. Delivery and tests

C-A owner-direct parallel instances on same host with distinct per-instance authority, memory and profile; no peer calls. C-B explicit team plan and shared artifact grants with read-only contributions, deterministic coordinator state and provenance. C-C authorized cross-instance request and receipt, owning target admission, bounded reservation, durable dispatch/reconciliation and cancellation. C-D real two-node authenticated transport with revocation, source/target epoch changes, stale/offline results; then optional write-partition/review integration. C-E user-facing team management across app/CLI/TUI/Web and real physical/provider/transport acceptance.

Tests: wrong tenant/instance/epoch/grant, same-name collision, no peer visibility absent grant, stale approval, model forged scope, direct peer route denied, request cannot widen originating or target ceilings, budget reserve/release and retry accounting with lost ACK, partition prevents double admission, concurrent conflicting write scopes, stale artifact, duplicate/conflicting result, blocked approval while personal chat remains available, independently evolving learned profiles, private sources never sent; no cross-user collaboration in v1. Test fake clock, crashes at every persist/dispatch/ACK boundary, exact cancel and revoke, queue bounds and aggregate reservation cap. Verify existing run-local organization invariants and native role/schema gates. Track actual source receipts and verification, not model assertions.

The runtime and application compose the instance directory, admission, reservations and team view. Plan, goal and WorkDriver own decisions and the task graph. Job stores own execution, and memory and knowledge stores own evidence. Protocol, SDK and remote expose authenticated operations to thin UI adapters. The DSL and compiler retain static role and organization checks. Keep fleet scheduling and storage dependencies out of generic job core and privileged DoD. Preserve the safe Rust baseline.

Open decisions include actor mapping at admission, reservation accounting, provider capabilities, store transaction semantics, cross-host fairness, protocol compatibility and the Cargo graph after source merge.

## Local team walkthrough

The [Linux CLI](../../../harw-cli/src/personal_uia_team.rs) and [contribution ledger](../../../harw-plan-bridge/src/team_contribution.rs) at `2829e87c` implement part of C-B. An owner names two instances, publishes a specific file and asks the local coordinator to verify the shared copy. A `verified` receipt proves that its bytes matched the approved digest and limit. Neither assistant gets a message or runs a model. The recipient makes no decision, produces no review and gains no access to private files, memories or conversations. `contribute` admits one durable background job, returns `status.state=admitted` with `work_id` and `worker`, and leaves the plan step unchanged. `plan link` later attaches the receipt as evidence; the step status still does not change. Recipient admission, delegated work and result delivery in C2–C6 remain proposals. This walkthrough describes source behavior and makes no runtime acceptance claim.

### Select the pair and an existing step

Use the Linux gateway with `onion` support, its active home and profile, and an enrolled owner device. The team command refuses a profile where `private-writer-v1` exists. Leave that namespace intact. Work from the trusted project root with plan persistence enabled.

For this example the default plan space already contains plan `release` at revision `4` in the owner's tenant. Substitute the current plan, revision and step below. Choose an `Analysis` or `Verification` step with empty write scope. Superseded or invalidated steps are ineligible. Starting a contribution also requires `Ready` or `InProgress` and all dependencies `Completed`.

Use a private Bash session with Python 3.8+ and `b3sum`. Replace the sample device, stop on any error and keep the directory path for recovery.

```bash
set -eu
umask 077
device=owner-lab
harw project status
harw --json uia list --device "$device"
d=$(mktemp -d "$HOME/harw-team.XXXXXXXX")
printf 'Private team files in %s\n' "$d"
```

Check that the project status is `Trusted`. Select two distinct `instances[].instance_id` values for the same owner and coordinator. Reference export needs an existing `discover` grant for this device on each instance. The example also requires the [per-instance view](../../setup/personal-uia-inspection.md) of `uia list --device … --instance …` for `config_revision`. The device grant revision and the team grant revision are separate.

```bash
issuer='<issuer-instance-id>'
recipient='<recipient-instance-id>'
capture_team_instance() {
    harw --json uia list --device "$device" --instance "$2" > "$d/$1-info.json" &&
    harw --json uia export-personal-reference --device "$device" --instance "$2" > "$d/$1-ref.json"
}
capture_team_instance issuer "$issuer"
capture_team_instance recipient "$recipient"
```

### Prepare and review the exact inputs

Use a fresh team ID for this example. Team IDs and step IDs use up to 96 ASCII letters, digits, dots, underscores or hyphens. The helper reproduces the [project key](../../../harw-home/src/project.rs) for a normal UTF-8 project root, keeps the full coordinator references and creates a 12-byte synthetic file. Each JSON specification must fit in 8 KiB. The example requests 64 bytes under a 256-byte grant and a 512-byte team budget. The maximums are 256 KiB per artifact and 16 MiB per team.

```bash
python3 - "$d" "$device" "$issuer" "$recipient" <<'PY'
import json, os, re, subprocess, sys
from datetime import datetime, timedelta, timezone
from pathlib import Path

directory, device, issuer, recipient = sys.argv[1:]
d = Path(directory)

def digest(data):
    return subprocess.check_output(["b3sum"], input=data).decode().split()[0]

def peer(role, expected):
    info = json.loads((d / f"{role}-info.json").read_bytes())
    ref = json.loads((d / f"{role}-ref.json").read_bytes())
    if (info["device"], info["instance_id"], ref["key"]["instance_id"]) != (device, expected, expected):
        raise ValueError("Check the device and selected instance")
    return dict(instance=ref, config_revision=info["config_revision"])

a, b = peer("issuer", issuer), peer("recipient", recipient)
if issuer == recipient or a["instance"]["key"]["scope"] != b["instance"]["key"]["scope"]:
    raise ValueError("Choose distinct instances in one owner scope")
if a["instance"]["coordinator"] != b["instance"]["coordinator"]:
    raise ValueError("Check the coordinator identity and epoch")

root = Path.cwd()
name = re.sub(r"[^a-zA-Z0-9_-]", "-", root.name)[:40] or "root"
project = name + "-" + digest(os.fsencode(root))[:12]
common = dict(team_id="release-lab-7", project=project, plan_id="release",
              plan_revision=4, step="verify-evidence", contribution_revision=1,
              occurrence=1, issuer=a, recipient=b)
data = b"build=lab-7\n"
(d / "evidence.txt").write_bytes(data)
artifact = dict(digest=digest(data), max_bytes=256)
until = datetime.now(timezone.utc) + timedelta(minutes=15)
grant = dict(common, artifact=artifact, revision=1, revoked=False,
             team_bytes=512, expires_at=until.isoformat(timespec="seconds"))
request = dict(common, artifact=dict(artifact, max_bytes=64), grant_revision=1)
for name, spec in [("grant", grant), ("request", request),
                   ("revoke", dict(grant, revision=2, revoked=True))]:
    (d / f"{name}.json").write_text(json.dumps(spec, indent=2) + "\n")
PY
cat "$d/grant.json" "$d/request.json"
b3sum "$d/evidence.txt"
```

Check the ordered pair, revisions, plan, occurrence, 15-minute deadline, digest and byte limits before acting. `grant` commits immediately. Omit `--expected` only when creating revision 1. Keep the original files private and unchanged, including the narrower request limit. Rebuilding the grant changes its expiry.

```bash
harw --json uia team --device "$device" grant --spec "$d/grant.json"
harw --json uia team --device "$device" receipt --spec "$d/request.json"
```

Expect `{"revision":1,"revoked":false}` and initially `null` for a fresh authorized occurrence. Choose **one** of the following paths.

### Verify the shared copy

```bash
harw --json uia team --device "$device" publish --spec "$d/grant.json" --from "$d/evidence.txt"
```

Check that `publish` returns the approved `digest` and `bytes=12` before contributing.

```bash
harw --json uia team --device "$device" contribute --spec "$d/request.json"
harw --json uia team --device "$device" receipt --spec "$d/request.json"
```

`contribute` returns `status.state=admitted`, a `work_id` and `worker=started` or `worker=not_started`. The check runs in the background. Repeat `receipt` until `status.state` is `verified` or `failed`; before that it shows `admitted` or `pending`. If the worker was not started, repeat the exact `contribute`: it resumes a job that has not started and never repeats a started read.

On success, compare the receipt's `request` with the submitted request. `intent` commits to that request. `status.state` is `verified` and `status.evidence` contains the published digest and byte count. The ledger charges 12 bytes while `reserved_bytes` retains the original 64. A missing or mismatched copy can consume the attempt as `failed`. Inspect `status.state` even when the CLI exits successfully.

### Cancel before reservation

```bash
harw --json uia team --device "$device" cancel --grant "$d/grant.json" --spec "$d/request.json"
harw --json uia team --device "$device" receipt --spec "$d/request.json"
```

Cancellation needs the exact current grant and request. It can succeed before publication. It competes with reservation under one lock. Success records `status.state=cancelled_before_dispatch` with `reserved_bytes=0`. An exact authorized replay returns that receipt without reading evidence.

Cancellation also stops an admitted job. `status.state=cancelled` with `started=false` releases the reservation, while `started=true` keeps the full charge. For a `verified` or `failed` contribution, or an older `pending` entry without a job, cancellation reports `contribution already admitted, check the exact receipt` and preserves the charge.

### Recover from a timeout or revoke

- After contention or a lost `contribute` or `cancel` reply, restore `device` and `d` if needed and run only the `receipt` command above with the original request. It observes one authorized snapshot without starting work. A `null` snapshot can race with admission. `cancelled_before_dispatch`, or `cancelled` with `started=false`, confirms that nothing was read. Never change the occurrence to retry an uncertain effect. An exact authorized replay returns the recorded state. Changed inputs for an occupied occurrence conflict or lose authorization.
- Active grants must be unexpired both at admission and just before commit. If the deadline check before committing the reservation fails, there is no new entry. A failed check after reservation blocks dispatch and leaves `pending`. Expiry during the read or before the result commits can also leave `pending` even if the bytes were read. Both `pending` and `failed` charge all 64 bytes here. A new grant cannot resume or refund that attempt.
- A result or cancellation can commit before its reply is withheld at expiry. Expired, revoked or replaced grants block lookup with the old request. After a coordinator restart, `receipt` and the cancellation of an already admitted contribution accept the original earlier epoch, while starting work does not. Both stay subject to current identity, catalog, plan and grant checks. Keep unresolved outcomes explicit.
- An older `harw` binary cannot read a ledger that contains `admitted` or `cancelled` entries. Do not return to an older version with such a ledger.
- To revoke revision 1, review the prepared replacement first. The current owner can revoke even after expiry if the other checks still hold. Revocation prevents further use of that grant. It preserves prior charges and published evidence.

```bash
cat "$d/revoke.json"
```

After review, commit the revocation and check for `{"revision":2,"revoked":true}`.

```bash
harw --json uia team --device "$device" grant --expected 1 --spec "$d/revoke.json"
```

For the same step, contribution revision and occurrence, each replacement keeps the ordered instance keys and increments the preceding grant revision by one. Each owner's team ID binds one project, plan ID and byte budget. Installing a grant for a newer plan revision clears earlier grants and retains recorded charges. The [ledger tests](../../../harw-plan-bridge/src/team_contribution/tests.rs) cover races, restart, deadlines and uncertain reads.
