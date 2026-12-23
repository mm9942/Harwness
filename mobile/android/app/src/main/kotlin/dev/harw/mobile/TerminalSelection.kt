package dev.harw.mobile

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.geometry.Offset
import kotlin.math.abs
import uniffi.harw_mobile_ffi.MobileTerminalRow
import uniffi.harw_mobile_ffi.MobileTerminalText

/** One retained row. Padding is content only where the line continues in the next row. */
internal class TerminalTextRow(val row: MobileTerminalRow, val wrapped: Boolean) {
    val content: String = if (wrapped) row.text else row.text.trimEnd(' ')
}

internal data class TerminalTextPosition(val row: Int, val offset: Int) : Comparable<TerminalTextPosition> {
    override fun compareTo(other: TerminalTextPosition): Int =
        if (row != other.row) row.compareTo(other.row) else offset.compareTo(other.offset)
}

/** Selected part of one row, with an exclusive end. Empty if only the line break is selected. */
internal data class TerminalTextSpan(val start: Int, val end: Int)

internal data class TerminalSelection(val anchor: TerminalTextPosition, val focus: TerminalTextPosition) {
    val start: TerminalTextPosition get() = minOf(anchor, focus)
    val end: TerminalTextPosition get() = maxOf(anchor, focus)

    /** The anchor stays, so one handle can cross the other. The selection never becomes empty. */
    fun moved(focus: TerminalTextPosition): TerminalSelection = if (focus == anchor) this else copy(focus = focus)

    fun rangeIn(row: Int, content: String): TerminalTextSpan? {
        if (row !in start.row..end.row) return null
        val from = if (row == start.row) start.offset.coerceIn(0, content.length) else 0
        val to = if (row == end.row) end.offset.coerceIn(from, content.length) else content.length
        return TerminalTextSpan(from, to).takeUnless { row == end.row && from == to }
    }
}

/** All retained rows of one moment. Kept in memory for the selection only. */
internal class TerminalFrozenText(
    val rows: List<TerminalTextRow>,
    val firstVisibleRow: Int,
    val alternateScreen: Boolean,
    val complete: Boolean,
) {
    init {
        require(rows.isNotEmpty())
    }

    fun snap(position: TerminalTextPosition): TerminalTextPosition {
        val row = position.row.coerceIn(rows.indices)
        val content = rows[row].content
        val offset = position.offset.coerceIn(0, content.length)
        val splitsPair = offset in 1 until content.length &&
            Character.isSurrogatePair(content[offset - 1], content[offset])
        return TerminalTextPosition(row, if (splitsPair) offset - 1 else offset)
    }

    /** The word at a character, across soft wraps. Blank space selects the row or the nearest text. */
    fun wordAt(row: Int, index: Int): TerminalSelection? {
        val pressed = row.coerceIn(rows.indices)
        val content = rows[pressed].content
        if (index !in content.indices || content[index].isWhitespace()) return nearestRow(pressed)
        var startRow = pressed
        var start = index
        while (true) {
            val text = rows[startRow].content
            while (start > 0 && !text[start - 1].isWhitespace()) start--
            if (start > 0 || startRow == 0 || !rows[startRow - 1].wrapped) break
            val above = rows[startRow - 1].content
            if (above.isEmpty() || above.last().isWhitespace()) break
            startRow--
            start = above.length
        }
        var endRow = pressed
        var end = index + 1
        while (true) {
            val text = rows[endRow].content
            while (end < text.length && !text[end].isWhitespace()) end++
            if (end < text.length || endRow == rows.lastIndex || !rows[endRow].wrapped) break
            val below = rows[endRow + 1].content
            if (below.isEmpty() || below.first().isWhitespace()) break
            endRow++
            end = 0
        }
        return TerminalSelection(TerminalTextPosition(startRow, start), TerminalTextPosition(endRow, end))
    }

    private fun nearestRow(pressed: Int): TerminalSelection? {
        val row = (pressed downTo 0).firstOrNull { rows[it].content.isNotBlank() }
            ?: (pressed + 1..rows.lastIndex).firstOrNull { rows[it].content.isNotBlank() }
            ?: return null
        return TerminalSelection(TerminalTextPosition(row, 0), TerminalTextPosition(row, rows[row].content.length))
    }

    fun selectAll(): TerminalSelection? {
        val last = rows.indexOfLast { it.content.isNotBlank() }
        if (last < 0) return null
        return TerminalSelection(TerminalTextPosition(0, 0), TerminalTextPosition(last, rows[last].content.length))
    }

    fun selectedText(selection: TerminalSelection): String = buildString {
        val last = selection.end.row.coerceAtMost(rows.lastIndex)
        for (index in selection.start.row.coerceAtLeast(0)..last) {
            val row = rows[index]
            selection.rangeIn(index, row.content)?.let { append(row.content, it.start, it.end) }
            if (index < last && !row.wrapped) append('\n')
        }
    }

    /**
     * Output can arrive between the touched frame and the freeze. Returns how many rows the touched
     * text moved up since then, or 0 if it cannot be found.
     */
    fun anchorShift(screen: List<MobileTerminalRow>, localRow: Int): Int {
        if (localRow !in screen.indices) return 0
        val touched = (localRow - 1..localRow + 1).filter { it in screen.indices }
        val expected = touched.map { screen[it].text.trimEnd() }
        val shift = (0..firstVisibleRow + localRow).firstOrNull { rowsUp ->
            touched.indices.all { index ->
                rows.getOrNull(firstVisibleRow + touched[index] - rowsUp)?.row?.text?.trimEnd() == expected[index]
            }
        }
        return shift ?: 0
    }
}

