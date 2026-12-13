package dev.harw.mobile

internal enum class HomeAction {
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
): List<HomeShortcut> = buildList {
    add(HomeShortcut(HomeAction.PersonalUia, enabled = true))
    add(HomeShortcut(HomeAction.Settings, enabled = true))
    if (viewingLocal) add(HomeShortcut(HomeAction.Library, enabled = privateLibrary))
    else {
        add(cloudShortcut(HomeAction.CloudLibrary, online, cloudLibrary))
        add(HomeShortcut(HomeAction.CloudFiles, enabled = cloudFiles))
        if (remoteTerminal && online) add(HomeShortcut(HomeAction.RemoteTerminal, enabled = true))
        if (operatorCommands && online) add(HomeShortcut(HomeAction.OperatorCommands, enabled = true))
    }
    add(HomeShortcut(HomeAction.NewSession, enabled = online && canCreate && !creating))
}
