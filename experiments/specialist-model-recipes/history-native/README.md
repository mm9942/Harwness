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
