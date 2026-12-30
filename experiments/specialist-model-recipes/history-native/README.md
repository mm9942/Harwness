# Local history verification

Goal, Plan and Job history are independently selected products. The native
compiler source and CPU fixtures do not certify a built binary, a running
host, or trained-model quality. One original hosted WorkTurn consumes only
its explicitly reviewed purpose; other purpose pools are independent across
turns, not additional permission inside the same turn.

Use a clean authorized Linux checkout at a verified commit containing the
Job owner fixture, e.g. `6ee3ac7818d13f45932b54be30546c8747b90a77` or later,
with the repository-pinned Rust toolchain already installed. The narrow
first test is:

```sh
cargo test --locked -p harw-cli --lib --features native-local-job-history \
  native_advisory::job_history_owner::tests::actual_process_history_links_and_encodes_once -- --exact
```

A default-feature workspace pass, a run of zero tests, or another module
using the same test basename is not this receipt. V2 receipts require the
fully qualified Rust test and the exact libtest count and outcome.
The optional wrapper in this directory executes one explicit lane and
requires a full expected SHA; use a receipt file outside the checkout:

```sh
python3 experiments/specialist-model-recipes/history-native/verify_history_lanes.py \
  --checkout . --expect-head <verified-full-commit> --lane job-owner \
  --receipt /tmp/harw-job-history-receipt.json
```

Use `--offline` if dependencies must be cached. The fixture uses synthetic
coefficients and an actual local Linux process; its result can validate the
owner/encoding/readback seam, not learned quality. Other narrow lanes verify
the real durable Goal/Plan-to-CPU projections (goal-source-cpu and
plan-source-cpu), source-byte split, single-use turn arbitration, human
witness and compiler rendering separately. The source-to-CPU fixtures do not
exercise an entire live HostedTurn. The new `core-resume` lane exercises the
real ApprovalStore and TranscriptStateStore with a synthetic tool executor,
not an actual WorkDriver scheduler claim. `plan-wal-cancel` exercises
withdrawal at every decoder gate (including after a complete prior frame)
and `plan-source-cancel` repeats that check through the real selected
FilePlanStore WAL. `issued-claim` checks the real claim publication against
the original JobStore allocation, rejected publication and same-directory
reopen. `approved-work-source` checks actual selected Goal/Plan stores under
an issued claim and the pre-claim Ready watch; late pins, missing/forged
journal prefixes, unrelated claims and foreign store receipts are refused.
The turn-arbitration and core-resume fixtures include the live-borrow
retirement boundary. `workdriver-resume-actual` instead uses the registered
WorkDriver operation, ModelToolProvider, real persistent Goal/Plan stores,
Core durable approval parking/resume, approval witness and exact transcript.
It checks that only the valid witnessed enqueue yields a live ApprovedWork
observation of the real Ready job, while an unattested response and a stale
Goal revision do not. This is a trusted isolated fixture with a scripted
model, not a production CoreTurnDriver, scheduler claim or native inference.
None of these receipts asserts that the detached
WorkDriver has an in-process live originating UIA turn. The wrapper does
not compile until explicitly invoked and never uploads logs or starts training.

## Public claim-type compiler boundary

The CLI library sets `doctest = false`. Its documented `compile_fail`
example is not executable evidence. This separate opt-in probe instead
compiles the same public caller twice with `native-work-advice` enabled:

```sh
python3 experiments/specialist-model-recipes/history-native/verify_claim_type_boundary.py \
  --checkout . --expect-head <verified-full-commit> \
  --receipt /tmp/harw-hosted-claim-type-receipt.json
```

It uses the same pinned clean-checkout preflight as the runtime lanes.
Both Cargo invocations are offline, target one example and do not run it.
A fresh positive artifact is required with `&IssuedWorkerClaim`; changing
only the argument type to `&JobClaim` must produce E0308 at the exact
public call, naming the expected and found types. Dependency errors,
missing features, an unrelated compiler diagnostic and cached artifacts
are not proof. A successful compiler receipt is not a runtime test, claim,
host activation or inference result.


## Explicit host composition, not default activation

A selected local embedding can configure
`CoreTurnDriver::into_scoped_hosted_work_driver` once. The synchronous
visitor borrows the exact live driver, session, turn and WorkTurn. The
`scoped-driver-visitor` lane checks that an unmounted session cannot invoke
host code and a retained callback cannot keep a retired driver alive.

A Ready observation by itself has no issued worker claim. A native hosted
review additionally needs the opaque receipt from the original JobStore
instance, the original Ready watch, live scope and lease, independently
linked product and reservation, and exact purpose. The ordinary detached
launcher opens a separate store and owns a separate worker; it is not the
same in-process composition. No default factory is installed. If the
current callback has no already-issued corresponding claim, it must omit
the optional review, not wait, reconstruct a claim, claim a job itself or
transfer the prior in-turn review to a different process. A job-owned
future review would need its own explicit contract and authorization.

The `driver-start-watch` lane checks the read-only original Ready watcher
against an actual issued first claim, a separately opened store and a
different job. The existing `approved-work-source` lane also refuses both
first-revision Goal and Plan reads without the pre-claim watcher. Neither
receipt alone demonstrates physical profile admission or a live scheduler
to hosted-turn handoff; detached execution is still excluded.

### Production handoff: two separate boundaries

`GatewayCoreFactory::build_authorized` in `harw-cli/src/session_serve.rs`
mounts `RuntimeStores.job_store: None` and the separate `agent_job_store`.
The latter is for child execution, not a model-tool job service.
`work_driver.enqueue` in `harw-ops/src/work_driver.rs` requires the ordinary
`Arc<JobStore>` service. The real hosted assembly maintains this separation
(`hosted-ledger-separation` checks its existing regression). Exposing the
entire child ledger to all operations would defeat that contract. A future
explicit hosted enqueue capability needs its own typed service, actual
authenticated root control, and exact original owner and worker store.

