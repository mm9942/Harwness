package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Assert.assertNull
import org.junit.Test
import uniffi.harw_mobile_ffi.ApprovalDecision
import uniffi.harw_mobile_ffi.ApprovalRisk
import uniffi.harw_mobile_ffi.MobileApproval
import uniffi.harw_mobile_ffi.MobileApprovalQuestion
import uniffi.harw_mobile_ffi.MobileApprovalQuestionOption
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.MobileContextCompaction
import uniffi.harw_mobile_ffi.MobileContextRound
import uniffi.harw_mobile_ffi.MobileTurnContext
import uniffi.harw_mobile_ffi.MobileRequestRole
import uniffi.harw_mobile_ffi.MobileRequestMode
import uniffi.harw_mobile_ffi.MobileSessionPlanUpdate
import uniffi.harw_mobile_ffi.SessionCursor
import uniffi.harw_mobile_ffi.SessionSnapshot

class SessionContextUsageTest {
    @Test
    fun redactedRequestModesAndRolesUseClosedLocalizedVocabularies() {
        assertEquals(MobileRequestMode.entries.size, MobileRequestMode.entries.map { it.contextMode() }.distinct().size)
        assertEquals(MobileRequestRole.entries.size, MobileRequestRole.entries.map { it.contextRole() }.distinct().size)
        assertEquals(R.string.usage_role_assistant, MobileRequestRole.ASSISTANT.contextRole())
        assertEquals(R.string.usage_mode_work, MobileRequestMode.WORK.contextMode())
    }

    private val context = MobileTurnContext(
        turnId = "turn-a",
        round = MobileContextRound(
            usedTokens = null, windowTokens = 4096uL, estimatedNextTokens = null,
            thresholdTokens = null, reserveTokens = 128uL, historyItemsDropped = 0u,
            diagnostics = null,
        ),
        compaction = null,
    )

    private val snapshot = SessionSnapshot(
            approvalVisit = "attachment-1",
        sessionId = "session-a", head = null, online = true, canSubmit = true,
        canApprove = false, canInterrupt = false, runningTurnId = "turn-a",
        lastTurnInterrupted = false, turnContext = context, transcript = emptyList(),
        liveText = null, liveReasoning = null, approvals = emptyList(), lastFailure = null,
        lastSyncMillis = null, detail = null, agents = emptyList(), jobs = emptyList(),
        reasoning = emptyList(), finished = emptyList(),
    )
    private val window = WindowState(snapshot = snapshot, generation = 5L)
    private val state = WorkspaceState(
        phase = ConnectionPhase.CONNECTED,
        generation = 5L,
        windows = mapOf("session-a" to window),
    )

    private fun withWindow(replacement: WindowState) =
        state.copy(windows = mapOf("session-a" to replacement))

    @Test
    fun explicitBoardReadIsTiedToTheExactDisplayedSessionAndWorkspace() {
        val head = SessionCursor(generation = 1u, durable = 2uL, live = 3u)
        val current = snapshot.copy(head = head)
        val live = window.copy(snapshot = current)
        val source = withWindow(live).copy(local = true, overviewLink = "link-a")
        val target = requireNotNull(SessionBoardTarget.capture(source, "session-a", "project-a"))
        assertTrue(target.current(source))
        assertFalse(target.current(source.copy(overviewLink = "link-b")))
        assertFalse(target.current(source.copy(sessionResetEpoch = 1L)))
        assertFalse(target.current(source.copy(generation = 6L)))
        assertFalse(target.current(source.invalidated()))
        assertFalse(target == SessionBoardTarget.capture(source, "session-a", "project-b"))
        fun accepts(next: WindowState) = target.current(source.copy(windows = mapOf("session-a" to next)))
        assertFalse(accepts(live.copy(snapshot = current.copy(approvalVisit = "new-attachment"))))
        assertFalse(accepts(live.copy(snapshot = current.copy(head = head.copy(live = 4u)))))
        assertFalse(accepts(live.copy(snapshot = current.copy(sessionId = "foreign"))))
        assertFalse(accepts(live.copy(snapshot = current.copy(online = false))))
        assertFalse(accepts(live.copy(answerReloadPending = true)))
        assertFalse(accepts(live.copy(preserveAnswerWhileReloading = true)))
    }

