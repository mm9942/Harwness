package dev.harw.mobile

import java.time.Instant
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileGoalDraftState
import uniffi.harw_mobile_ffi.MobileGoalInput
import uniffi.harw_mobile_ffi.MobileGoalPriority

class PersonalUiaOwnerPlanningTest {
    private val stored = "2031-05-06T07:08:09.123456789Z"
    private val shown = MobileGoalInput("Goal", MobileGoalPriority.HIGH, stored, listOf("one"), listOf("other"))

    @Test
    fun aDueTimeMustExistExactlyOnceAlsoInAnOffsetZone() {
        assertNull(goalInstant("2026-03-29 02:30", "Europe/Berlin"))
        assertNull(goalInstant("2026-10-25 02:30", "Europe/Berlin"))
        assertNull(goalInstant("2026-02-29 10:30", "UTC"))
        assertEquals(Instant.parse("2026-03-01T22:59:00Z"), goalInstant("2026-03-01 23:59", "GMT+01:00"))
    }

    @Test
    fun anUntouchedDueDateStaysExact() {
        val form = GoalForm("a:1", shown, "UTC")
        assertFalse(form.edited)
        form.text = "Another goal"
        assertEquals(stored, form.input()?.dueAt)
        form.dueText = ""
        assertNotNull(form.input())
        assertNull(form.input()?.dueAt)
        form.dueText = "2031-02-30 10:00"
        assertNull(form.input())
    }

    @Test
    fun onlyAnUnchangedPartMayBreakTheRules() {
        val hidden = shown.copy(statement = "a\nb")
        assertTrue(validGoalInput(hidden, hidden))
        assertFalse(validGoalInput(hidden, null))
        assertFalse(validGoalInput(shown.copy(criteria = listOf("one", "one")), null))
        assertFalse(validGoalInput(shown.copy(criteria = List(17) { "row $it" }), null))
        assertFalse(validGoalInput(shown.copy(dependsOn = List(9) { "goal-$it" }), null))
        assertFalse(validGoalInput(shown.copy(dependsOn = listOf("two words")), null))
    }

    @Test
    fun everyDraftStateHasItsOwnSentence() {
        val states = MobileGoalDraftState.entries
        assertEquals(states.size, states.map(::goalDraftStatus).distinct().size)
    }
}
