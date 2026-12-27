package dev.harw.mobile

import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.RowScope
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.WindowInsetsSides
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.mandatorySystemGestures
import androidx.compose.foundation.layout.only
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.KeyboardArrowRight
import androidx.compose.material.icons.outlined.Add
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.error
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp

@Composable
internal fun ChatToolsButton(open: Boolean, onClick: () -> Unit) {
    IconButton(onClick = onClick) {
        if (open) Icon(Icons.Outlined.Close, stringResource(R.string.chat_tools_close))
        else Icon(Icons.Outlined.Add, stringResource(R.string.chat_tools_open))
    }
}

/** Measure the space left after the keyboard, app bars and other fixed panels. */
internal fun chatTrayHeight(available: Dp): Dp {
    val editorReserve = if (available < 300.dp) 112.dp else 160.dp
    return minOf(248.dp, available * 0.45f, (available - editorReserve).coerceAtLeast(0.dp))
}

/** A long queue, error or a list of attachments can scroll without pushing the editor off screen. */
@Composable
internal fun ChatExtras(
    modifier: Modifier = Modifier,
    spacing: Dp = 6.dp,
    content: @Composable ColumnScope.() -> Unit,
) {
    BoxWithConstraints(modifier.fillMaxWidth()) {
        Column(
            Modifier.fillMaxWidth().heightIn(max = chatTrayHeight(maxHeight)).verticalScroll(rememberScrollState()),
            verticalArrangement = Arrangement.spacedBy(spacing),
            content = content,
        )
    }
}

/** The editor owns the space between the two action slots. The IME and selection stay native. */
@Composable
internal fun ChatInput(
    value: String,
    onValueChange: (String) -> Unit,
    hint: String,
    modifier: Modifier = Modifier,
    enabled: Boolean = true,
    readOnly: Boolean = false,
    keyboardOptions: KeyboardOptions = KeyboardOptions.Default,
    maxLines: Int = 4,
    leading: (@Composable () -> Unit)? = null,
    actions: @Composable RowScope.() -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    ChatInputFrame(modifier, leading, actions) {
        BasicTextField(
            value = value, onValueChange = onValueChange, enabled = enabled, readOnly = readOnly,
            keyboardOptions = keyboardOptions,
            maxLines = if (LocalConfiguration.current.screenHeightDp < 420) maxLines.coerceAtMost(2) else maxLines,
            cursorBrush = SolidColor(colors.primary),
            textStyle = MaterialTheme.typography.bodyLarge.copy(color = colors.onSurface),
            modifier = Modifier.weight(1f).semantics { contentDescription = hint },
            decorationBox = { ChatInputHint(value.isEmpty(), hint, it) },
        )
    }
}

/** Personal drafts can also be updated by an attachment or a suggestion. Keep their explicit selection. */
@Composable
internal fun ChatInput(
    value: TextFieldValue,
    onValueChange: (TextFieldValue) -> Unit,
    hint: String,
    readOnly: Boolean,
    validationError: String?,
    leading: (@Composable () -> Unit)? = null,
    actions: @Composable RowScope.() -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    ChatInputFrame(Modifier, leading, actions, validationError) {
        BasicTextField(
            value = value, onValueChange = onValueChange, readOnly = readOnly,
            maxLines = if (LocalConfiguration.current.screenHeightDp < 420) 2 else 4,
            cursorBrush = SolidColor(colors.primary),
            textStyle = MaterialTheme.typography.bodyLarge.copy(
                color = if (validationError == null) colors.onSurface else colors.onErrorContainer,
            ),
            modifier = Modifier.weight(1f).semantics {
                contentDescription = hint
                if (validationError != null) error(validationError)
            },
            decorationBox = { ChatInputHint(value.text.isEmpty(), hint, it) },
        )
    }
}

@Composable
private fun ChatInputHint(empty: Boolean, hint: String, input: @Composable () -> Unit) {
    Box(
        Modifier.fillMaxWidth().heightIn(min = 48.dp).padding(vertical = 10.dp),
        contentAlignment = Alignment.CenterStart,
    ) {
        if (empty) Text(
            hint, color = MaterialTheme.colorScheme.onSurfaceVariant, style = MaterialTheme.typography.bodyLarge,
            maxLines = 1, overflow = TextOverflow.Ellipsis,
        )
        input()
    }
}

