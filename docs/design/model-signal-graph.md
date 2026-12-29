# Model-internal signal graph: declaration phase
Status: source candidate with native hosted WorkState product generation/entry, shared compiled V1 profiles and DirectContext preflight/typed-link integration in source; no native compilation or model run. Baseline PR #243 a7dfdc4f3560fc8b260f5fd79e2549653d1d1acd. The purpose-specific Memory/Dream package, preflight, typed link and one-shot review are now source candidates too.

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
| EvidenceRelation | literal claim and evidence | support, contradiction, insufficient, abstain | common semantic family |
| EvidenceMemoryReview | separately admitted memory claim/evidence | advisory relation or abstain | native EvidenceRelation MemoryReview |
| EvidenceDreamReview | separately admitted Dream claim/evidence | advisory relation or abstain | native EvidenceRelation DreamReview |
| EvidenceWorkReview | separately admitted work claim/evidence | advisory relation or abstain | native EvidenceRelation WorkReview |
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
| MemoryContextReview | role-specific admitted fact metadata and optional current counts | context review advice or abstain | native memory_features |
| DreamContextReview | separately admitted Dream feature metadata and optional counts | context review advice or abstain, not consolidation | native memory_features |

There are 69 semantic families: 26 initial families, two separate context
reviews, 24 further system and informational paths, 14 analytical paths and
three independently selectable evidence-review purposes. The 26 FeatureRow
slots are unrelated to the number or identity of graph strands.

### Execution and information paths
The following additions are declarations, not installed engines or new
authorities. Where the source owner already deterministically decides the
actual operation, the neural path can only suggest or evaluate; no duplicate
permission engine may be created in the model.

| Strand | Typical admitted input and output | Existing owner or next seam |
|---|---|---|
| ToolDiscovery | current catalog, query; offered references or absent | core turn-loop discovery |
| ToolSchemaBinding | exact provider descriptor and AgentIR pin; bound/stale/missing | registry, compiled tool surface |
| ToolArgumentPlanning | selected tool and required outcome; proposed typed arguments or abstain | actual dispatcher validates schema and arguments |
| InvocationEligibility | current selection and known prerequisite; missing prerequisite or candidate | session invocation gate, real guard and meter |
| DelegationEligibility | goal, current roles and delegable ceiling; suitable target or none | child controller, assigned spawner |
| DelegationGrantReview | proposed scope and parent ceiling; scope gap or review request | temporary rights book, checked_grant, activate/revoke |
| ElevationRequestReview | admitted exact request, need and current context; proposal/abstention | host permit/interactive sudo owner, never a secret |
| ShellExecutionReview | requested operation, execution class, outcome; uncertainty or policy question | shell.exec sandbox and host escalation gate |
| JobAdmission | typed job proposal, permitted resources; admissibility advice | job runtime coordinator and lease owner |
| JobLifecycle | observed attempts/start/stop/drain; state and missing transitions | job-core lifecycle, job-runtime coordinator |
| ExecutionReceipt | typed call/exit/effect evidence; outcome or missing receipt | JobStore and actual call meter/verification |
| WorkbenchContext | scoped workbench observations; relevant context references | WorkbenchContextProvider and current revision |
| WorkbenchEffectReview | approved scope and proposed effect; review candidate | harw-ops Workbench effect owner |
| ModelRouting | admitted provider/host capabilities and cost; bounded model proposal | WorkDriver routing, adapter inventory |
| InformationPriority | intent, observations and competing information; ranked significance | information analysis, not a tool invocation |
| InformationGap | required knowledge vs admitted facts; missing question/unknown | Explorer or independent reasoning |
| HypothesisFormation | observations, relations and uncertainty; candidate explanations | semantic model, no effect |
| HypothesisComparison | distinct hypotheses and evidence; support/refute/undetermined | EvidenceRelation, independent review |
| ConsistencyReview | conflicting statements, temporal context; inconsistency candidate | any strand, semantic analysis |
| AnomalyAssessment | scoped diagnostic and context; class, evidence gap, suspected deviation | any strand; DoD only for admitted host-security evidence |
| NextAction | current goal, information, state and constraints; suggested next step or stop | WorkDriver or purely informational reasoning |
| InformationSynthesis | admitted evidence and alternatives; connected findings with provenance | Diary, Dream, research/information output |
| EvidenceQuality | source provenance, freshness and limitations; evidence assessment | actual source owner and verifier |
| CounterexampleSearch | claim, dependencies and alternatives; counterexample candidate | admitted retrieval or reasoning |

