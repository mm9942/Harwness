# Protected series handoff

The Android consent in [SERIES-OWNER.md](SERIES-OWNER.md) permits the selected
translation provider to see matching reviewed hints. It gives the separate
Browser or Reader app permission to receive only its approved page result.
The Binder v1 request and reply shapes stay unchanged. No hint, source text,
key, review record or session handle belongs in the parcel.

## Native integration contract

Use `providers::adapter::series::handoff` inside the mobile owner with
`app-provider-management` and `paired-app-owner`. It has no foreign
constructor. All steps below depend on a real authenticated owner. No owner
implementation or production registration is installed by this adapter.

1. After per-work approval, foreground consent and analysis review, pin the
   issued first-use `Arc<PairedJob>` and the independently approved `Review`.
   Use the actual issued WorkId, binding, page, occurrence, wrapping recipient,
   account incarnation, association and unique visit. Obtain the exact
   `Access` from the protected journal with the reviewed `series_document`.
   The owner computes `commitment` over the ordered, independently witnessed
   series values and approved original slots. Keep this digest private.
2. Implement `ProtectedReview` against the authenticated session. Its
   `current` must derive the full record from live state independently,
   including the unlocked foreground visit, selection, registration, source
   rights, disclosure frontier, role permissions, login and expiry. Return
   no record when unavailable. Avoid cycles back into the adapter or page
   observer. Its `take` must consume the exact witnessed selection once even
   across concurrent handles. Do not treat a lookup, a spent intent or the
   local gateway observer as permission to transfer hints.
3. Call `Handoff::open` once. Install `handoff.evidence()` as the accepted
   visit's `Snapshot.evidence`. Require `handoff.current()` when projecting
   that access. The existing series preparation path checks the original
   frame, analysis partitions and provider route before dispatch. Never
   start a second translation to obtain a receipt.
4. Only the protected execution owner can supply `settled`. It must attest
   actual use of that exact hint commitment in the committed job and bind
   the same review to the delivered `SealedReceipt` and page result digest.
   A RESULT response alone cannot establish this. Local list translation
   and an unrelated settled page are ineligible.
5. Keep the existing separately armed RESULT and RESOLVE operations. For
   this purpose the native RESOLVE action calls `handoff.resolve(epoch,
   digest)` once with its independently approved commitment. Use
   `Disclosure::take_page` for the ordinary translated page reply. Retain
   the guard and call `Disclosure::current` in the final disclosure check
   before retiring the action. The app still has to recheck its own active
   private node bindings or EPUB occurrence before atomic application.
6. Revoke the handoff and cancel permits synchronously on loss of focus,
   cancellation, Binder death, logout, re-pair, expiry or registration
   replacement. A failed or ambiguous operation has no automatic fallback.
   Ordinary translation without series selection continues independently.

## Remaining integration

The current owner must supply the protected evidence and settlement projection
and select this guarded RESOLVE path for the approved purpose. No production
`ProtectedReview` exists here. The default absent mapping leaves memory off.
A change to the owner registration, native action wiring and release packaging
requires coordination with the owner implementation.

Browser at `740d9718` needs a trusted issuer for `ReviewedBinderPage` with
an explicit work and current frontier, separate from site preferences.
Ready at `54a1f2e6` needs a trusted `ReaderOwnerOffer` producer and a
provisioned `HARW_MOBILE_SIGNER` pin. Their local provider paths have no
paired settlement authority. Neither app should reconstruct a scope or
credentials from a site, book, translation candidate or returned page.
