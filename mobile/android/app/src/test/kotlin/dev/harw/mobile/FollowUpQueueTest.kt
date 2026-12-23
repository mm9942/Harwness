package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.ApprovalDecision
import uniffi.harw_mobile_ffi.ApprovalRisk
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.MobileApproval
import uniffi.harw_mobile_ffi.MobileHolder
import uniffi.harw_mobile_ffi.MobileHolderKind
import uniffi.harw_mobile_ffi.MobileSession
import uniffi.harw_mobile_ffi.MobileSessionState
import uniffi.harw_mobile_ffi.PromptImage
import uniffi.harw_mobile_ffi.SessionCursor
import uniffi.harw_mobile_ffi.SessionSnapshot
import uniffi.harw_mobile_ffi.TranscriptEntry
import uniffi.harw_mobile_ffi.TranscriptKind
import uniffi.harw_mobile_ffi.UserTranscriptPresentation

class FollowUpQueueTest {
    private val head = SessionCursor(3u, 10uL, 0u)
    private val later = SessionCursor(3u, 12uL, 0u)

    private fun image(data: String = "YQ==") = DraftImage("photo", PromptImage("image/jpeg", data), 1)

    private fun queue(vararg states: FollowUpState) = FollowUpQueue(states.mapIndexed { index, state ->
        val open = state == FollowUpState.Sending || state == FollowUpState.Uncertain
        FollowUp("m$index", "Text $index", state = state, attemptHead = head.takeIf { open })
    })

    private fun FollowUpQueue.states() = items.map { it.state }

    @Test
    fun messagesKeepTheirOrderAndOnlyTheFirstOneIsSent() {
        val queue = FollowUpQueue().add(FollowUp("a", "One")).add(FollowUp("b", "Two"))
        assertEquals("a", queue.nextToSend()?.id)
        assertSame(queue, queue.markSending("b", head))
        val sending = queue.markSending("a", head)
        assertEquals(listOf(FollowUpState.Sending, FollowUpState.Waiting), sending.states())
        assertEquals(head, sending.items.first().attemptHead)
        assertNull(sending.nextToSend())
        assertSame(sending, sending.markSending("b", head))
        assertEquals("b", sending.accepted("a").nextToSend()?.id)
        assertSame(queue, queue.accepted("a"))
    }

    @Test
    fun blankAndKnownMessagesAreIgnored() {
        val queue = FollowUpQueue().add(FollowUp("a", "One"))
        assertSame(queue, queue.add(FollowUp("a", "Again")))
        assertSame(queue, queue.add(FollowUp("b", "  ")))
        assertEquals(FollowUpAdd.NoText, queue.check(" ", listOf(image())))
        assertEquals(FollowUpAdd.Added, queue.check("Two", emptyList()))
    }

    @Test
    fun aNewMessageNeverPassesAPausedOne() {
        val paused = queue(FollowUpState.Paused).add(FollowUp("b", "Two"))
        assertEquals(listOf(FollowUpState.Paused, FollowUpState.Paused), paused.states())
        assertNull(paused.nextToSend())
        assertEquals("m0", paused.resume().nextToSend()?.id)
        assertNull(queue(FollowUpState.Uncertain, FollowUpState.Waiting).nextToSend())
    }

    @Test
    fun aMessageInDeliveryCanNeitherChangeNorLeave() {
        val all = queue(FollowUpState.Sending, FollowUpState.Waiting, FollowUpState.Paused, FollowUpState.Uncertain)
        assertSame(all, all.edit("m0", "New"))
        assertSame(all, all.edit("m3", "New"))
        assertSame(all, all.edit("m1", " "))
        assertEquals("New", all.edit("m1", "New").items[1].text)
        assertEquals("New", all.edit("m2", "New").items[2].text)
        assertSame(all, all.remove("m0"))
        for (id in listOf("m1", "m2", "m3")) assertFalse(all.remove(id).items.any { it.id == id })
    }

    @Test
    fun threeDefiniteRefusalsPauseWithTheReason() {
        var queue = queue(FollowUpState.Waiting)
        repeat(MaxFollowUpTries - 1) {
            queue = queue.markSending("m0", head).refused("m0", "Busy", again = true)
            assertEquals(FollowUpState.Waiting, queue.items.single().state)
            assertNull(queue.items.single().attemptHead)
        }
        queue = queue.markSending("m0", head).refused("m0", "Busy", again = true)
        assertEquals(FollowUp("m0", "Text 0", state = FollowUpState.Paused, error = "Busy"), queue.items.single())
        val denied = queue(FollowUpState.Sending).refused("m0", "Denied", again = false)
        assertEquals(FollowUpState.Paused, denied.items.single().state)
        assertNull(queue.resume().items.single().error)
    }

