package dev.harw.mobile

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.material3.Button
import androidx.compose.material3.LocalTextStyle
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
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
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import java.text.Normalizer
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.awaitCancellation
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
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

/** Compare visible names only. Selection and presentation still use the original values. */
internal fun personalUiaNameKey(name: String): String = Normalizer.normalize(name.trim(), Normalizer.Form.NFC)

/** Number equal names within one source. Moving the active profile to the top
 * must not swap the numbers. IDs only order the group and never enter a label. */
internal fun personalUiaNameOrdinals(names: List<String>, ids: List<String>): List<Int?> {
    require(names.size == ids.size)
    val ordinals = MutableList<Int?>(names.size) { null }
    val groups = names.indices.groupBy { personalUiaNameKey(names[it]) }
    for (group in groups.values) {
        if (group.size < 2) continue
        group.sortedBy { ids[it] }.forEachIndexed { index, row -> ordinals[row] = index + 1 }
    }
    return ordinals
}

/** Put the distinguishing number first in compact chips that can ellipsize. */
@Composable
internal fun personalUiaChoiceLabel(name: String, ordinal: Int?): String =
    if (ordinal == null) name else stringResource(R.string.personal_uia_option_number, ordinal) + " · " + name

/** Pickers scroll vertically. Keep the original name fully readable before a tap,
 * separate from any ordinal, even when a name itself looks like a numbered label. */
@Composable
internal fun PersonalUiaChoiceText(
    name: String,
    ordinal: Int?,
    selected: Boolean = false,
    style: TextStyle = LocalTextStyle.current,
) {
    Column {
        if (ordinal != null) {
            Text(stringResource(R.string.personal_uia_option_number, ordinal), style = MaterialTheme.typography.labelMedium)
        }
        Text(if (selected) "✓ $name" else name, style = style, softWrap = true, maxLines = Int.MAX_VALUE)
    }
}

/** Where the page for the personal UIA was opened from. Fixed for the whole visit. */
internal enum class PersonalUiaEntryPoint { Home, Setup, Reminder, Alert, WorkExport, JobImport, Document }

/** The setup page offers the page only while the server of a paired phone is offline. */
internal fun personalUiaOpensLocal(from: PersonalUiaEntryPoint, viewingLocal: Boolean, paired: Boolean): Boolean =
    when (from) {
        PersonalUiaEntryPoint.Home -> viewingLocal || !paired
        PersonalUiaEntryPoint.Setup, PersonalUiaEntryPoint.Reminder -> true
        PersonalUiaEntryPoint.Alert, PersonalUiaEntryPoint.WorkExport,
        PersonalUiaEntryPoint.JobImport, PersonalUiaEntryPoint.Document -> false
    }

internal enum class PersonalUiaChoiceState { Loading, Unconnected, Failed, Missing, NotSet, Ready }

internal enum class PersonalUiaOpenDecision { Opening, Loading, Unconnected, Failed, Missing, NotSet, Open, Button }

/** Never a substitute: without the chosen UIA only its message is left. */
internal fun personalUiaOpenDecision(
    openLocal: Boolean,
    choice: PersonalUiaChoiceState,
    autoOpen: Boolean,
    enabled: Boolean,
    opening: Boolean,
): PersonalUiaOpenDecision {
    if (opening) return PersonalUiaOpenDecision.Opening
    return when (choice) {
        PersonalUiaChoiceState.Loading -> PersonalUiaOpenDecision.Loading
        // The phone needs no connection. Without its store the setting cannot be read.
        PersonalUiaChoiceState.Unconnected ->
            if (openLocal) PersonalUiaOpenDecision.Failed else PersonalUiaOpenDecision.Unconnected
        PersonalUiaChoiceState.Failed -> PersonalUiaOpenDecision.Failed
        PersonalUiaChoiceState.Missing -> PersonalUiaOpenDecision.Missing
        PersonalUiaChoiceState.NotSet -> PersonalUiaOpenDecision.NotSet
        PersonalUiaChoiceState.Ready ->
            if (autoOpen && enabled) PersonalUiaOpenDecision.Open else PersonalUiaOpenDecision.Button
    }
}

/** One automatic open per visit, and none while something else decides what the page shows. */
internal fun cloudUiaAutoOpen(
    autoOpened: Boolean,
    alertPending: Boolean,
    returning: Boolean,
    documentPicked: Boolean,
    receiptPending: Boolean,
): Boolean = !autoOpened && !alertPending && !returning && !documentPicked && !receiptPending

