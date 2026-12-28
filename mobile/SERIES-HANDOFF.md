# Protected series handoff

The consent described in [SERIES-OWNER.md](SERIES-OWNER.md) allows the
selected provider to use reviewed hints. Browser and Reader receive only
the approved translated page. Binder v1 stays unchanged. No hint, raw
source, review, credential or native handle belongs in its parcel.

## Purpose and proof

The private protocol type `series::delivery::Review` has no deserializer.
Both owners need independently authenticated copies of the exact operation,
association, login incarnation, visit, work, recipient, hints commitment,
reviewed page and access record. The visit must be unique and retired on
replacement. The evidence reader computes `commitment` over one to eight
independently witnessed values, including their local slot IDs. Keep these
digests private.

The server seals a distinct `ReviewedPage` inside the existing installation
recipient envelope. It carries the translated page and a commitment to its
purpose and review. It cannot be opened as an ordinary page. The receipt
authenticates the encrypted bytes. The commitment checks exact agreement.
Neither establishes actual provider use on its own. The protected journal
must attest which reviewed values the committed invocation used. Never
infer that from an observer, a spent intent, RESULT or a local candidate.

## Server publication

* In the independently approved translation path, retain the actual
  `Dispatch::Committed` value. After settlement, inside
  `Managed::with_series`, call `Stage::admit_reviewed_page` with the
  original commit, live capture and the execution journal's review.
  This checks the sealed owner lease, exact access, source and receipt.
* Release the transaction and call `owner.reopen()` once. Consume the row
  with `ReviewedSettlement::deliver` using the original stage, claim and
  installation wrapper. The issuer must apply its existing membership,
  recipient, claim, expiry and budget checks around publication. Pin the
  independent checkpoint and recheck the exact execution and visit in
  `PendingPage::commit` under the existing job fence.
* Only a successful store acknowledgement returns `Published`. Supply
  its `into_parts()` tuple to the protected settlement journal over the
  authenticated owner path. Reconcile an uncertain result. Never invoke
  the provider again or publish the page through the ordinary branch.

## Mobile and Binder

Use `app-provider-management` and `paired-app-owner` together. The
registration contract on the separate `cd36cb06` branch supplies
`MobileCore::prepare_reviewed_job` and `PairedJobRegistration.offer`.
Keep the original window, registration, native reference and store.

1. After OPEN, foreground consent and the exact role review, call
   `Handoff::open(review, owner, reference)` inside the installer. It loads
   the approved native job from the existing registration. Publish access
   and `handoff.evidence()` together in the original protected `Snapshot`.
   Require `handoff.current()` when projecting access. Do not re-enter
   the projection or page observer from the independent live inspector.
2. The installer implements `ProtectedReview`. Its `current` reads the
   unlocked visit, consent, authorization, role fences, source, frontier,
   account and expiry independently. Its `take` consumes the same witnessed
   evidence once across concurrent handles. Its `settled` checks actual use
   against the protected publication tuple. Missing or ambiguous state
   must return no value.
3. After a separately approved RESULT, the installer obtains a new
   one-use RESOLVE approval and calls
   `MobileSeriesResolve::arm(handoff, sequence)`. Transfer that opaque
   handle and the corresponding `IssuedJobIntent` to
   `GuardedSeriesResolve.arm(window, intent, handle)` on Main. The
   registration's claim callback still consumes the exact installation
   challenge at signing. No FFI constructor or signing key is exposed.
4. The guarded action checks the immutable request and visit, consumes the
   incoming proof and uses the original paired session. The SDK verifies
   the encrypted receipt, protected purpose and exact page. The action
   retains the disclosure guard for the final window check and retires it
   on all exits. Recheck private app node bindings or EPUB occurrence at
   atomic application. Never fall back to ordinary RESOLVE on failure.
5. Clear the projection, revoke the handoff and cancel permits synchronously
   on pause, cancellation, Binder death, logout, re-pair, grant expiry or
   replacement. Ordinary independent translation remains available with
   series memory disabled.

## Remaining production dependency

The current gateway observer witnesses a local hint. It does not record
provider consumption or supply a protected cross-process review journal.
The gateway must supply that execution record and select reviewed publication
in its managed completion path. The authenticated installer must project
that record, provision the one-use action approval and transfer the native
handle to the owner UI. These entry points have no default issuer.

Browser at `740d9718` needs a trusted `ReviewedBinderPage` issuer for the
selected work and frontier. Ready at `54a1f2e6` needs a trusted
`ReaderOwnerOffer` and a provisioned `HARW_MOBILE_SIGNER` pin. Their local
translation candidates cannot supply a paired settlement.
