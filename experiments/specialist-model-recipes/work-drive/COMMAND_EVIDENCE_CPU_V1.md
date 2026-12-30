# Command evidence observations and neural strand v1

The original WorkStateV1 remains unchanged. This input is not the previous
WorkExpert/Judge design, a general semantic claim classifier, a goal verdict
or an action. It covers retained **command expectations** only. The normal
verifier exit is compared with the originally declared expected exit.
A nonzero exit can meet an expected nonzero value while the process
disposition is Failed. Truncated output is a separate signal.

## Source and owner

The direct claimed WorkDriver journal identifies the original command
obligation, Goal contract, Plan baseline, lease and observation identities.
The source checks command attribution and refuses repeated attempts,
wrapped/released work or an invalid lease. Independently reopen the
verifier's stored completion/attempt/sandbox and normal exit for each event.
A missing, invalid or unverifiable retained process receipt is **Unavailable**
even when the journal claims a matching exit. No such record is counted as
support or contradiction. The owner compares the complete journal and
per-observation readbacks across two bounded reads; this is not a
transactional snapshot against future changes.

Each original command position (criterion or invariant) has two different
channels: exact Goal revision and earlier Goal revision of the same
verified contract. Neither supplies a current runtime effect. A command
with no record differs from a record with an unavailable receipt.
Conflicting observations within a revision remain contradictory. Current
absence cannot be filled with a predecessor's result. The host receipt
binds the private per-record projection and the exact claim; it is not a
permission or inference token. No raw exit code, command, transcript,
identifier, or credential reaches the model-facing input. Only the actual
live hosted owner can obtain this read through its existing control
association; **this method does not authorize or invoke the model**.

## Explicit human request and live selection

The `work_driver.enqueue.hosted_review` object accepts the independently
defined `encode_command_evidence_v1` purpose only with the exact consuming
Agent artifact, selected model release, execution partition and inclusive
journal-job revision ceiling (2 through 129). Legacy
`review_command_history_v1` must omit partition and cannot authorize
encoding; encoding cannot authorize history/WorkAdvice review. Explicit null,
unknown fields, zero pins or missing required partition refuse the extra
purpose. A human witness covers the original payload, deadline and
purpose-specific notice; old history notices remain byte-identical.
The same first-claim journal continuity is not itself a model approval.

With both `native-work-advice` and `native-command-evidence` enabled, the
actual hosted turn can correlate the independently linked encoding product
with this separate human request, exact original runtime control, direct
claim, live source coverage and current embedded artifact. A changed
partition, release, approval, job, revision or source cannot reuse the
correlation. This is a **selection only**: no one-shot review is consumed,
no resource is reserved, no model is loaded and nothing is published.
The owning runtime must still reserve compute, retain its deadline and
cancellation until cleanup, and revalidate the exact source at handoff.
An ordinary enqueue or old history approval supplies none of that.

The CoreTurnDriver now supports an explicitly composed local
`CommandEvidenceBudget` (nonzero finite slots and wall time) through
`with_command_evidence_budget`. No default enables it. The reviewed
AdvisoryIR now requires an explicit `command_budget` object with
`slots` (1..256) and positive `max_millis` (u32); the release pins both.
Other purposes must omit it, preserving their canonical bytes.
A runtime may install a stricter pool, never one wider in either dimension.
A real semaphore
permit is acquired nonblocking against the original control and exact human
purpose; unavailable configuration, busy pool and stale control differ.
The hosted owner additionally narrows the deadline to the live job budget,
claim lease, original approval and turn wall budget, reads the source again,
then spends the one-shot review before loading. Native cancellation is
cooperative and late results fail closed; the permit remains held through
stop, destruction and final current source read. The explicit local
`encode_selected_command_evidence` method is not an automatically scheduled
operation. A production product/host still has to compose the budget
and call the method on its isolated runtime.

## Independent feature channels

For each revision channel, the fixed 14-feature order is:

- Six exact counts: verified supports, verified contradicts, process
  succeeded, process failed, retained truncated output, unavailable record.
- Four relation one-hots: no verified observation, supports, contradicts,
  conflict.
- Four coverage one-hots: no records, all recorded receipts verified,
  partial, unavailable. All recorded verified does not mean every declared
  obligation has been executed or every claim is true.

