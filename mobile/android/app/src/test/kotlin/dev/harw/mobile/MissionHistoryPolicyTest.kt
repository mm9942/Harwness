package dev.harw.mobile

import org.junit.Assert.*
import org.junit.Test

class MissionHistoryPolicyTest {
    @Test fun onlyConfirmedTerminalStatesEnterClearableHistory() {
        listOf("succeeded", "failed", "stopped", "cancelled", "timed_out").forEach {
            assertTrue(it, jobInClearableHistory(it))
        }
        listOf("queued", "running", "blocked", "suspended", "detached", "unknown", "future-state", "").forEach {
            assertFalse(it, jobInClearableHistory(it))
        }
    }
}
