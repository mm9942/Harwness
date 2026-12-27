package dev.harw.mobile

import android.content.Context
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.LocalModel
import uniffi.harw_mobile_ffi.ModelFileState
import uniffi.harw_mobile_ffi.ProviderKind
import uniffi.harw_mobile_ffi.ProviderStore
import uniffi.harw_mobile_ffi.UiaModelChoice
import uniffi.harw_mobile_ffi.UiaRoomPersonaInfo
import uniffi.harw_mobile_ffi.UiaStore

private const val LocalRoute = "local-gguf"
private const val LocalSelection = "$LocalRoute/"

// A room may be visible alongside a second activity that changes the
// device default or an explicit UIA choice. Never cache either across a write.
private val modelChanges = MutableStateFlow(0L)
internal val localUiaModelRevision = modelChanges.asStateFlow()

// A chat assignment changes the ordinary chat pickers only. Changing a UIA
// or the device default can also affect every chat inheriting that model.
private val chatModelChanges = MutableStateFlow(0L)
internal val localChatModelRevision = chatModelChanges.asStateFlow()

@Composable
internal fun chatModelRevision(local: Boolean = true): Long =
    if (local) localChatModelRevision.collectAsState().value else 0L

internal fun notifyChatModelChange() = chatModelChanges.update { it + 1 }

internal fun notifyRoomModelChange() {
    modelChanges.update { it + 1 }
    notifyChatModelChange()
}

private val localUiaWrites = Mutex()

/** Serialize the settings page and private room. A native write may have saved
 * the assignment before it fails to store the separate provider approval. */
internal suspend fun writeLocalUiaIfCurrent(revision: Long, write: () -> Boolean): Boolean =
    localUiaWrites.withLock {
        if (revision != localUiaModelRevision.value) return@withLock false
        var mayHaveChanged = true
        try {
            mayHaveChanged = write()
            mayHaveChanged
        } finally {
            if (mayHaveChanged) notifyRoomModelChange()
        }
    }

internal fun ProviderStore.activateDeviceRoute(route: String, model: String) {
    activateRoute(route, model)
    notifyRoomModelChange()
}

/** Which model answers in the private chat of one phone UIA. */
internal sealed interface LocalUiaModelState {
    data object Loading : LocalUiaModelState
    data object Failed : LocalUiaModelState
    /** Always approved for exactly the destination it names. */
    class Chosen(val choice: UiaModelChoice) : LocalUiaModelState
    class ActiveLocal(val model: String) : LocalUiaModelState
    /** [outdated]: a model is stored, but not or no longer approved for the private chat. */
    class NeedsChoice(val outdated: Boolean, val pending: UiaModelChoice? = null) : LocalUiaModelState
}

/** An unapproved choice is never replaced by the active model or by another provider. */
internal fun localUiaModelState(choice: UiaModelChoice?, activeLocal: String?): LocalUiaModelState = when {
    choice != null -> if (choice.approved) LocalUiaModelState.Chosen(choice)
        else LocalUiaModelState.NeedsChoice(true, choice.pendingRoomApproval())
    !activeLocal.isNullOrBlank() -> LocalUiaModelState.ActiveLocal(activeLocal)
    else -> LocalUiaModelState.NeedsChoice(false)
}

internal fun UiaModelChoice.pendingRoomApproval(): UiaModelChoice? =
    takeIf { !approved && !onDevice && selection.isNotBlank() && destination.isNotBlank() && providerName.isNotBlank() }

/** A private-chat confirmation must never replace a model changed elsewhere.
 * Re-read both halves of the choice under localUiaWrites. */
internal fun UiaStore.approveStoredRoomModel(uiaId: String, shown: UiaModelChoice): Boolean {
    val current = roomModel(uiaId)?.pendingRoomApproval() ?: return false
    if (shown.selection != current.selection || shown.destination != current.destination) return false
    setUiaModel(
        uiaId = uiaId, model = current.selection, effort = current.effort,
        approvedDestination = current.destination,
    )
    return true
}

internal val LocalUiaModelState.sendable: Boolean
    get() = this is LocalUiaModelState.Chosen || this is LocalUiaModelState.ActiveLocal

/** The shown selection unchanged; null for the active local model, which is sent without a model field. */
internal val LocalUiaModelState.sentModel: String?
    get() = (this as? LocalUiaModelState.Chosen)?.choice?.selection

internal val LocalUiaModelState.destination: UiaRoomDestination
    get() = when (this) {
        LocalUiaModelState.Loading, LocalUiaModelState.Failed -> UiaRoomDestination.Unknown
        is LocalUiaModelState.Chosen ->
            if (choice.onDevice) UiaRoomDestination.OnDevice else UiaRoomDestination.Provider(choice.providerName)
        is LocalUiaModelState.ActiveLocal -> UiaRoomDestination.OnDevice
        is LocalUiaModelState.NeedsChoice -> UiaRoomDestination.NotChosen
    }

