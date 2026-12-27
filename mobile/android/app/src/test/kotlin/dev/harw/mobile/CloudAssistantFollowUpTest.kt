package dev.harw.mobile

import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.async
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
        var gate: CompletableDeferred<Unit>? = null
        var afterReplace = false
        var unconfirmNext = false
        private var knownRevision = false
        private var unconfirmed = false
        val undoAttempts = mutableListOf<Boolean>()
        var refuseClear = false
        var refusePurge = false

        override suspend fun purgeQueue(): Boolean {
            knownRevision = false
            unconfirmed = false
            if (refusePurge) return false
            clear()
            knownRevision = true
            return true
        }

        override suspend fun readQueue(): FollowUpLoad {
            knownRevision = true
            unconfirmed = false
            return super<AssistantFollowUpStorage>.readQueue()
        }

        override suspend fun writeQueue(queue: FollowUpQueue, undoUnconfirmed: Boolean): QueueWrite {
            undoAttempts += undoUnconfirmed
            // Like QueueWindow, a replacement with an unknown durability result
            // invalidates normal writes. Only its explicit undo may use that revision.
            val allowed = if (undoUnconfirmed) unconfirmed else knownRevision
            unconfirmed = false
            if (!allowed || (refuseClear && queue.items.isEmpty())) return QueueWrite.Rejected
            val result = super<AssistantFollowUpStorage>.writeQueue(queue, undoUnconfirmed)
            if (result != QueueWrite.Saved) return result
            if (afterReplace || unconfirmNext) {
                unconfirmNext = false
                knownRevision = false
                unconfirmed = true
                return QueueWrite.Unconfirmed
            }
            knownRevision = true
            return QueueWrite.Saved
        }

        override suspend fun load(): FollowUpQueue? = queue

        override suspend fun save(queue: FollowUpQueue): Boolean {
            gate?.await()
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

    @Test fun failedAdditionLeavesNoSendableCopyAndRejectsLateEdits() = runBlocking {
        val disk = Disk()
        val followUps = followUps(disk)
        disk.works = false
        assertFalse(followUps.add("keep in composer"))
        assertEquals(R.string.assistant_follow_up_queue_changed, followUps.storageWarning)
        assertFalse(followUps.adding)
        assertTrue(followUps.items.isEmpty())
        assertNull(followUps.next())
        disk.works = true
        assertFalse(followUps.canAdd)
        followUps.reload()
        assertTrue(followUps.add("keep in composer"))
        assertNull(followUps.storageWarning)
        val saved = followUps.items.single()
        disk.works = false
        assertFalse(followUps.edit(saved.id, "could not save"))
        assertEquals(saved, followUps.items.single())
        assertEquals(saved, disk.queue?.items?.single())
    }

    @Test fun anUnconfirmedReplacementKeepsExactlyOnePausedCopyUntilReview() = runBlocking {
        val disk = Disk().also { it.afterReplace = true }
        val followUps = followUps(disk)
        val choice = AssistantSendChoice("chosen", emptyList())
        assertTrue(followUps.add("once", choice))
        val original = followUps.items.single()
        assertEquals(FollowUpState.Paused, original.state)
        assertEquals(original.id, disk.queue?.items?.single()?.id)
        assertEquals(R.string.assistant_follow_up_queue_unconfirmed, followUps.storageWarning)
        assertNull(followUps.next())
        assertFalse(followUps.add("once", choice))
        disk.afterReplace = false
        followUps.reload()
        assertEquals(original, followUps.items.single())
        assertEquals(choice, followUps.choice(original.id))
        assertNull(followUps.next())
        followUps.resume()
        assertEquals(original.id, followUps.next()?.id)
    }

    @Test fun rejectedClearRetainsTheOldItemUntilTheOwnerReloads() = runBlocking {
        val disk = Disk()
        val followUps = followUps(disk, "first")
        val item = followUps.items.single()
        disk.refuseClear = true
        disk.queue = FollowUpQueue(listOf(FollowUp("other", "other window")))
        followUps.remove(item.id)
        assertEquals(item, followUps.items.single())
        assertTrue(followUps.canReload)
        assertNull(followUps.next())
        followUps.reload()
        assertEquals("other window", followUps.items.single().text)
        assertNull(followUps.choice(item.id))
        assertNull(followUps.next())
        assertNull(followUps.storageWarning)
    }

    @Test fun useAsNewDoesNotCopyWhenAnotherWindowAlreadyChangedTheList() = runBlocking {
        val disk = Disk()
        val list = followUps(disk, "old")
        val shown = list.items.single()
        disk.refuseClear = true
        disk.queue = FollowUpQueue(listOf(FollowUp("other", "other window")))
        list.moveToDraft(shown) { error("the stale text must not reach the composer") }
        assertEquals(shown, list.items.single())
        assertFalse(list.canMove)
        assertNull(list.next())
        list.reload()
        assertEquals("other window", list.items.single().text)
        list.moveToDraft(shown) { error("a stale tap must do nothing") }
        assertEquals("other window", disk.queue?.items?.single()?.text)
    }

    @Test fun movingTextHoldsDeliveryAndRestoresTheQueueIfTheOwnerHasTyped() = runBlocking {
        val disk = Disk()
        val list = followUps(disk, "one", "two")
        val original = list.items
        val gate = CompletableDeferred<Unit>()
        disk.gate = gate
        var draft = ""
        val moving = async(start = CoroutineStart.UNDISPATCHED) {
            list.moveToDraft(original.first()) { text ->
                if (draft.isNotEmpty()) false else { draft = text; true }
            }
        }
        try {
            assertNull(list.next())
            assertFalse(list.canMove)
            list.moveToDraft(original.first()) { error("a second tap cannot move the same text") }
            draft = "typed while saving"
        } finally {
            gate.complete(Unit)
        }
        moving.await()
        assertEquals("typed while saving", draft)
        assertEquals(original, list.items)
        assertEquals(original, disk.queue?.items)
        assertTrue(list.canMove)
    }

    @Test fun refusedEditorUndoesAnUnconfirmedReplacementUsingItsOwnRevision() = runBlocking {
        val disk = Disk()
        val list = followUps(disk, "one", "two")
        val original = list.items
        disk.undoAttempts.clear()
        disk.unconfirmNext = true
        var attempts = 0

        list.moveToDraft(original.first()) {
            attempts++
            false // The owner typed into the editor while the file was being replaced.
        }

        assertEquals(1, attempts)
        assertEquals(listOf(false, true), disk.undoAttempts)
        assertEquals(original, list.items)
        assertEquals(original, disk.queue?.items)
        assertNull(list.storageWarning)
        assertTrue(list.canMove)
        assertEquals("one", list.next()?.text)
    }

    @Test fun cancelledCallerUndoesAnUnconfirmedReplacementWithoutCallingTheEditor() = runBlocking {
        val disk = Disk()
        val list = followUps(disk, "one", "two")
        val original = list.items
        val gate = CompletableDeferred<Unit>()
        disk.gate = gate
        disk.undoAttempts.clear()
        disk.unconfirmNext = true
        var used = false
        val moving = async(start = CoroutineStart.UNDISPATCHED) {
            list.moveToDraft(original.first()) { used = true; true }
        }
        try {
            assertFalse(list.canMove)
            moving.cancel()
        } finally {
            gate.complete(Unit)
        }
        moving.join()

        assertFalse(used)
        assertTrue(moving.isCancelled)
        assertEquals(listOf(false, true), disk.undoAttempts)
        assertEquals(original, list.items)
        assertEquals(original, disk.queue?.items)
        assertNull(list.storageWarning)
        assertTrue(list.canMove)
        assertEquals("one", list.next()?.text)
    }

    @Test fun anUnconfirmedRemovalKeepsOneCopyAndHoldsTheNextMessage() = runBlocking {
        val disk = Disk()
        val list = followUps(disk, "one", "two")
        disk.afterReplace = true
        val draft = mutableListOf<String>()
        list.moveToDraft(list.items.first()) { draft.add(it) }
        assertEquals(listOf("one"), draft)
        assertEquals("two", list.items.single().text)
        assertEquals(R.string.assistant_follow_up_queue_unconfirmed, list.storageWarning)
        assertNull(list.next())
        disk.afterReplace = false
        list.reload()
        assertEquals("two", list.items.single().text)
        assertNull(list.next())
    }

    @Test fun aFailedRestoreKeepsTheExactTextOutsideTheReloadedListUntilDismissed() = runBlocking {
        val disk = Disk()
        val list = followUps(disk, "original", "later")
        val original = list.items.first()
        list.moveToDraft(original) {
            disk.works = false
            false
        }
        assertTrue(list.recovery === original)
        assertNull(list.next())
        assertEquals("later", disk.queue?.items?.single()?.text)
        assertFalse(list.copyRecovery(original) { false })
        disk.works = true
        // Even a new item with the same ID is not a copy of the old text.
        disk.queue = FollowUpQueue(listOf(original.copy(text = "another window")))
        list.reload()
        assertNull(list.next())
        assertEquals("another window", list.items.single().text)
        assertTrue(list.canAdd)
        assertFalse(list.canMove)
        list.moveToDraft(list.items.single()) { error("must not replace the only recovery copy") }
        val clipboard = mutableListOf<String>()
        assertFalse(list.copyRecovery(original.copy(), clipboard::add))
        list.dismissRecovery(original.copy())
        assertTrue(list.copyRecovery(original, clipboard::add))
        assertEquals(listOf("original"), clipboard)
        assertEquals("another window", disk.queue?.items?.single()?.text)
        list.dismissRecovery(original)
        assertTrue(list.canMove)
        assertNull(list.recovery)
        assertFalse(list.copyRecovery(original, clipboard::add))
    }

    @Test fun aConfirmedReadOfTheOriginalReleasesTheRecoveryCopy() = runBlocking {
        val disk = Disk()
        val list = followUps(disk, "one", "two")
        val original = list.items.first()
        disk.afterReplace = true
        list.moveToDraft(original) { false }
        assertEquals(R.string.assistant_follow_up_queue_unconfirmed, list.storageWarning)
        assertTrue(list.recovery === original)
        list.reload()
        assertEquals(listOf("one", "two"), list.items.map { it.text })
        assertNull(list.recovery)
        assertFalse(list.copyRecovery(original) { error("old recovery action") })
        assertNull(list.next())
    }

    @Test fun hidingOrLosingAccessDropsAnUnsavedCopyEvenWhenPurgeFails() = runBlocking {
        for (revoke in listOf(false, true)) {
            val disk = Disk()
            val list = followUps(disk, "private")
            val message = list.items.single()
            disk.unconfirmNext = true
            disk.works = false
            // Removing the final message is a delete. The following rewrite fails.
            list.moveToDraft(message) { false }
            assertTrue(list.recovery === message)
            if (revoke) {
                disk.refusePurge = true
                list.clear()
                assertTrue(list.clearFailed)
            } else {
                list.hide()
            }
            assertTrue(list.items.isEmpty())
            assertNull(list.recovery)
            assertFalse(list.copyRecovery(message) { error("a stale tap must never copy private text") })
        }
    }

    @Test fun hidingWhileMovingNeverRefillsAPrivateComposer() = runBlocking {
        val disk = Disk()
        val list = followUps(disk, "one", "two")
        val gate = CompletableDeferred<Unit>()
        disk.gate = gate
        val moving = async(start = CoroutineStart.UNDISPATCHED) {
            list.moveToDraft(list.items.first()) { error("the chat is no longer visible") }
        }
        list.hide()
        gate.complete(Unit)
        moving.await()
        assertTrue(list.items.isEmpty())
        assertEquals(listOf("one", "two"), disk.queue?.items?.map { it.text })
    }

    @Test fun anEditorAdmitsOneFrozenSaveAtATimeAndReopensAfterFailure() = runBlocking {
        val edit = AssistantFollowUpEdit("message", "first")
        val gate = CompletableDeferred<Unit>()
        val saved = mutableListOf<String>()
        val pending = async(start = CoroutineStart.UNDISPATCHED) {
            edit.save { _, text ->
                gate.await()
                saved += text
                false
            }
        }
        try {
            assertTrue(edit.saving)
            edit.update("late edit")
            assertEquals("first", edit.text)
            assertFalse(edit.save { _, _ -> error("second save admitted") })
        } finally {
            gate.complete(Unit)
        }
        assertFalse(pending.await())
        assertFalse(edit.saving)
        edit.update("retry")
        assertTrue(edit.save { _, text -> saved.add(text) })
        assertEquals(listOf("first", "retry"), saved)
    }

    @Test fun aSlowSaveCannotReleaseAProvisionalMessage() = runBlocking {
        val gate = CompletableDeferred<Unit>()
        val disk = Disk().also { it.gate = gate }
        val followUps = followUps(disk)
        val saving = async(start = CoroutineStart.UNDISPATCHED) { followUps.add("one") }
        try {
            assertTrue(followUps.adding)
            assertTrue(followUps.items.isEmpty())
            assertNull(followUps.next())
            assertFalse(followUps.add("second tap"))
        } finally {
            gate.complete(Unit)
        }
        assertTrue(saving.await())
        assertEquals("one", followUps.next()?.text)
        assertEquals(followUps.items, disk.queue?.items)
    }

    @Test fun confirmationDuringAnAdditionDoesNotResurrectThePreviousMessage() = runBlocking {
        val disk = Disk()
        val followUps = followUps(disk, "first")
        val id = followUps.items.single().id
        assertTrue(followUps.begin(id))
        val gate = CompletableDeferred<Unit>()
        disk.gate = gate
        val adding = async(start = CoroutineStart.UNDISPATCHED) { followUps.add("second") }
        val reply = async(start = CoroutineStart.UNDISPATCHED) { followUps.confirmed(id) }
        gate.complete(Unit)
        assertTrue(adding.await())
        reply.await()
        assertEquals("second", followUps.items.single().text)
        assertEquals(followUps.items, disk.queue?.items)
    }

    @Test fun clearingWhileAnAdditionIsBeingSavedKeepsTheQueueEmpty() = runBlocking {
        val gate = CompletableDeferred<Unit>()
        val disk = Disk().also { it.gate = gate }
        val followUps = followUps(disk)
        val saving = async(start = CoroutineStart.UNDISPATCHED) { followUps.add("retired") }
        val clearing = async(start = CoroutineStart.UNDISPATCHED) { followUps.clear() }
        gate.complete(Unit)
        assertFalse(saving.await())
        clearing.await()
        assertTrue(followUps.items.isEmpty())
        assertNull(disk.queue)
        assertNull(followUps.next())
    }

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

    @Test fun resumeBindsEveryRestoredCloudMessageAtTheTapEvenWhenDeliveryWaits() = runBlocking {
        val disk = Disk()
        val before = followUps(disk, "unconfirmed", "first", "second")
        val firstId = before.items.first().id
        assertTrue(before.begin(firstId))
        val restored = followUps(disk)
        val displayed = restored.items
        val selected = mutableSetOf("later", "earlier")
        val choice = cloudComposerChoice(
            "A/m", listOf("B/m", "A/m"), true, selected, true,
            linkedMapOf("earlier" to 10, "later" to 20),
        )!!
        restored.resumeCloud(displayed, choice)
        selected.clear()
        assertNull(restored.next())
        assertNull(restored.choice(firstId))
        restored.confirmFrom(setOf(firstId))
        assertEquals("first", restored.next()?.text)
        restored.pauseAll()
        restored.resumeCloud(restored.items, AssistantSendChoice("B/m", emptyList()))
        assertEquals(2, restored.items.size)
        for (item in restored.items) {
            val saved = restored.choice(item.id)!!
            assertEquals("A/m", saved.model)
            assertEquals(listOf("earlier", "later"), saved.recallIds)
            assertFalse(cloudChoiceValid(saved, listOf("B/m"), mapOf("earlier" to 10, "later" to 20)))
        }
    }

    @Test fun expiredChoiceOrChangedListCannotResumeUnseenMessages() = runBlocking {
        val disk = Disk()
        followUps(disk, "one", "two")
        val restored = followUps(disk)
        val displayed = restored.items
        restored.resumeCloud(displayed, null)
        assertNull(restored.next())
        assertNull(restored.choice(displayed.first().id))
        assertTrue(restored.edit(displayed.first().id, "different text"))
        val explicitDefault = AssistantSendChoice(null, emptyList())
        restored.resumeCloud(displayed, explicitDefault)
        assertNull(restored.next())
        assertNull(restored.choice(displayed.first().id))
        restored.resumeCloud(restored.items, explicitDefault)
        assertEquals("different text", restored.next()?.text)
        assertEquals(explicitDefault, restored.choice(displayed.first().id))
    }

    @Test fun aPartialRecallCannotBecomeAnUnintendedPlainOrShorterPrompt() {
        val bytes = mapOf("a" to 4, "b" to 2)
        fun pick(selection: Set<String>?, recallSupported: Boolean = true) =
            cloudComposerChoice("A/m", listOf("A/m"), true, selection, recallSupported, bytes)
        assertNull(pick(emptySet()))
        assertNull(pick(setOf("a", "missing")))
        assertNull(pick(setOf("a"), recallSupported = false))
        assertEquals(emptyList<String>(), pick(null, recallSupported = false)?.recallIds)
        assertEquals(listOf("b"), pick(setOf("b"))?.recallIds)
    }

    @Test fun aChoiceMustStillBeAvailable() {
        val bytes = mapOf("a" to 10, "b" to 8 * 1024, "c" to 1, "d" to 1, "e" to 1)
        fun valid(model: String?, vararg ids: String) =
            cloudChoiceValid(AssistantSendChoice(model, ids.toList()), listOf("A/one", "B/one", "one"), bytes)
        assertTrue(valid(null))
        assertTrue(valid("A/one", "a"))
        assertFalse(valid("one"))
        assertFalse(valid("C/one"))
        assertFalse(cloudChoiceValid(AssistantSendChoice("A/one", emptyList()), listOf("A/one"), bytes, supported = false))
        assertFalse(cloudChoiceValid(AssistantSendChoice("A/one", emptyList()), null, bytes))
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

    @Test fun confirmedRevocationPurgesEvenBeforeLoadAndDoesNotUseAnOldWindowRevision() = runBlocking {
        val disk = Disk(FollowUpQueue(listOf(FollowUp("other", "other window"))))
        disk.refuseClear = true
        val list = AssistantFollowUps(disk) { true }
        list.clear()
        list.load()
        assertTrue(list.items.isEmpty())
        assertNull(disk.queue)
        assertFalse(list.clearFailed)
        assertEquals(1, disk.clears)
    }

    @Test fun failedPurgeHidesPrivateMessagesAndOffersOnlyDeletionUntilConfirmed() = runBlocking {
        val disk = Disk()
        val list = followUps(disk, "private")
        disk.refusePurge = true
        list.clear()
        assertTrue(list.items.isEmpty())
        assertTrue(list.clearFailed)
        assertEquals(R.string.assistant_follow_up_clear_failed, list.storageWarning)
        assertFalse(list.canReload)
        assertFalse(list.canAdd)
        list.reload()
        list.resume()
        assertTrue(list.items.isEmpty())
        assertEquals("private", disk.queue?.items?.single()?.text)
        assertNull(list.next())
        disk.refusePurge = false
        list.clear()
        assertNull(disk.queue)
        assertNull(list.storageWarning)
        assertFalse(list.clearFailed)
        assertTrue(list.canAdd)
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
