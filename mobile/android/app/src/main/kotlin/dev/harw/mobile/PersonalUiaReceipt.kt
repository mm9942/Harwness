package dev.harw.mobile

import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.MobilePersonalUiaReceipt
import uniffi.harw_mobile_ffi.ServerProfile

/** Profile selection and identity survive a transport reconnect. */
internal data class PersonalUiaReceiptScope(
    val profile: ServerProfile,
    val visit: SessionProfileVisit,
    val deviceNodeId: String,
)

internal fun WorkspaceState.personalUiaReceiptScope(): PersonalUiaReceiptScope? {
    if (local || forgetting || forgetRequired || phase == ConnectionPhase.REVOKED) return null
    return PersonalUiaReceiptScope(
        profile ?: return null,
        profileVisit() ?: return null,
        deviceNodeId ?: return null,
    )
}

/** This process-local slot holds no draft, request identifier, or displayed name. */
internal class PersonalUiaReceiptEntry(
    val scope: PersonalUiaReceiptScope,
    val selection: Any,
    val handle: MobilePersonalUiaReceipt,
)
