package dev.harw.mobile

import android.content.Context
import android.os.Looper
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.withContext
import java.util.concurrent.atomic.AtomicReference
import uniffi.harw_mobile_ffi.AppFunction
import uniffi.harw_mobile_ffi.AppModelChoice
import uniffi.harw_mobile_ffi.LocalPageFrame
import uniffi.harw_mobile_ffi.ContentSource
import uniffi.harw_mobile_ffi.RendererProjection
import uniffi.harw_mobile_ffi.LocalTranslationCandidate
import uniffi.harw_mobile_ffi.LocalTranslationPermit
import uniffi.harw_mobile_ffi.LocalTranslationReview
import uniffi.harw_mobile_ffi.ProviderStore

/** Shared control surface for prepared operations. The app cancels on
 * invalidation and closes when ownership ends. Cancellation never retries
 * or reverses a request already sent. */
interface HarwOperation : AutoCloseable {
    fun cancel()
}

/** Pin the UniFFI handle for each call. Cancellation may run concurrently
 * with a blocking call, but disposal waits for the last user of the handle.
 * No monitor is held across native code, including cancellation. */
internal class HarwOperationLifetime(
    private val cancelNative: () -> Unit,
    private val dispose: () -> Unit,
) : HarwOperation {
    private var cancelled = false
    private var closed = false
    private var users = 0

    private fun release() {
        val last = synchronized(this) {
            users--
            closed && users == 0
        }
        if (last) dispose()
    }

    fun <T> whileActive(inactive: () -> T, block: () -> T): T {
        val accepted = synchronized(this) {
            if (!cancelled) users++
            !cancelled
        }
        if (!accepted) return inactive()
        try {
            return block()
        } finally {
            release()
        }
    }

    /** Only for a synchronous, non-suspending renderer transaction. Never
     * perform a native call or wait on another thread inside this section.
     * Cancel and close use the same monitor, so a cancellation that wins
     * the race against commit prevents any subsequent write. */
    fun commitIfActive(commit: () -> Boolean): Boolean = synchronized(this) {
        !cancelled && !closed && commit()
    }

    suspend fun <T> onIo(block: () -> T): T = withContext(Dispatchers.IO) {
        val result = whileActive({ throw kotlinx.coroutines.CancellationException("Harw operation cancelled") }, block)
        if (synchronized(this@HarwOperationLifetime) { cancelled }) {
            throw kotlinx.coroutines.CancellationException("Harw operation cancelled")
        }
        result
    }

    override fun cancel() {
        synchronized(this) {
            if (cancelled) return
            cancelled = true
            users++
        }
        try {
            cancelNative()
        } finally {
            release()
        }
    }

    override fun close() {
        try {
            cancel()
        } finally {
            val last = synchronized(this) {
                if (closed) false else {
                    closed = true
                    users == 0
                }
            }
            if (last) dispose()
        }
    }
}

/** withContext can discard a prepared operation on prompt cancellation.
 * Retain ownership until the result has reached the caller's dispatcher. */
private suspend fun <P : AutoCloseable, O : HarwOperation> prepareOperation(
    context: Context,
    create: (ProviderStore) -> P,
    wrap: (P) -> O,
): O {
    val retained = AtomicReference<O?>()
    try {
        val result = withContext(Dispatchers.IO) {
            val app = context.applicationContext
            ProviderStore(app.filesDir.absolutePath, AndroidPlatformKeystore(app)).use { store ->
                val permit = create(store)
                try {
                    wrap(permit).also { retained.set(it) }
                } catch (error: Throwable) {
                    permit.close()
                    throw error
                }
            }
        }
        retained.set(null)
        return result
    } finally {
        retained.getAndSet(null)?.close()
    }
}

/**
 * Common Android consumer for the one-shot native local API adapter. The
 * app owning the document must show the exact source and review, handle
 * user consent and cancel on navigation/backgrounding. This helper owns no
 * browser/document access or remote/UIA authority and does not retry.
 */
