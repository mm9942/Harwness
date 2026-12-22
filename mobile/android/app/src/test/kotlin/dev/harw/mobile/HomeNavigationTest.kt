package dev.harw.mobile

import androidx.lifecycle.SavedStateHandle
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.PromptImage
import uniffi.harw_mobile_ffi.ServerProfile
import uniffi.harw_mobile_ffi.UiaProfile

class HomeNavigationTest {
    @Test
    fun swipingMovesBetweenLocalAndCloudAndLeavesTheSecurityAreaToItsTabs() {
        assertNull(homeSwipeDestination(HomeDestination.Local, -1))
        assertEquals(HomeDestination.Cloud, homeSwipeDestination(HomeDestination.Local, 1))
        assertEquals(HomeDestination.Local, homeSwipeDestination(HomeDestination.Cloud, -1))
        assertEquals(HomeDestination.Dod, homeSwipeDestination(HomeDestination.Cloud, 1))
        assertNull(homeSwipeDestination(HomeDestination.Dod, -1))
        assertNull(homeSwipeDestination(HomeDestination.Dod, 1))
    }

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
            listOf(HomeAction.PersonalUia, HomeAction.Settings, HomeAction.LocalAssistant, HomeAction.Library, HomeAction.NewSession),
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
            assertEquals(
                HomeShortcut(HomeAction.LocalAssistant, enabled = false, mode = AssistantMode.PrivateLocal),
                local.single { it.action == HomeAction.LocalAssistant },
            )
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
    fun theUiaOfThePhoneHasANameButNoServerBadge() {
        val shortcut = homeShortcuts(false, false, false, selectedPersonalUiaName = "Ari")
            .single { it.action == HomeAction.PersonalUia }
        assertEquals("Ari", shortcut.displayName)
        assertNull(shortcut.badge)
    }

    @Test
    fun thePersonalShortcutNamesItsModeOnlyTogetherWithAVerifiedName() {
        fun mode(name: String?) = homeShortcuts(
            true, true, false, viewingLocal = false,
            selectedPersonalUiaName = name, selectedPersonalUiaMode = AssistantMode.Persistent,
        ).single { it.action == HomeAction.PersonalUia }.mode
        assertEquals(AssistantMode.Persistent, mode("Ari"))
        assertNull(mode(null))
    }