### Analytical pathways across internal and external data
These semantic families are distinct from source retrieval and from each
other. A successful process can steadily become less efficient; a statistical
tendency can indicate a new question without proving causation or failure.
The compiler catalog declares the pathways, not a trained expert or an
automatic cross-user analytics service.

| Strand | Own processing requirement and output |
|---|---|
| Aggregation | admitted observations with exact scope/cohort/method; bounded window summary plus coverage |
| DistributionAnalysis | comparable samples and observation shape; distribution/tail statistics, not just mean |
| TrendDetection | independently comparable ordered windows; descriptive direction or unknown |
| TendencyAssessment | multiple windows and uncertainty; persistent tendency hypothesis, not a single delta |
| OutcomeRate | independently observed terminal outcomes; numerator, denominator, unknown and cancellation |
| EfficiencyAssessment | verified outcome and measured resources including unsuccessful work; cost per successful effect |
| RegressionDetection | matched baseline and current behavior; regression candidate with changed dimensions |
| ResonanceAssessment | observed feedback, repeated oscillation or reinforcing/attenuating response; hypothesis and competing explanations |
| CoverageAssessment | expected versus observed inputs and outputs; missing coverage, no invented zero |
| CrossSourceCorrelation | independently admitted related series; aligned relationship hypothesis, not causation |
| UncertaintyAssessment | missingness, measurement quality and alternatives; explicit uncertainty, not a blended score |
| DataQuality | source validation and sampling method; duplicate, missing, inconsistent, unrepresentable or stale observation |
| BaselineComparison | exact comparison cohort/method, non-overlapping intervals; difference and limits |
| ChangePointDetection | ordered observations and retained context; candidate change in regime and reviewed boundary |

`harw-observe::analysis` is the first deterministic analytical input layer.
It reuses the actual `MetricKey`, `MetricKind`, `MetricValue` and unit
contracts, without modifying their existing wire shapes or telemetry routing.
Its numeric windows require source-owned scope/cohort/method pins, explicit
expected cardinality, ordered samples, fixed resource bound, missingness and
finite values. Counter levels are not added; the increment/rate comparison
uses exact integers, and missing samples or counter regression invalidate the
delta. Scalar min/max/mean and sample counts are separate. The direction
comparison refuses overlapping or different cohorts/methods, incompatible
metrics and incomplete data. It is not a significance test, causal conclusion,
anomaly score, or a full distribution analysis.

The work-specific input is a separate typed actual-attempt window:
success/failure/cancellation/unknown, missing attempts, cost measurement
coverage and resource unit remain independent. It counts cost of failed and
cancelled attempts as well as successful ones; zero successes or missing
cost/outcome makes the cost-per-success unknown. Duplicate attempt identities,
even across compared windows, are refused. Ratios preserve integer evidence
and exact comparisons. The scope/cohort/method and record identities are
host-only correlation fields, not proofs; the source owner must independently
verify actual receipts, identity, admission, purpose, freshness and sampling.
No raw telemetry or external record is fetched, exported or shared by this
module. An external data owner may project admitted data into the same
arithmetic contract but cannot commingle unrelated tenant/cohort observations
or bypass the existing export gate. The neural pathways will consume bounded
reviewed projections, not raw credentials or unrelated private data. No
actual production owner or model ABI is added by this deterministic slice.

### Cross-strand diagnostics
`DiagnosticSignal` identifies the observed strand, exact observation digest
and diagnostic kind (missing observation, contradiction, temporal mismatch,
ambiguity, unexpected transition, distribution shift, resource deviation,
invalid binding, inconsistent outcome or unknown). Matching the reference
is a correlation check, not an authenticated finding. Any of the 69 strands
may report a diagnostic candidate without implicitly starting AnomalyAssessment
or DoD. Consumers verify the original observation and distinguish a semantic
inconsistency from a statistical deviation or an actual security incident.
No automatically granted rights, shell commands, or job transitions follow.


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
independent support. The EvidenceRelation bridge now explicitly pins the common
subject identity/revision, each record identity/revision, producer and provenance
root. The host must independently resolve the evidence subject; the bridge
rechecks every pin before and after inference. A re-versioned echo with the same record, producer
or root is refused. Different pins are necessary, not proof of independence;
the actual owner must verify provenance and admission. No metadata crosses the
engine ABI. Historical cross-subject comparison is a separate future contract.
A failed task can yield valid evidence; a successful process exit does not prove
goal completion.

