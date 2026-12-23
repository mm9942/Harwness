package dev.harw.mobile

import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.unit.dp

/** Where an assistant runs and who shares it. [detail] is also the text for a screen reader. */
internal enum class AssistantMode(val label: Int, val detail: Int) {
    Persistent(R.string.uia_mode_persistent, R.string.uia_mode_persistent_detail),
    PrivateLocal(R.string.uia_mode_private_local, R.string.uia_mode_private_local_detail),
    PrivateCloud(R.string.uia_mode_private_cloud, R.string.uia_mode_private_cloud_detail),
    Shared(R.string.uia_mode_shared, R.string.uia_mode_shared_detail),
}

/** The caller passes the mode of the backend it really holds, never one derived from a name or label. */
@Composable
internal fun AssistantModeBadge(mode: AssistantMode, modifier: Modifier = Modifier) {
    val detail = stringResource(mode.detail)
    val colors = MaterialTheme.colorScheme
    Surface(
        modifier.clearAndSetSemantics { contentDescription = detail },
        shape = CircleShape, color = colors.secondaryContainer, contentColor = colors.onSecondaryContainer,
    ) {
        Text(
            stringResource(mode.label), Modifier.padding(horizontal = 8.dp, vertical = 4.dp),
            style = MaterialTheme.typography.labelSmall, maxLines = 1,
        )
    }
}
