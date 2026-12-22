package dev.harw.mobile

import android.app.NotificationManager
import android.content.Context
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.selection.toggleable
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Switch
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
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.unit.dp
import androidx.core.app.NotificationCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/** No request to the server, hint payload or actionable intent in a test. */
private fun postDodTest(
    context: Context, manager: NotificationManager, scope: DodAlertScope, kind: DodNotificationKind,
): Boolean = runCatching {
    installDodChannel(context, manager, kind)
    if (!manager.areNotificationsEnabled() || manager.blocks(kind)) return false
    val notification = NotificationCompat.Builder(context, kind.channel)
        .setSmallIcon(R.drawable.ic_harw_notification)
        .setContentTitle(context.getString(R.string.dod_alert_test_title))
        .setContentText(context.getString(kind.channelName))
        .setVisibility(NotificationCompat.VISIBILITY_SECRET)
        .setTimeoutAfter(30_000L)
        .setAutoCancel(true)
        .build()
    manager.notify(scope.testTag(), kind.id, notification)
}.isSuccess

@Composable
internal fun DodAlertControls(connection: HarwConnection, scope: DodAlertScope, key: DodCheckpointScope) {
    val context = LocalContext.current
    val manager = context.getSystemService(NotificationManager::class.java) ?: return
    val store = remember(context) { DeviceStore(context.applicationContext) }
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    val revision by dodAlertPolicyRevision.collectAsState()
    var expanded by remember(scope, key) { mutableStateOf(false) }
    var policy by remember(scope, key, revision) { mutableStateOf<DodAlertPolicy?>(null) }
    var busy by remember(scope, key) { mutableStateOf(false) }
    var feedback by remember(scope, key) { mutableStateOf<Int?>(null) }
    var disabled by remember(scope, key) { mutableStateOf(emptySet<DodNotificationKind>()) }
    fun bound() = connection.state.value.let { dodAlertScope(it) == scope && dodCheckpointScope(it) == key }
    fun live() = bound() && lifecycle.currentState == Lifecycle.State.RESUMED

    TextButton(onClick = { expanded = !expanded }) { Text(stringResource(R.string.dod_alert_controls)) }
    if (!expanded) return
    LaunchedEffect(lifecycle, scope, key, revision) {
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            val value = withContext(Dispatchers.IO) { runCatching { store.readDodPolicy(key) }.getOrNull() }
            if (live()) {
                policy = value
                if (value == null) feedback = R.string.dod_alert_save_failed
                disabled = DodNotificationKind.entries.filter { !manager.areNotificationsEnabled() || manager.blocks(it) }.toSet()
            }
        }
    }

    val before = policy
    fun set(kind: DodNotificationKind, enabled: Boolean) {
        if (before == null || busy || !live() || policy !== before) return
        busy = true
        feedback = null
        jobs.launch {
            try {
                val changed = before.withEnabled(kind, enabled)
                val saved = withContext(Dispatchers.IO) {
                    runCatching { store.saveDodPolicy(key, before, changed, ::bound) }.getOrDefault(false)
                }
                if (saved && !enabled) cancelDodAlert(manager, scope, kind)
                if (live() && !saved) feedback = R.string.dod_alert_save_failed
            } finally { busy = false }
        }
    }

    Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
        Text(stringResource(R.string.dod_alert_controls_note), style = MaterialTheme.typography.bodySmall)
        if (before != null) {
            DodNotificationKind.entries.forEach { kind ->
                val enabled = before.allows(kind)
                Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                    Row(
                        Modifier.weight(1f).toggleable(
                            value = enabled, enabled = !busy, role = Role.Switch,
                            onValueChange = { set(kind, it) },
                        ),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Column(Modifier.weight(1f)) {
                            Text(stringResource(kind.channelName))
                            if (kind in disabled) Text(
                                stringResource(R.string.dod_alert_muted_os),
                                color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall,
                            )
                        }
                        Switch(checked = enabled, onCheckedChange = null, enabled = !busy)
                    }
                    TextButton(enabled = enabled && !busy && kind !in disabled, onClick = {
                        if (live() && !busy && policy === before && enabled) {
                            feedback = if (postDodTest(context, manager, scope, kind)) R.string.dod_alert_test_posted
                            else R.string.dod_alert_test_failed
                        }
                    }) { Text(stringResource(R.string.dod_alert_test)) }
                }
            }
        }
        feedback?.let { Text(stringResource(it), style = MaterialTheme.typography.bodyMedium) }
        DodWakeControls(connection, scope)
    }
}
