package dev.harw.mobile

import android.content.Context
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilterChip
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.RadioButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.LocalAssistantSetup
import uniffi.harw_mobile_ffi.MobileException
import uniffi.harw_mobile_ffi.MobilePersonalUiaAvailability
import uniffi.harw_mobile_ffi.MobilePersonalUiaChoice
import uniffi.harw_mobile_ffi.ProviderStore
import uniffi.harw_mobile_ffi.UiaModelChoice
import uniffi.harw_mobile_ffi.UiaStore

private const val LOCAL_MODEL_PREFIX = "local-gguf/"

/** `null` = the device default. Model names can contain slashes; only the first one separates the route. */
internal fun localUiaModelLabel(context: Context, selection: String?): String = when {
    selection == null -> context.getString(R.string.assistant_settings_model_default)
    selection.startsWith(LOCAL_MODEL_PREFIX) ->
        context.getString(R.string.live_chat_device_model, selection.substringAfter('/'))
    else -> selection
}

/** One changed half of the stored pair; `null` = the default. */
internal sealed interface LocalUiaChange {
    data class Model(val value: String?) : LocalUiaChange
    data class Effort(val value: String?) : LocalUiaChange
}

/** Model to effort for a write. The receiver is a fresh read and supplies the other half.
 * It reports the effort of the chosen UIA only, so any other [uiaId] gets no write. */
internal fun LocalAssistantSetup.withChange(uiaId: String, change: LocalUiaChange): Pair<String?, String?>? {
    if (this.uiaId != uiaId || !available) return null
    return when (change) {
        is LocalUiaChange.Model -> change.value to effort
        is LocalUiaChange.Effort -> model to change.value
    }
}

private class LocalUiaRow(val choice: LocalPersonalUiaChoice, val model: String?)

private class LocalUiaPage(
    val setup: LocalAssistantSetup,
    val rows: List<LocalUiaRow>,
    val modelUsable: Boolean,
    val pending: UiaModelChoice?,
)

private enum class LocalUiaPlace { Choice, Model, Effort }

/** The native check of an on-device model needs the current model folder. */
private fun configureLocalModels(context: Context, selection: String?) {
    if (selection?.startsWith(LOCAL_MODEL_PREFIX) != true) return
    uniffi.harw_mobile_ffi.configureLocalModelsDir(
        context.filesDir.path, ModelStore(context.applicationContext).modelsDir().path,
    )
}

private suspend fun readLocalUiaPage(context: Context): LocalUiaPage = withContext(Dispatchers.IO) {
    val files = context.filesDir.path
    val (setup, choices) = UiaStore(files).use { it.localAssistant() to localPersonalUiaChoices(it.listUias()) }
    ProviderStore(files, AndroidPlatformKeystore(context)).use { store ->
        val rows = choices.map { LocalUiaRow(it, store.effectiveChatModel(null, it.id)) }
        val model = setup.model
        val usable = model == null || try {
            // An unreadable model folder also only affects this model: another one can still be chosen.
            configureLocalModels(context, model)
            store.validateChatModel(model)
            true
        } catch (_: MobileException) {
            false
        }
        val pending = setup.uiaId?.takeIf { setup.available && usable && setup.model != null }?.let { id ->
            try {
                UiaStore(files).use { it.uiaModel(id) }?.takeIf { it.selection == setup.model }?.pendingRoomApproval()
            } catch (_: MobileException) {
                null
            }
        }
        LocalUiaPage(setup, rows, usable, pending)
    }
}

/** False if the UIA is no longer the chosen one; nothing is written then. */
private fun UiaStore.saveLocalUia(context: Context, uiaId: String, change: LocalUiaChange): Boolean {
    val (model, effort) = localAssistant().withChange(uiaId, change) ?: return false
    configureLocalModels(context, model)
    setUiaModel(uiaId, model, effort)
    return true
}

