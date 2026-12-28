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

## Reviewed terminology, continuity and verification

Request and independently grant `AnalyzeContent`. Each auxiliary role must
have an exact supported local API assignment and a destination-bound key.
Missing, disabled and external role assignments fail closed. An external
**translation** assignment is supported by the document handoff below.
No arbitrary prompt, tool, URL, renderer handle or account field goes into
a role request. Exclude credentials, URLs and private controls at capture.
The native text filter rejects common markers but cannot identify every secret.

1. Call `session.prepareAnalysis(sourceLocale, targetLocale, input, tasks)`
   with `AnalysisInput(content, translation)`. Use the exact Page or Passage
   ContentFrame. Supply an empty patch list for a pre-translation pass. A
   Verification pass requires the complete ordered LocalPagePatch candidate.
   Each `AnalysisPartition(role, first, count)` covers 1–64 consecutive
   heading, prose or footnote literals starting at a zero-based frame ordinal.
   Keep inline groups whole. Same-role ranges cannot overlap.
2. Inspect `permit.review()` including reviewId, source kind, locales, ordered
   requests (partition, provider, model, endpoint, inputBytes, outputLimit),
   plannedRequests, totalInputBytes, reservedOutputTokens and parallelism.
   At most 8 requests per permit, 12 KiB JSON and 2,048 output tokens each,
   narrowed by model limits. Input bytes exclude fixed instructions and
   provider framing. Reserve the document budget below before approval.
   Show the actual source, intended hint sharing, all recipients and combined
   ceilings. The host must enforce one aggregate workflow limit including
   any later checks. Obtain explicit approval before any send. Review the
   actual candidate and verification recipients again before verification.
3. Off the UI thread call `permit.executeConfirmed(approvedReview, index, fresh)`
   once per zero-based review index. Reprobe the foreground source each time.
   Use at most the reviewed parallelism (at most two), serializing the same
   endpoint. Each failed execution retires the plan. No retry or repair loop.
   The review expires after 120 seconds and each call has a 30 second timeout.
   Cancel on navigation, selection change or authority loss and revoke the
   session, even if a blocking call outlives its coroutine.
4. Call `permit.finishConfirmed(fresh)` once for ordered AnalysisResult values
   (partition, findings, inputTokens, outputTokens). Terms carry evidence
   and rendering. Relations carry subject and other evidence plus kind.
   AnalysisSpan gives the original frame ordinal, slotId, exact quote and
   half-open UTF-8 byte offsets start/end within that literal. Checks carry
   ordinal, slotId and verdict. Findings are untrusted advice. No writes to
   series memory, automatic correction or renderer effects occur.

### Role JSON

The fixed role instruction selects the output schema. Group numbers in the
request start at one within a partition. Only Verification sends translation.

```json
{"source_locale":"ja","target_locale":"de","rows":[{"role":"prose","group":1,"source":"花","translation":"Hana"}]}
```

Each response is one closed object. The three examples are independent.
Evidence slot is a zero-based row within the partition. Quotes must match
exactly once there. Quotes and renderings are each at most 128 UTF-8 bytes.
Allow at most eight terms or relations and exactly one check per input row.

```json
{"terms":[{"source":{"slot":0,"quote":"花"},"rendering":"Hana"}]}
{"relations":[{"subject":{"slot":0,"quote":"花"},"other":{"slot":1,"quote":"太郎"},"kind":"uncertain"}]}
{"checks":["ok"]}
```

Kinds are parent_of, adoptive_parent_of, biological_sibling, adoptive_sibling,
spouse, address or uncertain. Verdicts are ok, meaning, omission, terminology,
continuity or formatting.

### One-shot document handoff

For a pre-translation permit, use the same session and the additional
TranslateDocument or ExternalDocument grant. Before analysis dispatch call
`previewDocumentWithHints(content, permit)` or
`previewExternalDocumentWithHints(provider, account, model, content, permit)`.
After finish, keep the analysis handle open and call
`prepareDocumentWithHints(content, permit)` or
`prepareExternalDocumentWithHints(provider, account, model, content, permit)`
with a new capture. Native code consumes its own sealed findings once.
Source kind, snapshot, locales and role pins remain bound. Compare the new
document review with the approved reservation before execution. Require the
same recipients, account, model, scope and plan and no increase in any
approved limit. Stop and require new approval on mismatch.

Preview reserves 2,048 extra JSON bytes per batch. Actual review counts the
serialized bytes. Both use the same reduced context for IR planning. A
batch receives the fitting prefix of applicable findings in review order.
Source names must occur in that batch. No slot IDs are sent. Example field

```json
{"hints":[{"type":"term","source":"花","rendering":"Hana"},{"type":"relation","subject":"花","other":"太郎","kind":"uncertain"}]}
```

The original no-hint APIs retain their wire shape and budget. Existing
document permits still require explicit confirmation and live source checks.
Hold the whole compiled candidate until any approved verification is complete,
then recheck the renderer and apply atomically. External transport and live
account checks remain the embedder's responsibility.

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
