package dev.harw.mobile

import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.input.TextFieldValue

// Main-thread UI boundary. One owner per live visit AND editor, never keyed by display name.
// A take snapshots the exact draft revision and approved destination when created.
// None of these types is a wire format, a job issuer, or an Android saved-state object.
internal interface VoiceOwner {
    fun current(): Boolean
    fun open(draft: TextFieldValue, report: (VoiceSignal) -> Unit): VoiceTake?
}

internal interface VoiceTake {
    // All operations are non-blocking. Recheck authority at each effect.
    fun current(): Boolean
    fun allowsDirectSend(): Boolean
    fun start()
    fun transcribe()
    fun sendTranscript()
    // Compare-and-set through the existing owner's validation and edit path only.
    fun applyDraft(candidate: TextFieldValue): Boolean
    // Idempotent. Fence synchronously and request release on the serial capture worker.
    // Cancel uncommitted work. Leave committed delivery and reconciliation with its owner.
    fun close()
}

internal sealed interface VoiceSignal {
    data object Started : VoiceSignal
    data object EditOnly : VoiceSignal
    data object Dispatch : VoiceSignal
    class Preview(val text: String) : VoiceSignal
    class Meter(val capturedMs: Long, val peak: Float) : VoiceSignal
    class Progress(val percent: Int) : VoiceSignal
    class Final(val text: String) : VoiceSignal
    class PersonalDone(val outcome: SpeechDelivery) : VoiceSignal
    data object Delivered : VoiceSignal
    data object Expired : VoiceSignal
    data object Silent : VoiceSignal
    data object Failed : VoiceSignal
    data object Uncertain : VoiceSignal
}

internal enum class VoicePhase { EDIT, STARTING, LIVE, TRANSCRIBING, PREPARING_SEND, SENDING }
internal enum class VoiceNotice { ALLOW, DENIED, UNAVAILABLE, INVALID, UNCERTAIN, INSERTED, SENT, SILENT, EXPIRED, CONTINUE, HANDED_OFF }

internal data class VoiceView(
    val phase: VoicePhase = VoicePhase.EDIT,
    val notice: VoiceNotice? = null,
    val capturedMs: Long = 0,
    val peaks: List<Float> = emptyList(),
    val percent: Int? = null,
    val directAllowed: Boolean = false,
    val preview: String? = null,
) {
    override fun toString() = "VoiceView($phase)"
    val active get() = phase != VoicePhase.EDIT
    val canFinish get() = capturedMs > 0 && phase == VoicePhase.LIVE
}

internal fun validVoiceText(text: String): Boolean =
    text.length <= 16_384 && text.isNotBlank() &&
        text.none { it.isISOControl() && it != '\n' } &&
        runCatching { text.encodeToByteArray(throwOnInvalidSequence = true).size <= 16_384 }
            .getOrDefault(false)

internal fun insertSpeech(field: TextFieldValue, speech: String): TextFieldValue? {
    if (!validVoiceText(speech)) return null
    fun splitsPair(index: Int) = index > 0 && index < field.text.length &&
        field.text[index - 1].isHighSurrogate() && field.text[index].isLowSurrogate()
    if (splitsPair(field.selection.min) || splitsPair(field.selection.max)) return null
    val phrase = speech.trim()
    if (phrase.isEmpty() || field.composition != null) return null
    val left = field.text.substring(0, field.selection.min)
    val right = field.text.substring(field.selection.max)
    val before = if (left.lastOrNull()?.isLetterOrDigit() == true && phrase.first().isLetterOrDigit()) " " else ""
    val after = if (right.firstOrNull()?.isLetterOrDigit() == true && phrase.last().isLetterOrDigit()) " " else ""
    val prefix = left + before + phrase
    return TextFieldValue(prefix + after + right, TextRange(prefix.length))
}

