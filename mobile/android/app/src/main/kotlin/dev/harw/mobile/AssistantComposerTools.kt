package dev.harw.mobile

import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.style.TextOverflow

/** Callers supply only actions that the current chat supports, with their existing admission checks. */
internal class AssistantComposerTool(
    val icon: ImageVector,
    val title: String,
    val value: String? = null,
    val enabled: Boolean = true,
    val onClick: () -> Unit,
)

@Composable
internal fun AssistantComposerTools(tools: List<AssistantComposerTool>) {
    ChatOptionGroup {
        tools.forEach { tool ->
            ChatChoice(tool.icon, tool.title, value = tool.value, enabled = tool.enabled, onClick = tool.onClick)
        }
    }
}

/** The active model stays visible while its selection controls are folded away. */
@Composable
internal fun AssistantComposerModel(model: String) {
    Text(
        stringResource(R.string.assistant_compact_model, model),
        style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.onSurfaceVariant,
        maxLines = 2, overflow = TextOverflow.Ellipsis,
    )
}
