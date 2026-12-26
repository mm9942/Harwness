package dev.harw.mobile

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.RowScope
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.runtime.Composable
import androidx.compose.runtime.ReadOnlyComposable
import androidx.compose.runtime.compositionLocalOf
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.layout.Layout
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp

/** Insets are inside the safe drawing area. A page or its children own the gutter, never both. */
internal fun harwGutter(widthDp: Int): Dp = when {
    widthDp in 1..359 -> 12.dp
    widthDp >= 840 -> 32.dp
    widthDp >= 600 -> 24.dp
    else -> 16.dp
}

internal val pageInset: Dp
    @Composable @ReadOnlyComposable get() = harwGutter(LocalConfiguration.current.screenWidthDp)

internal val cardInset: Dp
    @Composable @ReadOnlyComposable get() = if (LocalConfiguration.current.screenWidthDp < 360) 12.dp else 16.dp

// The last row must scroll clear of both floating home actions, including at a large font scale.
internal val LocalHomeListBottom = compositionLocalOf { 24.dp }

@Composable
internal fun pageListPadding(bottom: Dp = LocalHomeListBottom.current, top: Dp = 12.dp): PaddingValues =
    PaddingValues(start = pageInset, end = pageInset, top = top, bottom = bottom)

/** Move controls to a second line before they can squeeze a screen title down to single letters. */
@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun HarwTitleBar(
    leading: @Composable () -> Unit,
    title: @Composable () -> Unit,
    actions: @Composable RowScope.() -> Unit,
    modifier: Modifier = Modifier,
) {
    Layout(
        modifier = modifier.fillMaxWidth().padding(vertical = 4.dp),
        content = {
            Box(contentAlignment = Alignment.Center) { leading() }
            Box { title() }
            FlowRow(
                horizontalArrangement = Arrangement.spacedBy(4.dp, Alignment.End),
                itemVerticalAlignment = Alignment.CenterVertically,
            ) { actions() }
        },
    ) { children, constraints ->
        val loose = constraints.copy(minWidth = 0, minHeight = 0)
        val width = constraints.maxWidth
        val nav = children[0].measure(loose)
        val tools = children[2].measure(loose)
        val gap = 8.dp.roundToPx()
        val start = if (nav.width == 0) 0 else nav.width + gap
        val reserved = if (tools.width > 0) tools.width + gap else 0
        val minTitle = (100.dp.toPx() * fontScale.coerceIn(1f, 1.6f)).toInt()
        val stacked = reserved > 0 && width - start - reserved < minTitle
        val label = children[1].measure(
            loose.copy(maxWidth = (width - start - (if (stacked) 0 else reserved)).coerceAtLeast(0)),
        )
        val line = maxOf(nav.height, label.height, if (stacked) 0 else tools.height)
        val height = line + if (stacked) tools.height else 0
        layout(width, height.coerceIn(constraints.minHeight, constraints.maxHeight)) {
            nav.placeRelative(0, (line - nav.height) / 2)
            label.placeRelative(start, (line - label.height) / 2)
            tools.placeRelative(width - tools.width, if (stacked) line else (line - tools.height) / 2)
        }
    }
}

/** Action groups that must stay tappable when labels wrap, including translations and large type. */
@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun HarwActions(
    modifier: Modifier = Modifier,
    alignment: Alignment.Horizontal = Alignment.Start,
    content: @Composable RowScope.() -> Unit,
) {
    FlowRow(
        modifier = modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.spacedBy(8.dp, alignment),
        verticalArrangement = Arrangement.spacedBy(4.dp),
        itemVerticalAlignment = Alignment.CenterVertically,
    ) { content() }
}
