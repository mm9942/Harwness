# Experimental E5 intent head

The owner can explicitly load an exact reviewed JSON weight artifact, bind it to a SHA-256, require the pinned multilingual-E5-small query embedding profile, and score 4 advisory classes without a generative completion. The matrix contains 1,540 trained parameters (4×384 weights + 4 biases). The model is disabled by default; `admitted` means confidence threshold satisfied, not tool authorization. All real authority, registry selection, approval, effect checks and dispatch must remain in Harw. No network, tool execution, automatic download or model configuration registration is present here.

Input contract: `intfloat/multilingual-e5-small` revision `614241f622f53c4eeff9890bdc4f31cfecc418b3`, query prefix `query: `, no truncation beyond 512 model tokens, attention-mask mean pooling followed by L2 normalization, 384 dimensions. Verified provenance of the vector is a separate owner responsibility. The head validates the shape, profile, finite values, normalization, exact digest, opt-in and disabled artifact marker. The generic Harwness Lens E5 profile matches these semantics but the production connection is not yet made.

The private calibrated pilot was fit on 288 synthetic requests (32 multilingual template families, with distinct path/value variations) and selected/calibrated only on 48 separate development examples. A prospective synthetic evaluation on 16 conceptual families, 48 language variants, gave 41/48 top-1 and 32/33 correct among admitted, 33/48 coverage at threshold 0.9. Small and constructed, not independent human-labelled production evidence; no quality or effect claim. The earlier 135M LoRA and frozen SmolLM2 heads were rejected. Only the experimental weight artefact is delivered privately, not checked into this public example.

Rust verification: three synthetic contract tests passed; the executable then loaded the actual private trained weights and reproduced the Python scores, classifications and abstentions on all 48 actual E5 embedding rows from the prospective suite within absolute confidence tolerance 2e-5. This proves native head scoring parity, not native encoder inference, production dispatch, or end-to-end live tool results. The trained head is disabled pending wider evidence and exact owner integration.

```
cargo test --locked --offline --manifest-path examples/harw-intent-head/Cargo.toml -- --test-threads=1
cargo run --locked --offline --manifest-path examples/harw-intent-head/Cargo.toml -- <approved-private-head.json> <synthetic-parity-fixture.json>
```
