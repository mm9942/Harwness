package dev.harw.mobile

import android.content.Context
import android.content.res.Resources
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.Rect
import android.net.Uri
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.PickVisualMediaRequest
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.Image
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Checkbox
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.RadioButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.DialogProperties
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import java.io.ByteArrayOutputStream
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.ApiImageEditAsset
import uniffi.harw_mobile_ffi.ApiImageEditChoice
import uniffi.harw_mobile_ffi.ApiImageEditDraft
import uniffi.harw_mobile_ffi.MobileException
import uniffi.harw_mobile_ffi.ProviderStore

private const val MaxOriginalBytes = 20 * 1024 * 1024
private const val MaxSourcePngBytes = 2 * 1024 * 1024
private const val MaxResultPngBytes = 6 * 1024 * 1024
private const val MaxInstructionBytes = 4 * 1024
private const val ResultEdge = 1024

private class EditPreview(
    val draft: ApiImageEditDraft,
    val bitmap: Bitmap,
    val instruction: String,
    val route: ApiImageEditChoice,
)

private class EditResult(val asset: ApiImageEditAsset, val bitmap: Bitmap, val route: ApiImageEditChoice)
private enum class EditPhase { Ready, Preparing, Sending, Saving }

/** One fresh picker result or one explicitly selected, scope-pinned Library row.
 * Does not read chat media, persist a URI grant, or send to a chat. */