## Actual product profile coverage (source only)
| Existing independent ABI or bridge | Default strand | Current integration boundary |
|---|---|---|
| WorkStateV1 | WorkState | Checked generic ModelIr/link; native generated hosted product embeds profile and entry rechecks it |
| RecallMetadataV1 | Recall | Checked generic ModelIr/link; no new native host or automatic memory read |
| SessionContextV1 | Relevance | Checked generic ModelIr/link; distinct ABI endpoint domain |
| DirectContextV1 | Relevance | Checked RelationIR/layout/pack; offline preflight reports profile; typed RelationFactory retains it. No model constructed or production capture established |
| Memory/Dream FeatureRow layouts | MemoryContextReview / DreamContextReview | Distinct checked product and exact native layout conversion; local preflight and typed factory with explicit owner-bound one-shot review. No automatic production scheduler/host or Dream consolidation |
| Admitted numeric windows and work-attempt windows | Aggregation / TrendDetection / OutcomeRate / EfficiencyAssessment / CoverageAssessment / BaselineComparison | Pure harw-observe analysis; no model package, installed owner or data fetching |
| AgentIR-bound live registered catalog | ToolSelection | Core suggestion snapshot/revalidation; separate checked advisory pack and static typed factory link in Cognition; no production owner invocation or execution |
| EvidenceRelation Memory/Dream/Work | EvidenceMemoryReview / EvidenceDreamReview / EvidenceWorkReview | Separate typed purpose-specific bridge and checked advisory pack/factory link; actual owner still absent |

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

## Distinct processing planes and communication junctions
An external subject-matter observation is not the same thing as internal
operation telemetry, even if the bytes are eventually stored by the same
software. Neither is automatically a cognitive judgment. The
`signal_planes::PlaneProgram` V1 declaration separates four independently
checked graphs, using 69 semantic strand families within each as needed:
- **ExternalInformation:** acquisition and external data processing; external
  evidence stays externally sourced after internal persistence.
- **InternalInformation:** admitted subject knowledge, project/document
  information and explicit provenance-retaining projections.
- **InternalSystem:** live host, job, model, tool, resource, authority and
  execution observations. A remote host is still system evidence when its
  actual owner verifies it; physical location is not semantic origin.
- **Cognition:** admitted reasoning observations and proposals, not the
  authority that executes them.

Each plane has a separate logical partition, owner, exact graph digest and
compiled inventory. Shared arithmetic or a shared implementation binary may
be selected, but no implicit sharing of mutable state, data, model context,
or authority follows. The existing per-plane SignalGraph V1 checks remain
unchanged; its edges stay local to that plane. The compiler program refuses
duplicate partitions/owners, undeclared endpoints, uninstalled strands and
mismatched graph or junction pins. A separate controller must instantiate
isolated state and actual live owners; manifest checks are not isolation proof.

| Junction (separately selected) | Direction | Output category |
|---|---|---|
| ExternalAdmission | ExternalInformation → InternalInformation | admitted information, original provenance retained |
| InformationProjection | InternalInformation → Cognition | bounded purpose-approved cognitive observation |
| SystemObservation | InternalSystem → Cognition | bounded verified operational observation |
| KnowledgeProposal | Cognition → InternalInformation | proposed update, requires actual review |
| ActionProposal | Cognition → InternalSystem | proposal for actual authority/dispatch owner |
| OutboundProjection | InternalInformation → ExternalInformation | approved projection, distinct from inbound admission |
| SystemExportProjection | InternalSystem → ExternalInformation | separately approved export, existing security/export gate remains |

A junction has explicit source and destination plane/strand/schema,
independently selected implementation, policy, transfer owner and bounded
budget. The allowed same-cycle directions form a DAG; return proposals and
exports are next-cycle edges, not recursive calls. Other routes, including
external input directly into the execution plane, are not implicitly valid.
`CheckedProgram::correlate` validates an exact source and destination
projection against a verified selected junction, preserves source origin,
record/provenance pins, scoped payload references, and checks epoch transition.
It produces a correlation candidate, not an actual transfer, export grant,
authenticated receipt or dispatch. Actual owners must verify both endpoints,
payloads, admission, live lease, policy and release, and retain provenance
through the projection. No new transport, memory store or authorization path
exists in this source-only stage.

