package dev.harw.mobile

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue

import uniffi.harw_mobile_ffi.MobilePersonalUiaActivityReference
import uniffi.harw_mobile_ffi.MobilePersonalUiaActivityStatus
import uniffi.harw_mobile_ffi.MobilePersonalUiaSelection

// Keep every authorized profile row selectable, including after switching repeatedly.
internal const val MaxPersonalUiaSelections = 64

/** A reopened chat starts on the saved slot. Only its own verified replacement may take over. */
internal class PersonalUiaReopenSlot(private val original: Any) {
    private var accepted: Any? = null

    fun matches(slot: Any): Boolean = slot === (accepted ?: original)

    fun bind(previous: Any?, next: Any): Boolean {
        if (previous !== original || accepted != null) return false
        accepted = next
        return true
    }
}

/** A status selector only. Native rechecks its binding when the encrypted checkpoint is opened. */
internal class PersonalUiaSavedCycle(val reference: MobilePersonalUiaActivityReference, val document: ByteArray)

internal class PersonalUiaEntry(
    val scope: PersonalUiaReceiptScope,
    val reference: MobilePersonalUiaSelection,
    val slot: Any = Any(),
    val source: PersonalUiaSource? = null,
    val verifiedName: String? = null,
    val activity: MobilePersonalUiaActivityReference? = null,
    val completedReceipt: PersonalUiaReceiptEntry? = null,
    val cycleDocument: ByteArray? = null,
) {
    // A transient verified projection, never part of recovery. Changing the
    // entry or clearing the foreground presentation drops this badge.
    var inbox by mutableStateOf<PersonalUiaBadge?>(null)

    // Unread notices, counted apart from the unread chat above and dropped
    // with the same presentation.
    var notices by mutableStateOf<PersonalUiaNoticeBadge?>(null)

    fun nameFor(current: PersonalUiaSource?): String? = verifiedName.takeIf { current != null && current == source }

    fun withoutPresentation() = PersonalUiaEntry(
        scope, reference, slot, activity = activity, completedReceipt = completedReceipt, cycleDocument = cycleDocument,
    )

    fun activityAnchor(
        source: PersonalUiaSource,
        reference: MobilePersonalUiaActivityReference? = activity,
    ) = PersonalUiaActivityAnchor(source, slot, reference)

    fun withActivity(value: MobilePersonalUiaActivityReference?, cycle: ByteArray? = null) =
        PersonalUiaEntry(scope, reference, slot, source, verifiedName, value, completedReceipt, cycle)

    fun withCompletedReceipt(value: PersonalUiaReceiptEntry?) =
        PersonalUiaEntry(scope, reference, slot, source, verifiedName, activity, value, cycleDocument)
}

/** Identifies the selected Activity before a read, import or reauthorization. */
internal class PersonalUiaActivityAnchor<Reference : Any>(
    val source: PersonalUiaSource,
    private val slot: Any,
    private val reference: Reference?,
) {
    fun matches(current: PersonalUiaActivityAnchor<Reference>?): Boolean =
        current != null && current.source == source && current.slot === slot && current.reference === reference
}

/** The result is meaningful only for the exact reference that produced it. */
internal class PersonalUiaActivityObservation<Reference : Any>(
    private val anchor: PersonalUiaActivityAnchor<Reference>,
    private val status: MobilePersonalUiaActivityStatus,
) {
    fun visible(enabled: Boolean, current: PersonalUiaActivityAnchor<Reference>?): MobilePersonalUiaActivityStatus? =
        status.takeIf { enabled && anchor.matches(current) }
}

internal data class PersonalUiaSelections(
    val entries: List<PersonalUiaEntry> = emptyList(),
    val selectedSlot: Any? = null,
) {
    val selected: PersonalUiaEntry? get() = entries.firstOrNull { it.slot === selectedSlot }
}
