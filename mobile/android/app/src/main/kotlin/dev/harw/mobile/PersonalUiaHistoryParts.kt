package dev.harw.mobile

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.isActive
import uniffi.harw_mobile_ffi.MobilePersonalUiaHistoryPage
import uniffi.harw_mobile_ffi.MobilePersonalUiaMessage

internal fun MobilePersonalUiaMessage.hasNextPart() = truncated && !continuation.isNullOrBlank()

private const val MaxHistorySectionBytes = 16 * 1024

/**
 * Keep the original text and at most one additional section per visible message.
 * Only the current section can hold a usable continuation. Nothing survives a page change.
 */
internal class PersonalUiaHistoryRow(first: MobilePersonalUiaMessage, hasOlder: Boolean) {
    var lastTap: Long? = null
    val role = first.role
    val text = first.text
    val notice = personalUiaHistoryNotice(first, hasOlder)
    var section by mutableStateOf(Section(first, 1))
        private set
    var failed by mutableStateOf(false)
        private set

    class Section(val message: MobilePersonalUiaMessage, val number: Int)

    fun finish(next: MobilePersonalUiaMessage?) {
        if (next == null || next.role != role || next.text.isEmpty() || next.text.length > MaxHistorySectionBytes ||
            next.text.encodeToByteArray().size > MaxHistorySectionBytes ||
            (next.continuation != null && (!next.hasNextPart() || next.continuation == section.message.continuation))
        ) {
            failed = true
            section = Section(MobilePersonalUiaMessage(role, text, truncated = true, continuation = null), 1)
        } else {
            section = Section(next, section.number + 1)
        }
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
    val hasOlder = page.hasOlder
    val rows = page.messages.map { PersonalUiaHistoryRow(it, hasOlder) }
    var opened by mutableStateOf<PersonalUiaHistoryRow?>(null)
        private set
    var pending by mutableStateOf<PersonalUiaPartRead?>(null)
        private set

    fun selected(currentSlot: Any?): Boolean = slot === currentSlot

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
        if (pending != null || row !in rows || row.section !== from || !from.message.hasNextPart()) return false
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
                pending = null
                if (!active) opened = null
            }
        }
    }
}
