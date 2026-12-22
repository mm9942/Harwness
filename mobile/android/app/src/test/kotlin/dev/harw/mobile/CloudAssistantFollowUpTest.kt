package dev.harw.mobile

import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileException

class CloudAssistantFollowUpTest {
    private class Disk(var queue: FollowUpQueue? = null) : AssistantFollowUpStorage {
        var works = true
        var clears = 0

        override suspend fun load(): FollowUpQueue? = queue

        override suspend fun save(queue: FollowUpQueue): Boolean {
            if (works) this.queue = queue
            return works
        }

        override suspend fun clear() {
            clears++
            queue = null
        }

        fun states() = queue?.items.orEmpty().map { it.state }
    }

    private suspend fun followUps(disk: Disk? = Disk(), vararg texts: String): AssistantFollowUps =
        AssistantFollowUps(disk) { it.length <= 100 }.also { followUps ->
            followUps.load()
            texts.forEach { assertTrue(followUps.add(it)) }
        }

    private fun AssistantFollowUps.states() = items.map { it.state }

    @Test fun theNextMessageWaitsForTheConfirmation() = runBlocking {
        val followUps = followUps(Disk(), "eins", "zwei")
        val first = followUps.next()!!
        assertEquals("eins", first.text)
        assertFalse("only the first one may start", followUps.begin(followUps.items[1].id))
        assertTrue(followUps.begin(first.id))
        assertNull(followUps.next())
        followUps.confirmed(first.id)
        assertEquals("zwei", followUps.next()?.text)
    }

    @Test fun beginSavesBeforeAnythingIsSent() = runBlocking {
        val disk = Disk()
        val followUps = followUps(disk, "eins", "zwei")
        val id = followUps.items[0].id
        disk.works = false
        assertFalse(followUps.begin(id))
        assertEquals(FollowUpState.Paused, followUps.items[0].state)
        assertEquals(R.string.assistant_follow_up_not_saved, followUps.reasons[id])
        assertNull("no retry by itself", followUps.next())
        disk.works = true
        followUps.resume()
        assertTrue(followUps.reasons.isEmpty())
        assertTrue(followUps.begin(id))
        assertEquals(listOf(FollowUpState.Sending, FollowUpState.Waiting), disk.states())
    }

    @Test fun nothingRestoredIsSentByItself() = runBlocking {
        val disk = Disk()
        val before = followUps(disk, "eins", "zwei")
        assertTrue(before.begin(before.items[0].id))
        val after = followUps(disk)
        assertEquals(listOf(FollowUpState.Uncertain, FollowUpState.Paused), after.states())
        assertNull(after.next())
        assertFalse("a restored delivery may have arrived", after.onlyBusy(after.items[0].id))
        assertNull(after.choice(after.items[1].id))
        after.resume()
        assertNull("an unclear message holds back the others", after.next())
    }

    @Test fun anUnclearMessageIsSettledByTheHistory() = runBlocking {
        val disk = Disk()
        val followUps = followUps(disk, "eins", "zwei")
        val (first, second) = followUps.items.map { it.id }
        assertTrue(followUps.begin(first))
        followUps.unclear(first)
        assertNull(followUps.next())
        assertFalse("no read has proved anything yet", followUps.canResend(first))
        followUps.confirmFrom(setOf("other"))
        assertTrue(followUps.canResend(first))
        assertNull("only a tap sends it again", followUps.next())
        followUps.confirmFrom(setOf(first))
        assertEquals(second, followUps.next()?.id)
        assertEquals(listOf(FollowUpState.Waiting), disk.states())
    }

    @Test fun aResendKeepsTheIdAndStaysUnclearOnDisk() = runBlocking {
        val disk = Disk()
        val followUps = followUps(disk, "eins")
        val id = followUps.items[0].id
        assertTrue(followUps.begin(id))
        followUps.unclear(id)
        followUps.confirmFrom(emptySet())
        followUps.resend(id)
        assertEquals(id, followUps.next()?.id)
        assertEquals(listOf(FollowUpState.Uncertain), disk.states())
        assertFalse(followUps.onlyBusy(id))
        assertTrue(followUps.begin(id))
        assertEquals(listOf(FollowUpState.Sending), disk.states())
    }

    @Test fun aResendThatWasNotSentStaysUnclearAndKeepsItsText() = runBlocking {
        val disk = Disk()
        val followUps = followUps(disk, "eins")
        val id = followUps.items[0].id
        assertTrue(followUps.canEdit(id))
        assertTrue(followUps.begin(id))
        followUps.unclear(id)
        followUps.confirmFrom(emptySet())
        followUps.resend(id)
        assertFalse(followUps.canEdit(id))
        assertFalse("the host may know this ID with the old text", followUps.edit(id, "neu"))
        assertTrue(followUps.add("zwei"))
        assertEquals(listOf(FollowUpState.Uncertain, FollowUpState.Waiting), disk.states())
        followUps.refused(id, R.string.assistant_follow_up_choice_invalid)
        assertEquals("eins" to FollowUpState.Uncertain, followUps.items[0].let { it.text to it.state })
        assertEquals(R.string.assistant_follow_up_choice_invalid, followUps.reasons[id])
        followUps.resend(id)
        disk.works = false
        assertFalse(followUps.begin(id))
        assertEquals(FollowUpState.Uncertain, followUps.items[0].state)
        assertTrue("nothing was sent, so the last read still counts", followUps.canResend(id))
    }

