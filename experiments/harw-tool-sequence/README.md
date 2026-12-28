# Experimental metadata-only next-tool-class sequence pilot (rejected)

This is a CPU-trained 3,199-parameter embedding/GRU classifier of the
**next observed** tool class, using only self-authored synthetic trace
families and already observed metadata. It is not a provider, tool router,
approval, correct-action oracle, real session capture, or source-text model.

Reproduce with Python, PyTorch 2.8.0+cpu and safetensors 0.7.0:

```sh
python train.py /path/to/private-output
python no_tool_eval.py /path/to/private-output
```

All 3 variants of each of the 30 train, 10 validation, and 12 test families
remain together. The candidate selects its checkpoint on validation NLL
only; a frequency/1–5-gram transition backoff baseline selects its order
and smoothing on the same validation split. Test is untouched until
evaluation. The no-tool stress set uses two distinct observable prefixes,
which deliberately overlap some tool-using inputs; they do not prove
generalizable abstention. No private data was processed.

## Actual result

* 507 train, 183 validation, 219 held-out request examples.
* Candidate 92/219 (42.01%) held-out top-1, macro F1 0.3097.
* Validation-selected 4-gram baseline 74/219 (33.79%), macro F1 0.2320.
* Neither met the 90%-precision validation threshold with at least 10
  admitted examples. Candidate coverage 0%; no-tool false suggestions
  under that empty gate are not evidence of useful discrimination.
* Exact weights reload max error 0.0; original weights hash is in the
  receipt. Weights remain a private rejected research artifact and are
  **not** a production model, default, or public deployment.

The metadata sequence alone cannot distinguish user intent at a common
initial prefix. A future useful model needs independently reviewed
intent/eligibility inputs and realistic separate task-family evaluation,
with no protected hidden reasoning or inferred tool authority.
