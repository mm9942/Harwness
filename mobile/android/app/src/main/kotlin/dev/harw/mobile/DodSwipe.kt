package dev.harw.mobile

import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.gestures.awaitHorizontalTouchSlopOrCancellation
import androidx.compose.foundation.gestures.detectHorizontalDragGestures
import androidx.compose.foundation.gestures.horizontalDrag
import androidx.compose.runtime.Composable
import androidx.compose.runtime.Stable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.saveable.Saver
import androidx.compose.runtime.saveable.listSaver
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.input.pointer.positionChange
import androidx.compose.ui.unit.dp
import java.util.UUID
import kotlin.math.abs

internal sealed interface DodSwipeStep {
    data class Section(val next: DodSection) : DodSwipeStep
    data object LeaveToCloud : DodSwipeStep
    data object None : DodSwipeStep
}

/** [offset] is 1 for forward and -1 for back. Nothing follows the inbox and nothing wraps around. */
internal fun dodSwipeStep(section: DodSection, offset: Int): DodSwipeStep = when {
    offset != 1 && offset != -1 -> DodSwipeStep.None
    section == DodSection.Overview && offset == -1 -> DodSwipeStep.LeaveToCloud
    else -> DodSection.entries.getOrNull(section.ordinal + offset)?.let { DodSwipeStep.Section(it) } ?: DodSwipeStep.None
}

/** Null inside the security area, where its own tabs decide. */
internal fun homeSwipeDestination(current: HomeDestination, offset: Int): HomeDestination? =
    if (current == HomeDestination.Dod) null else HomeDestination.entries.getOrNull(current.ordinal + offset)

/** An alert opens its own page, the wake screen the inbox, every other visit the overview. */
internal val DodRoute.firstSection: DodSection
    get() = destination?.section ?: if (inbox) DodSection.Inbox else DodSection.Overview

/** The tab of one visit. It belongs to the caller, so its header and the page share one swipe. */
@Stable
internal class DodSectionState(val visit: UUID, first: DodSection) {
    var section by mutableStateOf(first)

    /** Only while the tabs are on screen and no answer is being confirmed or sent. Never saved. */
    var swipeReady by mutableStateOf(false)

    fun swipe(offset: Int, leaveToCloud: () -> Unit = {}) {
        if (!swipeReady) return
        when (val step = dodSwipeStep(section, offset)) {
            is DodSwipeStep.Section -> section = step.next
            DodSwipeStep.LeaveToCloud -> leaveToCloud()
            DodSwipeStep.None -> Unit
        }
    }
}

/** A value left over from an ended process belongs to another visit. The new one starts on its own first page. */
internal fun dodSectionSaver(visit: UUID): Saver<DodSectionState, Any> = listSaver<DodSectionState, String>(
    save = { listOf(it.visit.toString(), it.section.name) },
    restore = { saved ->
        if (saved.getOrNull(0) != visit.toString()) null
        else DodSection.entries.firstOrNull { it.name == saved.getOrNull(1) }?.let { DodSectionState(visit, it) }
    },
)

@Composable
internal fun rememberDodSectionState(route: DodRoute): DodSectionState =
    rememberSaveable(route.visit, saver = dodSectionSaver(route.visit)) { DodSectionState(route.visit, route.firstSection) }

/** 1 for forward, -1 for back, 0 for a short or mostly vertical movement. */
internal fun dodSwipeOffset(distance: Float, moved: Offset, threshold: Float): Int = when {
    abs(moved.y) > abs(moved.x) -> 0
    distance <= -threshold -> 1
    distance >= threshold -> -1
    else -> 0
}

/** Reports one step at the end of a gesture. Content that takes the drag first keeps it.
 * Like detectHorizontalDragGestures, which does not report the vertical distance. */
@Composable
internal fun Modifier.dodSwipe(key: Any?, enabled: Boolean = true, onSwipe: (Int) -> Unit): Modifier {
    val currentSwipe by rememberUpdatedState(onSwipe)
    return pointerInput(key, enabled) {
        if (!enabled) return@pointerInput
        val threshold = 64.dp.toPx()
        awaitEachGesture {
            val down = awaitFirstDown(requireUnconsumed = false)
            var distance = 0f
            val start = awaitHorizontalTouchSlopOrCancellation(down.id) { change, over ->
                change.consume()
                distance = over
            } ?: return@awaitEachGesture
            var position = start.position
            val finished = horizontalDrag(start.id) { change ->
                // Read before consume, which sets it to zero.
                distance += change.positionChange().x
                position = change.position
                change.consume()
            }
            if (finished) {
                val offset = dodSwipeOffset(distance, position - down.position, threshold)
                if (offset != 0) currentSwipe(offset)
            }
        }
    }
}

/** For content whose own horizontal gestures never switch a tab, also at its end or with nothing to scroll. */
internal fun Modifier.dodHoldsSwipe(): Modifier = pointerInput(Unit) {
    detectHorizontalDragGestures { change, _ -> change.consume() }
}
