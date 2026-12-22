package dev.harw.mobile

import androidx.compose.foundation.MutatePriority
import androidx.compose.foundation.background
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyListState
import androidx.compose.foundation.rememberScrollState
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.MutableState
import androidx.compose.runtime.derivedStateOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.structuralEqualityPolicy
import androidx.compose.runtime.withFrameNanos
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clipToBounds
import androidx.compose.ui.draw.drawWithContent
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.input.pointer.PointerEventPass
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.TextLayoutResult
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import kotlin.math.abs
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.launch

private val SelectionColor = Color(0x665ac7f5)
private val HandleColor = Color(0xff5ac7f5)
private val HandleRadius = 9.dp
private val HandleReach = 24.dp
private val HandleStem = 2.dp
private val BlankRowWidth = 4.dp
private val AutoScrollEdge = 48.dp

/** Index of the character drawn at `x`, or the text length to the right of the text. */
internal fun TextLayoutResult.terminalCharacterAt(x: Float): Int {
    val offset = getOffsetForPosition(Offset(x, 0f))
    return if (offset > 0 && x < getHorizontalPosition(offset, usePrimaryDirection = true)) offset - 1 else offset
}

/** Selection over one frozen copy of the retained text. Live output neither moves nor ends it. */
@Composable
internal fun TerminalSelectionView(
    session: TerminalSelectionSession,
    rowPixels: Int,
    rowHeight: Dp,
    style: TextStyle,
    allowed: () -> Boolean,
    onCopy: (String) -> Unit,
    onClose: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val text = session.text
    Column(modifier.background(TerminalBackground)) {
        TerminalSelectionText(
            session, rowPixels, rowHeight, style, allowed, onClose, Modifier.weight(1f).fillMaxWidth(),
        )
        Row(
            Modifier.fillMaxWidth().horizontalScroll(rememberScrollState())
                .padding(horizontal = 6.dp, vertical = 4.dp),
            horizontalArrangement = Arrangement.spacedBy(4.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            TerminalControl(stringResource(R.string.terminal_selection_copy)) {
                if (allowed()) {
                    onCopy(text.selectedText(session.selection))
                    onClose()
                }
            }
            TerminalControl(stringResource(R.string.terminal_selection_all)) {
                text.selectAll()?.let { session.selection = it }
            }
            TerminalControl("✕", description = stringResource(R.string.terminal_selection_close)) { onClose() }
            val note = when {
                text.alternateScreen -> R.string.terminal_selection_alternate
                !text.complete -> R.string.terminal_selection_truncated
                else -> null
            }
            if (note != null) {
                Text(
                    stringResource(note), Modifier.padding(horizontal = 4.dp),
                    color = TerminalForeground, style = MaterialTheme.typography.labelSmall, maxLines = 1,
                )
            }
        }
    }
}

/** Maps between text positions and the scrolled rows. Only visible rows are measured. */
private class TerminalSelectionGeometry(
    private val text: TerminalFrozenText,
    private val list: LazyListState,
    private val layouts: List<MutableState<TextLayoutResult?>>,
    val rowPixels: Int,
) {
    /** Centre of the row at the position, possibly outside the visible area. */
    fun pointOf(position: TerminalTextPosition): Offset? {
        val layout = layouts[position.row].value ?: return null
        val top = (position.row - list.firstVisibleItemIndex) * rowPixels - list.firstVisibleItemScrollOffset
        return Offset(layout.getHorizontalPosition(position.offset, usePrimaryDirection = true), top + rowPixels / 2f)
    }

    /** Centre of the handle below its row, kept reachable at the edges of the visible area. */
    fun handleOf(position: TerminalTextPosition, isStart: Boolean, radius: Float, width: Float, height: Float): Offset? {
        val point = pointOf(position)?.takeIf { it.y + rowPixels / 2f > 0f && it.y - rowPixels / 2f < height } ?: return null
        val x = if (isStart) point.x - radius else point.x + radius
        return Offset(
            x.coerceAtMost(width - radius).coerceAtLeast(radius),
            (point.y + rowPixels / 2f + radius).coerceAtMost(height - radius).coerceAtLeast(radius),
        )
    }

    private fun rowAt(y: Float, height: Int): Int {
        val visible = y.coerceIn(0f, (height - 1).coerceAtLeast(0).toFloat())
        val scrolled = visible + list.firstVisibleItemIndex * rowPixels + list.firstVisibleItemScrollOffset
        return (scrolled / rowPixels).toInt().coerceIn(text.rows.indices)
    }

    fun positionAt(point: Offset, height: Int): TerminalTextPosition? {
        val row = rowAt(point.y, height)
        val layout = layouts[row].value ?: return null
        return text.snap(TerminalTextPosition(row, layout.getOffsetForPosition(Offset(point.x, rowPixels / 2f))))
    }

    fun wordAt(point: Offset, height: Int): TerminalSelection? {
        val row = rowAt(point.y, height)
        return layouts[row].value?.let { text.wordAt(row, it.terminalCharacterAt(point.x)) }
    }
}

@Composable
private fun TerminalSelectionText(
    session: TerminalSelectionSession,
    rowPixels: Int,
    rowHeight: Dp,
    style: TextStyle,
    allowed: () -> Boolean,
    onClose: () -> Unit,
    modifier: Modifier,
) {
    val permitted by rememberUpdatedState(allowed)
    val close by rememberUpdatedState(onClose)
    BoxWithConstraints(modifier.clipToBounds()) {
        val height = constraints.maxHeight
        val rows = session.text.rows
        val list = remember(session) {
            // The bar below takes some rows. Start further down only if it would hide the pressed one.
            val wholeRows = (height / rowPixels).coerceAtLeast(1)
            LazyListState(firstVisibleItemIndex = maxOf(session.firstRow, session.pressedRow - wholeRows + 1))
        }
        val layouts = remember(session) { List(rows.size) { mutableStateOf<TextLayoutResult?>(null) } }
        val geometry = remember(session, rowPixels) {
            TerminalSelectionGeometry(session.text, list, layouts, rowPixels)
        }
        // Rows stay aligned to the top edge at the end of the text as well.
        val remainder = with(LocalDensity.current) { (height % rowPixels).toDp() }
        LazyColumn(
            Modifier.fillMaxSize()
                .drawWithContent {
                    drawContent()
                    val selection = session.selection
                    val radius = HandleRadius.toPx()
                    val stem = HandleStem.toPx()
                    for (isStart in listOf(true, false)) {
                        val position = if (isStart) selection.start else selection.end
                        val handle = geometry.handleOf(position, isStart, radius, size.width, size.height) ?: continue
                        val point = geometry.pointOf(position) ?: continue
                        drawLine(
                            HandleColor, Offset(point.x, point.y - rowPixels / 2f),
                            Offset(point.x, point.y + rowPixels / 2f), strokeWidth = stem,
                        )
                        drawCircle(HandleColor, radius, handle)
                    }
                }
                .pointerInput(geometry) {
                    val radius = HandleRadius.toPx()
                    val reach = HandleReach.toPx()
                    val edge = AutoScrollEdge.toPx()
                    coroutineScope {
                        val scroller = this
                        awaitEachGesture {
                            val down = awaitFirstDown(requireUnconsumed = false, pass = PointerEventPass.Initial)
                            val before = session.selection
                            fun distance(position: TerminalTextPosition, isStart: Boolean): Float = geometry
                                .handleOf(position, isStart, radius, size.width.toFloat(), size.height.toFloat())
                                ?.let { (it - down.position).getDistance() } ?: Float.POSITIVE_INFINITY
                            val toStart = distance(before.start, isStart = true)
                            val toEnd = distance(before.end, isStart = false)
                            // Everything else stays with the list and the tap detector.
                            if (minOf(toStart, toEnd) > reach || !permitted()) return@awaitEachGesture
                            val held = if (toStart < toEnd) before.start else before.end
                            val fixed = if (toStart < toEnd) before.end else before.start
                            val grab = (geometry.pointOf(held) ?: return@awaitEachGesture) - down.position
                            down.consume()
                            session.selection = TerminalSelection(anchor = fixed, focus = held)
                            var finger = down.position
                            var dragging = false
                            fun follow() {
                                geometry.positionAt(finger + grab, size.height)?.let {
                                    session.selection = session.selection.moved(it)
                                }
                            }
                            val scrolling = scroller.launch {
                                list.scroll(MutatePriority.PreventUserInput) {
                                    var previous = withFrameNanos { it }
                                    while (permitted()) {
                                        val now = withFrameNanos { it }
                                        val seconds = ((now - previous) / 1_000_000_000f).coerceIn(0f, 0.1f)
                                        previous = now
                                        // A resting finger on a handle near the edge must not scroll away.
                                        val speed = if (dragging) {
                                            terminalAutoScrollRowsPerSecond(finger.y, size.height.toFloat(), edge)
                                        } else 0f
                                        if (speed != 0f && scrollBy(speed * rowPixels * seconds) != 0f) follow()
                                    }
                                }
                            }
                            try {
                                while (true) {
                                    val event = awaitPointerEvent(PointerEventPass.Initial)
                                    val change = event.changes.firstOrNull { it.id == down.id }
                                    event.changes.forEach { it.consume() }
                                    if (change == null || !change.pressed || !permitted()) break
                                    finger = change.position
                                    if (!dragging) {
                                        dragging = (finger - down.position).getDistance() > viewConfiguration.touchSlop
                                    }
                                    follow()
                                }
                            } finally {
                                scrolling.cancel()
                            }
                        }
                    }
                }
                .pointerInput(geometry) {
                    detectTapGestures(
                        onLongPress = { point -> geometry.wordAt(point, size.height)?.let { session.selection = it } },
                        onTap = { close() },
                    )
                },
            state = list,
            contentPadding = PaddingValues(bottom = remainder),
        ) {
            items(rows.size) { index ->
                val row = rows[index]
                val selected by remember(session, index) {
                    derivedStateOf(structuralEqualityPolicy()) { session.selection.rangeIn(index, row.content) }
                }
                TerminalRow(
                    row.row, rowHeight, style,
                    Modifier.drawWithContent {
                        drawContent()
                        val span = selected ?: return@drawWithContent
                        val layout = layouts[index].value ?: return@drawWithContent
                        val from = layout.getHorizontalPosition(span.start, usePrimaryDirection = true)
                        val to = layout.getHorizontalPosition(span.end, usePrimaryDirection = true)
                        drawRect(
                            SelectionColor, Offset(minOf(from, to), 0f),
                            Size(maxOf(abs(to - from), BlankRowWidth.toPx()), size.height),
                        )
                    },
                    onLayout = { layouts[index].value = it },
                )
            }
        }
    }
}
