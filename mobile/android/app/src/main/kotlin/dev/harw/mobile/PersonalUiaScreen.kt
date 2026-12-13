package dev.harw.mobile

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp

@Composable
internal fun PersonalUiaScreen(
    viewingLocal: Boolean,
    privateChatAvailable: Boolean,
    onOpenPrivate: () -> Unit,
    onBack: () -> Unit,
) {
    Column(Modifier.fillMaxSize()) {
        HarwHeader(stringResource(R.string.personal_uia_title), onBack) {}
        Column(
            Modifier.verticalScroll(rememberScrollState()).padding(16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Text(stringResource(R.string.personal_uia_unavailable), style = MaterialTheme.typography.bodyMedium)
            OutlinedButton(onClick = onOpenPrivate, enabled = privateChatAvailable) {
                Text(stringResource(if (viewingLocal) R.string.personal_uia_private_local else R.string.personal_uia_private_cloud))
            }
        }
    }
}
