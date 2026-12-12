package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Test

class DodJournalTrackerTest {
    private fun frame(head: ULong, next: ULong = head, events: List<DodJournalEvent> = emptyList(),
        epoch: String = "one", current: Boolean = true, gap: Boolean = false, more: Boolean = false) =
        DodJournalFrame(epoch, current, head, next, gap, more, events)

    @Test fun initialHistoryDoesNotAlert() {
        val tracker = DodJournalTracker()
        assertEquals(DodJournalUpdate(), tracker.update(frame(5uL, events = listOf(DodJournalEvent(5uL, true)))))
        assertEquals(DodJournalPosition("one", 5uL), tracker.cursor)
    }

    @Test fun pagesAdvanceWithoutSkipping() {
        val tracker = DodJournalTracker()
        tracker.update(frame(0uL))
        assertEquals(DodJournalUpdate(setOf(DodJournalNotice.Starved), true), tracker.update(
            frame(2uL, 1uL, listOf(DodJournalEvent(1uL, true)), more = true)))
        assertEquals(DodJournalPosition("one", 1uL), tracker.cursor)
        assertEquals(DodJournalUpdate(), tracker.update(frame(2uL, events = listOf(DodJournalEvent(2uL, false)))))
        assertEquals(DodJournalPosition("one", 2uL), tracker.cursor)
    }

    @Test fun gapsResetWithoutHistoricalAlerts() {
        val tracker = DodJournalTracker()
        tracker.update(frame(1uL))
        assertEquals(DodJournalUpdate(setOf(DodJournalNotice.Gap)), tracker.update(
            frame(100uL, events = listOf(DodJournalEvent(100uL, true)), gap = true)))
        assertEquals(DodJournalPosition("one", 100uL), tracker.cursor)
    }

    @Test fun stalePageCannotAdvance() {
        val tracker = DodJournalTracker()
        tracker.update(frame(1uL))
        assertEquals(DodJournalUpdate(), tracker.update(frame(2uL, current = false)))
        assertEquals(DodJournalPosition("one", 1uL), tracker.cursor)
    }

    @Test fun epochChangeOrBrokenSequenceIsVisible() {
        val tracker = DodJournalTracker()
        tracker.update(frame(1uL))
        assertEquals(DodJournalUpdate(setOf(DodJournalNotice.Gap)), tracker.update(frame(0uL, epoch = "two")))
        assertEquals(DodJournalUpdate(setOf(DodJournalNotice.Gap)), tracker.update(
            frame(3uL, events = listOf(DodJournalEvent(3uL, true)), epoch = "two")))
    }

    @Test fun newSourceGapAndCapacityLossAreIndependentOfJournalCursor() {
        val tracker = DodJournalTracker()
        tracker.update(frame(0uL))
        val sourceGap = DodJournalEvent(1uL, starved = false, sourceGap = true)
        assertEquals(DodJournalUpdate(setOf(DodJournalNotice.SourceGap)), tracker.update(
            frame(1uL, events = listOf(sourceGap))))
        assertEquals(DodJournalUpdate(), tracker.update(frame(1uL)))
    }

    @Test fun newlyOpenedQuestionBeyondFirstQuestionPageIsObservable() {
        val tracker = DodJournalTracker()
        val historical = DodJournalEvent(1uL, starved = false, questionOpened = true)
        assertEquals(DodJournalUpdate(), tracker.update(frame(1uL, events = listOf(historical))))
        val opened = DodJournalEvent(2uL, starved = false, questionOpened = true)
        assertEquals(DodJournalUpdate(questionOpened = true), tracker.update(frame(2uL, events = listOf(opened))))
    }
}
