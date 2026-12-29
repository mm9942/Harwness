# Model-internal signal graph: declaration phase
Status: source candidate; compiler library module and authored synthetic tests, not a linked or running model. Baseline PR #243 af0b683968ffc68dfafad4573f09bf5c861eaea5.

Harw's unit is a semantic signal pathway, not necessarily a model, process, agent,
thread or fixed-size tensor. A model product declares its standard graph once
at build time. The user may select a reviewed alternative profile without
having to restate a graph per request. A profile is not permission for accessing
sources or scheduling work. No implementation is assumed to exist just because
its semantic name exists.

## Catalog
The output descriptions below are proposed semantic contracts, not claims that
the listed model implementations or wire codecs already exist. An implementation
may be deterministic, neural or hybrid.

| Strand | Typical admitted input | Distinct output concept | Existing owner/reference seam |
|---|---|---|---|
| SignalRecognition | event, input, observed state transition | typed observed event, unknown modality | job lifecycle, cycle observations |
| Intent | user request and correction | scoped intent hypothesis, alternatives | intent cycle, Goal |
| EntityResolution | literal mention plus admissible references | scoped entity candidate and disambiguation | explorer, memory project part |
| Temporal | timestamps, revision, interval | order and freshness relation | job lifecycle, plan revisions |
| Explorer | bounded search question and project graph | source candidates, not invented facts | harw-explorer relations |
| Relevance | goal and admitted candidate evidence | ranking/selection candidate | harw-context selector, Lens |
| EvidenceRelation | literal claim and evidence | support, contradiction, insufficient, abstain | native bridge verification/evidence_relation |
| Causality | event sequence, counterevidence, alternatives | causal hypothesis with uncertainty | cycle observations, Diary |
| Dependency | typed dependency records and requirements | prerequisite, affected entity, blocked relation | explorer, plan |
| Contradiction | two admitted claims plus revisions | conflict candidate and conditions | memory contradiction index |
| Recall | scoped retrieval request | ranked record references | memory palace/recall, Lens |
| Consolidation | admitted Diary, Dream, episode and claim records | proposed revision, not a persisted fact | knowledge Dream, memory consolidation |
| Generalization | authorized independently reviewed examples | transferable hypothesis and limitations | memory learning, model behavior proposal |
| GoalProgress | Goal, exact current plan revision, outcomes | progress evidence or unresolved gap | goal context, WorkDriver |
| PlanAdaptation | Goal and blocked or missing prerequisites | plan change proposal | plan bridge, cycle proposer |
| WorkState | live job and worker observations | typed work-state advice | NativeWorkState V1 |
| ToolSelection | authorized tool inventory and need | proposed tool/arguments or abstention | tools, AgentIR |
| Resource | admitted hardware, time, quota and energy observations | forecast and placement advice | placement offer, WorkDriver budget |
| Delegation | need and admitted agent/capability inventory | worker or specialist proposal; no grant | plan bridge cells, authority |
| OutcomeReview | required outcome and verified actual output | supported/refuted/unknown review | Judge, job evidence |
| ErrorLearning | failed attempt, change, next result | correction hypothesis and failure recurrence | Diary, cycle observation, memory outcomes |
| Escalation | repeated failure, user intent, missing prerequisite | suggested handoff or stop/replan | WorkDriver, cycle control |
| Anomaly | typed host/process/network/sensor observation | anomaly hypothesis, not a command | DoD signals/evidence |
| InformationFlow | admitted scope/transfer observations | warning or suspected invalid relation | authority, security hub |
| SelfEvaluation | exact model/provider observation and benchmark revision | capability gap and measured limitations | model behavior proposal, Workbench |
| DensityBoiling | reviewed graph, redundant or missing relationships | proposed graph revision and tests | Dream, consolidation, evaluation |

## Contract boundaries
Each strand has independent input/output schema digest, activation condition,
requirement, work budget, and selected implementation pin. A typed producer port
is bound to the exact producer kind and output schema and the consumer's independently
pinned accepted port list. Same-cycle dependencies must be acyclic; explicitly
declared next-cycle feedback is not an implicit re-entrant call. Runtime must
enforce epoch/lease/cancellation, scope and actual bounded scheduling. Optional
uninstalled and forbidden are distinct from an installed provider that is not
activated or that returns abstention, conflict or insufficient observations.
No neural output constitutes a grant, an authenticated identity, or a completed
job receipt. Never use a shared latent state as a cross-scope transport.

Density refers to the increment in useful, independently supported relations
and reusable processing paths, not simply higher connectivity or more tokens.
Evaluate graph changes against fixed baselines: useful relation precision/recall,
unknown/abstention, exact provenance, resource cost per successful task, and
without bypassing policy or substituting a proposal for a durable outcome.
Example: compiler success and test failure are separate outcome observations;
a claim at subject revision R can be contradicted by an independent checker at
the same R. Distinguish shared subject revision from source record revision,
producer identity and evidence identity; a differently revised echo is not
independent support. The existing EvidenceRelation bridge uses distinct record
revision fields; keep their meaning explicit when constructing an input.
A failed task can yield valid evidence; a successful process exit does not prove
goal completion.

## Integration plan
1. The compiler-side signal graph types and tests are the first source layer.
   Existing ModelIR and RelationIR V1 semantics remain unchanged.
2. Select a standard graph as part of a reviewed model release; connect its
   digest to actual native artifact/link manifests and registry owners. Compile
   explicit real component bindings; never generate fictitious weights or
   interfaces for the remaining catalog.
3. Bind first EvidenceRelation and existing WorkState/recall seams with separate
   versioned schemas, verified scope and current exact producer evidence. Prove
   cold start and ordinary Goal/Plan flow without any per-turn declarations.
4. Add per-strand test fixtures, conditional activation, same/next-cycle
   execution owners, failure/abstention masks, and prove no rights are added.
   Measure independently before merging/splitting computational backends.
5. Increase the graph incrementally; no always-running 26-agent deployment and
   no implicit training or confidential cross-user learning.

Verification: authored Rust integration tests for catalog, topology, pin mismatches,
absent/required/forbidden declarations, feedback and product defaults. Not executed:
the authoring environment has no Rust/Cargo toolchain. The module is exported
by the compiler library, but is not yet selected by the native backend and
does not by itself establish actual model execution.
