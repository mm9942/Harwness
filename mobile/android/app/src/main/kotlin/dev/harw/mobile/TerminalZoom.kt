package dev.harw.mobile

import kotlin.math.abs
import kotlin.math.roundToInt

internal const val TerminalDefaultZoom = 100
internal const val TerminalMinZoom = 65
internal const val TerminalMaxZoom = 200
private const val ZoomStep = 5

internal fun terminalFontSize(percent: Int): Float = 12f * percent / TerminalDefaultZoom

internal fun terminalZoomStep(percent: Int, increase: Boolean): Int? {
    val step = if (increase) ZoomStep else -ZoomStep
    return (percent + step).coerceIn(TerminalMinZoom, TerminalMaxZoom).takeUnless { it == percent }
}

internal fun terminalZoomRequestAllowed(percent: Int?, target: Int, rejected: TerminalResize?): Boolean =
    percent != null && percent in TerminalMinZoom..TerminalMaxZoom &&
        (percent != target || rejected?.zoomPercent == target)

internal enum class TerminalControlsPlacement { Above, WithKeys, Beside }

internal data class TerminalControlsLayout(
    val placement: TerminalControlsPlacement,
    val keyHeight: Int,
    val insetLimit: Int,
    val needsRoom: Boolean,
)

// Each padding edge and button is rounded separately by Compose. Reserve the
// same key row whether the controls are open or closed, even during IME motion.
internal fun terminalControlsLayout(
    height: Int,
    badge: Int,
    button: Int,
    padding: Int,
    hasKeys: Boolean,
): TerminalControlsLayout {
    val keys = if (hasKeys) minOf(height, button + 2 * padding) else 0
    val viewport = (height - keys - badge).coerceAtLeast(0)
    val half = viewport / 2
    val placement = when {
        half >= button -> TerminalControlsPlacement.Above
        hasKeys -> TerminalControlsPlacement.WithKeys
        else -> TerminalControlsPlacement.Beside
    }
    // A compact row must remain reachable even if the PTY has no usable tap target.
    return TerminalControlsLayout(placement, keys, if (half >= button) half else 0, viewport < button)
}

internal enum class TerminalReceiptField { Target, Request, Writer, Size }

internal fun terminalReceiptVisible(boundsVisible: Boolean?, fields: Map<TerminalReceiptField, Boolean>): Boolean =
    boundsVisible == true && TerminalReceiptField.entries.all { fields[it] == true }

internal fun terminalReplayReady(screenRows: Int?, expectedRows: UShort, received: ULong, through: ULong): Boolean =
    expectedRows.toInt() > 0 && screenRows == expectedRows.toInt() && received >= through

internal fun terminalControlPadding(height: Int, button: Int, preferred: Int): Int =
    ((height - button) / 2).coerceIn(0, preferred)

// This is only a temporary fit for the controls. Both axes and the hit
// region share one transform. The displayed zoom and PTY size stay intact.
internal fun terminalControlsScale(height: Float, top: Float, beside: Boolean = false): Float = when {
    beside -> 0.5f
    height > 0f && height.isFinite() && top.isFinite() -> 1f - (top / height).coerceIn(0f, 0.5f)
    else -> 1f
}

internal fun terminalControlsPivotX(beside: Boolean, rtl: Boolean): Float = when {
    !beside -> 0.5f
    rtl -> 0f
    else -> 1f
}

internal class TerminalPinch(private val initialPercent: Int) {
    private var scale = initialPercent.toFloat()

    val percent: Int get() = (scale / ZoomStep).roundToInt() * ZoomStep
    val changedPercent: Int? get() = percent.takeUnless { it == initialPercent }

    fun update(factor: Float): Int {
        if (factor.isFinite() && factor > 0f) {
            scale = (scale * factor).coerceIn(TerminalMinZoom.toFloat(), TerminalMaxZoom.toFloat())
        }
        return percent
    }
}

internal class TerminalPinchGesture {
    var sawMultiplePointers = false
        private set
    private var viewport: TerminalScrollViewport? = null
    private var pinch: TerminalPinch? = null

