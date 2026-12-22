package dev.harw.mobile

import androidx.compose.foundation.ScrollState
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.remember
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.SecureFlagPolicy

@Composable
internal fun PersonalUiaPartDialog(
    role: String,
    row: PersonalUiaHistoryRow,
    loading: Boolean,
    onMore: () -> Unit,
    onClose: () -> Unit,
) {
    val section = row.section
    AlertDialog(
        properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn, dismissOnClickOutside = false),
        onDismissRequest = onClose,
        title = { Text(stringResource(R.string.personal_uia_history_continuation, role)) },
        text = {
            when {
                loading -> Text(stringResource(R.string.personal_uia_history_part_loading))
                row.failed && section.number == 1 -> Text(stringResource(R.string.personal_uia_history_part_failed))
                else -> Column(
                    Modifier.verticalScroll(remember(section) { ScrollState(0) }),
                    verticalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    row.recordedAt?.let {
                        Text(personalUiaTimestamp(it), style = MaterialTheme.typography.labelSmall)
                    }
                    if (row.failed) Text(stringResource(R.string.personal_uia_history_part_failed))
                    Text(
                        stringResource(R.string.personal_uia_history_section, section.number),
                        style = MaterialTheme.typography.labelLarge,
                    )
                    if (section.number == 1) PersonalUiaMessageText(row.role, section.message.text)
                    else Text(section.message.text, style = MaterialTheme.typography.bodyMedium)
                    if (section.message.hasNextPart()) {
                        OutlinedButton(onClick = onMore) {
                            Text(stringResource(R.string.personal_uia_history_read_more))
                        }
                    } else {
                        val end = when {
                            !section.message.truncated -> R.string.personal_uia_history_end
                            row.expired -> R.string.personal_uia_history_expired
                            else -> R.string.personal_uia_history_part_unavailable
                        }
                        Text(stringResource(end), style = MaterialTheme.typography.labelLarge)
                    }
                }
            }
        },
        confirmButton = {
            TextButton(enabled = !loading, onClick = onClose) {
                Text(stringResource(R.string.personal_uia_history_return))
            }
        },
    )
}
