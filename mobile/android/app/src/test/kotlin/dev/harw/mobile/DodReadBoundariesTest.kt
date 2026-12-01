package dev.harw.mobile

import org.junit.Assert.*
import org.junit.Test

class DodReadBoundariesTest {
    @Test fun delayedResultCannotEnterAnotherPageVisitOrSource() {
        val first = DodReadFence("source-a")
        assertTrue(first.accepts(first, "source-a", true))
        assertFalse(first.accepts(DodReadFence("source-a"), "source-a", true))
        assertFalse(first.accepts(first, "source-b", true))
        assertFalse(first.accepts(first, "source-a", false))
    }

    @Test fun historyContinuationRequiresProgressAndStopsAtABoundedEnd() {
        val old = DodHistoryCursor("export-a", 4uL)
        val next = DodHistoryCursor("export-a", 6uL)
        assertEquals(next, dodHistoryContinuation(old, next, true, 2))
        assertNull(dodHistoryContinuation(old, old, true, 2))
        assertNull(dodHistoryContinuation(next, old, true, 2))
        assertNull(dodHistoryContinuation(old, next, true, 0))
        assertNull(dodHistoryContinuation(old, next, false, 2))
        assertEquals(DodHistoryCursor("new-export", 1uL),
            dodHistoryContinuation(old, DodHistoryCursor("new-export", 1uL), true, 1))
    }

    @Test fun differentRecipientAndReopenedOccurrenceDoNotEraseAnUnresolvedFence() {
        val records = listOf(
            DodPendingRecord("source-a", "actor-a", "request-a", "occurrence-a", "payload-a"),
            DodPendingRecord("source-a", "actor-b", "request-b", "occurrence-a", "payload-b"),
            DodPendingRecord("source-b", "actor-a", "request-c", "occurrence-a", "payload-c"),
        )
        assertEquals(listOf("request-a"), dodPendingFor(records, "source-a", "actor-a").map { it.requestId })
        assertFalse(dodAnswerAdmissible(records, "source-a", "actor-a", "occurrence-a", "another-request"))
        assertFalse(dodAnswerAdmissible(records, "source-a", "actor-a", "next-revision", "request-a"))
        assertTrue(dodAnswerAdmissible(records, "source-a", "actor-a", "next-revision", "another-request"))
        assertTrue(dodAnswerAdmissible(records, "source-a", "actor-c", "occurrence-a", "another-request"))
    }
}