The numerical reducer is now plane-typed: `SeriesPin<P>`,
`Window<P>`, `Aggregate<P>` and `WorkAggregate<P>` reject implicit cross-plane
comparison in Rust. SourceOrigin and provenance pins survive even inside the
internal information plane. ExternalEvidence is not accepted by the
InternalSystem constructor. Physical source location does not authorize or
classify the source; an actual owner independently verifies origin and pins.
No automatic cross-plane conversion or relabeling API is provided.

**Acceptance at the actual transfer/interpretation owner (not arithmetic):**
routine 81/90 and complex 1/10 in a complete first window; routine 9/10
and complex 9/90 in the next. Preserve pooled drop 82%→18%, unchanged
cohort-specific rates 90%/10%, and changed composition separately. Do not
derive a regression of either cohort from the pooled change alone. A stored
external benchmark with the same metric label must retain origin and never
enter the operating attempt denominator; an explicitly permitted benchmark
comparison is a different operation. Preserve actual counts and provenance
at the external admission, internal information, and cognitive junctions.
The actual owner test must exercise those real paths when implemented, not
just re-run the arithmetic. No model or training is required for this fixture.

## Actual final-round tool-suggestion trigger
The normal core model-dispatch path now offers optional advisory work only
after the last request revision check and immediately before the foreground
provider call. Personal compose, an absent port, denied/empty/stale catalog,
changed final provider wire descriptor, exhausted tool budget or cancelled
turn produces no accepted mailbox work. A separately purpose-approved bounded
literal intent must match the actual latest user text digest and item/turn;
no full conversation, raw context, or arbitrary new tools are copied.
The core TurnControl owns an optional per-turn SuggestionPort with a one-slot
bounded Tokio mailbox, explicit admission count and deadline. It uses
`try_send`, never awaits the auxiliary model or changes foreground tool
authority. The work ticket is the actual reservation and is consumed only
after the local worker releases its engine. Cancel/expiry suppresses late
advice, but does not free the slot until the ticket is actually released.
The source owner must attach the port once under the selected product and
retain the actual work ticket/lease across blocking execution.
The new typed local `LinkedAdvice::run_tool_work` consumes that mailbox work,
requires the exact reviewed owner/partition/release/profile and a current
owner check, loads the selected native bridge, checks currentness before/after
inference and stops/drops the engine before acknowledging the ticket. An
out-of-date or invalid ordinal is refused. The completed result still has
to resolve against the exact same live round and actual final tool catalog;
it is an advisory candidate and is never executed by this path. This
implements a real core trigger and typed worker entry, not automatic
installation of a production host, or a claim that cancellation can
interrupt a noncooperative native engine. The worker now also requires two
exact checked junction correlation candidates; actual owners still verify
live source admission, not merely the topology.
The ordinary foreground path can continue without an auxiliary worker.
Three authored core fixtures cover narrowed final request, exact source,
late cleanup reservation, and actual normal provider dispatch without an
auxiliary receiver; none has been executed.

### ToolSelection: checked two-junction join before loading
A cognitive tool-selection worker consumes **two** different junction
correlations, both from the same independently selected PlaneProgram:
`SystemObservation` from the exact live catalog revision and projected
bounded offered-help bytes, and `InformationProjection` from the exact
user-message item/content pin and approved literal intent. Neither is
substituted by the other. The checked program retains its actual plane
identity and compiled endpoint inventory in each candidate. The worker
requires the actual selected cognitive owner, partition, installed strand
and schema, program digest, destination scope and epoch on both candidates.
The source scopes remain separately bound; the live owner must verify the
round/epoch mapping, access and source provenance. The operational source
must be originally InternalSystem; a benchmark imported from outside
cannot acquire that provenance by being stored in a system record.
The information source must retain its external or internal informational
origin, even when stored in the internal information plane. Payload hashes
must match the precise actual mailbox input; a candidate from another
program, catalog, source or projection cannot start the engine.
These are deterministic correlation checks, not signature validation,
source admission, an installed host or proof of isolation. The real owner
still rechecks the live lease and current authority through worker cleanup.
Added a synthetic actual checked-program join fixture and strengthened
existing provenance and offered-payload fixtures; authored, not run.