There is a second, independent boundary in `DurableJobRunner::run_existing_claim`:
`hold_live_lease` durably renews before the execution callback and
`mechanics::renew` increments the record revision. The startup renewal is
not a WorkDriver journal append. The `driver-start-watch` lane now also
checks that the real standalone renewal and a later append do not allow
reconstruction of uninterrupted history. A future handoff must either
observe the exact physically admitted first claim before that transition or
record a separately typed, publisher-bound startup transition with its own
continuity contract; do not broaden acceptance to arbitrary heartbeats.
There is no production native activation from this lane.

`checked-record-create` exercises the new last-moment no-clobber predicate
in the actual RecordStore: staged bytes, physical ID lock, no published row
on refusal, temp cleanup, collision and quarantine refusal.
`checked-direct-admission` exercises the narrower fresh direct WorkDriver
JobStore publication, refusing launch/checkpoint/approval metadata and
withdrawn publication authority. This is a storage primitive only; the
trusted hosted pre-admission review and scope gate must still supply the
predicate. Existing ordinary admission is unchanged; no host is mounted.

`core-resume` and `turn-arbitration` now also exercise the independent
prepublication gate. The original Core executor scope, root role,
authenticated principal, exact arguments and current witnessed review are
required before borrowing it. The callback cannot transfer its authority
and the final publication spend is separate from the single-use native
advice spend. Withdrawal and failure cannot refund the attempt. The
actual Core fixture uses the real approval store; the executor is still
synthetic. No generic JobStore is exposed or new host activated here.

The `workdriver-resume-actual` fixture now also mounts only the typed
`HostedWorkEnqueueStore`, rather than the generic `Arc<JobStore>`, in the
actual registered operation's isolated fixture context. The same Core
review and checked one-shot publication produce the Ready job only with an
attested exact current Goal/Plan. Unattested, stale, wrong root-session or
ambiguous mounts do not publish; the generic fixture preserves its prior
behavior. The separate capability has no general status/stop/reader
service. This is not a production GatewayCoreFactory installation, a
worker claim or a native model run. The independent Goal/Plan readbacks do
not provide a cross-store atomic transaction.

`hosted-enqueue-assembly` is an explicit isolated runtime composition lane.
The requested owner must be the identical allocation of the child ledger
before and after profile binding, with an explicit named root IR and enabled
persistent plan tooling; the assembly opens the actual resolved project's
FilePlanStore/FileGoalStore/FindingsStore and refuses substituted services.
No released or private/personal/remote context and no generic job service. The separately
selected narrow operation retains only the original always-approved model
surface, without status or stop; a direct command or model call outside
the original approval executor scope still refuses. The actual registered
resume fixture also uses the restricted registry for narrow cases.
The builder does not start a scheduler, authenticate a new host connection,
prove physical profile capacity or install the service in a production
GatewayCoreFactory. The newly mounted planning services are exposed only
to the same root model-tool surface; previous ordinary PlanServices are
unchanged. No new cross-store transaction is claimed.


## Actual profile worker custody

The actual profile worker now holds the original store-issued claim and
the activated physical profile reservation in one private, non-serializable
owner through durable runner completion (not merely until the callback
returns). The activated permit compares the original work, scope, kind,
worker, fencing epoch and nonce commitment; it is not a bearer grant or a
live lease check. The `profile-permit-custody` lane exercises the real
profile index, locks and incompatible original claim identities.
`profile-worker-custody` exercises real JobStore admission, issuance and
profile activation, rejects a reopened handle to exactly the same directory,
and checks that dropping physical custody leaves the durable Running lease
charged for recovery. The existing runner still revalidates the live lease.
These lanes do not prove a running Gateway owns the same scheduler, do not
make the startup lease renewal a journal observation, and do not install
or invoke a model.


## Checked publication and lost response

`checked-publication-stage` exercises actual staging and no-clobber linking
with a test-only post-link sync failure. A visible complete row does not
prove crash durability, and a duplicate ID is not a reason to run the
predicate again; the fixture also discards a successful response and
checks the existing request rather than resubmitting. The normal store
API retains the original error behavior; the new report distinguishes
pre-link failure, predicate refusal, unconfirmed link, linked-but-sync
unconfirmed, and synced-but-unlock unconfirmed. `direct-publication-stage`
checks refusal under the actual JobStore admission and a conflicting ID.
`hosted-publication-stage` exercises error reporting and exact scope/input
readback using an actual admitted row, not a live filesystem failure in a
running Gateway. No failure generates an original WorkTurn observation or
permission to submit again. A durable result missing from the transcript
still needs separate host reconciliation; these lanes do not prove that
Gateway or native model integration is active.


## Original issued startup renewal

The actual ordinary profile worker prepares one non-serializable startup
handoff from the original issued claim while its physical permit is held.
The blocking runner consumes the handoff on the original store, checks
the issued owner's lifetime before publication and at locked readback,
and performs the usual fenced renewal. Dropping the owner revokes a
pending handoff. A mutation that already reached its publication point
may still be durable; it is not retroactively erased.

Only a successful original first-revision-to-second-revision renewal and
exact readback on the same opened store can advance the existing Ready
watch cursor by one separate startup transition. The original turn/lease
deadline is not extended; there is no new observation or permission, and
no source scan before an actual journal entry. The first journal entry
after this transition is at revision 3; without the prepared transition
it is at revision 2. Consumers receive the offset from the same live
cursor, never infer it from stored data. The existing grant revision ceiling
is unchanged. Arbitrary heartbeats, retries across a changed record,
usage updates, missing or retired receipts, and foreign reopened stores
cannot repair a continuity gap.