    @Test
    fun boardExpiryUsesBothClocksAndNeverGrantsAFreshMinuteOnDelivery() {
        assertEquals(500L, sessionBoardLifetime(10_000, 70_000, 69_500, 140))
        assertEquals(100L, sessionBoardLifetime(10_000, 70_000, 10_000, 59_900))
        assertEquals(0L, sessionBoardLifetime(10_000, 70_000, 70_000, 30))
        assertEquals(0L, sessionBoardLifetime(10_000, 70_001, 10_000, 0))
        assertEquals(0L, sessionBoardLifetime(10_000, 70_000, 9_999, 25))
        assertEquals(0L, sessionBoardLifetime(10_000, 70_000, 10_000, 60_000))
    }

    @Test
    fun sessionPlansRequireThisOnlineWindowAndAnObservedCursor() {
        val head = SessionCursor(generation = 4u, durable = 17uL, live = 9u)
        val root = MobileSessionPlanUpdate(
            sessionId = "session-a", agent = null, cursor = head,
            planId = "plan-a", revision = 6uL, summary = "edit",
        )
        val child = root.copy(agent = "worker", cursor = head.copy(durable = 16uL, live = 99u))
        val current = snapshot.copy(head = head, planUpdates = listOf(
            root, child, root.copy(sessionId = "session-b"),
            root.copy(cursor = head.copy(generation = 3u)),
            root.copy(cursor = head.copy(durable = 18uL)),
            root.copy(cursor = head.copy(live = 10u)),
        ))
        val live = window.copy(snapshot = current)
        fun shown(view: WindowState) = currentSessionPlanUpdates(withWindow(view), "session-a")
        assertEquals(listOf(root, child), shown(live))
        assertTrue(shown(live.copy(generation = 4L)).isEmpty())
        assertTrue(shown(live.copy(answerReloadPending = true)).isEmpty())
        assertTrue(shown(live.copy(preserveAnswerWhileReloading = true)).isEmpty())
        assertTrue(shown(live.copy(snapshot = current.copy(sessionId = "session-b"))).isEmpty())
        assertTrue(shown(live.copy(snapshot = current.copy(head = null))).isEmpty())
        assertTrue(shown(live.copy(snapshot = current.copy(online = false))).isEmpty())
        assertTrue(currentSessionPlanUpdates(withWindow(live).invalidated(), "session-a").isEmpty())
    }

    @Test
    fun rejectsOldSourceWrongSessionAndPreviousTurn() {
        assertEquals(context, currentTurnContext(state, "session-a"))
        assertNull(currentTurnContext(state.copy(generation = 6L), "session-a"))
        assertNull(currentTurnContext(state.invalidated(), "session-a"))
        assertNull(currentTurnContext(state, "other"))
        assertNull(currentTurnContext(withWindow(window.copy(snapshot = snapshot.copy(sessionId = "other"))), "session-a"))
        assertNull(currentTurnContext(withWindow(window.copy(snapshot = snapshot.copy(runningTurnId = "turn-b"))), "session-a"))
    }

    @Test
    fun neverShowsStaleAnswerSnapshotDuringReloadAndSupportsIdleCurrentTurn() {
        assertNull(currentTurnContext(withWindow(window.copy(answerReloadPending = true)), "session-a"))
        assertNull(currentTurnContext(withWindow(window.copy(snapshot = snapshot.copy(online = false))), "session-a"))
        assertEquals(context, currentTurnContext(withWindow(window.copy(snapshot = snapshot.copy(runningTurnId = null))), "session-a"))
    }

    @Test
    fun approvalControlsUseExactLocalizedNoticesAndOnlyTheRefreshPreservesLiveText() {
        assertEquals(R.string.chat_approval_unbound, chatApprovalNotice(UnboundApprovalNotice)?.message)
        assertEquals(R.string.chat_approval_replay_incomplete, chatApprovalNotice(ApprovalReplayIncompleteNotice)?.message)
        assertEquals(R.string.chat_approval_reloading, chatApprovalNotice(ApprovalReplayReloadingNotice)?.message)
        assertNull(chatApprovalNotice(null))
        assertNull(chatApprovalNotice("Failure: $UnboundApprovalNotice"))
        assertNull(chatApprovalNotice("$ApprovalReplayIncompleteNotice More details"))
        assertTrue(isAnswerReplayPending(ApprovalReplayReloadingNotice))
        assertFalse(isAnswerReplayPending(ApprovalReplayIncompleteNotice))
        assertFalse(isAnswerReplayPending(UnboundApprovalNotice))
    }