    fun update(
        factor: Float,
        displayedZoom: Int,
        current: TerminalScrollViewport?,
        resizePending: Boolean,
        pointerCount: Int = 2,
    ): Int? {
        // A third finger or a degenerate span changes the reference distance.
        // Consume this gesture until lift instead of resizing from a jump.
        if (pointerCount != 2 || !factor.isFinite() || factor <= 0f) {
            sawMultiplePointers = true
            pinch = null
            return null
        }
        if (!sawMultiplePointers) {
            sawMultiplePointers = true
            if (current != null && !resizePending) {
                viewport = current
                pinch = TerminalPinch(displayedZoom)
            }
        }
        return currentPinch(current, resizePending)?.update(factor)
    }

    fun currentPinch(current: TerminalScrollViewport?, resizePending: Boolean): TerminalPinch? {
        // A gesture rejected or interrupted by a display transition stays cancelled.
        if (current != viewport || resizePending) pinch = null
        return pinch
    }

    fun finish(current: TerminalScrollViewport?, resizePending: Boolean): TerminalPinch? =
        currentPinch(current, resizePending).also { pinch = null }
}

internal data class TerminalGrid(val rows: UShort, val cols: UShort) {
    fun matchesOpenViewport(viewport: TerminalGrid?): Boolean = this == viewport

    companion object {
        // Keep these aligned with the mobile native PTY parser's limits.
        private const val MaxRows = 128
        private const val MaxCols = 240

        fun fit(width: Int, height: Int, columnWidth: Float, rowHeight: Int): TerminalGrid? {
            if (!columnWidth.isFinite() || columnWidth <= 0f || rowHeight <= 0) return null
            // A rounded-up Float quotient can expose a clipped last column.
            val cols = (width.toDouble() / columnWidth.toDouble()).toInt().coerceAtMost(MaxCols)
            val rows = (height / rowHeight).coerceAtMost(MaxRows)
            if (rows < 1 || cols < 1) return null
            return TerminalGrid(rows.toUShort(), cols.toUShort())
        }
    }
}

internal data class TerminalScrollViewport(
    val displayEpoch: ULong,
    val grid: TerminalGrid,
    val width: Int,
    val height: Int,
    val rowPixels: Int,
    val colPixels: Float,
) {
    // Keep the bottom of the current PTY visible while a smaller viewport
    // waits for its new grid. Coordinates still belong to the current PTY.
    val firstVisibleRow: Int
        get() = (grid.rows.toInt() - (height / rowPixels).coerceAtLeast(1)).coerceAtLeast(0)

    fun rowAt(y: Float): UShort {
        val first = firstVisibleRow
        val localRow = (y / rowPixels).toInt().coerceIn(0, grid.rows.toInt() - 1 - first)
        return (first + localRow).toUShort()
    }
    fun colAt(x: Float): UShort = (x / colPixels).toInt().coerceIn(0, grid.cols.toInt() - 1).toUShort()
}

internal class TerminalScrollWheel {
    private var viewport: TerminalScrollViewport? = null
    private var ticks = 0f

    fun move(current: TerminalScrollViewport?, verticalTicks: Float): Short {
        if (viewport != current) {
            viewport = current
            ticks = 0f
        }
        if (current == null || !verticalTicks.isFinite()) return 0
        // Android's positive ticks move down. The PTY's positive rows move up.
        ticks = (ticks - verticalTicks).coerceIn(-16f, 16f)
        val wholeTicks = ticks.toInt()
        ticks -= wholeTicks
        return (wholeTicks * 3).toShort()
    }
}

internal class TerminalScrollDrag(initialViewport: TerminalScrollViewport?) {
    private var viewport = initialViewport
    private var displacement = 0f
    private var horizontalDisplacement = 0f
    private var vertical: Boolean? = null
    val dragging: Boolean get() = vertical != null
    val verticalDrag: Boolean get() = vertical == true

