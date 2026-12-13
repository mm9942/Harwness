package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.UiaProfile

class HomeNavigationTest {
    @Test
    fun remoteTerminalUsesTheOnionShortcutIndependentlyOfChatCreation() {
        assertTrue(homeShortcuts(true, false, false, viewingLocal = false, remoteTerminal = true)
            .single { it.action == HomeAction.RemoteTerminal }.enabled)
        assertFalse(homeShortcuts(true, true, false, viewingLocal = false)
            .any { it.action == HomeAction.RemoteTerminal })
        assertFalse(homeShortcuts(true, true, false, remoteTerminal = true)
            .any { it.action == HomeAction.RemoteTerminal })
    }

    @Test
    fun operatorCommandsRequireTheCloudOnionSourceButNoChatCreationAuthority() {
        assertTrue(homeShortcuts(true, false, false, viewingLocal = false, operatorCommands = true)
            .single { it.action == HomeAction.OperatorCommands }.enabled)
        assertFalse(homeShortcuts(true, true, false, viewingLocal = false)
            .any { it.action == HomeAction.OperatorCommands })
        assertFalse(homeShortcuts(true, true, false, operatorCommands = true)
            .any { it.action == HomeAction.OperatorCommands })
        assertFalse(homeShortcuts(false, true, false, viewingLocal = false, operatorCommands = true)
            .any { it.action == HomeAction.OperatorCommands })
    }

    @Test
    fun homeShortcutsAreOrderedFromTopToBottom() {
        assertEquals(
            listOf(HomeAction.LocalAssistant, HomeAction.Settings, HomeAction.Library, HomeAction.NewSession),
            homeShortcuts(online = true, canCreate = true, creating = false).map { it.action },
        )
    }

    @Test
    fun localAssistantIsIndependentOfTheLocalLibrary() {
        val shortcuts = homeShortcuts(online = true, canCreate = true, creating = false, localAssistant = true)
        assertFalse(shortcuts.single { it.action == HomeAction.Library }.enabled)
        assertTrue(shortcuts.single { it.action == HomeAction.Settings }.enabled)
        assertTrue(shortcuts.single { it.action == HomeAction.LocalAssistant }.enabled)
    }

    @Test
    fun newSessionRequiresTheSelectedBackendOnlineAndReadyToCreate() {
        assertTrue(homeShortcuts(online = true, canCreate = true, creating = false).last().enabled)
        assertFalse(homeShortcuts(online = false, canCreate = true, creating = false).last().enabled)
        assertFalse(homeShortcuts(online = true, canCreate = false, creating = false).last().enabled)
        assertFalse(homeShortcuts(online = true, canCreate = true, creating = true).last().enabled)
    }
    @Test
    fun cloudShortcutsStayVisibleButRequireTheirOwnNegotiatedCapability() {
        assertFalse(homeShortcuts(true, true, false, privateLibrary = true, cloudLibrary = true)
            .any { it.action in setOf(HomeAction.CloudLibrary, HomeAction.CloudFiles) })

        val offline = homeShortcuts(false, true, false, viewingLocal = false, cloudLibrary = true)
        assertTrue(homeShortcuts(false, true, false, viewingLocal = false, cloudFiles = true)
            .single { it.action == HomeAction.CloudFiles }.enabled)
        assertFalse(offline.single { it.action == HomeAction.CloudFiles }.enabled)
        assertEquals(CloudShortcutState.Disconnected, offline.single { it.action == HomeAction.CloudLibrary }.cloudState)
        assertFalse(offline.single { it.action == HomeAction.CloudLibrary }.enabled)

        val online = homeShortcuts(true, true, false, viewingLocal = false, cloudLibrary = true)
        assertEquals(
            listOf(HomeAction.PersonalUia, HomeAction.Settings, HomeAction.CloudLibrary, HomeAction.CloudFiles, HomeAction.NewSession),
            online.map { it.action },
        )
        assertTrue(online.single { it.action == HomeAction.CloudLibrary }.enabled)
        assertFalse(online.any { it.action == HomeAction.Library })
    }

    @Test
    fun localShortcutUsesThePrivateRoomAndCloudShortcutUsesThePersonalUiaRoute() {
        for (online in listOf(false, true)) {
            val local = homeShortcuts(online, false, false).first()
            assertEquals(HomeShortcut(HomeAction.LocalAssistant, enabled = false), local)
            val cloud = homeShortcuts(online, false, false, viewingLocal = false).first()
            assertEquals(HomeShortcut(HomeAction.PersonalUia, enabled = true), cloud)
        }
        assertNull(settingsParent(SettingsRoute.PersonalUia))
    }

    @Test
    fun localDraftCanOpenBeforeHostStartsWithoutEnablingAnOfflineCloudDraft() {
        val local = WorkspaceState(local = true, setupPending = false, phase = ConnectionPhase.DISCONNECTED)
        assertTrue(local.canStartLocalChatHost())
        assertFalse(local.copy(local = false).canStartLocalChatHost())
        assertFalse(local.copy(stopping = true).canStartLocalChatHost())
        assertFalse(local.copy(phase = ConnectionPhase.CONNECTING).canStartLocalChatHost())
        assertTrue(homeShortcuts(false, false, false, canPrepareLocalChat = true).last().enabled)
        assertFalse(homeShortcuts(false, false, true, canPrepareLocalChat = true).last().enabled)
        assertFalse(homeShortcuts(false, false, false, viewingLocal = false, canPrepareLocalChat = true).last().enabled)
    }

    @Test
    fun namedPersonalShortcutKeepsItsRouteAndRemainsSeparateFromThePrivateRoom() {
        val cloud = homeShortcuts(true, true, false, viewingLocal = false, selectedPersonalUiaName = "Ari")
        val local = homeShortcuts(true, true, false, localAssistant = true, selectedPersonalUiaName = "Ari")
        assertEquals("Ari", cloud.single { it.action == HomeAction.PersonalUia }.displayName)
        assertNull(local.single { it.action == HomeAction.LocalAssistant }.displayName)
    }

    @Test
    fun localUiaNamePresentationUsesTheNativeProjection() {
        val row = UiaProfile(id = "local-definition", name = "Ari 👩‍💻", active = true)
        assertEquals("Ari 👩‍💻", row.displayName("Unnamed"))
        assertEquals("Unnamed", row.copy(name = "").displayName("Unnamed"))
    }
}
