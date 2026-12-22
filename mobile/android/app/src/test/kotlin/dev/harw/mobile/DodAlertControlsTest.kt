package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.ServerProfile

class DodAlertControlsTest {
    @Test
    fun historyRequiresTheSameProfileAndLiveVisitEvenForIdenticalNodes() {
        val profile = ServerProfile(1u, "Node", "127.0.0.1:7410", "node", "abcd", onion = "test.onion")
        val rows = listOf(SavedSessionProfile("first", "{}"), SavedSessionProfile("second", "{}"))
        val active = WorkspaceState(
            profile = profile, profileCatalog = SessionProfileCatalog(rows, "first"),
            deviceNodeId = "phone", generation = 7L, dodLinkGeneration = 35uL,
            setupPending = false, phase = ConnectionPhase.CONNECTED,
        )
        val scope = checkNotNull(dodAlertScope(active))
        val key = checkNotNull(dodCheckpointScope(active))
        assertTrue(active.matchesDodAlertControls(scope, key))
        for (changed in listOf(
            active.copy(profileCatalog = SessionProfileCatalog(rows, "second")),
            active.copy(generation = 8L), active.copy(dodLinkGeneration = 36uL),
            active.copy(deviceNodeId = "other"), active.copy(profile = profile.copy(serverPublicKeyHex = "efab")),
            active.copy(phase = ConnectionPhase.REVOKED), active.copy(phase = ConnectionPhase.DISCONNECTED),
            active.copy(forgetting = true), active.copy(stopping = true),
        )) assertFalse(changed.matchesDodAlertControls(scope, key))
    }

    @Test
    fun eachHandoffCountsOnceAndAnOpeningRequiresSeparateEvidence() {
        val high = DodDeliveryEntry(DodNotificationKind.High, 100L, DodDeliveryStatus.Submitted)
        val batch = high.copy(atUnix = 101L, repetitions = 4, openedAtUnix = 102L)
        val silent = high.copy(atUnix = 103L, status = DodDeliveryStatus.Coalesced, repetitions = 5)
        val later = silent.copy(atUnix = 104L, repetitions = 6, openedAtUnix = 109L)
        val blocked = high.copy(atUnix = 105L, status = DodDeliveryStatus.Blocked)
        val failed = high.copy(atUnix = 106L, status = DodDeliveryStatus.Failed)
        assertNull(high.confirmedOpening)
        assertNull(silent.confirmedOpening)
        assertEquals(102L, batch.confirmedOpening)
        assertEquals(109L, later.confirmedOpening)
        assertEquals(
            DodDeliverySummary(submitted = 4, opened = 2, blocked = 1, failed = 1, grouped = 3),
            dodDeliverySummary(listOf(failed, blocked, later, silent, batch, high)),
        )
    }
}
