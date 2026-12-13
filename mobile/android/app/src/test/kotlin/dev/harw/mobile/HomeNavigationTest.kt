package dev.harw.mobile

import androidx.lifecycle.SavedStateHandle
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.ServerProfile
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
            listOf(HomeAction.LocalAssistant, HomeAction.PersonalUia, HomeAction.Settings, HomeAction.Library, HomeAction.NewSession),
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
    fun discoveryWorksOnEitherTabWithoutPrivateRoomOrChatCreationAccess() {
        for (online in listOf(false, true)) {
            val local = homeShortcuts(online, false, false)
            assertEquals(HomeShortcut(HomeAction.LocalAssistant, enabled = false), local.first())
            val cloud = homeShortcuts(online, false, false, viewingLocal = false)
            assertFalse(cloud.any { it.action == HomeAction.LocalAssistant })
            for (shortcuts in listOf(local, cloud)) {
                assertTrue(shortcuts.single { it.action == HomeAction.PersonalUia }.enabled)
            }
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
        assertEquals("Ari", local.single { it.action == HomeAction.PersonalUia }.displayName)
    }

    @Test
    fun unpairedPhoneCanBrowseDefinitionsBeforeStartingAHostAfterOnboarding() {
        val local = WorkspaceState(local = true, setupPending = false)
        val cloud = WorkspaceState(setupPending = false)
        val profile = ServerProfile(version = 1u, label = "Gateway", serverNodeId = "owner", serverPublicKeyHex = "pin")
        assertTrue(localOnlyHomeAvailable(true, local, cloud))
        assertFalse(localOnlyHomeAvailable(true, local, cloud.copy(profile = profile)))
        assertFalse(localOnlyHomeAvailable(false, local, cloud))
        assertFalse(localOnlyHomeAvailable(true, local, cloud.copy(setupPending = true)))
        assertFalse(localOnlyHomeAvailable(true, local, cloud.copy(forgetRequired = true)))
        assertFalse(localOnlyHomeAvailable(true, local, cloud.copy(setupError = "recovery")))
        assertFalse(localOnlyHomeAvailable(true, local, cloud.copy(cleanupError = "cleanup")))
    }

    @Test
    fun localDefinitionFromCloudOpensOnlyAnUnsentLocalDraft() {
        val window = HarwWindowModel(SavedStateHandle())
        window.selectProject("cloud-project")
        window.openNewChat(local = false, projectKey = "cloud-project")
        window.newChatEdit("Cloud draft")
        window.closeNewChat()

        assertTrue(window.openLocalUiaDraft("local-definition"))
        val draft = checkNotNull(window.newChat)
        assertTrue(draft.local)
        assertEquals("local-definition", draft.uiaId)
        assertEquals("", draft.text)
        assertNull(draft.projectKey)
        assertNull(window.sessionId)
        assertEquals("cloud-project", window.projectKey)
        window.closeNewChat()
        assertEquals("cloud-project", window.projectKey)
        window.openNewChat(local = false, projectKey = window.projectKey)
        assertEquals("Cloud draft", window.newChat?.text)
        assertNull(window.newChat?.uiaId)
    }

    @Test
    fun staleLocalChoiceCannotReplaceADraftOrAnOpenedChat() {
        val window = HarwWindowModel(SavedStateHandle())
        assertFalse(window.openLocalUiaDraft(" "))
        assertNull(window.newChat)
        window.selectProject("cloud-project")
        assertTrue(window.openLocalUiaDraft("first"))
        window.newChatEdit("Local draft")
        val edited = window.newChat
        assertFalse(window.openLocalUiaDraft("second"))
        assertEquals(edited, window.newChat)
        window.finishNewChat("local-chat", assigned = null)
        assertNull(window.projectKey)
        assertFalse(window.openLocalUiaDraft("second"))
        assertEquals("local-chat", window.sessionId)
        assertNull(window.newChat)
    }

    @Test
    fun switchingTheDraftToCloudDropsTheLocalDefinition() {
        val window = HarwWindowModel(SavedStateHandle())
        assertTrue(window.openLocalUiaDraft("local-definition"))
        window.newChatBackend(local = false)
        val cloud = checkNotNull(window.newChat)
        assertFalse(cloud.local)
        assertNull(cloud.uiaId)
        window.finishNewChat("cloud-chat", assigned = "chosen-project")
        assertEquals("chosen-project", window.projectKey)
    }

    @Test
    fun localUiaNamePresentationUsesTheNativeProjection() {
        val row = UiaProfile(id = "local-definition", name = "Ari 👩‍💻", active = true)
        assertEquals("Ari 👩‍💻", row.displayName("Unnamed"))
        assertEquals("Unnamed", row.copy(name = "").displayName("Unnamed"))
    }
}
