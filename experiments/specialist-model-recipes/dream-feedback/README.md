# Local Dream feedback cohort encoder V1

This is an untrained local Dream-specific CPU architecture. It consumes an
anonymous bounded own-project feedback cohort from the independently
admitted Dream job owner. It is not the live single-fact Memory encoder,
the text Dream reflection provider, a truth classifier, or a mechanism for
publishing or training. No names, body text, absolute timestamps, paths,
record/revision IDs or credentials enter its input. Scope and job
commitments are retained by the local host.

## Independent channels

- Coverage (8): file-present bit followed by log1p counts of historical,
  current, superseded, missing, not recallable, unavailable, and represented
  current names with no revision row. File absent differs from present
  empty. Unknown/unavailable does not mean negative evidence.
- Five independent category branches (6 each): Fact, Decision, Preference,
  Pitfall, Reference. Each receives log1p current row count, delivery, mention,
  correction hint, tool success and tool error. A category without a
  current row cannot contain positive counts. Counters do not establish
  understanding, causality or truth.
- Fusion takes the six separate eight-dimensional embeddings and retains
  their distinct outputs alongside the eight-dimensional fused embedding.

| Independent affine/ReLU layer | Parameters |
| --- | ---: |
| Coverage 8 → 8 | 72 |
| Fact 6 → 8 | 56 |
| Decision 6 → 8 | 56 |
| Preference 6 → 8 | 56 |
| Pitfall 6 → 8 | 56 |
| Reference 6 → 8 | 56 |
| Fusion 48 → 8 | 392 |
| Total | 744 |

The package has eight ASCII bytes `HWDREAM1`, then 744 little-endian
binary32 weights (2,984 bytes total). Rows are output-major, bias first.
Weights are finite with magnitude <=10,000. Accumulation is binary64;
log1p of u64 counts rounds values beyond binary64 integer precision.
Cooperative cancellation is checked between independent stages and before
return. The optional native bridge feature `local-dream-feedback` has no
default weights, installation or activation.

The stdlib reference/export and tests use synthetic weights and anonymous
count fixtures: distinct independent branches, checked cohort invariants,
absence vs observed empty vs unavailable, large counts and malformed
packages. The Rust fixtures use the same synthetic format through the
verified NativeModel factory. No trained weights, native latency, executed
Rust parity, downstream learning quality or actual product installation are
asserted. The compiler now binds the distinct LocalDreamFeedbackEncoding purpose
and InternalInformation plane, a separate reviewed dream_feedback_budget
(slots, wall and represented-row ceiling) and exact HWDREAM1 layout.
The independent CLI feature native-local-dream-feedback links the actual
verified factory; it does not admit a source or start the job. The explicit NativeDreamFeedbackObserver now links the reviewed product
to the independently installed local Dream job policy, narrows the reviewed
row, wall and slot ceilings, reserves before reading, and passes only the
anonymous cohort to an owned Tokio CPU worker. A ready/authorize handshake
revalidates the original source immediately before construction. The host
monitors the actual job and reservation while inference runs, cooperatively
cancels, awaits the worker on refusal, and retains the physical compute
lease through engine cleanup and result readback. Only an independently
selected bounded local consumer receives the anonymous result. No default
installed loader, trained weights, durable learning or executed Rust
end-to-end acceptance is asserted.

```sh
python3 -m unittest -v test_dream_feedback_cpu_v1.py
# From the repository root, when a Rust toolchain/build slot is available:
cargo test --locked --offline -p harw-native-model-bridge --features local-dream-feedback dream_feedback_cpu
```