@Composable
internal fun ApiImageEditDialog(
    isCurrentChat: () -> Boolean,
    onClose: () -> Unit,
    library: LibraryApiImageEdit? = null,
    dialogProperties: DialogProperties = DialogProperties(),
) {
    val context = LocalContext.current.applicationContext
    // The application context lacks the in-app language; read text from the activity resources.
    val resources = LocalContext.current.resources
    val scope = rememberCoroutineScope()
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val isCurrent by rememberUpdatedState(isCurrentChat)
    var store by remember { mutableStateOf<ProviderStore?>(null) }
    var choices by remember { mutableStateOf<List<ApiImageEditChoice>?>(null) }
    var choice by remember { mutableStateOf<ApiImageEditChoice?>(null) }
    var source by remember { mutableStateOf<Uri?>(null) }
    var instruction by remember { mutableStateOf("") }
    var preview by remember { mutableStateOf<EditPreview?>(null) }
    var result by remember { mutableStateOf<EditResult?>(null) }
    var syncApproved by remember { mutableStateOf(false) }
    var attempted by remember { mutableStateOf(false) }
    var phase by remember { mutableStateOf(EditPhase.Ready) }
    var notice by remember { mutableStateOf<String?>(null) }
    var saved by remember { mutableStateOf(false) }
    var librarySaveStarted by remember { mutableStateOf(false) }
    var confirmLibrarySave by remember { mutableStateOf(false) }
    var work by remember { mutableStateOf<Job?>(null) }
    val idle = phase == EditPhase.Ready
    val destination = library?.destination

    // Neither a PIN-vault editor nor a Cloud Library editor may continue via a background UI.
    // Cancel at the lifecycle event, not just after Compose disposes the protected route.
    if (library != null) DisposableEffect(lifecycle, library) {
        val observer = LifecycleEventObserver { _, _ ->
            if (lifecycle.currentState != Lifecycle.State.RESUMED) work?.cancel()
        }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            work?.cancel()
        }
    }

    val handle = preview?.draft
    DisposableEffect(handle) {
        onDispose { handle?.destroy() }
    }
    val displayedResult = result
    DisposableEffect(displayedResult) {
        onDispose {
            displayedResult?.asset?.png?.fill(0)
        }
    }
    val openedStore = store
    DisposableEffect(openedStore) { onDispose { openedStore?.destroy() } }
    LaunchedEffect(context) {
        var unownedStore: ProviderStore? = null
        try {
            val verified = withContext(Dispatchers.IO) {
                val opened = ProviderStore(context.filesDir.path, AndroidPlatformKeystore(context))
                unownedStore = opened
                opened.apiImageEditChoices()
            }
            if (!isCurrent()) return@LaunchedEffect
            store = unownedStore
            unownedStore = null
            choices = verified
        } catch (error: CancellationException) {
            throw error
        } catch (_: Exception) {
            choices = emptyList()
            notice = resources.getString(R.string.vision_dialog_edit_routes_failed)
        } finally {
            unownedStore?.destroy()
        }
    }

    val picker = if (library == null) rememberLauncherForActivityResult(ActivityResultContracts.PickVisualMedia()) { uri ->
        if (uri != null && uri.scheme == "content" && phase == EditPhase.Ready &&
            !attempted && preview == null && isCurrent()
        ) {
            source = uri
            notice = null
        }
    } else null
    val export = if (library == null) rememberLauncherForActivityResult(ActivityResultContracts.CreateDocument("image/png")) { uri ->
        val availablePng = result?.asset?.png
        if (uri != null && availablePng != null && phase == EditPhase.Ready && isCurrent()) {
            // Keep the writer's copy independent from the preview lifecycle.
            val png = availablePng.copyOf()
            phase = EditPhase.Saving
            notice = null
            saved = false
            work = scope.launch {
                try {
                    withContext(Dispatchers.IO) {
                        checkNotNull(context.contentResolver.openOutputStream(uri, "wt")).use { it.write(png) }
                    }
                    saved = true
                } catch (error: CancellationException) {
                    throw error
                } catch (_: Exception) {
                    notice = resources.getString(R.string.vision_dialog_edit_export_failed)
                } finally {
                    png.fill(0)
                    phase = EditPhase.Ready
                }
            }
        }
    } else null

    fun close() {
        if (phase == EditPhase.Saving) return
        work?.cancel()
        onClose()
    }

    fun review() {
        val selected = choice ?: return
        val reviewedStore = store ?: return
        val chosenUri = source
        if (chosenUri == null && library == null) return
        if (phase != EditPhase.Ready || attempted || instruction.isBlank() || !isCurrent()) return
        val approvedInstruction = instruction
        phase = EditPhase.Preparing
        notice = null
        syncApproved = false
        work = scope.launch {
            var unowned: ApiImageEditDraft? = null
            var unownedBitmap: Bitmap? = null
            var originalJpeg: ByteArray? = null
            try {
                library?.readExactJpeg?.invoke { originalJpeg = it }
                if (!isCurrent()) return@launch
                val jpeg = originalJpeg
                val ready = withContext(Dispatchers.IO) {
                    val input = if (library != null) jpeg?.let(::librarySourcePng)
                        else chosenUri?.let { prepareSelectedPng(context, it) }
                    if (input == null) return@withContext null
                    val draft = try {
                        reviewedStore.prepareApiImageEdit(selected, input, approvedInstruction)
                    } finally {
                        input.fill(0)
                    }
                    unowned = draft
                    val previewBytes = draft.previewPng()
                    val bitmap = try {
                        BitmapFactory.decodeByteArray(previewBytes, 0, previewBytes.size)
                    } finally {
                        previewBytes.fill(0)
                    } ?: return@withContext null
                    unownedBitmap = bitmap
                    EditPreview(draft, bitmap, draft.instruction(), selected)
                }
                if (!isCurrent()) return@launch
                if (ready == null) {
                    notice = resources.getString(R.string.vision_dialog_edit_prepare_png_failed)
                } else {
                    preview = ready
                    unowned = null
                    unownedBitmap = null
                }
            } catch (error: CancellationException) {
                throw error
            } catch (error: Exception) {
                notice = editFailure(resources, error, resources.getString(R.string.vision_dialog_edit_preview_failed))
            } finally {
                unowned?.destroy()
                unownedBitmap?.recycle()
                originalJpeg?.fill(0)
                phase = EditPhase.Ready
            }
        }
    }

    fun send() {
        val approved = preview ?: return
        val reviewedStore = store ?: return
        if (phase != EditPhase.Ready || !syncApproved || attempted || !isCurrent()) return
        phase = EditPhase.Sending
        attempted = true
        notice = null
        work = scope.launch {
            var unownedAsset: ApiImageEditAsset? = null
            var unownedDecoded: EditResult? = null
            try {
                // Recheck source membership at the last in-app boundary before sending the immutable preview.
                library?.requireExactOrigin?.invoke()
                currentCoroutineContext().ensureActive()
                if (!isCurrent()) return@launch
                val asset = reviewedStore.confirmApiImageEdit(approved.draft, explicitlySynchronous = true)
                unownedAsset = asset
                val decoded = withContext(Dispatchers.IO) {
                    decodeEditedAsset(asset, approved.route).also { unownedDecoded = it }
                }
                if (isCurrent()) {
                    result = decoded
                    if (decoded == null) notice = resources.getString(R.string.vision_dialog_edit_result_unshowable)
                    else {
                        unownedAsset = null
                        unownedDecoded = null
                    }
                }
            } catch (error: CancellationException) {
                throw error
            } catch (error: Exception) {
                notice = editFailure(
                    resources, error, resources.getString(R.string.vision_dialog_edit_incomplete),
                )
            } finally {
                unownedDecoded?.bitmap?.recycle()
                unownedAsset?.png?.fill(0)
                preview = null
                phase = EditPhase.Ready
            }
        }
    }

    fun saveToLibrary() {
        val destination = library ?: return
        val edited = result ?: return
        if (!confirmLibrarySave || librarySaveStarted || phase != EditPhase.Ready || !isCurrent()) return
        confirmLibrarySave = false
        librarySaveStarted = true
        phase = EditPhase.Saving
        notice = null
        work = scope.launch {
            var jpeg: ByteArray? = null
            try {
                destination.requireExactOrigin()
                val encoded = withContext(Dispatchers.IO) {
                    encodeLibraryEditJpeg(edited.bitmap).also { jpeg = it }
                } ?: error("Result did not fit")
                currentCoroutineContext().ensureActive()
                if (!isCurrent()) return@launch
                destination.saveExactDerivative(edited.asset.contentDigest, encoded)
                if (isCurrent()) saved = true
            } catch (error: CancellationException) {
                throw error
            } catch (_: MobileException.Ambiguous) {
                notice = resources.getString(R.string.vision_dialog_edit_save_state_unclear)
            } catch (error: PrivateLibraryException) {
                notice = when (error.issue) {
                    PrivateLibraryIssue.Interrupted -> resources.getString(R.string.vision_dialog_edit_save_private_unclear)
                    PrivateLibraryIssue.Full -> resources.getString(R.string.vision_dialog_edit_save_private_full)
                    else -> resources.getString(R.string.vision_dialog_edit_save_private_failed)
                }
            } catch (_: Exception) {
                notice = resources.getString(R.string.vision_dialog_edit_save_failed)
            } finally {
                jpeg?.fill(0)
                phase = EditPhase.Ready
            }
        }
    }

    AlertDialog(
        onDismissRequest = ::close,
        properties = dialogProperties,
        title = { Text(stringResource(R.string.vision_dialog_edit_title)) },
        text = {
            Column(
                Modifier.heightIn(max = 520.dp).verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                val edited = result
                val review = preview
                when {
                    edited != null -> {
                        Text(stringResource(R.string.vision_dialog_edit_result), style = MaterialTheme.typography.titleSmall)
                        EditBitmap(edited.bitmap, stringResource(R.string.vision_dialog_edit_result))
                        Text(stringResource(R.string.vision_dialog_edit_result_info))
                        Text(
                            stringResource(
                                R.string.vision_dialog_edit_result_source,
                                edited.route.routeId, edited.route.modelId, edited.asset.contentDigest.take(16),
                            ),
                            style = MaterialTheme.typography.bodySmall,
                        )
                        Text(stringResource(R.string.vision_dialog_edit_result_unsaved))
                        if (library == null) {
                            TextButton(enabled = idle, onClick = {
                                try {
                                    export?.launch(resources.getString(R.string.vision_dialog_edit_export_filename))
                                } catch (_: Exception) {
                                    notice = resources.getString(R.string.vision_dialog_edit_export_no_location)
                                }
                            }) { Text(stringResource(R.string.vision_dialog_edit_export_png)) }
                            if (saved) Text(stringResource(R.string.vision_dialog_edit_png_saved))
                        } else {
                            TextButton(enabled = idle && !librarySaveStarted && isCurrent(), onClick = {
                                confirmLibrarySave = true
                            }) {
                                Text(stringResource(if (destination == LibraryImageEditDestination.PrivateDevice)
                                    R.string.vision_dialog_edit_save_new_private
                                else R.string.vision_dialog_edit_save_new_cloud))
                            }
                            if (saved) Text(stringResource(if (destination == LibraryImageEditDestination.PrivateDevice)
                                R.string.vision_dialog_edit_saved_private
                            else R.string.vision_dialog_edit_saved_cloud))
                        }
                    }
                    review != null -> {
                        Text(stringResource(R.string.vision_dialog_edit_review_heading), style = MaterialTheme.typography.titleSmall)
                        EditBitmap(review.bitmap, stringResource(R.string.vision_dialog_edit_review_preview_description))
                        Text(stringResource(R.string.vision_dialog_edit_review_instruction, review.instruction))
                        Text(stringResource(R.string.vision_dialog_edit_review_provider, review.route.routeId, review.route.modelId))
                        Text(review.route.endpoint, style = MaterialTheme.typography.bodySmall)
                        Text(when (destination) {
                            null -> stringResource(R.string.vision_dialog_edit_review_scope_device)
                            LibraryImageEditDestination.PrivateDevice -> stringResource(R.string.vision_dialog_edit_review_scope_private)
                            is LibraryImageEditDestination.Cloud -> stringResource(R.string.vision_dialog_edit_review_scope_cloud)
                        })
                        Text(stringResource(R.string.vision_dialog_edit_review_cost))
                        Row(verticalAlignment = Alignment.CenterVertically) {
                            Checkbox(checked = syncApproved, enabled = idle && !attempted,
                                onCheckedChange = { syncApproved = it })
                            Text(stringResource(R.string.vision_dialog_edit_review_confirm_sync))
                        }
                    }
                    attempted -> Text(stringResource(R.string.vision_dialog_edit_no_retry))
                    choices == null -> Text(stringResource(R.string.vision_dialog_edit_routes_checking))
                    choices.isNullOrEmpty() -> Text(stringResource(R.string.vision_dialog_edit_no_provider))
                    else -> {
                        Text(when (destination) {
                            null -> stringResource(R.string.vision_dialog_edit_intro_device)
                            LibraryImageEditDestination.PrivateDevice ->
                                stringResource(R.string.vision_dialog_edit_intro_private, library?.label.orEmpty())
                            is LibraryImageEditDestination.Cloud ->
                                stringResource(R.string.vision_dialog_edit_intro_cloud, library?.label.orEmpty())
                        })
                        Column(Modifier.selectableGroup()) {
                            choices.orEmpty().forEach { option ->
                                Row(
                                    Modifier.fillMaxWidth().selectable(
                                        selected = choice == option,
                                        onClick = { choice = option; notice = null },
                                        enabled = idle,
                                        role = Role.RadioButton,
                                    ),
                                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                                    verticalAlignment = Alignment.CenterVertically,
                                ) {
                                    RadioButton(selected = choice == option, onClick = null, enabled = idle)
                                    Column {
                                        Text("${option.routeId} · ${option.modelId}")
                                        Text(option.endpoint, style = MaterialTheme.typography.bodySmall)
                                    }
                                }
                            }
                        }
                        if (library == null) TextButton(enabled = idle, onClick = {
                            try {
                                picker?.launch(PickVisualMediaRequest(ActivityResultContracts.PickVisualMedia.ImageOnly))
                            } catch (_: Exception) {
                                notice = resources.getString(R.string.vision_dialog_edit_picker_failed)
                            }
                        }) { Text(stringResource(if (source == null) R.string.vision_dialog_edit_pick_photo
                            else R.string.vision_dialog_edit_pick_other_photo)) }
                        if (source != null) Text(stringResource(R.string.vision_dialog_edit_photo_selected))
                        OutlinedTextField(
                            value = instruction,
                            onValueChange = {
                                if (it.length <= MaxInstructionBytes && it.toByteArray().size <= MaxInstructionBytes) {
                                    instruction = it
                                    notice = null
                                }
                            },
                            enabled = idle,
                            maxLines = 5,
                            label = { Text(stringResource(R.string.vision_dialog_edit_instruction_label)) },
                            modifier = Modifier.fillMaxWidth(),
                        )
                    }
                }
                if (!idle || choices == null) LinearProgressIndicator(Modifier.fillMaxWidth())
                when (phase) {
                    EditPhase.Preparing -> Text(stringResource(R.string.vision_dialog_edit_preparing))
                    EditPhase.Sending -> Text(stringResource(R.string.vision_dialog_edit_sending))
                    EditPhase.Saving -> Text(when (destination) {
                        null -> stringResource(R.string.vision_dialog_edit_saving_png)
                        LibraryImageEditDestination.PrivateDevice -> stringResource(R.string.vision_dialog_edit_saving_private)
                        is LibraryImageEditDestination.Cloud -> stringResource(R.string.vision_dialog_edit_saving_cloud)
                    })
                    EditPhase.Ready -> Unit
                }
                notice?.let { Text(it, color = MaterialTheme.colorScheme.error) }
            }
        },
        confirmButton = {
            when {
                phase == EditPhase.Sending -> TextButton(onClick = ::close) { Text(stringResource(R.string.overview_stop)) }
                preview != null && !attempted -> TextButton(
                    enabled = idle && syncApproved,
                    onClick = ::send,
                ) { Text(stringResource(R.string.vision_dialog_edit_send_once)) }
                !attempted && !choices.isNullOrEmpty() -> TextButton(
                    enabled = idle && (source != null || library != null) && choice != null && instruction.isNotBlank(),
                    onClick = ::review,
                ) { Text(stringResource(R.string.vision_dialog_edit_check_preview)) }
            }
        },
        dismissButton = {
            if (preview != null && idle && !attempted) {
                TextButton(onClick = {
                    preview = null
                    syncApproved = false
                }) { Text(stringResource(R.string.vision_dialog_edit_back_to_selection)) }
            } else {
                TextButton(onClick = ::close, enabled = phase != EditPhase.Saving) { Text(stringResource(R.string.review_close)) }
            }
        },
    )
    if (confirmLibrarySave && destination != null) AlertDialog(
        onDismissRequest = { confirmLibrarySave = false },
        properties = dialogProperties,
        title = { Text(when (destination) {
            LibraryImageEditDestination.PrivateDevice -> stringResource(R.string.vision_dialog_edit_confirm_title_private)
            is LibraryImageEditDestination.Cloud -> stringResource(R.string.vision_dialog_edit_confirm_title_cloud, destination.gateway)
        }) },
        text = { Text(when (destination) {
            LibraryImageEditDestination.PrivateDevice ->
                stringResource(R.string.vision_dialog_edit_confirm_body_private)
            is LibraryImageEditDestination.Cloud ->
                stringResource(R.string.vision_dialog_edit_confirm_body_cloud)
        }) },
        confirmButton = {
            TextButton(enabled = idle && isCurrent(), onClick = ::saveToLibrary) {
                Text(stringResource(if (destination == LibraryImageEditDestination.PrivateDevice)
                    R.string.vision_dialog_edit_confirm_save_private
                else R.string.vision_dialog_edit_confirm_send_cloud))
            }
        },
        dismissButton = { TextButton(onClick = { confirmLibrarySave = false }) { Text(stringResource(R.string.cloud_files_cancel)) } },
    )
}

