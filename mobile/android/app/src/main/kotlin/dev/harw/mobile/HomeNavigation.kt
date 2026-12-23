package dev.harw.mobile

internal fun WorkspaceState.canStartLocalChatHost(): Boolean =
    local && !hasConnection && !stopping && canSetUp

// A phone without a server can browse its definitions before starting a model.
// Keep first-run and setup recovery ahead of the normal home screen.
internal fun localOnlyHomeAvailable(firstRunDone: Boolean, local: WorkspaceState, cloud: WorkspaceState): Boolean =
    firstRunDone && local.local && local.canSetUp && !local.stopping &&
        cloud.profile == null && cloud.canSetUp && !cloud.forgetting && cloud.setupError == null

// A paired phone can land on Connection before either host has started.
// The device definitions are available independently of both connections.
internal fun canBrowsePersonalUiasFromSetup(local: WorkspaceState, cloud: WorkspaceState): Boolean =
    local.localPersonalUiaSource() != null && !cloud.local && cloud.profile != null &&
        cloud.canSetUp && !cloud.forgetting && !cloud.stopping && !cloud.online &&
        cloud.phase != uniffi.harw_mobile_ffi.ConnectionPhase.REVOKED

internal enum class HomeAction {
    LocalAssistant,
    PersonalUia,
    Settings,
    Library,
    CloudLibrary,
    CloudFiles,
    OperatorCommands,
    RemoteTerminal,
    NewSession,
}

internal enum class CloudShortcutState { Available, Disconnected, Unsupported }

internal data class HomeShortcut(
    val action: HomeAction,
    val enabled: Boolean,
    val cloudState: CloudShortcutState? = null,
    val displayName: String? = null,
    val badge: PersonalUiaBadge? = null,
    val mode: AssistantMode? = null,
)

private fun cloudShortcut(action: HomeAction, online: Boolean, supported: Boolean): HomeShortcut {
    val state = when {
        !online -> CloudShortcutState.Disconnected
        !supported -> CloudShortcutState.Unsupported
        else -> CloudShortcutState.Available
    }
    return HomeShortcut(action, enabled = state == CloudShortcutState.Available, cloudState = state)
}

/** The caller supplies verified availability for the visible backend and selected profile. */
internal fun homeShortcuts(
    online: Boolean, canCreate: Boolean, creating: Boolean,
    privateLibrary: Boolean = false,
    viewingLocal: Boolean = true, cloudLibrary: Boolean = false,
    cloudFiles: Boolean = false, operatorCommands: Boolean = false, remoteTerminal: Boolean = false,
    localAssistant: Boolean = false, canPrepareLocalChat: Boolean = false,
    selectedPersonalUiaName: String? = null,
    selectedPersonalUiaBadge: PersonalUiaBadge? = null,
    selectedPersonalUiaMode: AssistantMode? = null,
): List<HomeShortcut> = buildList {
    // Opens the configured UIA of the phone or the server, even without an enrolled server.
    add(HomeShortcut(
        HomeAction.PersonalUia, enabled = true, displayName = selectedPersonalUiaName,
        badge = selectedPersonalUiaBadge.takeIf { selectedPersonalUiaName != null },
        mode = selectedPersonalUiaMode.takeIf { selectedPersonalUiaName != null },
    ))
    add(HomeShortcut(HomeAction.Settings, enabled = true))
    if (viewingLocal) {
        // The library opens the same private room.
        add(HomeShortcut(HomeAction.LocalAssistant, enabled = localAssistant, mode = AssistantMode.PrivateLocal))
        add(HomeShortcut(HomeAction.Library, enabled = privateLibrary))
    } else {
        add(cloudShortcut(HomeAction.CloudLibrary, online, cloudLibrary))
        add(HomeShortcut(HomeAction.CloudFiles, enabled = cloudFiles))
        if (remoteTerminal && online) add(HomeShortcut(HomeAction.RemoteTerminal, enabled = true))
        if (operatorCommands && online) add(HomeShortcut(HomeAction.OperatorCommands, enabled = true))
    }
    val canOpenDraft = if (online) canCreate else viewingLocal && canPrepareLocalChat
    add(HomeShortcut(HomeAction.NewSession, enabled = canOpenDraft && !creating))
}
