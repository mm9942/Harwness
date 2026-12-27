package dev.harw.mobile

import android.icu.text.BreakIterator
import java.util.Locale

/** Main-thread only. The owner replaces visit on credential or destination change
 * and capture on every gesture. A revision changes on each edit, even an undo. */
internal class SpeechDraftPin(
    val permit: PersonalUiaComposerPermit,
    val visit: Any,
    val capture: Any,
    val revision: Long,
    val start: Int,
    val end: Int,
    val plainSend: Boolean,
) {
    fun matches(other: SpeechDraftPin): Boolean =
        permit === other.permit && visit === other.visit && capture === other.capture &&
            revision == other.revision && start == other.start && end == other.end
}

private fun speechBounds(text: String, from: Int, until: Int): Boolean {
    if (from !in 0..text.length || until !in from..text.length) return false
    val iter = BreakIterator.getCharacterInstance(Locale.ROOT)
    iter.setText(text)
    return iter.isBoundary(from) && iter.isBoundary(until)
}

internal enum class SpeechDelivery { DROPPED, DRAFT, DISPATCHED, UNKNOWN }

/** The host has already authenticated the receipt and atomically consumed its
 * delivery ID. Only the existing UIA owner may actually consume the permit. */
internal class SpeechDraftTransfer(
    private val pin: SpeechDraftPin,
    private val sendRequested: Boolean,
) {
    private var original: String? = pin.permit.draft

    fun cancel() { original = null }

    /** Call synchronously on the UI thread. live() returns null if paused,
     * stale, locked, superseded, unauthorized or not in the foreground.
     * dispatchIfCurrent rechecks all live controls, including command policy.
     * It must use UIA's regular once-only dispatch and never retry on error. */
    fun finish(
        finalText: String,
        live: () -> SpeechDraftPin?,
        dispatchIfCurrent: (SpeechDraftPin, String) -> Unit,
    ): SpeechDelivery {
        val before = original ?: return SpeechDelivery.DROPPED
        original = null
        val actual = live() ?: return SpeechDelivery.DROPPED
        if (!pin.matches(actual) || pin.revision < 0 || pin.revision == Long.MAX_VALUE ||
            !validPersonalUiaMessage(finalText) || before.length > 4096 ||
            !speechBounds(before, pin.start, pin.end)
        ) return SpeechDelivery.DROPPED
        val merged = before.replaceRange(pin.start, pin.end, finalText)
        if (!speechBounds(merged, pin.start, pin.start + finalText.length) ||
            !pin.permit.acceptDocument(before, merged)
        ) return SpeechDelivery.DROPPED
        if (!sendRequested || before.isNotEmpty() || !pin.plainSend || !actual.plainSend ||
            merged.trimStart().startsWith("/") || merged.any {
                it.isISOControl() || Character.getType(it) == Character.FORMAT.toInt()
            }
        ) return SpeechDelivery.DRAFT
        return try {
            dispatchIfCurrent(actual, merged)
            if (pin.permit.used) SpeechDelivery.DISPATCHED else SpeechDelivery.DRAFT
        } catch (cancelled: java.util.concurrent.CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            SpeechDelivery.UNKNOWN
        }
    }
}

/** Reviewed replacement in the exact original dictated text. Never include
 * neighboring chat text. Export the ranges only inside the authorized vault. */
internal class SpeechEdit(val firstByte: Int, val endByte: Int, val replacement: String)

internal fun confirmedSpeechEdit(
    original: String, corrected: String, start: Int, end: Int,
): SpeechEdit? {
    if (!validPersonalUiaMessage(original) || !validPersonalUiaMessage(corrected) ||
        original == corrected || start >= end || !speechBounds(original, start, end)
    ) return null
    val right = corrected.length - (original.length - end)
    if (right <= start || !speechBounds(corrected, start, right) ||
        !corrected.startsWith(original.substring(0, start)) ||
        !corrected.endsWith(original.substring(end))
    ) return null
    val term = corrected.substring(start, right)
    val previous = original.substring(start, end)
    if (listOf(previous, term).any { it.isBlank() || it.any { ch -> ch.isISOControl() } ||
        it.encodeToByteArray().size > 96 }) return null
    val first = original.substring(0, start).encodeToByteArray().size
    return SpeechEdit(first, first + previous.encodeToByteArray().size, term)
}