    @Test
    fun onlyAnIncompleteActiveReviewDirectsTheUserBackToReloadInChat() {
        assertNull(approvalReviewStatus(null, active = true))
        assertNull(approvalReviewStatus(ChatApprovalNotice.Unbound, active = true))
        assertEquals(R.string.chat_approval_reload_in_chat, approvalReviewStatus(ChatApprovalNotice.Incomplete, true))
        assertEquals(R.string.chat_approval_action_checking, approvalReviewStatus(ChatApprovalNotice.Incomplete, false))
        assertEquals(R.string.chat_approval_reloading, approvalReviewStatus(ChatApprovalNotice.Reloading, false))
    }

    @Test
    fun approvalRosterRetryRequiresTheCurrentIdleAttachment() {
        val incomplete = withWindow(window.copy(snapshot = snapshot.copy(detail = ApprovalReplayIncompleteNotice)))
        assertTrue(incomplete.canRetryApprovalReplay("session-a", 5L))
        assertFalse(incomplete.canRetryApprovalReplay("session-a", 4L))
        assertFalse(incomplete.canRetryApprovalReplay("other", 5L))
        val action = SessionAction("session-a", SessionActionKind.Decide)
        assertFalse(incomplete.copy(pendingActions = setOf(action)).canRetryApprovalReplay("session-a", 5L))
        assertFalse(state.canRetryApprovalReplay("session-a", 5L))
    }

    @Test
    fun currentApprovalRequiresTheExactReadyRequestAndCompleteRoster() {
        val request = MobileApproval(
            id = "approval-a", summary = "Reviewed request", risk = ApprovalRisk.LOW,
            requestedAt = "2026-01-01T00:00:00Z", timeoutAt = "2027-01-01T00:00:00Z",
            decisions = listOf(ApprovalDecision.APPROVED_ONCE),
            isQuestion = false, questions = emptyList(), details = null,
        )
        val ready = snapshot.copy(canApprove = true, approvals = listOf(request))
        val source = withWindow(window.copy(snapshot = ready))
        assertEquals(request, source.currentApproval("session-a", 5L, request.id))
        assertNull(source.currentApproval("session-a", 4L, request.id))
        val incomplete = withWindow(window.copy(snapshot = ready.copy(detail = ApprovalReplayIncompleteNotice)))
        assertNull(incomplete.currentApproval("session-a", 5L, request.id))

        val legacy = withWindow(window.copy(snapshot = ready.copy(detail = UnboundApprovalNotice)))
        assertEquals(request, legacy.currentApproval("session-a", 5L, request.id))
        assertFalse(legacy.canRetryApprovalReplay("session-a", 5L))
        val denied = withWindow(window.copy(snapshot = ready.copy(detail = UnboundApprovalNotice, canApprove = false)))
        assertNull(denied.currentApproval("session-a", 5L, request.id))
        val refreshing = withWindow(window.copy(snapshot = ready.copy(detail = ApprovalReplayReloadingNotice, online = false)))
        assertNull(refreshing.currentApproval("session-a", 5L, request.id))
        assertFalse(refreshing.canRetryApprovalReplay("session-a", 5L))
    }

