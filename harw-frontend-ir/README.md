# Harw frontend IR

The library contains two separate dialects:

- `compile`: bounded closed JSX/TSX templates for app-owned UI; fixed rendering targets.
- `live`: renderer-observed document projection. Surface, navigation epoch, revision, stable source-slot IDs, protected groups, semantic roles, and source digests form an immutable `Plan`. `compile` emits exact ordered literal patches only; no model-supplied selector, HTML, script, URL, target or execution capability.

## Live Android Browser consumer

A user-loaded WebView remains responsible for HTML/CSS/JS layout, interaction and navigation. The trusted origin-pinned isolated-world adapter observes the visible public source text and assigns stable slots. Form values, private/hidden content, other frames and credential sessions are not available to the translator. The Android consumer creates a document-scoped foreground-only IR, with no persistent memory access. It rechecks actual live source and visibility before transmission and again before native application.

`harw-mobile-ffi::ProviderStore::prepare_local_page_translation` lowers the live renderer frame into `harw_frontend_ir::live::Plan`, validates and encodes semantic roles, ordered group ordinals and literal text in a bounded model payload. Native node IDs, navigation identity, source digests and group IDs remain local. The existing exact provider admission and local user approval path owns transmission. `LocalPagePermit::execute_confirmed` accepts the app's freshly checked frame and rejects stale identity/source before network dispatch; compiles returned ordered values into typed `LocalPageCandidate` patches. The application rejects mismatched IDs/groups/roles and checks the renderer again at apply. Undo is renderer-owned using original exact values. A compiled candidate is never authority to read a document or modify a frame.

Plain detached literal translation and Reader's existing API remain separate and compatible. This is not a full replacement browser engine, a general HTML/JS compiler or a completed TUI migration. Use the same typed contracts to integrate additional presentation targets explicitly.

## Mandatory reviewed template route

The native Rust entry points are `mobile/rust/src/offline_frontend.rs` under
`app-provider-management`. The app binds an authenticated `Owner` independently
of package inputs. Its immutable review fixes the compiler source revision,
scope, syntax, target, original and generated revisions, policy, source digest,
ordered cases and golden output via `profile_reference`. Compile a candidate with
`bundle::required::compile`. Independent checker receipts are required before
`publish` and again at `render`. Each effect requires an atomic current-owner
check. Missing, rejected and abstained cases leave the package unpublished.
The public v1 structural functions are unsuitable for this route.

The only public React adapter entry is `requiredRenderer(React, owner)`.
The host must supply the independently approved full React envelope from
the native gate via `currentApprovedReactEnvelope()` and commit the element
only while the approval and access remain current via `commitIfCurrent`.
There is no production manifest, checker store, platform WebView owner or
browser acceptance result in this crate. The JS fixture is synthetic.

## Mobile SDK contract 2

Single-page, local document and external document permits now return a
process-local generated revision after compilation. A fresh exact frame
and this revision are required by `take_if_current` on that same permit.
Rejection consumes the result. The SDK's `HarwPageRenderer` must probe
current rights and the live frame, and atomically compare and apply all
literals. A successful native take alone proves no DOM write. The separate
`ContentCandidate` object remains an opaque one-shot handle. Regenerate
UniFFI bindings together with the SDK before using the changed interface.

## Android first-run introduction

The app's existing `MainActivity` → `FirstRunScreen` route checks the exact
localized public introduction immediately before Compose draws it. The
optional offline release covers this one slot. It never controls actions,
setup readiness, user permissions or live document access.

The release owner provides two build inputs to both native and Android builds.
`HARW_ONBOARDING_RELEASE` is the independently approved lowercase BLAKE3
digest of the complete UTF-8 `HARW_ONBOARDING_MANIFEST` JSON (at most 64 KiB).
Never derive the trusted pin from the candidate at installation. The native
binary embeds the manifest and pin. The app separately pins its expected
release. A mismatched build, invalid package, unsupported locale or missing
receipt suppresses this text. Omitting both inputs leaves the original
Android resource installed without the optional release.

The exact wire schema is in `mobile/rust/src/offline_frontend/onboarding.rs`.
Version 1 requires the compiler revision, checker revision and all four locale
entries. Each has one JSX paragraph with Text ID `onboarding_intro`, the
independent expected HTML, the complete required envelope in hex and a checker
receipt for its profile, artifact and case. Scope is the content digest of
`dev.harw.mobile.first_run.onboarding_intro.v1/` followed by the locale key.
The native owner validates the selected entry, stages only matching bytes in
memory and admits the immutable resource for literal rendering. The approved
pin binds the receipt contents. Trust in the independent review and the
choice of current release belongs to the build owner. No release or signature
is supplied by these sources.
