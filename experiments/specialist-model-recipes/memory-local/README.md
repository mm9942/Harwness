# Local own-project Memory observation encoder V1

This is an untrained local Memory feature architecture, not the existing
node-bound MemoryContextV1 review, the WorkState graph, a semantic evidence
classifier or a Dream runner. It receives one anonymous selected fact
observation from a separately authorized local owner. No absolute timestamp,
name, body, path, source/record/revision ID or credential enters its input.
The local RuntimeAssembly read path requires current own-project mount
custody and original isolated root/turn revision, exact fact revision and a
purpose-specific live owner callback. Optional feedback and context are
explicitly selected; no grant/weight/activation follows from a source read.
A separate Dream source, purpose and job will need its own binding.

## Input and layers

- Fact metadata (8): five FactType one-hots (Fact, Decision, Preference,
  Pitfall, Reference), stored confidence, age-known bit, log1p relative
  age seconds at the owner's fixed reference time. A future timestamp has
  unknown age, not age zero. Confidence is stored metadata, not truth.
- Revision feedback (10): log1p exact revision counters for delivery,
  mention, correction hint, tool success and tool error, then five status
  one-hots (not selected, file missing, no revision row, observed,
  unavailable). A name match on an older revision supplies no count.
  Unavailable/corrupt reads and omission are not observed zero.
- Context activity (4): log1p offered, omitted and used counts, presence
  bit from the exact selected turn. Observed all-zero activity differs from
  omitted activity. Counts do not prove that the fact was understood.

All counts are retained as typed integers at the actual source. The neural
representation converts to binary64 and uses log1p; values above 2^53
cannot preserve every integer distinction in binary64. No empirical
confidence calibration, evidence relation or causal inference is implied.

| Independent affine/ReLU layer | Parameters |
| --- | ---: |
| Fact 8 → 8 | 72 |
| Feedback 10 → 8 | 88 |
| Context 4 → 8 | 40 |
| Fusion 24 → 8 | 200 |
| Total | 400 |

The output retains the three separate eight-dimensional embeddings and
their eight-dimensional fusion. No action or opinion about a fact is
generated. The explicitly selected package uses eight ASCII bytes
`HWMEM001` followed by 400 little-endian binary32 scalars (1,608 bytes
total); each layer in the table has output-major rows with bias first.
Weights must be finite with magnitude <=10,000. Accumulation is binary64;
cooperative cancellation is checked between the separate stages and before
return. The optional `local-memory-features` native bridge feature exposes
the concrete verified-package factory but no default weights or dispatch.

Synthetic stdlib reference/export and tests use exact small integer branches,
nonlinear count transformation, unavailable vs omitted vs zero, large
counters and malformed inputs. Rust fixtures use the same supplied
synthetic weights through the existing NativeModel package pin. No trained
weights, quality evidence, native runtime latency or executed Rust parity
is asserted. The compiler contract now uses a separate LocalMemoryFeatureEncoding purpose,
InternalInformation plane, LocalMemoryFeatureEncodingV1 budget owner, reviewed
explicit memory_budget, and independent package layout validation. The separate
CLI feature native-local-memory-features links the concrete verified factory;
linking alone does not grant source or execution authority. The explicit host entry now installs an independently selected project,
part, policy-revision and principal scope once in the actual local root
RuntimeAssembly, with exact product release/partition and separate optional
feedback/context rights. The assembly-owned CPU semaphore narrows the reviewed
budget to its own and the actual turn meter; revocation, source/turn changes
and expiration fail closed. The typed local host entry reserves before source
projection, rechecks before/after the concrete CPU inference and drops the
engine before releasing the slot. The response-driven selector obtains only exact own-project revisions from
the current accepted and completed feedback round (no prior, global or
legacy delivery). Its observation binding also includes the response ID;
advancing or closing the round invalidates that route independently of the
turn context. Explicit host-selected observations remain separate. The
actual metered foreground turn can now emit a bounded owned context-response
ticket after a current response observer and usage accounting. A next
dispatch, pause, failure, cancellation or terminal turn invalidates the
ticket; it carries no text or model output, and a physically held ticket
keeps its slot. The independently installed local policy may open the exact
response port and bind it to its original mount generation. The local
worker uses the same physical ledger and exact response/turn/source
observations through selection, reservation, inference and cleanup, without
borrowing or reconstructing the AgentSession. The ordinary TUI has no
default policy or installed package loader; embedded roots remain
excluded. The explicit local host can dispatch an owned event to a Tokio
blocking worker without retaining a session borrow. The worker selects
at most a separately supplied bounded number of exact candidates; failure
or cancellation returns no success result. Any deliberate cap omission is
reported separately from selected and encoded counts. The resulting batch keeps the
actual ticket until owner-side exact revalidation of all encoded observations
(or drop) and cannot be resolved after the originating response expires.
There is no default automatic dispatch or downstream learning/persistence. A reviewed deployment
configuration and positive current-source native runtime fixture, trained
weights and downstream evaluation are still required.

```sh
python3 -m unittest -v test_local_memory_cpu_v1.py
# From the repository root, when a Rust toolchain/build slot is available:
cargo test --locked --offline -p harw-native-model-bridge --features local-memory-features local_memory_cpu
```
