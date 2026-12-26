package dev.harw.mobile

import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.async
import kotlinx.coroutines.cancel
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test

/** Exercises the suspend/accept/discard path used by rememberFacts and Cloud ownerReview.
 * Only the opaque native reply and its closeable review are replaced here. */
class PersonalUiaMemoryReplyGuardTest {
    private class Reply {
        var closes = 0
        fun close() { closes++ }
    }

    private class DelayedReply {
        val started = CompletableDeferred<Unit>()
        val returned = CompletableDeferred<Reply>()
        var sends = 0

        suspend fun send(): Reply {
            sends++
            started.complete(Unit)
            return returned.await()
        }
    }

    @Test
    fun delayedWaitingSuggestionsReplyIsClosedAfterThreadAwayAndBack() = runBlocking {
        val guard = PersonalUiaMemoryReplyGuard().apply { thread = "one" }
        val native = DelayedReply()
        val pending = async { guard.request({ true }, native::send, Reply::close) }
        native.started.await()
        guard.thread = "two"
        guard.thread = "one"
        val reply = Reply()
        native.returned.complete(reply)
        assertNull(pending.await())
        assertEquals(1, reply.closes)
        assertEquals(1, native.sends)
    }

    @Test
    fun delayedCloudReplyCannotReplaceANewerReplyAfterReturningToTheSameThread() = runBlocking {
        val guard = PersonalUiaMemoryReplyGuard().apply { thread = "one" }
        val oldNative = DelayedReply()
        val oldRequest = async { guard.request({ true }, oldNative::send, Reply::close) }
        oldNative.started.await()
        guard.thread = null
        guard.thread = "one"
        val newNative = DelayedReply()
        val newRequest = async { guard.request({ true }, newNative::send, Reply::close) }
        newNative.started.await()
        val currentReply = Reply()
        newNative.returned.complete(currentReply)
        assertSame(currentReply, newRequest.await())
        val oldReply = Reply()
        oldNative.returned.complete(oldReply)
        assertNull(oldRequest.await())
        assertEquals(1, oldReply.closes)
        assertEquals(0, currentReply.closes)
        assertEquals(1, oldNative.sends)
        assertEquals(1, newNative.sends)
        currentReply.close()
    }

    @Test
    fun retiringTheAccountVisitRejectsADelayedReplyEvenAfterTheAccountReturns() = runBlocking {
        val account = Any()
        var selectedAccount: Any = account
        val guard = PersonalUiaMemoryReplyGuard().apply { thread = "one" }
        val native = DelayedReply()
        val pending = async {
            guard.request({ selectedAccount === account }, native::send, Reply::close)
        }
        native.started.await()
        selectedAccount = Any()
        // PersonalUiaAccess.retire invalidates the guard when the account visit ends.
        guard.retire()
        selectedAccount = account
        val reply = Reply()
        native.returned.complete(reply)
        assertNull(pending.await())
        assertEquals(1, reply.closes)
        var replayed = false
        assertNull(guard.request({ true }, { replayed = true; Reply() }, Reply::close))
        assertFalse(replayed)
        assertEquals(1, native.sends)
    }

    @Test
    fun aReplyForAnAccountThatIsNoLongerSelectedIsClosed() = runBlocking {
        var selected = true
        val guard = PersonalUiaMemoryReplyGuard()
        val native = DelayedReply()
        val pending = async { guard.request({ selected }, native::send, Reply::close) }
        native.started.await()
        selected = false
        val reply = Reply()
        native.returned.complete(reply)
        assertNull(pending.await())
        assertEquals(1, reply.closes)
    }

    @Test
    fun unchangedContextTransfersTheReplyAndSameThreadAssignmentIsHarmless() = runBlocking {
        val guard = PersonalUiaMemoryReplyGuard().apply { thread = "one" }
        val native = DelayedReply()
        val pending = async { guard.request({ true }, native::send, Reply::close) }
        native.started.await()
        guard.thread = "one"
        val reply = Reply()
        native.returned.complete(reply)
        assertSame(reply, pending.await())
        assertEquals(0, reply.closes)
        reply.close()
    }

    @Test
    fun deniedContextDoesNotSendOrArrangeALaterReplay() = runBlocking {
        var selected = false
        var sends = 0
        val guard = PersonalUiaMemoryReplyGuard()
        assertNull(guard.request({ selected }, { sends++; Reply() }, Reply::close))
        selected = true
        assertEquals(0, sends)
    }

    @Test
    fun cancellationAfterNativeReturnClosesTheUnclaimedReply() = runBlocking {
        val guard = PersonalUiaMemoryReplyGuard()
        val reply = Reply()
        val pending = async {
            guard.request({ true }, {
                currentCoroutineContext().cancel()
                reply
            }, Reply::close)
        }
        pending.join()
        assertTrue(pending.isCancelled)
        assertEquals(1, reply.closes)
    }
}
