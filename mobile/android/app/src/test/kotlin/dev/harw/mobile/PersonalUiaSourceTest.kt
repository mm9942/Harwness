package dev.harw.mobile

import java.io.ByteArrayInputStream
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Test
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.ConnectionRoute
import uniffi.harw_mobile_ffi.ServerProfile

class PersonalUiaSourceTest {
    private val profile = ServerProfile(
        version = 1u,
        label = "Gateway",
        serverNodeId = "coordinator",
        serverPublicKeyHex = "pin-fixture",
        onion = "example.onion:443",
    )
    private val selection = SavedSessionProfile("source", "fixture")
    private val online = WorkspaceState(
        profile = profile,
        profileCatalog = SessionProfileCatalog(listOf(selection), selection.id),
        deviceNodeId = "phone",
        setupPending = false,
        phase = ConnectionPhase.CONNECTED,
        activeRoute = ConnectionRoute.ONION,
        generation = 7L,
    )

    @Test
    fun presentationSourceTracksOnlyTheCurrentPinnedVisit() {
        val expected = PersonalUiaSource(profile, SessionProfileVisit("source", 0), 7L, "phone")
        assertEquals(expected, personalUiaSource(online))
        assertNotEquals(expected, personalUiaSource(online.copy(generation = 8L)))
        assertNotEquals(expected, personalUiaSource(online.copy(sessionResetEpoch = 1L)))
        assertNotEquals(expected, personalUiaSource(online.copy(deviceNodeId = "replacement")))
        assertNotEquals(expected, personalUiaSource(online.copy(profile = profile.copy(serverPublicKeyHex = "other"))))
        assertNull(personalUiaSource(online.copy(activeRoute = ConnectionRoute.DIRECT)))
        assertNull(personalUiaSource(online.copy(phase = ConnectionPhase.REVOKED)))
        assertNull(personalUiaSource(online.copy(forgetting = true)))
        assertNull(personalUiaSource(online.copy(local = true)))
    }

    @Test
    fun receiptScopeSurvivesReconnectAndCannotFollowAnotherEnrollment() {
        val expected = PersonalUiaReceiptScope(profile, SessionProfileVisit("source", 0), "phone")
        assertEquals(expected, online.personalUiaReceiptScope())
        val disconnected = online.copy(phase = ConnectionPhase.DISCONNECTED, generation = null, activeRoute = null)
        assertEquals(expected, disconnected.personalUiaReceiptScope())
        assertEquals(expected, online.copy(generation = 8L).personalUiaReceiptScope())
        assertNotEquals(expected, online.copy(profile = profile.copy(serverPublicKeyHex = "other")).personalUiaReceiptScope())
        assertNotEquals(expected, online.copy(deviceNodeId = "replacement").personalUiaReceiptScope())
        assertNotEquals(expected, online.copy(sessionResetEpoch = 1L).personalUiaReceiptScope())
        assertNull(online.copy(phase = ConnectionPhase.REVOKED).personalUiaReceiptScope())
        assertNull(online.copy(forgetRequired = true).personalUiaReceiptScope())
    }

    @Test
    fun selectionImportPreservesBytesAndRefusesEmptyOrOversizeDocuments() {
        val selected = ByteArray(4096) { it.toByte() }
        assertArrayEquals(selected, readPersonalUiaSelection(ByteArrayInputStream(selected)))
        assertThrows(IllegalArgumentException::class.java) {
            readPersonalUiaSelection(ByteArrayInputStream(byteArrayOf()))
        }
        assertThrows(IllegalArgumentException::class.java) {
            readPersonalUiaSelection(ByteArrayInputStream(ByteArray(4097)))
        }
    }
}
