package dev.harw.mobile

import java.io.File
import java.io.IOException
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.MobileSession
import uniffi.harw_mobile_ffi.MobileSessionState
import uniffi.harw_mobile_ffi.PromptImage
import uniffi.harw_mobile_ffi.ServerProfile
import uniffi.harw_mobile_ffi.SessionCursor
import uniffi.harw_mobile_ffi.SessionSnapshot
import uniffi.harw_mobile_ffi.TranscriptEntry
import uniffi.harw_mobile_ffi.TranscriptKind
import uniffi.harw_mobile_ffi.UserTranscriptPresentation

class FollowUpStoreTest {
    @get:Rule val folder = TemporaryFolder()

    private val head = SessionCursor(3u, 10uL, 7u)
    private val image = DraftImage("Föto", PromptImage("image/jpeg", "YWJj"), 3)

    private val root get() = File(folder.root, "follow-ups")

    private fun store(maxBytes: Long = 1_000_000L) = FollowUpStore(root, { ByteArray(32) { 7 } }, {}, maxBytes)

    private fun cloud(
        profile: String = "p1", session: String = "session-a", device: String = "device", epoch: Long = 1L,
    ) = ChatFileSlot(
        ChatFileOwner(
            false, ServerProfile(version = 1u, label = "Cloud", serverNodeId = "host", serverPublicKeyHex = "pin"),
            device, SessionProfileVisit(profile, epoch),
        ), session,
    )

    private fun key(slot: ChatFileSlot) = checkNotNull(FollowUpKey.of(slot))

    private fun files() = root.walkTopDown().filter { it.isFile }.toSet()

    private fun one(text: String = "One") = FollowUpQueue(listOf(FollowUp("a", text, state = FollowUpState.Paused)))

    @Test
    fun assistantWindowsCannotReplaceOrClearEachOthersMessages() {
        val target = key(cloud(session = CloudFollowUps))
        val first = store().QueueWindow(target)
        val second = store().QueueWindow(target)
        assertEquals(QueueWrite.Rejected, second.save(one("never loaded")))
        assertEquals(FollowUpLoad.Missing, first.load())
        assertEquals(FollowUpLoad.Missing, second.load())
        assertEquals(QueueWrite.Saved, first.save(one("first")))
        assertEquals(QueueWrite.Rejected, second.save(one("stale")))
        assertEquals(QueueWrite.Rejected, second.save(FollowUpQueue()))
        assertEquals(FollowUpLoad.Found(one("first")), second.load())
        assertEquals(QueueWrite.Saved, second.save(one("updated")))
        assertEquals(QueueWrite.Rejected, first.save(FollowUpQueue()))
        assertEquals(FollowUpLoad.Found(one("updated")), first.load())
        assertEquals(QueueWrite.Saved, first.save(FollowUpQueue()))
        assertEquals(QueueWrite.Rejected, second.save(one("resurrected")))
        assertEquals(FollowUpLoad.Missing, store().load(target))
    }

    @Test
    fun revokedAccessPurgesOnlyTheExactRoomAndFencesEvenAnEarlierEmptyWindow() {
        val target = key(cloud(session = CloudFollowUps))
        val other = key(cloud(session = SharedFollowUps))
        val empty = store().QueueWindow(target)
        val writer = store().QueueWindow(target)
        assertEquals(FollowUpLoad.Missing, empty.load())
        assertEquals(FollowUpLoad.Missing, writer.load())
        assertEquals(QueueWrite.Saved, writer.save(one("saved elsewhere")))
        store().save(other, one("other room"))
        // The revocation arrived before this window's first load.
        val revoked = FollowUpStore(root, { error("purge does not decrypt") }, {}, 1_000_000L).QueueWindow(target)
        assertTrue(revoked.purge())
        assertEquals(FollowUpLoad.Missing, store().load(target))
        assertEquals(FollowUpLoad.Found(one("other room")), store().load(other))
        assertEquals(QueueWrite.Rejected, writer.save(one("late")))
        assertEquals(QueueWrite.Rejected, empty.save(one("late even from empty")))
        assertEquals(FollowUpLoad.Missing, empty.load())
        assertEquals(QueueWrite.Saved, empty.save(one("after access returned")))
    }

