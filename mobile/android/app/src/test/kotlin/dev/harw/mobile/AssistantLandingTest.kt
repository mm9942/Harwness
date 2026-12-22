package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotEquals
import org.junit.Test
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.ConnectionRoute
import uniffi.harw_mobile_ffi.ServerProfile

class AssistantLandingTest {
    private val profile = ServerProfile(version = 1u, label = "Gateway", serverNodeId = "owner", serverPublicKeyHex = "pin")
    private val paired = WorkspaceState(profile = profile, setupPending = false)

    private fun target(
        source: AssistantLandingSource,
        selection: AssistantSelection,
        preference: AssistantStartPreference? = null,
        start: AssistantStartIntent = AssistantStartIntent.Plain,
        restored: Boolean = false,
    ) = landingTarget(start, restored, selection, source, preference)

    @Test
    fun explicitStartsRestoredWindowsAndTheHomeSettingNeverLand() {
        for (source in AssistantLandingSource.entries) {
            for (selection in AssistantSelection.entries) {
                for (preference in AssistantStartPreference.entries + null) {
                    assertEquals(
                        AssistantLandingTarget.Home,
                        target(source, selection, preference, start = AssistantStartIntent.Explicit),
                    )
                    assertEquals(AssistantLandingTarget.Home, target(source, selection, preference, restored = true))
                }
                assertEquals(AssistantLandingTarget.Home, target(source, selection, AssistantStartPreference.Home))
            }
        }
    }

    @Test
    fun anUnreadSetupWaitsAndAFailedSetupStaysOnTheHomeView() {
        for (selection in AssistantSelection.entries) {
            for (preference in listOf(null, AssistantStartPreference.Server, AssistantStartPreference.Phone)) {
                assertEquals(AssistantLandingTarget.Wait, target(AssistantLandingSource.Loading, selection, preference))
                assertEquals(AssistantLandingTarget.Home, target(AssistantLandingSource.Failed, selection, preference))
            }
        }
    }

    @Test
    fun theServerSideOpensOnlyItsOwnChoiceAndNeverThePhone() {
        for (preference in listOf(null, AssistantStartPreference.Server)) {
            for (selection in AssistantSelection.entries) {
                val expected = if (selection == AssistantSelection.Chosen) AssistantLandingTarget.ServerChat
                    else AssistantLandingTarget.Choose
                assertEquals(expected, target(AssistantLandingSource.Paired, selection, preference))
                assertEquals(
                    AssistantLandingTarget.Choose, target(AssistantLandingSource.Revoked, selection, preference),
                )
            }
        }
        for (selection in AssistantSelection.entries) {
            assertEquals(
                AssistantLandingTarget.Choose,
                target(AssistantLandingSource.Unpaired, selection, AssistantStartPreference.Server),
            )
        }
    }

    @Test
    fun theBuiltInPhoneUiaLandsOnlyWhenThePhoneWasChosen() {
        val source = AssistantLandingSource.Unpaired
        assertEquals(AssistantLandingTarget.Home, target(source, AssistantSelection.Preset))
        assertEquals(AssistantLandingTarget.Home, target(source, AssistantSelection.NotSet))
        assertEquals(AssistantLandingTarget.PhoneChat, target(source, AssistantSelection.Chosen))
        assertEquals(
            AssistantLandingTarget.PhoneChat,
            target(source, AssistantSelection.Preset, AssistantStartPreference.Phone),
        )
    }

    @Test
    fun thePhoneSideNeverLeadsToTheServer() {
        val expected = mapOf(
            AssistantSelection.NotSet to AssistantLandingTarget.Choose,
            AssistantSelection.Preset to AssistantLandingTarget.PhoneChat,
            AssistantSelection.Chosen to AssistantLandingTarget.PhoneChat,
            AssistantSelection.Unavailable to AssistantLandingTarget.Choose,
        )
        for (source in listOf(
            AssistantLandingSource.Unpaired, AssistantLandingSource.Paired, AssistantLandingSource.Revoked,
        )) {
            for ((selection, result) in expected) {
                assertEquals(result, target(source, selection, AssistantStartPreference.Phone))
            }
        }
    }

