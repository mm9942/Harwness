package dev.harw.mobile

import androidx.compose.ui.text.input.TextFieldValue

// Main-thread adapter to SpeechDraftTransfer from Voice Runtime Patch C.
// This interface projects live host evidence. A local pin alone cannot authorize delivery.
internal interface PersonalVoiceGrant {
    // Return null after credential, target, grant, attachment, model, or edit changes.
    fun pin(): SpeechDraftPin?
    // Check that this event belongs to the already verified, once-consumed receipt.
    fun owns(event: SpeechEvent.Verified, original: SpeechDraftPin): Boolean
    // Check the original identities and the sole allowed +1 insertion revision atomically.
    // Only the existing UIA owner may authorize this exact local handoff once.
    fun approveInserted(original: SpeechDraftPin, event: SpeechEvent.Verified, exactText: String): Boolean
}

internal class PersonalVoiceEditor(
    val permit: PersonalUiaComposerPermit,
    val onInserted: (String, Int) -> Unit,
    val dispatch: (String) -> Unit,
)

internal class PersonalSpeechLink private constructor(
    private val initial: SpeechDraftPin,
    private val localRevision: Long,
    private val grant: PersonalVoiceGrant,
    private val editor: PersonalVoiceEditor,
    private val eligible: () -> Boolean,
) {
    private var pending: SpeechDraftTransfer? = null
    private var requested: SpeechIntent? = null
    private var closed = false

    companion object {
        fun open(
            draft: TextFieldValue, grant: PersonalVoiceGrant, editor: PersonalVoiceEditor,
            eligible: () -> Boolean,
        ): PersonalSpeechLink? {
            val initial = grant.pin() ?: return null
            val permit = editor.permit
            if (initial.permit !== permit || permit.used || permit.invalidated || !eligible() ||
                permit.draft != draft.text || draft.composition != null ||
                initial.start != draft.selection.min || initial.end != draft.selection.max ||
                initial.revision !in 0L until Long.MAX_VALUE || permit.voiceEditRevision == Long.MAX_VALUE
            ) return null
            return PersonalSpeechLink(initial, permit.voiceEditRevision, grant, editor, eligible)
        }
    }

    private fun live(): SpeechDraftPin? {
        val permit = editor.permit
        if (closed || permit.used || permit.invalidated || !eligible() ||
            localRevision != permit.voiceEditRevision) return null
        return grant.pin()?.takeIf { initial.matches(it) }
    }

    fun arm(intent: SpeechIntent): Boolean {
        if (requested != null || live() == null) return false
        requested = intent
        pending = SpeechDraftTransfer(initial, intent == SpeechIntent.SEND)
        return true
    }

    fun finish(event: SpeechEvent.Verified, plain: Boolean): SpeechDelivery {
        val transfer = pending ?: return SpeechDelivery.DROPPED
        pending = null
        if (requested != event.intent || !validVoiceText(event.text) ||
            live() == null || !grant.owns(event, initial)) {
            transfer.cancel()
            return SpeechDelivery.DROPPED
        }
        val result = transfer.finish(event.text, ::live) { before, text ->
            val permit = editor.permit
            if (!closed && plain && requested == SpeechIntent.SEND && text == event.text &&
                permit.voiceEditRevision == localRevision + 1L && permit.draft == text &&
                !permit.used && !permit.invalidated && grant.approveInserted(before, event, text)
            ) editor.dispatch(text)
        }
        if (result == SpeechDelivery.DRAFT && !closed && !editor.permit.invalidated && !editor.permit.used) {
            editor.onInserted(editor.permit.draft, initial.start + event.text.length)
        }
        return result
    }

    fun close() {
        closed = true
        pending?.cancel()
        pending = null
    }
}
