# Portable graph CPU candidate: WorkStateV1 / HWGNN001

This new architecture consumes the existing typed, text-free WorkStateV1
projection. It is not the previous WorkExpert experiment, a trained model,
a Judge, or an evidence adjudicator. No weights or host are installed by
adding this source. The compiler must select the factory and independently
pin both the existing interface and the new weight payload. Existing
WorkDriver decisions, claim ownership, admission, cancellation, specialist
restrictions and current evidence checks remain separate.

## Model layout

All dimensions are fixed. Shared node weights apply to present nodes only.
Rows of the 6 x 6 incidence matrix identify a child; columns are its
parents. The parent and child sums are distinct inputs, not an undirected
aggregate. Padding cannot be an endpoint and contributes no bias.

| Operation | Input | Output | Parameters including bias |
| --- | ---: | ---: | ---: |
| Shared node encoder, ReLU | 24 | 16 | 400 |
| Shared relational encoder, ReLU: self, parent sum, child sum | 48 | 16 | 784 |
| Global encoder, ReLU | 15 | 16 | 256 |
| Masked mean of relational embeddings plus global encoding, ReLU | 32 | 16 | 528 |
| Raw categorical advice head | 16 | 10 | 170 |
| Total | | | 2,138 |

Eight-byte ASCII magic `HWGNN001` followed by exactly 2,138 little-endian
IEEE754 binary32 scalars (8,560 bytes total). For each layer in the table
order, rows occur in output order with bias first, then weights in input
order. Weights must be finite and have magnitude <= 10,000. No shape
or offset is parsed from untrusted bytes. The scalar CPU reference uses
binary64 accumulators, ReLU after the first four layers and no softmax.
The fixed input rejects nonfinite/oversized features, empty masks,
nonzero padding, invalid incidence and cyclic graphs. Cooperative stop
checks occur between bounded stages and before returning advice.

Logit order: Abstain, ReviewDelegate, ReviewContinue, ReviewRespawn,
ReviewVerification, ReviewJudge, ReviewCompletion, ReviewEscalation,
ReviewGiveUp, WaitOrTerminal. Exact max ties abstain. No probability,
calibrated confidence, semantic truth or permission is implied. Node
permutations with identically permuted masks and edges are mathematically
equivalent; floating-point sums can differ by roundoff near ties.
V1 does not encode literal observations, deadlines, individual evidence
provenance, or a separate refuted/unknown outcome. Do not expect this
architecture to repair the projection's semantic ceiling. A future
representation must add those inputs and independently evaluate them.

## Reference and acceptance

`graph_cpu_v1.py` exports only explicitly supplied weights and calculates
raw logits on synthetic inputs. `test_graph_cpu_v1.py` covers exact
directional/global branch fixture scores, permutation, padding, malformed
packs, cycles and abstention ties. The Rust fixture uses the same explicit
synthetic weights and expected integer logits; it also exercises the
actual verified-package factory and cancellation probe. These are
implementation tests, not predictions on a learned task.

```sh
cd experiments/specialist-model-recipes/work-drive
python3 -m unittest -v test_graph_cpu_v1.py
# From the workspace root, when a Rust toolchain/build slot is available:
cargo test --locked --offline -p harw-native-model-bridge --features work-state graph_cpu
```

Required before any installed candidate: execute Rust tests, check
cross-language numeric parity on non-integer bounded inputs with a
documented error tolerance, calibrate on an independent development set,
evaluate actual task-level performance and false completion separately
from policy screening, supply approved weights and exact pack pins, and
prove the real owner/host admission and lifecycle end-to-end.