## Work evidence source on the real local review boundary
The existing `harw-ops::work_driver::observations::learning_source` is used
by the actual authenticated local TUI Dream project-review host. It checks
the isolated project part, launch/grant, source Goal/Plan/task pins, exact
driver journal and independent retained verifier process completion, then
rechecks the current scope and journal. It does not authorize model transfer.
The local source now constructs a per-observation deterministic expectation
projection only after that retained completion check, separating the subject
identity/revision (original obligation), claim identity/revision (approved
expected exit), durable observation identity/revision, retained completion
provenance, actual exit, truncation and Met/Violated. A rerecorded journal
row is not new process evidence. A subsequent Goal or Plan revision cannot
silently relabel the event's subject revision. The retained process receipt
revalidates the normal exit and completion; it does not reconstruct missing
stdout or authenticate raw output bytes from a hash. No command, raw
output, process identifier, bearer token, or causal guess is projected.

The existing local human one-use approval now binds the per-observation
projection commitment as well as the verified journal and summary. The
visible result remains the original aggregate only; the prior promise of
no model forwarding or knowledge write is unchanged. This is a connected
source-side evidence boundary, not a new inference grant or trained model.
A later separately authorized EvidenceWorkReview/Memory/Dream junction must
use these exact source pins, distinguish original claim author from the
actual verifier and verify live processing purpose and transfer owner.
Numeric exit comparison is deterministic, so no neural call is needed for
that decision. Extended the existing synthetic stored-event regression to
cover distinct claim/observation revisions, same process provenance across
copies and duplicate-attempt refusal. The seeded journal still cannot satisfy
the independent retained-process check. Authored, not executed.

### Live retained Work source on the original turn owner
The direct claimed-history reader now also has a stronger, separate
`claimed_retained_expectations` path. It preserves the legacy structural
history contract; the new path additionally reads actual retained normal-exit
proofs from the bound JobStore's own home and the owner-authorized canonical
workspace. It accepts goal criteria and declared invariants, not foreign
task/lease/released records; the local Dream review remains criterion-only.
Before and after the retained-process reads it checks the exact current
direct claim, Goal/Plan structural binding, budget, token/epoch, launch and
journal identity. Missing process receipts refuse the stronger projection;
a genuine empty current journal remains an empty observation set, not a
successful goal. Per-record source/claim/revision and retained completion
pins are returned as deterministic system evidence, without raw command or
output bytes. This path does not replace historical summaries or declare a
model opinion.

`HostedTurnOwner::retained_command_evidence` is the actual in-process Work
owner entry: it checks the original driver/control, current admitted row,
real Goal and Plan stores, and session sandbox before reading; it repeats
current binding/row/control checks after. It exposes the typed projection
only to its calling trusted owner. It does not activate a model, transfer
data across planes, or widen the existing approval. A future explicitly
selected EvidenceWorkReview must bind separately reviewed junctions and
live inference admission. Extended the existing seeded journal fixture:
an empty real claim yields no observations, wrapped or seeded fabricated
process rows do not satisfy the stronger retained-process read. Authored,
not executed.

## Purpose-specific advisory products
The two admitted native advice mechanisms now have a separate
`model_pack::advisory_pack` V1 IR and package checker. Memory, Dream, and
Work evidence review have distinct strand identities, not duplicate entries
of a single EvidenceRelation kind in the same graph. Their existing native
interface bytes are preserved; their source/weights/target/product/release
pins are checked independently. The reviewed default placement is Memory
and Dream in InternalInformation, Work in InternalSystem, ToolSelection in
Cognition. External evidence can be admitted to InternalInformation with
original provenance; it cannot masquerade as an internal-system observation.
Different partitions or purposes cannot use the same release by changing a
label. The checked output exposes the actual `Installed` inventory and
`PlaneGraph` for composition by the existing PlaneProgram checker. An
inherited budget explicitly refers to the corresponding owner; it does not
enforce inference resources by itself.