class HarwLocalTranslation private constructor(
    private val permit: LocalTranslationPermit,
    private val lifetime: HarwOperationLifetime = HarwOperationLifetime({ permit.cancel() }, { permit.close() }),
) : HarwOperation by lifetime {
    val review: LocalTranslationReview = permit.review()

    /** Called only by the explicit confirmation handler for this review. */
    suspend fun executeConfirmed(): LocalTranslationCandidate =
        lifetime.onIo { permit.executeConfirmed() }

    companion object {
        data class Choice(val provider: String, val model: String)

        /** Local assignment only; preparation will verify current credentials and route. */
        suspend fun selected(context: Context): Choice? = withContext(Dispatchers.IO) {
            val app = context.applicationContext
            ProviderStore(app.filesDir.absolutePath, AndroidPlatformKeystore(app)).use { store ->
                val assignment = store.appModelAssignment(AppFunction.TRANSLATION)
                val choice = assignment.selection as? AppModelChoice.Exact
                if (choice == null || assignment.unavailable ||
                    assignment.provider != choice.provider || assignment.model != choice.model)
                    null
                else Choice(choice.provider, choice.model)
            }
        }

        /** Captures only caller-reviewed literals, not a document path, URL or DOM. No network. */
        suspend fun prepare(context: Context, sourceLocale: String, targetLocale: String,
                            values: List<String>): HarwLocalTranslation =
            prepareOperation(context, { store -> store.prepareLocalTranslation(sourceLocale, targetLocale, values) }, { HarwLocalTranslation(it) })
    }
}

/**
 * One owner instance per renderer lifetime, pinned at preparation. A stale
 * owner must return null even when another tab shows identical text. Both
 * probes run on main. The app owns consent, route/account and lifecycle.
 */
interface HarwRendererOwner {
    fun captureForReview(): LocalPageFrame?
    fun captureApproved(): LocalPageFrame?
    /** Synchronously recheck approval, owner generation, document, ordered
     * slots and all original digests in the renderer's atomic write. Reject
     * the entire projection if atomic comparison is unavailable. */
    fun compareAndCommitIfApproved(
        expected: LocalPageFrame, generatedRevision: ULong, projection: RendererProjection,
    ): Boolean
}

private fun rendererThread() {
    check(Looper.myLooper() === Looper.getMainLooper()) { "Renderer requires the main thread" }
}

typealias HarwPageRenderer = HarwRendererOwner

data class HarwRenderReceipt(val generatedRevision: ULong, val usage: HarwRenderUsage?)
data class HarwRenderUsage(val inputTokens: ULong, val outputTokens: ULong)

private fun LocalPageFrame.frozen(): LocalPageFrame = copy(literals = literals.map { it.copy() })

private suspend fun HarwRendererOwner.reviewFrame(): LocalPageFrame? =
    withContext(Dispatchers.Main.immediate) {
        rendererThread()
        captureForReview()?.frozen()
    }

private fun HarwRendererOwner.probe(): LocalPageFrame {
    rendererThread()
    return checkNotNull(captureApproved()) { "Renderer unavailable" }.frozen()
}

private suspend fun HarwOperationLifetime.renderConfirmed(
    renderer: HarwPageRenderer,
    compile: (LocalPageFrame) -> ULong,
    release: (LocalPageFrame, ULong) -> RendererProjection,
): HarwRenderReceipt = withContext(Dispatchers.Main.immediate) {
    try {
        val reviewed = renderer.probe()
        val revision = onIo { compile(reviewed) }
        val fresh = renderer.probe()
        check(revision != 0uL && fresh == reviewed)
        val projection = onIo { release(fresh, revision) }
        check(projection.source == ContentSource.PAGE &&
            projection.surface == fresh.surface && projection.navigation == fresh.navigation &&
            projection.epoch == fresh.epoch && projection.revision == fresh.revision)
        val patches = projection.literals
        check(patches.size == fresh.literals.size && patches.indices.all { i ->
            val literal = fresh.literals[i]
            val patch = patches[i]
            patch.id == literal.id && patch.group == literal.group && patch.role == literal.role &&
                patch.sourceDigest.size == 32
        })
        val usage = projection.usage?.let { HarwRenderUsage(it.inputTokens, it.outputTokens) }
        // A probe may itself revoke the operation. Consult lifetime state
        // after the probe, serialized with cancellation through the commit.
        check(renderer.probe() == fresh)
        check(commitIfActive {
            coroutineContext.ensureActive()
            renderer.compareAndCommitIfApproved(fresh, revision, projection)
        }) { "Renderer rejected the candidate" }
        HarwRenderReceipt(revision, usage)
    } catch (failure: Throwable) {
        this@renderConfirmed.cancel()
        throw failure
    }
}