/** [persona] is null if it could not be read; [missing] only if the UIA is known not to exist. */
internal class LocalUiaRoomSetup(
    val persona: UiaRoomPersonaInfo?,
    val missing: Boolean,
    val model: LocalUiaModelState,
) {
    val notice: UiaRoomPersonaNotice
        get() = when {
            persona == null -> UiaRoomPersonaNotice.None
            !persona.hasPersona -> UiaRoomPersonaNotice.Empty
            persona.truncated -> UiaRoomPersonaNotice.Shortened
            else -> UiaRoomPersonaNotice.None
        }
}

// The only calls for the room model. Always named arguments: the store has several
// neighbouring String parameters, and a mixed-up one would be stored silently.
private fun UiaStore.checkRoomModel(selection: String): UiaModelChoice = checkUiaModel(selection = selection)

private fun UiaStore.roomModel(uiaId: String): UiaModelChoice? = uiaModel(uiaId = uiaId)

private fun UiaStore.saveRoomModel(uiaId: String, selection: String?, approvedDestination: String?) {
    // The store writes model and effort together, so keep the stored effort.
    val stored = roomModel(uiaId)
    val effort = if (stored != null) stored.effort else localAssistant().takeIf { it.uiaId == uiaId }?.effort
    setUiaModel(uiaId = uiaId, model = selection, effort = effort, approvedDestination = approvedDestination)
}


/** The native check of an on-device model needs the current model folder. */
private fun configureRoomModels(context: Context): String {
    val dir = ModelStore(context.applicationContext).modelsDir().path
    uniffi.harw_mobile_ffi.configureLocalModelsDir(context.filesDir.path, dir)
    return dir
}

private fun readRoomModelState(context: Context, uiaId: String): LocalUiaModelState {
    val folder = roomRead { configureRoomModels(context) }
    val choice = UiaStore(context.filesDir.path).use { it.roomModel(uiaId) }
    // Without the folder nothing is known about a local model. A provider model does not need it.
    if (folder == null && choice?.onDevice == true) return LocalUiaModelState.Failed
    val active = if (choice != null) null else {
        ProviderStore(context.filesDir.path, AndroidPlatformKeystore(context)).use { store ->
            store.homeInfo().takeIf { it.activeProvider == LocalRoute }?.activeModel
        }
    }
    return localUiaModelState(choice, active)
}

/** Null on any failure, so that unreadable stays distinct from empty. */
private inline fun <T> roomRead(read: () -> T): T? = try {
    read()
} catch (cancelled: CancellationException) {
    throw cancelled
} catch (_: LinkageError) {
    null
} catch (_: Exception) {
    null
}

/** Name, persona state and model for the open room. Reads only; no room is needed. */
internal suspend fun readLocalUiaRoomSetup(context: Context, uia: LocalPersonalUiaChoice): LocalUiaRoomSetup =
    withContext(Dispatchers.IO) {
        val persona = roomRead {
            // A result without a value means that the UIA is gone.
            listOf(UiaStore(context.filesDir.path).use { it.uiaRoomPersona(uiaId = uia.id) })
        }
        val missing = persona != null && persona.single() == null
        val model = if (missing) null else roomRead { readRoomModelState(context, uia.id) }
        LocalUiaRoomSetup(persona?.single(), missing, model ?: LocalUiaModelState.Failed)
    }

private class RoomRoute(val id: String, val models: List<String>)

private class RoomModelPage(
    val state: LocalUiaModelState,
    /** Null means unreadable, not empty. */
    val local: List<LocalModel>?,
    val routes: List<RoomRoute>?,
)

private suspend fun readRoomModelPage(context: Context, uiaId: String): RoomModelPage = withContext(Dispatchers.IO) {
    RoomModelPage(
        state = roomRead { readRoomModelState(context, uiaId) } ?: LocalUiaModelState.Failed,
        local = roomRead {
            uniffi.harw_mobile_ffi.localModels(configureRoomModels(context)).filter { it.state == ModelFileState.COMPLETE }
        },
        routes = roomRead {
            ProviderStore(context.filesDir.path, AndroidPlatformKeystore(context)).use { store ->
                store.routes().filter { it.kind != ProviderKind.LOCAL_GGUF }.map { route ->
                    RoomRoute(route.id, (store.routeModels(route.id) + route.defaultModel).filter { it.isNotBlank() }.distinct())
                }
            }
        },
    )
}

