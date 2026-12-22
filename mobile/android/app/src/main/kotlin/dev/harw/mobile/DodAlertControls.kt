package dev.harw.mobile

import android.app.NotificationManager
import android.content.Context
import androidx.annotation.StringRes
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
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import androidx.core.app.NotificationCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/** Name inside the app. Android itself keeps showing the channel name. */
@get:StringRes
private val DodNotificationKind.plainLabel: Int
    get() = when (this) {
        DodNotificationKind.High -> R.string.dod_overview_alerts_high
        DodNotificationKind.Medium -> R.string.dod_overview_alerts_medium
        DodNotificationKind.Coverage -> R.string.dod_overview_alerts_sensors
        DodNotificationKind.Question -> R.string.dod_overview_alerts_questions
        DodNotificationKind.Dispatch -> R.string.dod_overview_alerts_evaluation
        DodNotificationKind.Enforcement -> R.string.dod_overview_alerts_protection
    }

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

internal fun WorkspaceState.matchesDodAlertControls(scope: DodAlertScope, key: DodCheckpointScope): Boolean =
    dodAlertScope(this) == scope && dodCheckpointScope(this) == key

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
    fun bound() = connection.state.value.matchesDodAlertControls(scope, key)
    fun live() = bound() && lifecycle.currentState == Lifecycle.State.RESUMED

    TextButton(onClick = { expanded = !expanded }) { Text(stringResource(R.string.dod_overview_alerts_open)) }
    if (!expanded) return
    val active by connection.state.collectAsState()
    if (!active.matchesDodAlertControls(scope, key) || !bound()) return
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
        Text(stringResource(R.string.dod_overview_alerts_note), style = MaterialTheme.typography.bodySmall)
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
                            Text(stringResource(kind.plainLabel))
                            if (kind == DodNotificationKind.Medium) Text(
                                stringResource(R.string.dod_medium_note), style = MaterialTheme.typography.bodySmall,
                            )
                            if (kind in disabled) Text(
                                stringResource(R.string.dod_overview_alerts_muted, stringResource(kind.channelName)),
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                                style = MaterialTheme.typography.bodySmall,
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
        DodDeliveryHistory(scope, key)
    }
}

internal val DodDeliveryEntry.confirmedOpening: Long?
    get() = when (status) {
        DodDeliveryStatus.Submitted, DodDeliveryStatus.Coalesced -> openedAtUnix
        DodDeliveryStatus.Blocked, DodDeliveryStatus.Failed -> null
    }

internal data class DodDeliverySummary(
    val submitted: Int,
    val opened: Int,
    val blocked: Int,
    val failed: Int,
    val grouped: Int,
)

/** Each silent update is one Android submission. Its burst counter is cumulative. */
internal fun dodDeliverySummary(entries: List<DodDeliveryEntry>): DodDeliverySummary {
    val coalesced = entries.count { it.status == DodDeliveryStatus.Coalesced }
    return DodDeliverySummary(
        submitted = entries.count { it.status == DodDeliveryStatus.Submitted } + coalesced,
        opened = entries.count { it.confirmedOpening != null },
        blocked = entries.count { it.status == DodDeliveryStatus.Blocked },
        failed = entries.count { it.status == DodDeliveryStatus.Failed },
        grouped = entries.count { it.status == DodDeliveryStatus.Submitted && it.repetitions > 0 } + coalesced,
    )
}

@Composable
private fun DodDeliveryHistory(scope: DodAlertScope, key: DodCheckpointScope) {
    val history by dodAlertDelivery.collectAsState()
    val entries = history.forScope(scope, key)
    var showAll by remember(scope, key) { mutableStateOf(false) }
    Text(stringResource(R.string.dod_delivery_title), style = MaterialTheme.typography.titleSmall)
    if (entries.isEmpty()) {
        Text(stringResource(R.string.dod_delivery_empty), style = MaterialTheme.typography.bodySmall)
        return
    }
    val totals = dodDeliverySummary(entries)
    // Past events are no alarm, so nothing here is red.
    if (totals.blocked > 0 || totals.failed > 0) Text(
        stringResource(R.string.dod_delivery_issues, totals.blocked, totals.failed),
        style = MaterialTheme.typography.bodyMedium,
    )
    DodTechnicalDetails("dod-delivery") {
        Text(stringResource(R.string.dod_delivery_scope), style = MaterialTheme.typography.bodySmall)
        Text(
            stringResource(R.string.dod_delivery_totals, totals.submitted, totals.opened),
            style = MaterialTheme.typography.bodyMedium,
        )
        if (totals.grouped > 0) Text(
            stringResource(R.string.dod_delivery_grouped, totals.grouped),
            style = MaterialTheme.typography.bodyMedium,
        )
        val preview = 3
        val visible = if (showAll) entries else entries.take(preview)
        visible.forEach { DodDeliveryRow(it) }
        if (entries.size > preview) {
            TextButton(onClick = { showAll = !showAll }) {
                Text(
                    if (showAll) stringResource(R.string.dod_delivery_less)
                    else stringResource(R.string.dod_delivery_all, entries.size),
                )
            }
        }
    }
}

@Composable
private fun DodDeliveryRow(entry: DodDeliveryEntry) {
    val now = dodWakeNow()
    Column(Modifier.fillMaxWidth().semantics(mergeDescendants = true) {}) {
        Text(
            stringResource(
                R.string.dod_delivery_event, stringResource(entry.kind.plainLabel), dodWhenText(entry.atUnix, now),
            ),
            style = MaterialTheme.typography.labelMedium,
        )
        val label = when (entry.status) {
            DodDeliveryStatus.Submitted -> if (entry.repetitions > 0) {
                pluralStringResource(R.plurals.dod_delivery_batch, entry.repetitions, entry.repetitions)
            } else stringResource(R.string.dod_delivery_submitted)
            DodDeliveryStatus.Blocked -> stringResource(R.string.dod_delivery_blocked)
            DodDeliveryStatus.Failed -> stringResource(R.string.dod_delivery_failed)
            DodDeliveryStatus.Coalesced -> pluralStringResource(
                R.plurals.dod_delivery_burst, entry.repetitions, entry.repetitions,
            )
        }
        Text(label, style = MaterialTheme.typography.bodyMedium)
        entry.confirmedOpening?.let {
            Text(
                stringResource(R.string.dod_delivery_opened, dodWhenText(it, now)),
                style = MaterialTheme.typography.bodySmall,
            )
        }
    }
}