`issued-startup-publisher` tests the real durable publisher and exact
watch with the positive case, prior arbitrary renewal, wrong store, owner
drop and later unrelated heartbeat. `prepared-startup-runner` exercises
the actual DurableJobRunner callback and durable completion.
`prepared-startup-goal-plan` runs the real Goal/Plan source fixture with
the prepared startup and a later actual journal entry; the pre-start and
old no-startup fixture remain distinct. The profile-worker custody fixture
also uses the exact handoff while the physical reservation is held.
No model inference, production Gateway or source review before a genuine
journal entry is asserted by these fixtures.


The actual WorkDriver reads its claimed state sidecar before its first round.
`claimed-checkpoint-read` checks that this read, including an absent sidecar,
uses the existing live fence without publishing a renewal or incrementing
the record revision. The same opened store is held through readback,
with its existing deadline and bounded lock-contention retries. The
prepared-startup publisher fixture now also uses that read before its
first genuine journal entry. Checkpoint writes still take the original
renewed publication guard; ordinary job heartbeat, usage and other
effect transitions remain separate, not retrospectively treated as
journal evidence.


The actual predecessor-wave seal is also a read-only comparison. It
runs on a blocking worker, with the original immutable input, scope,
authenticated current lease and exact batch receipt compared against
the same locked record. No revision or heartbeat is advanced by this
comparison, no predicate is retried and no later effect is authorized
by the returned boolean. Evidence attachment and other writes retain
their renewal and publication guards. `live-claim-comparison` checks
the actual record lock, unchanged snapshot and refusal of a foreign
token; `sealed-wave-comparison` uses real GoalStore evidence attachment
and a real claimed WorkDriver row, with wrong input, receipts, work ID
and cancellation negative cases. This does not claim a cross-store
atomic Goal/Plan transaction.


## Independent job-owned review proposal

A durable worker has no authenticated originating UIA turn. The new
`job_owned_review` vocabulary therefore describes a prospective one-call
local command-evidence encoding at a selected job revision, exact attempt,
fence, scope and Goal/Plan revisions, retained-coverage digest, linked
asset/release/partition and elapsed-time cap. A zero observation count is
distinct from unknown or fabricated evidence. The retained-coverage
publisher derives the optional descriptor from its existing validated
direct-claim projection; legacy coverage is unchanged if the new
descriptor cannot be represented. Identifiers and lease commitments stay
on the host side, not in the model tensor. No human witness, approval,
reservation, model invocation or new tool is installed by the vocabulary.
The wire fixture rejects hosted, mixed, altered scope/product and stale
attempt/revision proposals; the actual coverage fixture checks the key
against real job/journal readback including unavailable receipts. The
existing deterministic WorkDriver history veto also rechecks the exact
live row after the source comparison without renewal. Any later job-owned
model admission must independently authenticate the review and reserve the
selected product rather than reusing a hosted turn grant.


## Job-owned bounded policy and prospective review custody

The job-level declaration binds the original immutable scope/input and a
stable Goal objective/obligations plus admitted Plan baseline commitment.
Evidence-only Goal revisions may advance within the explicit range; a
changed objective or plan, another attempt/epoch, or another product has
no match. Each material selection still carries its own exact job/source
revision. The typed declaration contains call, per-call and cumulative
wall ceilings, observation/source-byte ceilings and expiry.

The store can prepare one ephemeral local policy request on the original
issued direct claim, using the immutable scope recorded at claim
publication. A future authenticated local TUI ingress must display the
notice and independently supply an explicit ApprovedOnce decision for its
exact request/digest and actual human owner scope; model/other human,
scope substitution, foreign reopened store, rejection or retired owner
cannot resolve it. It is not a hosted-turn witness and is not stored for
recovery. One original attempt may prepare at most one policy. The local
owner deducts a requested invocation and its full wall allocation before
the actual source read, retains a bounded monotonic/lease deadline and
allows one active reservation by mutable borrow. Failure is not refunded.
Revocation and exact current source selection/readback remain distinct;
the request derived from a reservation is still a descriptor, not a
model invocation. The host must enforce the source limits at the actual
reader, independently check its measured bytes and rare material point,
link the product and reserve its resource pool before inference. No UI
route, provider, source reader or model is automatically installed here.
`job-owned-policy-wire` and `job-owned-policy-custody` cover declarative
and operator/owner/counter boundaries, including an intervening ordinary
lease renewal before the job policy resolution and refusal of stale
per-source revision afterward.


The bounded direct journal reader shares one control-document byte
allowance across repeated scans, counts every successful journal/tip read,
and reserves the oversized-read sentinel inside the remaining allowance.
A short budget, cancelled read, invalid chain, record limit or unindexed
tail fails the entire read and retires the budget rather than returning a
partial prefix or retrying. It holds the exact original live read fence,
without renewing it; the ordinary journal API remains unchanged. This
is a journal-only budget, not the aggregate source allowance: the
job record, retained process receipts, Goal/Plan and other filesystem
reads still need to be accounted before a real job-owned model route
can be enabled. `bounded-driver-journal` targets actual appended records.

### Bounded retained-verifier source

`bounded-source-reader` checks the actual private record, sidecar and control
files using a single consumable `SourceReadBudget`. Read bytes are charged
as returned by the filesystem; a growth sentinel is inside the allowance.
A short budget, malformed data or revocation retires the budget rather than
returning an empty/partial source; verified absence is distinct. The reader
uses the existing descriptor and does not create, repair or quarantine files.
The synchronous filesystem calls remain non-preemptible individually.