    @Test fun everyMessageKeepsItsModelAndExchanges() = runBlocking {
        val followUps = followUps()
        val ids = mutableListOf("a", "b")
        assertTrue(followUps.add("eins", AssistantSendChoice("one", ids)))
        ids.clear()
        assertTrue(followUps.add("zwei", AssistantSendChoice("two", emptyList())))
        val (first, second) = followUps.items.map { followUps.choice(it.id)!! }
        assertEquals("one" to listOf("a", "b"), first.model to first.recallIds)
        assertEquals("two" to emptyList<String>(), second.model to second.recallIds)
    }

    @Test fun aChoiceMustStillBeAvailable() {
        val bytes = mapOf("a" to 10, "b" to 8 * 1024, "c" to 1, "d" to 1, "e" to 1)
        fun valid(model: String?, vararg ids: String) =
            cloudChoiceValid(AssistantSendChoice(model, ids.toList()), listOf("one"), bytes)
        assertTrue(valid(null))
        assertTrue(valid("one", "a"))
        assertFalse(valid("gone"))
        assertFalse(cloudChoiceValid(AssistantSendChoice("one", emptyList()), null, bytes))
        assertFalse(valid(null, "missing"))
        assertFalse("too long together", valid(null, "a", "b"))
        assertFalse("too many", valid(null, "a", "c", "d", "e", "a"))
    }

    @Test fun aStoppedMessageKeepsItsTextAndPausesTheRest() = runBlocking {
        val disk = Disk()
        val followUps = followUps(disk, "eins", "zwei")
        val id = followUps.items[0].id
        assertTrue(followUps.begin(id))
        followUps.stopped(id)
        assertEquals("eins", followUps.stoppedText)
        assertEquals(listOf("zwei"), followUps.items.map { it.text })
        assertNull(followUps.next())
        assertEquals(listOf(FollowUpState.Paused), disk.states())
        followUps.closeStopped()
        assertNull(followUps.stoppedText)
    }

    @Test fun anotherTextUnderTheSameIdGetsANewId() = runBlocking {
        val followUps = followUps(Disk(), "eins")
        val id = followUps.items[0].id
        assertTrue(followUps.begin(id))
        followUps.unclear(id)
        followUps.replace(id, R.string.assistant_follow_up_refused)
        val item = followUps.items.single()
        assertNotEquals(id, item.id)
        assertEquals("eins" to FollowUpState.Paused, item.text to item.state)
    }

    @Test fun aHiddenListShowsNothingButStillSavesTheResult() = runBlocking {
        val disk = Disk()
        val followUps = followUps(disk, "eins", "zwei")
        val id = followUps.items[0].id
        assertTrue(followUps.begin(id))
        followUps.hide()
        assertTrue(followUps.items.isEmpty())
        assertNull(followUps.next())
        assertFalse(followUps.add("drei"))
        followUps.confirmed(id)
        assertEquals(listOf("zwei"), disk.queue?.items?.map { it.text })
    }

    @Test fun clearingRemovesTheFile() = runBlocking {
        val disk = Disk()
        val followUps = followUps(disk, "eins")
        followUps.clear()
        assertTrue(followUps.items.isEmpty())
        assertNull(disk.queue)
        assertEquals(1, disk.clears)
    }

    @Test fun anUnclearMessageIsReadOnceAndOnceMoreAtTheForeground() = runBlocking {
        val followUps = followUps(Disk(), "eins")
        val id = followUps.items[0].id
        assertFalse("nothing is unclear", followUps.takeCheck(foreground = false))
        assertTrue(followUps.begin(id))
        followUps.unclear(id)
        assertTrue(followUps.takeCheck(foreground = false))
        assertFalse(followUps.takeCheck(foreground = false))
        assertTrue(followUps.takeCheck(foreground = true))
        assertFalse(followUps.takeCheck(foreground = true))
    }

    @Test fun theEndOfASendIsNeverGuessed() {
        fun end(error: Exception, stopped: Boolean = false, onlyBusy: Boolean = true, tries: Int = 1) =
            cloudSendEnd(error, stopped, onlyBusy, tries)
        val busy = MobileException.Busy("x")
        val denied = MobileException.Denied("x")
        assertEquals(CloudSendEnd.Stopped, end(denied, stopped = true))
        assertEquals(CloudSendEnd.Stopped, end(MobileException.Disconnected(), stopped = true))
        assertEquals(CloudSendEnd.Denied, end(denied))
        assertEquals(CloudSendEnd.Retry, end(busy, tries = 1))
        assertEquals(CloudSendEnd.Retry, end(busy, tries = 2))
        assertEquals(CloudSendEnd.Refused, end(busy, tries = 3))
        assertEquals("the host may know this ID", CloudSendEnd.Unclear, end(busy, onlyBusy = false))
        assertEquals(CloudSendEnd.LinkLost, end(MobileException.Disconnected()))
        assertEquals(CloudSendEnd.LinkLost, end(MobileException.Revoked()))
        assertEquals(CloudSendEnd.Unclear, end(MobileException.Transport("x")))
        assertEquals(CloudSendEnd.Unclear, end(MobileException.Ambiguous("x")))
        assertEquals(CloudSendEnd.Unclear, end(IllegalStateException()))
    }

    @Test fun aBusyMessageCountsItsTries() = runBlocking {
        val followUps = followUps(Disk(), "eins")
        val id = followUps.items[0].id
        for (tries in 1..2) {
            assertTrue(followUps.begin(id))
            followUps.retryLater(id)
            assertEquals(tries, followUps.busyTries(id))
            assertEquals(id, followUps.next()?.id)
        }
        assertTrue(followUps.onlyBusy(id))
        assertTrue(assistantBusyDelay(1) < assistantBusyDelay(2))
    }
}
