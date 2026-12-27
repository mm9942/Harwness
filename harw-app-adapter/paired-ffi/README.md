# Paired app integration

Source baseline is server PR 199 at 1f399d55b836503239241dc5411dcbdcbc4cdf18. This standalone leaf supersedes the commitment-only and raw-port versions. It consumes RemoteHarwness::paired_app_port, PairedAppPort::current and bounded history. No new connection is opened.

## Composition in the trusted native app process

1. Keep the existing enrolled Arc<RemoteHarwness> and the authenticated RemoteSource that received the owner decision. Before approval, NodeEnrollment::from_existing(client, installation, custody, review) checks the gateway and key pin and captures the current restricted port for each expected target. Supply installation facts from platform package/signature checks and the membership registry. The stable partition must distinguish tenant, user, app installation, profile and server. Keep intent custody separate from the installation recipient key. Install the resulting Arc with install(). Invalidate on logout, package, membership, session or key changes via revoke(reference) or disconnect(). Installing a replacement invalidates outstanding handles.
   Supply node::SdkReview with the live CallerRegistry, the owner's existing
   Tokio Handle, a cancellation token scoped to this exact visit, and one
   to 1024 distinct node::ReviewTarget entries (job, session, generation).
   A target is an upper bound, never approval. The owner binds the registry's
   decision lookup to this pinned review, invalidates it before rollover,
   and supplies the same decision fields as the mobile owner. Do not use
   a companion caller identity on this dedicated-peer path.
2. For register_job(source, reference, issued, permissions), the native owner supplies the exact binding returned by Issuer::issue under the server membership guard. Never derive it from reserialized data. The owner delivers the matching WorkId, session, expiry, membership revision, installation key, actions and recipient pin over its authenticated approval path. Source identity and the 15-minute ceiling are checked at registration. Wrong or replaced ports fail closed. No grant creation RPC, arbitrary job selector, token or signer is available in Kotlin.
3. Pass single_literal_slot only for a compiler-reviewed unprotected single slot. Legacy delivery supports one UTF-8 value. A reviewed Browser or Reader group must omit single_literal_slot and use the separate page path below. Use the existing compiler's private slot binding when applying results. Never split a string to fit several slots or interpret markup.
4. register_message is a distinct owner decision with its own session, expected cursor, binding and message key. register_response requires another grant and an independently authenticated ConfirmedTurn from the owner's message ledger. The send binding, sent intent, key, session, generation and cursor range must match. A conflicting mapping invalidates the parent. Do not construct ConfirmedTurn from queue position, visible text, latest turn or model output. Where no authenticated mapping exists, withhold the response handle. Only matching final assistant text is returned from bounded history pages.
5. The native owner must retain the resolver and re-register from current authenticated state after process death. Use restore_job or restore_message for every re-enrollment of an existing operation.
   The native first-issuance path creates the encrypted record before exposing
   a reference. The restore path can only open an existing compatible record
   and cannot send again, even through lookupRegisteredApp. A new operation
   requires result permission as enforced by the server. Keep the custody directory and quarantine evidence private and persistent. Any missing or rolled-back state requires owner reconciliation. A local commitment cannot substitute for server budget settlement.

The direct SDK visit rules match the server attachment review at
b0769c33be6fdd6056d228a4347d11b46975c394. Registration does not acquire
a successor port. A new carrier requires a new review, with restore-only
evidence for a prior operation. Drop the old enrollment and cancel its
visit token before installing the replacement. A stable RemoteSource is
insufficient to authorize an operation.

## Android packaging with one owner library

Use UniFFI 0.32.2 and the exact Android shared library containing the installed
`NodeEnrollment`. Each separately loaded copy owns its own process-local
`OWNER`. In a combined owner crate, link this component as an rlib and retain
the UniFFI exports at the owning crate root once under the integration feature.

```rust
harw_app_paired_ffi::uniffi_reexport_scaffolding!();
```

Generate from the final, unrenamed owner library. From this directory, use
the existing pinned bindgen executable built with Cargo metadata support.
Use absolute paths and an empty staging directory. Generation invokes
Cargo metadata and belongs to the coordinated build step.

```sh
CARGO_NET_OFFLINE=true "$BINDGEN" generate --library "$OWNER_SO" \
  --language kotlin --crate harw_app_paired_ffi --metadata-no-deps \
  --no-format --out-dir "$STAGING"
```

