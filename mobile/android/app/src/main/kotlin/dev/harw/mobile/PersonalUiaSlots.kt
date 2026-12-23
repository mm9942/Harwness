package dev.harw.mobile

import androidx.compose.runtime.Composable
import androidx.compose.runtime.key
import uniffi.harw_mobile_ffi.MobilePersonalUiaFunction as Function

/**
 * What both assistant screens can give a panel. This is a new object on every
 * composition: a panel remembers its state by [access], entry.slot and
 * entry.reference, never by these props. It rechecks [current] after each
 * suspension and before each change.
 */
internal class PersonalUiaSlotProps(
    val access: PersonalUiaAccess,
    val entry: PersonalUiaEntry,
    val name: String,
    val coordinator: String,
    val current: () -> Boolean,
    val idle: () -> Boolean,
    val canChange: () -> Boolean,
    val onProtect: () -> Unit,
    val onRetire: (Int) -> Unit,
    /** Opens a session of this coordinator. False means it is not available here. */
    val onOpenSession: ((String) -> Boolean)? = null,
    /** Puts text in the empty chat draft. It never sends. False means the draft is not free. */
    val onDraft: ((String) -> Boolean)? = null,
)

/** The panel of one function. It fills only the places it needs. */
internal class PersonalUiaSlot(
    /** In the header row. */
    val header: (@Composable (PersonalUiaSlotProps) -> Unit)? = null,
    /** On the assistant page. */
    val content: (@Composable (PersonalUiaSlotProps) -> Unit)? = null,
    /** After the management buttons. */
    val management: (@Composable (PersonalUiaSlotProps) -> Unit)? = null,
    /** Below one message. */
    val message: (@Composable (PersonalUiaSlotProps, PersonalUiaHistoryRow) -> Unit)? = null,
)

// A later package replaces only its own line, for example with a val from its
// PersonalUia<Name>.kt. A function without a panel stays hidden even when offered.
private fun panel(function: Function): PersonalUiaSlot? = when (function) {
    Function.LIVE -> null
    Function.NOTICES -> personalUiaNoticesSlot
    Function.APPROVALS -> personalUiaApprovalsSlot
    Function.WORK_LIST -> personalUiaWorkListSlot
    Function.WORK_CONTROL -> personalUiaWorkControlSlot
    Function.POLICY -> personalUiaPolicySlot
    Function.CHAT_SETTINGS -> personalUiaChatSettingsSlot
    Function.PERSONA_EDITOR -> personalUiaPersonaEditorSlot
    Function.LEARNING_CONTROL -> personalUiaLearningSlot
    Function.PROPOSALS -> personalUiaProposalsSlot
    Function.THREADS -> null
    Function.TRANSCRIPT -> personalUiaTranscriptSlot
    Function.ATTACHMENTS -> personalUiaAttachmentsSlot
    Function.TOPICS -> personalUiaTopicsSlot
    Function.WATCHES -> personalUiaWatchesSlot
    Function.CONTACT -> personalUiaContactSlot
    Function.DEVICES -> personalUiaDevicesSlot
    Function.MEMORY_PROFILE -> personalUiaMemoryProfileSlot
    Function.REMEMBER -> personalUiaRememberSlot
    Function.RESULT_DECISION -> personalUiaResultDecisionSlot
    Function.PROVISIONING -> personalUiaProvisioningSlot
    Function.TEAMS -> null
    Function.DEFENSE -> null
    Function.SESSIONS -> personalUiaSessionsSlot
    Function.PROJECTS -> null
    Function.CAPABILITIES -> personalUiaCapabilitiesSlot
}

/** The offered functions of one visit. Nothing is laid out for any other function. */
internal class PersonalUiaSlots(private val props: PersonalUiaSlotProps) {
    private val offered = props.access.offeredFunctions()
        .mapNotNull { function -> panel(function)?.let { function to it } }

    @Composable
    fun Header() = Each { it.header?.invoke(props) }

    @Composable
    fun Content() = Each { it.content?.invoke(props) }

    @Composable
    fun Management() = Each { it.management?.invoke(props) }

    @Composable
    fun Message(row: PersonalUiaHistoryRow) = Each(row) { it.message?.invoke(props, row) }

    // State of one function never carries over to another visit, UIA or message.
    @Composable
    private fun Each(row: PersonalUiaHistoryRow? = null, show: @Composable (PersonalUiaSlot) -> Unit) {
        offered.forEach { (function, slot) ->
            key(function, props.access, props.entry.slot, row) { show(slot) }
        }
    }
}
