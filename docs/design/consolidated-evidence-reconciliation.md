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