The per-crate `uniffi.toml` enables Android cleanup and leaves the library
name to the input filename. UniFFI strips the leading `lib` and file suffix.
For a combined `libharw_mobile_ffi.so`, verify the resulting
`uniffi/harw_app_paired_ffi/harw_app_paired_ffi.kt` loads `harw_mobile_ffi`.
Keep the existing mobile binding alongside it. With metadata limited to
the current crate, invoking from the mobile directory alone cannot be
relied upon to find this component's configuration. Do not pass the flat
per-crate TOML as a global `--config` file.

The mobile baseline at `8be54c4a` stages only
`uniffi/harw_mobile_ffi/harw_mobile_ffi.kt` in `mobile/scripts/build-native`.
Its owner must explicitly include and attest the paired Kotlin output too.
The mobile manifest at that pin still lacks the paired dependency.
For a separate native app owner, use its own enrolled library and matching
loader. Never ship a detached paired library to access a different process.

Release checks include both generated files and the owner ELF in provenance,
exported paired lookup and restore symbols, the generated UniFFI checksums,
Android SDK 34+ at compile time for SystemCleaner, AndroidX annotations,
Kotlin coroutines and one compatible Android JNA AAR containing
`com.sun.jna.internal.Cleaner`. Preserve native JNI exports and verify 16 KiB
ELF and APK alignment. Exercise native installation → Kotlin lookup → revoke
on the same owner with controlled fixtures. A successful host check alone
does not prove Android loading or enrollment.

## Kotlin entry points after binding generation

Use lookupRegisteredApp(reference) after fresh issuance. Repeated lookups share the same durable intent fence. Use restoreRegisteredApp(reference) after authenticated restoration; restored write handles never resend. A missing handle means no access. job() exposes submitOnce, status, resultCommitment, canControl, control, resolveSlot and the legacy resolveText. resolveSlot returns one Literal(slotId, text, epoch, digest) after verifying the receipt. Match it against the live compiler revision and private slot mapping before applying. Slot identity is bound locally at issuance, not an additional server assertion. Legacy records missing the slot cannot be upgraded in place. Persisted commitment and independent recipient approval are mandatory for resolveText. After ambiguous delivery, observe status. Do not retry a mutation. Control requires the last observed revision. message() exposes submitTextOnce. responses().page(0, 0) starts the approved history window. Pass both returned cursor fields unchanged until End. The cursor is opaque, including the local terminal pair (0, 1). The registered turn ID must be the exact durable ItemAdded ID confirmed by the owner. The server reconstructs ordinary item IDs during replay, so a live turn identifier alone is insufficient.

The session owner and generated bindings must share one native library instance. No Android device or live provider validation is implied by this source.

## Ordered in-place page results

For an authenticated IssuedRegistration.page, construct PageApproval::from_observer
with the exact owner binding, issued PageProjection and a nonblocking native
observer of the live PageProjection and approved Snapshot on that visit. The
observer must derive the current route, group, source, model and context from
the owning compiler. Return None when the epoch changes, the data is unavailable
or user consent is revoked. Never replay captured values as current state.

Use register_page for first_issue only, otherwise restore_page. Require Result
and Resolve and no single_literal_slot. Encrypted local intent pins the page.
After resultCommitment, call resolvePage(). Only PageResult.Ready contains
ordered literal IDs and values. Verify document, revision, receipt and exact
private source mappings again on the UI commit thread. Apply the whole group
to existing text nodes. Preserve anchors, navigation handlers, attributes and
inline structure. Roles such as navigation, menu, prose and footnotes, their
distinct scopes, original values and undo state belong to the compiler. Drop
a stale group and re-observe. Never route a page through resolveText, invent
missing slots, render model markup, or use the browser dialect for a reader.
The shared protocol limits the canonical escaped batch JSON to 10 KiB,
including metadata, and the sealed record to 64 KiB. Form smaller reviewed
groups upstream as necessary. Do not truncate results or retry an execution.
## Native Reader observations

For an EPUB group pass ObservePage::Reader { approved, capture }.
Freeze approved from the reviewed manifest before issuance. On each call
capture returns the current (PageProjection, ReaderPiece, Snapshot) under
the same live import and install grant. Require Dialect::Reader and source
IDs assigned by the native compiler. Use the shared reader_source_digest
function for originals. Never substitute the Browser hash. Require real
owner-issued series, work and edition references. A series identifier
never grants series memory access. A missing reference blocks this path.

