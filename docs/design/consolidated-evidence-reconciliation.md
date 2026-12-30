# Consolidated compiler evidence: source reconciliation

## Examined snapshot

- Integration PR: #243
- Remote source commit: `f06134b6ed4f01378db614af28b77ebc02f09e33`
- Git tree: `7c6ac4c967cff866afc03e15d56113c1df463645`
- Historical declaration: `scripts/contracts/matrix.json`, revision
  `aac75acfa0f98d18fb0a13cc3edc59474302faff`

This record describes that exact snapshot, not any subsequent commit or release.
It does not replace the historical matrix or certify execution.

## Independent source checks

The examined local tree was identical to the remote integration tree.
For each of 809 matrix requirements, the SHA-256 of both the referenced
source and test file was recomputed. All 1,618 references matched their
recorded digests across 239 distinct paths. All rows retain
`test_execution: not-run` and `reachability: unverified`.

One source-only run of `python3 -B scripts/contracts/check.py --draft`
completed with exit 0: 809 scoped source/test contracts, 138 local packages,
824 ordinary path dependencies, 35 required link checks, 30 lexical model
demand cases and seven synthetic DAG cases. Mutation testing was not enabled.
The draft mode explicitly skips revision verification. No Rust compilation,
runtime test, model inference, hardware test or host enforcement was performed.

## Open revision-binding seam

The historical matrix's Git commit could not be resolved through the repository
commit API at the time of this check (404). The integration commit has a
different ancestry from the original candidate sequence. Although the
referenced file digests match, the original strict `verify_matrix` ancestry
and HEAD checks therefore cannot establish a full revision-bound receipt here.

Do not rewrite historical SHA fields to the integration HEAD, weaken the
strict checker, substitute the draft check for release evidence, or relabel
historical assertions as executed tests.

For the next integration, preserve and reconcile any available original
candidate history before building further source on it. If that history
cannot be restored, establish a separate, explicitly new source-evidence
revision from the final integration source commit with a separately committed
receipt. Verify the source snapshot, complete matrix coverage, source and
test digests, authorized owner and any execution evidence independently.
Retain the historical matrix and provenance separately. Reject missing
source anchors, untracked source drift, altered declarations and mismatched
source/test content. The new receipt must not imply old ancestry was recovered.

## Module and product-owner obligations

A lexical scan of new Rust source module declarations relative to
`81932044db65158e8aaac69f57de45ba6e2a6fde` found two top-level candidates
without declarations in their owning crate roots:

- `harw-runtime/src/service_inventory/mod.rs` is absent from
  `harw-runtime/src/lib.rs`. Its child declarations exist, but that does not
  register the module or its test fixtures. The product owner must provide
  a current authenticated session, host and operation registry, retain scope,
  and discard inventory on binding/revision change or cancellation.
  A registered tool, generic sandbox permission, contract version, or
  placement advisory is not an installation or service authorization.
- `harw-tool-deps/src/version_evidence.rs` is absent from
  `harw-tool-deps/src/lib.rs`. A lockfile-derived numeric version is not a
  detected installation or live service version. Keep this distinction and
  preserve incomplete/ambiguous lockfile results.

These are deliberately retained isolated candidates, not verified product
integrations. Adding a module declaration alone would not satisfy owner or
runtime requirements. Review the current owner implementation before wiring
either module, and verify feature configurations at the agreed build gate.

602 of 809 matrix rows explicitly carry a `known_missing_owner` value.
This is a count of rows, not distinct owners or independent defects. Prioritize
the authenticated declaration/assigned-child/hosted receipt producer,
the mounted frontend resolver, native release and work-host binding,
and scoped WorkDriver continuation. Use the existing typed paths rather
than adding a parallel authority layer. Source candidates do not grant
permissions or justify enabling learning on customer data.

## Scoped assignment: observed consumer / producer split

The checked source contains a closed owner-declaration path in
`harw-runtime/src/task_selection/declaration.rs` (`declare`, `prepare`,
`assigned`). It can reject absent declarations, stale Ready snapshots,
wrong participants and wrong audiences. The direct repository call-site
scan found `declare` and `prepare` invoked by the scoped tests, not by an
authenticated product caller. `task_selection::observe` is defined at
`harw-runtime/src/task_selection.rs:436`; it requires a declaration,
current grant, scope evidence, assembly and actual leader and worker sessions.

There is already a live-shaped *consumer* path: `verify_plan_dispatch`
(`harw-cli/src/job_worker.rs:4865`) calls `scoped::verify_worker_claim`;
the latter validates plan/job/attempt/lease continuity and explicitly does
not infer worker identity or tool permission from an assignment. The
legacy worker refuses a goal-bound plan without an authenticated Goal view.
This is not a substitute for the selected-branch authorization receipt.