private fun LocalUiaOpenProblem.message(): Int = when (this) {
    LocalUiaOpenProblem.NotIncluded -> R.string.local_uia_open_not_included
    LocalUiaOpenProblem.HostFailed -> R.string.local_uia_open_host_failed
    LocalUiaOpenProblem.Unavailable -> R.string.local_uia_open_unavailable
    LocalUiaOpenProblem.ProfileChanged -> R.string.local_uia_open_profile_changed
    LocalUiaOpenProblem.VaultBusy -> R.string.local_uia_open_vault_busy
}

/** The UIA chosen for this phone. Opening leads to its private room, never to a work session. */
@Composable
internal fun LocalPersonalUiaDirectory(
    localConnection: HarwConnection,
    opening: LocalUiaOpening,
    onOpen: (LocalPersonalUiaChoice) -> Unit,
    onNewWork: (String) -> Unit,
    onCancel: () -> Unit,
    onOpenSettings: () -> Unit,
) {
    val context = LocalContext.current
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val localState by localConnection.state.collectAsState()
    val phone = localState.localPersonalUiaSource()
    val unnamed = stringResource(R.string.personal_uia_unnamed_local_definition)
    var revision by remember(localConnection, phone) { mutableIntStateOf(0) }
    val rows = remember(lifecycle, localConnection, phone, revision) { PersonalUiaDirectoryRows<LocalUiaSetting>() }
    if (phone != null) {
        LaunchedEffect(rows) {
            lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
                rows.show({ listOf(readLocalUiaSetting(context)) }, {})
            }
        }
    }
    val pending = opening.pending
    val stopped = opening.stopped
    val enabled = pending == null
    fun phoneCurrent() = opening.pending == null && phone != null &&
        phone == localConnection.state.value.localPersonalUiaSource() &&
        lifecycle.currentState == Lifecycle.State.RESUMED

    Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(12.dp)) {
        if (pending != null) {
            Column(
                Modifier.semantics(mergeDescendants = true) { liveRegion = LiveRegionMode.Polite },
                verticalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                Text(
                    stringResource(R.string.local_uia_open_progress, pending.choice.name.ifBlank { unnamed }),
                    style = MaterialTheme.typography.titleSmall,
                )
                Text(stringResource(R.string.local_uia_open_wait), style = MaterialTheme.typography.bodyMedium)
            }
            OutlinedButton(onClick = onCancel) { Text(stringResource(R.string.directory_cancel)) }
        } else if (stopped != null) {
            StatusMessage(
                stringResource(stopped.problem.message()),
                Modifier.semantics { liveRegion = LiveRegionMode.Polite },
                error = true,
            )
            if (stopped.problem == LocalUiaOpenProblem.HostFailed && !stopped.detail.isNullOrBlank()) {
                Text(stopped.detail, style = MaterialTheme.typography.bodySmall)
            }
            LocalUiaActions(
                stopped.choice.name.ifBlank { unnamed },
                enabled = phone != null,
                canOpen = stopped.problem != LocalUiaOpenProblem.NotIncluded,
                onOpen = { if (opening.stopped === stopped && phoneCurrent()) onOpen(stopped.choice) },
                onNewWork = { if (opening.stopped === stopped && phoneCurrent()) onNewWork(stopped.choice.id) },
            )
        } else {
            val entry = rows.entries?.firstOrNull()
            val choice = (entry as? LocalUiaSetting.Chosen)?.choice
            fun entryCurrent() = entry != null && rows.contains(entry) && phoneCurrent()
            val decision = personalUiaOpenDecision(
                openLocal = true,
                choice = when {
                    phone == null -> PersonalUiaChoiceState.Unconnected
                    rows.loading -> PersonalUiaChoiceState.Loading
                    else -> when (entry) {
                        null -> PersonalUiaChoiceState.Failed
                        LocalUiaSetting.NotSet -> PersonalUiaChoiceState.NotSet
                        LocalUiaSetting.Missing -> PersonalUiaChoiceState.Missing
                        is LocalUiaSetting.Chosen -> PersonalUiaChoiceState.Ready
                    }
                },
                autoOpen = opening.autoOpen,
                enabled = enabled,
                opening = false,
            )
            if (decision == PersonalUiaOpenDecision.Open && choice != null) {
                LaunchedEffect(entry) {
                    if (entryCurrent()) {
                        // First, so that Back from the room finds the button.
                        opening.autoOpen = false
                        onOpen(choice)
                    }
                }
            }
            if (decision == PersonalUiaOpenDecision.Button && choice != null) {
                LocalUiaActions(
                    choice.name.ifBlank { unnamed },
                    enabled = enabled,
                    canOpen = true,
                    onOpen = { if (entryCurrent()) onOpen(choice) },
                    onNewWork = { if (entryCurrent()) onNewWork(choice.id) },
                )
            } else {
                PersonalUiaChoiceMessage(decision, retry = phone != null && !rows.loading) { revision++ }
            }
        }
        TextButton(onClick = onOpenSettings) { Text(stringResource(R.string.assistant_settings_open_local)) }
    }
}

