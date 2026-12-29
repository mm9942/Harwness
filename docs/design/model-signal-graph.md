# Model-internal signal graph: declaration phase
Status: source candidate with native hosted WorkState product generation/entry, shared compiled V1 profiles and DirectContext preflight/typed-link integration in source; no native compilation or model run. Baseline PR #243 82254f726a2dc7135cebc808a384e107692dc100.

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

## Actual product profile coverage (source only)
| Existing independent ABI or bridge | Default strand | Current integration boundary |
|---|---|---|
| WorkStateV1 | WorkState | Checked generic ModelIr/link; native generated hosted product embeds profile and entry rechecks it |
| RecallMetadataV1 | Recall | Checked generic ModelIr/link; no new native host or automatic memory read |
| SessionContextV1 | Relevance | Checked generic ModelIr/link; distinct ABI endpoint domain |
| DirectContextV1 | Relevance | Checked RelationIR/layout/pack; offline preflight reports profile; typed RelationFactory retains it. No model constructed or production capture established |
| Memory/Dream FeatureRow layouts | Memory review / Dream review (purpose-specific) | Separate bridge-only layout, **not** any of the V1 rows above. Needs independently checked product/factory and separate role binding |
| EvidenceRelation Memory/Dream/Work | EvidenceRelation | Purpose-specific bridge only; source owner and product declaration not yet wired |

The shared BoundProfile builder only accepts actual already checked component
inventory from a product owner. Each V1 component's exact combined ABI is
domain-separated into graph endpoint IDs; these IDs do not specify new tensor
or wire encodings. Processing remains unspecified if the reviewed legacy
contract cannot establish it. An inherited owner policy requires that owner
rather than inventing a fixed numerical budget or granting activation; actual
resource bounds and live source/admission checks remain runtime obligations.
Optional absent, forbidden and unsupported components are not declared installed.
There are no automatic cross-strand edges in the existing V1 manifests. A
specific future profile must explicitly declare and verify them.

## Integration plan
1. The compiler-side signal graph types and tests are the first source layer.
   Existing ModelIR and RelationIR V1 semantics remain unchanged.
2. For the existing reviewed hosted WorkStateV1 product, generate one actual
   graph strand from the checked pack. Its distinct endpoint IDs are derived
   from the exact combined V1 interface, not new codecs; its binding pins
   the complete verified pack and its budget explicitly inherits the existing
   live WorkDriver admission. The compiler includes canonical graph bytes and
   digest in the generated crate, preflight report, and build cache identity;
   the new runtime entry independently reconstructs and checks the graph
   before invoking the existing registry/host path. Legacy ABI remains.
   The other 25 catalog names are not declared installed. This is source
   wiring, not a general graph scheduler, and does not prove a built model.
3. Bind EvidenceRelation and the distinct Memory/Dream FeatureRow ABI with separate
   versioned schemas, verified scope and current exact producer evidence. Prove
   cold start and ordinary Goal/Plan flow without any per-turn declarations.
4. Add per-strand test fixtures, conditional activation, same/next-cycle
   execution owners, failure/abstention masks, and prove no rights are added.
   Measure independently before merging/splitting computational backends.
5. Increase the graph incrementally; no always-running 26-agent deployment and
   no implicit training or confidential cross-user learning.

Verification: authored Rust integration tests for catalog, topology, pin mismatches,
absent/required/forbidden declarations, feedback and product defaults. Not executed:
the authoring environment has no Rust/Cargo toolchain. Added an inherited
budget regression, extended the existing generator and hosted-entry fixtures
for the exact generated default and altered graph rejection before host
callback. The source path is wired for the existing hosted Work product
only for native generation; the other existing V1 links and DirectContext
now share passive product declarations. Tests for all three V1 strands,
DirectContext profile and typed factory are authored but not run. No actual
model execution, other provider installation or training is established.