    @Test
    fun purgeRemovesUnreadableAndPendingDataAndRetriesTheDirectorySync() {
        val target = key(cloud(session = CloudFollowUps))
        store().save(target, one())
        val file = files().single()
        file.writeText("damaged")
        val pending = File(file.path + ".new").apply { writeText("partial") }
        var syncs = 0
        val disk = FollowUpStore(root, { error("no key") }, {
            if (++syncs == 1) throw IOException("directory sync failed")
        }, 1_000_000L)
        val window = disk.QueueWindow(target)
        assertEquals(FollowUpLoad.Unreadable, window.load())
        assertFalse(window.purge())
        assertFalse(file.exists())
        assertFalse(pending.exists())
        assertTrue(window.purge())
        assertEquals(2, syncs)
        assertEquals(FollowUpLoad.Missing, window.load())
    }

    @Test
    fun identicalRestoredTextDoesNotAuthorizeAnOldWindowToStartDelivery() {
        val target = key(cloud(session = SharedFollowUps))
        val first = store().QueueWindow(target)
        val second = store().QueueWindow(target)
        store().save(target, one())
        assertEquals(first.load(), second.load())
        assertEquals(QueueWrite.Saved, first.save(one().resume()))
        // Waiting and paused look the same after a restart. The underlying save changed.
        assertEquals(FollowUpLoad.Found(one()), store().load(target))
        val sending = FollowUpQueue(listOf(FollowUp("a", "One", state = FollowUpState.Sending)))
        assertEquals(QueueWrite.Rejected, second.save(sending))
        assertEquals(QueueWrite.Saved, first.save(sending))
        assertEquals(FollowUpLoad.Found(sending.restored()), store().load(target))
        assertEquals(QueueWrite.Rejected, second.save(FollowUpQueue()))
    }

    @Test
    fun damagedWaitingMessagesAreNotAnEmptyQueue() {
        val target = key(cloud(session = CloudFollowUps))
        store().save(target, one())
        files().single().writeText("damaged")
        val window = store().QueueWindow(target)
        assertEquals(FollowUpLoad.Unreadable, window.load())
        assertEquals(QueueWrite.Rejected, window.save(one("replacement")))
        assertEquals(QueueWrite.Rejected, window.save(FollowUpQueue()))
        assertEquals("damaged", files().single().readText())
    }

    @Test
    fun aDirectorySyncFailureAfterReplacementMustBeReadBackBeforeWritingAgain() {
        val target = key(cloud(session = CloudFollowUps))
        var fail = true
        val disk = FollowUpStore(root, { ByteArray(32) { 7 } }, { directory ->
            if (fail && directory.parentFile == root) throw IOException("directory sync failed")
        }, 1_000_000L)
        val window = disk.QueueWindow(target)
        assertEquals(FollowUpLoad.Missing, window.load())
        assertEquals(QueueWrite.Unconfirmed, window.save(one("saved once")))
        fail = false
        assertEquals(QueueWrite.Rejected, window.save(one("second attempt")))
        assertEquals(FollowUpLoad.Found(one("saved once")), window.load())
        fail = true
        assertEquals(QueueWrite.Unconfirmed, window.save(FollowUpQueue()))
        assertEquals(FollowUpLoad.Missing, window.load())
    }

    @Test
    fun cancelledMoveMayUndoOnlyTheExactUnconfirmedReplacement() {
        val target = key(cloud(session = CloudFollowUps))
        var fail = false
        val disk = FollowUpStore(root, { ByteArray(32) { 7 } }, { directory ->
            if (fail && directory.parentFile == root) throw IOException("directory sync failed")
        }, 1_000_000L)
        val window = disk.QueueWindow(target)
        assertEquals(FollowUpLoad.Missing, window.load())
        assertEquals(QueueWrite.Saved, window.save(one("original")))
        fail = true
        assertEquals(QueueWrite.Unconfirmed, window.save(FollowUpQueue()))
        fail = false
        assertEquals(QueueWrite.Saved, window.save(one("original"), undoUnconfirmed = true))
        fail = true
        assertEquals(QueueWrite.Unconfirmed, window.save(one("newer")))
        fail = false
        // A later writer saved the same restored text, but resumed delivery.
        disk.save(target, one("newer").resume())
        assertEquals(QueueWrite.Rejected, window.save(one("original"), undoUnconfirmed = true))
        assertEquals(FollowUpLoad.Found(one("newer")), window.load())
    }