class HarwLocalPageTranslation private constructor(
    private val renderer: HarwRendererOwner,
    private val permit: uniffi.harw_mobile_ffi.LocalPagePermit,
    private val lifetime: HarwOperationLifetime = HarwOperationLifetime({ permit.cancel() }, { permit.close() }),
) : HarwOperation by lifetime {
    val review: LocalTranslationReview = permit.review()
    suspend fun executeAndCommit(): HarwRenderReceipt =
        lifetime.renderConfirmed(renderer, { permit.executeBound(it) }) { fresh, revision ->
            permit.takeBoundIfCurrent(fresh, revision).also { check(it.usage != null) }
        }
    companion object {
        suspend fun prepareBound(
            context: Context, source: String, target: String, owner: HarwRendererOwner,
        ): HarwLocalPageTranslation? {
            val frame = owner.reviewFrame() ?: return null
            return prepareOperation(context, { store ->
                store.prepareLocalPageTranslation(source, target, frame)
            }, { HarwLocalPageTranslation(owner, it) })
        }
    }
}

/** Shared role-specific local chat. A read-only review precedes the explicit
 * send action, and only the exact frozen draft is transmitted. */
class HarwLocalChat private constructor(
    private val permit: uniffi.harw_mobile_ffi.LocalChatPermit,
    private val lifetime: HarwOperationLifetime = HarwOperationLifetime({ permit.cancel() }, { permit.close() }),
) : HarwOperation by lifetime {
    val review:uniffi.harw_mobile_ffi.LocalChatReview=permit.review()
    suspend fun executeConfirmed(freshPrompt:String):uniffi.harw_mobile_ffi.LocalChatCandidate=
        lifetime.onIo { permit.executeConfirmed(freshPrompt) }
    companion object {
        data class Choice(val provider:String,val model:String)
        suspend fun selected(context:Context):Choice?=withContext(Dispatchers.IO){
            val app=context.applicationContext
            ProviderStore(app.filesDir.absolutePath,AndroidPlatformKeystore(app)).use {store->
                val assignment=store.appModelAssignment(AppFunction.CHAT)
                val exact=assignment.selection as? AppModelChoice.Exact
                if(exact==null||assignment.unavailable||assignment.provider!=exact.provider||assignment.model!=exact.model)null
                else Choice(exact.provider,exact.model)
            }
        }
        suspend fun prepare(context:Context,prompt:String):HarwLocalChat =
            prepareOperation(context, { store -> store.prepareLocalChat(prompt) }, { HarwLocalChat(it) })
    }
}

/** A whole frozen renderer document and its model-aware planned request count. */
class HarwLocalDocumentTranslation private constructor(
    private val renderer: HarwRendererOwner,
    private val permit: uniffi.harw_mobile_ffi.LocalDocumentPermit,
    private val lifetime: HarwOperationLifetime = HarwOperationLifetime({ permit.cancel() }, { permit.close() }),
) : HarwOperation by lifetime {
    val review:uniffi.harw_mobile_ffi.LocalDocumentReview=permit.review()
    fun progress():uniffi.harw_mobile_ffi.DocumentProgress?=lifetime.whileActive({ null }) { permit.progress() }
    suspend fun executeAndCommit(): HarwRenderReceipt =
        lifetime.renderConfirmed(renderer, { permit.executeBound(it) }) { fresh, revision ->
            permit.takeBoundIfCurrent(fresh, revision).also { check(it.usage != null) }
        }
    companion object {
        suspend fun prepareBound(
            context: Context, source: String, target: String, owner: HarwRendererOwner,
        ): HarwLocalDocumentTranslation? {
            val frame = owner.reviewFrame() ?: return null
            return prepareOperation(context, { store ->
                store.prepareLocalDocumentTranslation(source, target, frame)
            }, { HarwLocalDocumentTranslation(owner, it) })
        }
    }
}

/** Typed compiler consumer for a verified app-owned external account. This
 * bridge has no network method and never reads the external credential. The
 * app owning the account and WebView independently validates both before every
 * batch and before applying the entire compiled candidate. */