/** Reads every page of one snapshot. A gap or a change gives null, never a shortened text. */
internal fun readTerminalText(read: (from: UInt, snapshot: ULong?) -> MobileTerminalText?): TerminalFrozenText? {
    val first = read(0u, null) ?: return null
    if (first.firstRow >= first.totalRows) return null
    val rows = mutableListOf<TerminalTextRow>()
    var page: MobileTerminalText = first
    while (true) {
        if (page.epoch != first.epoch || page.totalRows != first.totalRows || page.rows.isEmpty()) return null
        for (entry in page.rows) {
            if (entry.index != rows.size.toUInt() || entry.index >= first.totalRows) return null
            rows += TerminalTextRow(entry.row, entry.wrapped)
        }
        if (rows.size.toUInt() == first.totalRows) break
        page = read(rows.size.toUInt(), first.epoch) ?: return null
    }
    return TerminalFrozenText(rows, first.firstRow.toInt(), first.alternateScreen, first.complete)
}

private const val AutoScrollMinRows = 3f
private const val AutoScrollMaxRows = 60f

/** Negative at the top, positive at the bottom, faster further out, also beyond the edge itself. */
internal fun terminalAutoScrollRowsPerSecond(y: Float, height: Float, edge: Float): Float {
    if (!y.isFinite() || !height.isFinite() || !edge.isFinite() || height <= 0f || edge <= 0f) return 0f
    val zone = minOf(edge, height / 4f)
    val depth = when {
        y < zone -> y - zone
        y > height - zone -> y - (height - zone)
        else -> return 0f
    }
    // Full speed is reached two edge widths outside the text.
    val growth = (AutoScrollMaxRows - AutoScrollMinRows) / 3f
    val speed = (AutoScrollMinRows + growth * abs(depth) / zone).coerceAtMost(AutoScrollMaxRows)
    return if (depth < 0f) -speed else speed
}

/** The touched frame and point. The text is still being read. */
internal class TerminalSelectionRequest(val screen: RemoteTerminalVisit.Screen, val point: Offset)

internal class TerminalSelectionSession(
    val text: TerminalFrozenText,
    initial: TerminalSelection,
    val firstRow: Int,
    val pressedRow: Int,
) {
    var selection by mutableStateOf(initial)
}

/** At most one selection per writer. It does not depend on the live grid, zoom or output. */
internal class TerminalSelectionHost {
    var request by mutableStateOf<TerminalSelectionRequest?>(null)
    var session by mutableStateOf<TerminalSelectionSession?>(null)
    val active: Boolean get() = request != null || session != null

    fun clear() {
        request = null
        session = null
    }
}