    @Test
    fun aQueueReturnsPausedOrUncertain() {
        val long = "ü".repeat(40_000)
        val target = key(cloud())
        store().save(target, FollowUpQueue(listOf(
            FollowUp("a", "One", listOf(image), FollowUpState.Sending, head, tries = 2),
            FollowUp("b", long, error = "Später"),
        )))
        assertEquals(
            FollowUpLoad.Found(FollowUpQueue(listOf(
                FollowUp("a", "One", listOf(image), FollowUpState.Uncertain, head),
                FollowUp("b", long, state = FollowUpState.Paused, error = "Später"),
            ))),
            store().load(target),
        )
        val saved = files().single()
        val name = saved.relativeTo(root).path
        assertFalse(name.contains("session-a") || name.contains("p1"))
        assertFalse(saved.readBytes().decodeToString().contains("image/jpeg"))
    }

    @Test
    fun theEpochOfAVisitDoesNotMatter() {
        store().save(key(cloud(epoch = 1L)), one())
        assertEquals(FollowUpLoad.Found(one()), store().load(key(cloud(epoch = 9L))))
        assertNull(FollowUpKey.of(cloud().copy(newChat = true)))
        assertNull(FollowUpKey.of(ChatFileSlot(ChatFileOwner(true, null, null), "session-a")))
        assertNull(FollowUpKey.of(ChatFileSlot(cloud().owner.copy(visit = null), "session-a")))
    }

    @Test
    fun anotherOwnerCannotReadTheFile() {
        store().save(key(cloud()), one())
        val mine = files().single()
        val local = ChatFileSlot(ChatFileOwner(true, null, "device"), "session-a")
        for (other in listOf(cloud(profile = "p2"), cloud(device = "other"), cloud(session = "session-b"), local)) {
            assertEquals(FollowUpLoad.Missing, store().load(key(other)))
            store().save(key(other), one("Other"))
            val theirs = files().single { it != mine }
            mine.copyTo(theirs, overwrite = true)
            assertEquals(FollowUpLoad.Unreadable, store().load(key(other)))
            store().delete(key(other))
        }
        assertEquals(FollowUpLoad.Found(one()), store().load(key(cloud())))
    }

    @Test
    fun damagedFilesAreUnreadable() {
        val target = key(cloud())
        store().save(target, one())
        val file = files().single()
        val good = file.readBytes()
        for (bad in listOf(
            good.copyOf().also { it[good.lastIndex] = (it[good.lastIndex].toInt() xor 1).toByte() },
            good.copyOf().also { it[0] = 2 },
            good.copyOf(good.size - 3),
            good + 0,
            ByteArray(0),
        )) {
            file.writeBytes(bad)
            assertEquals(FollowUpLoad.Unreadable, store().load(target))
        }
        file.writeBytes(good)
        assertEquals(FollowUpLoad.Unreadable, store(maxBytes = good.size - 1L).load(target))
        val withoutKey = FollowUpStore(root, { throw IOException("missing") }, {}, 1_000_000L)
        assertEquals(FollowUpLoad.Unreadable, withoutKey.load(target))
        assertThrows(IOException::class.java) { withoutKey.save(target, one("New")) }
        assertThrows(IllegalArgumentException::class.java) { store(maxBytes = 10L).save(target, one("New")) }
        // A failed save leaves the last good queue alone.
        assertEquals(FollowUpLoad.Found(one()), store().load(target))
        assertEquals(setOf(file), files())
    }

    @Test
    fun queuesAreErasedByChatProfileAndCompletely() {
        val first = key(cloud())
        val second = key(cloud(session = "session-b"))
        val other = key(cloud(profile = "p2"))
        for (target in listOf(first, second, other)) store().save(target, one())
        store().save(first, FollowUpQueue())
        assertEquals(FollowUpLoad.Missing, store().load(first))
        store().delete(first)
        store().save(first, one())
        store().eraseProfile("p1")
        assertEquals(FollowUpLoad.Missing, store().load(first))
        assertEquals(FollowUpLoad.Missing, store().load(second))
        assertEquals(FollowUpLoad.Found(one()), store().load(other))
        store().eraseAll()
        assertFalse(root.exists())
        store().eraseAll()
    }

    private class FakePort(start: WorkspaceState) : FollowUpPort {
        class Call(val attempt: DraftAttempt, val result: (DraftResult) -> Unit)

        override val state = MutableStateFlow(start)
        override var summaryRequests = 0L
        val saved = mutableMapOf<FollowUpKey, FollowUpQueue>()
        val events = mutableListOf<String>()
        val sends = mutableListOf<Call>()
        val checks = mutableListOf<Call>()
        var failSave = false
        var admit = true
        var unreadable = false
        var saveGate: CompletableDeferred<Unit>? = null