    @Test
    fun theUnsetStartSideFollowsThePairing() {
        assertEquals(AssistantStartPreference.Server, assistantStartSide(null, AssistantLandingSource.Paired))
        assertEquals(AssistantStartPreference.Server, assistantStartSide(null, AssistantLandingSource.Revoked))
        assertEquals(AssistantStartPreference.Phone, assistantStartSide(null, AssistantLandingSource.Unpaired))
        for (source in AssistantLandingSource.entries) {
            for (preference in AssistantStartPreference.entries) {
                assertEquals(preference, assistantStartSide(preference, source))
            }
        }
    }

    @Test
    fun theSourceSeparatesMissingRevokedAndUnreadableSetups() {
        val unpaired = WorkspaceState(setupPending = false)
        assertEquals(AssistantLandingSource.Loading, WorkspaceState().assistantLandingSource())
        assertEquals(AssistantLandingSource.Unpaired, unpaired.assistantLandingSource())
        assertEquals(AssistantLandingSource.Failed, unpaired.copy(setupError = "recovery").assistantLandingSource())
        assertEquals(AssistantLandingSource.Failed, paired.copy(forgetRequired = true).assistantLandingSource())
        assertEquals(AssistantLandingSource.Failed, paired.copy(cleanupError = "cleanup").assistantLandingSource())
        assertEquals(AssistantLandingSource.Failed, paired.copy(forgetting = true).assistantLandingSource())
        assertEquals(
            AssistantLandingSource.Revoked, paired.copy(phase = ConnectionPhase.REVOKED).assistantLandingSource(),
        )
        // An offline server keeps its choice.
        assertEquals(AssistantLandingSource.Paired, paired.assistantLandingSource())
        assertEquals(
            AssistantLandingSource.Paired, paired.copy(phase = ConnectionPhase.FAILED).assistantLandingSource(),
        )
    }

    @Test
    fun theFrameTellsConnectingFromOfflineAndTheWrongRoute() {
        fun status(state: WorkspaceState, autoConnect: Boolean = true) =
            assistantLandingStatus(AssistantStartVisit.Server, state, autoConnect)
        assertEquals(AssistantLandingStatus.Connecting, status(WorkspaceState()))
        assertEquals(AssistantLandingStatus.Connecting, status(paired))
        assertEquals(AssistantLandingStatus.Offline, status(paired, autoConnect = false))
        assertEquals(AssistantLandingStatus.Offline, status(paired.copy(setupError = "address")))
        assertEquals(AssistantLandingStatus.Offline, status(paired.copy(phase = ConnectionPhase.FAILED)))
        for (phase in listOf(ConnectionPhase.CONNECTING, ConnectionPhase.RECONNECTING)) {
            assertEquals(AssistantLandingStatus.Connecting, status(paired.copy(phase = phase), autoConnect = false))
            assertEquals(AssistantLandingStatus.Offline, status(paired.copy(phase = phase, stopping = true)))
        }
        val online = paired.copy(phase = ConnectionPhase.CONNECTED)
        assertEquals(AssistantLandingStatus.Connecting, status(online.copy(activeRoute = ConnectionRoute.ONION)))
        assertEquals(AssistantLandingStatus.NeedsOnion, status(online.copy(activeRoute = ConnectionRoute.DIRECT)))
        assertEquals(AssistantLandingStatus.Withdrawn, status(paired.copy(phase = ConnectionPhase.REVOKED)))
        assertEquals(
            AssistantLandingStatus.Withdrawn,
            assistantLandingStatus(AssistantStartVisit.Choose, paired.copy(phase = ConnectionPhase.REVOKED), true),
        )
        assertEquals(AssistantLandingStatus.Choose, assistantLandingStatus(AssistantStartVisit.Choose, online, true))
    }

    @Test
    fun everyModeHasItsOwnLabelAndDescription() {
        val modes = AssistantMode.entries
        assertEquals(4, modes.map { it.label }.toSet().size)
        assertEquals(4, modes.map { it.detail }.toSet().size)
        for (mode in modes) assertNotEquals(mode.label, mode.detail)
    }
}
