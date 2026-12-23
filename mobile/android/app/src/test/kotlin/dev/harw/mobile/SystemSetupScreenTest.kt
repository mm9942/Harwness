package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.ConnectionRoute
import uniffi.harw_mobile_ffi.MobileDeviceSetup
import uniffi.harw_mobile_ffi.MobileDeviceSetupCard
import uniffi.harw_mobile_ffi.MobileDeviceSetupCheck
import uniffi.harw_mobile_ffi.MobileDeviceSetupReason
import uniffi.harw_mobile_ffi.MobileDeviceSetupState
import uniffi.harw_mobile_ffi.ServerProfile

class SystemSetupScreenTest {
    private val profile = ServerProfile(version = 1u, label = "Gateway", serverNodeId = "owner", serverPublicKeyHex = "pin")
    private val paired = WorkspaceState(profile = profile, setupPending = false)
    private val online = paired.copy(phase = ConnectionPhase.CONNECTED, activeRoute = ConnectionRoute.ONION)

    private fun card(id: MobileDeviceSetupCheck, state: MobileDeviceSetupState) =
        MobileDeviceSetupCard(id, state, MobileDeviceSetupReason.UNREADABLE, 1L)

    @Test
    fun theQuestionIsTakenOnceAndOnlyByItsOwnSide() {
        val question = AssistantSetupQuestion()
        question.offer("help", local = true)
        assertNull(question.take(local = false))
        assertEquals("help", question.take(local = true))
        assertNull(question.take(local = true))
        question.offer("help", local = false)
        question.clear()
        assertNull(question.take(local = false))
    }

    @Test
    fun onlyThreeReadyChecksFinishTheFirstStart() {
        val ready = MobileDeviceSetupCheck.entries.map { card(it, MobileDeviceSetupState.READY) }
        assertTrue(DeviceSetupReading.Read(MobileDeviceSetup(ready, null)).requiredReady)
        assertFalse(DeviceSetupReading.Read(MobileDeviceSetup(ready.drop(1), null)).requiredReady)
        val unknown = ready.drop(1) + card(ready.first().id, MobileDeviceSetupState.UNKNOWN)
        assertFalse(DeviceSetupReading.Read(MobileDeviceSetup(unknown, null)).requiredReady)
        assertFalse(DeviceSetupReading.Loading.requiredReady)
        assertFalse(DeviceSetupReading.Failed.requiredReady)
    }

    @Test
    fun theConnectionCardKeepsUnknownApartFromMissing() {
        fun state(cloud: WorkspaceState) = connectionSetupNotice(cloud).state
        assertEquals(MobileDeviceSetupState.UNKNOWN, state(WorkspaceState()))
        assertEquals(MobileDeviceSetupState.OPTIONAL, state(WorkspaceState(setupPending = false)))
        assertEquals(MobileDeviceSetupState.UNKNOWN, state(WorkspaceState(setupPending = false, setupError = "x")))
        assertEquals(MobileDeviceSetupState.OPTIONAL, state(paired))
        assertEquals(MobileDeviceSetupState.UNKNOWN, state(paired.copy(phase = ConnectionPhase.CONNECTING)))
        assertEquals(MobileDeviceSetupState.ACTION_NEEDED, state(paired.copy(phase = ConnectionPhase.FAILED)))
        assertEquals(MobileDeviceSetupState.ACTION_NEEDED, state(paired.copy(phase = ConnectionPhase.REVOKED)))
        assertEquals(MobileDeviceSetupState.READY, state(online))
    }

    @Test
    fun aStoredServerChoiceIsNoProofOfAccess() {
        fun state(cloud: WorkspaceState, verified: Boolean, choice: CloudUiaChoiceRead?) =
            cloudUiaSetupNotice(cloud, verified, choice).state
        assertEquals(MobileDeviceSetupState.READY, state(online, true, null))
        assertEquals(MobileDeviceSetupState.UNKNOWN, state(online, false, null))
        assertEquals(MobileDeviceSetupState.UNKNOWN, state(online, false, CloudUiaChoiceRead.Stored))
        assertEquals(MobileDeviceSetupState.UNKNOWN, state(online, false, CloudUiaChoiceRead.Unreadable))
        assertEquals(MobileDeviceSetupState.OPTIONAL, state(online, false, CloudUiaChoiceRead.NotSet))
        assertEquals(MobileDeviceSetupState.UNKNOWN, state(paired, true, CloudUiaChoiceRead.Stored))
        assertEquals(SettingsRoute.Connection, cloudUiaSetupNotice(paired, false, null).target)
        assertEquals(SettingsRoute.AssistantCloud, cloudUiaSetupNotice(online, false, null).target)
    }
}
