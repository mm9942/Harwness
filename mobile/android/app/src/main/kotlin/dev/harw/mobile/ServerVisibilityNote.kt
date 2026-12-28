package dev.harw.mobile

import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.unit.dp

/**
 * The server/provider trust boundary stays visible, but the same long explanation
 * no longer occupies the top of every server-side screen. Full details are always
 * available without changing any authority or encryption state.
 */
@Composable
internal fun ServerVisibilityNote(modifier: Modifier = Modifier, provider: String? = null) {
    val named = provider?.takeIf { it.isNotBlank() }
    var expanded by remember(named) { mutableStateOf(false) }
    val action = stringResource(if (expanded) R.string.mission_hide_details else R.string.mission_show_details)
    Column(modifier) {
        Row(
            Modifier.fillMaxWidth().clickable(role = Role.Button, onClickLabel = action) { expanded = !expanded }
                .padding(vertical = 6.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(
                stringResource(R.string.server_visibility_summary),
                modifier = Modifier.weight(1f),
                style = MaterialTheme.typography.labelMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            Text(if (expanded) "▾" else "▸", style = MaterialTheme.typography.labelMedium)
        }
        if (expanded) Text(
            if (named != null) stringResource(R.string.server_visibility_note_provider, named)
            else stringResource(R.string.server_visibility_note),
            style = MaterialTheme.typography.bodySmall,
        )
    }
}