        override fun submit(
            sessionId: String, generation: Long, attempt: DraftAttempt, result: (DraftResult) -> Unit,
        ): Boolean {
            events += "submit"
            if (admit) sends += Call(attempt, result)
            return admit
        }

        override fun recheck(
            sessionId: String, generation: Long, attempt: DraftAttempt, result: (DraftResult) -> Unit,
        ): Boolean {
            if (admit) checks += Call(attempt, result)
            return admit
        }

        override fun retain(sessionId: String, epoch: Long) { events += "retain" }
        override fun release(sessionId: String, epoch: Long) { events += "release" }
        override fun text(id: Int) = "text-$id"

        override suspend fun load(key: FollowUpKey): FollowUpLoad = when {
            unreadable -> FollowUpLoad.Unreadable
            else -> saved[key]?.let { FollowUpLoad.Found(it.restored()) } ?: FollowUpLoad.Missing
        }

        override suspend fun save(key: FollowUpKey, queue: FollowUpQueue) {
            saveGate?.await()
            if (failSave) throw IOException("full")
            events += "save:" + queue.items.joinToString(",") { it.state.name }
            saved[key] = queue
        }

        override suspend fun delete(key: FollowUpKey) { saved -= key }
    }

    private val slot = ChatFileSlot(ChatFileOwner(true, null, "device"), "session-a")

    private fun state(
        turn: String? = null, rows: List<TranscriptEntry> = emptyList(), at: SessionCursor = head,
    ) = WorkspaceState(
        local = true, deviceNodeId = "device", phase = ConnectionPhase.CONNECTED, generation = 5L,
        windows = mapOf("session-a" to WindowState(SessionSnapshot(
            approvalVisit = "attachment-1", sessionId = "session-a", head = at, online = true,
            canSubmit = true, canApprove = false, canInterrupt = false, runningTurnId = turn,
            lastTurnInterrupted = false, turnContext = null, transcript = rows, liveText = null,
            liveReasoning = null, approvals = emptyList(), lastFailure = null, lastSyncMillis = null,
            detail = null, agents = emptyList(), jobs = emptyList(), reasoning = emptyList(), finished = emptyList(),
        ), 5L)),
    )

    private inner class Chat(val port: FakePort = FakePort(state())) {
        val queue = FollowUps(CoroutineScope(SupervisorJob() + Dispatchers.Unconfined), port, retryDelayMs = 0L)
        val view get() = queue.views.value[FollowUpKey.of(slot)] ?: FollowUpView()
        val states get() = view.queue.items.map { it.state }

        init {
            queue.open(slot)
        }

        fun add(text: String, vararg images: DraftImage) =
            assertEquals(FollowUpAdd.Added, queue.add(slot, text, images.toList()))

        /** The connection reports the acceptance before it answers. */
        fun accept(call: FakePort.Call) {
            queue.accepted("session-a")
            call.result(DraftResult.Accepted)
        }

        fun runTurn(after: WorkspaceState = state()) {
            port.state.value = state(turn = "turn")
            port.state.value = after
        }
    }

    @Test
    fun aMessageIsSavedAsSendingBeforeItIsSent() {
        val chat = Chat()
        chat.add("One")
        val events = chat.port.events
        assertEquals("save:Sending", events[events.indexOf("submit") - 1])
        assertEquals("One", chat.port.sends.single().attempt.text)
        assertEquals(head, chat.port.sends.single().attempt.head)
    }

    @Test
    fun nothingIsSentWithoutASavedState() {
        val chat = Chat()
        chat.port.failSave = true
        chat.add("One")
        assertTrue(chat.port.sends.isEmpty())
        assertEquals(listOf(FollowUpState.Paused), chat.states)
        assertEquals("text-${R.string.follow_up_not_saved}", chat.view.queue.items.single().error)
        assertEquals(FollowUpNotice.NotSaved, chat.view.notice)
        chat.port.failSave = false
        chat.queue.resume(slot)
        assertEquals(1, chat.port.sends.size)
        assertNull(chat.view.notice)
    }

    @Test
    fun theNextMessageWaitsForTheEndOfTheTurn() {
        val chat = Chat(FakePort(state(turn = "running")))
        // Two windows of the same chat share one queue.
        chat.add("One")
        chat.add("Two")
        assertTrue(chat.port.sends.isEmpty())
        chat.port.state.value = state()
        assertEquals(listOf("One"), chat.port.sends.map { it.attempt.text })
        chat.accept(chat.port.sends[0])
        assertEquals(1, chat.port.sends.size)
        chat.runTurn()
        assertEquals(listOf("One", "Two"), chat.port.sends.map { it.attempt.text })
        chat.accept(chat.port.sends[1])
        chat.runTurn()
        assertEquals(2, chat.port.sends.size)
        assertTrue(chat.view.queue.items.isEmpty())
        assertEquals(1, chat.port.events.count { it == "retain" })
        assertEquals(1, chat.port.events.count { it == "release" })
    }

