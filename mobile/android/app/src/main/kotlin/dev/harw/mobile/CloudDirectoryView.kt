package dev.harw.mobile

import android.content.Context
import android.os.SystemClock
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import java.text.DateFormat
import java.util.Date
import java.util.concurrent.atomic.AtomicBoolean
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/** Foreground presentation fence. The cache never receives an interactive native object. */
internal class CloudDirectoryVisit(val scope: String?, private val connection: HarwConnection) {
    val active = AtomicBoolean(false)
    fun current(): Boolean = active.get() && scope != null && scope == cloudDirectoryScope(connection.state.value)
    fun currentLive(generation: Long): Boolean = current() && connection.state.value.online && connection.state.value.generation == generation
}

internal data class CloudDirectoryPresentation(val visit: CloudDirectoryVisit, val snapshot: CloudDirectoryProjection?)

@Composable
internal fun rememberCloudDirectoryPresentation(state: WorkspaceState, connection: HarwConnection): CloudDirectoryPresentation {
    val context = LocalContext.current.applicationContext
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val scope = cloudDirectoryScope(state)
    val visit = remember(scope, state.sessionResetEpoch, connection, lifecycle) { CloudDirectoryVisit(scope, connection) }
    val changes by CloudDirectoryCache.changes.collectAsState()
    val retention = remember(changes, context) { CloudDirectoryCache.retention(context) }
    var snapshot by remember(visit, retention) { mutableStateOf<CloudDirectoryProjection?>(null) }
    DisposableEffect(visit, lifecycle) {
        fun update() {
            val resumed = lifecycle.currentState == Lifecycle.State.RESUMED
            visit.active.set(resumed)
            if (!resumed) snapshot = null
        }
        val observer = LifecycleEventObserver { _, _ -> update() }
        lifecycle.addObserver(observer)
        update()
        onDispose { visit.active.set(false); lifecycle.removeObserver(observer) }
    }
    LaunchedEffect(visit, changes, retention) {
        if (scope == null || retention == 0 || !CloudDirectoryCache.supported()) return@LaunchedEffect
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            while (isActive && visit.current()) {
                val ticket = CloudDirectoryCache.ticket()
                val read = withContext(Dispatchers.IO) { CloudDirectoryCache.read(context, scope, ticket, visit::current) }
                snapshot = read.takeIf { visit.current() }
                val expiry = listOfNotNull(read?.sessions, read?.projects).minOfOrNull {
                    it.observed.elapsedMs + minOf(retention, it.retentionMinutes) * 60_000L
                } ?: break
                delay((expiry - SystemClock.elapsedRealtime()).coerceAtLeast(1L))
            }
        }
    }
    if (!visit.current()) return CloudDirectoryPresentation(visit, null)
    return CloudDirectoryPresentation(visit, snapshot)
}

@Composable
internal fun CloudDirectoryPreview(snapshot: CloudDirectoryProjection, modifier: Modifier = Modifier, onRefresh: (() -> Unit)? = null) {
    LazyColumn(modifier.fillMaxSize(), contentPadding = pageListPadding(top = 8.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
        item {
            Text(stringResource(R.string.cloud_view_cached_title), style = MaterialTheme.typography.titleMedium)
            Text(stringResource(R.string.cloud_view_read_only), style = MaterialTheme.typography.bodySmall)
            if (onRefresh != null) TextButton(onClick = onRefresh) { Text(stringResource(R.string.unified_home_refresh)) }
        }
        for ((section, slice) in listOf(CloudDirectorySection.Sessions to snapshot.sessions, CloudDirectorySection.Projects to snapshot.projects)) {
            if (slice == null) continue
            item {
                Text(stringResource(if (section == CloudDirectorySection.Sessions) R.string.unified_home_show_sessions else R.string.unified_home_projects), style = MaterialTheme.typography.titleSmall)
                Text(stringResource(R.string.cloud_view_observed, DateFormat.getDateTimeInstance().format(Date(slice.observed.wallMs))), style = MaterialTheme.typography.bodySmall)
                if (!slice.complete) Text(stringResource(R.string.cloud_view_partial), style = MaterialTheme.typography.bodySmall)
                if (slice.rows.isEmpty()) Text(stringResource(R.string.cloud_view_empty), style = MaterialTheme.typography.bodySmall)
            }
            // No onClick and no stable host/session IDs: this view is deliberately noninteractive.
            items(slice.rows) { row ->
                Surface(Modifier.fillMaxWidth(), shape = MaterialTheme.shapes.medium, color = MaterialTheme.colorScheme.surfaceContainerLow) {
                    Column(Modifier.padding(12.dp)) {
                        Text(row.title, style = MaterialTheme.typography.bodyMedium)
                        if (row.detail.isNotBlank()) Text(row.detail, style = MaterialTheme.typography.bodySmall)
                    }
                }
            }
        }
    }
}

@Composable
internal fun CloudDirectoryCacheSettings(context: Context) {
    val changes by CloudDirectoryCache.changes.collectAsState()
    val minutes = remember(changes, context) { CloudDirectoryCache.retention(context) }
    var expanded by remember { mutableStateOf(false) }
    val supported = CloudDirectoryCache.supported()
    val scope = androidx.compose.runtime.rememberCoroutineScope()
    Row(Modifier.fillMaxWidth().padding(horizontal = pageInset, vertical = 8.dp)) {
        Column(Modifier.weight(1f)) {
            Text(stringResource(R.string.cloud_view_retention), style = MaterialTheme.typography.bodyLarge)
            Text(stringResource(if (supported) R.string.cloud_view_retention_detail else R.string.cloud_view_requires_api), style = MaterialTheme.typography.bodySmall)
            if (supported) TextButton(onClick = { scope.launch { withContext(Dispatchers.IO) { CloudDirectoryCache.clear(context) } } }) {
                Text(stringResource(R.string.cloud_view_clear))
            }
        }
        Column {
            TextButton(enabled = supported, onClick = { expanded = true }) { Text(cacheRetentionLabel(minutes)) }
            DropdownMenu(expanded = expanded, onDismissRequest = { expanded = false }) {
                CloudDirectoryRetentionChoices.forEach { choice ->
                    DropdownMenuItem(text = { Text(cacheRetentionLabel(choice)) }, onClick = {
                        expanded = false
                        scope.launch { withContext(Dispatchers.IO) { CloudDirectoryCache.setRetention(context, choice) } }
                    })
                }
            }
        }
    }
}

@Composable
private fun cacheRetentionLabel(minutes: Int): String = when (minutes) {
    0 -> stringResource(R.string.cloud_view_disabled)
    15 -> stringResource(R.string.cloud_view_minutes, 15)
    60 -> stringResource(R.string.cloud_view_hour)
    else -> stringResource(R.string.cloud_view_hours, minutes / 60)
}
