package dev.harw.mobile

import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.UiaProfile

internal data class LocalPersonalUiaChoice(val id: String, val name: String)

internal data class LocalPersonalUiaSource(
    val deviceNodeId: String?,
    val sessionResetEpoch: Long,
    val generation: Long?,
)

/** Reading the app's definitions works before the local host has started. */
internal fun WorkspaceState.localPersonalUiaSource(): LocalPersonalUiaSource? {
    if (!local || !canSetUp || stopping || forgetting || phase == ConnectionPhase.REVOKED) return null
    return LocalPersonalUiaSource(deviceNodeId, sessionResetEpoch, generation)
}

internal fun localPersonalUiaChoices(profiles: List<UiaProfile>): List<LocalPersonalUiaChoice> {
    // Session assignment uses only the exact definition ID. A duplicate cannot
    // identify which definition the user selected, even if the names differ.
    val counts = profiles.groupingBy { it.id }.eachCount()
    return profiles.mapNotNull { profile ->
        if (profile.id.isBlank() || counts[profile.id] != 1) null
        else LocalPersonalUiaChoice(profile.id, profile.name)
    }
}
