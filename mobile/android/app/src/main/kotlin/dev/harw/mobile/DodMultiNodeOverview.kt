package dev.harw.mobile

import android.os.SystemClock
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.selection.toggleable
import androidx.compose.material3.Button
import androidx.compose.material3.Checkbox
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.saveable.LocalSaveableStateRegistry
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.SecureFlagPolicy
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.launch

private fun DodOverviewIssue.label() = when (this) {
    DodOverviewIssue.Loading -> R.string.dod_status_loading
    DodOverviewIssue.Offline -> R.string.dod_multi_offline
    DodOverviewIssue.Denied -> R.string.dod_multi_denied
    DodOverviewIssue.NotEnrolled -> R.string.dod_multi_not_enrolled
    DodOverviewIssue.Busy -> R.string.dod_multi_busy
    DodOverviewIssue.NoAssignment -> R.string.dod_multi_no_assignment
    DodOverviewIssue.Stale -> R.string.dod_multi_expired
    DodOverviewIssue.Unverified -> R.string.dod_multi_unverified
}

@Composable
internal fun DodMultiNodeOverview(
    access: DodOverviewAccess, routeCurrent: () -> Boolean, close: () -> Unit,
) {
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val currentRoute by rememberUpdatedState(routeCurrent)
    val dismiss by rememberUpdatedState(close)
    var sources by remember(access) { mutableStateOf<List<DodOverviewSource>?>(null) }
    var selected by remember(access) { mutableStateOf<List<DodOverviewSource>>(emptyList()) }
    var assigned by remember(access) { mutableStateOf(false) }
    var batch by remember(access) { mutableStateOf<DodOverviewBatch?>(null) }
    fun current() = lifecycle.currentState == Lifecycle.State.RESUMED && currentRoute() && access.current()
    fun clear() {
        batch?.clear()
        batch = null
        selected = emptyList()
        sources = null
    }
    DisposableEffect(access, lifecycle) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE) {
                clear()
                dismiss()
            }
        }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            clear()
        }
    }
    LaunchedEffect(access) {
        sources = try {
            access.sources()
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            emptyList()
        }
        while (current()) {
            delay(batch?.age(SystemClock.elapsedRealtime()) ?: 1_000L)
        }
        clear()
        dismiss()
    }
    val observed = batch
    LaunchedEffect(access, observed) {
        val active = observed ?: return@LaunchedEffect
        if (!current()) return@LaunchedEffect
        for (source in active.request.selected) launch {
            val row = access.read(active.request, source)
            var transferred = false
            try {
                ensureActive()
                if (current() && batch === active) {
                    active.accept(source, row, SystemClock.elapsedRealtime())
                    transferred = true
                }
            } finally {
                if (!transferred) row.close()
            }
        }
    }
    if (!current()) return
    fun back() {
        if (batch == null) dismiss() else {
            batch?.clear()
            batch = null
        }
    }
    Dialog(
        onDismissRequest = ::back,
        properties = DialogProperties(
            securePolicy = SecureFlagPolicy.SecureOn, usePlatformDefaultWidth = false, dismissOnClickOutside = false,
        ),
    ) {
        CompositionLocalProvider(LocalSaveableStateRegistry provides null) {
            Surface(Modifier.fillMaxSize()) {
                Column(Modifier.fillMaxSize().padding(16.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                    Text(stringResource(R.string.dod_multi_open), style = MaterialTheme.typography.titleLarge)
                    val available = sources
                    LazyColumn(
                        Modifier.weight(1f).fillMaxWidth(),
                        verticalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        item { Text(stringResource(R.string.dod_multi_rule)) }
                        when {
                            observed != null -> {
                                item {
                                    Text(stringResource(
                                        if (observed.request.assignmentsOnly) R.string.dod_multi_assigned
                                        else R.string.dod_multi_summary,
                                    ))
                                    Text(stringResource(R.string.dod_multi_count,
                                        observed.currentCount, observed.request.selected.size))
                                }
                                itemsIndexed(observed.request.selected, key = { _, source -> source.key }) { _, source ->
                                    DodSourceOverview(source, observed[source], observed.request.assignmentsOnly)
                                }
                            }
                            available == null -> item { Text(stringResource(R.string.dod_status_loading)) }
                            available.isEmpty() -> item { Text(stringResource(R.string.dod_multi_unverified)) }
                            else -> {
                                item {
                                    if (access.skipped) Text(stringResource(R.string.dod_multi_skipped))
                                    Text(stringResource(R.string.dod_multi_choose, DodSourceLimit))
                                    Row(
                                        Modifier.fillMaxWidth().toggleable(assigned, role = Role.Checkbox) { assigned = it },
                                        verticalAlignment = Alignment.CenterVertically,
                                    ) {
                                        Checkbox(checked = assigned, onCheckedChange = null)
                                        Text(stringResource(R.string.dod_multi_assigned))
                                    }
                                    Text(stringResource(if (assigned) R.string.dod_multi_assigned_hint
                                        else R.string.dod_multi_summary))
                                }
                                itemsIndexed(available, key = { _, source -> source.key }) { _, source ->
                                    val checked = source in selected
                                    val enabled = checked || distinctDodSources(selected + source)
                                    Row(
                                        Modifier.fillMaxWidth().toggleable(checked, enabled = enabled, role = Role.Checkbox) {
                                            val next = if (it) selected + source else selected - source
                                            if (current() && batch == null && (next.isEmpty() || distinctDodSources(next))) selected = next
                                        },
                                        verticalAlignment = Alignment.CenterVertically,
                                    ) {
                                        Checkbox(checked = checked, onCheckedChange = null, enabled = enabled)
                                        Column(Modifier.weight(1f)) {
                                            SourceIdentity(source)
                                            if (!enabled) Text(stringResource(if (selected.size == DodSourceLimit)
                                                R.string.dod_multi_limit else R.string.dod_multi_alias))
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                        TextButton(onClick = ::back) {
                            Text(stringResource(if (observed == null) R.string.review_close else R.string.common_back))
                        }
                        Button(
                            modifier = Modifier.weight(1f),
                            enabled = distinctDodSources(selected) && observed?.complete != false,
                            onClick = {
                                if (current() && distinctDodSources(selected) && batch === observed && observed?.complete != false) {
                                    observed?.clear()
                                    batch = DodOverviewBatch(DodOverviewRequest(selected.toList(), assigned))
                                }
                            },
                        ) {
                            Text(stringResource(if (observed == null) R.string.dod_multi_read else R.string.owner_refresh))
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun SourceIdentity(source: DodOverviewSource) {
    Text(source.label, style = MaterialTheme.typography.titleMedium)
    Text(stringResource(R.string.dod_status_node, source.node))
    Text(stringResource(R.string.dod_multi_pin, source.fingerprint), style = MaterialTheme.typography.bodySmall)
    Text(source.profile.onion.orEmpty(), style = MaterialTheme.typography.bodySmall)
}

@Composable
private fun DodSourceOverview(source: DodOverviewSource, row: DodOverviewRow, assignmentsOnly: Boolean) {
    DodCard {
        SourceIdentity(source)
        when (row) {
            is DodOverviewRow.Problem -> Text(stringResource(row.issue.label()))
            is DodOverviewRow.Admitted -> {
                if (SystemClock.elapsedRealtime() >= row.until || !row.lease.valid()) {
                    Text(stringResource(R.string.dod_multi_expired))
                    return@DodCard
                }
                Text(stringResource(R.string.dod_status_fresh))
                Text(stringResource(R.string.dod_status_snapshot, dodTime(row.asOf)))
                Text(stringResource(R.string.dod_multi_epoch, row.epoch.toString()))
                if (!assignmentsOnly) {
                    val sensors = row.sensors
                    if (sensors == null) Text(stringResource(R.string.dod_multi_sensors_unknown))
                    else Text(stringResource(
                        if (sensors.truncated) R.string.dod_health_bound_partial else R.string.dod_health_bound,
                        sensors.bound, sensors.reported - sensors.notPresent,
                    ))
                    val inventory = row.inventory
                    if (inventory != null) {
                        Text(stringResource(R.string.dod_inventory_count, inventory.present, inventory.expected))
                        inventory.missing.forEach { Text(stringResource(R.string.dod_inventory_missing, it)) }
                    } else Text(stringResource(R.string.dod_multi_inventory_unknown))
                    if (row.retained == null) Text(stringResource(R.string.dod_total_unknown))
                    else Text(stringResource(R.string.dod_total_retained, row.retained.toString()))
                    if (row.pending == null) Text(stringResource(R.string.dod_multi_pending_unknown))
                    else Text(stringResource(R.string.dod_multi_pending, row.pending.toString()))
                }
                row.assignments.forEach { assignment ->
                    Text(stringResource(R.string.dod_assigned_title, assignment.name), style = MaterialTheme.typography.titleMedium)
                    Text(stringResource(R.string.dod_multi_rule_id, assignment.rule))
                    Text(stringResource(R.string.dod_status_producer_severity, dodStatus(assignment.severity)))
                    Text(dodTime(assignment.observed), style = MaterialTheme.typography.bodySmall)
                    Text(stringResource(assignment.advice.dodAdviceLabel()))
                    Text(stringResource(R.string.dod_assigned_until, dodTime(assignment.expires)))
                    Text(stringResource(R.string.dod_assigned_instance,
                        assignment.instance, assignment.revision.toString(), assignment.grantRevision.toString()))
                    Text(stringResource(R.string.dod_assigned_source,
                        assignment.source, row.epoch.toString(), assignment.sentinel, assignment.sequence.toString()))
                }
            }
        }
    }
}
