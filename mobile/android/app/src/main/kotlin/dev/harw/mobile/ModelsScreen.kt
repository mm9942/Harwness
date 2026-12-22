package dev.harw.mobile

import android.Manifest
import android.app.Activity
import android.app.ActivityManager
import android.content.Context
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import androidx.core.content.ContextCompat
import java.util.Locale
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Job
import kotlinx.coroutines.launch
import uniffi.harw_mobile_ffi.CatalogModel
import uniffi.harw_mobile_ffi.LocalModel
import uniffi.harw_mobile_ffi.MobileException
import uniffi.harw_mobile_ffi.ModelFileState
import uniffi.harw_mobile_ffi.ModelOrigin
import uniffi.harw_mobile_ffi.ModelVerification
import uniffi.harw_mobile_ffi.ProjectorInfo
import uniffi.harw_mobile_ffi.VisionAddon

private const val BytesPerGb = 1_000_000_000.0
private const val BytesPerMb = 1_000_000L
private const val ShaPreviewChars = 16
private const val LegacyStorageMaxSdk = 29
private const val NotificationPermissionMinSdk = 33

internal fun gb(bytes: Long): String = String.format(Locale.US, "%.1f GB", bytes / BytesPerGb)

internal fun downloadFraction(done: Long, total: Long): Float =
    if (total <= 0L) 0f else (done.toFloat() / total.toFloat()).coerceIn(0f, 1f)

private fun noSpaceText(context: Context, neededBytes: Long, freeBytes: Long): String =
    context.getString(R.string.models_screen_no_space, neededBytes / BytesPerMb, freeBytes / BytesPerMb)

@Composable
private fun stateText(model: CatalogModel, local: LocalModel?): String =
    when (local?.state ?: ModelFileState.MISSING) {
        ModelFileState.MISSING -> stringResource(R.string.models_screen_state_missing)
        ModelFileState.PARTIAL -> {
            val done = local?.bytesOnDisk?.toLong() ?: 0L
            stringResource(R.string.models_screen_state_partial, downloadPercent(done, model.sizeBytes.toLong()))
        }
        ModelFileState.COMPLETE ->
            if (local?.verification == ModelVerification.VERIFIED) {
                stringResource(R.string.models_screen_state_verified)
            } else {
                stringResource(R.string.models_screen_state_unchecked)
            }
        ModelFileState.INVALID -> stringResource(R.string.models_screen_state_invalid)
        ModelFileState.UNREADABLE -> stringResource(R.string.models_screen_state_unreadable)
    }

@Composable
private fun ownStateText(local: LocalModel): String = when (local.state) {
    ModelFileState.MISSING -> stringResource(R.string.models_screen_state_missing)
    ModelFileState.PARTIAL -> stringResource(
        R.string.models_screen_state_partial,
        downloadPercent(local.bytesOnDisk.toLong(), local.sizeBytes.toLong()),
    )
    ModelFileState.COMPLETE -> stringResource(R.string.models_screen_state_ready)
    ModelFileState.INVALID -> stringResource(R.string.models_screen_state_invalid)
    ModelFileState.UNREADABLE -> stringResource(R.string.models_screen_state_unreadable)
}

@Composable
private fun importPhaseText(phase: ImportPhase): String = when (phase) {
    ImportPhase.Copying -> stringResource(R.string.models_screen_phase_copying)
    ImportPhase.Verifying -> stringResource(R.string.models_screen_phase_verifying)
    ImportPhase.Replacing -> stringResource(R.string.models_screen_phase_replacing)
}

