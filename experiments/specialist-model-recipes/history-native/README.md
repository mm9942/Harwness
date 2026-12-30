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
cargo test --locked -p harw-cli --lib --features native-local-job-history actual_process_history_links_and_encodes_once
```

A default-feature workspace pass or a run of zero tests is not this receipt.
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
exercise an entire live HostedTurn. The wrapper does not compile until explicitly invoked
and never uploads logs or starts training.