The hosted TUI also has a sensitive distinction: `receive_agents`
(`harw-tui/src/app/hosted/agents.rs:566`) delegates to
`receive_scoped_agents(ticket, answer, None, None)`. The source call-site
scan found no other caller of `receive_scoped_agents`. A linked
`AssignedDisplay` requires both an issued selection and a fresh receipt,
with the exact attachment, ticket, graph revision, role, job and lease
checked in `harw-tui/src/app/hosted/agents/assignment.rs`.

Consequently the legacy hosted graph can show independent agent/job rows
but this adapter cannot establish the verified assignment link from that
path. Do not repair the display by guessing a receipt from role names,
the worker ID, or an earlier graph. The appropriate implementation owner
must first persist the exact approved declaration, bind a current selected
branch to its actual admission and live executor, and expose an authorized
fresh observation to the projection. Keep missing/revoked/expired evidence
explicitly unknown or refused; no implicit grant widening. Test reattachment,
reused worker sessions, changed attempt/epoch, revoked grants and Ready-plan
revision drift at the agreed later execution gate. This is a static seam
finding, not a finding of successful unauthorized execution.

## WorkDriver: automatic rediscovery versus terminal acceptance

A source audit of the same integrated source tree identifies two distinct
consumers of durable verification. The worker's finalization path in
`harw-cli/src/job_worker_work_driver.rs:3220-3240` re-reads the Goal, resolves
`verified_batch`, inserts the exact verification marker in the result and
compares its work ID, fencing epoch, scope fingerprint, revision and ordered
receipts before finishing the job. The later human Goal transition in
`harw-ops/src/goal.rs:806-840` independently checks the completed job,
absence of cancellation and live lease, matching revision/epoch/scope,
and `batch.matches_result`. These are actual source call paths, not an
executed acceptance test.

The automatic discovery path is weaker. In
`harw-ops/src/work_driver.rs:2324-2383`, `completed_goal_evidence` searches
the nearest matching admission and checks job success plus requester,
tenant, goal, plan and result identity/revision/status. It does not resolve
`verified_batch` or require its marker and exact receipts. A true return
suppresses the next automatic proposal at `work_driver.rs:2220`, even though
the separate human completion gate may refuse that outcome. This is a
source-level consistency gap, not a bypass of the human Goal transition.

The existing test
`only_exact_success_suppresses_evidence_only_goal_reproposals`
(`work_driver.rs:4255-4405`) explicitly creates evidence with
`digest: None`, constructs a success result without `verification` or
`receipts`, then expects an empty proposal list when the reported revision
matches. Thus its fixture permits precisely the weaker discovery contract.
It establishes the intended test behavior in source, not a successful live
reproduction (the test has not been run).

**Next acceptance boundary:** reconcile the automatic suppression decision
with the same durable proof contract used at terminal acceptance. Keep the
nearest-admission, principal and scope checks. Distinguish an exact verified
success awaiting human approval from an incomplete/legacy result needing
review or a new authorized proposal; do not silently suppress or blindly
re-execute work. Add cases for missing or stale marker, changed ordered
receipts, cancellation or epoch/scope drift, exact valid success and
human-only criteria. Preserve the existing no-autonomous-achievement rule.
Reconcile this with the lead's unavailable later source before editing
the implementation. No compilation or runtime execution was performed.

## Native WorkAdvice: linked product, host ownership and shutdown are separate

The current source has a typed compiled-product entry, not simply a model
name. In `harw-agent-compiler/src/backend/native.rs:308-321,510-516`, the
generated crate embeds the IR, pack, exact weight bytes and selected
`work_host.rs` bytes; it requires type-correct factory, availability and
host callback functions. The generated manifest enables the native
bridge's work-state, session-context and OS-lifecycle features. This
proves an output shape in source, not a deployed package or isolation.

`harw-cli/src/native_work_model_entry.rs:49-99,217-270` builds the link,
verifies the embedded artifact, demands a valid named home and admitted
transport, refuses a launch contract that requires enforced launch without
attestation, and calls the reviewed host exactly once for an admitted
round. `native_work_claim/turn/hosted.rs:25-101` joins the original live
driver/session/turn, approved work and exact JobStore claim, and checks
the association again after the advice and shutdown. It explicitly does
not reconstruct that originating control from a detached worker.

