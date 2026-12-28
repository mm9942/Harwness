# Synthetic German note and product-name experiment

This standalone Rust 2024 crate asks whether short request text can support selective hints for opening or finding fictional project notes. A separate head suggests the canonical product name for an isolated ASR span. The previous metadata-only next-tool pilot admitted zero predictions at its target precision. The existing E5 intent model remains disabled. These tasks have different inputs and labels, so the new probe cannot establish an improvement over that pilot.

## Rust API and registry contract

- `Registry::default()` abstains on every input. `Registry::synthetic()` fits the fixed examples in memory. `profiles()` reports the versioned IDs, ordered label vocabularies and selected thresholds. A missing threshold disables that head. The contract is a typed Rust interface, with no serialized weights or foreign binary layout.
- `intent(request)` returns an optional Answer, Read or Search. `tool(request, eligible)` requires a single leading command verb, an accepted tool label, a consistent intent and eligibility for that exact label. The host supplies a fresh eligibility set. An absent or denied label returns None. The host owns any subsequent authorization and dispatch.
- `Asr::default()` selects API policy. Local OSS is an explicit policy option. The experiment implements post-ASR span classification only. `correction(span)` returns an optional Harwness or HarwBrowse suggestion for review. A split name such as `harw ness` is a correction target. An already joined canonical spelling abstains. The caller supplies a product-name span and retains the original transcript.
- Each v1 ID binds the fixture, normalization, features, labels and gate recipe in this source revision. Change the version before changing those semantics. The fixture contains no session or recording data.

## Recipe and evaluation

The 37 request strings split by fictional subject into 13 fit, 12 calibration and 12 probe cases. Wording patterns repeat across subjects. The 21 separate product spans split 6/7/8. The spelling examples are authored text and provide no audio quality estimate.

`src/recipe.rs` stores fit prototypes. It compares word sets for requests and character bigram sets for joined product spans. The score is the floor of 1,000 times Dice similarity. A competing label within less than 100 points, a negative winning prototype or an invalid span forces abstention. The narrow input filter also rejects selected German negations, deferred requests and conjunctions. It is incomplete outside these templates.

Each head selects the lowest development threshold from 600 to 1,000 in steps of 25 with at least four accepted proposals and zero observed accepted errors. This calibrates a decision threshold. Similarity is not a probability. Intent and tool labels share request features and examples. Their errors can correlate. The final tool gate can reduce coverage further.

`evaluator::evaluate(&registry)` scores the reserved probe after calibration. The evaluator gives the tool head both options and counts its final gated output. Eligibility removal is exercised separately by the regression cases. Precision is correct proposals divided by proposals and stays undefined for zero proposals. Coverage uses all cases. False proposals count suggestions on explicit abstention targets. Always report these counts alongside accepted precision.

```sh
cargo test --offline --locked --lib --manifest-path examples/harw-prospective-heads/Cargo.toml -- --nocapture --test-threads=1
```

This command runs the contract cases and prints thresholds and probe counts. The probe is small and visible in source. Future changes informed by its results require a fresh prospective fixture.
