package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileSession
import uniffi.harw_mobile_ffi.MobileSessionState

class AlertNavigationTest {
    @Test
    fun onlyCurrentOneUseObservationCanBeConsumedInItsOwningProcess() {
        val links = AlertNavigation<String, String>("fixture", 2)
        val first = links.issue("same", "sensitive-title")
        val second = links.issue("same", "other-sensitive-title")
        assertFalse("sensitive" in first)
        assertFalse("same" in first)
        assertNotEquals(first, second)
        assertNull(links.consume(first))
        assertNull(links.consume(null))
        assertNull(links.consume("$second?override=1"))
        assertNull(AlertNavigation<String, String>("fixture", 2).consume(second))
        assertTrue(links.owns("same", "other-sensitive-title"))
        assertEquals("other-sensitive-title", links.consume(second))
        assertFalse(links.owns("same", "other-sensitive-title"))
        assertNull(links.consume(second))
        val withdrawn = links.issue("scope", "read")
        links.withdraw("scope")
        assertNull(links.consume(withdrawn))
        val old = links.issue("one", "read")
        links.issue("two", "read")
        links.issue("three", "read")
        assertNull(links.consume(old))
    }

    @Test
    fun approvalTapNeedsSameGenerationUniqueSessionAndStillWaitingVersion() {
        val scope = SessionHomeScope(SessionHomeBackend.Cloud, "authorized")
        val target = SessionAlertTarget(SessionHomeId(scope, "session"), SessionAlertKind.Approval)
        val row = MobileSession("session", null, MobileSessionState.WAITING_FOR_APPROVAL, 0u, "original", null)
        val current = SessionAlertDirectory(scope, 3, listOf(row))
        val visit = requireNotNull(current.visit(target))
        assertTrue(visit.current(current))
        assertFalse(visit.current(null))
        assertFalse(visit.current(current.copy(generation = 4)))
        assertFalse(visit.current(current.copy(scope = scope.copy(backend = SessionHomeBackend.Local))))
        assertFalse(visit.current(current.copy(scope = scope.copy(profileId = "other"))))
        assertFalse(visit.current(current.copy(sessions = listOf(row, row))))
        val later = current.copy(sessions = listOf(row.copy(updatedAt = "later")))
        assertFalse(visit.current(later))
        assertEquals(later.visit(target), visit.replacement(later))
        assertNull(visit.replacement(later.copy(generation = 4)))
        assertNull(visit.replacement(current))
        assertFalse(visit.current(current.copy(sessions = listOf(row.copy(state = MobileSessionState.IDLE)))))
        assertNull(current.visit(target.copy(kind = SessionAlertKind.TurnEnd)))
    }
}