The logical model currently owned by this WorkAdvice path is
`ClaimedWorkModel<ErasedWorkEngine>` inside `NativeWorkClaim`, not a
`NativeUnit`. `native_work_claim.rs:118-195` loads a
`NativeModel` through the linked product, serializes the review and
requests cooperative stop; its status is local to that claim. Separately,
`harw-native-model-bridge/src/os_lifecycle/mod.rs:103-120,221-295,324-353`
requires a trusted `Owner`, exact observed worker/admission, logical
namespace and prior-attempt drain proof before replacement. The
repository-wide exact call-site search at this snapshot found
`NativeUnit::start` only in its OS-lifecycle tests. No production
`NativeUnit` invocation or matching owner implementation was located in
the checked source; this does not establish what may exist in separately
generated or inaccessible host products.

**Integration gate:** enabling a Cargo feature, a linked factory or a
logical stopped status must not attest that an isolated worker or
descendant has actually drained. Keep ordinary hosted advice and an
explicit enforced-isolation product distinct. Where the requested
contract requires the latter, bind the model to the verified executor's
current admission and actual namespace/cgroup/worker readback through
the lifecycle owner, including cancellation and exact prior-attempt
drain proof. Retain the existing host/turn/lease and package checks;
neither the model nor a caller-supplied digest can create authority.
Acceptance should cover an unavailable owner, unsupported host,
revocation during load or inference, stale replacement, actual shutdown
and the ordinary non-isolated advisory path. A factory and synthetic
test fixture are not proof of any of these live states. No new
implementation, compile, inference or device verification was performed.

## Dream context is not a committed learning record

The runtime Dream path is real, rather than a declaration-only candidate.
`harw-runtime/src/dream_run.rs:138-305,721-784` bounds transcript
enumeration, verifies the project route, excludes purpose-marked internal
and personal sessions, redacts recognizable secrets, and checks current
source admission around reflection. The Dream publication path also
requires the exact fenced job completion (see
`harw-ops/src/dream_run/publication.rs`). These are distinct from source
authorization for later learning.

The recent-context collector builds `ConversationHistory` from item
records and renders `to_model_messages()`; it does not select settled
turns against a committed terminal receipt or preserve source item
eligibility per rendered message. The existing
`dream_context_uses_durable_conversation_and_excludes_dream_transcripts`
test explicitly expects a lone ordinary user item to be included. This
is appropriate for reflecting on an open thread, not proof of an
executed outcome or a training label. Separate provisional context from
verified attempts, corrections and committed outcomes. A report's
terminal job receipt proves publication of that report, not the truth
or learning eligibility of each source statement.

There is also a projection distinction to keep at this boundary:
`harw-core/src/history.rs:619-645,696-710` withholds the current scoped
workspace snapshot format in the generic projection; legacy immutable
file-context revalidation occurs in the live session path
`for_model` (see `harw-core/src/attachments.rs:159-189`). Dream does
not use that live session path. Require a dedicated purpose-bound
reflection projection that excludes attachment bodies by default,
including legacy representations, rather than treating generic message
rendering or string redaction as an authorization decision.

Training is a separate pipeline. `harw-core/src/training_capture.rs`
defines opt-in metadata-only consent with tenant/workspace/session,
dataset, recipient and revision bindings; `trajectory.rs:70-139`
requires a separately trusted store for actual executor and assessment
receipts. `harw-ops/src/workbench/app_effect.rs:139-220` and
`app_effect/training_stage.rs` define reviewed encrypted staging and
fresh local projection. Exact searches found `TrainingReview::begin`,
`TrainingStageVault::create`, mounting the event tap, and the sole
`TrajectoryStore` implementation in test contexts, not a production
consent/custody owner in this source snapshot. Opaque dataset/recipient
commitments do not alone establish lawful source purpose or a right to
join a shared model's experience.

**Integration gate:** retain open-thread reflection when authorized, but
make the source class and revision explicit. Test synthetic open versus
completed versus cancelled attempts, protected and legacy attachment
representations, source rights revoked after selection, personal and
foreign-project exclusion, and ordinary in-scope text. No raw
conversation, attachment or provisional claim should become shared
training material through the Dream report. Bind any future training
producer to a real independent source-rights, receipt, consent and
recipient owner with closed-turn evidence, purpose-specific release and
durable deduplication. No model-only grant, no automatic export and no
training from an accepted Dream suggestion by default. This is a
static source/acceptance observation; no actual disclosure, model run,
training, compile or test execution was established.

### Narrow source candidate: purpose-specific Dream text projection

The subsequent source candidate changes only `harw-runtime/src/dream_run.rs`.
Dream now selects literal text parts from user and assistant items before
rendering. It does not call the general live-turn history projector, resolve
media, or retain legacy/scoped attachment bodies. The existing entire-session
exclusions, route recheck, redaction, record budget and byte budget remain
in place. The regression fixture exercises ordinary conversation text,
legacy and scoped file context, and URL image items. No live transcript,
restricted data, or model output is included in the fixture.

