package dev.harw.mobile

import androidx.compose.runtime.saveable.SaverScope
import androidx.compose.ui.geometry.Offset
import java.util.UUID
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Test

class DodSwipeTest {
    private val visit = UUID.fromString("00000000-0000-0000-0000-000000000001")
    private val saverScope = object : SaverScope {
        override fun canBeSaved(value: Any) = true
    }

    private fun ready(section: DodSection) = DodSectionState(visit, section).apply { swipeReady = true }

    @Test
    fun everyTabMovesOneStepWithoutWrappingAround() {
        val table = listOf(
            Triple(DodSection.Overview, DodSwipeStep.LeaveToCloud, DodSwipeStep.Section(DodSection.Sensors)),
            Triple(DodSection.Sensors, DodSwipeStep.Section(DodSection.Overview), DodSwipeStep.Section(DodSection.Findings)),
            Triple(DodSection.Findings, DodSwipeStep.Section(DodSection.Sensors), DodSwipeStep.Section(DodSection.Incidents)),
            Triple(DodSection.Incidents, DodSwipeStep.Section(DodSection.Findings), DodSwipeStep.Section(DodSection.Decisions)),
            Triple(DodSection.Decisions, DodSwipeStep.Section(DodSection.Incidents), DodSwipeStep.Section(DodSection.Inbox)),
            Triple(DodSection.Inbox, DodSwipeStep.Section(DodSection.Decisions), DodSwipeStep.None),
        )
        assertEquals(DodSection.entries.toList(), table.map { it.first })
        for ((section, back, forward) in table) {
            assertEquals(back, dodSwipeStep(section, -1))
            assertEquals(forward, dodSwipeStep(section, 1))
            assertEquals(DodSwipeStep.None, dodSwipeStep(section, 0))
            assertEquals(DodSwipeStep.None, dodSwipeStep(section, 2))
        }
    }

    @Test
    fun aSwipeCountsFromTheThresholdInBothDirections() {
        fun offset(distance: Float) = dodSwipeOffset(distance, Offset(distance, 0f), 64f)
        assertEquals(0, offset(0f))
        assertEquals(0, offset(-63.9f))
        assertEquals(1, offset(-64f))
        assertEquals(1, offset(-200f))
        assertEquals(0, offset(63.9f))
        assertEquals(-1, offset(64f))
        assertEquals(-1, offset(200f))
    }

    @Test
    fun aMostlyVerticalMovementNeverSwitches() {
        assertEquals(0, dodSwipeOffset(-100f, Offset(-100f, 101f), 64f))
        assertEquals(0, dodSwipeOffset(100f, Offset(100f, -101f), 64f))
        assertEquals(1, dodSwipeOffset(-100f, Offset(-100f, 99f), 64f))
        assertEquals(-1, dodSwipeOffset(100f, Offset(100f, -99f), 64f))
    }

    @Test
    fun oneSwipeMovesExactlyOneTab() {
        val state = ready(DodSection.Findings)
        state.swipe(1)
        assertEquals(DodSection.Incidents, state.section)
        state.swipe(-1)
        assertEquals(DodSection.Findings, state.section)
        val last = ready(DodSection.Inbox)
        var left = 0
        last.swipe(1) { left++ }
        assertEquals(DodSection.Inbox, last.section)
        assertEquals(0, left)
    }

    @Test
    fun backFromTheOverviewLeavesOnlyWhereACallerAllowsIt() {
        val home = ready(DodSection.Overview)
        var left = 0
        home.swipe(-1) { left++ }
        assertEquals(1, left)
        assertEquals(DodSection.Overview, home.section)
        // The alert dialog and the wake screen pass no way out.
        val dialog = ready(DodSection.Overview)
        dialog.swipe(-1)
        assertEquals(DodSection.Overview, dialog.section)
    }

    @Test
    fun nothingMovesWhileTheTabsAreHiddenOrAnAnswerIsOnItsWay() {
        val state = DodSectionState(visit, DodSection.Overview)
        var left = 0
        assertFalse(state.swipeReady)
        state.swipe(-1) { left++ }
        state.swipe(1) { left++ }
        assertEquals(DodSection.Overview, state.section)
        state.swipeReady = true
        state.swipe(1) { left++ }
        assertEquals(DodSection.Sensors, state.section)
        state.swipeReady = false
        state.swipe(1) { left++ }
        state.swipe(-1) { left++ }
        assertEquals(DodSection.Sensors, state.section)
        assertEquals(0, left)
    }

    @Test
    fun aVisitStartsOnThePageOfItsLink() {
        assertEquals(DodSection.Overview, DodRoute(null, inbox = false).firstSection)
        assertEquals(DodSection.Inbox, DodRoute(null, inbox = true).firstSection)
        assertEquals(DodSection.Sensors,
            DodRoute(null, inbox = false, destination = DodAlertDestination.Coverage()).firstSection)
        for (inbox in listOf(false, true)) {
            assertEquals(DodSection.Decisions,
                DodRoute(null, inbox, destination = DodAlertDestination.Dispatch(null)).firstSection)
        }
    }

    @Test
    fun recreationKeepsTheTabOfTheSameVisitOnly() {
        val saver = dodSectionSaver(visit)
        val saved = checkNotNull(with(saver) { saverScope.save(ready(DodSection.Decisions)) })
        val restored = saver.restore(saved)
        assertNotNull(restored)
        assertEquals(visit, restored?.visit)
        assertEquals(DodSection.Decisions, restored?.section)
        assertEquals(false, restored?.swipeReady)
        assertNull(dodSectionSaver(UUID.fromString("00000000-0000-0000-0000-000000000002")).restore(saved))
        assertNull(saver.restore(listOf(visit.toString(), "Removed")))
    }
}
