# Embedded app adapter v1

Build the mobile library with `app-provider-management`. The common Android
export uses one `harw_mobile_ffi` namespace. The embedded host owns its app
home and keystore. Keep the session open until applying or discarding results.
Close UniFFI objects on every exit. Call revoke on loss of authority, including
backgrounding for foreground-only content.

## Minimal Kotlin consumer

The caller supplies a ProviderStore, a capture function for the current
selection, an interactive review and a revision-checked UI write. Perform
blocking provider calls off the UI thread. A reviewed local provider may
send data over the network and incur charges.

```kotlin
import uniffi.harw_mobile_ffi.*
import kotlinx.coroutines.*

suspend fun translateSelection(
    store: ProviderStore,
    approved: List<AdapterCapability>,
    capture: () -> ContentFrame,
    confirm: suspend (ContentFrame, LocalTranslationReview) -> Boolean,
    applyIfCurrent: (ContentFrame, LocalPageCandidate) -> Unit,
) {
    val manifest = AdapterManifest(1u, "dev.harw.example",
        listOf(AdapterCapability.TRANSLATE_CONTENT))
    store.registerAppAdapter(manifest, approved).use { session ->
        try {
            val original = capture()
            session.prepareTranslation("und", "de", original).use { permit ->
                try {
                    if (!confirm(original, permit.review())) return
                    val fresh = capture()
                    withContext(Dispatchers.IO) {
                        permit.executeConfirmed(fresh).use { candidate ->
                            withContext(Dispatchers.Main.immediate) {
                                val current = capture()
                                val patches = candidate.takeIfCurrent(current)
                                applyIfCurrent(current, patches)
                            }
                        }
                    }
                } finally {
                    permit.cancel()
                }
            }
        } finally {
            session.revoke()
        }
    }
}
```

The example assumes entry on the main thread. In production, bind cancellation
to the lifecycle independently of coroutine completion. A blocking call can
outlive coroutine cancellation. No automatic retry is safe after transmission.
The existing Kotlin wrappers share HarwOperation for cancel and close.

## Authority and ownership

* A manifest requests a subset. The trusted embedder passes a separately
  approved subset. Registration does not authenticate the app ID, replace
  Android isolation or restrict a caller that already holds ProviderStore.
  Give a plugin only its scoped session. Empty approvals grant nothing.
* ContentFrame wraps the existing LocalPageFrame. Passage uses opaque book and
  selection IDs. Page uses the live renderer identity. Preserve epoch, revision,
  IDs, groups, roles and exact text. Never reconstruct fresh input from the old
  capture. The candidate is consumed even when a stale take fails.
* For reverse access, implement ReviewedSelection.takeSelection, rechecking
  foreground authorization on the host. Register one offer with offerSelection.
  prepareSelection requires ReviewedSelection and TranslateContent, consumes
  the offer before calling foreign code and returns a permit for separate review.
  A host must revoke on invalidation and avoid retaining the session in a callback.
* Chat, document, external chat and external document each have a separate
  capability. Existing account leases, provider checks and permit rules apply.
  No implicit fallback, IPC, remote job grant, memory access or agent execution
  follows from any of these flags. Paired owners stay on their authenticated API.
* Revoke is idempotent and cancels outstanding permits. It cannot undo a send.
  At most 64 live permits per session are tracked. Release consumed handles.

## Export and verification

Run mobile/scripts/build-common-app-sdk with its usual arguments on a clean
checkout. Distribute the printed manifest digest through a trusted channel.
Before loading the verified export in a private staging directory run

```sh
python3 mobile/scripts/common_app_sdk.py verify "$SDK_DIR" "$APPROVED_SHA256"
python3 -B mobile/scripts/test_common_app_sdk.py
cargo test --manifest-path mobile/rust/Cargo.toml --features app-provider-management
```

Keep existing consumer pins until each app has tested its generated bindings,
JNA runtime, ABI and signed installation. SDK contract version and generated
UniFFI binary compatibility are separate checks. Do not mix exports.
