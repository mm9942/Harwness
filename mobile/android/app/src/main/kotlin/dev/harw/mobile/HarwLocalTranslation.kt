package dev.harw.mobile

import android.content.Context
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference
import uniffi.harw_mobile_ffi.AppFunction
import uniffi.harw_mobile_ffi.AppModelChoice
import uniffi.harw_mobile_ffi.LocalTranslationCandidate
import uniffi.harw_mobile_ffi.LocalTranslationPermit
import uniffi.harw_mobile_ffi.LocalTranslationReview
import uniffi.harw_mobile_ffi.ProviderStore

/**
 * Common Android consumer for the one-shot native local API adapter. The
 * app owning the document must show the exact source and review, handle
 * user consent and cancel on navigation/backgrounding. This helper owns no
 * browser/document access or remote/UIA authority and does not retry.
 */
class HarwLocalTranslation private constructor(private val permit: LocalTranslationPermit) : AutoCloseable {
    val review: LocalTranslationReview = permit.review()
    private val closed = AtomicBoolean(false)

    /** Called only by the explicit confirmation handler for this review. */
    suspend fun executeConfirmed(): LocalTranslationCandidate =
        withContext(Dispatchers.IO) { permit.executeConfirmed() }

    /** Can be called while executeConfirmed is still running on IO. */
    fun cancel() { if (!closed.get()) permit.cancel() }

    override fun close() {
        if (closed.compareAndSet(false, true)) {
            try { permit.cancel() } finally { permit.close() }
        }
    }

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
                            values: List<String>): HarwLocalTranslation {
            val retained = AtomicReference<HarwLocalTranslation?>()
            try {
                val result = withContext(Dispatchers.IO) {
                    val app = context.applicationContext
                    ProviderStore(app.filesDir.absolutePath, AndroidPlatformKeystore(app)).use { store ->
                        val permit = store.prepareLocalTranslation(sourceLocale, targetLocale, values)
                        try { HarwLocalTranslation(permit).also { retained.set(it) } }
                        catch (error: Throwable) { permit.close(); throw error }
                    }
                }
                retained.set(null)
                return result
            } finally {
                // withContext may discard a newly created result on prompt cancellation.
                retained.getAndSet(null)?.close()
            }
        }
    }
}