The independent CLI feature `native-advisory` links the actual native
evidence and tool-selection request/response types to the checked package
through two distinct typed factory methods. Link checks the exact bridge
interface and implementation hash, and yields package/plane/partition/release
pins, not a loaded engine. The reviewed constructor remains an artifact
for a future runtime owner: no actual owner, source capture, scheduler, model
weights, provider call, transfer or execution is created by the link. Later
owners must perform the existing admission/cleanup/revocation tests before
activating any default, including cross-plane source and provenance gates.
Two compiler fixtures and one typed-link fixture authored, not run; existing
catalog test extended to 69. No Rust build or model inference.

## Vertical execution contract
Pinned source reviewed at ac6173e5959f1a8aa62a4c91be5c5c41064a4e24:
`harw-agent-dsl/src/executable.rs` computes a real AgentIR snapshot, tool
surface, authority ceiling and spawn contract. In
`harw-core/src/turn_loop/discovery.rs`, the catalog binds source/provider
identity, complete descriptor, AgentIR, invocation gate, current turn and
exposure epoch. The new `capabilities::tool_suggestion::SuggestionRound`
reads that live exposed catalog, checks current bound executors/permission
classification/remaining live tool budget and refuses a stale or denied
selection. Its output is a typed ordinal resolving only to a candidate;
it never constructs a ToolCall or charges the budget. The optional
`harw-native-model-bridge/tool-selection` engine takes only reviewed intent
and already visible help, no host identity, rights, credentials, or arguments.
The owner must enforce the actual read/inference lease, deadline and
per-purpose source before and after the synchronous call. The fixed cap
refuses oversized inputs instead of silently truncating policy-bearing help.
A future bounded query/page selector can choose a narrower catalog; users
do not author these declarations on each turn.

Actual execution is separate:
- `harw-core/src/child_controller/delegation_rights.rs` checks authorized
  targets and suitability, specific temporary grant activation and revocation.
  A right to pass on a tool is not a right to invoke it, and neither grants
  delegation or sub-orchestrator appointment automatically.
- `harw-tool-shell/src/sudo.rs` registers the dedicated approved host
  operation only with its prompt owner; shell execution and elevation remain
  separate. The model may suggest a review of a permitted operation, but a
  suggestion cannot become approval or access authentication material.
- `harw-core/src/tool_call_meter.rs` owns the dispatcher-side reservation
  and lifetime fence; actual effect admission and JobStore receipt remain
  downstream of the guard, never encoded by prediction.
- `harw-job-core/src/lifecycle.rs`, `lease.rs`, `outcome.rs` and the
  runtime coordinator distinguish admission, actual execution, cancellation,
  exit and verified outcome.
- `harw-registry-defaults/src/workbench_tools.rs` has scoped read/context
  providers and checked revision. `harw-ops/src/workbench/app_effect.rs`
  is a separate effect review owner. The next steps connect typed observations
  to reviewed offers, not raw records and not new effect entry points.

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
3. The distinct MemoryContextIR/Pack v1 binds layout role, version and all
   26 slots to exact existing bridge bytes and separately reviewed owner,
   implementation and weights. The local preflight command
   `harw agent check-memory-context <directory> --role memory|dream --release <pin> --layout <pin> --target <triple>`
   checks six fixed files; it never compiles a factory, starts a model or reads
   Memory. The independent `native-memory-context` feature supports typed
   link and a one-shot advisory review using the actual selected source and
   session. Denial or no observation prevents model loading; the exact scope,
   source and generation are checked after load/inference/stop. The trusted
   host must still supply and enforce the real owner/lease/budget/isolation.
   The current adapter is a live-turn context review, not an idle Dream
   scheduler; persistent/reusable model lifecycle needs a separately reviewed
   current-lease owner, not repeated unbounded loading. Before automatic
   activation, hold a fake engine at a barrier with a second review waiting;
   expire or revoke the first and demonstrate the foreground path proceeds and
   late advice is discarded. Charge load and inference to the same inherited
   budget; retain the worker reservation until actual cleanup acknowledgement,
   then admit the next review within its bound. Count cold-load starts and
   prove the zero-observation and ordinary-success paths separately.
   Bind EvidenceRelation and actual production owners next. Prove
   cold start and ordinary Goal/Plan flow without any per-turn declarations.
