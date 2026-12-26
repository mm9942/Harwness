package dev.harw.mobile

import androidx.annotation.StringRes
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material.icons.outlined.ContentCopy
import androidx.compose.material.icons.outlined.FolderOpen
import androidx.compose.material.icons.outlined.Keyboard
import androidx.compose.material.icons.outlined.LinkOff
import androidx.compose.material.icons.outlined.PowerSettingsNew
import androidx.compose.material.icons.outlined.Tab
import androidx.compose.material.icons.outlined.TabUnselected
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp

internal enum class TerminalMenuAction(@StringRes val title: Int, val icon: ImageVector) {
    Keyboard(R.string.shell_keyboard, Icons.Outlined.Keyboard),
    Copy(R.string.shell_copy, Icons.Outlined.ContentCopy),
    Files(R.string.cloud_files_title, Icons.Outlined.FolderOpen),
    Duplicate(R.string.terminal_tab_duplicate, Icons.Outlined.Tab),
    Detach(R.string.shell_detach, Icons.Outlined.LinkOff),
    Disconnect(R.string.shell_disconnect, Icons.Outlined.TabUnselected),
    End(R.string.shell_end, Icons.Outlined.PowerSettingsNew),
}

@Composable
internal fun TerminalTabMenuBody(
    title: String,
    target: RemoteTerminalVisit.TerminalTarget,
    attached: Boolean,
    copyAllowed: Boolean,
    filesAvailable: Boolean,
    onClose: () -> Unit,
    onAction: (TerminalMenuAction) -> Unit,
    details: @Composable () -> Unit,
) {
    val tools = buildList {
        if (attached) add(TerminalMenuAction.Keyboard)
        if (copyAllowed) add(TerminalMenuAction.Copy)
        if (filesAvailable) add(TerminalMenuAction.Files)
        add(TerminalMenuAction.Duplicate)
    }
    val sessions = buildList {
        if (attached) add(TerminalMenuAction.Detach)
        add(TerminalMenuAction.Disconnect)
    }
    Column(
        Modifier.fillMaxWidth().verticalScroll(rememberScrollState()).padding(horizontal = pageInset)
            .padding(bottom = 24.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                Text(title, style = MaterialTheme.typography.titleMedium, maxLines = 2, overflow = TextOverflow.Ellipsis)
                Text(
                    "${visibleOperatorCommandArgument(target.account)} · ${visibleOperatorCommandArgument(target.profile)} · #${target.terminal.takeLast(8)}",
                    style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.primary,
                )
            }
            IconButton(onClick = onClose) {
                Icon(Icons.Outlined.Close, contentDescription = stringResource(R.string.review_close))
            }
        }
        TerminalActionRows(tools, onAction)
        HorizontalDivider()
        TerminalActionRows(sessions, onAction)
        TerminalActionRows(listOf(TerminalMenuAction.End), onAction)
        Text(
            stringResource(R.string.shell_details),
            style = MaterialTheme.typography.titleSmall, modifier = Modifier.padding(top = 8.dp),
        )
        Column(verticalArrangement = Arrangement.spacedBy(4.dp)) { details() }
    }
}

@Composable
private fun TerminalActionRows(actions: List<TerminalMenuAction>, onAction: (TerminalMenuAction) -> Unit) {
    val colors = MaterialTheme.colorScheme
    val scale = LocalDensity.current.fontScale
    BoxWithConstraints(Modifier.fillMaxWidth()) {
        val columns = if (maxWidth >= 320.dp * scale) 2 else 1
        Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
            for (row in actions.chunked(columns)) {
                Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    for (action in row) {
                        val end = action == TerminalMenuAction.End
                        Surface(
                            onClick = { onAction(action) }, modifier = Modifier.weight(1f),
                            shape = MaterialTheme.shapes.medium,
                            color = if (end) colors.errorContainer else colors.surfaceContainerHigh,
                            contentColor = if (end) colors.onErrorContainer else colors.onSurface,
                        ) {
                            Row(
                                Modifier.heightIn(min = 52.dp).padding(horizontal = 12.dp, vertical = 10.dp),
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(10.dp),
                            ) {
                                Icon(
                                    action.icon, contentDescription = null, modifier = Modifier.size(20.dp),
                                    tint = if (end) colors.onErrorContainer else colors.primary,
                                )
                                Text(stringResource(action.title), style = MaterialTheme.typography.labelLarge)
                            }
                        }
                    }
                }
            }
        }
    }
}