/** Message text and error flag for one import result. */
private fun importResultText(context: Context, result: ImportResult, fromReimport: Boolean): Pair<String, Boolean> =
    when (result) {
        is ImportResult.Imported -> {
            val base = context.getString(R.string.models_screen_imported, result.model.label)
            if (fromReimport && !result.originalDeleted) {
                "$base\n${context.getString(R.string.models_screen_old_file_kept)}" to false
            } else {
                base to false
            }
        }
        is ImportResult.AlreadyPresent -> context.getString(R.string.models_screen_already_present) to false
        is ImportResult.Mismatch -> context.getString(
            R.string.models_screen_mismatch,
            result.label,
            gb(result.actualSize),
            gb(result.expectedSize),
        ) to true
        is ImportResult.NoSpace -> noSpaceText(context, result.neededBytes, result.freeBytes) to true
        ImportResult.NotGguf -> context.getString(R.string.models_screen_not_gguf) to true
        ImportResult.Busy -> context.getString(R.string.models_screen_busy_download) to false
        ImportResult.Cancelled -> context.getString(R.string.models_screen_import_cancelled) to false
        is ImportResult.Failed -> (result.detail ?: context.getString(result.text)) to true
    }

private fun needsStoragePermission(context: Context): Boolean =
    Build.VERSION.SDK_INT <= LegacyStorageMaxSdk &&
        ContextCompat.checkSelfPermission(context, Manifest.permission.WRITE_EXTERNAL_STORAGE) !=
        PackageManager.PERMISSION_GRANTED

private fun needsNotificationPermission(context: Context): Boolean =
    Build.VERSION.SDK_INT >= NotificationPermissionMinSdk &&
        ContextCompat.checkSelfPermission(context, Manifest.permission.POST_NOTIFICATIONS) !=
        PackageManager.PERMISSION_GRANTED

/** Optional image-understanding file of a model: state, download and removal. */
@Composable
private fun VisionAddonRow(
    addon: VisionAddon,
    local: LocalModel?,
    current: ModelDownloadState,
    busy: Boolean,
    importing: Boolean,
    onDownload: () -> Unit,
    onPause: () -> Unit,
    onDelete: (LocalModel) -> Unit,
) {
    val file = addon.file
    val state = local?.state ?: ModelFileState.MISSING
    Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
        Text(stringResource(R.string.models_screen_vision_size, gb(file.sizeBytes.toLong())), style = MaterialTheme.typography.titleSmall)
        when {
            current is ModelDownloadState.Running && current.modelId == file.id -> {
                if (current.phase == DownloadPhase.Verifying) {
                    LinearProgressIndicator(Modifier.fillMaxWidth())
                    Text(stringResource(R.string.models_screen_phase_verifying), style = MaterialTheme.typography.bodySmall)
                } else {
                    LinearProgressIndicator(
                        progress = { downloadFraction(current.done, current.total) },
                        modifier = Modifier.fillMaxWidth(),
                    )
                    Text(
                        stringResource(R.string.models_screen_downloading, downloadPercent(current.done, current.total)),
                        style = MaterialTheme.typography.bodySmall,
                    )
                }
                OutlinedButton(onClick = onPause) { Text(stringResource(R.string.models_screen_pause)) }
            }
            current is ModelDownloadState.WaitingForNetwork && current.modelId == file.id -> {
                Text(stringResource(R.string.models_screen_waiting_wifi), style = MaterialTheme.typography.bodySmall)
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    Button(enabled = !importing, onClick = onDownload) { Text(stringResource(R.string.models_screen_resume)) }
                    OutlinedButton(onClick = onPause) { Text(stringResource(R.string.models_screen_pause)) }
                }
            }
            current is ModelDownloadState.Paused && current.modelId == file.id -> {
                Text(stringResource(R.string.models_screen_paused), style = MaterialTheme.typography.bodySmall)
                Button(enabled = !busy, onClick = onDownload) { Text(stringResource(R.string.models_screen_resume)) }
            }
            state == ModelFileState.COMPLETE -> {
                Text(
                    stringResource(R.string.models_screen_vision_ready),
                    style = MaterialTheme.typography.bodySmall,
                )
                if (local != null) {
                    OutlinedButton(enabled = !busy, onClick = { onDelete(local) }) { Text(stringResource(R.string.models_screen_delete)) }
                }
            }
            else -> {
                Text(
                    stringResource(R.string.models_screen_vision_not_loaded),
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    Button(enabled = !busy, onClick = onDownload) {
                        Text(if (state == ModelFileState.PARTIAL) stringResource(R.string.models_screen_resume) else stringResource(R.string.models_screen_download))
                    }
                    if (state != ModelFileState.MISSING && local != null) {
                        OutlinedButton(enabled = !busy, onClick = { onDelete(local) }) { Text(stringResource(R.string.models_screen_delete)) }
                    }
                }
            }
        }
    }
}

