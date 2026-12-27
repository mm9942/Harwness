package dev.harw.mobile

import androidx.annotation.StringRes
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.KeyboardArrowRight
import androidx.compose.material.icons.outlined.CheckCircle
import androidx.compose.material.icons.outlined.ErrorOutline
import androidx.compose.material.icons.outlined.ExpandLess
import androidx.compose.material.icons.outlined.ExpandMore
import androidx.compose.material.icons.outlined.Info
import androidx.compose.material.icons.outlined.Warning
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.stateDescription
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp

// Building blocks of the security pages. Page-level blocks bring the same outer
// margin as DodCard; DodFactRow and DodTechnicalDetails have none, they go inside a DodCard.
// Text always wraps: no line limit and no fixed height, so it stays readable at font scale 2.

/** What a block asks of the reader. The icon and the words carry it, colour only repeats it. */
internal enum class DodTone(@StringRes val label: Int) {
    Action(R.string.dod_look_tone_action),
    Attention(R.string.dod_look_tone_attention),
    Good(R.string.dod_look_tone_good),
    Neutral(R.string.dod_look_tone_neutral),
}

private data class DodToneStyle(val icon: ImageVector, val container: Color, val content: Color)

@Composable
private fun DodTone.style(): DodToneStyle {
    val colors = MaterialTheme.colorScheme
    return when (this) {
        DodTone.Action -> DodToneStyle(Icons.Outlined.ErrorOutline, colors.errorContainer, colors.onErrorContainer)
        DodTone.Attention ->
            DodToneStyle(Icons.Outlined.Warning, colors.harwAttentionContainer, colors.harwOnAttentionContainer)
        DodTone.Good -> DodToneStyle(Icons.Outlined.CheckCircle, colors.tertiaryContainer, colors.onTertiaryContainer)
        DodTone.Neutral -> DodToneStyle(Icons.Outlined.Info, colors.surfaceContainer, colors.onSurface)
    }
}

/** The first thing on a page: one clear sentence, without a coloured card. */
@Composable
internal fun DodStatusSentence(text: String, tone: DodTone, modifier: Modifier = Modifier, detail: String? = null) {
    val style = tone.style()
    Row(
        modifier.fillMaxWidth().padding(horizontal = pageInset).semantics(mergeDescendants = true) {},
        horizontalArrangement = Arrangement.spacedBy(12.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Surface(shape = CircleShape, color = style.container, contentColor = style.content) {
            Box(Modifier.size(40.dp), contentAlignment = Alignment.Center) {
                Icon(style.icon, contentDescription = stringResource(tone.label), modifier = Modifier.size(24.dp))
            }
        }
        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(4.dp)) {
            Text(text, Modifier.semantics { heading() }, style = MaterialTheme.typography.titleLarge)
            detail?.let {
                Text(it, style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
            }
        }
    }
}

/** A message with its own card. [actions] stay outside the merged text, so TalkBack reaches each button. */
@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun DodNoticeCard(
    title: String,
    text: String?,
    tone: DodTone,
    modifier: Modifier = Modifier,
    actions: (@Composable () -> Unit)? = null,
) {
    val style = tone.style()
    val announced = tone == DodTone.Action || tone == DodTone.Attention
    Surface(
        modifier.fillMaxWidth().padding(horizontal = pageInset),
        shape = RoundedCornerShape(16.dp),
        color = style.container,
        contentColor = style.content,
    ) {
        Column(Modifier.padding(cardInset), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Row(
                Modifier.fillMaxWidth().semantics(mergeDescendants = true) {
                    if (announced) liveRegion = LiveRegionMode.Polite
                },
                horizontalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                Icon(style.icon, contentDescription = stringResource(tone.label), modifier = Modifier.size(24.dp))
                Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                    Text(title, Modifier.semantics { heading() }, style = MaterialTheme.typography.titleMedium)
                    text?.let { Text(it, style = MaterialTheme.typography.bodyMedium) }
                }
            }
            if (actions != null) {
                // The pink accent is too weak on the tone colours, so buttons use the tone itself.
                MaterialTheme(
                    colorScheme = MaterialTheme.colorScheme.copy(primary = style.content, onPrimary = style.container),
                ) {
                    FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) { actions() }
                }
            }
        }
    }
}

