package dev.harw.mobile

import android.app.NotificationManager
import android.content.Intent
import android.os.SystemClock
import android.provider.Settings
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import uniffi.harw_mobile_ffi.MobilePersonalUiaAlert

@Composable
internal fun PersonalUiaAlertControls(
    connection: HarwConnection, source: PersonalUiaSource, entry: PersonalUiaEntry, name: String,
    observation: MobilePersonalUiaAlert?, started: Long?, fresh: () -> Boolean,
) {
    val context = LocalContext.current
    val manager = context.getSystemService(NotificationManager::class.java) ?: return
    val consent = connection.personalUiaAlerts
    val active by consent.enabled.collectAsState()
    var confirming by remember(entry, observation) { mutableStateOf(false) }
    var available by remember(source, entry) { mutableStateOf<Boolean?>(null) }
    LaunchedEffect(source, entry) {
        installPersonalUiaChannel(context, manager)
        available = personalUiaNotificationsAvailable(manager)
    }

    val watch = active
    if (watch != null && watch.matches(source, entry.slot)) {
        TextButton(onClick = {
            if (watch.current(connection)) {
                consent.stop(watch)
                cancelPersonalUiaAlert(manager)
            }
        }) { Text(stringResource(R.string.uia_alert_stop)) }
        return
    }
    if (available == false) {
        Text(stringResource(R.string.uia_alert_disabled), style = MaterialTheme.typography.bodySmall)
        TextButton(onClick = {
            runCatching {
                context.startActivity(
                    Intent(Settings.ACTION_APP_NOTIFICATION_SETTINGS).putExtra(Settings.EXTRA_APP_PACKAGE, context.packageName),
                )
            }
        }) { Text(stringResource(R.string.uia_alert_android)) }
        return
    }
    if (available != true || observation?.scopeDigest == null || started == null || !fresh()) return
    TextButton(onClick = { if (fresh()) confirming = true }) { Text(stringResource(R.string.uia_alert_enable)) }
    if (confirming) AlertDialog(
        onDismissRequest = { confirming = false },
        title = { Text(stringResource(R.string.uia_alert_enable)) },
        text = { Text(stringResource(R.string.uia_alert_confirm, name, source.profile.serverNodeId)) },
        confirmButton = {
            TextButton(onClick = {
                confirming = false
                available = personalUiaNotificationsAvailable(manager)
                if (available == true && fresh() && connection.personalUiaSelections.value.selected === entry &&
                    connection.personalUiaSourceCurrent(source)
                ) consent.start(source, entry.slot, observation, started, SystemClock.elapsedRealtime())
            }) { Text(stringResource(R.string.uia_alert_enable)) }
        },
        dismissButton = { TextButton(onClick = { confirming = false }) { Text(stringResource(R.string.common_cancel)) } },
    )
}