    @Test
    fun returningToChatAfterDetachFinishedWithoutAnObserverRestoresApprovalActions() {
        val question = MobileApproval(
            id = "question", summary = "Choose", risk = ApprovalRisk.LOW,
            requestedAt = "2026-01-01T00:00:00Z", timeoutAt = "2027-01-01T00:00:00Z",
            decisions = listOf(ApprovalDecision.APPROVED_ONCE, ApprovalDecision.REJECTED),
            isQuestion = true, questions = listOf(MobileApprovalQuestion(
                question = "Which report?", header = null, multiSelect = false,
                options = listOf(MobileApprovalQuestionOption(label = "Daily", description = null)),
            )), details = null,
        )
        assertEquals(question, currentReviewRequest(question, listOf(question.copy())))
        val replaced = question.copy(summary = "Different question")
        assertNull(currentReviewRequest(question, listOf(replaced)))
        assertNull(currentReviewRequest(question, listOf(question, replaced)))
        assertNull(currentReviewRequest(null, listOf(question)))
        val observer = snapshot.copy(canApprove = false, approvals = listOf(question))
        assertEquals(question, currentReviewRequest(question, observer.approvals))
        assertNull(withWindow(window.copy(snapshot = observer)).currentApproval("session-a", 5L, question.id))
        val ready = snapshot.copy(canApprove = true, approvals = listOf(question), approvalVisit = "attachment-2")
        val ambiguous = ready.copy(approvals = listOf(question, replaced))
        assertNull(withWindow(window.copy(snapshot = ambiguous)).currentApproval("session-a", 5L, question.id))
        // The last observer left during reload. Its window survived the configuration change.
        val retained = window.copy(
            snapshot = snapshot.copy(detail = ApprovalReplayIncompleteNotice, liveText = "Prior answer"),
            generation = null, answerReloadPending = true, preserveAnswerWhileReloading = true,
        )
        val replay = retained.withCurrentAttachment(
            ready.copy(online = false, detail = ApprovalReplayReloadingNotice), 5L, null,
        )
        assertEquals("Prior answer", replay.snapshot?.liveText)
        assertNull(replay.generation)
        assertEquals(false, replay.snapshot?.canApprove)
        assertNull(withWindow(replay).currentApproval("session-a", 5L, question.id))
        assertFalse(withWindow(replay).canRetryApprovalReplay("session-a", 5L))

        val incomplete = withWindow(retained.withCurrentAttachment(
            ready.copy(detail = ApprovalReplayIncompleteNotice), 5L, null,
        ))
        assertTrue(incomplete.canRetryApprovalReplay("session-a", 5L))
        assertNull(incomplete.currentApproval("session-a", 5L, question.id))
        val denied = withWindow(retained.withCurrentAttachment(ready.copy(canApprove = false), 5L, null))
        assertNull(denied.currentApproval("session-a", 5L, question.id))

        val restored = withWindow(replay.withCurrentAttachment(ready, 5L, null))
        assertEquals("attachment-2", restored.windows["session-a"]?.snapshot?.approvalVisit)
        assertEquals(question, restored.currentApproval("session-a", 5L, question.id))
        assertNull(restored.currentApproval("session-a", 4L, question.id))
        assertFalse(restored.canRetryApprovalReplay("session-a", 5L))
    }

    @Test
    fun onlyOffersAReplyForAnAvailableQuestionFormOnTheCurrentAttachment() {
        val skip = MobileApproval(
            id = "question", summary = "Choose", risk = ApprovalRisk.LOW,
            requestedAt = "2026-01-01T00:00:00Z", timeoutAt = "2027-01-01T00:00:00Z",
            decisions = listOf(ApprovalDecision.REJECTED),
            isQuestion = true, questions = emptyList(), details = null,
        )
        val options = listOf("Daily", "Weekly").map { MobileApprovalQuestionOption(label = it, description = null) }
        val form = skip.copy(questions = listOf(MobileApprovalQuestion(
            question = "Which report?", header = null, multiSelect = false, options = options,
        )))
        val reply = form.copy(decisions = listOf(ApprovalDecision.APPROVED_ONCE, ApprovalDecision.REJECTED))
        fun action(request: MobileApproval, allowed: Boolean = true) = approvalStripAction(listOf(request), allowed)
        assertEquals(R.string.chat_approval_action_skip_only, action(skip))
        assertEquals(R.string.chat_approval_action_skip_only, action(form))
        assertEquals(R.string.chat_approval_action_view, action(skip.copy(decisions = emptyList())))
        assertEquals(R.string.chat_approval_action_view, action(reply, allowed = false))
        assertEquals(R.string.chat_question_reply, action(reply))
        assertEquals(R.string.chat_approval_open_list, approvalStripAction(listOf(skip, reply.copy(id = "other")), false))
    }

