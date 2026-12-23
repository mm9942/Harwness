package dev.harw.mobile

import android.app.NotificationManager
import android.content.Context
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
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import kotlinx.coroutines.launch
import uniffi.harw_mobile_ffi.MobilePersonalUiaAlert

/** What the page knows about the saved consent and what limits it now. */
private class PersonalUiaAlertSetting(
    /** Null means that it could not be read. */
    val on: Boolean?,
    /** Android shows the notifications. */
    val available: Boolean,
    /** Without it there is no check while no connection is open. */
    val autoConnect: Boolean,
)

@Composable
internal fun PersonalUiaAlertControls(
    connection: HarwConnection, source: PersonalUiaSource, entry: PersonalUiaEntry, name: String,
    observation: MobilePersonalUiaAlert?, started: Long?, fresh: () -> Boolean,
) {
    val context = LocalContext.current
    val manager = context.getSystemService(NotificationManager::class.java) ?: return
    val instance = connection.personalUiaInstance(entry.slot) ?: return
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    val changes by personalUiaAlertChanges.collectAsState()
    var confirming by remember(entry, observation) { mutableStateOf(false) }
    var saving by remember(source, entry.slot) { mutableStateOf(false) }
    var failed by remember(source, entry.slot) { mutableStateOf(false) }
    // Null until the first read has finished.
    var setting by remember(source, entry.slot) { mutableStateOf<PersonalUiaAlertSetting?>(null) }
    LaunchedEffect(source, entry.slot, changes) {
        // Read again after a visit to the Android settings.
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            installPersonalUiaChannel(context, manager)
            val on = PersonalUiaAlertChoices.of(context, connection.state.value)?.enabled(instance)
            setting = PersonalUiaAlertSetting(on, personalUiaNotificationsAvailable(manager), readAutoConnect(context))
        }
    }
    fun save(change: suspend () -> Boolean) {
        if (saving) return
        saving = true
        failed = false
        jobs.launch {
            try {
                failed = !change()
            } finally {
                saving = false
            }
        }
    }

    val shown = setting ?: return
    if (failed) Text(stringResource(R.string.uia_alert_not_saved), style = MaterialTheme.typography.bodySmall)
    when (shown.on) {
        null -> {
            Text(stringResource(R.string.uia_alert_unknown), style = MaterialTheme.typography.bodySmall)
            return
        }
        true -> {
            Text(
                stringResource(if (shown.autoConnect) R.string.uia_alert_on else R.string.uia_alert_on_connected),
                style = MaterialTheme.typography.bodySmall,
            )
            if (!shown.available) {
                Text(stringResource(R.string.uia_alert_blocked), style = MaterialTheme.typography.bodySmall)
                AndroidNotificationSettings(context)
            }
            TextButton(enabled = !saving, onClick = {
                save { endPersonalUiaAlert(context, connection, manager, instance) }
            }) { Text(stringResource(R.string.uia_alert_stop)) }
            return
        }
        false -> Unit
    }
    if (!shown.available) {
        Text(stringResource(R.string.uia_alert_disabled), style = MaterialTheme.typography.bodySmall)
        AndroidNotificationSettings(context)
        return
    }
    val scope = observation?.scopeDigest
    if (observation == null || scope == null || started == null || !fresh()) return
    TextButton(enabled = !saving, onClick = { if (fresh()) confirming = true }) {
        Text(stringResource(R.string.uia_alert_enable))
    }
    if (confirming) AlertDialog(
        onDismissRequest = { confirming = false },
        title = { Text(stringResource(R.string.uia_alert_enable)) },
        text = { Text(stringResource(R.string.uia_alert_confirm, name, source.profile.serverNodeId)) },
        confirmButton = {
            TextButton(onClick = {
                confirming = false
                val available = personalUiaNotificationsAvailable(manager)
                setting = PersonalUiaAlertSetting(shown.on, available, shown.autoConnect)
                val choices = PersonalUiaAlertChoices.of(context, connection.state.value)
                if (available && choices != null && fresh() && connection.personalUiaSelections.value.selected === entry &&
                    connection.personalUiaSourceCurrent(source) &&
                    remainingPersonalUiaGrant(started, observation.validForMillis, SystemClock.elapsedRealtime()) > 0L
                ) save { choices.enable(instance, scope, observation.eventDigest) }
            }) { Text(stringResource(R.string.uia_alert_enable)) }
        },
        dismissButton = { TextButton(onClick = { confirming = false }) { Text(stringResource(R.string.common_cancel)) } },
    )
}

@Composable
private fun AndroidNotificationSettings(context: Context) {
    TextButton(onClick = {
        runCatching {
            context.startActivity(
                Intent(Settings.ACTION_APP_NOTIFICATION_SETTINGS).putExtra(Settings.EXTRA_APP_PACKAGE, context.packageName),
            )
        }
    }) { Text(stringResource(R.string.uia_alert_android)) }
}
