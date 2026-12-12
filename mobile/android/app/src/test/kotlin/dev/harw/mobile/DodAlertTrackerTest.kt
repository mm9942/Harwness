package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileDodCursor

class DodAlertTrackerTest {
    private val first = MobileDodCursor("instance", 1uL)
    private val second = MobileDodCursor("instance", 2uL)
    private fun frame(head: MobileDodCursor? = first, replay: DodReplayObservation? = null,
        healthy: Boolean = true, verified: Boolean = true, dropped: ULong? = 0uL) =
        DodAlertFrame(true, verified, healthy, head, false, dropped, replay)

    @Test
    fun firstAttachOnlyEstablishesBaseline() {
        val tracker = DodAlertTracker()
        assertTrue(tracker.update(frame()).notices.isEmpty())
        assertEquals(first, tracker.cursor)
        assertTrue(tracker.established)
    }

    @Test
    fun verifiedEmptyBaselineDoesNotSuppressFirstHighFinding() {
        val tracker = DodAlertTracker()
        val empty = frame(head = null, verified = false).copy(verifiedEmpty = true)
        assertTrue(tracker.update(empty).notices.isEmpty())
        assertTrue(tracker.established)
        assertEquals(null, tracker.cursor)
        assertEquals(setOf(DodNotice.High), tracker.update(
            frame(first, DodReplayObservation(first, false, false, 1, true)),
        ).notices)
    }

    @Test
    fun unverifiedMissingSourceNeverEstablishesEmptyBaseline() {
        val tracker = DodAlertTracker()
        tracker.update(frame(head = null, verified = false))
        assertEquals(false, tracker.established)
    }

    @Test
    fun newHighFindingAndReplayDeduplication() {
        val tracker = DodAlertTracker()
        tracker.update(frame())
        val page = DodReplayObservation(second, false, false, 1, true)
        assertEquals(setOf(DodNotice.High), tracker.update(frame(second, page)).notices)
        assertEquals(second, tracker.cursor)
        // Repeated page cannot be reported as a new high finding.
        assertEquals(setOf(DodNotice.Coverage), tracker.update(frame(second, page)).notices)
    }

    @Test
    fun rotationGapIsVisibleButDoesNotReplayHistoricalAlerts() {
        val tracker = DodAlertTracker()
        tracker.update(frame())
        assertEquals(setOf(DodNotice.Coverage), tracker.update(
            frame(second, DodReplayObservation(second, true, true, 1, true)),
        ).notices)
        assertEquals(second, tracker.cursor)
    }

    @Test
    fun unverifiedExportCannotProduceHighNoticeOrAdvanceCursor() {
        val tracker = DodAlertTracker()
        tracker.update(frame())
        val update = tracker.update(frame(second, DodReplayObservation(second, false, false, 1, true), verified = false))
        assertEquals(setOf(DodNotice.Coverage), update.notices)
        assertEquals(first, tracker.cursor)
    }

    @Test
    fun failuresDoNotAdvanceCursorAndHealthLossIsDeduplicated() {
        val tracker = DodAlertTracker()
        tracker.update(frame())
        assertTrue(tracker.unavailable().notices.isEmpty())
        assertEquals(setOf(DodNotice.Coverage), tracker.unavailable().notices)
        assertTrue(tracker.unavailable().notices.isEmpty())
        assertEquals(first, tracker.cursor)
        val idle = DodReplayObservation(first, false, false, 0, false)
        tracker.update(frame(replay = idle))
        assertEquals(setOf(DodNotice.Coverage), tracker.update(frame(replay = idle, dropped = 1uL)).notices)
    }
}