    @Test
    fun questionDraftUsesReviewedOptionsAndBindsSubmissionToItsVisit() {
        val form = listOf(MobileApprovalQuestion(
            question = "Which file?", header = null, multiSelect = false,
            options = listOf(MobileApprovalQuestionOption(label = "Report", description = null)),
        ))
        val draft = QuestionDraft()
        assertNull(draft.answersFor(form))
        draft.selectOption(0, "Unlisted", multiSelect = false)
        assertNull(draft.answersFor(form))
        draft.selectOption(0, "Report", multiSelect = false)
        val answers = draft.answersFor(form)
        assertEquals(listOf(BoundQuestionAnswer("Which file?", listOf("Report"), null)), answers)

        val review = ApprovalReview<List<BoundQuestionAnswer>>()
        review.recordDrawn("attachment-1", answers)
        assertNull(review.confirm("attachment-2", answers))
        draft.editOther(0, "Another file", multiSelect = false)
        assertNull(review.confirm("attachment-1", draft.answersFor(form)))
        assertEquals(answers, review.confirm("attachment-1", answers))
        assertNull(review.confirm("attachment-1", answers))
    }

    @Test
    fun fillPercentUsesTheLastRequestAndALaterCompaction() {
        val round = requireNotNull(context.round)
        fun fill(
            used: ULong?, next: ULong? = null, size: ULong? = 100_000uL,
            compaction: MobileContextCompaction? = null, fallback: Long? = null,
        ) = contextFillPercent(
            context.copy(
                round = round.copy(usedTokens = used, estimatedNextTokens = next, windowTokens = size),
                compaction = compaction,
            ),
            fallback,
        )
        fun compacted(before: ULong?, after: ULong?, latest: Boolean = true) = MobileContextCompaction(
            itemsBefore = 9u, itemsAfter = 3u, tokensBefore = before, tokensAfter = after,
            summarized = true, elidedResults = 0u, latest = latest,
        )
        assertEquals(62, fill(62_000uL))
        assertEquals(0, fill(0uL))
        assertEquals(40, fill(null, next = 40_000uL))
        assertEquals(100, fill(ULong.MAX_VALUE))
        assertEquals(31, fill(62_000uL, size = null, fallback = 200_000L))
        // 62,000 used, of which 50,000 were history that shrank to 10,000.
        assertEquals(22, fill(62_000uL, compaction = compacted(50_000uL, 10_000uL)))
        assertEquals(10, fill(40_000uL, compaction = compacted(50_000uL, 10_000uL)))
        assertEquals(62, fill(62_000uL, compaction = compacted(50_000uL, 10_000uL, latest = false)))
        assertEquals(62, fill(62_000uL, compaction = compacted(null, null, latest = false)))
        assertEquals(100, fill(ULong.MAX_VALUE, compaction = compacted(0uL, ULong.MAX_VALUE)))

        assertNull(fill(null))
        assertNull(fill(62_000uL, size = null))
        assertNull(fill(62_000uL, size = 0uL))
        assertNull(fill(62_000uL, size = null, fallback = 0L))
        assertNull(fill(62_000uL, compaction = compacted(null, 10_000uL)))
        assertNull(fill(62_000uL, compaction = compacted(50_000uL, null)))
        assertNull(contextFillPercent(null, 100_000L))
        assertNull(contextFillPercent(context.copy(round = null), 100_000L))
    }

    @Test
    fun aCompactionWithoutAKnownTurnIsShownOnlyWhileIdle() {
        val manual = context.copy(turnId = "")
        fun shown(running: String?) = currentTurnContext(
            withWindow(window.copy(snapshot = snapshot.copy(turnContext = manual, runningTurnId = running))), "session-a",
        )
        assertEquals(manual, shown(null))
        assertNull(shown("turn-a"))
    }

    @Test
    fun nullAndObservedZeroHaveDifferentLabels() {
        assertEquals("unbekannt", contextCounter(null, "unbekannt"))
        assertEquals("0", contextCounter(0uL, "unbekannt"))
    }
}