`bounded-retained-verifier` exercises the separately bounded process receipt
path on the exact retained row/attempt fixtures, including repeated reads and
readback, normal exit vs expectation, exhaustion and malformed receipt. The
new API consumes an already opened verifier store; it does not authenticate
the caller or automatically mount an admission in the worker. The existing
unbounded legacy observer is unchanged. The journal and live claim/Goal/Plan
reads still need to share this same owner-controlled budget before the whole
job-owned model coverage path can claim a total source allowance.

### Physical claim publisher custody

`physical-claim-source` exercises the real worker claim publication on Unix:
the exact descriptor that publishes the lease is retained in the issued
receipt; a byte-equivalent Ready or Running record at a replaced pathname
cannot substitute for it. The original source also stays attached to the
prepared startup, pending policy, claim locks, and publisher-witnessed
journal cursor. A detected replacement retires the issued proof, including
after pathname restoration. Release and claim/checkpoint/journal publications
use the store descriptor that owns their lock. Legacy non-Unix path checks
are unchanged; the bounded model source route has no non-Unix activation.
The fixture is a source contract, not evidence that the full runtime is
compiled or that the aggregate source budget is wired.

### Budgeted issued-worker source

`shared-driver-source` uses the actual issued direct WorkDriver claim and
its physical publisher, an existing shared per-ID lock (no creation,
waiting or renewal), and the same byte budget as the bounded retained
verifier API. It counts both current row reads, the exact direct route
metadata check, and every journal entry and tip read, preserving the same
verified journal parser. It refuses approval/launch/personal metadata
rather than adopting another source. The fixture checks actual filesystem
lengths, repeat reads, short budget, count cap, revoked/foreign owner,
exclusive contention and missing lock without creating a replacement.

This is still a subsystem seam. The WorkDriver coverage builder must call
it and the retained verifier under one owner-confirmed reservation and
shared cumulative budget; the other policy/Goal/Plan reads remain outside
this measured window. No actual model call or policy mount is enabled.

### Actual retained verifier owner

`retained-verifier-owner` checks the borrowed `RetainedVerifierSource`
from a real coordinator holding an existing verifier store. The fixture
executor refuses execution, probe and reattach; terminal rows and attempt
sidecars are seeded, not new process results. The source checks the actual
configured runner, single-attempt local scope, exact workspace and physical
profile directory. It charges the same bounded receipt path, and a detected
directory replacement retires the coordinator's advice source even if the
old pathname is restored. The production Linux SandboxVerifier exposes
only its own borrowed source, not a way to open another coordinator.
Coverage and policy resource admission are not yet integrated.

### Combined bounded command coverage

`bounded-command-coverage` exercises the distinct `BoundedCommandCoverage`
type. It uses the actual issued direct JobStore source and a borrowed
RetainedVerifierSource, sharing one byte budget across three exact
job/route/journal passes and two retained-receipt passes. The legacy
unbounded source stays separate; an unavailable/missing receipt is not a
budget or malformed-source refusal. The typed result records actual read
bytes and cumulative source bytes, not a caller-declared measurement.
The fixture uses real stores with explicitly seeded terminal rows and
attempt records; it does not run commands. It compares unavailable and
verified support/contradiction, expected nonzero and process outcome,
actual filesystem byte counts, repeat/exhaustion/revocation/foreign-owner
and corrupt receipt refusal. The Goal/Plan objects are still supplied by
the caller; authoritative current source, policy, resource pool, and
actual WorkDriver model placement must be wired independently.

### Policy-owned bounded invocation

`bounded-job-policy` uses the authentic locally approved policy fixture,
deducts a call and requested wall ceiling before actual source reads, and
keeps one original cumulative SourceReadBudget inside a distinct Unix
reservation. The bounded policy row/route check uses the issued physical
store, an existing shared ID lock, two real record reads and proof of no
launch/personal/approval route. Each lending window checks the exact row
before and after, rejects a reset/replacement budget via its opaque mark
or a callback without real charged bytes, and never accepts a caller's
asserted byte count. One pre-selection and one post-selection readback
are permitted; a changed row or revoked/expired owner refuses the result.
The fixture covers actual journal reads, short-budget charge/no refund,
same-cap replacement, empty callback, revocation and changed revision.
This is a descriptive policy-local reservation, not the actual linked
model pool or a model grant. Authoritative Goal/Plan and host wiring remain.

All SourceReadBudget readers now receive an immutable borrow of a non-Sync
owner allocation; private Cell counters only spend or retire. The
compile-fail example forbids directly replacing that borrowed allocation.
A trusted callback using an unrelated budget cannot substitute its charge
for the original; no source progress is accepted. The typed
BoundedCommandReview wrapper selects only the actual bounded coverage and
requires its exact typed readback on the policy-owned allocation. The
source fixture exercises this wrapper using an authenticated operator
decision, with no inference. Goal/Plan freshness and linked host pool
remain independent prerequisites.

The selected command review carries the exact non-serializable policy
allocation stamp. A later reservation cannot finish it even if the
descriptive source is identical. Successful final readback yields a
different RecheckedBoundedCommandReview type, not a model-quality verdict.
External cancellation is checked alongside owner lifetime during reservation,
policy rows, coverage, selection, and final readback.

### Legacy history source sentinel ceiling

`goal-plan-history-sentinel` and `attempt-history-sentinel` exercise the
actual bounded history reader with a growing private document changed
between payload reads. All read widths, including the EOF/growth probe,
are inside the aggregate allowance. The per-attempt limit charges its
growth sentinel before refusing it; no hidden extra byte or refund at the
limit. A file exactly at the total cap is refused before payload I/O
because a final EOF probe cannot fit. These are still separate historical
reader budgets, not the new unified policy source allowance.

