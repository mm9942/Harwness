# Private series owner integration

An ordinary adapter registration and an ordinary gateway translation do not opt into
series memory. The owner must have the same authenticated installation, foreground
visit, explicit per-work selection, approved destination and current job on both
sides. A profile path, an app ID or a UI selection cannot create this authority.

## Gateway

The native presenter uses the existing Workbench decision and `Installed` returned
by `Gateway::decide`. `Gateway::run_translation` remains independent and takes
no series input. For a separately selected, same-edition read use the following
sequence on the trusted worker side.

1. Resolve the enrolled wrapping key and existing independent memory checkpoint.
   Use `series::approval::memory_domain` for the scope. The memory floor cannot be
   the budget checkpoint. Resolve exactly one locally selected prior occurrence
   from the approved manifest. Do not bootstrap either floor from SQLite.
2. Call `Gateway::present_series_read` with the exact installed job and stage.
   Display `Pending::prompt()` on the authenticated CLI/TUI. Require affirmative
   confirmation of the identified prior occurrence and the work. Silence or
   rejection leaves memory off. No model or transport can approve this request.
3. Pass that request ID and decision to `Gateway::decide_series_read`.
   Workbench rechecks the human owner, store, session and revision. Only
   `ApprovedOnce` returns an `ApprovedRead`. Move it into the one call to
   `Gateway::run_with_approved_series`. The observer is local to this invocation.
   A refusal must never replay a job or send a second provider request.

The read handler needs two independent live inputs.

* The nonblocking inspector returns a `Stamp` from the enrolled identity and
  current account lease. Include the precise issued binding, association,
  authorization, approved stage, source, analysis roles and recipient. Rotate
  login epoch on logout or replacement. Return no value on ambiguity, contention
  or revocation. Never perform I/O inside the provider admission fence.
* `ProtectedReview` reads the private review and progress ledger. The `record`
  method must resolve the independently retained assignment checkpoint at each
  phase, the exact scope partition, public wrapping pin, independent memory head,
  context revision, allowed senses and disclosure frontier. Before invocation
  the fact commitment list is empty. `reopen_source` may only reopen the selected
  local occurrence. `observe` is a synchronous local handoff for the single
  witnessed hint. It does not authorize transport or a new provider call.

The concrete Workbench approval is read-only. It cannot authorize a correction
or retention. The worker reads after assignment and before reservation.
A future independent retention approval can retain only after
the existing bridge produces a committed receipt. Supply `publication` only for
confirmed facts, borrowing original source and slot ranges for verification.
Each fact needs its own approved stage and commitment. No raw run belongs in
the journal. The order of retention is authenticated receipt readback inside
the memory transaction, encrypted SQL commit, independent `advance` CAS, confirmed
floor readback, then ordinary delivery. These are separate durability boundaries.
The protected owner must exclude competing writers, fence ambiguous advances and
recover from the previously acknowledged checkpoint. A retry of an identical
fact and receipt leaves the same head. Never infer a trusted floor from SQL or
start another inference on lost acknowledgement.

## Android owner

Enable `paired-app-owner` and `app-provider-management` in the same native SDK.
Keep the pinned `MobileAppOwnerVisit` and the original `ProviderStore` in the
owner process. Inside `ReviewedRegistration.attach`, the protected native
implementation must install the approved page on that visit with
`MobileCore::install_approved_app` and a live Browser or Reader observer.
A source offer alone has no job approval. `CurrentOwner::series_snapshot`
must independently map the registered reference to the protected selection,
login epoch, association, original weak store handle, optional current access
and a bounded evidence reader. The default returns no snapshot. Only the
reviewed native owner may supply this mapping. Nothing on Binder can fill it.

After an authenticated OPEN, the Android owner schedules the question outside
the synchronous Binder transaction. Only the unlocked foreground activity that
owns the visit displays `SeriesReadDialog`. An explicit one-time confirmation
is an additional veto. The prompt cannot create host approval. No valid
snapshot means no prompt. Leaving the foreground retires the visit.

1. After confirmation and before submission, call `registerPairedSeriesAdapter(pin, reference, store)`
   on the same `MobileCore`. Keep the returned session. The encrypted intent
   consumes this attachment once, independently of submission. Do not repeat
   registration after a lost response. Reject restored or already submitted jobs.
2. Retain the role fence. Grant `ANALYZE_CONTENT` and exactly one of
   `TRANSLATE_DOCUMENT` or `EXTERNAL_DOCUMENT`. Add `EXTERNAL_ANALYSIS` only for
   explicitly selected external analysis. Never grant chat through this path.
3. After the native analysis review, independently bind `series_document` to
   that review, the active frame and the actual selected recipient. Complete
   the analysis once and use `prepareDocumentWithSeries` or
   `prepareExternalDocumentWithSeries` on that same session. Reconfirm any
   changed budget. Preserve live source, role, account and batch receipt checks.
4. On cancellation, foreground loss, package change, logout, re-pair or Binder
   death, revoke the registration and session, cancel permits, then close the
   visit. Missing approval must block this operation without a silent retry.

The current Binder job wire does not carry SDK objects, validated hint bundles
or a private journal. Separate applications need an independently approved
owner-side execution and typed result handoff before this path can be enabled.
Do not transfer provider handles, credentials, snapshots or raw source in a
new IPC field. Local list translation cannot yield a paired settlement receipt.
