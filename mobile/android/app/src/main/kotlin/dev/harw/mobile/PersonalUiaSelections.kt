package dev.harw.mobile

import uniffi.harw_mobile_ffi.MobilePersonalUiaActivityReference
import uniffi.harw_mobile_ffi.MobilePersonalUiaSelection

internal const val MaxPersonalUiaSelections = 16

internal class PersonalUiaEntry(
    val scope: PersonalUiaReceiptScope,
    val reference: MobilePersonalUiaSelection,
    val slot: Any = Any(),
    val source: PersonalUiaSource? = null,
    val verifiedName: String? = null,
    val activity: MobilePersonalUiaActivityReference? = null,
    val completedReceipt: PersonalUiaReceiptEntry? = null,
) {
    fun nameFor(current: PersonalUiaSource?): String? = verifiedName.takeIf { current != null && current == source }

    fun withoutPresentation() = PersonalUiaEntry(scope, reference, slot, activity = activity, completedReceipt = completedReceipt)

    fun withActivity(value: MobilePersonalUiaActivityReference?) =
        PersonalUiaEntry(scope, reference, slot, source, verifiedName, value, completedReceipt)

    fun withCompletedReceipt(value: PersonalUiaReceiptEntry) =
        PersonalUiaEntry(scope, reference, slot, source, verifiedName, activity, value)
}

internal data class PersonalUiaSelections(
    val entries: List<PersonalUiaEntry> = emptyList(),
    val selectedSlot: Any? = null,
) {
    val selected: PersonalUiaEntry? get() = entries.firstOrNull { it.slot === selectedSlot }
}
