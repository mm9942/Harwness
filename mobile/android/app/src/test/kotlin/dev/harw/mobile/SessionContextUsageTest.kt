package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.MobileContextRound
import uniffi.harw_mobile_ffi.MobileTurnContext
import uniffi.harw_mobile_ffi.SessionSnapshot

class SessionContextUsageTest {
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
    fun nullAndObservedZeroHaveDifferentLabels() {
        assertEquals("unbekannt", contextCounter(null, "unbekannt"))
        assertEquals("0", contextCounter(0uL, "unbekannt"))
    }
}