### Common private source byte custody

`common-source-budget` exercises two actual descriptor-relative readers
borrowing one monotone allocation. The physical primitive now lives in
`harw-fsutil::bounded_source`; the previous job-store public path is an
exact re-export, not a second accounting type. A read is constrained by
both its document/local ceiling and the shared remaining allowance,
including all actually consumed growth probes. The history-local
allowance is charged using the actual shared counter delta, even on a
refused read. The existing per-ID job lock and record/control/sidecar
validation remain in the job store.

`common-goal-plan-budget` uses real sealed FileGoalStore and framed
FilePlanStore histories through scoped trait owners with one shared
budget. The fixture measures their complete read cost, replays both
under that cost plus one byte of EOF room, then refuses the second
history if the shared cap cannot fit its final probe. Unsupported
stores retire the allowance without a generic history fallback.
This does not yet obtain current Goal/Plan objects at the job-owned
policy boundary, mount a model, or prove host execution. The caller
must own the original store, live gate and exact authorized selection.

`current-goal-plan-source` exercises the separate host-only
`observe_current_with_budget` methods on the actual scoped FileGoalStore
and FilePlanStore. Current selections require the exact expected tenant,
object ID and revision; they neither accept a caller-constructed Goal or
Plan nor a caller-provided digest or PlanMeta. The Goal object comes
from the verified latest sealed snapshot after cohort replay and final
readback; Plan and PlanMeta come from the selected active catalog entry
and validated checkpoint/framed WAL replay. The existing pinned
anonymous API still validates its supplied digest and metadata and
returns only numeric observations. A shared budget is required
throughout, and unsupported or foreign sources retire it. The fixture
checks equality with the old pinned projection, revision advancement
and refusal of wrong scoped tenants without I/O. Both returned objects
are host-only sources, not permission or truth attestations. No job
policy call site, model context mount or weight inference is implied.

`physical-worker-plan-owner` checks the actual CLI worker composition
root. One persistent FilePlanStore allocation is retained alongside its
ordinary erased trait view; no second store is opened for observation.
An injected generic store, an ephemeral composition or a separately
constructed plan-node service has no such concrete owner. The actual
worker Goal open likewise retains its concrete FileGoalStore allocation.
The separate optional read-only store-pair helper requires the original
worker scope, a nonzero deterministic Goal revision pin, the inherited
workspace root and no project-memory part, released source, plan-only or
test-generic Goal source. It does not initialize a missing pin, create a
store, or grant model access. The actual job-owned policy/coverage call
site and physical issued claim are still separate acceptance work.

`store-bound-command-policy` exercises the distinct
`StoreBoundCommandReview` and final `RecheckedStoreBoundCommandReview`.
The original issued job, retained verifier, concrete persistent Goal
and Plan store owners and original liveness predicate are retained
through readback. The exact direct row supplies Goal/Plan IDs, tenant,
Plan revision and admitted baseline; the worker's deterministic Goal
revision pin supplies the expected current revision. Both actual
histories are read before and after command coverage, using the very
same spent policy-owned source budget. Active confirmed Plan catalog
metadata is required; the distinct host-only descriptor commits both
history source commitments and the command coverage digest. No raw
Goal/Plan content is in it. The fixture uses an actual committed Goal,
confirmed persistent Plan, seeded terminal verifier receipts and an
actual locally resolved policy; it checks successful same-owner
readback, Goal revision advancement, and Plan approval withdrawal
without revision advancement. These are conservative multiple-source
readbacks, not an atomic transaction across independent stores.

The CLI Gate has a narrow optional bridge using its retained concrete
store pair, original issued claim and already established goal revision
pin. It denies a personal/foreign/unsupported source and checks the
original cancellation and revision predicate throughout. It does not
call the old unbounded current gate inside the budget window. The
worker's physical claim still needs to reach this bridge, and product
reservation, authenticated approval and actual native inference remain
separate. No automatic model selection or activation is added.

`physical-review-handoff` checks the real original issued claim plus
profile permit through a prepared startup renewal. The runner owns one
strong custody object; a non-cloneable weak review witness only allows a
synchronous scoped visit of the original issuer, never returns a strong
owner or a borrowed issuer. Exact store, token, scope, attempt, kind,
acquired-at and physical reservation must match. A detected stale
source or runner custody drop permanently revokes the issuer, even if a
delayed scoped visitor still retains physical locks while unwinding.
The fixture checks the renewed claim, wrong nonce/scope, same-directory
reopen and logical retirement before that delayed physical release.

`physical-review-dispatch` builds an actual ordinary profile ledger,
workspace binding and direct plan-bound Ready job, then goes through
the production profile-lane admission, prepared startup and durable
runner callback. A fixture executor checks the weak witness in the
actual ClaimTask, returns a synthetic completion, and later verifies
that the escaped weak witness cannot access an issuer. Detached,
personal, generic and unsupported candidates explicitly get none.
The actual WorkDriver passes only that optional witness to its Gate;
Gate can visit the original issuer synchronously or validate that the
separately approved source request uses that exact issuer. This does
not register an approval handler, attach the actual verifier owner to
a model, reserve a product pool, or run inference. No legacy turn
approval is borrowed.

`profile-verifier-root` covers the real ordinary worker configuration
seam: HARW_HOME still supplies trusted backend configuration, but the
normal serve worker's actual active profile JobStore supplies its
verifier ledger root. This is the same `<profile>/jobs/verify/records`
required by retained profile evidence. Matching unsafe or missing
profile paths are refused, not redirected into the global legacy
verifier. An explicitly unrelated legacy store keeps the prior
construction. The fixture checks the exact current profile directory,
the global legacy root, and a symlink substitution. It does not start
a sandbox/backend, create a process receipt, migrate old global
receipts or activate a model. Detached and isolated-part construction
are unchanged in this step.