    @Test
    fun pairedPhoneCanBrowseLocalUiasWhileBothHostsAreUnavailable() {
        val local = WorkspaceState(local = true, setupPending = false)
        val profile = ServerProfile(version = 1u, label = "Gateway", serverNodeId = "owner", serverPublicKeyHex = "pin")
        val cloud = WorkspaceState(profile = profile, setupPending = false)
        assertFalse(localOnlyHomeAvailable(true, local, cloud))
        assertTrue(canBrowsePersonalUiasFromSetup(local, cloud))
        assertTrue(canBrowsePersonalUiasFromSetup(
            local.copy(phase = ConnectionPhase.FAILED), cloud.copy(phase = ConnectionPhase.FAILED),
        ))
        assertFalse(canBrowsePersonalUiasFromSetup(local, cloud.copy(profile = null)))
        assertFalse(canBrowsePersonalUiasFromSetup(local, cloud.copy(setupPending = true)))
        assertFalse(canBrowsePersonalUiasFromSetup(local, cloud.copy(forgetting = true)))
        assertFalse(canBrowsePersonalUiasFromSetup(local, cloud.copy(phase = ConnectionPhase.REVOKED)))
        assertFalse(canBrowsePersonalUiasFromSetup(local.copy(stopping = true), cloud))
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
    fun localDirectoryChoiceInheritsTheProfileModelWithoutCopyingACloudOverride() {
        val window = HarwWindowModel(SavedStateHandle())
        window.openNewChat(local = false, projectKey = null)
        window.newChatEdit("Cloud draft")
        window.newChatModel("cloud/other")
        window.closeNewChat()

        val choices = localPersonalUiaChoices(listOf(
            UiaProfile("active", "Ari", true),
            UiaProfile("chosen", "Ari", false),
        ))
        assertTrue(window.openLocalUiaDraft(choices.single { it.id == "chosen" }.id))
        val draft = checkNotNull(window.newChat)
        assertTrue(draft.local)
        assertEquals("chosen", draft.uiaId)
        assertNull(draft.model)

        window.newChatModel("local-gguf/override")
        assertEquals(draft.copy(model = "local-gguf/override"), window.newChat)
        window.newChatModel(null)
        assertEquals(draft, window.newChat)
        window.newChatBackend(local = false)
        assertEquals("cloud/other", window.newChat?.model)
        window.newChatBackend(local = true)
        assertEquals(draft, window.newChat)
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
    fun switchingBackRestoresTheWholeLocalDraftEvenAfterCloudProfileReplacement() {
        val window = HarwWindowModel(SavedStateHandle())
        assertTrue(window.openLocalUiaDraft("local-definition"))
        window.newChatEdit("Local only")
        window.newChatAttach(DraftImage("img", PromptImage("image/jpeg", "YQ=="), 1))
        window.newChatModel("local-choice")
        val original = checkNotNull(window.newChat)
        window.newChatBackend(local = false)
        val cloud = checkNotNull(window.newChat)
        assertTrue(cloud.text.isEmpty() && cloud.images.isEmpty())
        assertNull(cloud.model)
        assertFalse(cloud.draftId == original.draftId)
        window.newChatUia("stale-choice")
        assertNull(window.newChat?.uiaId)
        window.newChatEdit("Old cloud")
        window.newChatBackend(local = true)
        assertEquals(original, window.newChat)
        window.observeSessionReset(1L, keepLocalSession = true)
        window.newChatBackend(local = false)
        assertEquals("", window.newChat?.text)
        window.newChatEdit("Other cloud")
        window.observeSessionReset(2L, keepLocalSession = false)
        assertNull(window.newChat)
        window.openNewChat(local = true, projectKey = null)
        assertEquals(original, window.newChat)
    }

    @Test
    fun reopeningLocalTextKeepsItsUiaUntilTheOwnerExplicitlyChangesIt() {
        val window = HarwWindowModel(SavedStateHandle())
        assertTrue(window.openLocalUiaDraft("chosen"))
        window.newChatEdit("Private text")
        window.closeNewChat()
        window.openNewChat(local = true, projectKey = null)
        val draft = checkNotNull(window.newChat)
        assertEquals("Private text", draft.text)
        assertEquals("chosen", draft.uiaId)
        val default = UiaProfile("active", "Default", true)
        assertFalse(draft.uiaReady(null))
        assertFalse(draft.uiaReady(listOf(default)))
        assertTrue(draft.uiaReady(listOf(default, UiaProfile("chosen", "Quinn", false))))
        assertTrue(draft.targets(localBackend = true))
        assertFalse(draft.targets(localBackend = false))
        assertFalse(draft.copy(local = false).targets(localBackend = false))
        window.newChatUia(null)
        assertTrue(checkNotNull(window.newChat).uiaReady(listOf(default)))
        assertEquals("Private text", window.newChat?.text)
    }

    @Test
    fun pickerCannotMoveAnotherLocalDraftOrReuseAnOldConfirmation() {
        val window = HarwWindowModel(SavedStateHandle())
        assertTrue(window.openLocalUiaDraft("one"))
        window.newChatEdit("For one only")
        window.newChatModel("local-gguf/private")
        window.closeNewChat()
        val review = checkNotNull(window.localUiaDraftReview("two"))
        assertFalse(window.openLocalUiaDraft("two"))
        assertFalse(window.openLocalUiaDraft("three", review))
        assertNull(window.newChat)
        assertTrue(window.openLocalUiaDraft("one"))
        assertEquals("For one only", window.newChat?.text)
        assertEquals("local-gguf/private", window.newChat?.model)
        window.newChatEdit("Revised")
        window.closeNewChat()
        assertFalse(window.openLocalUiaDraft("two", review))
        val current = checkNotNull(window.localUiaDraftReview("two"))
        assertTrue(window.openLocalUiaDraft("two", current))
        assertEquals("Revised", window.newChat?.text)
        assertEquals("two", window.newChat?.uiaId)
        assertEquals("local-gguf/private", window.newChat?.model)
        assertNull(window.sessionId)
    }

    @Test
    fun parkedModelOrAttachmentWithoutTextAlsoRequiresReview() {
        for (modelOnly in listOf(false, true)) {
            val window = HarwWindowModel(SavedStateHandle())
            window.openNewChat(local = true, projectKey = null)
            if (modelOnly) window.newChatModel("provider/vendor/model")
            else window.newChatAttach(DraftImage("img", PromptImage("image/jpeg", "YQ=="), 1))
            val local = checkNotNull(window.newChat)
            window.newChatBackend(local = false)
            window.closeNewChat()
            assertFalse(window.openLocalUiaDraft("another"))
            window.openNewChat(local = true, projectKey = null)
            assertEquals(local, window.newChat)
        }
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
    fun draftLabelsKeepTheExactChoiceWhenOtherDefinitionsShareItsName() {
        val profiles = listOf(
            UiaProfile("active", "Ari", true),
            UiaProfile("other", "Zoe", false),
            UiaProfile("chosen", "Ari", false),
        )
        val options = draftUiaOptions(profiles, "chosen", "active", "Unnamed")
        assertEquals(listOf(1, null, 2), options.map { it.ordinal })
        assertEquals(DraftUiaOption("chosen", "Ari", 2, true), options.single { it.effective })
        assertEquals("other", draftUiaOptions(profiles, null, "other", "Unnamed").single { it.effective }.id)
        assertFalse(draftUiaOptions(profiles, "deleted", "active", "Unnamed").any { it.effective })
    }

    @Test
    fun longNamesKeepTheirDistinctEndingsAndSelectionWhenTheActiveProfileMoves() {
        val prefix = "Ari 👩‍💻 " + "abc".repeat(22)
        val first = UiaProfile("a", prefix + " East", false)
        val second = UiaProfile("b", prefix + " East", true)
        val other = UiaProfile("c", prefix + " West", false)
        val profiles = listOf(second, first, other)
        val options = draftUiaOptions(profiles, "a", "b", "Unnamed")
        assertEquals(profiles.map { it.name }, options.map { it.name })
        assertEquals(listOf(2, 1, null), options.map { it.ordinal })
        val picked = options.single { it.effective }
        assertEquals(DraftUiaOption("a", first.name, 1, true), picked)
        val changed = listOf(first.copy(active = true), second.copy(active = false), other)
        assertEquals(picked, draftUiaOptions(changed, "a", null, "Unnamed").single { it.effective })
    }

    @Test
    fun ambiguousDefinitionIdsCannotBecomeChoicesOrEnableSendingAnExplicitDraft() {
        val profiles = listOf(
            UiaProfile("same", "Ari", true),
            UiaProfile("same", "Zoe", false),
            UiaProfile(" ", "Other", false),
            UiaProfile("valid", "", false),
        )
        val options = draftUiaOptions(profiles, "same", "valid", "Unnamed")
        assertEquals(listOf(DraftUiaOption("valid", "Unnamed", null, false)), options)
        assertFalse(NewChatDraft(local = true, uiaId = "same").uiaReady(profiles))
        assertFalse(NewChatDraft(local = true, uiaId = " ").uiaReady(profiles))
    }

    @Test
    fun localUiaNamePresentationUsesTheNativeProjection() {
        val row = UiaProfile(id = "local-definition", name = "Ari 👩‍💻", active = true)
        assertEquals("Ari 👩‍💻", row.displayName("Unnamed"))
        assertEquals("Unnamed", row.copy(name = "").displayName("Unnamed"))
    }
}