/** "Bildverständnis" of an imported model: any compatible mmproj file can be attached. */
@Composable
internal fun ProjectorBlock(
    model: LocalModel,
    manager: ModelManager,
    current: ModelDownloadState,
    busy: Boolean,
    requestDownload: (String) -> Unit,
) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    var rev by remember { mutableStateOf(0) }
    var working by remember { mutableStateOf(false) }
    var message by remember { mutableStateOf<String?>(null) }
    var waitingDefault by remember { mutableStateOf<VisionAddon?>(null) }
    val ready = model.state == ModelFileState.COMPLETE
    val info by produceState<ProjectorInfo?>(null, model.id, rev) {
        value = if (ready) readProjectorValue(null) { manager.projector(model.id) } else null
    }
    val suggestions by produceState<List<ProjectorInfo>>(emptyList(), model.id, rev) {
        value = if (ready) readProjectorValue(emptyList()) { manager.projectorSuggestions(model.id) } else emptyList()
    }
    val defaultAddon by produceState<VisionAddon?>(null, model.id, rev) {
        value = if (ready) readProjectorValue(null) { manager.defaultProjector(model.id) } else null
    }

    fun changeProjector(failureText: String, clearMessage: Boolean = true, change: suspend () -> Unit) {
        working = true
        if (clearMessage) message = null
        scope.launch {
            try {
                change()
            } catch (e: Exception) {
                message = e.message ?: failureText
            } finally {
                working = false
                rev++
            }
        }
    }

    // Changing the projector invalidates the native cache on the next
    // turn. It never writes the model selection, even after a slow import.
    fun attach(fileName: String) = changeProjector(context.getString(R.string.live_vision_attach_error)) {
        val result = manager.attachProjectorFile(model.id, fileName)
        message = projectorAttachmentMessage(context, result.info, result.message)
    }

    val picker = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocument()) { uri: Uri? ->
        if (uri == null) return@rememberLauncherForActivityResult
        changeProjector(context.getString(R.string.live_vision_import)) {
            val result = ModelImport(context.applicationContext, ModelStore(context.applicationContext))
                .attachProjector(model.id, uri) {}
            message = projectorAttachmentMessage(context, result.info, result.message)
        }
    }

    LaunchedEffect(current) {
        val wanted = waitingDefault ?: return@LaunchedEffect
        if (current !is ModelDownloadState.Finished || current.modelId != wanted.file.id) return@LaunchedEffect
        waitingDefault = null
        if (current.result is DownloadResult.Done) {
            attach(wanted.file.fileName)
        } else {
            message = context.getString(R.string.live_vision_default_error)
            rev++
        }
    }

    val modelActions = ProjectorActions(
        attach = ::attach,
        openPicker = { picker.launch(arrayOf("*/*")) },
        detach = {
            changeProjector(context.getString(R.string.live_vision_detach_error), clearMessage = false) {
                manager.detachProjectorOf(model.id)
                message = context.getString(R.string.live_vision_removed)
            }
        },
        download = { addon ->
            waitingDefault = addon
            requestDownload(addon.file.id)
        },
    )
    val runningDefault = (current as? ModelDownloadState.Running)
        ?.takeIf { it.modelId == waitingDefault?.file?.id }
    Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
        Text(stringResource(R.string.live_vision_title), style = MaterialTheme.typography.titleSmall)
        ProjectorStatus(info)
        ProjectorProgress(runningDefault)
        ProjectorOptions(
            state = ProjectorOptionState(
                info, suggestions.firstOrNull(), defaultAddon, ready, !working && !busy, waitingDefault != null,
            ),
            actions = modelActions,
        )
        message?.let { Text(it, style = MaterialTheme.typography.bodySmall) }
    }
}

private suspend fun <T> readProjectorValue(default: T, read: suspend () -> T): T =
    try {
        read()
    } catch (_: Exception) {
        default
    }