4. Bind the actual live model owner to the separately checked ToolSelection
   and evidence-review products; then wire the above deterministic effect and informational producers.
   Add per-strand test fixtures, conditional activation, same/next-cycle
   execution owners, failure/abstention masks, and prove no rights are added.
   Measure independently before merging/splitting computational backends.
5. Increase the graph incrementally; no always-running 26-agent deployment and
   no implicit training or confidential cross-user learning.

### Operational process status is not a criterion verdict

The retained verifier owner now returns the actual terminal process disposition
from the same reread, fenced job and attempt sidecar, rather than only a bool.
The original live Work and local Dream read paths carry it independently from
the expected exit, actual exit and deterministic Met/Violated verdict. For an
independently declared expected 7, normal exit 7 is operationally Failed but the
expectation is Met; expected 0 versus normal exit 7 is Violated. Missing or
corrupt attempt sidecars yield no verified projection. The old boolean reader
remains a compatibility wrapper. Projection commitments use a new version
because their shape has changed, not a revision of historical receipts.
The lower-layer fixture now has three independently created declarations and
process fixture identities, plus missing/corrupt receipt cases; it remains a
fake-runner/store fixture, not a run through the originating HostedTurnOwner.
The actual end-to-end owner-positive test and Rust execution remain pending.

### Revision-bound project policy versus ordinary recheck

A revision-bound local review cannot reuse the ordinary scope recheck alone:
that routine intentionally accepts policy updates that do not withdraw existing
read rights. The new isolated-project `recheck_pinned_policy` re-resolves the
original context and additionally requires the same project, canonical root,
part, write root and exact registered policy revision. The narrowed read ceiling
is preserved. Existing local Work origin/read and one-use Dream review now use
the stricter fence; Dream also rereads the active part record after checking the
session and scope. No automatic claim or model permission is created. A policy
change requires a fresh revision-bound admission, even if the rights remain the
same. One policy change fixture is authored, not run; ordinary recall unchanged.

### Mounted project claim, separate from metadata and proof

A MemoryReview claim is now read from the existing `MountedFactSource` as an
explicit local literal selection. The same canonical, normal-sensitivity,
own-project, bounded record supplies the full revision and selected body bytes.
The current owner check receives exact source, selector, logical record, revision,
range and literal digest, before and after the read. A storage-node move does not
change logical record identity. No remote destination, sensitive/expired record,
metadata-only grant, invalid UTF-8 byte range, or stale selection is accepted.
The bridge pins this source to the existing MemoryReview `Binding`; it refuses
Dream/Work purpose. No source hash supplies subject identity, producer, provenance
root, independent evidence or authority. The model owner still needs separate
live product/lease/junction approval and an independently admitted evidence source;
it must re-read this claim before invocation and result readback. The existing
recall and Dream APIs are unchanged. Two source/adapter regression fixtures are
authored, not executed; no production dispatch or inference was performed.

Verification: authored Rust integration tests for catalog, topology, pin mismatches,
absent/required/forbidden declarations, feedback and product defaults. Not executed:
the authoring environment has no Rust/Cargo toolchain. Added an inherited
budget regression, extended the existing generator and hosted-entry fixtures
for the exact generated default and altered graph rejection before host
callback. The source path is wired for the existing hosted Work product
only for native generation; the other existing V1 links and DirectContext
now share passive product declarations. Tests for all three V1 strands,
DirectContext, Memory/Dream separate package and interface, CLI parser, typed
factory and denied/empty/revoked one-shot paths are authored but not run.
Three more EvidenceRelation regression fixtures cover shared subject revision,
re-versioned echo/wrong subject/same producer, and changed provenance after
inference; authored, not executed. No actual model execution, other provider
installation or training is established.

ToolSelection: three new core fixtures and one graph diagnostic fixture are
written but not run. The native typed review has no actual model weights,
production caller or compiled product yet. New catalog entries have no implicit
bindings. Existing V1 graph data remains valid; no old strand is renamed.

Analytical source fixtures: seven tests written (missing/zero, cohort mismatch,
exact counter/reset, invalid samples, unequal efficiency, unknown/duplicate
attempts, replayed attempt across windows); no Rust execution or model run.

Plane/junction source: five new compiler/communication fixtures, one analytics
origin fixture and one compile-fail doctest are authored, not executed. The
previous numeric fixtures use the internal system type. No model invocation,
actual transfer, live owner, export or state isolation is established.