Preserve zero-based spine occurrence and paragraph, chunker version and the
half-open UTF-8 byte range. The owner checks boundaries against the actual
source. Keep a private mapping of each stable slot to its original path,
UTF-8 range and display offsets. Never infer this map from the translated
values or their positions. Any missing observation, reimport, route change
or source mismatch retires the approval. Use a fresh authenticated owner
decision to restore an approved operation.

After an asynchronous handoff recheck the original immutable Ready value
against the same job with pageIsCurrent(document, revision, epoch,
receiptDigest) off the UI thread. The check reads encrypted custody.
Under the app's commit guard compare the original node or anchor bindings
again before applying the group or updating the encrypted sidecar. Do not
serialize the native observer, reveal slot paths, or advance a reading
frontier on completion.

## MobileCore native link composition

The trusted native package owner links this crate as an rlib into the same
cdylib that owns MobileCore. Generate the Kotlin namespace from that final
library with UniFFI 0.32.2, mapping its library name to the package's actual
soname. Do not load another copy of the enrollment registry.

MobileCore::new restores the LocalNode (mobile/rust/src/identity.rs).
core/route.rs and core/route/managed.rs construct the exact RemotePort held
by backend.rs. NodeContext::from_transport_node only binds identity and
profile. It cannot recover this connection. The owner must wire the following
inside its native link lifecycle, outside the public Kotlin ABI.

1. Bind registry::CallerRegistry::bind(&local, &custody, inspect, membership, decision)
   from the trusted owner. inspect reads the current OS package, UID,
   Android user, install instance and current signing certificate for the
   authenticated caller. Reject shared UID, package replacement, certificate
   rotation and IPC death before returning the snapshot. membership reads the
   independently reviewed Association including the host signing lineage,
   key roles, companion member key and caller installation key. decision
   reads one immutable Decision from the authenticated owner ledger by
   exact binding. No method is a foreign constructor. Never reconstruct
   owner decisions from app data or the receipt being checked. Capture a weak reference to the exact
   active Link. Call MobileVisit::capture(&remote, link.stop.clone(),
   runtime.handle().clone(), installation.clone(), &local, registry,
   &profile, resolve).
   Use the existing LocalNode and SDK ConnectionProfile from the original
   transport plus the authenticated owner membership node. Their fingerprints
   must match the dedicated installation and gateway pins. The nonblocking resolve callback must check current Arc::ptr_eq on Link,
   verified package/signing identity, profile epoch and membership revision,
   returning that Link's remote.clone() only while authorized. Fail closed
   on lock contention. Do not hold the state lock across capture or registration.
   same_link alone accepts replacement. Never capture a constant port.
2. NodeEnrollment::from_mobile(visit.clone(), installation, custody) checks
   that binding and both existing custody keys. Call admit_mobile(reference,
   &binding, observer) then install. Use Some(ObservePage::Browser(Box::new(live_capture)))
   or Some(ObservePage::Reader { approved, capture }) for an issued page. All other operations require None. Keep callbacks
   nonblocking, backed by weak references to live owner state. Recheck owner
   state on every disclosure and revoke affected references before grant changes.
   Cancel the visit and disconnect before replacement or runtime shutdown.
3. Independent processes require their own verified enrollment or a reviewed
   typed companion boundary. No native pointer, bearer or key crosses IPC.

This leaf provides the receiving API. MobileCore's private state callback,
package validation, authenticated issuance delivery and app-specific key
custody must be supplied by the owning package. No default enrollment exists.

The registry matches the whole decision for each mobile grant, including
the operation, exact binding, generation, expiry, rights, recipient, first
issuance and target. Revocation is sticky for an existing handle. A dropped
acknowledgment requires a new authenticated restore decision. CallerRegistry
is an in-process view of existing owner state and never provisions a grant.

## Attributed companion jobs

The default build has no companion route. With feature `companion`, the
native owner attaches one protected installation service to CallerRegistry
before MobileVisit::capture. It must independently retain the reviewed
association digest and current server-issued Decision, verify the actual
Binder principal for each approved operation and revoke on caller death.
Never reconstruct an Attachment from only the client request. Bind signer
custody to the installation and a single reviewed action. The signing
service must reject changed or stale requests before using the key. Plain
chat, connection renewal and dedicated-peer fallback are unavailable on
this path. The nested companion RPC is sent over the exact pinned
RemotePort. The challenge and proof share one deadline. Only the server
can settle an uncertain effect. No signer is provided by this crate.

The dedicated-peer path checks the local transport key against installation_key.
It is not a companion grant. Do not substitute the companion key, equate the
current certificate to a signing lineage, or open an unverified IPC path.
Separate caller association and server-side revocation evidence are required.