internal class VoiceController(
    private val owner: VoiceOwner,
    private val foreground: () -> Boolean,
    private val render: (VoiceView) -> Unit,
) {
    var view = VoiceView()
        private set
    private var ticket: Any? = null
    private var take: VoiceTake? = null
    private var original: TextFieldValue? = null
    private var segment = false

    private fun show(next: VoiceView) {
        view = next
        render(next)
    }

    fun notice(message: VoiceNotice?) {
        if (!view.active) show(VoiceView(notice = message))
    }

    fun begin(field: TextFieldValue) {
        if (view.active || !foreground() || !owner.current()) return
        if (field.composition != null) return notice(VoiceNotice.INVALID)
        val token = Any()
        ticket = token
        original = field
        segment = false
        show(VoiceView(VoicePhase.STARTING))
        // open only allocates. The first possible event is from start().
        val opened = try {
            owner.open(field) { if (ticket === token) receive(it) }
        } catch (_: RuntimeException) { null }
        if (ticket !== token) {
            opened?.close()
            return
        }
        take = opened
        if (opened == null) return finish(VoiceNotice.UNAVAILABLE)
        effect { it.start() }
    }

    private fun effect(action: (VoiceTake) -> Unit) {
        val live = take ?: return
        try {
            if (!foreground() || !owner.current() || !live.current()) return cancel()
            action(live)
        } catch (_: RuntimeException) {
            if (live === take) finish(failure())
        }
    }

    // Explicit pause finishes this segment to text. Resume needs another visible mic tap.
    fun transcribe(pauseAfter: Boolean = false) {
        if (view.canFinish) effect {
            segment = pauseAfter
            show(view.copy(phase = VoicePhase.TRANSCRIBING, directAllowed = false))
            it.transcribe()
        }
    }

    fun sendTranscript() {
        if (view.canFinish && view.directAllowed && original?.text?.isEmpty() == true) effect {
            if (!it.allowsDirectSend()) return@effect finish(VoiceNotice.UNAVAILABLE)
            show(view.copy(phase = VoicePhase.PREPARING_SEND, directAllowed = false))
            it.sendTranscript()
        }
    }

    private fun failure() = if (view.phase == VoicePhase.SENDING) VoiceNotice.UNCERTAIN else VoiceNotice.UNAVAILABLE

    fun revalidate() {
        if (view.active) effect { /* only the fresh owner and revision checks */ }
    }

    private fun receive(event: VoiceSignal) {
        // Expiry itself invalidates current(). Release this exact take even if already stale.
        if (event === VoiceSignal.Expired) {
            finish(if (view.phase == VoicePhase.SENDING) VoiceNotice.UNCERTAIN else VoiceNotice.EXPIRED)
            return
        }
        // The guarded synchronous insertion may already have consumed the previous permit.
        // This signal can only close the matching take and display a non-sensitive notice.
        if (event is VoiceSignal.PersonalDone) {
            finish(when (event.outcome) {
                SpeechDelivery.DROPPED -> VoiceNotice.INVALID
                SpeechDelivery.DRAFT -> if (segment) VoiceNotice.CONTINUE else VoiceNotice.INSERTED
                SpeechDelivery.DISPATCHED -> VoiceNotice.HANDED_OFF
                SpeechDelivery.UNKNOWN -> VoiceNotice.UNCERTAIN
            })
            return
        }
        handleCurrent(event)
    }

    private fun handleCurrent(event: VoiceSignal) = effect { live ->
        when (event) {
            VoiceSignal.Started -> if (view.phase == VoicePhase.STARTING)
                show(view.copy(phase = VoicePhase.LIVE,
                    directAllowed = original?.text?.isEmpty() == true && live.allowsDirectSend()))
            VoiceSignal.EditOnly -> if (view.phase != VoicePhase.SENDING)
                show(view.copy(phase = VoicePhase.TRANSCRIBING, directAllowed = false))
            VoiceSignal.Dispatch -> if (view.phase == VoicePhase.PREPARING_SEND)
                show(view.copy(phase = VoicePhase.SENDING, preview = null))
            is VoiceSignal.Preview -> if ((view.phase == VoicePhase.TRANSCRIBING ||
                view.phase == VoicePhase.PREPARING_SEND) && validVoiceText(event.text))
                show(view.copy(preview = event.text))
            is VoiceSignal.Meter -> if (view.phase == VoicePhase.LIVE &&
                event.capturedMs > view.capturedMs && event.peak.isFinite()) {
                show(view.copy(
                    capturedMs = event.capturedMs,
                    peaks = view.peaks.takeLast(63) + event.peak.coerceIn(0f, 1f),
                ))
            }
            is VoiceSignal.Progress -> if ((view.phase == VoicePhase.TRANSCRIBING ||
                view.phase == VoicePhase.PREPARING_SEND) &&
                event.percent in 0..100 && event.percent > (view.percent ?: -1))
                show(view.copy(percent = event.percent))
            is VoiceSignal.Final -> if (view.phase == VoicePhase.TRANSCRIBING) {
                val candidate = original?.let { insertSpeech(it, event.text) }
                ticket = null // even a synchronous callback cannot cause a second edit
                val accepted = candidate != null && live.applyDraft(candidate)
                finish(if (!accepted) VoiceNotice.INVALID else if (segment) VoiceNotice.CONTINUE else VoiceNotice.INSERTED)
            }
            VoiceSignal.Delivered -> if (view.phase == VoicePhase.SENDING) finish(VoiceNotice.SENT)
            VoiceSignal.Uncertain -> finish(failure())
            VoiceSignal.Silent -> finish(VoiceNotice.SILENT)
            VoiceSignal.Expired, is VoiceSignal.PersonalDone -> Unit
            VoiceSignal.Failed -> finish(VoiceNotice.UNAVAILABLE)
        }
    }

    fun cancel() {
        if (view.active) finish(if (view.phase == VoicePhase.SENDING) VoiceNotice.UNCERTAIN else null)
    }

    private fun finish(message: VoiceNotice?) {
        ticket = null
        original = null
        val old = take
        take = null
        try { old?.close() } finally { show(VoiceView(notice = message)) }
    }
}
