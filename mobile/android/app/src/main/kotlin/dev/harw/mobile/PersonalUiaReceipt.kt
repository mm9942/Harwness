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

/** One unresolved receipt has priority over changing the saved selection. */
internal fun personalUiaSelectionKeepsReceipt(
    pendingSlot: Any?, previousSlot: Any?, sameReference: Boolean, reauthorized: Boolean,
): Boolean = pendingSlot == null || pendingSlot === previousSlot && (sameReference || reauthorized)

/** An unresolved send temporarily hides the previous pair, even for an open file picker. */
internal fun personalUiaWorkReceiptCurrent(requested: Any?, selected: Any?, pending: Boolean): Boolean =
    !pending && requested != null && requested === selected

/** Only a confirmed pair supersedes the last one, even when it has no exportable reference. */
internal fun <R : Any> replacePersonalUiaWorkReceipt(
    previous: R?, confirmed: R, hasReference: Boolean, purge: (R) -> Unit,
): R? {
    if (previous != null && previous !== confirmed) purge(previous)
    if (hasReference) return confirmed
    purge(confirmed)
    return null
}

/** This process-local slot holds no draft, request identifier, or displayed name. */
internal class PersonalUiaReceiptEntry(
    val scope: PersonalUiaReceiptScope,
    val selection: Any,
    val handle: MobilePersonalUiaReceipt,
)