private fun projectorAttachmentMessage(context: Context, info: ProjectorInfo?, message: String?): String? =
    if (info == null) message else context.getString(R.string.live_vision_attached)

private data class ProjectorOptionState(
    val info: ProjectorInfo?,
    val suggestion: ProjectorInfo?,
    val defaultAddon: VisionAddon?,
    val ready: Boolean,
    val enabled: Boolean,
    val waitingDefault: Boolean,
)

private data class ProjectorActions(
    val attach: (String) -> Unit,
    val openPicker: () -> Unit,
    val detach: () -> Unit,
    val download: (VisionAddon) -> Unit,
)

@Composable
private fun ProjectorStatus(info: ProjectorInfo?) {
    val label = when {
        info == null -> stringResource(R.string.models_screen_projector_none)
        info.compatible ->
            stringResource(R.string.models_screen_projector_ready, info.fileName, gb(info.sizeBytes.toLong()))
        else -> stringResource(R.string.models_screen_projector_mismatch, info.fileName, info.detail)
    }
    val color = when {
        info == null -> MaterialTheme.colorScheme.onSurfaceVariant
        info.compatible -> Color.Unspecified
        else -> MaterialTheme.colorScheme.error
    }
    Text(label, style = MaterialTheme.typography.bodySmall, color = color)
}

@Composable
private fun ProjectorProgress(current: ModelDownloadState.Running?) {
    if (current == null) return
    if (current.phase == DownloadPhase.Verifying) {
        LinearProgressIndicator(Modifier.fillMaxWidth())
    } else {
        LinearProgressIndicator(progress = { downloadFraction(current.done, current.total) }, modifier = Modifier.fillMaxWidth())
    }
}

