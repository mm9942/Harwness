package dev.harw.mobile

import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.async
import kotlinx.coroutines.cancel
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileImageInput

class SessionImageTargetRaceTest {
    private val old = ChatImageTarget("old", MobileImageInput.SUPPORTED)
    private val new = ChatImageTarget("new", MobileImageInput.UNSUPPORTED)

    @Test
    fun delayedOldLookupCannotReplaceTheNewDestination() = runBlocking {
        var revision = 1L
        var displayed: ChatImageTarget? = null
        val releaseOld = CompletableDeferred<ChatImageTarget>()
        val first = async(start = CoroutineStart.UNDISPATCHED) {
            withCurrentChatModelLookup(1, { revision }, { true }, { releaseOld.await() }) {
                displayed = it
            }
        }
        revision = 2L
        withCurrentChatModelLookup(2, { revision }, { true }, { new }) { displayed = it }
        assertEquals(new, displayed)
        releaseOld.complete(old)
        assertNull(first.await())
        assertEquals(new, displayed)
    }

    @Test
    fun delayedModelLabelCannotReplaceTheLatestLabel() = runBlocking {
        var revision = 5L
        var label = "Loading"
        val releaseOld = CompletableDeferred<String>()
        val first = async(start = CoroutineStart.UNDISPATCHED) {
            withCurrentChatModelLookup(5, { revision }, { true }, { releaseOld.await() }) { label = it }
        }
        revision = 6L
        withCurrentChatModelLookup(6, { revision }, { true }, { "New model" }) { label = it }
        releaseOld.complete("Old model")
        assertNull(first.await())
        assertEquals("New model", label)
    }

    @Test
    fun sendWaitsForItsOwnLookupAndNeverUsesAnObsoleteResult() = runBlocking {
        var revision = 10L
        var sent = 0
        var warned: ChatImageTarget? = null
        val release = CompletableDeferred<ChatImageTarget>()
        val send = async(start = CoroutineStart.UNDISPATCHED) {
            withCurrentChatModelLookup(10, { revision }, { true }, { release.await() }) { target ->
                if (target.refusesImages) warned = target else sent++
                true
            }
        }
        assertEquals(0, sent)
        assertNull(warned)
        revision = 11L
        release.complete(old)
        assertNull(send.await())
        assertEquals(0, sent)
        assertNull(warned)

        withCurrentChatModelLookup(11, { revision }, { true }, { new }) { target ->
            if (target.refusesImages) warned = target else sent++
        }
        assertEquals(0, sent)
        assertEquals(new, warned)

        revision = 12L
        withCurrentChatModelLookup(12, { revision }, { true }, { old }) { target ->
            if (target.refusesImages) warned = target else sent++
        }
        assertEquals(1, sent)
    }

    @Test
    fun cancelledLookupDoesNotReleaseASendEvenIfItReturnsATarget() = runBlocking {
        var sent = false
        val result = async {
            withCurrentChatModelLookup(1, { 1 }, { true }, {
                currentCoroutineContext().cancel()
                old
            }) { sent = true }
        }
        result.join()
        assertTrue(result.isCancelled)
        assertTrue(!sent)
    }

    @Test
    fun changingChatOrDraftDuringLookupCannotDispatch() = runBlocking {
        var current = true
        val release = CompletableDeferred<ChatImageTarget>()
        var sent = false
        val send = async(start = CoroutineStart.UNDISPATCHED) {
            withCurrentChatModelLookup(1, { 1 }, { current }, { release.await() }) { sent = true }
        }
        current = false
        release.complete(old)
        assertNull(send.await())
        assertTrue(!sent)
    }
}
