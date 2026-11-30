package dev.harw.mobile

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue

internal sealed interface VpnAction {
    data object Setup : VpnAction
    data class Start(val profile: String, val settings: VpnProfileSettings) : VpnAction
}

/** Owned by the activity's window model while Android displays its consent dialog. */
internal class VpnAuthorization {
    private var action by mutableStateOf<VpnAction?>(null)
    val pending get() = action != null

    fun request(next: VpnAction, launchIfRequired: () -> Boolean, onReady: (VpnAction) -> Unit) {
        if (pending) return
        action = next
        try {
            if (launchIfRequired()) return
        } catch (error: Exception) {
            action = null
            throw error
        }
        action = null
        onReady(next)
    }

    fun finish(granted: Boolean, profile: String?): VpnAction? {
        val requested = action
        action = null
        if (!granted) return null
        return if (requested is VpnAction.Start && requested.profile != profile) VpnAction.Setup else requested
    }
}