/** What the model button and the choice show. Never the destination digest. */
@Composable
internal fun localUiaRoomModelLabel(state: LocalUiaModelState): String = when (state) {
    is LocalUiaModelState.Chosen ->
        if (state.choice.onDevice) state.choice.selection.removePrefix(LocalSelection) else state.choice.selection
    is LocalUiaModelState.ActiveLocal -> state.model
    is LocalUiaModelState.NeedsChoice -> state.pending?.let {
        stringResource(R.string.local_uia_room_review_saved, it.selection)
    } ?: stringResource(R.string.local_uia_room_choose_model)
    LocalUiaModelState.Loading -> stringResource(R.string.local_uia_room_models_loading)
    LocalUiaModelState.Failed -> stringResource(R.string.local_uia_room_models_failed)
}

/**
 * The model of one phone UIA. Works without an open room. A provider model is
 * stored only after the dialog that names the provider and what it receives.
 */
@Composable
internal fun LocalUiaModelChoiceSection(uia: LocalPersonalUiaChoice, enabled: Boolean, onChanged: () -> Unit) {
    // A new UIA drops the state and the results of the previous one.
    key(uia.id) { RoomModelChoice(uia.id, enabled, onChanged) }
}

@Composable
private fun RoomModelChoice(uiaId: String, enabled: Boolean, onChanged: () -> Unit) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val changed by rememberUpdatedState(onChanged)
    val allowed by rememberUpdatedState(enabled)
    var version by remember { mutableIntStateOf(0) }
    var busy by remember { mutableStateOf(false) }
    var problem by remember { mutableStateOf<Int?>(null) }
    // A provider lookup may finish after another window changes the model.
    // Its result belongs only to the selection that started that lookup.
    val modelRevision = localUiaModelRevision.collectAsState().value
    var confirming by remember(modelRevision) { mutableStateOf<UiaModelChoice?>(null) }
    var openRoute by remember { mutableStateOf<String?>(null) }
    val page by key(modelRevision) {
        produceState<RoomModelPage?>(null, version) { value = readRoomModelPage(context, uiaId) }
    }
    val manager = remember(context) { ModelManager(ModelStore(context.applicationContext)) }
    val download by ModelDownloads.state.collectAsState()

    // One call at a time. Errors use own texts: messages can contain addresses.
    fun act(failure: Int, call: suspend () -> Unit) {
        if (busy || !allowed) return
        busy = true
        problem = null
        scope.launch {
            try {
                call()
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: LinkageError) {
                problem = failure
            } catch (_: Exception) {
                problem = failure
            } finally {
                busy = false
            }
        }
    }

    fun save(
        selection: String?, approvedDestination: String?, pending: UiaModelChoice? = null,
    ) = act(R.string.local_uia_room_model_save_failed) {
        try {
            val saved = withContext(Dispatchers.IO) {
                writeLocalUiaIfCurrent(modelRevision) {
                    if (selection?.startsWith(LocalSelection) == true) configureRoomModels(context)
                    UiaStore(context.filesDir.path).use {
                        if (pending != null) it.approveStoredRoomModel(uiaId, pending)
                        else {
                            it.saveRoomModel(uiaId = uiaId, selection = selection, approvedDestination = approvedDestination)
                            true
                        }
                    }
                }
            }
            if (!saved) problem = R.string.assistant_settings_changed
        } finally {
            // Also after an error: show what is really stored.
            version++
            changed()
        }
    }

    fun review(selection: String) = act(R.string.local_uia_room_model_check_failed) {
        val choice = withContext(Dispatchers.IO) {
            UiaStore(context.filesDir.path).use { it.checkRoomModel(selection) }
        }
        if (modelRevision != localUiaModelRevision.value) return@act
        if (choice.onDevice || choice.destination.isBlank()) problem = R.string.local_uia_room_model_check_failed
        else confirming = choice
    }

    val shown = page
    val state = shown?.state ?: LocalUiaModelState.Loading
    val usable = enabled && !busy
    Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(6.dp)) {
        Text(
            when (state) {
                LocalUiaModelState.Loading -> stringResource(R.string.local_uia_room_models_loading)
                LocalUiaModelState.Failed -> stringResource(R.string.local_uia_room_model_unreadable)
                is LocalUiaModelState.Chosen -> stringResource(R.string.local_uia_room_model_current, localUiaRoomModelLabel(state))
                is LocalUiaModelState.ActiveLocal ->
                    stringResource(R.string.local_uia_room_model_active, localUiaRoomModelLabel(state))
                is LocalUiaModelState.NeedsChoice -> stringResource(
                    if (state.outdated) R.string.local_uia_room_model_outdated else R.string.local_uia_room_model_none,
                )
            },
        )
        Text(
            stringResource(R.string.local_uia_room_model_scope),
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        problem?.let { StatusMessage(stringResource(it), error = true) }
        if (busy) LinearProgressIndicator(Modifier.fillMaxWidth())
        if (shown != null) {
            if (state is LocalUiaModelState.NeedsChoice && state.pending != null) {
                StoredRoomApproval(uiaId, state.pending, usable, modelRevision) { save(it.selection, it.destination, it) }
            }
            TextButton(enabled = usable, onClick = { save(null, null) }) {
                Text(stringResource(R.string.local_uia_room_use_active_model))
            }
            Text(stringResource(R.string.live_chat_device), style = MaterialTheme.typography.titleSmall)
            val local = shown.local
            val effective = when (state) {
                is LocalUiaModelState.Chosen ->
                    if (state.choice.onDevice) state.choice.selection.removePrefix(LocalSelection) else null
                is LocalUiaModelState.ActiveLocal -> state.model
                else -> null
            }
            when {
                local == null -> Text(stringResource(R.string.local_uia_room_models_failed))
                local.isEmpty() -> Text(stringResource(R.string.local_uia_room_models_empty))
            }
            local?.firstOrNull { it.id == effective }?.let { model ->
                ProjectorBlock(
                    model, manager, download, !usable,
                    requestDownload = { file -> if (allowed) ModelDownloads.start(context, file) },
                )
            }
            local?.forEach { model ->
                TextButton(enabled = usable, onClick = { save(LocalSelection + model.id, null) }) {
                    Text(model.label.ifBlank { model.id })
                }
            }
            Text(stringResource(R.string.local_uia_room_providers), style = MaterialTheme.typography.titleSmall)
            val routes = shown.routes
            when {
                routes == null -> Text(stringResource(R.string.local_uia_room_providers_failed))
                routes.isEmpty() -> Text(stringResource(R.string.local_uia_room_providers_empty))
            }
            routes?.forEach { route ->
                TextButton(onClick = { openRoute = if (openRoute == route.id) null else route.id }) { Text(route.id) }
                if (openRoute == route.id) {
                    if (route.models.isEmpty()) {
                        Text(stringResource(R.string.local_uia_room_provider_no_models), Modifier.padding(start = 12.dp))
                    }
                    route.models.forEach { model ->
                        TextButton(
                            enabled = usable,
                            onClick = { review("${route.id}/$model") },
                            modifier = Modifier.padding(start = 12.dp),
                        ) { Text(model) }
                    }
                }
            }
        }
    }

    confirming?.let { choice ->
        RoomProviderConfirmation(choice, usable, onClose = { confirming = null }) {
            save(choice.selection, choice.destination)
        }
    }
}

