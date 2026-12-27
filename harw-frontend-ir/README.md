# Harw frontend IR

The library contains two separate dialects:

- `compile`: bounded closed JSX/TSX templates for app-owned UI; fixed rendering targets.
- `live`: renderer-observed document projection. Surface, navigation epoch, revision, stable source-slot IDs, protected groups, semantic roles, and source digests form an immutable `Plan`. `compile` emits exact ordered literal patches only; no model-supplied selector, HTML, script, URL, target or execution capability.

## Live Android Browser consumer

A user-loaded WebView remains responsible for HTML/CSS/JS layout, interaction and navigation. The trusted origin-pinned isolated-world adapter observes the visible public source text and assigns stable slots. Form values, private/hidden content, other frames and credential sessions are not available to the translator. The Android consumer creates a document-scoped foreground-only IR, with no persistent memory access. It rechecks actual live source and visibility before transmission and again before native application.

`harw-mobile-ffi::ProviderStore::prepare_local_page_translation` lowers the live renderer frame into `harw_frontend_ir::live::Plan`, validates and encodes semantic roles, ordered group ordinals and literal text in a bounded model payload. Native node IDs, navigation identity, source digests and group IDs remain local. The existing exact provider admission and local user approval path owns transmission. `LocalPagePermit::execute_confirmed` accepts the app's freshly checked frame and rejects stale identity/source before network dispatch; compiles returned ordered values into typed `LocalPageCandidate` patches. The application rejects mismatched IDs/groups/roles and checks the renderer again at apply. Undo is renderer-owned using original exact values. A compiled candidate is never authority to read a document or modify a frame.

Plain detached literal translation and Reader's existing API remain separate and compatible. This is not a full replacement browser engine, a general HTML/JS compiler or a completed TUI migration. Use the same typed contracts to integrate additional presentation targets explicitly.