Maximum 512 obligations and 4,096 records over both epochs. Invalid or
oversized inputs refuse rather than truncate. Counts are not calibrated
confidence. An empty obligation list returns no embedding.

## Opt-in CPU encoder

Separate `HWCEV001` weight layout, not WorkStateV1 weights. The package
must be pinned to the exact command-evidence interface, independently of
any WorkAdvice approval. The current and prior paths each have their
**own** 14-to-8 affine + ReLU weights. Their embeddings remain separately
accessible; the fuse path adds a two-way obligation-kind one-hot and
projects 18 to 8. The result is a per-obligation array of three
eight-element embeddings, not an opinion about truth, confidence,
completion or authorization.

| Layer | Parameters |
| --- | ---: |
| Exact revision 14 → 8 | 120 |
| Prior revision 14 → 8 | 120 |
| Fusion 18 → 8 | 152 |
| Total | 392 |

Eight ASCII magic bytes, then 392 little-endian binary32 values,
row-major output rows in the above layer order, each bias first.
Total 1,576 bytes; finite weight magnitude <= 10,000. Accumulate in
binary64. Cooperative stop checks per bounded row and before return.
There are no default weights, installed runtime product, live owner
dispatch or trained downstream consumer. The compiler now recognizes
CommandEvidenceEncoding as its own opt-in advisory purpose and semantic
strand in InternalSystem, with separate inherited CommandEvidenceEncodingV1
budget, exact interface/owner/partition/release and CPU layout validation.
The separately enabled `native-command-evidence` CLI feature links the
concrete factory without loading it; existing advisory-only builds need not
include the WorkState backend.
It cannot reuse a WorkReview or WorkAdvice package. The actual owner
must separately reserve resources and authorize source/inference.

`command_evidence_cpu_v1.py` is an explicit-weight reference/exporter, with
synthetic tests for distinct revision paths, absent vs unavailable, conflict
vs completeness, invalid inputs/packs and empty input. Rust fixtures use
the same synthetic fixture, exercise the real package boundary and separate
current/prior projections. Run when a Rust toolchain/build slot is available:

```sh
cargo test --locked --offline -p harw-plan-bridge command_evidence
cargo test --locked --offline -p harw-native-model-bridge --features work-state command_evidence
cargo test --locked --offline -p harw-agent-compiler --test advisory_pack command_encoder
cargo test --locked --offline -p harw-cli --features native-command-evidence command_encoder_links
cargo test --locked --offline -p harw-ops successor_keeps_only_committed_expectations_without_a_worker_summary
```

Actual cross-language parity on non-integer weights, positive receipt-backed
coverage in a running owner, actual product installation,
real resource reservation and trained downstream evaluations remain open.
Do not promote journal claims or learned embeddings to independent evidence,
and do not silently reuse the V1 model grant.

## Explicit product generation and entry

The compiler's separate `harw agent prepare-command-evidence` command
takes a trusted directory containing exact `agent.harwa`, `model-ir.json`,
`model-pack.json`, reviewed `host.rs` and explicitly supplied `weights.bin`.
The operator independently selects the release, execution partition,
target triple, named home and Harw source checkout. Without `--output` the
compiler performs preflight only. With it, it creates a **new** standalone
native crate; it never replaces an existing output or calls Cargo.

```sh
harw agent prepare-command-evidence ./reviewed-product \
  --release <reviewed-ir-digest> --partition <reviewed-partition> \
  --target x86_64-unknown-linux-gnu --home-name encoder \
  --harw-src /path/to/Harwness --output ./generated-encoder
```

The generated entry embeds the exact source, weights, typed signal graph
and consumer artifact. It uses neither the WorkAdvice entry nor a
generic UIA fallback. The statically checked `CommandEvidenceHost::run`
signature requires a reviewed host to pass the real original driver,
session, handle, job store and live claim on its isolated runtime.
The concrete encoder factory is linked by the product entry, not by an
arbitrary model-provided symbol. The entry verifies the named consumer,
offline deployment, release, partition, graph and reviewed concrete budget
before handing control to the host. A successful exit requires exactly one
actual admitted, nonempty encoding; calling twice or skipping the callback
cannot report success. No default host or weights are emitted. A generated
crate still needs an actual reviewed host implementing the symbol, Cargo
compilation and runtime acceptance.
