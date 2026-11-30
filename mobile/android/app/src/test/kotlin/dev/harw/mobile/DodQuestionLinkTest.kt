package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class DodQuestionLinkTest {
    private val source = DodSourceScope("profile", "phone")
    private val scope = DodAlertScope(source, 1, 10uL)

    @Test
    fun missingMalformedOldProcessAndOutdatedLinkTokensHaveNoRoute() {
        assertNull(notificationDodRoute(null, true, scope, "process"))
        assertNull(notificationDodRoute("untrusted", true, scope, "process"))
        assertNull(notificationDodRoute(scope.token("old"), true, scope, "process"))
        assertNull(notificationDodRoute(scope.token("process"), true, scope.copy(link = 11uL), "process"))
        assertNull(notificationDodRoute(scope.token("process"), true, scope.copy(source = source.copy(device = "other")), "process"))
    }

    @Test
    fun eachCurrentTapOpensInboxAndRemainsBoundToItsScope() {
        val first = requireNotNull(notificationDodRoute(scope.token("process"), true, scope, "process"))
        val second = requireNotNull(notificationDodRoute(scope.token("process"), true, scope, "process"))
        assertEquals(scope, first.scope)
        assertTrue(second.inbox)
        assertNotEquals(first.visit, second.visit)
        assertFalse(second.current(scope.copy(generation = 2)))
        assertFalse(second.current(null))
    }
}
