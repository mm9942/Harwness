package dev.harw.mobile

import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource

/**
 * Says who can read server-side content. Only for server chats, rooms and files,
 * never for on-device chats. [provider] is named where the client already knows it.
 */
@Composable
internal fun ServerVisibilityNote(modifier: Modifier = Modifier, provider: String? = null) {
    val named = provider?.takeIf { it.isNotBlank() }
    Text(
        if (named != null) {
            stringResource(R.string.server_visibility_note_provider, named)
        } else {
            stringResource(R.string.server_visibility_note)
        },
        modifier = modifier,
        style = MaterialTheme.typography.bodySmall,
    )
}