`verifier-exact-owner` checks concrete coordinator custody: repeat
views from one coordinator match, while independent coordinators opened
on exactly the same profile directory do not. Scope/path/inode equality
is insufficient. Revocation of the original source is permanent and
does not revoke the unrelated allocation. The actual SandboxVerifier
stores its configured workspace and storage home; a caller's different
workspace is refused without revocation, while a detected loss of the
actual configured physical source irrevocably retires that coordinator.
No process is launched by this fixture.

`review-workspace-origin` checks that the normal worker's optional
Gate can narrow only the original TUI/CLI/MCP/session-host workspace
scope, and only if both that originating runtime profile and the
inherited plan ceiling permit ReadWorkspace at the same canonical root.
The JobPlanNode tenant alias, different workspace/root, and absent read
ceiling are refused. No process, write, network or secret authority
is added.

The actual WorkDriver constructor now passes the existing context
SandboxVerifier, and the optional Gate retains only a clone of its
original coordinator allocation alongside that read-only sandbox and
an already issued ordinary direct custody witness. Missing or foreign
verifier, non-Linux backend, personal, part, released and no-physical
sources provide no review owner; the NoSandboxRunner fallback is not
eligible. A synchronous scoped visitor lends the exact issuer, the
original read-only sandbox and retained verifier with cancellation,
revision-pin and physical-source checks. Preparation additionally
compares exact sandbox reference and coordinator identity, not merely
path. No separate policy approval handler or model call is installed.

`job-owned-approval-broker` covers the separate opt-in process-local
operator/worker rendezvous. It moves the genuine PendingJobOwnedPolicy
into a bounded broker tied to the exact original JobStore allocation.
An authenticated local TUI operator for the exact tenant/workspace
and submitter can view the immutable notice and answer that exact
request/digest. Only ApprovedOnce or explicit rejection consumes it;
wrong actor/scope/digest or blanket approval does not consume another
operator's request. The worker's nonblocking one-shot ticket, not the
operator UI, receives the ApprovedJobOwnedPolicy. Poll and drop do not
wait behind the broker's operator lock; a dropped ticket cancels via
a monotone flag, while retired/expired owners are pruned. No persisted
approval, new lease, row mutation, generic tool or model call occurs.
Fixture covers actual issued claims/local policy, wrong human/model/
surface/workspace/digest, explicit rejection, owner retirement, ticket/
broker drop and same-directory foreign store. This is a process-local
rendezvous, not yet exposed by a production authenticated TUI transport.
Separate-process approval must not be reconstructed from a response
file or an asserted principal.

### Local job-operator visit (host identity only)

`local-job-operator-visit` exercises the actual SessionHost hello and
presence registry, independent of an active session/turn. The test uses a
synthetic listener-provided local identity, not a live Unix socket. It
rejects unnegotiated and observe-only clients, nonordinary connections,
retired transport bindings, dropped and draining hosts. An unscoped local
identity stays unscoped. An explicit tenant is retained unchanged.
The visit carries no review or scope grant. The worker broker and
authenticated local ingress are not yet co-mounted: no default TUI/MCP
method, detached approval, model activation, or runtime acceptance follows.

### Explicit job-policy worker mount

`job-policy-worker-mount` checks the same-profile worker owner: one declared
ordinary entry, exact original JobStore allocation, profile/jobs/workspace
directory identities and monotone shutdown retirement. The weak operator
inbox is read-only and uses the separate authenticated host visit. Normal
WorkerBindings remains absent; project parts clear the owner. This is an
opt-in in-process composition point only: no session daemon transport,
operator answer handler, product nomination or actual model activation yet.

### Two-phase local job policy decision
The exact scoped response removes its pending entry once and checks the
original job outside the host decision lock. The prepared result holds a
bounded broker slot, no approval travels to the worker before commit.
The mounted operator adapter then checks physical owner currentness and
the host's exact local visit under human revocation/drain + durable epoch.
Only final in-memory try_send occurs inside that fence; no job mutation
lock or row I/O. If the visit or owner has retired, drop closes the ticket.
The worker still has to recheck original physical scope and lease on use.
This is the same-process ingress only, no wire/TUI route or model activation.

### Actual direct worker policy-mount custody
Only a direct ordinary job whose physical profile witness matches the
renewed claim receives a weak review-mount witness. The dispatcher has no
source-reading side effect; the Gate's scoped blocking visitor uses the
exact original issuer, matching physical mount and retained verifier.
No worker can acquire a different mount, fork or retain a strong owner.
Detached, personal, parts and ordinary defaults still have none. The
existing actual dispatcher fixture now also visits the mount and refuses
a reopened same-path store. No model or approval is automatically invoked.

### Exact compiler-linked command policy nomination
The deterministic current direct Goal/Plan target includes its stable
contract and current revisions; empty command obligations are ineligible.
The existing checked release digest already binds the canonical AdviceIr
and exact pack digest (including implementation, ABI and weights). The job
policy copies the raw digest identity, not a rehash. A prospective policy is
bounded by explicit host limits, the compiled per-invocation budget,
current original lease and remaining job wall. Compiled slots are concurrent
capacity, not a count of approved calls. The Gate visits the actual worker,
read-only verifier and mount, rechecks target after publishing a genuine
one-shot ticket. Nomination keeps the original borrowed linked product
paired with any approved ticket result; there is still no automatic model
execution, inference, or default installed product. The Rust fixtures are
for source projection and the exact linked product with a real issued
synthetic job and decision ticket, not the live Gate activation.

