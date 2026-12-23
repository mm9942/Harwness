package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileDodCursor

class DodReconnectCheckpointTest {
    private val source = DodSourceScope("pinned-source", "enrolled-device")
    private val scope = DodCheckpointScope("profile-row", source)
    private val first = MobileDodCursor("instance", 1uL)
    private val second = MobileDodCursor("instance", 2uL)

    @Test
    fun persistedPositionReplaysOnlyToTheExactEnrollmentAndSavedProfile() {
        val saved = DodReconnectCheckpoint(DodFindingCheckpoint(first), DodJournalPosition("epoch", 4uL))
        val restored = DodNotificationCheckpoints.decode(
            DodNotificationCheckpoints().record(scope, saved).encode(),
        )
        assertEquals(saved, restored.get(scope))
        assertNull(restored.get(scope.copy(profileId = "reimported-profile")))
        assertNull(restored.get(scope.copy(source = source.copy(profile = "another-pin"))))
        assertNull(restored.get(scope.copy(source = source.copy(device = "newly-enrolled-device"))))
        assertNotEquals(scope.key(), DodCheckpointScope("profile", DodSourceScope("row-pinned-source", "enrolled-device")).key())

        val finding = DodAlertTracker(restored.get(scope)?.finding)
        val findingPage = DodAlertFrame(
            true, true, true, second, false, 0uL,
            DodReplayObservation(second, false, false, 1, true),
        )
        assertEquals(setOf(DodNotice.High), finding.update(findingPage).notices)
        assertEquals(second, finding.cursor)

        val journal = DodJournalTracker(restored.get(scope)?.journal)
        assertEquals(setOf(DodJournalNotice.Starved), journal.update(
            DodJournalFrame("epoch", true, 5uL, 5uL, false, false, listOf(DodJournalEvent(5uL, true))),
        ).notices)
    }

    @Test
    fun knownEmptyBaselineSurvivesProcessRestartWithoutFirstConnectFlood() {
        val empty = DodReconnectCheckpoint(DodFindingCheckpoint(null), null)
        val restored = DodNotificationCheckpoints.decode(
            DodNotificationCheckpoints().record(scope, empty).encode(),
        )
        val page = DodAlertFrame(true, true, true, first, false, 0uL,
            DodReplayObservation(first, false, false, 1, true))
        assertEquals(setOf(DodNotice.High), DodAlertTracker(restored.get(scope)?.finding).update(page).notices)
        assertTrue(DodAlertTracker().update(page).notices.isEmpty())
    }

    @Test
    fun serverVerifiedEmptyRebasesAnOldPositionAndReportsTheLoss() {
        val tracker = DodAlertTracker(DodFindingCheckpoint(first))
        val empty = DodAlertFrame(true, false, true, null, false, 0uL, null, verifiedEmpty = true)
        assertEquals(setOf(DodNotice.Coverage), tracker.update(empty).notices)
        assertEquals(DodFindingCheckpoint(null), tracker.checkpoint)
    }

    @Test
    fun revokedScopeCanBeRemovedWithoutRetiringAnotherProfile() {
        val otherScope = scope.copy(profileId = "other-profile")
        val saved = DodReconnectCheckpoint(DodFindingCheckpoint(first), null)
        val restored = DodNotificationCheckpoints.decode(
            DodNotificationCheckpoints()
                .record(scope, saved).record(otherScope, saved).record(scope, null).encode(),
        )
        assertNull(restored.get(scope))
        assertEquals(saved, restored.get(otherScope))
    }
}