@Composable
private fun EditBitmap(bitmap: Bitmap, description: String) {
    val image = remember(bitmap) { bitmap.asImageBitmap() }
    Image(image, description, Modifier.fillMaxWidth().heightIn(max = 220.dp), contentScale = ContentScale.Fit)
}

private fun editFailure(resources: Resources, error: Exception, fallback: String): String = when (error) {
    is MobileException.Session -> error.detail
    is MobileException.Busy -> resources.getString(R.string.vision_dialog_edit_source_busy)
    is PrivateLibraryException -> when (error.issue) {
        PrivateLibraryIssue.Locked -> resources.getString(R.string.vision_dialog_edit_private_locked)
        PrivateLibraryIssue.Changed, PrivateLibraryIssue.Interrupted ->
            resources.getString(R.string.vision_dialog_edit_private_changed)
        else -> fallback
    }
    is MobileException.Disconnected -> resources.getString(R.string.vision_dialog_edit_interrupted)
    else -> fallback
}

private fun decodeEditedAsset(asset: ApiImageEditAsset, route: ApiImageEditChoice): EditResult? {
    if (asset.mime != "image/png" || asset.width != ResultEdge.toUInt() || asset.height != ResultEdge.toUInt() ||
        asset.png.isEmpty() || asset.png.size > MaxResultPngBytes
    ) return null
    val bitmap = BitmapFactory.decodeByteArray(asset.png, 0, asset.png.size) ?: return null
    if (bitmap.width != ResultEdge || bitmap.height != ResultEdge) {
        bitmap.recycle()
        return null
    }
    return EditResult(asset, bitmap, route)
}