@Composable
internal fun DodSectionTitle(text: String, modifier: Modifier = Modifier) {
    Text(
        text,
        modifier.fillMaxWidth().padding(horizontal = pageInset).semantics { heading() },
        style = MaterialTheme.typography.titleMedium,
    )
}

/** One fact, label above value so long values keep the full width. A null value reads as unknown, never as zero. */
@Composable
internal fun DodFactRow(label: String, value: String?, note: String? = null) {
    val quiet = MaterialTheme.colorScheme.onSurfaceVariant
    Column(Modifier.fillMaxWidth().semantics(mergeDescendants = true) {}) {
        Text(label, style = MaterialTheme.typography.labelMedium, color = quiet)
        Text(dodValue(value), style = MaterialTheme.typography.bodyMedium)
        note?.let { Text(it, style = MaterialTheme.typography.bodySmall, color = quiet) }
    }
}

/**
 * Technical details, closed until the reader opens them.
 *
 * [key] is a stable identifier of the shown item, never an address, name or path: it is written
 * to the saved state. Saving it instead of a flag keeps the details open across a rotation and
 * closes them when this place in a list shows another item.
 */
@Composable
internal fun DodTechnicalDetails(key: String, content: @Composable () -> Unit) {
    var openKey by rememberSaveable { mutableStateOf<String?>(null) }
    val open = openKey == key
    val state = stringResource(if (open) R.string.dod_look_details_open else R.string.dod_look_details_closed)
    Column(Modifier.fillMaxWidth()) {
        Row(
            Modifier.fillMaxWidth()
                .clickable(role = Role.Button) { openKey = if (open) null else key }
                .heightIn(min = 48.dp)
                .semantics { stateDescription = state },
            horizontalArrangement = Arrangement.spacedBy(8.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(
                stringResource(R.string.dod_look_details), Modifier.weight(1f),
                style = MaterialTheme.typography.labelLarge,
            )
            Icon(if (open) Icons.Outlined.ExpandLess else Icons.Outlined.ExpandMore, contentDescription = null)
        }
        if (open) Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(4.dp)) { content() }
    }
}

@Composable
internal fun DodEmptyState(title: String, modifier: Modifier = Modifier, text: String? = null) {
    val quiet = MaterialTheme.colorScheme.onSurfaceVariant
    Column(
        modifier.fillMaxWidth().padding(horizontal = pageInset),
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        Icon(Icons.Outlined.Info, contentDescription = null, modifier = Modifier.size(32.dp), tint = quiet)
        Text(
            title, Modifier.semantics { heading() },
            style = MaterialTheme.typography.titleMedium, textAlign = TextAlign.Center,
        )
        text?.let {
            Text(it, style = MaterialTheme.typography.bodyMedium, color = quiet, textAlign = TextAlign.Center)
        }
    }
}

/** A slim line, for example a hint or a row that opens a tab. Only with [onClick] it acts as a button. */
@Composable
internal fun DodStatusLine(
    text: String,
    tone: DodTone,
    modifier: Modifier = Modifier,
    actionLabel: String? = null,
    onClick: (() -> Unit)? = null,
) {
    val style = tone.style()
    // A clickable row merges its content by itself.
    val behaviour = if (onClick != null) {
        Modifier.clickable(onClickLabel = actionLabel, role = Role.Button, onClick = onClick).heightIn(min = 48.dp)
    } else {
        Modifier.semantics(mergeDescendants = true) {}
    }
    Surface(
        modifier.fillMaxWidth().padding(horizontal = pageInset),
        shape = RoundedCornerShape(12.dp),
        color = style.container,
        contentColor = style.content,
    ) {
        Row(
            Modifier.fillMaxWidth().then(behaviour).padding(horizontal = cardInset, vertical = 10.dp),
            horizontalArrangement = Arrangement.spacedBy(8.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Icon(style.icon, contentDescription = stringResource(tone.label), modifier = Modifier.size(20.dp))
            Text(text, Modifier.weight(1f), style = MaterialTheme.typography.labelLarge)
            if (onClick != null) {
                Icon(
                    Icons.AutoMirrored.Outlined.KeyboardArrowRight, contentDescription = null,
                    modifier = Modifier.size(20.dp),
                )
            }
        }
    }
}