/** The UIA of this device with its model and effort. Definitions are managed in [UiaScreen]. */
@OptIn(ExperimentalMaterial3Api::class, ExperimentalLayoutApi::class)
@Composable
internal fun LocalAssistantSettingsScreen(
    onBack: () -> Unit,
    onManageUias: () -> Unit,
    onOpenProviders: () -> Unit,
    onOpenLocalModels: () -> Unit,
) {
    val context = LocalContext.current
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    // Capture the rendered version in callbacks, including delayed sheet results.
    val modelRevision = localUiaModelRevision.collectAsState().value
    var page by remember(modelRevision) { mutableStateOf<LocalUiaPage?>(null) }
    var failed by remember(modelRevision) { mutableStateOf(false) }
    var busy by remember { mutableStateOf(false) }
    var notice by remember { mutableStateOf<Pair<LocalUiaPlace, Int>?>(null) }
    // The UIA for which the sheet was opened.
    var modelFor by remember(modelRevision) { mutableStateOf<String?>(null) }
    var writes by remember { mutableIntStateOf(0) }
    var loads by remember { mutableIntStateOf(0) }

    suspend fun reload() {
        val started = writes
        val next = try {
            readLocalUiaPage(context)
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            null
        }
        // Read before or during a write: it can show the old setting again.
        if (started != writes || modelRevision != localUiaModelRevision.value) return
        page = next
        failed = next == null
        if (modelFor != next?.setup?.uiaId) modelFor = null
        loads++
    }

    // Written once and finished even if the page closes meanwhile. Never repeated.
    fun save(place: LocalUiaPlace, write: UiaStore.() -> Boolean) {
        if (busy) return
        busy = true
        notice = null
        writes++
        jobs.launch {
            try {
                val problem = try {
                    val saved = withContext(Dispatchers.IO + NonCancellable) {
                        writeLocalUiaIfCurrent(modelRevision) {
                            UiaStore(context.filesDir.path).use { it.write() }
                        }
                    }
                    if (saved) null else R.string.assistant_settings_changed
                } catch (cancelled: CancellationException) {
                    throw cancelled
                } catch (_: Exception) {
                    R.string.assistant_settings_save_failed
                }
                notice = problem?.let { place to it }
            } finally {
                busy = false
                // Reload the current revision, including failed writes and revisions
                // that arrived in another window while this one was busy.
                writes++
            }
        }
    }

    LaunchedEffect(lifecycle, modelRevision, writes) {
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) { if (!busy) reload() }
    }

    Column(Modifier.fillMaxSize()) {
        HarwHeader(title = stringResource(R.string.assistant_settings_local_title), onBack = onBack) {}
        Column(
            Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(horizontal = pageInset, vertical = 16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            val shown = page
            val setup = shown?.setup
            val uiaId = if (setup?.available == true) setup.uiaId?.takeIf { it.isNotBlank() } else null
            // Without a usable UIA only the list is left to show the message at.
            val problem = notice?.let { (if (uiaId == null) LocalUiaPlace.Choice else it.first) to it.second }

            @Composable
            fun Problem(place: LocalUiaPlace) {
                problem?.takeIf { it.first == place }?.let { StatusMessage(stringResource(it.second), error = true) }
            }

            if (shown == null || setup == null) {
                Problem(LocalUiaPlace.Choice)
                if (failed) {
                    StatusMessage(stringResource(R.string.personal_uia_directory_phone_failed), error = true)
                    TextButton(enabled = !busy, onClick = {
                        failed = false
                        jobs.launch { reload() }
                    }) { Text(stringResource(R.string.unified_home_refresh)) }
                } else {
                    Text(stringResource(R.string.personal_uia_directory_loading), style = MaterialTheme.typography.bodyMedium)
                }
            } else {
                if (!setup.available) {
                    StatusMessage(
                        stringResource(
                            if (setup.uiaId.isNullOrBlank()) R.string.assistant_settings_local_unset
                            else R.string.assistant_settings_local_missing,
                        ),
                        error = true,
                    )
                }
                Text(stringResource(R.string.assistant_settings_local_scope), style = MaterialTheme.typography.bodyMedium)
                if (shown.rows.isEmpty()) {
                    Text(stringResource(R.string.personal_uia_directory_phone_empty), style = MaterialTheme.typography.bodyMedium)
                } else {
                    val unnamed = stringResource(R.string.personal_uia_unnamed_local_definition)
                    val names = shown.rows.map { it.choice.name.ifBlank { unnamed } }
                    val ordinals = personalUiaNameOrdinals(names, shown.rows.map { it.choice.id })
                    Column(Modifier.selectableGroup()) {
                        shown.rows.forEachIndexed { index, row ->
                            val id = row.choice.id
                            UiaChoiceRow(
                                names[index], ordinals[index], localUiaModelLabel(context, row.model),
                                selected = id == setup.uiaId, enabled = !busy,
                            ) {
                                if (id != uiaId) save(LocalUiaPlace.Choice) {
                                    activateUia(id)
                                    true
                                }
                            }
                        }
                    }
                }
                Problem(LocalUiaPlace.Choice)

                if (uiaId != null) {
                    Text(stringResource(R.string.assistant_settings_model), style = MaterialTheme.typography.titleMedium)
                    // A new model starts from the placeholder, never from the label of the previous one.
                    val label by key(setup.model) { rememberLocalModelLabel(loads, pendingSelection = setup.model) }
                    Text(
                        if (setup.model != null) label
                        else stringResource(R.string.assistant_settings_model_default_named, label),
                        style = MaterialTheme.typography.bodyMedium,
                    )
                    if (!shown.modelUsable) {
                        StatusMessage(stringResource(R.string.assistant_settings_model_missing), error = true)
                    }
                    OutlinedButton(enabled = !busy, onClick = { modelFor = uiaId }) {
                        Text(stringResource(R.string.assistant_settings_model_change))
                    }
                    shown.pending?.let { pending ->
                        StoredRoomApproval(uiaId, pending, !busy, modelRevision) { exact ->
                            save(LocalUiaPlace.Model) {
                                localAssistant().uiaId == uiaId && approveStoredRoomModel(uiaId, exact)
                            }
                        }
                    }
                    Problem(LocalUiaPlace.Model)

                    Text(stringResource(R.string.assistant_settings_effort), style = MaterialTheme.typography.titleMedium)
                    FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                        (listOf<String?>(null) + EFFORT_LEVELS).forEach { level ->
                            FilterChip(
                                selected = setup.effort == level,
                                enabled = !busy,
                                onClick = {
                                    if (level != setup.effort) save(LocalUiaPlace.Effort) {
                                        saveLocalUia(context, uiaId, LocalUiaChange.Effort(level))
                                    }
                                },
                                label = { Text(level ?: stringResource(R.string.personal_uia_settings_default)) },
                            )
                        }
                    }
                    Text(
                        stringResource(R.string.assistant_settings_effort_note),
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                    Problem(LocalUiaPlace.Effort)
                }
            }

            HostToolsChoice()

            OutlinedButton(enabled = !busy, onClick = onManageUias) { Text(stringResource(R.string.assistant_settings_manage)) }
            OutlinedButton(enabled = !busy, onClick = onOpenProviders) { Text(stringResource(R.string.settings_hub_device_providers)) }
            OutlinedButton(enabled = !busy, onClick = onOpenLocalModels) { Text(stringResource(R.string.settings_hub_local_models)) }

            val target = modelFor
            if (target != null && target == uiaId) {
                ModalBottomSheet(
                    onDismissRequest = { modelFor = null },
                    sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
                ) {
                    HarwDialogGestureBar()
                    LocalModelSheet(
                        onChanged = {},
                        canChange = { !busy },
                        pendingSelection = setup?.model,
                        onPick = { selection ->
                            modelFor = null
                            save(LocalUiaPlace.Model) { saveLocalUia(context, target, LocalUiaChange.Model(selection)) }
                        },
                    )
                }
            }
        }
    }
}

