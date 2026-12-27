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

/** Live renderer projection consumer: Harwness owns the typed IR compiler.
 * The owning WebView adapter checks the exact document before send and apply. */
class HarwLocalPageTranslation private constructor(private val permit: uniffi.harw_mobile_ffi.LocalPagePermit): AutoCloseable {
    val review: LocalTranslationReview = permit.review()
    private val closed=AtomicBoolean(false)
    suspend fun executeConfirmed(fresh:uniffi.harw_mobile_ffi.LocalPageFrame):uniffi.harw_mobile_ffi.LocalPageCandidate =
        withContext(Dispatchers.IO) {permit.executeConfirmed(fresh)}
    fun cancel() {if(!closed.get()) permit.cancel()}
    override fun close() {if(closed.compareAndSet(false,true)) try {permit.cancel()} finally {permit.close()}}
    companion object {
        suspend fun prepare(context:Context,source:String,target:String,frame:uniffi.harw_mobile_ffi.LocalPageFrame):HarwLocalPageTranslation {
            val retained=AtomicReference<HarwLocalPageTranslation?>()
            try {
                val result=withContext(Dispatchers.IO) {
                    val app=context.applicationContext
                    ProviderStore(app.filesDir.absolutePath,AndroidPlatformKeystore(app)).use {store ->
                        val permit=store.prepareLocalPageTranslation(source,target,frame)
                        try {HarwLocalPageTranslation(permit).also {retained.set(it)}}
                        catch(error:Throwable) {permit.close();throw error}
                    }
                }
                retained.set(null)
                return result
            } finally {retained.getAndSet(null)?.close()}
        }
    }
}

/** Shared role-specific local chat. A read-only review precedes the explicit
 * send action, and only the exact frozen draft is transmitted. */
class HarwLocalChat private constructor(private val permit:uniffi.harw_mobile_ffi.LocalChatPermit):AutoCloseable {
    val review:uniffi.harw_mobile_ffi.LocalChatReview=permit.review()
    private val closed=AtomicBoolean(false)
    suspend fun executeConfirmed(freshPrompt:String):uniffi.harw_mobile_ffi.LocalChatCandidate=
        withContext(Dispatchers.IO){permit.executeConfirmed(freshPrompt)}
    fun cancel(){if(!closed.get())permit.cancel()}
    override fun close(){if(closed.compareAndSet(false,true))try{permit.cancel()}finally{permit.close()}}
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
        suspend fun prepare(context:Context,prompt:String):HarwLocalChat {
            val retained=AtomicReference<HarwLocalChat?>()
            try {
                val result=withContext(Dispatchers.IO){
                    val app=context.applicationContext
                    ProviderStore(app.filesDir.absolutePath,AndroidPlatformKeystore(app)).use{store->
                        val permit=store.prepareLocalChat(prompt)
                        try{HarwLocalChat(permit).also{retained.set(it)}}catch(error:Throwable){permit.close();throw error}
                    }
                }
                retained.set(null);return result
            }finally{retained.getAndSet(null)?.close()}
        }
    }
}

/** A whole frozen renderer document and its model-aware planned request count. */
class HarwLocalDocumentTranslation private constructor(private val permit:uniffi.harw_mobile_ffi.LocalDocumentPermit):AutoCloseable {
    val review:uniffi.harw_mobile_ffi.LocalDocumentReview=permit.review()
    private val closed=AtomicBoolean(false)
    fun progress():uniffi.harw_mobile_ffi.DocumentProgress?=if(closed.get())null else permit.progress()
    suspend fun executeConfirmed(fresh:uniffi.harw_mobile_ffi.LocalPageFrame):uniffi.harw_mobile_ffi.LocalPageCandidate=
        withContext(Dispatchers.IO){permit.executeConfirmed(fresh)}
    fun cancel(){if(!closed.get())permit.cancel()}
    override fun close(){if(closed.compareAndSet(false,true))try{permit.cancel()}finally{permit.close()}}
    companion object {
        suspend fun prepare(context:Context,source:String,target:String,frame:uniffi.harw_mobile_ffi.LocalPageFrame):HarwLocalDocumentTranslation {
            val retained=AtomicReference<HarwLocalDocumentTranslation?>()
            try {
                val result=withContext(Dispatchers.IO){
                    val app=context.applicationContext
                    ProviderStore(app.filesDir.absolutePath,AndroidPlatformKeystore(app)).use {store->
                        val permit=store.prepareLocalDocumentTranslation(source,target,frame)
                        try {HarwLocalDocumentTranslation(permit).also{retained.set(it)}}catch(error:Throwable){permit.close();throw error}
                    }
                }
                retained.set(null);return result
            }finally{retained.getAndSet(null)?.close()}
        }
    }
}