    fun move(current: TerminalScrollViewport?, delta: Float, touchSlop: Float, horizontalDelta: Float = 0f): Int {
        if (current != viewport || current == null) {
            // This event can span two layouts, so it belongs to neither accumulator.
            viewport = current
            displacement = 0f
            horizontalDisplacement = 0f
            return 0
        }
        if (vertical == false) return 0
        displacement += delta
        if (!dragging) {
            horizontalDisplacement += horizontalDelta
            val bounds = maxOf(abs(displacement), abs(horizontalDisplacement))
            if (bounds < touchSlop) return 0
            vertical = abs(displacement) >= abs(horizontalDisplacement)
            if (vertical == false) return 0
        }
        val lines = (displacement / current.rowPixels).toInt().coerceIn(-48, 48)
        displacement -= lines * current.rowPixels
        return lines
    }
}

internal data class TerminalResize(
    val grid: TerminalGrid,
    val zoomPercent: Int,
    val width: Int = 0,
    val height: Int = 0,
) {
    fun displayedZoom(displayed: TerminalGrid, previousZoom: Int, viewportStable: Boolean): Int =
        if (viewportStable && grid == displayed) zoomPercent else previousZoom

    fun needsUpdate(displayed: TerminalGrid, rejected: TerminalResize?): Boolean =
        if (grid == displayed) rejected != null else !matchesRejectedGrid(rejected)

    fun matchesRejectedGrid(rejected: TerminalResize?): Boolean = grid == rejected?.grid
}

internal data class TerminalPinchCommit(val zoomPercent: Int, val width: Int, val height: Int) {
    fun matches(resize: TerminalResize?): Boolean =
        resize != null && resize.zoomPercent == zoomPercent && resize.width == width && resize.height == height
}

internal data class TerminalZoomBadge(val percent: Int, val phase: Phase) {
    enum class Phase { Preview, Requested, Displayed, Retained }

    fun dismissAfterMillis(waitingForResize: Boolean): Long? = when (phase) {
        Phase.Preview -> null
        Phase.Requested -> if (waitingForResize) null else 750L
        Phase.Displayed, Phase.Retained -> 750L
    }
}

internal fun terminalZoomBadge(preview: Int, displayed: Int, pinching: Boolean, refused: Boolean): TerminalZoomBadge =
    when {
        pinching -> TerminalZoomBadge(preview, TerminalZoomBadge.Phase.Preview)
        preview == displayed -> TerminalZoomBadge(displayed, TerminalZoomBadge.Phase.Displayed)
        refused -> TerminalZoomBadge(displayed, TerminalZoomBadge.Phase.Retained)
        else -> TerminalZoomBadge(preview, TerminalZoomBadge.Phase.Requested)
    }

/** Local scale of the current text until the host confirms the grid for a new zoom. */
internal fun terminalPreviewScale(badge: TerminalZoomBadge?, displayed: Int): Float = when (badge?.phase) {
    TerminalZoomBadge.Phase.Preview, TerminalZoomBadge.Phase.Requested ->
        if (displayed > 0) badge.percent.toFloat() / displayed else 1f
    TerminalZoomBadge.Phase.Displayed, TerminalZoomBadge.Phase.Retained, null -> 1f
}

internal data class PendingTerminalResize(val request: ULong, val intent: TerminalResize) {
    fun completion(request: ULong, grid: TerminalGrid, accepted: Boolean?): TerminalResizeCompletion? {
        if (this.request != request || intent.grid != grid) return null
        return when (accepted) {
            true -> TerminalResizeCompletion.Applied
            false -> TerminalResizeCompletion.Refused
            null -> TerminalResizeCompletion.Discarded
        }
    }
}

internal enum class TerminalResizeCompletion { Applied, Refused, Discarded }

internal data class TerminalZoomResume(
    val targetPercent: Int,
    val displayedPercent: Int,
    val pending: TerminalResize?,
) {
    fun displayedAt(grid: TerminalGrid): Int =
        pending?.takeIf { it.grid == grid }?.zoomPercent ?: displayedPercent
}