    @Test
    fun aTurnThatNeverStartsDoesNotBlock() {
        val chat = Chat()
        chat.port.summaryRequests = 3L
        chat.add("One")
        chat.add("Two")
        chat.accept(chat.port.sends[0])
        val idle = state().copy(
            sessions = listOf(MobileSession("session-a", null, MobileSessionState.IDLE, 1U, "", null)),
            sessionSummariesGeneration = 5L, sessionSummariesRequest = 3L,
        )
        chat.port.state.value = idle
        assertEquals(1, chat.port.sends.size)
        chat.port.state.value = idle.copy(sessionSummariesRequest = 4L)
        assertEquals(2, chat.port.sends.size)
    }

    @Test
    fun aDefiniteRefusalIsRepeatedAtMostTwice() {
        val chat = Chat()
        chat.add("One")
        repeat(MaxFollowUpTries) {
            assertEquals(it + 1, chat.port.sends.size)
            chat.port.sends[it].result(DraftResult.Rejected("Stale", retryable = true))
        }
        assertEquals(MaxFollowUpTries, chat.port.sends.size)
        assertEquals(1, chat.port.sends.map { it.attempt.id }.toSet().size)
        assertEquals(listOf(FollowUpState.Paused), chat.states)
        assertEquals("Stale", chat.view.queue.items.single().error)
    }

    @Test
    fun anUnknownDeliveryIsOnlyCheckedByTheUser() {
        val chat = Chat()
        chat.add("One", image)
        chat.add("Two")
        val first = chat.port.sends.single().attempt
        chat.port.sends[0].result(DraftResult.Rejected("Lost", ambiguous = true))
        chat.port.state.value = state(at = SessionCursor(3u, 20uL, 0u))
        assertEquals(listOf(FollowUpState.Uncertain, FollowUpState.Waiting), chat.states)
        assertEquals(1, chat.port.sends.size)
        assertTrue(chat.port.checks.isEmpty())

        assertTrue(chat.queue.recheck(slot, first.id))
        assertEquals(first, chat.port.checks.single().attempt)
        assertEquals(first.id, chat.view.checking)
        assertFalse(chat.queue.recheck(slot, first.id))
        assertFalse(chat.queue.remove(slot, first.id))
        chat.port.checks[0].result(DraftResult.Rejected("Moved on", ambiguous = true))
        assertNull(chat.view.checking)
        assertEquals("Moved on", chat.view.queue.items.first().error)
        assertEquals(1, chat.port.sends.size)

        assertTrue(chat.queue.recheck(slot, first.id))
        chat.accept(chat.port.checks[1])
        assertEquals(listOf(FollowUpState.Waiting), chat.states)
        assertNotNull(chat.queue.sentImages[slot])
    }

    @Test
    fun aRefusedCheckFreesTheMessage() {
        val chat = Chat()
        chat.add("One")
        val id = chat.port.sends.single().attempt.id
        chat.port.sends[0].result(DraftResult.Rejected("Lost", ambiguous = true))
        chat.port.admit = false
        assertFalse(chat.queue.recheck(slot, id))
        assertNull(chat.view.checking)
        assertTrue(chat.queue.remove(slot, id))
    }

    @Test
    fun aCallThatIsNotAdmittedWaitsForTheNextState() {
        val chat = Chat()
        chat.port.admit = false
        chat.add("One")
        assertEquals(listOf(FollowUpState.Waiting), chat.states)
        assertEquals(1, chat.port.events.count { it == "submit" })
        chat.port.admit = true
        chat.port.state.value = state(at = SessionCursor(3u, 11uL, 0u))
        assertEquals(1, chat.port.sends.size)
        assertEquals(11uL, chat.port.sends.single().attempt.head.durable)
    }

    @Test
    fun aResetIgnoresTheLateAnswer() {
        val chat = Chat()
        chat.add("One")
        chat.queue.reset()
        assertTrue(chat.queue.views.value.isEmpty())
        chat.port.sends[0].result(DraftResult.Accepted)
        assertTrue(chat.queue.views.value.isEmpty())
        chat.queue.open(slot)
        assertEquals(listOf(FollowUpState.Uncertain), chat.states)
        assertEquals(1, chat.port.sends.size)
    }