Patch preimage blob `9f44ba0d0c2451aff66105ad34d740dd01110584`, revised
candidate blob `fa0a8af33fe2606c0af475fcd75c04f2859eb7a2`; Git patch
application and whitespace validation succeeded against the exact
preimage. Rust toolchain/build unavailable in the inspection checkout;
neither the new test nor the suite was executed. This is not a full
source-purpose/learning eligibility gate: open-thread text is still
reflection context, not a committed learning record, and actual owner
approval remains distinct. The earlier 809-row hash check is historical
at its named source anchor, not a fresh receipt for this changed tree.
Reconcile the source candidate with later unavailable work before
product acceptance.

## Sparse FFN diagnostic: separate source-only correction

The historical `experiments/harw-moe-micro/upcycle.py:72-89` diagnostic
includes the gold answer suffix in its evaluated sequence. The historic
receipt remains unchanged. A new optional offline prompt-only/free-generation
evaluator and pure scoring tests now reside beside it. Exact verified
local snapshots and independently selected layer/corpus/manifest pins
are required; no network, training, weight upload, tool invocation or
authorization. The two comparison arms share the same literal prompt
and use the gold class only in scoring. Count nonpadding prompt routes,
last-prompt route, and actual exact generated result independently.

Three pure Python tests passed locally after the RED assertions,
including exclusion of gold/padding suffix routes and strict completion
shape. The evaluator was syntax-parsed; no model, layer, inference or
Rust test was executed. Public same-family samples including the reused
historic diagnostic cannot serve as blind held-out product evidence.
The historical source/receipt hashes remain tied to their original
revision. No private research, model weights, user traces, or user data
were transferred.

### MoE legacy sampling coverage – prompt-only diagnostic v2

The pinned historical source and corpus reproduce 12 gradient examples from four labels (`fs.read`, `git.status`, `job.status`, `skills.search`). The eight-row legacy diagnostic contains only those four labels; an oracle given the correct group can achieve 8/8 by selecting its first label. The 24-row legacy holdout includes 8 familiar-label and 16 label-unseen examples, with 2 null targets. Neither partition is independent; all examples are author-visible and only English is selected. `legacy_coverage.py` replays the exact pinned sampling schedule without importing model code. The revised evaluator reports both arms by exposure and abstention slices, separating invalid output, wrong tool, and wrong abstention. Six local pure-Python tests passed (three existing plus three new); the static coverage replay and four Python syntax trees were verified. No weights loaded, no new model inference/training, no historical source/corpus/receipt changes, no runtime permission or product-quality claim.

### WorkDrive v1 projection information-loss ceiling

The exact existing `cases.rs` and `driver.rs` are now checked by a separate static, source-pinned diagnostic. The adapter receives no narrative observations, and `reed`/`lime` have identical projected inputs but opposite deadline priorities. No projection emits Abstain or Refuted. Of 24 cases, 13 Refuted, 6 Unknown (3 require Abstain), 5 Supported: structural action upper bound 20/24, proposal-proxy claim upper bound 11/24, strict joint upper bound 8/24. These are generous mathematical ceilings on the pinned observation/output contract, not measured performance. The source-pinned pure Python companion reports them without executing WorkDriver. Three new local tests passed; the two Python syntax trees were checked. Existing fixture/driver/scorer/report semantics and historical receipts unchanged. Separate structural action and semantic evidence evaluation; no new model, Rust compile, training, or product authority claim.

### Evidence relation strand: bounded native advisory contract

Separate neural/typed channels by signal semantics: WorkState and execution progress, deadlines/priority, source claim/evidence relationship, independent verifier evidence, authorization/owner generation, and resource admission. Do not mix these into one score or let a relation prediction authorize a write. Density here is a property of the admitted relationship graph, not an automatic increase in confidence or parameter count.

New optional `verification::evidence_relation` module supplies purpose-specific Memory/Dream/Work interface pins, a bounded literal claim+source observation without host IDs, separate Supports/Contradicts/NotEnoughInformation/Abstain advice, and a source/revision/owner-generation-bound candidate. The existing NativeModel gains atomic package-pin checking at the same slot claim as inference, closing the check-then-dispatch package replacement gap for the new path. It preserves the previous infer API. Owner callback must validate current purpose, scope, source, admission and exact bytes before and after inference; actual revocation/lease and isolation enforcement remain host-owned. This is a linked source contract with no model registry entry, compiler activation, productive owner, trained weights, real data or deployment. Four new Rust tests authored (including exact wrong package rejection and stale/denied evidence); static patch apply and whitespace checks passed against exact existing files. Rust compiler not available, no tests compiled or executed. Do not present this as live model integration, privacy guarantee or learning pipeline.
