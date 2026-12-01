package dev.harw.mobile

import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.ConnectionRoute
import uniffi.harw_mobile_ffi.MobileCommandSource
import uniffi.harw_mobile_ffi.MobileCore
import uniffi.harw_mobile_ffi.MobileTerminalSource
import uniffi.harw_mobile_ffi.ServerProfile

/** The current enrolled phone and its protected Onion carrier, independent of domain grants. */
internal data class PinnedOnionAnchor(
    val profile: ServerProfile, val device: String, val generation: Long, val reset: Long,
) {
    companion object {
        fun of(state: WorkspaceState): PinnedOnionAnchor? {
            if (state.local || !state.online || state.activeRoute != ConnectionRoute.ONION ||
                state.setupPending || state.forgetRequired || state.forgetting) return null
            return PinnedOnionAnchor(
                state.profile?.takeIf { it.onion != null } ?: return null,
                state.deviceNodeId ?: return null,
                state.generation ?: return null,
                state.sessionResetEpoch,
            )
        }
    }
}

internal class PinnedOnionAccess(
    val anchor: PinnedOnionAnchor,
    val states: StateFlow<WorkspaceState>,
    private val pins: CloudFilePins,
    private val privateDirectory: String,
    private val core: MobileCore,
    private val sameCore: () -> Boolean,
) {
    private val owner = anchor.device + "/" + anchor.profile.chatgptGatewayScope()
    val pinChanges = pins.changes

    fun current(): Boolean = sameCore() && PinnedOnionAnchor.of(states.value) == anchor

    fun current(pin: ServerProfile): Boolean = current() &&
        (pin === anchor.profile || pins.hasCurrentPin(owner, pin))

    suspend fun sources(): List<ServerProfile> = withContext(Dispatchers.IO) {
        listOf(anchor.profile) + pins.all(owner).values
            .filter { it.onion != null && it.serverNodeId != anchor.profile.serverNodeId }
    }

    fun openCommands(pin: ServerProfile): MobileCommandSource? {
        if (!current(pin)) return null
        return core.operatorCommandSource(anchor.profile, pin, privateDirectory)
    }

    fun openTerminal(pin: ServerProfile): MobileTerminalSource? {
        if (!current(pin)) return null
        return core.remoteTerminalSource(anchor.profile, pin, privateDirectory)
    }

    fun lease(pin: ServerProfile, retire: () -> Unit): AutoCloseable? =
        if (pin === anchor.profile) AutoCloseable {} else pins.leasePin(owner, pin, retire)
}
