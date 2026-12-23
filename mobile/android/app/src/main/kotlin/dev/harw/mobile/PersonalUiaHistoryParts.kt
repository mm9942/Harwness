package dev.harw.mobile

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.isActive
import uniffi.harw_mobile_ffi.MobilePersonalUiaHistoryPage
import uniffi.harw_mobile_ffi.MobilePersonalUiaMessage
import uniffi.harw_mobile_ffi.MobilePersonalUiaMessageRole

internal fun MobilePersonalUiaMessage.hasNextPart() = truncated && !continuation.isNullOrBlank()

private const val MaxHistorySectionBytes = 16 * 1024

/**
 * Keep the original text and at most one additional section per visible message.
 * Only the current section can hold a usable continuation. Nothing survives a page change.
 */
internal class PersonalUiaHistoryRow(first: MobilePersonalUiaMessage, hasOlder: Boolean) {
    var lastTap: Long? = null
    val role = first.role
    val recordedAt = first.recordedAt
    val linkedAlert = first.linkedAlert && role == MobilePersonalUiaMessageRole.ASSISTANT
    val assistantInitiated = first.assistantInitiated && role == MobilePersonalUiaMessageRole.ASSISTANT
    val text = first.text
    val files = first.files.takeIf { role == MobilePersonalUiaMessageRole.USER }
    /** Null means unknown, not that no tool was used. */
    val tools = first.tools.takeIf { role == MobilePersonalUiaMessageRole.ASSISTANT }
    private val firstNotice = personalUiaHistoryNotice(first, hasOlder)
    var expired by mutableStateOf(false)
        private set
    val notice: Int? get() = if (expired) R.string.personal_uia_history_expired else firstNotice
    var section by mutableStateOf(Section(first, 1))
        private set
    var failed by mutableStateOf(false)
        private set

    class Section(val message: MobilePersonalUiaMessage, val number: Int)

    fun finish(next: MobilePersonalUiaMessage?) {
        if (next == null || next.role != role || next.recordedAt != recordedAt ||
            next.assistantInitiated != assistantInitiated || next.text.isEmpty() || next.text.length > MaxHistorySectionBytes ||
            next.text.encodeToByteArray().size > MaxHistorySectionBytes ||
            (next.continuation != null && (!next.hasNextPart() || next.continuation == section.message.continuation))
        ) {
            failed = true
        } else {
            section = Section(next, section.number + 1)
        }
    }

    fun noteSelector(): String? {
        val message = section.message
        if (expired || failed || section.number != 1 || message.truncated || message.continuation != null ||
            !validNoteText(message.text)) return null
        return message.noteSelector?.takeIf { it.isNotBlank() }
    }

    fun expire() {
        val last = section.message
        if (!last.hasNextPart()) return
        section = Section(last.copy(continuation = null), section.number)
        expired = true
    }
}

internal class PersonalUiaPartRead(val row: PersonalUiaHistoryRow, val from: PersonalUiaHistoryRow.Section) {
    var started = false
}

internal class PersonalUiaHistoryView(
    page: MobilePersonalUiaHistoryPage,
    val interactive: Boolean,
    val permit: PersonalUiaComposerPermit?,
    private val slot: Any,
) {
    var expired by mutableStateOf(false)
        private set
    private val older = page.hasOlder
    val hasOlder: Boolean get() = older && !expired
    val rows = page.messages.map { PersonalUiaHistoryRow(it, hasOlder) }
    var opened by mutableStateOf<PersonalUiaHistoryRow?>(null)
        private set
    var pending by mutableStateOf<PersonalUiaPartRead?>(null)
        private set

    fun selected(currentSlot: Any?): Boolean = slot === currentSlot

    /** Text comes from a freshly authorized writable page. Rust matches both
     * message IDs plus the text digest against the original in-memory receipt. */
    fun verifiedCycleRequest(currentSlot: Any, verify: (String) -> Boolean): String? {
        val fresh = permit ?: return null
        if (!interactive || expired || fresh.used || fresh.invalidated || !selected(currentSlot) || rows.size < 2) {
            return null
        }
        val user = rows[rows.lastIndex - 1]
        if (user.role != MobilePersonalUiaMessageRole.USER || user.section.message.truncated ||
            rows.last().role != MobilePersonalUiaMessageRole.ASSISTANT || rows.last().assistantInitiated
        ) return null
        return user.text.takeIf(verify)
    }

    /** A manual page switch may also suspend a live, unused composer. */
    fun draftForReload(currentSlot: Any?): PersonalUiaRetainedDraft? {
        val prior = permit ?: return null
        if (!selected(currentSlot) || prior.used || prior.draft.isEmpty()) return null
        return PersonalUiaRetainedDraft(slot, prior.draft)
    }

    fun retainedDraft(currentSlot: Any?): PersonalUiaRetainedDraft? {
        val prior = permit ?: return null
        if (!selected(currentSlot) || !expired || !prior.invalidated || prior.used || prior.draft.isEmpty()) return null
        return PersonalUiaRetainedDraft(slot, prior.draft)
    }

    fun openLatest(row: PersonalUiaHistoryRow, from: PersonalUiaHistoryRow.Section, now: Long) {
        if (opened != null || row !in rows || row.section !== from || from.number == 1) return
        row.lastTap = now
        opened = row
    }

    fun close() {
        if (pending == null) opened = null
    }

    fun request(
        row: PersonalUiaHistoryRow,
        from: PersonalUiaHistoryRow.Section,
        now: Long,
        doubleTapMillis: Long,
    ): Boolean {
        if (expired || pending != null || row !in rows || row.section !== from || !from.message.hasNextPart()) return false
        if ((from.number == 1 && opened != null) || (from.number > 1 && opened !== row)) return false
        if (row.lastTap?.let { now - it <= doubleTapMillis } == true) return false
        row.lastTap = now
        opened = row
        pending = PersonalUiaPartRead(row, from)
        return true
    }

    // One explicit tap owns a single native read. Never retry a consumed identifier.
    suspend fun load(
        read: PersonalUiaPartRead,
        current: () -> Boolean,
        fetch: suspend (String, Boolean) -> MobilePersonalUiaMessage?,
    ) {
        if (pending !== read || read.started) return
        read.started = true
        var result: MobilePersonalUiaMessage? = null
        try {
            if (!currentCoroutineContext().isActive || !current()) return
            val continuation = read.from.message.continuation ?: return
            result = fetch(continuation, interactive)
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            // The token may already be spent. Only an explicit history refresh starts over.
        } finally {
            if (pending === read) {
                val active = currentCoroutineContext().isActive && current()
                read.row.finish(result.takeIf { active })
                if (read.row.failed) {
                    // A failed native read can drop the carrier for the entire page.
                    // Keep the text, discard every cursor and retire this page’s proof.
                    expired = true
                    rows.forEach { it.expire() }
                    permit?.invalidate()
                }
                pending = null
                if (!active) opened = null
            }
        }
    }
}
