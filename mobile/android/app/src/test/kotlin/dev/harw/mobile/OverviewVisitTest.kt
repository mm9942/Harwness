package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.OverviewAgent
import uniffi.harw_mobile_ffi.ServerProfile

class OverviewVisitTest {
    private val profile = ServerProfile(1u, "Office", "127.0.0.1:7410", "office", "abcd")
    private val state = WorkspaceState(
        profile = profile, deviceNodeId = "phone-A", generation = 7L, setupPending = false,
        phase = ConnectionPhase.CONNECTED, overviewLink = "one",
    )

    @Test fun projectAliasesAndDismissedSuggestionsHaveNoSharedCloudFallback() {
        val scope = state.projectPreferenceScope()
        assertNotNull(scope)
        assertNotEquals("cloud", scope)
        assertNotEquals(scope, state.copy(deviceNodeId = "phone-B").projectPreferenceScope())
        assertNotEquals(scope, state.copy(profile = profile.copy(serverNodeId = "other")).projectPreferenceScope())
        assertNull(state.copy(deviceNodeId = null).projectPreferenceScope())
        assertEquals("local", state.copy(local = true, profile = null).projectPreferenceScope())
    }

    @Test fun overviewRowsAreWithdrawnOnEveryHostChangeIncludingRapidReconnects() {
        val original = state.overviewVisit()
        assertNotNull(original)
        for (next in listOf(
            state.copy(local = true, profile = null), state.copy(profile = profile.copy(onion = "new.onion")),
            state.copy(sessionResetEpoch = 1L), state.copy(deviceNodeId = "phone-B"),
            state.copy(generation = 8L), state.copy(overviewLink = "replacement"),
        )) {
            assertNotNull(next.overviewVisit())
            assertNotEquals(original, next.overviewVisit())
        }
        assertNull(state.copy(overviewLink = null).overviewVisit())
        assertNull(state.copy(stopping = true).overviewVisit())
        assertNull(state.copy(setupPending = true).overviewVisit())
        assertNull(state.invalidated().overviewVisit())
    }

    @Test fun stopNeedsAnUnambiguousRowFromTheSameSessionAndAttempt() {
        val row = OverviewAgent("same", "alice", null, "writer", null, "running", null, 2uL, 3u, true)
        assertTrue(row.sameRunningAgent(row.copy(toolCalls = 4u)))
        assertFalse(row.sameRunningAgent(row.copy(sessionId = "bob")))
        assertFalse(row.sameRunningAgent(row.copy(startedMs = 3uL)))
        assertFalse(row.sameRunningAgent(row.copy(canStop = false)))
        assertFalse(row.sameRunningAgent(row.copy(state = "waiting")))
        assertFalse(row.sameRunningAgent(row.copy(role = "reader")))
        assertNull(listOf(row, row).singleOrNull(row::sameRunningAgent))
    }
}
