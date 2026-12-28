# Harwness Retrieval v1 — experimental
This package contains trained residual embedding and lexical rerank weights, not a separately pretrained encoder. Requires the exact multilingual-E5-small checkpoint (MIT) from the included manifest. Metric: rank-16 residual 12,288 trainable parameters, alpha 0.1 selected on development only. Reranker: three trained lexical/path-overlap weights, alpha 0.25, reranks only the nearest three of the preauthorized E5-adapted candidates. It confers no authority. The model remains disabled and is not production integrated.

Dataset: 30 public Harwness MIT OR Apache-2.0 file families at pinned source revision e76979aa20162d8826ec2aae59ce326740ab0b3a, hand-written synthetic English/German/Spanish questions. Grouped disjoint doc pools and held-out prospective six new files. Each query has one manually designated target; no exhaustive relevance judgments. Source excerpt hashes, source blob and line bounds in corpus. A subset of inputs were truncated at 512 tokens, recorded in receipt. No private sessions, audio, books or user data.

Prospective 36-query results: frozen E5 baseline 28/36 top1, 34/36 Recall@3, MRR .8611; adapted metric 28/36, 35/36, MRR .8634; metric+reranker 30/36, 35/36, MRR .9005. This is a narrow synthetic improvement, not public benchmark or real user performance. Previous unconstrained residual overfit and was rejected. Verify held-out larger independent corpus, privacy and production Rust native encoder/weights adapter before deployment.

Training script, corpus, manifest, exact weight hash and full evaluation receipt included. Reproduce with:
```sh
python train_v1.py --snapshot /verified/e5 --manifest e5-manifest.json --manifest-sha 65deddef7907d97432cce5363fb6013cfb2fc9f9623ae7b8474e222c23a072cc --corpus corpus-v1.json --out fresh-output
```

Native proof: `harw_lens_rank::adaptive` is a pure bounded scorer (no new runtime dependencies or data access). 30 library tests, 5 integration tests and 12 doctests passed. Against actual 42 E5 query/document vectors, actual trained weights, 216 pairs and 36 prospective ordered top-3 prefixes, native Rust matched PyTorch with maximum vector error 1.49e-8, max score error 1.79e-7. The private fixture and trained weights are not in Git; the reproducibility recipe is public. Production native encoder/owner weight loading and exact lexical-feature adapter are separate. Do not select candidates outside the preauthorized input or promote based on this small pilot.
