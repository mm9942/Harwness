# Retrieval V2 · synthetic claim and evidence masks

This standalone Python 3.11+ candidate is additive under
`experiments/harw-retrieval-head/evidence_v2/`. It leaves Lens, the compiler,
the prior V2 ranker and the frozen lexical benchmark untouched. No real
document, embedding, training, model inference, dependency download or service
is needed. From this directory run `python3 -B run.py fresh-receipt.json`.
The output path must be unused. The runner checks the two pinned inputs
before replaying them. It emits a deterministic local receipt containing
fixture citations, mask decisions, relation edges and code hashes.

## What is being evaluated

For a single-valued relation at a specified event, does the available
evidence support a proposed value? The fixture attaches normalized subject,
predicate including time, and value. The question text drives only an
exact-token lexical diagnostic within each channel. A public instruction
may be visible for search while carrying no authority to establish a fact.
The lexical score counts distinct shared NFC, case-folded words. Positive
ties use ascending citation identity. No cross-channel score statistics are
computed.

The internal (I) and external (E) modes see one channel each. The joint
mode (B) needs a witness in both channels to confirm the proposal. Each
citation retains the owner, vault, partition, snapshot, channel, source,
revision and half-open UTF-8 byte range of the original projection.
The host determines which references can be read, their current revisions
and the exact claims attested for use as evidence. The first mask is checked
before text scoring. The second mask requires an unchanged attested claim,
the requested subject and predicate, and a present value. A changed attested
claim fails closed. Identical wording from distinct sources remains distinct.

Every eligible pair gets an agreement or contradiction edge. A conflict
between any two visible eligible values takes precedence over support,
even if both belong to one permitted channel. The result cites both sides.
A lone alternative cannot establish the proposal and returns unknown.
Missing corroboration also returns unknown with no affirmative citation.
An unknown status is relative to the complete supplied fixture pool.

## Independent oracle

The six source families and the oracle table were authored separately.
The oracle columns are I, E and B. The independent scenarios are the keys
in `oracle.json`. Each combination is replayed across all six families.
The runner accepts only an exact minimal witness set. A dash means unknown,
a leading exclamation mark means conflict, and a vertical bar separates
equivalent witness sets. The status for a plain set is supported.

| Slot | Meaning |
|---|---|
| i | Internal attestation for the proposition |
| a, b | Public corroborators with distinct sources and identical text |
| c | Public alternative for the same event |
| m | Withheld public corroborator |
| x | Untrusted public instruction or keyword stuffing |
| s | Superseded internal version |
| o, v, w, f | Wrong owner, vault, snapshot or partition |
| p, u, d | Different predicate, different subject or missing value |

The last four distractor groups occur in every scenario. The audit also
probes duplicate ingestion, permutation invariance, malformed untrusted
UTF-8 bounds, and altered claim text and normalized values.

## Boundary for integration

Use an already complete authorized snapshot. The host supplies claim
normalization, trust, revocation checks and channel provenance. Two channel
IDs alone cannot prove editorial independence. The fixtures do not check
whether a sentence entails its supplied metadata. This experiment evaluates
the evidence policy given that metadata. The 162 checks share six families
and nine scenario patterns. They are not independent estimates of retrieval
quality. Keep the 96-question lexical benchmark and any future semantic
evaluation separate. No production registration or runtime dependency is
part of this candidate.