@Composable
private fun UiaChoiceRow(
    name: String,
    ordinal: Int?,
    detail: String,
    selected: Boolean,
    enabled: Boolean,
    onClick: () -> Unit,
) {
    Row(
        Modifier.fillMaxWidth()
            .selectable(selected = selected, enabled = enabled, role = Role.RadioButton, onClick = onClick)
            .padding(vertical = 10.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        RadioButton(selected = selected, onClick = null, enabled = enabled)
        Column(Modifier.padding(start = 12.dp)) {
            PersonalUiaChoiceText(name, ordinal, style = MaterialTheme.typography.bodyLarge)
            Text(detail, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
    }
}

/** Whether a UIA is chosen for this server profile. Needs no connection. */
@Composable
internal fun cloudUiaNotice(state: WorkspaceState): Int {
    val context = LocalContext.current
    val scope = state.cloudUiaScope()
    val read by produceState<Pair<String, Int>?>(null, context, scope) {
        if (scope == null) return@produceState
        value = scope to try {
            val chosen = withContext(Dispatchers.IO) { DeviceAssistantSettings(context).hasCloudChoice(scope) }
            if (chosen) R.string.assistant_settings_cloud_set else R.string.assistant_settings_cloud_unset
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            R.string.assistant_open_failed
        }
    }
    return when {
        // The last result can still belong to another profile.
        scope != null -> read?.takeIf { it.first == scope }?.second ?: R.string.personal_uia_directory_loading
        state.setupPending -> R.string.settings_hub_access_loading
        else -> R.string.settings_hub_access_no_profile
    }
}

internal enum class CloudUiaPageState { NoSource, Loading, Failed, Missing, Empty, NotSet, Chosen }

/** [count] is null if the list could not be read, which is not an empty list. */
internal fun cloudUiaPageState(
    connected: Boolean,
    loading: Boolean,
    count: Int?,
    chosen: Boolean,
    hasSetting: Boolean,
): CloudUiaPageState = when {
    !connected -> CloudUiaPageState.NoSource
    loading -> CloudUiaPageState.Loading
    count == null -> CloudUiaPageState.Failed
    hasSetting && !chosen -> CloudUiaPageState.Missing
    count == 0 -> CloudUiaPageState.Empty
    chosen -> CloudUiaPageState.Chosen
    else -> CloudUiaPageState.NotSet
}

/** The UIA this device uses on the current server. Choosing one opens no conversation and grants nothing. */
@Composable
internal fun CloudUiaSettingsScreen(
    connection: HarwConnection,
    onBack: () -> Unit,
    onOpenConnection: () -> Unit,
    onProtect: () -> Unit,
) {
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    val state by connection.state.collectAsState()
    val source = personalUiaSource(state)
    var revision by remember(connection, source) { mutableIntStateOf(0) }
    var saving by remember(connection, source) { mutableStateOf(false) }
    var saveFailed by remember(connection, source) { mutableStateOf(false) }
    // List, chosen row and stored setting come from one read and are released together.
    val rows = remember(lifecycle, connection, source, revision) { PersonalUiaDirectoryRows<CloudUiaRows>() }
    if (source != null) {
        LaunchedEffect(source) { onProtect() }
        LaunchedEffect(rows) {
            lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
                rows.show({ connection.cloudUiaRows(source)?.let { listOf(it) } }, { it.close() })
            }
        }
    }
    val list = rows.entries?.firstOrNull()
    val status = cloudUiaPageState(
        connected = source != null,
        loading = rows.loading,
        count = list?.choices?.size,
        chosen = list?.chosen != null,
        hasSetting = list?.hasSetting == true,
    )

    fun choose(owner: CloudUiaRows, choice: MobilePersonalUiaChoice) {
        if (source == null || saving || !rows.contains(owner) || choice === owner.chosen ||
            lifecycle.currentState != Lifecycle.State.RESUMED || !connection.personalUiaSourceCurrent(source)
        ) return
        saving = true
        saveFailed = false
        // The row's handle is used before the first suspension, while the list is current.
        jobs.launch(start = CoroutineStart.UNDISPATCHED) {
            try {
                val saved = try {
                    connection.chooseCloudUia(source, choice)
                } catch (cancelled: CancellationException) {
                    throw cancelled
                } catch (_: Exception) {
                    false
                }
                if (saved) {
                    revision++
                } else {
                    saveFailed = true
                }
            } finally {
                saving = false
            }
        }
    }

    Column(Modifier.fillMaxSize()) {
        HarwHeader(title = stringResource(R.string.assistant_settings_cloud_title), onBack = onBack) {}
        Column(
            Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(horizontal = pageInset, vertical = 16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Text(stringResource(R.string.assistant_settings_cloud_scope), style = MaterialTheme.typography.bodyMedium)
            if (source != null) {
                Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                    Text(
                        stringResource(R.string.personal_uia_directory_server),
                        Modifier.weight(1f), style = MaterialTheme.typography.titleMedium,
                    )
                    TextButton(enabled = !saving && !rows.loading, onClick = {
                        saveFailed = false
                        revision++
                    }) { Text(stringResource(R.string.unified_home_refresh)) }
                }
            }
            when (status) {
                CloudUiaPageState.NoSource -> {
                    Text(stringResource(R.string.personal_uia_requires_onion), style = MaterialTheme.typography.bodyMedium)
                    Text(stringResource(cloudUiaNotice(state)), style = MaterialTheme.typography.bodyMedium)
                    OutlinedButton(onClick = onOpenConnection) {
                        Text(stringResource(R.string.assistant_settings_cloud_connect))
                    }
                }
                CloudUiaPageState.Loading ->
                    Text(stringResource(R.string.personal_uia_directory_loading), style = MaterialTheme.typography.bodyMedium)
                CloudUiaPageState.Failed ->
                    StatusMessage(stringResource(R.string.personal_uia_directory_server_failed), error = true)
                CloudUiaPageState.Missing ->
                    StatusMessage(stringResource(R.string.assistant_settings_cloud_missing), error = true)
                CloudUiaPageState.NotSet ->
                    Text(stringResource(R.string.assistant_settings_cloud_unset), style = MaterialTheme.typography.bodyMedium)
                CloudUiaPageState.Empty, CloudUiaPageState.Chosen -> Unit
            }
            if (list != null) {
                if (list.choices.isEmpty()) {
                    Text(stringResource(R.string.personal_uia_directory_server_empty), style = MaterialTheme.typography.bodyMedium)
                } else {
                    val names = list.choices.map { it.displayName }
                    val ordinals = personalUiaNameOrdinals(names, list.choices.map { it.instanceId })
                    Column(Modifier.selectableGroup()) {
                        list.choices.forEachIndexed { index, choice ->
                            val availability = when (choice.availability) {
                                MobilePersonalUiaAvailability.AVAILABLE -> R.string.personal_uia_directory_available
                                MobilePersonalUiaAvailability.CONNECTING -> R.string.workspace_connecting
                                MobilePersonalUiaAvailability.OFFLINE -> R.string.settings_hub_phase_offline
                            }
                            UiaChoiceRow(
                                names[index], ordinals[index], stringResource(availability),
                                selected = choice === list.chosen, enabled = !saving,
                            ) { choose(list, choice) }
                        }
                    }
                }
            }
            if (saveFailed) StatusMessage(stringResource(R.string.assistant_settings_save_failed), error = true)
            val chosen = list?.chosen
            if (source != null && chosen != null) {
                CloudUiaModelSettings(connection, source, chosen, onProtect, onChanged = { revision++ })
            }
        }
    }
}