@Composable
private fun ProjectorOptions(state: ProjectorOptionState, actions: ProjectorActions) {
    val missingOrIncompatible = state.info?.compatible != true
    val suggestion = state.suggestion
    if (state.ready && missingOrIncompatible && suggestion != null) {
        Text(
            stringResource(R.string.models_screen_projector_found, suggestion.fileName),
            style = MaterialTheme.typography.bodySmall,
        )
        Button(enabled = state.enabled, onClick = { actions.attach(suggestion.fileName) }) {
            Text(stringResource(R.string.models_screen_projector_use))
        }
    }
    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        OutlinedButton(enabled = state.ready && state.enabled, onClick = actions.openPicker) {
            Text(stringResource(R.string.live_vision_choose))
        }
        if (state.info != null) {
            OutlinedButton(enabled = state.enabled, onClick = actions.detach) { Text(stringResource(R.string.models_screen_remove)) }
        }
    }
    val addon = state.defaultAddon
    if (addon != null && missingOrIncompatible) {
        OutlinedButton(
            enabled = state.enabled && !state.waitingDefault,
            onClick = { actions.download(addon) },
        ) { Text(stringResource(R.string.models_screen_projector_load_default, gb(addon.file.sizeBytes.toLong()))) }
        Text(
            stringResource(R.string.models_screen_projector_hint, addon.file.label),
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
}

@Composable
internal fun ModelsScreen(manager: ModelManager, onBack: () -> Unit) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val catalog = remember(manager) { manager.catalog() }
    val store = remember(context) { ModelStore(context.applicationContext) }
    val modelImport = remember(store) { ModelImport(context.applicationContext, store) }
    val totalRam = remember(context) {
        val info = ActivityManager.MemoryInfo()
        (context.getSystemService(Context.ACTIVITY_SERVICE) as? ActivityManager)?.getMemoryInfo(info)
        info.totalMem
    }
    val downloads by ModelDownloads.state.collectAsState()

    var ready by remember { mutableStateOf(false) }
    var locals by remember { mutableStateOf<List<LocalModel>>(emptyList()) }
    var visions by remember { mutableStateOf<List<LocalModel>>(emptyList()) }
    val addons = remember(manager) { manager.visionAddons() }
    var message by remember { mutableStateOf<String?>(null) }
    var messageIsError by remember { mutableStateOf(false) }
    var pendingDelete by remember { mutableStateOf<LocalModel?>(null) }
    var pendingDeleteVision by remember { mutableStateOf<LocalModel?>(null) }
    var importJob by remember { mutableStateOf<Job?>(null) }
    var importProgress by remember { mutableStateOf<ImportProgress?>(null) }
    var pendingStartId by remember { mutableStateOf<String?>(null) }
    var showDocumentsFallback by remember { mutableStateOf(false) }
    var expandedSha by remember { mutableStateOf<String?>(null) }
    var wifiOnly by remember { mutableStateOf(true) }
    var activeLocalId by remember { mutableStateOf<String?>(null) }

    fun show(text: String?, error: Boolean = false) {
        message = text
        messageIsError = error
    }

    suspend fun reload() {
        if (!ready) return
        try {
            locals = manager.local()
            visions = manager.localVision()
            activeLocalId = manager.activeLocal(context.filesDir.path)
        } catch (e: MobileException) {
            show(e.message ?: context.getString(R.string.models_screen_read_failed), error = true)
        }
    }

    // E5: on API 28/29 the storage permission is settled before the store picks a location.
    val storagePermission = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) {
        ready = true
    }
    LaunchedEffect(Unit) {
        if (needsStoragePermission(context)) {
            storagePermission.launch(Manifest.permission.WRITE_EXTERNAL_STORAGE)
        } else {
            ready = true
        }
    }

    fun useModel(modelId: String) {
        scope.launch {
            try {
                manager.useLocal(context.filesDir.path, modelId)
                activeLocalId = modelId
                show(context.getString(R.string.models_screen_now_active))
            } catch (e: MobileException) {
                show(e.message ?: context.getString(R.string.models_screen_select_failed), error = true)
            }
        }
    }

    fun startDownload(modelId: String) {
        when (ModelDownloads.start(context, modelId)) {
            StartResult.Started -> show(null)
            StartResult.AlreadyRunning -> show(context.getString(R.string.live_vision_running), error = true)
            StartResult.Refused -> show(context.getString(R.string.live_vision_refused), error = true)
            StartResult.UnknownModel -> show(context.getString(R.string.live_vision_unknown), error = true)
        }
    }

    // E6: the download starts after the notification prompt, whatever the answer.
    val notificationPermission = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) {
        val id = pendingStartId
        pendingStartId = null
        if (id != null) startDownload(id)
    }

    fun requestDownload(modelId: String) {
        if (needsNotificationPermission(context)) {
            pendingStartId = modelId
            notificationPermission.launch(Manifest.permission.POST_NOTIFICATIONS)
        } else {
            startDownload(modelId)
        }
    }

    fun runImport(block: suspend () -> Unit) {
        if (importJob != null) return
        show(null)
        importProgress = null
        importJob = scope.launch {
            try {
                block()
            } catch (_: CancellationException) {
                show(context.getString(R.string.models_screen_import_cancelled))
            } catch (e: MobileException) {
                show(e.message ?: context.getString(R.string.models_screen_import_failed), error = true)
            } finally {
                importJob = null
                importProgress = null
                scope.launch { reload() }
            }
        }
    }

    fun reimportFrom(treeUri: Uri) {
        runImport {
            val found = modelImport.findForeignModels(treeUri)
            if (found.isEmpty()) {
                show(context.getString(R.string.models_screen_folder_empty))
                showDocumentsFallback = true
                return@runImport
            }
            showDocumentsFallback = false
            val lines = mutableListOf<String>()
            var anyError = false
            for (foreign in found) {
                val (text, error) = importResultText(
                    context,
                    modelImport.reimport(foreign) { importProgress = it },
                    fromReimport = true,
                )
                lines += text
                anyError = anyError || error
            }
            show(lines.joinToString("\n"), anyError)
        }
    }

    val treeLauncher = rememberLauncherForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
        val uri = result.data?.data
        if (result.resultCode == Activity.RESULT_OK && uri != null && ready) reimportFrom(uri)
    }
    val fileLauncher = rememberLauncherForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
        val uri = result.data?.data
        if (result.resultCode == Activity.RESULT_OK && uri != null && ready) {
            runImport {
                val (text, error) = importResultText(
                    context,
                    modelImport.importDocument(uri) { importProgress = it },
                    fromReimport = false,
                )
                show(text, error)
            }
        }
    }

    LaunchedEffect(ready) {
        if (!ready) return@LaunchedEffect
        wifiOnly = store.wifiOnly()
        reload()
        try {
            modelImport.cleanStaging()
        } catch (e: CancellationException) {
            throw e
        } catch (_: Exception) {
            // leftovers are retried on the next visit
        }
    }

    LaunchedEffect(downloads, ready) {
        if (!ready) return@LaunchedEffect
        when (val state = downloads) {
            is ModelDownloadState.Finished -> {
                when (val result = state.result) {
                    is DownloadResult.Done -> show(
                        context.getString(
                            R.string.models_screen_downloaded,
                            result.model.label,
                            context.getString(R.string.models_screen_state_verified),
                        ),
                    )
                    is DownloadResult.NoSpace -> show(noSpaceText(context, result.neededBytes, result.freeBytes), error = true)
                    is DownloadResult.Failed -> show(result.message, error = true)
                    DownloadResult.Cancelled -> show(context.getString(R.string.models_screen_download_paused))
                    DownloadResult.WaitingForNetwork -> show(context.getString(R.string.models_screen_waiting_wifi))
                }
                reload()
            }
            is ModelDownloadState.Paused, is ModelDownloadState.WaitingForNetwork -> reload()
            else -> Unit
        }
    }

    pendingDelete?.let { target ->
        AlertDialog(
            onDismissRequest = { pendingDelete = null },
            title = { Text(stringResource(R.string.models_screen_delete_model_title)) },
            text = { Text(stringResource(R.string.models_screen_delete_model_text, target.label)) },
            confirmButton = {
                TextButton(onClick = {
                    pendingDelete = null
                    scope.launch {
                        try {
                            manager.delete(target.id)
                            show(null)
                        } catch (e: MobileException) {
                            show(e.message ?: context.getString(R.string.models_screen_delete_model_failed), error = true)
                        }
                        reload()
                    }
                }) { Text(stringResource(R.string.models_screen_delete)) }
            },
            dismissButton = { TextButton(onClick = { pendingDelete = null }) { Text(stringResource(R.string.models_screen_keep)) } },
        )
    }

    pendingDeleteVision?.let { target ->
        AlertDialog(
            onDismissRequest = { pendingDeleteVision = null },
            title = { Text(stringResource(R.string.models_screen_delete_vision_title)) },
            text = { Text(stringResource(R.string.models_screen_delete_vision_text, target.label)) },
            confirmButton = {
                TextButton(onClick = {
                    pendingDeleteVision = null
                    scope.launch {
                        try {
                            manager.delete(target.id)
                            show(null)
                        } catch (e: MobileException) {
                            show(e.message ?: context.getString(R.string.models_screen_delete_file_failed), error = true)
                        }
                        reload()
                    }
                }) { Text(stringResource(R.string.models_screen_delete)) }
            },
            dismissButton = { TextButton(onClick = { pendingDeleteVision = null }) { Text(stringResource(R.string.models_screen_keep)) } },
        )
    }

    val downloadRunning = downloads is ModelDownloadState.Running
    val downloadActive = downloadRunning || downloads is ModelDownloadState.WaitingForNetwork
    val importing = importJob != null
    val busy = downloadRunning || importing
    val ownModels = locals.filter { it.origin == ModelOrigin.IMPORTED }

    Column(Modifier.fillMaxSize()) {
        HarwHeader(title = stringResource(R.string.models_screen_title_models), onBack = onBack) {}
        if (!ready) return@Column
        LazyColumn(
            Modifier.fillMaxSize(),
            contentPadding = PaddingValues(16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            item {
                Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                        Text(stringResource(R.string.models_screen_wifi_only), style = MaterialTheme.typography.bodyLarge, modifier = Modifier.weight(1f))
                        Switch(
                            checked = wifiOnly,
                            enabled = !downloadActive,
                            onCheckedChange = {
                                wifiOnly = it
                                store.setWifiOnly(it)
                            },
                        )
                    }
                    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        OutlinedButton(enabled = !busy, onClick = { treeLauncher.launch(modelImport.reimportTreeIntent()) }) {
                            Text(stringResource(R.string.models_screen_reimport_models))
                        }
                        OutlinedButton(enabled = !busy, onClick = { fileLauncher.launch(modelImport.importFileIntent()) }) {
                            Text(stringResource(R.string.models_screen_import_gguf))
                        }
                    }
                    if (showDocumentsFallback) {
                        OutlinedButton(enabled = !busy, onClick = { treeLauncher.launch(modelImport.documentsTreeIntent()) }) {
                            Text(stringResource(R.string.models_screen_choose_documents))
                        }
                    }
                }
            }
            if (importing) {
                item {
                    Card(Modifier.fillMaxWidth()) {
                        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                            val progress = importProgress
                            Text(
                                progress?.let { importPhaseText(it.phase) }
                                    ?: stringResource(R.string.models_screen_phase_copying),
                                style = MaterialTheme.typography.bodyMedium,
                            )
                            if (progress != null && progress.phase == ImportPhase.Copying && progress.total > 0L) {
                                LinearProgressIndicator(
                                    progress = { downloadFraction(progress.done, progress.total) },
                                    modifier = Modifier.fillMaxWidth(),
                                )
                            } else {
                                LinearProgressIndicator(Modifier.fillMaxWidth())
                            }
                            OutlinedButton(onClick = { importJob?.cancel() }) { Text(stringResource(R.string.common_cancel)) }
                        }
                    }
                }
            }
            message?.let { text ->
                item { StatusMessage(text, error = messageIsError) }
            }
            items(catalog, key = { it.id }) { model ->
                val local = locals.firstOrNull { it.id == model.id }
                val state = local?.state ?: ModelFileState.MISSING
                val current = downloads
                Card(Modifier.fillMaxWidth()) {
                    Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                            Text(model.label, style = MaterialTheme.typography.titleMedium, modifier = Modifier.weight(1f))
                            if (model.recommended) {
                                Surface(shape = MaterialTheme.shapes.small, color = MaterialTheme.colorScheme.primaryContainer) {
                                    Text(
                                        stringResource(R.string.models_screen_recommended),
                                        Modifier.padding(horizontal = 8.dp, vertical = 2.dp),
                                        style = MaterialTheme.typography.labelSmall,
                                        color = MaterialTheme.colorScheme.onPrimaryContainer,
                                    )
                                }
                            }
                        }
                        Text(gb(model.sizeBytes.toLong()), style = MaterialTheme.typography.bodyMedium)
                        if (model.note.isNotEmpty()) {
                            Text(
                                model.note,
                                style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        }
                        Text(stateText(model, local), style = MaterialTheme.typography.bodyMedium)
                        if (state == ModelFileState.COMPLETE) {
                            Text(
                                if (activeLocalId == model.id) {
                                    stringResource(R.string.models_screen_in_use)
                                } else {
                                    stringResource(R.string.models_screen_use_hint)
                                },
                                style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        }
                        Text(
                            stringResource(R.string.models_screen_ram, gb(model.minRamBytes.toLong()), gb(totalRam)),
                            style = MaterialTheme.typography.bodySmall,
                            color = if (totalRam in 1 until model.minRamBytes.toLong()) {
                                MaterialTheme.colorScheme.error
                            } else {
                                MaterialTheme.colorScheme.onSurfaceVariant
                            },
                        )
                        addons.firstOrNull { model.id in it.modelIds }?.let { addon ->
                            VisionAddonRow(
                                addon = addon,
                                local = visions.firstOrNull { it.id == addon.file.id },
                                current = current,
                                busy = busy,
                                importing = importing,
                                onDownload = { requestDownload(addon.file.id) },
                                onPause = { ModelDownloads.pause(context) },
                                onDelete = { pendingDeleteVision = it },
                            )
                        }
                        when {
                            current is ModelDownloadState.Running && current.modelId == model.id -> {
                                if (current.phase == DownloadPhase.Verifying) {
                                    LinearProgressIndicator(Modifier.fillMaxWidth())
                                    Text(stringResource(R.string.models_screen_phase_verifying), style = MaterialTheme.typography.bodySmall)
                                } else {
                                    LinearProgressIndicator(
                                        progress = { downloadFraction(current.done, current.total) },
                                        modifier = Modifier.fillMaxWidth(),
                                    )
                                    Text(
                                        stringResource(R.string.models_screen_downloading, downloadPercent(current.done, current.total)),
                                        style = MaterialTheme.typography.bodySmall,
                                    )
                                }
                                OutlinedButton(onClick = { ModelDownloads.pause(context) }) { Text(stringResource(R.string.models_screen_pause)) }
                            }
                            current is ModelDownloadState.WaitingForNetwork && current.modelId == model.id -> {
                                Text(stringResource(R.string.models_screen_waiting_wifi), style = MaterialTheme.typography.bodySmall)
                                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                                    Button(enabled = !importing, onClick = { requestDownload(model.id) }) { Text(stringResource(R.string.models_screen_resume)) }
                                    OutlinedButton(onClick = { ModelDownloads.pause(context) }) { Text(stringResource(R.string.models_screen_pause)) }
                                }
                            }
                            current is ModelDownloadState.Paused && current.modelId == model.id -> {
                                Text(stringResource(R.string.models_screen_paused), style = MaterialTheme.typography.bodySmall)
                                Button(enabled = !busy, onClick = { requestDownload(model.id) }) { Text(stringResource(R.string.models_screen_resume)) }
                            }
                            else -> Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                                if (state == ModelFileState.UNREADABLE) {
                                    Button(enabled = !busy, onClick = { treeLauncher.launch(modelImport.reimportTreeIntent()) }) {
                                        Text(stringResource(R.string.models_screen_reimport))
                                    }
                                } else if (state != ModelFileState.COMPLETE) {
                                    Button(enabled = !busy, onClick = { requestDownload(model.id) }) {
                                        Text(if (state == ModelFileState.PARTIAL) stringResource(R.string.models_screen_resume) else stringResource(R.string.models_screen_download))
                                    }
                                } else if (activeLocalId != model.id) {
                                    Button(enabled = !busy, onClick = { useModel(model.id) }) { Text(stringResource(R.string.models_screen_use)) }
                                }
                                if (state != ModelFileState.MISSING && local != null) {
                                    OutlinedButton(enabled = !busy, onClick = { pendingDelete = local }) { Text(stringResource(R.string.models_screen_delete)) }
                                }
                            }
                        }
                    }
                }
            }
            items(ownModels, key = { "own:" + it.id }) { local ->
                Card(Modifier.fillMaxWidth()) {
                    Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                        Text(local.label, style = MaterialTheme.typography.titleMedium)
                        Text(gb(local.sizeBytes.toLong()), style = MaterialTheme.typography.bodyMedium)
                        Text(stringResource(R.string.models_screen_own_model), style = MaterialTheme.typography.bodyMedium)
                        Text(ownStateText(local), style = MaterialTheme.typography.bodyMedium)
                        local.sha256?.let { sha ->
                            val expanded = expandedSha == local.id
                            Text(
                                "SHA-256 " + if (expanded) sha else sha.take(ShaPreviewChars) + "…",
                                style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                                modifier = Modifier.clickable { expandedSha = if (expanded) null else local.id },
                            )
                        }
                        ProjectorBlock(
                            model = local,
                            manager = manager,
                            current = downloads,
                            busy = busy,
                            requestDownload = { requestDownload(it) },
                        )
                        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                            if (local.state == ModelFileState.COMPLETE) {
                                if (activeLocalId == local.id) {
                                    Text(stringResource(R.string.models_screen_in_use), style = MaterialTheme.typography.bodySmall)
                                } else {
                                    Button(enabled = !busy, onClick = { useModel(local.id) }) { Text(stringResource(R.string.models_screen_use)) }
                                }
                            }
                            OutlinedButton(enabled = !busy, onClick = { pendingDelete = local }) { Text(stringResource(R.string.models_screen_delete)) }
                        }
                    }
                }
            }
        }
    }
}