    @Test
    fun aCallThatNeverStartedDoesNotCount() {
        var queue = queue(FollowUpState.Waiting)
        repeat(5) { queue = queue.markSending("m0", head).released("m0") }
        assertEquals(queue(FollowUpState.Waiting), queue)
    }

    @Test
    fun anUnknownDeliveryKeepsItsHeadAndBlocks() {
        val queue = queue(FollowUpState.Sending, FollowUpState.Waiting).uncertain("m0", "Lost")
        assertEquals(head, queue.items.first().attemptHead)
        assertEquals("Lost", queue.items.first().error)
        assertNull(queue.nextToSend())
        assertSame(queue, queue.refused("m0", "x", again = true))
        assertSame(queue, queue.released("m0"))
        assertEquals("m1", queue.accepted("m0").nextToSend()?.id)

        val direct = queue(FollowUpState.Waiting).addUncertain(FollowUp("d", "Direct", attemptHead = head))
        assertEquals(listOf("d", "m0"), direct.items.map { it.id })
        assertEquals(FollowUpState.Uncertain, direct.items.first().state)
    }

    @Test
    fun aRestartSendsNothingByItself() {
        val restored = queue(
            FollowUpState.Waiting, FollowUpState.Paused, FollowUpState.Sending, FollowUpState.Uncertain,
        ).restored()
        assertEquals(
            listOf(FollowUpState.Paused, FollowUpState.Paused, FollowUpState.Uncertain, FollowUpState.Uncertain),
            restored.states(),
        )
        assertEquals(head, restored.items[2].attemptHead)
    }

    @Test
    fun numberAndEncodedImagesAreLimited() {
        val full = FollowUpQueue(List(MaxFollowUps) { FollowUp("m$it", "Text") })
        assertEquals(FollowUpAdd.Full, full.check("More", emptyList()))
        val held = FollowUpQueue().add(FollowUp("a", "One", listOf(image("x".repeat(60)))))
        assertEquals(FollowUpAdd.Added, held.check("Two", listOf(image("x".repeat(40))), budget = 100))
        assertEquals(FollowUpAdd.Full, held.check("Two", listOf(image("x".repeat(41))), budget = 100))
    }

    private fun snapshot(
        turn: String? = null, online: Boolean = true, rows: List<TranscriptEntry> = emptyList(),
        at: SessionCursor? = head, approvals: List<MobileApproval> = emptyList(), canSubmit: Boolean = true,
    ) = SessionSnapshot(
        approvalVisit = "attachment-1", sessionId = "session-a", head = at, online = online,
        canSubmit = canSubmit, canApprove = false, canInterrupt = false, runningTurnId = turn,
        lastTurnInterrupted = false, turnContext = null, transcript = rows, liveText = null,
        liveReasoning = null, approvals = approvals, lastFailure = null, lastSyncMillis = null,
        detail = null, agents = emptyList(), jobs = emptyList(), reasoning = emptyList(), finished = emptyList(),
    )

    private fun state(snapshot: SessionSnapshot, holder: MobileHolder? = null) = WorkspaceState(
        phase = ConnectionPhase.CONNECTED, generation = 5L,
        windows = mapOf("session-a" to WindowState(snapshot, 5L, holder = holder)),
    )

    private fun WorkspaceState.listed(request: Long, state: MobileSessionState?) = copy(
        sessions = listOfNotNull(state?.let { MobileSession("session-a", null, it, 1U, "", null) }),
        sessionSummariesGeneration = 5L, sessionSummariesRequest = request,
    )

    @Test
    fun aTurnEndsOnlyAfterItWasSeen() {
        val awaited = AwaitedTurn(4L)
        assertEquals(awaited, awaited.observe(state(snapshot()), "session-a"))
        val seen = awaited.observe(state(snapshot(turn = "t")), "session-a")
        assertEquals(awaited.copy(seen = true), seen)
        assertNull(seen?.observe(state(snapshot()), "session-a"))
    }

    @Test
    fun aLostConnectionIsNoEnd() {
        val seen = AwaitedTurn(4L, seen = true)
        assertEquals(seen, seen.observe(state(snapshot(online = false)), "session-a"))
        assertEquals(seen, seen.observe(state(snapshot()).copy(phase = ConnectionPhase.RECONNECTING), "session-a"))
        assertEquals(seen, seen.observe(state(snapshot()).copy(generation = 6L), "session-a"))
        assertEquals(seen, seen.observe(WorkspaceState(), "session-a"))
    }