@Composable
internal fun StoredRoomApproval(
    uiaId: String, pending: UiaModelChoice, enabled: Boolean, modelRevision: Long, onApprove: (UiaModelChoice) -> Unit,
) {
    var review by remember(uiaId, pending.selection, pending.destination, modelRevision) { mutableStateOf(false) }
    TextButton(enabled = enabled, onClick = { review = true }) {
        Text(stringResource(R.string.local_uia_room_review_saved, pending.selection))
    }
    if (review) {
        RoomProviderConfirmation(pending, enabled, onClose = { review = false }) { onApprove(pending) }
    }
}

@Composable
private fun RoomProviderConfirmation(
    choice: UiaModelChoice, usable: Boolean, onClose: () -> Unit, onConfirm: () -> Unit,
) {
    AlertDialog(
        onDismissRequest = onClose,
        title = { Text(stringResource(R.string.local_uia_room_provider_confirm_title)) },
        text = {
            Column(
                Modifier.heightIn(max = 360.dp).verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                Text(stringResource(R.string.local_uia_room_provider_confirm_target, choice.providerName, choice.selection))
                Text(stringResource(R.string.local_uia_room_provider_confirm_intro))
                for (item in listOf(
                    R.string.local_uia_room_sent_message, R.string.local_uia_room_sent_history,
                    R.string.local_uia_room_sent_persona, R.string.local_uia_room_sent_memory,
                    R.string.local_uia_room_sent_photo,
                )) Text(stringResource(R.string.local_uia_room_list_item, stringResource(item)))
                Text(stringResource(R.string.local_uia_room_notes_not_sent))
            }
        },
        confirmButton = {
            TextButton(enabled = usable, onClick = {
                onClose()
                onConfirm()
            }) { Text(stringResource(R.string.local_uia_room_provider_confirm)) }
        },
        dismissButton = {
            TextButton(onClick = onClose) { Text(stringResource(R.string.common_cancel)) }
        },
    )
}
