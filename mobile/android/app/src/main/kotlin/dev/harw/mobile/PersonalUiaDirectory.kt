package dev.harw.mobile

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.awaitCancellation
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import uniffi.harw_mobile_ffi.MobilePersonalUiaAvailability
import uniffi.harw_mobile_ffi.MobilePersonalUiaChoice

/** A list belongs to one source and one foreground visit. Never save names or native handles. */
internal class PersonalUiaDirectoryRows<T : Any> {
    var loading by mutableStateOf(true)
        private set
    var entries by mutableStateOf<List<T>?>(null)
        private set

    fun contains(choice: T): Boolean = !loading && entries?.any { it === choice } == true

    // A saved switch clears the old visit before presentation completes. Skip
    // competing discovery, but keep a picked row alive for the final identity check.
    fun shouldShow(opening: Boolean): Boolean = !opening || !loading

    suspend fun show(load: suspend () -> List<T>?, release: (T) -> Unit) {
        var received: List<T>? = null
        var published = false
        try {
            received = try {
                load()
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                null
            }
            currentCoroutineContext().ensureActive()
            entries = received
            loading = false
            published = true
            awaitCancellation()
        } finally {
            // A cancelled, undelivered load can finish after the picker has reopened.
            if (published) {
                loading = true
                entries = null
            }
            received?.forEach(release)
        }
    }
}

/** Equal display names need separate labels. Never use a definition ID as a name or key a click by name. */
internal fun personalUiaNameOrdinals(names: List<String>): List<Int?> {
    val totals = names.groupingBy { it }.eachCount()
    val seen = mutableMapOf<String, Int>()
    return names.map { name ->
        if (totals[name] == 1) null else ((seen[name] ?: 0) + 1).also { seen[name] = it }
    }
}

@Composable
internal fun PersonalUiaDirectory(
    localConnection: HarwConnection,
    connection: HarwConnection,
    source: PersonalUiaSource?,
    idle: Boolean,
    opening: Boolean,
    allowServerSelection: Boolean,
    onOpenLocal: (String) -> Unit,
    onOpenServer: (PersonalUiaSource, MobilePersonalUiaChoice) -> Unit,
) {
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val localState by localConnection.state.collectAsState()
    val phone = localState.localPersonalUiaSource()
    val unnamed = stringResource(R.string.personal_uia_unnamed_local_definition)

    // Each section has its own lifecycle, refresh and failure state. No Onion
    // connect or assistant authorization is needed for on-device definitions.
    PersonalUiaDirectorySection<LocalPersonalUiaChoice>(
        title = R.string.personal_uia_directory_phone,
        owner = localConnection,
        source = phone,
        unavailable = R.string.personal_uia_directory_phone_failed,
        empty = R.string.personal_uia_directory_phone_empty,
        idle = idle,
        enabled = idle,
        load = { localConnection.localPersonalUias() },
        name = { it.name.ifBlank { unnamed } },
        onSelect = { choice ->
            if (phone != null && phone == localConnection.state.value.localPersonalUiaSource() &&
                lifecycle.currentState == Lifecycle.State.RESUMED
            ) onOpenLocal(choice.id)
        },
    )
    PersonalUiaDirectorySection<MobilePersonalUiaChoice>(
        title = R.string.personal_uia_directory_server,
        owner = connection,
        source = source,
        unavailable = R.string.personal_uia_directory_server_failed,
        disconnected = R.string.personal_uia_requires_onion,
        empty = R.string.personal_uia_directory_server_empty,
        idle = idle,
        enabled = idle && allowServerSelection,
        opening = opening,
        load = { source?.let { connection.discoverPersonalUias(it) } },
        release = { it.selection.close() },
        name = { it.displayName },
        status = {
            when (it.availability) {
                MobilePersonalUiaAvailability.AVAILABLE -> R.string.personal_uia_directory_available
                MobilePersonalUiaAvailability.CONNECTING -> R.string.workspace_connecting
                MobilePersonalUiaAvailability.OFFLINE -> R.string.settings_hub_phase_offline
            }
        },
        onSelect = { choice ->
            if (source != null && connection.personalUiaSourceCurrent(source) &&
                lifecycle.currentState == Lifecycle.State.RESUMED
            ) onOpenServer(source, choice)
        },
    )
}

@Composable
private fun <T : Any> PersonalUiaDirectorySection(
    title: Int,
    owner: HarwConnection,
    source: Any?,
    unavailable: Int,
    empty: Int,
    idle: Boolean,
    enabled: Boolean,
    load: suspend () -> List<T>?,
    name: (T) -> String,
    opening: Boolean = false,
    disconnected: Int = unavailable,
    release: (T) -> Unit = {},
    status: (T) -> Int? = { null },
    onSelect: (T) -> Unit,
) {
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    var revision by remember(owner, source) { mutableIntStateOf(0) }
    val rows = remember(lifecycle, owner, source, revision) { PersonalUiaDirectoryRows<T>() }
    if (!rows.shouldShow(opening)) return
    if (source != null) {
        LaunchedEffect(rows) {
            lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) { rows.show(load, release) }
        }
    }
    Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(6.dp)) {
        Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
            Text(stringResource(title), Modifier.weight(1f), style = MaterialTheme.typography.titleMedium)
            if (source != null) {
                TextButton(enabled = idle && !rows.loading, onClick = { revision++ }) {
                    Text(stringResource(R.string.unified_home_refresh))
                }
            }
        }
        val choices = rows.entries
        val message = when {
            source == null -> disconnected
            rows.loading -> R.string.personal_uia_directory_loading
            choices == null -> unavailable
            choices.isEmpty() -> empty
            else -> null
        }
        if (message != null) {
            Text(stringResource(message), style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
        } else if (choices != null) {
            val names = choices.map(name)
            val ordinals = personalUiaNameOrdinals(names)
            choices.forEachIndexed { index, choice ->
                val label = ordinals[index]?.let {
                    stringResource(R.string.personal_uia_distinct_saved, names[index], it)
                } ?: names[index]
                Surface(
                    modifier = Modifier.fillMaxWidth(),
                    shape = MaterialTheme.shapes.medium,
                    color = MaterialTheme.colorScheme.surfaceContainer,
                    enabled = enabled,
                    onClick = {
                        if (enabled && rows.contains(choice) && lifecycle.currentState == Lifecycle.State.RESUMED) {
                            onSelect(choice)
                        }
                    },
                ) {
                    Column(Modifier.padding(horizontal = 16.dp, vertical = 14.dp)) {
                        Text(label, style = MaterialTheme.typography.titleSmall)
                        status(choice)?.let {
                            Text(stringResource(it), style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                        }
                    }
                }
            }
        }
    }
}
