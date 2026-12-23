package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileDodCursor
import uniffi.harw_mobile_ffi.MobileDodDefenseAuditState
import uniffi.harw_mobile_ffi.MobileDodSensor
import uniffi.harw_mobile_ffi.MobileDodSensorDetail
import uniffi.harw_mobile_ffi.MobileDodSnapshot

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

    private val bound = MobileDodSensor("cpu-0", "bound", 11L, 5uL, 0uL, null)
    private val absent = MobileDodSensor("thermal-0", "not_present", null, 0uL, 0uL, "virtual_machine")

    private fun degraded(configured: Boolean?) = MobileDodSensor(
        "scanreport-0", "degraded", null, 0uL, 1uL, "permanent",
        MobileDodSensorDetail(
            family = "integrity", capability = null, configured = configured, provenance = null,
            lastPollUnix = null, dropped = null, history = null,
        ),
    )

    // A verified empty export needs no replay page, so only the sensors decide about a notice.
    private fun snapshot(vararg sensors: MobileDodSensor) = MobileDodSnapshot(
        12L, "system", true, "unknown", "readable", 11L, 1u, false, sensors.toList(), false, null, null,
        "readable", true, emptyList(), null, MobileDodDefenseAuditState.MISSING, null,
        null, null, null, true, null, expectedSensors = listOf("cpu-0"),
    )

    @Test
    fun neutralSensorsNeverRaiseAnAlert() {
        val tracker = DodAlertTracker()
        for (calm in listOf(
            snapshot(bound), snapshot(bound, absent), snapshot(bound, degraded(false)),
            snapshot(bound, absent, degraded(false)),
        )) {
            val frame = dodAlertFrame(calm, 0L)
            assertTrue(frame.healthy)
            assertTrue(tracker.update(frame).notices.isEmpty())
        }
        assertEquals(
            setOf(DodNotice.Coverage), tracker.update(dodAlertFrame(snapshot(bound, degraded(true)), 0L)).notices,
        )
    }

    @Test
    fun everythingThatIsNotProvenNeutralStaysAFault() {
        val healthy = snapshot(bound)
        for ((name, faulty) in listOf(
            "configured sensor failed" to snapshot(bound, degraded(true)),
            "configuration not reported" to snapshot(bound, degraded(null)),
            "older server without detail" to snapshot(bound, degraded(true).copy(detail = null)),
            "unknown state" to snapshot(bound, absent.copy(state = "unknown")),
            "no readings" to snapshot(bound.copy(readings = null)),
            "no error count" to snapshot(bound.copy(errors = null)),
            "expected sensor missing" to healthy.copy(expectedSensors = listOf("cpu-0", "memory-0")),
            "cut list" to healthy.copy(sensorsTruncated = true),
            "stale report" to healthy.copy(healthStale = true),
            "unknown roster" to healthy.copy(expectedSensors = null),
        )) assertFalse(name, dodAlertFrame(faulty, 0L).healthy)
    }
}