    @Test
    fun aListRequestedLaterEndsATurnThatNeverStarted() {
        val awaited = AwaitedTurn(4L)
        val idle = state(snapshot())
        assertEquals(awaited, awaited.observe(idle.listed(4L, MobileSessionState.IDLE), "session-a"))
        assertEquals(awaited, awaited.observe(idle.listed(5L, MobileSessionState.RUNNING), "session-a"))
        assertEquals(awaited, awaited.observe(idle.listed(5L, MobileSessionState.QUEUED), "session-a"))
        assertNull(awaited.observe(idle.listed(5L, MobileSessionState.IDLE), "session-a"))
        assertNull(awaited.observe(idle.listed(5L, MobileSessionState.FAILED), "session-a"))
        assertNull(awaited.observe(idle.listed(5L, null), "session-a"))
        val old = idle.listed(5L, MobileSessionState.IDLE).copy(sessionSummariesGeneration = 4L)
        assertEquals(awaited, awaited.observe(old, "session-a"))
    }

    @Test
    fun imagesWaitForTheirAnswerOrRefusal() {
        val sent = SentImageMessage("Look", "Look", listOf(image()), 1, "request", head, null)
        val awaited = AwaitedTurn(4L, seen = true, images = sent)
        val prompt = TranscriptEntry(
            "new-user", TranscriptKind.USER, "Look", null, emptyList(), UserTranscriptPresentation("Look", 1u),
        )
        val refusal = TranscriptEntry("notice", TranscriptKind.ERROR, RejectedImagesNotice, null, emptyList(), null)
        val answer = TranscriptEntry("answer", TranscriptKind.ASSISTANT, "Done", null, emptyList(), null)

        val open = state(snapshot(rows = listOf(prompt), at = later))
        assertEquals(awaited, awaited.observe(open, "session-a"))
        val refused = state(snapshot(rows = listOf(prompt, refusal), at = later))
        assertNull(awaited.observe(refused, "session-a"))
        assertTrue(awaited.imagesRefused(refused, "session-a"))
        val answered = state(snapshot(rows = listOf(prompt, answer), at = later))
        assertNull(awaited.observe(answered, "session-a"))
        assertFalse(awaited.imagesRefused(answered, "session-a"))
        assertNull(awaited.observe(open.listed(5L, MobileSessionState.IDLE), "session-a"))
        // A refusal that is not visible yet must not be passed over.
        val offline = state(snapshot(online = false)).listed(5L, MobileSessionState.IDLE)
        assertEquals(awaited, awaited.observe(offline, "session-a"))
    }

    @Test
    fun onlyAFreeChatTakesTheNextMessage() {
        fun holder(kind: MobileHolderKind) = MobileHolder(kind = kind, since = "2026-11-22T10:00:00Z")
        val approval = MobileApproval(
            id = "approval", summary = "Run", risk = ApprovalRisk.LOW, requestedAt = "", timeoutAt = "",
            decisions = listOf(ApprovalDecision.APPROVED_ONCE), isQuestion = false, questions = emptyList(), details = null,
        )
        val free = state(snapshot())
        assertEquals(head, free.followUpHead("session-a"))
        assertNull(free.followUpHead("session-b"))
        // The release of the last turn got lost, and the list has no row for this chat.
        assertEquals(head, state(snapshot(), holder(MobileHolderKind.GATEWAY)).followUpHead("session-a"))
        for (kind in listOf(MobileHolderKind.TUI, MobileHolderKind.JOB, MobileHolderKind.UNKNOWN)) {
            assertNull(state(snapshot(), holder(kind)).followUpHead("session-a"))
        }
        assertNull(state(snapshot(turn = "t")).followUpHead("session-a"))
        assertNull(state(snapshot(approvals = listOf(approval))).followUpHead("session-a"))
        assertNull(state(snapshot(canSubmit = false)).followUpHead("session-a"))
        assertNull(state(snapshot(online = false)).followUpHead("session-a"))
        assertNull(state(snapshot(at = null)).followUpHead("session-a"))
        assertNull(free.copy(stopping = true).followUpHead("session-a"))
        assertNull(free.copy(generation = 6L).followUpHead("session-a"))
        assertNull(free.copy(
            pendingActions = setOf(SessionAction("session-a", SessionActionKind.Send)),
        ).followUpHead("session-a"))
        assertNotNull(free.copy(
            pendingActions = setOf(SessionAction("session-b", SessionActionKind.Send)),
        ).followUpHead("session-a"))
    }
}