### Distinct job-owned native pool and cancellation
An explicitly allocated product-local semaphore is separate from the
hosted-turn pool. Acquire without waiting before spending the human-approved
policy invocation, then reserve the original budget and use only a typed
StoreBoundCommandReview from the actual physical source visitor. The
reservation exposes an owned atomics/deadlines-only cancellation probe
after exact selection; no path or row I/O inside model cancellation.
The concrete NativeModel uses the exact verified linked package and
review-derived scope, stops and drops before source readback and permit
return. The result remains advisory and carries exact typed readback.
Neither the pool nor encoding has a default runtime caller yet; tests
exercise source cancellation/readback and compiled pool capacity without
running a native model.

### Explicit native pool on the original direct worker composition
The trusted bootstrap optionally accepts exactly one checked
`Arc<LinkedAdvice<CommandEvidenceCpu>>` and independently configured limits;
default remains absent. The active profile owner creates one semaphore
pool for it without constructing an engine. Nomination and approved
tickets retain only the same immutable product allocation, not the
worker or source owner. Gate nomination no longer accepts a product or
limits from a caller. The typed execution bridge visits actual mounted
worker/issuer, retained verifier and exact read-only sandbox; its owned
abort probe checks worker cancellation and the weak mount, while the
bounded source visitor checks original claim and store revisions. Model
cleanup and same-allocation readback still happen before returning a
result, which remains advisory. There is no automatic scheduling trigger
or default TUI transport. The linked synthetic fixture verifies explicit
mount/default absence, exact product allocation and duplicate refusal;
Rust execution is not established by the Python receipt mapping.

### Actual direct WorkDriver anomaly trigger
Only after the central verifier's exact journal append succeeds and the
normal current-source gate rechecks, a committed command expectation
violation or truncated output may arm the optional installed product once.
A skipped/unbound append or successful untruncated command does not
trigger it. The exact before-source target is rechecked by nomination;
only the opaque committed event digest and reason enter the latch. This
may publish one human review notice inside the already blocking observer,
never waits for the operator and never starts a model. Refusal is
nonfatal/terminal for this claim; ordinary WorkDriver continues. The
waiting nomination lives only in the claim Gate, no durable grant.
The later safe-boundary pump is still required to poll/encode or retire.

### Direct attempt command policy pump

A mounted linked product alone is inert for automatic review. A trusted
same-process bounded typed consumer must be configured. At a continuing
round's committed checkpoint the original ticket is polled without waiting;
the approved path requires an available downstream channel permit before
any native call. A single tracked blocking task performs the existing
bounded source/encoding/readback; immutable numeric advisory plus exact
review descriptor is delivered only while the attempt/target remains live.
Normal completion stops and joins the task before the ordinary ledger result;
the stop fence also prevents later publication. No new tool/wire, default
consumer, domain action, prompt injection, training or persistent evidence.
The receiver must independently check whether its historical revision is
still relevant. A receiver disappearing during computation can lose an
advisory; it never creates another attempt. The Rust fixture is pending
execution; Python tests cover only the verification runner contract.

### Scope-owned command inbox

The physical Review mount now allocates its own bounded channel. A trusted
composition callback receives one move-only inbox, never a sender. It cannot
bind a sender from another workspace or mount. Signals contain only a typed
advisory and a weak original Gate fence. The blocking receiver visits an
advisory only while mount, original attempt, lease digest, exact row and
Goal/Plan target remain current; stale queued data is dropped. This is not
a fresh evidence scan or a model decision. An unavailable channel, changed
source, policy refusal, model failure, stop and queued outcome are distinct
ephemeral attempt states. Queued is not proof of receipt or useful cognition.
The actual consumer architecture still must be selected by trusted composition.

### Direct worker blocking-task cleanup

The physical Review mount shares bounded cleanup custody of each optional
blocking task with its per-attempt pump. A cancelled join future leaves the
same JoinHandle in its slot. Worker service shutdown retires the mount,
closes admission, interrupts ordinary async lanes, then joins outstanding
blocking tasks. Normal per-attempt joins still occur before the ledger
result. Finished handles may be pruned, with a fixed maximum of 32; this
registry neither retains a claim nor grants model or job authority. The
existing scoped physical source visitor conservatively holds its active
profile permit until it returns, even if logical custody is withdrawn.
This addresses normal worker shutdown; an externally killed process is not
a cooperative Rust shutdown. Rust execution remains pending.

### Preserve command observations at the cognition boundary

A command encoding is not the factual evidence. The actual approved
inference now retains its exact anonymous input until post-cleanup readback.
The new paired cognition type refuses different factual projections,
cardinality mismatch, empty rows and non-finite embeddings. Original
criterion/invariant order, current and prior support/contradiction,
coverage masks and operational counts remain available next to each
embedding; zero learned vectors cannot erase an unavailable observation.
The physical same-reservation source check remains mandatory; the pure
pairing constructor alone does not establish provenance. No raw text,
identifier, additional inference, new model permission or V1 ABI change.
This is the input boundary for a future dedicated cognitive fusion strand,
not an installed downstream cognition product.

### Independent command cognition CPU candidate

Separate HWCCOG01 package, 702 f32 weights (2816 bytes including magic),
new v1 cognitive ABI, unchanged command encoder and WorkStateV1. Current
and prior 22-feature paths have independent parameters, then a signed
difference, fused embedding and obligation kind enter a separate cross
layer. One output per obligation; six uncalibrated inspection scores.
Deterministic factual eligibility prevents even extreme learned scores
from inventing truncated output, contradictions, or temporal changes
where no verified observations exist. Counts are not classified as goal
truth or action permission. Python reference fixtures test exact numeric
layout and masks only; Rust fixture and compiler/host linking remain open.

