# Sparse FFN pilot – prompt-only and generated-output diagnostic

The historical `upcycle.py`, its input corpus, receipt, and source hash are unchanged. The earlier router diagnostic scores the gold suffix in the full teacher-evaluation sequence, so it is retained as a historic diagnostic rather than presented as free-running accuracy.

This separate optional evaluator performs an unchanged dense base comparison and an actual sparse-layer comparison (when the independently approved private layer is available). It measures prompt-only routing, last-prompt-token routing, nonpadding expert counts, actual generated exact JSON tool-selection outputs and generation time. The expected tool and group are used by the scorer, never passed to `generate` or as a teacher routing assignment. No tool is invoked; no model or staging action receives authority. No training/push/network. Model output strings are hashed in the private result rather than logged verbatim.

Choose one explicit fixed partition:

- `legacy-diagnostic`: the eight historical diagnostic rows, now measured using free prediction.
- `legacy-holdout`: 24 existing holdout rows, including those eight previously scored. Prefer this partition for the first bounded comparison. **Not independent** because same public tool families.
- `unused-same-family`: 24 unused rows at offsets 6–7, still same public tool families and visible examples. **Not independent**.

## Static sampling provenance

The original three-step schedule selected only 12 English prompts from four labels: `fs.read`, `git.status`, `job.status`, and `skills.search` (three per label). All other eight labels have zero gradient rows. The historical diagnostic is 8/8 familiar-label examples with no null target. A hypothetical chooser given the correct group and always returning that group's first label would get 8/8, not evidence of within-group discrimination. The 24-row holdout instead contains 8 familiar-label rows and 16 label-unseen rows (including 2 null targets); both remain author-visible same-family diagnostics, not independent test data. German and Spanish strings exist in the corpus but the historical update and this evaluator select English only.

Run `python -B legacy_coverage.py` for the static provenance without loading a model. The replay is restricted to the exact audited source and corpus SHA-256; it refuses changed input rather than inventing exposure estimates. The v2 evaluator receipt includes this coverage and separately reports both dense and sparse arms for all rows, seen labels, unseen labels, and null targets. The null-target slice overlaps unseen labels. Counts distinguish valid correct tool, valid wrong tool, valid correct abstention, valid wrong abstention and malformed/invalid output (including an unknown tool name). Router agreement remains a separate metric. The first-label oracle is only a counterexample to the diagnostic's coverage, not an actual model result.

A true quality gate needs new unseen families and approved execution fixtures. Do not select weights or thresholds on these diagnostics. Dense and sparse use the same raw prompt structure originally used for training; add a separate native chat-template comparison if required before choosing a product model. The output contains no claim of product deployment or model quality.

Use the existing pinned offline environment (`requirements.txt`), a locally reviewed flat base snapshot, exact owner-approved manifest, corpus and sparse-layer SHA-256, fresh private output path and an external time/cost watchdog. This is an operator procedure, not an automatic job. No HF token, no network, no weights uploaded. Separate authorization for the actual model experiment/owner-selected artifact is required. Example:

```sh
python -B -m unittest -v test_prompt_metrics
python -B eval_prompt_only.py \
  --snapshot /reviewed/base \
  --manifest snapshot-manifest.json --manifest-sha OWNER_VERIFIED_MANIFEST_SHA \
  --corpus corpus.json --corpus-sha OWNER_VERIFIED_CORPUS_SHA \
  --layer /reviewed/layer.safetensors --layer-sha OWNER_VERIFIED_LAYER_SHA \
  --partition legacy-holdout --max-new-tokens 32 --out fresh-private.json
```

The pure metrics tests assert that answer/pad suffix routes are excluded, invalid prompt boundaries fail, and the exact generated result rejects duplicate and extra JSON keys. Additional tests verify the pinned exposure counts, oracle counterexample, distinct output categories and fail-closed corpus pin. They can run without model weights, torch or network. They are **not** model performance tests. No model evaluation is asserted by adding this source.