/** Typed compiler consumer for a verified app-owned external account. This
 * bridge has no network method and never reads the external credential. The
 * app owning the account and WebView independently validates both before every
 * batch and before applying the entire compiled candidate. */
class HarwExternalDocumentTranslation private constructor(
    private val permit:uniffi.harw_mobile_ffi.ExternalDocumentPermit
):AutoCloseable {
    val review:uniffi.harw_mobile_ffi.ExternalDocumentReview=permit.review()
    private val closed=AtomicBoolean(false)
    fun progress():uniffi.harw_mobile_ffi.DocumentProgress?=if(closed.get())null else permit.progress()
    fun isCurrent(frame:uniffi.harw_mobile_ffi.LocalPageFrame)=!closed.get() && permit.isCurrent(frame)
    suspend fun takeConfirmedBatch(frame:uniffi.harw_mobile_ffi.LocalPageFrame,index:UInt)=
        withContext(Dispatchers.IO){permit.takeConfirmedBatch(frame,index)}
    suspend fun acceptBatch(frame:uniffi.harw_mobile_ffi.LocalPageFrame,index:UInt,json:String,tokens:ULong)=
        withContext(Dispatchers.IO){permit.acceptBatch(frame,index,json,tokens)}
    suspend fun finishConfirmed(frame:uniffi.harw_mobile_ffi.LocalPageFrame)=
        withContext(Dispatchers.IO){permit.finishConfirmed(frame)}
    fun cancel(){if(!closed.get())permit.cancel()}
    override fun close(){if(closed.compareAndSet(false,true))try{permit.cancel()}finally{permit.close()}}
    companion object {
        data class Choice(val provider:String,val accountRef:String,val model:String)
        suspend fun selected(context:Context,role:AppProviderRole):Choice?=withContext(Dispatchers.IO){
            val app=context.applicationContext
            ProviderStore(app.filesDir.absolutePath,AndroidPlatformKeystore(app)).use{store->
                val assignment=store.appModelAssignment(AppFunction.valueOf(role.name))
                (assignment.selection as? AppModelChoice.External)?.let{Choice(it.provider,it.account,it.model)}
            }
        }
        suspend fun prepare(context:Context,choice:Choice,source:String,target:String,frame:uniffi.harw_mobile_ffi.LocalPageFrame):HarwExternalDocumentTranslation{
            val retained=AtomicReference<HarwExternalDocumentTranslation?>()
            try{
                val result=withContext(Dispatchers.IO){
                    val app=context.applicationContext
                    ProviderStore(app.filesDir.absolutePath,AndroidPlatformKeystore(app)).use{store->
                        val permit=store.prepareExternalDocumentTranslation(choice.provider,choice.accountRef,choice.model,source,target,frame)
                        try{HarwExternalDocumentTranslation(permit).also{retained.set(it)}}catch(e:Throwable){permit.close();throw e}
                    }
                }
                retained.set(null);return result
            }finally{retained.getAndSet(null)?.close()}
        }
    }
}

/** One exact external Chat role and user-reviewed draft. Account transport
 * remains with the owning app. No page, implicit conversation history or tool
 * capability enters this native permit. */
class HarwExternalChat private constructor(private val permit:uniffi.harw_mobile_ffi.ExternalChatPermit):AutoCloseable {
    val review:uniffi.harw_mobile_ffi.ExternalChatReview=permit.review()
    private val closed=AtomicBoolean(false)
    fun isCurrent(prompt:String)=!closed.get() && permit.isCurrent(prompt)
    suspend fun takeConfirmed(prompt:String)=withContext(Dispatchers.IO){permit.takeConfirmed(prompt)}
    suspend fun finishConfirmed(prompt:String,text:String,tokens:ULong)=
        withContext(Dispatchers.IO){permit.finishConfirmed(prompt,text,tokens)}
    fun cancel(){if(!closed.get())permit.cancel()}
    override fun close(){if(closed.compareAndSet(false,true))try{permit.cancel()}finally{permit.close()}}
    companion object{
        suspend fun prepare(context:Context,choice:HarwExternalDocumentTranslation.Companion.Choice,prompt:String):HarwExternalChat{
            val retained=AtomicReference<HarwExternalChat?>()
            try{
                val result=withContext(Dispatchers.IO){
                    val app=context.applicationContext
                    ProviderStore(app.filesDir.absolutePath,AndroidPlatformKeystore(app)).use {store->
                        val permit=store.prepareExternalChat(choice.provider,choice.accountRef,choice.model,prompt)
                        try{HarwExternalChat(permit).also{retained.set(it)}}catch(e:Throwable){permit.close();throw e}
                    }
                }
                retained.set(null);return result
            }finally{retained.getAndSet(null)?.close()}
        }
    }
}