### Independent command cognition compiler contract

A new opt-in CommandCognitionReview purpose/strand belongs to Cognition,
not the InternalSystem encoder. HostBudgetKind::CommandCognitionReviewV1
requires its own nonzero bounded slots/wall/row contract; foreign or
multiple budgets, explicit null, wrong plane, wrong product pin, wrong
weight magic/length or nonfinite weights fail independently of the
CPU factory. The optional field is omitted for existing canonical IRs.
The typed CLI linker is behind native-command-cognition; it does not
activate an engine or install a receiver. Its ingress/egress endpoints
pin the paired cognition ABI, not the original bare encoder response.
An independently checked paired-source junction and actual receiving
owner/authorization remain necessary. Rust fixtures have not executed.

### Independently pinned command cognition projection

A SystemObservation junction connects the actual encoder egress and
different paired cognition ingress, not an identity cast. Its versioned
spec pins both exact checked releases, endpoint digests, distinct physical
plane owner/partition declarations, pairing interface, reviewed projection
implementation, policy and independent row/event/wall bounds. It builds a
candidate program then requires independent spec/program pins and exact
implementation/policy bytes before the existing PlaneProgram checker.
Typed correlation further requires same originating scope and cycle.
The bridge and typed linker compare the exact pairing interface string.
No actual source or payload proof, automatic transfer, inference, default
mount, approval or permission is created by graph checking. The real
direct-claim owner still has to prove/read back and deliver the exact pair
to an explicitly authorized receiving cognition owner.

### Actual anonymous payload correlation

Bare encoder egress and paired cognitive ingress now have different
domain-separated deterministic numeric commitments. The egress commits
row count and exact LE f64 current/prior/fused vectors; ingress commits
row count, ordered obligation kind and exact current/prior factual counts
plus egress digest. Thus equal vectors cannot hide changed factual rows,
absence, order or channel direction. CommandPolicySignal can correlate
the actual rechecked observation descriptor, private scope, lease epoch,
coverage provenance and original encoder release/owner/partition with the
checked junction's different destination payload. This is a host-only
correlation, not a second source admission, durable receipt, live grant,
current coverage proof or cognitive inference. A future receiving owner
must invoke it inside the scoped inbox visit and independently authorize
the cognitive model.

### Explicit two-stage review declaration and negative control

The legacy encoder-only policy serializes unchanged. A reviewed optional
cognition follow-up declares the exact second owner/release/partition,
junction/program and independent row/wall limit for one invocation.
Explicit null, same encoder identity, foreign approval/payload/product/
junction or excessive limits refuse. The exact human notice includes
both stages if selected; tool arguments and the encoder-only physical
mount cannot enable the new field. The actual rechecked signal now
retains its original encoder approval digest and can construct the
descriptive cognitive request from real correlated payloads. A request
is not an approval, reservation, grant or cognitive execution. Actual
two-stage custody and receiving product must still be wired.

V1 collision control: met/succeeded truncated + violated/failed complete
versus met/succeeded complete + violated/failed truncated. Both have the
same marginal counts and therefore identical paired projection, masks and
scores with identical weights, despite different joint attribution. Do not
train an unrepresentable attribution target. Host receipts retain actual
attribution; any joint feature has to be separately versioned. Compare
future learned ranking against a mask-only baseline on held-out examples
with identical eligible inspection kinds.

### Move-only cognitive follow-up custody

The explicitly approved two-stage policy owns one separate cognitive
allowance. Only after the actual source-accounted bounded encoder
reservation finishes its selected exact readback can it move this
allowance into a non-cloneable prepared continuation for the exact
descriptor, approval, junction and paired payload commitments. Legacy
encoder-only or pre-readback requests are refused. The continuation is
charged once, consumed once, checks the original physical issuer/current
row, and narrows its own wall ceiling to the original policy/lease/job.
The separate reservation exposes cooperative abort and exact final
control readback; it has no source or job mutation API. A real linked
cognitive owner must still check payload, product, pool and scoped
consumer before using it. The original encoder-only physical mount
still refuses combined policies until that explicit owner exists.
Fixture expands the existing real bounded source job test, no model run.

### Exact physical cognitive pool candidate

Typed link binds the independently selected compiler spec/program and both
actual linked Arc products; the static direct pairing sources are framed
and pinned, not supplied by an agent. Separate configured cognition limits
narrow compiler slots/wall and the projected row ceiling. A pool permit is
acquired before the bounded encoder's one-shot cognitive follow-up moves;
busy refuses without spending. The prepared object pins the exact
physical pool allocation and holds its slot through native cleanup and
final claim/descriptor readback. The model receives only a checked copy of
the paired anonymous input. It returns typed per-obligation review scores
only. No model runs by default or on an unrelated source/host/scope.
Real receiver/mount selection and the actual Gate call path remain to be
wired; the encoder-only owner still refuses combined policies. Rust
fixture and real native inference have not executed.

### Explicit same-process scoped cognitive mount

The trusted worker bootstrap can now compose an exact second linked pool
only after selecting the original encoder Arc and its own consumer. The
physical Review creates a distinct bounded move-only cognitive inbox,
with independent slot reservation and fast retirement/receiver-close
probe. The numeric advisory visitor checks original scope currentness
before and after its visit; neither inbox is a generic wire or source
grant. Foreign same-product allocation, missing base receiver and
duplicate mounting are refused. Actual combined-policy publication and
Gate dispatch stay closed until the exact two-stage invocation path can
reserve both receive slots and enforce the second-stage custody.