@Composable
private fun ChatInputFrame(
    modifier: Modifier,
    leading: (@Composable () -> Unit)?,
    actions: @Composable RowScope.() -> Unit,
    error: String? = null,
    field: @Composable RowScope.() -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    Surface(
        modifier = modifier.fillMaxWidth(),
        shape = RoundedCornerShape(20.dp),
        color = if (error == null) colors.surfaceContainerHigh else colors.errorContainer,
        contentColor = if (error == null) colors.onSurface else colors.onErrorContainer,
    ) {
        Row(
            Modifier.fillMaxWidth().padding(start = if (leading == null) 16.dp else 4.dp, end = 4.dp, top = 4.dp, bottom = 4.dp),
            verticalAlignment = Alignment.Bottom,
            horizontalArrangement = Arrangement.spacedBy(4.dp),
        ) {
            leading?.invoke()
            field()
            actions()
        }
    }
}

/** Replies use the reading column. A short user message only needs a small, end-aligned surface. */
@Composable
internal fun ChatTurn(
    user: Boolean,
    author: String,
    modifier: Modifier = Modifier,
    content: @Composable ColumnScope.() -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    BoxWithConstraints(modifier.fillMaxWidth(), contentAlignment = if (user) Alignment.CenterEnd else Alignment.CenterStart) {
        if (user) {
            Surface(
                modifier = Modifier.widthIn(max = maxWidth * 0.91f).semantics { contentDescription = author },
                color = colors.primaryContainer,
                contentColor = colors.onPrimaryContainer,
                shape = RoundedCornerShape(topStart = 18.dp, topEnd = 18.dp, bottomEnd = 6.dp, bottomStart = 18.dp),
            ) {
                Column(
                    Modifier.padding(horizontal = 14.dp, vertical = 10.dp),
                    verticalArrangement = Arrangement.spacedBy(6.dp),
                    content = content,
                )
            }
        } else {
            Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                Text(
                    author, style = MaterialTheme.typography.labelMedium, fontWeight = FontWeight.SemiBold,
                    color = colors.primary,
                )
                content()
            }
        }
    }
}

/** Consumes only space not already used by the activity or keyboard. */
@Composable
internal fun Modifier.chatBottomInset(): Modifier = this
    .windowInsetsPadding(WindowInsets.mandatorySystemGestures.only(WindowInsetsSides.Bottom))
    .padding(bottom = if (LocalConfiguration.current.screenHeightDp < 420) 6.dp else 12.dp)

@Composable
internal fun ChatOptionGroup(content: @Composable ColumnScope.() -> Unit) {
    Surface(
        modifier = Modifier.fillMaxWidth(),
        shape = RoundedCornerShape(20.dp), color = MaterialTheme.colorScheme.surfaceContainerLow,
    ) {
        Column(Modifier.padding(vertical = 4.dp), content = content)
    }
}

@Composable
internal fun ChatChoice(
    icon: ImageVector, label: String, value: String? = null, detail: String? = null,
    enabled: Boolean = true, onClick: () -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    val scale = LocalConfiguration.current.fontScale
    Row(
        Modifier.fillMaxWidth().clickable(enabled = enabled, role = Role.Button, onClick = onClick)
            .heightIn(min = 52.dp).padding(horizontal = 14.dp, vertical = 10.dp),
        horizontalArrangement = Arrangement.spacedBy(12.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Icon(icon, null, Modifier.size(20.dp), tint = if (enabled) colors.primary else colors.onSurfaceVariant)
        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(4.dp)) {
            if (value == null) {
                Text(label, style = MaterialTheme.typography.titleSmall)
            } else BoxWithConstraints(Modifier.fillMaxWidth()) {
                val labelWidth = maxWidth * 0.41f
                if (maxWidth < 216.dp * scale) {
                    Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                        Text(label, style = MaterialTheme.typography.labelMedium, color = colors.onSurfaceVariant)
                        Text(value, style = MaterialTheme.typography.titleSmall, maxLines = 2, overflow = TextOverflow.Ellipsis)
                    }
                } else Row(
                    Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    Text(label, Modifier.widthIn(max = labelWidth), style = MaterialTheme.typography.bodyMedium,
                        color = colors.onSurfaceVariant)
                    Text(
                        value, Modifier.weight(1f), style = MaterialTheme.typography.titleSmall,
                        textAlign = TextAlign.End, maxLines = 2, overflow = TextOverflow.Ellipsis,
                    )
                }
            }
            if (detail != null) Text(detail, style = MaterialTheme.typography.bodySmall, color = colors.onSurfaceVariant)
        }
        if (enabled) Icon(
            Icons.AutoMirrored.Outlined.KeyboardArrowRight, null, Modifier.size(18.dp), tint = colors.onSurfaceVariant,
        ) else Box(Modifier.size(18.dp))
    }
}