class HarwExternalDocumentTranslation private constructor(
    private val renderer: HarwRendererOwner,
    private val permit: uniffi.harw_mobile_ffi.ExternalDocumentPermit,
    private val lifetime: HarwOperationLifetime = HarwOperationLifetime({ permit.cancel() }, { permit.close() }),
) : HarwOperation by lifetime {
    val review:uniffi.harw_mobile_ffi.ExternalDocumentReview=permit.review()
    fun progress():uniffi.harw_mobile_ffi.DocumentProgress?=lifetime.whileActive({ null }) { permit.progress() }
    fun isCurrent(frame:uniffi.harw_mobile_ffi.LocalPageFrame)=lifetime.whileActive({ false }) { permit.isCurrent(frame) }
    private suspend fun approvedFrame(frame: LocalPageFrame): LocalPageFrame {
        try {
            val current = withContext(Dispatchers.Main.immediate) { renderer.probe() }
            check(current == frame) { "Renderer approval changed" }
            return current
        } catch (failure: Throwable) {
            lifetime.cancel()
            throw failure
        }
    }
    suspend fun takeConfirmedBatch(frame: LocalPageFrame, index: UInt): uniffi.harw_mobile_ffi.ExternalDocumentBatch {
        val current = approvedFrame(frame)
        return lifetime.onIo { permit.takeConfirmedBatch(current, index) }
    }
    suspend fun acceptBatch(frame: LocalPageFrame, index: UInt, json: String, tokens: ULong) {
        val current = approvedFrame(frame)
        lifetime.onIo { permit.acceptBatch(current, index, json, tokens) }
    }
    suspend fun finishAndCommit(): HarwRenderReceipt =
        lifetime.renderConfirmed(renderer, { permit.finishBound(it) }) { fresh, revision ->
            permit.takeBoundIfCurrent(fresh, revision).also { check(it.usage == null) }
        }
    companion object {
        data class Choice(val provider:String,val accountRef:String,val model:String)
        suspend fun selected(context:Context,role:AppProviderRole):Choice?=withContext(Dispatchers.IO){
            val app=context.applicationContext
            ProviderStore(app.filesDir.absolutePath,AndroidPlatformKeystore(app)).use{store->
                val assignment=store.appModelAssignment(AppFunction.valueOf(role.name))
                (assignment.selection as? AppModelChoice.External)?.let{Choice(it.provider,it.account,it.model)}
            }
        }
        suspend fun prepareBound(
            context: Context, choice: Choice, source: String, target: String, owner: HarwRendererOwner,
        ): HarwExternalDocumentTranslation? {
            val frame = owner.reviewFrame() ?: return null
            return prepareOperation(context, { store ->
                store.prepareExternalDocumentTranslation(choice.provider, choice.accountRef, choice.model, source, target, frame)
            }, { HarwExternalDocumentTranslation(owner, it) })
        }
    }
}

/** One exact external Chat role and user-reviewed draft. Account transport
 * remains with the owning app. No page, implicit conversation history or tool
 * capability enters this native permit. */
class HarwExternalChat private constructor(
    private val permit: uniffi.harw_mobile_ffi.ExternalChatPermit,
    private val lifetime: HarwOperationLifetime = HarwOperationLifetime({ permit.cancel() }, { permit.close() }),
) : HarwOperation by lifetime {
    val review:uniffi.harw_mobile_ffi.ExternalChatReview=permit.review()
    fun isCurrent(prompt:String)=lifetime.whileActive({ false }) { permit.isCurrent(prompt) }
    suspend fun takeConfirmed(prompt:String)=lifetime.onIo { permit.takeConfirmed(prompt) }
    suspend fun finishConfirmed(prompt:String,text:String,tokens:ULong)=
        lifetime.onIo { permit.finishConfirmed(prompt,text,tokens) }
    companion object{
        suspend fun prepare(context:Context,choice:HarwExternalDocumentTranslation.Companion.Choice,prompt:String):HarwExternalChat =
            prepareOperation(context, { store -> store.prepareExternalChat(choice.provider,choice.accountRef,choice.model,prompt) }, { HarwExternalChat(it) })
    }
}