@Composable
private fun LocalUiaActions(
    name: String,
    enabled: Boolean,
    canOpen: Boolean,
    onOpen: () -> Unit,
    onNewWork: () -> Unit,
) {
    if (canOpen) {
        Button(enabled = enabled, onClick = onOpen) { Text(stringResource(R.string.assistant_open_named, name)) }
    }
    val label = stringResource(R.string.local_uia_open_work_label, name)
    OutlinedButton(
        enabled = enabled,
        onClick = onNewWork,
        modifier = Modifier.semantics { contentDescription = label },
    ) { Text(stringResource(R.string.local_uia_open_work)) }
}

/** The message for every decision without a button. */
@Composable
private fun PersonalUiaChoiceMessage(decision: PersonalUiaOpenDecision, retry: Boolean, onRetry: () -> Unit) {
    when (decision) {
        PersonalUiaOpenDecision.Loading, PersonalUiaOpenDecision.Open ->
            Text(stringResource(R.string.personal_uia_directory_loading), style = MaterialTheme.typography.bodyMedium)
        PersonalUiaOpenDecision.Unconnected ->
            Text(stringResource(R.string.personal_uia_requires_onion), style = MaterialTheme.typography.bodyMedium)
        PersonalUiaOpenDecision.NotSet ->
            Text(stringResource(R.string.assistant_open_not_set), style = MaterialTheme.typography.bodyMedium)
        PersonalUiaOpenDecision.Missing -> StatusMessage(stringResource(R.string.assistant_open_missing), error = true)
        PersonalUiaOpenDecision.Failed -> {
            StatusMessage(stringResource(R.string.assistant_open_failed), error = true)
            TextButton(enabled = retry, onClick = onRetry) { Text(stringResource(R.string.unified_home_refresh)) }
        }
        // The page above already shows that the UIA is being checked.
        PersonalUiaOpenDecision.Opening, PersonalUiaOpenDecision.Button -> Unit
    }
}

/** The UIA chosen for this server profile. Opening only reads its conversation. */
@Composable
internal fun CloudPersonalUiaDirectory(
    connection: HarwConnection,
    source: PersonalUiaSource?,
    enabled: Boolean,
    opening: Boolean,
    autoOpen: Boolean,
    onAutoOpen: () -> Unit,
    onOpen: (PersonalUiaSource, MobilePersonalUiaChoice) -> Unit,
    onOpenSettings: () -> Unit,
) {
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    var revision by remember(connection, source) { mutableIntStateOf(0) }
    val rows = remember(lifecycle, connection, source, revision) { PersonalUiaDirectoryRows<CloudUiaRows>() }
    if (!rows.shouldShow(opening)) return
    if (source != null) {
        LaunchedEffect(rows) {
            lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
                rows.show({ connection.cloudUiaRows(source, forOpening = true)?.let { listOf(it) } }, { it.close() })
            }
        }
    }
    val list = rows.entries?.firstOrNull()
    val chosen = list?.chosen
    fun current() = source != null && list != null && rows.contains(list) &&
        connection.personalUiaSourceCurrent(source) && lifecycle.currentState == Lifecycle.State.RESUMED
    val decision = personalUiaOpenDecision(
        openLocal = false,
        choice = when {
            source == null -> PersonalUiaChoiceState.Unconnected
            rows.loading -> PersonalUiaChoiceState.Loading
            list == null -> PersonalUiaChoiceState.Failed
            chosen != null -> PersonalUiaChoiceState.Ready
            list.hasSetting -> PersonalUiaChoiceState.Missing
            else -> PersonalUiaChoiceState.NotSet
        },
        autoOpen = autoOpen,
        enabled = enabled,
        opening = opening,
    )
    if (decision == PersonalUiaOpenDecision.Open && source != null && chosen != null) {
        LaunchedEffect(list) {
            if (current()) {
                onAutoOpen()
                onOpen(source, chosen)
            }
        }
    }
    Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(12.dp)) {
        if (decision == PersonalUiaOpenDecision.Button && source != null && chosen != null) {
            Button(enabled = enabled, onClick = { if (enabled && current()) onOpen(source, chosen) }) {
                Text(stringResource(R.string.assistant_open_named, chosen.displayName))
            }
        } else {
            PersonalUiaChoiceMessage(decision, retry = source != null && !rows.loading) { revision++ }
        }
        TextButton(onClick = onOpenSettings) { Text(stringResource(R.string.assistant_settings_open_cloud)) }
    }
}