    @Test
    fun aResetWhileSavingSendsNothing() {
        val chat = Chat()
        val gate = CompletableDeferred<Unit>()
        chat.port.saveGate = gate
        chat.add("One")
        chat.queue.reset()
        gate.complete(Unit)
        assertTrue(chat.port.sends.isEmpty())
        assertTrue(chat.queue.views.value.isEmpty())
    }

    @Test
    fun aStopPausesUntilTheUserContinues() {
        val chat = Chat(FakePort(state(turn = "running")))
        chat.add("One")
        chat.queue.pause("session-a")
        chat.port.state.value = state()
        assertEquals(listOf(FollowUpState.Paused), chat.states)
        chat.add("Two")
        assertTrue(chat.port.sends.isEmpty())
        val id = chat.view.queue.items.first().id
        // Saving an unchanged text is no failure.
        assertTrue(chat.queue.edit(slot, id, "One"))
        assertTrue(chat.queue.edit(slot, id, "Uno"))
        chat.queue.resume(slot)
        assertEquals("Uno", chat.port.sends.single().attempt.text)
        assertFalse(chat.queue.edit(slot, id, "Late"))
        assertFalse(chat.queue.remove(slot, id))
    }

    @Test
    fun refusedImagesPauseTheQueueAndStayAvailable() {
        val old = TranscriptEntry("old-user", TranscriptKind.USER, "Earlier", null, emptyList(), null)
        val chat = Chat(FakePort(state(rows = listOf(old))))
        chat.add("Look", image)
        chat.add("Two")
        chat.accept(chat.port.sends[0])
        val sent = chat.queue.sentImages[slot]
        assertEquals("old-user", sent?.previousUserItem)
        val prompt = TranscriptEntry(
            "new-user", TranscriptKind.USER, "Look", null, emptyList(), UserTranscriptPresentation("Look", 1u),
        )
        val refusal = TranscriptEntry("notice", TranscriptKind.ERROR, RejectedImagesNotice, null, emptyList(), null)
        chat.runTurn(state(rows = listOf(old, prompt, refusal), at = SessionCursor(3u, 12uL, 0u)))
        assertEquals(listOf(FollowUpState.Paused), chat.states)
        assertEquals(FollowUpNotice.PreviousRejected, chat.view.notice)
        assertEquals(sent, chat.queue.sentImages[slot])
        assertEquals(1, chat.port.sends.size)
        chat.queue.dismissNotice(slot)
        assertNull(chat.view.notice)
    }

    @Test
    fun aDirectSendWithUnknownDeliveryMovesToTheFront() {
        val chat = Chat(FakePort(state(turn = "running")))
        chat.add("Two")
        val direct = FollowUp("direct", "One", attemptHead = head)
        assertTrue(chat.queue.uncertain(slot, direct))
        assertFalse(chat.queue.uncertain(slot, direct))
        chat.port.state.value = state()
        assertEquals(listOf(FollowUpState.Uncertain, FollowUpState.Waiting), chat.states)
        assertTrue(chat.port.sends.isEmpty())
    }

    @Test
    fun aQueueThatIsNotLoadedTakesNothing() {
        val port = FakePort(state())
        port.unreadable = true
        val queue = FollowUps(CoroutineScope(SupervisorJob() + Dispatchers.Unconfined), port, retryDelayMs = 0L)
        assertEquals(FollowUpAdd.NotReady, queue.add(slot, "One", emptyList()))
        assertFalse(queue.uncertain(slot, FollowUp("direct", "One", attemptHead = head)))
        // A direct send can be accepted before the queue is read.
        queue.accepted("session-a")
        queue.open(slot)
        val view = queue.views.value.getValue(checkNotNull(FollowUpKey.of(slot)))
        assertTrue(view.loaded)
        assertNotNull(view.awaiting)
        assertEquals(FollowUpNotice.Unreadable, view.notice)
    }

    @Test
    fun aForgottenSessionLeavesNothingBehind() = runBlocking {
        val chat = Chat(FakePort(state(turn = "running")))
        chat.add("One")
        chat.queue.forget(checkNotNull(FollowUpKey.of(slot)))
        assertTrue(chat.port.saved.isEmpty())
        assertTrue(chat.queue.views.value.isEmpty())
        assertEquals("release", chat.port.events.last())
    }
}
