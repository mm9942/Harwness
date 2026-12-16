package dev.harw.mobile

import uniffi.harw_mobile_ffi.MobilePersonalUiaActivityReference
import uniffi.harw_mobile_ffi.MobilePersonalUiaAvailability
import uniffi.harw_mobile_ffi.MobilePersonalUiaMessage
import uniffi.harw_mobile_ffi.MobilePersonalUiaPendingSend
import uniffi.harw_mobile_ffi.MobilePersonalUiaReceipt
import uniffi.harw_mobile_ffi.MobilePersonalUiaVisit

internal class PersonalUiaAccess(
    private val visit: MobilePersonalUiaVisit,
    private val current: () -> Boolean,
    val recoveredReceipt: MobilePersonalUiaReceipt? = null,
    val recoveryTicket: Long? = null,
    val reopenedSlot: PersonalUiaReopenSlot? = null,
    val recoveredCycle: PersonalUiaSavedCycle? = null,
) {
    fun presentation() = if (current()) visit.presentation() else null

    fun reference() = if (current()) visit.selection() else null

    suspend fun personaRevision(entry: PersonalUiaEntry): ULong? {
        fun matches() = presentation()?.availability == MobilePersonalUiaAvailability.AVAILABLE &&
            reference()?.use { it.sameReference(entry.reference) } == true
        if (!matches()) return null
        return visit.personaRevision().takeIf { matches() }
    }

    fun importActivity(document: ByteArray) = if (current()) visit.importActivity(document) else null

    suspend fun activity(reference: MobilePersonalUiaActivityReference) =
        if (current()) visit.readActivity(reference).takeIf { current() } else null

    suspend fun history(older: Boolean, interactive: Boolean, slot: Any): PersonalUiaHistoryView? {
        var succeeded = false
        try {
            if (!current()) return null
            if (!interactive) {
                val page = visit.history(older)
                if (!current() || visit.presentation() == null) return null
                succeeded = true
                return PersonalUiaHistoryView(page, interactive, null, slot)
            }
            val page = visit.conversation(older)
            if (!current() || visit.presentation() == null) return null
            val permit = if (!older && page.canSubmit && canSubmitNow()) PersonalUiaComposerPermit() else null
            succeeded = true
            return PersonalUiaHistoryView(page.history, interactive, permit, slot)
        } finally {
            if (!succeeded) retire()
        }
    }

    suspend fun historyPart(continuation: String, interactive: Boolean): MobilePersonalUiaMessage? {
        if (!current()) return null
        return visit.historyPart(continuation, interactive).takeIf { current() && visit.presentation() != null }
    }

    /** Recreating a foreground visit never brings back a preview or a start proof. */
    fun reopenCycle(entry: PersonalUiaEntry, page: PersonalUiaHistoryView): PersonalUiaCycle? {
        val sender = entry.completedReceipt ?: return null
        val text = page.verifiedCycleRequest(entry.slot) { candidate ->
            current() && visit.resumeCycleRequest(sender.handle, candidate)
        } ?: return null
        return PersonalUiaCycle(sender, text, ::discardCycle)
    }

    fun canPreviewCycle(receipt: MobilePersonalUiaReceipt): Boolean =
        current() && visit.canPreviewCycle(receipt)

    suspend fun previewCycle(receipt: MobilePersonalUiaReceipt): PersonalUiaCycleOffer<MobilePersonalUiaActivityReference> {
        check(canPreviewCycle(receipt))
        val preview = visit.cycleStartPreview(receipt)
        return PersonalUiaCycleOffer(
            preview.previewId, preview.activity, preview.activityDocument,
            preview.readTargets, preview.checks, preview.tokenBudget,
            preview.dueAt, preview.expiresAt, preview.validUntil,
        )
    }

    suspend fun startCycle(id: String) = if (current()) visit.cycleStartConfirm(id) else error("Visit retired")

    fun discardCycle(id: String) = visit.discardCycleStartPreview(id)

    fun canSubmitNow(): Boolean = current() && visit.canSubmit()

    fun prepareSubmit(text: String): MobilePersonalUiaPendingSend? =
        if (canSubmitNow()) visit.prepareSubmit(text) else null

    fun retire() = visit.retire()
}