/** Same Android picker permission as prompt attachments, but preserves PNG transparency and
 * physically bounds provider reads even for open document providers with unknown length. */
private fun prepareSelectedPng(context: Context, uri: Uri): ByteArray? {
    if (uri.scheme != "content") return null
    val original = context.contentResolver.openInputStream(uri)?.use { stream ->
        val out = ByteArrayOutputStream()
        val buffer = ByteArray(16 * 1024)
        while (true) {
            val count = stream.read(buffer)
            if (count < 0) break
            if (count == 0 || count > MaxOriginalBytes - out.size()) return null
            out.write(buffer, 0, count)
        }
        out.toByteArray()
    } ?: return null
    return try { boundedImagePng(original) } finally { original.fill(0) }
}

private fun librarySourcePng(jpeg: ByteArray): ByteArray? =
    jpeg.takeIf { it.size in 4..MaxLibraryJpegBytes }?.let(::boundedImagePng)

private fun boundedImagePng(original: ByteArray): ByteArray? {
    val decoded = run {
        val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
        BitmapFactory.decodeByteArray(original, 0, original.size, bounds)
        if (bounds.outWidth !in 1..16_384 || bounds.outHeight !in 1..16_384 ||
            bounds.outWidth.toLong() * bounds.outHeight > 80_000_000L ||
            bounds.outMimeType !in setOf("image/jpeg", "image/png")
        ) return null
        var sample = 1
        while (maxOf(bounds.outWidth, bounds.outHeight) / sample > 1536) sample *= 2
        val options = BitmapFactory.Options().apply {
            inSampleSize = sample
            inPreferredConfig = Bitmap.Config.ARGB_8888
        }
        BitmapFactory.decodeByteArray(original, 0, original.size, options)
    } ?: return null
    try {
        val longest = maxOf(decoded.width, decoded.height)
        for (edge in intArrayOf(1280, 1024, 896, 768, 640, 512)) {
            val scaled = if (longest <= edge) decoded else Bitmap.createScaledBitmap(
                decoded,
                (decoded.width.toLong() * edge / longest).toInt().coerceAtLeast(1),
                (decoded.height.toLong() * edge / longest).toInt().coerceAtLeast(1),
                true,
            )
            try {
                val out = EditEncodingBuffer()
                try {
                    if (scaled.compress(Bitmap.CompressFormat.PNG, 100, out) && out.size() in 1..MaxSourcePngBytes) {
                        return out.toByteArray()
                    }
                } finally { out.wipe() }
            } finally {
                if (scaled !== decoded) scaled.recycle()
            }
        }
        return null
    } finally {
        decoded.recycle()
    }
}

private const val MaxLibraryJpegBytes = 180_000

private class EditEncodingBuffer : ByteArrayOutputStream() {
    fun wipe() { buf.fill(0); reset() }
}

private fun encodeLibraryEditJpeg(source: Bitmap): ByteArray? {
    // The native output and the preview are both checked as exact 1024-square PNGs.
    // Keep quality when possible, but high-entropy output must not inflate the Library limit.
    val paint = Paint(Paint.FILTER_BITMAP_FLAG)
    for (edge in intArrayOf(ResultEdge, 768, 512)) {
        val pixels = Bitmap.createBitmap(edge, edge, Bitmap.Config.ARGB_8888)
        try {
            Canvas(pixels).apply {
                drawColor(Color.WHITE)
                drawBitmap(source, null, Rect(0, 0, edge, edge), paint)
            }
            for (quality in intArrayOf(88, 76, 64, 52)) {
                val out = EditEncodingBuffer()
                try {
                    if (pixels.compress(Bitmap.CompressFormat.JPEG, quality, out) &&
                        out.size() in 4..MaxLibraryJpegBytes) return out.toByteArray()
                } finally { out.wipe() }
            }
        } finally { pixels.recycle() }
    }
    return null
}
