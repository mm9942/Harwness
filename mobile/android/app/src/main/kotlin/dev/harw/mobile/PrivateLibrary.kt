package dev.harw.mobile

import android.app.Activity
import android.content.Context
import android.content.ContextWrapper
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.ImageDecoder
import android.net.Uri
import android.util.Base64
import android.view.WindowManager
import androidx.compose.foundation.Image
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.Checkbox
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.runtime.saveable.LocalSaveableStateRegistry
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.SecureFlagPolicy
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import java.io.ByteArrayOutputStream
import java.nio.ByteBuffer
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.MobilePersonalUiaFile

/** An opaque authorisation epoch, never constructed from a path, Intent, or saved UI state. */
internal class PrivateLibraryLease

internal class PrivateLibraryId private constructor(private val opaque: String) {
    override fun equals(other: Any?): Boolean = other is PrivateLibraryId && opaque == other.opaque
    override fun hashCode(): Int = opaque.hashCode()
    internal fun nativeValue(): String = opaque
    companion object {
        internal fun fromNative(value: String): PrivateLibraryId? = value.takeIf {
            it.length == 32 && it.any { ch -> ch != '0' } && it.all { ch -> ch in '0'..'9' || ch in 'a'..'f' }
        }?.let(::PrivateLibraryId)
    }
}

internal sealed interface PrivateLibraryDescription {
    data object Missing : PrivateLibraryDescription
    class Ready(val text: String) : PrivateLibraryDescription
}

internal class PrivateLibraryEntry(
    val id: PrivateLibraryId,
    val name: String,
    val description: PrivateLibraryDescription,
)

internal class PrivateLibrarySnapshot(val revision: ULong, val entries: List<PrivateLibraryEntry>)

internal enum class PrivateLibraryIssue {
    Locked, Changed, Full, InvalidPhoto, Interrupted, Unavailable, LocalModelUnavailable, CaptionIncomplete,
    DescriptionMissing, AssistantDraftUnavailable,
}

internal class PrivateLibraryCaptionChoice(
    val modelId: String,
    val loadedRevision: ULong,
)
internal class PrivateLibraryException(val issue: PrivateLibraryIssue) : Exception()

/** Private RAM only; no ordinary session, raw media, locator URL, or send capability. */
internal class PrivateLibraryAssistantCaption(
    val lease: PrivateLibraryLease,
    val vault: VaultPinScope,
    val text: String,
)

internal fun interface PrivateLibraryCaptionReceiver {
    fun stage(caption: PrivateLibraryAssistantCaption): Boolean
}

/** A scoped RAM-only task input, not a grant to read or export raw media. */
internal class PrivateLibraryAssistantImage(
    val lease: PrivateLibraryLease,
    val vault: VaultPinScope,
    val catalogueRevision: ULong,
    val id: PrivateLibraryId,
    val name: String,
)

internal fun interface PrivateLibraryImageReceiver {
    fun stage(image: PrivateLibraryAssistantImage): Boolean
}

/** Native-issued, single-use opaque asset selection. No raw prompt/media/URL export. */
internal interface PrivateLibraryDraft : AutoCloseable {
    val lease: PrivateLibraryLease
}

/**
 * Only an authenticated native owner's live, local port may implement this.
 * Every operation revalidates the precise lease, profile, key generation and
 * applicable expected revision. No regular Host, cloud, files or plaintext fallback.
 */
internal interface PrivateLibraryPort {
    val lease: PrivateLibraryLease
    val active: StateFlow<Boolean>
    val boundVault: VaultPinScope? get() = null
    val localDraftSupported: Boolean
    val localCaptionSupported: Boolean get() = false
    val privateAssistantCaptionSupported: Boolean get() = false
    /** This exact authenticated port permits explicit read-for-preview and encrypted derivative import. */
    val explicitApiEditSupported: Boolean get() = false

    suspend fun snapshot(): PrivateLibrarySnapshot
    /** Return an owned JPEG for a bounded preview, wiped by the caller. No disk/cache writes. */
    suspend fun preview(revision: ULong, id: PrivateLibraryId): ByteArray?
    /** Borrow bytes only for this call. The Android caller will wipe them. */
    suspend fun add(revision: ULong, name: String, jpeg: ByteArray)
    suspend fun rename(revision: ULong, id: PrivateLibraryId, name: String)
    suspend fun describe(revision: ULong, id: PrivateLibraryId, description: String?)
    suspend fun remove(revision: ULong, id: PrivateLibraryId)
    suspend fun captionChoice(): PrivateLibraryCaptionChoice =
        throw PrivateLibraryException(PrivateLibraryIssue.LocalModelUnavailable)
    suspend fun captionChoices(): List<PrivateLibraryCaptionChoice> = listOf(captionChoice())
    /** Image stays native. Returns a confirmed complete caption, never a partial. */
    suspend fun describeWithLocalModel(
        revision: ULong, id: PrivateLibraryId, choice: PrivateLibraryCaptionChoice,
    ): String = throw PrivateLibraryException(PrivateLibraryIssue.LocalModelUnavailable)
    /** One saved text description, resolved by the exact encrypted Library lease and revision. */
    suspend fun readSavedDescriptionForAssistant(
        revision: ULong, id: PrivateLibraryId,
    ): PrivateLibraryAssistantCaption = throw PrivateLibraryException(PrivateLibraryIssue.Unavailable)

    /** Selection only; no send, inference, cloud conversion, or hydration into a normal chat. */
    suspend fun prepareLocalDraft(revision: ULong, ids: List<PrivateLibraryId>): PrivateLibraryDraft
}

/**
 * On success the native vault-local draft surface takes ownership of the grant.
 * False always leaves ownership with the Library. The receiver verifies that
 * the live profile/lease is the same immediately before accepting.
 */
internal fun interface PrivateLibraryDraftReceiver {
    fun adopt(draft: PrivateLibraryDraft): Boolean
}

private const val MaxLibraryJpeg = 180_000
private const val MaxLibraryPickerBytes = 12 * 1024 * 1024
private const val LimitDraftItems = 4

private class LibraryFieldEdit(val revision: ULong, val entry: PrivateLibraryEntry, val rename: Boolean)
private class LibraryRemoval(val revision: ULong, val entry: PrivateLibraryEntry)
private class LibraryAssistantDescription(val revision: ULong, val entry: PrivateLibraryEntry)
private class LibraryAssistantPhoto(val revision: ULong, val entry: PrivateLibraryEntry)
/** One photo for the one request a server chat has made. */
private class LibraryChatShare(
    val request: PersonalUiaPrivateRequest,
    val revision: ULong,
    val id: PrivateLibraryId,
)
/** Exactly what would leave the library, and its picture for the owner. */
private class LibraryChatCopy(val image: CleanImage, val shown: Bitmap)
private class LibraryChatResult(val assistant: String, val added: Boolean)
private class PrivateLibraryImageEdit(
    val lease: PrivateLibraryLease,
    val vault: VaultPinScope,
    val revision: ULong,
    val id: PrivateLibraryId,
    val sourceLabel: String,
)
private sealed interface LibraryCaptionModel {
    data class Local(val choice: PrivateLibraryCaptionChoice) : LibraryCaptionModel
    data class Api(val choice: uniffi.harw_mobile_ffi.ApiVisionChoice) : LibraryCaptionModel
}

private class LibraryCaptionRequest(
    val revision: ULong,
    val entry: PrivateLibraryEntry,
    val models: List<LibraryCaptionModel>,
)
private class PreviewTile(val bitmap: Bitmap)

@Composable
internal fun PrivateLibraryScreen(
    port: PrivateLibraryPort,
    onBack: () -> Unit,
    draftReceiver: PrivateLibraryDraftReceiver?,
    captionReceiver: PrivateLibraryCaptionReceiver? = null,
    assistantImageReceiver: PrivateLibraryImageReceiver? = null,
    destination: UiaRoomDestination = UiaRoomDestination.Unknown,
) {
    val context = LocalContext.current
    val window = remember(context) { context.findActivity()?.window }
    val active by port.active.collectAsState()
    val protected = readScreenshotProtection(context)
    var hasWindow by remember(port.lease, window) { mutableStateOf(false) }
    // The authenticated lease is required either way. Capture opt-out only
    // changes the window flag and does not unlock or share this library.
    DisposableEffect(port.lease, window, protected) {
        val flag = WindowManager.LayoutParams.FLAG_SECURE
        if (protected) window?.addFlags(flag) else window?.clearFlags(flag)
        hasWindow = window != null
        onDispose {}
    }
    if (!active || !hasWindow) {
        Column(Modifier.fillMaxSize()) {
            HarwHeader(title = stringResource(R.string.directory_library), onBack = onBack) {}
            Text(stringResource(R.string.library_screen_locked), Modifier.padding(horizontal = pageInset, vertical = 16.dp))
        }
        return
    }
    CompositionLocalProvider(LocalSaveableStateRegistry provides null) {
        PrivateLibraryUnlocked(
            port, onBack, draftReceiver, captionReceiver, assistantImageReceiver, destination,
        )
    }
}

@Composable
private fun PrivateLibraryUnlocked(
    port: PrivateLibraryPort,
    onBack: () -> Unit,
    draftReceiver: PrivateLibraryDraftReceiver?,
    captionReceiver: PrivateLibraryCaptionReceiver?,
    assistantImageReceiver: PrivateLibraryImageReceiver?,
    destination: UiaRoomDestination,
) {
    val context = LocalContext.current
    val app = context.applicationContext
    val scope = rememberCoroutineScope()
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    var snapshot by remember(port.lease) { mutableStateOf<PrivateLibrarySnapshot?>(null) }
    var selected by remember(port.lease) { mutableStateOf(emptySet<PrivateLibraryId>()) }
    var busy by remember(port.lease) { mutableStateOf(false) }
    var issue by remember(port.lease) { mutableStateOf<PrivateLibraryIssue?>(null) }
    var edit by remember(port.lease) { mutableStateOf<LibraryFieldEdit?>(null) }
    var imageEdit by remember(port.lease) { mutableStateOf<PrivateLibraryImageEdit?>(null) }
    var remove by remember(port.lease) { mutableStateOf<LibraryRemoval?>(null) }
    var caption by remember(port.lease) { mutableStateOf<LibraryCaptionRequest?>(null) }
    var captionRun by remember(port.lease) { mutableStateOf<Job?>(null) }
    var captionActive by remember(port.lease) { mutableStateOf<PrivateLibraryId?>(null) }
    var assistantDescription by remember(port.lease) { mutableStateOf<LibraryAssistantDescription?>(null) }
    var assistantPhoto by remember(port.lease) { mutableStateOf<LibraryAssistantPhoto?>(null) }
    var chatShare by remember(port.lease) { mutableStateOf<LibraryChatShare?>(null) }
    var sharedWith by remember(port.lease) { mutableStateOf<LibraryChatResult?>(null) }
    val gallery = LocalPrivateLibraryGallery.current
    val pending = gallery?.pending
    val vault = port.boundVault
    val imageEditSupported = port.explicitApiEditSupported && vault != null
    // A protected asset may only be handed to an actual, same-lease private
    // composer. Normal Local chats and Cloud are not fallback receivers.
    val draftSupported = port.localDraftSupported && draftReceiver != null
    val captionToAssistant = port.privateAssistantCaptionSupported && captionReceiver != null && vault != null

    DisposableEffect(lifecycle, port.lease) {
        val observer = LifecycleEventObserver { _, _ ->
            if (lifecycle.currentState != Lifecycle.State.RESUMED) {
                imageEdit = null
                caption = null
                captionRun?.cancel()
                assistantDescription = null
                assistantPhoto = null
                chatShare = null
            }
        }
        lifecycle.addObserver(observer)
        onDispose { lifecycle.removeObserver(observer) }
    }

    suspend fun synchronize() {
        val next = port.snapshot()
        if (!port.active.value) return
        snapshot = next
        selected = selected.intersect(next.entries.mapTo(HashSet()) { it.id })
    }

    fun perform(block: suspend () -> Unit): Job? {
        if (busy || !port.active.value) return null
        busy = true
        issue = null
        return scope.launch {
            try {
                block()
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (failure: PrivateLibraryException) {
                if (port.active.value) {
                    issue = failure.issue
                    if (failure.issue in setOf(PrivateLibraryIssue.Changed, PrivateLibraryIssue.Interrupted)) {
                        try { synchronize() } catch (cancelled: CancellationException) {
                            throw cancelled
                        } catch (_: Exception) {
                            snapshot = null
                            selected = emptySet()
                        }
                    }
                }
            } catch (_: Exception) {
                if (port.active.value) issue = PrivateLibraryIssue.Unavailable
            } finally {
                busy = false
            }
        }
    }

    LaunchedEffect(port.lease) { perform { synchronize() } }

    // The system picker is upstream of this route. A returned URI reaches
    // this screen only after a fresh same-profile unlock; it is not read until
    // the user accepts and the prior vault generation/revision still match.
    val photo = pending?.takeIf { it.request.vault == vault }
    if (pending != null && photo == null) {
        LaunchedEffect(pending) { gallery?.consume?.invoke(pending) }
    }

    Column(Modifier.fillMaxSize()) {
        HarwHeader(title = stringResource(R.string.directory_library), onBack = onBack) {}
        Row(
            Modifier.fillMaxWidth().padding(horizontal = pageInset),
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Button(
                enabled = !busy && photo == null && snapshot != null && gallery != null && vault != null,
                onClick = {
                    val revision = snapshot?.revision
                    if (revision != null && vault != null) gallery?.request?.invoke(vault, revision)
                },
            ) { Text(stringResource(R.string.library_screen_from_gallery)) }
            if (draftSupported) {
                TextButton(
                    enabled = !busy && photo == null && selected.isNotEmpty(),
                    onClick = {
                        val current = snapshot
                        if (current != null) perform {
                            val ids = current.entries.map { it.id }.filter { it in selected }
                            val draft = port.prepareLocalDraft(current.revision, ids)
                            var adopted = false
                            try {
                                if (port.active.value && draft.lease === port.lease) {
                                    adopted = draftReceiver?.adopt(draft) == true
                                }
                                if (!adopted) throw PrivateLibraryException(PrivateLibraryIssue.Unavailable)
                            } finally {
                                if (!adopted) draft.close()
                            }
                        }
                    },
                ) { Text(stringResource(R.string.library_screen_new_private_chat, selected.size)) }
            }
            TextButton(enabled = !busy && photo == null, onClick = { perform { synchronize() } }) { Text(stringResource(R.string.cloud_shared_assistant_refresh)) }
        }
        if (!draftSupported && snapshot?.entries?.isNotEmpty() == true) Text(
            if (assistantImageReceiver != null) stringResource(R.string.private_library_assistant_photo_intro)
            else if (captionToAssistant) stringResource(R.string.private_library_assistant_text_only)
            else stringResource(R.string.library_screen_no_attachment),
            Modifier.padding(horizontal = pageInset, vertical = 4.dp),
            style = MaterialTheme.typography.bodySmall,
        )
        if (!imageEditSupported) Text(
            stringResource(R.string.library_screen_api_edit_unavailable),
            Modifier.padding(horizontal = pageInset, vertical = 4.dp),
            style = MaterialTheme.typography.bodySmall,
        )
        if (busy) CircularProgressIndicator(Modifier.padding(12.dp).size(24.dp))
        issue?.let { Text(issueText(it), Modifier.padding(horizontal = pageInset, vertical = 4.dp)) }
        sharedWith?.let {
            Text(
                stringResource(
                    if (it.added) R.string.uia_attachments_private_added else R.string.uia_attachments_private_failed,
                    it.assistant,
                ),
                Modifier.padding(horizontal = pageInset, vertical = 4.dp),
            )
        }
        val chatRequest = PersonalUiaFileDrafts.request
        val current = snapshot
        if (current?.entries?.isEmpty() == true) {
            Text(stringResource(R.string.library_screen_empty), Modifier.padding(horizontal = pageInset, vertical = 16.dp))
        }
        if (current != null) {
            LazyColumn(Modifier.fillMaxWidth().padding(horizontal = pageInset)) {
                items(current.entries) { entry ->
                    Column(Modifier.fillMaxWidth().padding(vertical = 8.dp)) {
                        Row(verticalAlignment = Alignment.CenterVertically) {
                            if (draftSupported) {
                                val checked = entry.id in selected
                                Checkbox(
                                    checked = checked,
                                    enabled = !busy && photo == null && (checked || selected.size < LimitDraftItems),
                                    onCheckedChange = { wanted ->
                                        selected = if (wanted) selected + entry.id else selected - entry.id
                                    },
                                )
                            }
                            PrivateLibraryThumbnail(port, current.revision, entry.id)
                            Column(Modifier.padding(start = 8.dp)) {
                                Text(entry.name, style = MaterialTheme.typography.titleMedium)
                                when (val caption = entry.description) {
                                    PrivateLibraryDescription.Missing -> Text(stringResource(R.string.cloud_screen_no_description))
                                    is PrivateLibraryDescription.Ready -> {
                                        Text(stringResource(R.string.library_screen_has_description), style = MaterialTheme.typography.labelSmall)
                                        Text(caption.text)
                                    }
                                }
                            }
                        }
                        if (captionActive == entry.id) Text(stringResource(R.string.library_screen_describing))
                        Row {
                            TextButton(enabled = !busy && photo == null, onClick = { edit = LibraryFieldEdit(current.revision, entry, true) }) {
                                Text(stringResource(R.string.workspace_rename))
                            }
                            TextButton(enabled = !busy && photo == null, onClick = { edit = LibraryFieldEdit(current.revision, entry, false) }) {
                                Text(stringResource(R.string.cloud_screen_description))
                            }
                            if (port.localCaptionSupported || imageEditSupported) {
                                TextButton(
                                    enabled = !busy && photo == null,
                                    onClick = {
                                        perform {
                                            val local = if (port.localCaptionSupported) optionalVisionChoices {
                                                withContext(Dispatchers.IO) {
                                                    uniffi.harw_mobile_ffi.configureLocalModelsDir(
                                                        app.filesDir.path, ModelStore(app).modelsDir().path,
                                                    )
                                                    port.captionChoices().map { LibraryCaptionModel.Local(it) }
                                                }
                                            }.orEmpty() else emptyList()
                                            val api = if (imageEditSupported) optionalVisionChoices {
                                                withContext(Dispatchers.IO) {
                                                    uniffi.harw_mobile_ffi.ProviderStore(app.filesDir.path, AndroidPlatformKeystore(app)).use { store ->
                                                        store.apiVisionChoices().map { LibraryCaptionModel.Api(it) }
                                                    }
                                                }
                                            }.orEmpty() else emptyList()
                                            if (!port.active.value || lifecycle.currentState != Lifecycle.State.RESUMED) {
                                                throw PrivateLibraryException(PrivateLibraryIssue.Locked)
                                            }
                                            if (snapshot?.revision != current.revision) {
                                                throw PrivateLibraryException(PrivateLibraryIssue.Changed)
                                            }
                                            caption = LibraryCaptionRequest(current.revision, entry, local + api)
                                        }
                                    },
                                ) { Text(stringResource(R.string.library_screen_ai_description)) }
                            }
                            TextButton(enabled = !busy && photo == null, onClick = { remove = LibraryRemoval(current.revision, entry) }) {
                                Text(stringResource(R.string.models_screen_remove))
                            }
                        }
                        if (assistantImageReceiver != null && vault != null) {
                            TextButton(
                                enabled = !busy && photo == null && port.active.value,
                                onClick = {
                                    if (port.active.value && lifecycle.currentState == Lifecycle.State.RESUMED) {
                                        assistantPhoto = LibraryAssistantPhoto(current.revision, entry)
                                    }
                                },
                            ) { Text(stringResource(R.string.private_library_assistant_attach_photo)) }
                        }
                        if (chatRequest != null && vault != null) {
                            TextButton(
                                enabled = !busy && photo == null && port.active.value,
                                onClick = {
                                    if (port.active.value && lifecycle.currentState == Lifecycle.State.RESUMED) {
                                        sharedWith = null
                                        chatShare = LibraryChatShare(chatRequest, current.revision, entry.id)
                                    }
                                },
                            ) { Text(stringResource(R.string.uia_attachments_private_share, chatRequest.name)) }
                        }
                        if (captionToAssistant && entry.description is PrivateLibraryDescription.Ready) {
                            TextButton(
                                enabled = !busy && photo == null && port.active.value,
                                onClick = {
                                    if (port.active.value && lifecycle.currentState == Lifecycle.State.RESUMED) {
                                        assistantDescription = LibraryAssistantDescription(current.revision, entry)
                                    }
                                },
                            ) { Text(stringResource(R.string.private_library_assistant_picture_description)) }
                        }
                        if (imageEditSupported && vault != null) {
                            TextButton(enabled = !busy && photo == null, onClick = {
                                if (port.active.value && lifecycle.currentState == Lifecycle.State.RESUMED) {
                                    imageEdit = PrivateLibraryImageEdit(port.lease, vault, current.revision, entry.id, entry.name)
                                }
                            }) { Text(stringResource(R.string.library_screen_edit_with_api)) }
                        }
                    }
                }
            }
        }
    }

    assistantPhoto?.let { selection ->
        val receiver = assistantImageReceiver
        if (receiver != null && vault != null) {
            HarwAlertDialog(
                onDismissRequest = { assistantPhoto = null },
                properties = DialogProperties(securePolicy = SecureFlagPolicy.Inherit),
                title = { Text(stringResource(R.string.private_library_assistant_attach_photo)) },
                text = {
                    // Only an on-device answerer may promise that nothing is uploaded.
                    Text(
                        when (destination) {
                            UiaRoomDestination.OnDevice -> stringResource(
                                R.string.private_library_assistant_photo_consent, selection.entry.name,
                            )
                            is UiaRoomDestination.Provider -> stringResource(
                                R.string.private_library_assistant_photo_consent_provider,
                                selection.entry.name, destination.name,
                            )
                            UiaRoomDestination.Unknown, UiaRoomDestination.NotChosen -> stringResource(
                                R.string.private_library_assistant_photo_consent_open, selection.entry.name,
                            )
                        },
                    )
                },
                confirmButton = {
                    TextButton(enabled = !busy && snapshot?.revision == selection.revision, onClick = {
                        if (assistantPhoto !== selection || !port.active.value || port.boundVault != vault ||
                            lifecycle.currentState != Lifecycle.State.RESUMED ||
                            snapshot?.revision != selection.revision
                        ) return@TextButton
                        assistantPhoto = null
                        issue = null
                        // A draft carries only this selection; native decrypts only if Send
                        // re-authorizes it against the same catalogue, room and active profile.
                        if (!receiver.stage(PrivateLibraryAssistantImage(
                                port.lease, vault, selection.revision, selection.entry.id, selection.entry.name,
                            ))
                        ) issue = PrivateLibraryIssue.AssistantDraftUnavailable
                    }) { Text(stringResource(R.string.private_library_assistant_stage_photo)) }
                },
                dismissButton = { TextButton(onClick = { assistantPhoto = null }) { Text(stringResource(R.string.common_cancel)) } },
            )
        }
    }

    chatShare?.let { selection ->
        fun stillAllowed() =
            chatShare === selection && port.active.value && vault != null && port.boundVault == vault &&
                lifecycle.currentState == Lifecycle.State.RESUMED && snapshot?.revision == selection.revision &&
                PersonalUiaFileDrafts.request === selection.request
        var copy by remember(selection) { mutableStateOf<LibraryChatCopy?>(null) }
        var failed by remember(selection) { mutableStateOf(false) }
        DisposableEffect(selection) {
            onDispose { copy?.image?.bytes?.fill(0) }
        }
        LaunchedEffect(selection) {
            var made: LibraryChatCopy? = null
            try {
                withContext(Dispatchers.IO) {
                    val source = port.preview(selection.revision, selection.id) ?: return@withContext
                    val image = try {
                        cleanPersonalUiaImage(
                            ImageDecoder.createSource(ByteBuffer.wrap(source)), personalUiaFileLimit(),
                        )
                    } finally { source.fill(0) }
                    if (image != null) {
                        val shown = decodePersonalUiaImage(image.bytes)
                        if (shown != null) {
                            made = LibraryChatCopy(image, shown)
                        } else {
                            image.bytes.fill(0)
                        }
                    }
                }
                val ready = made
                if (ready != null && stillAllowed()) {
                    copy = ready
                    made = null
                } else {
                    failed = true
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                failed = true
            } finally {
                made?.image?.bytes?.fill(0)
            }
        }
        if (snapshot?.revision != selection.revision || PersonalUiaFileDrafts.request !== selection.request) {
            LaunchedEffect(selection) {
                if (chatShare === selection) {
                    chatShare = null
                    sharedWith = LibraryChatResult(selection.request.name, added = false)
                }
            }
        }
        HarwAlertDialog(
            onDismissRequest = { chatShare = null },
            properties = DialogProperties(securePolicy = SecureFlagPolicy.Inherit),
            title = { Text(stringResource(R.string.uia_attachments_private_title, selection.request.name)) },
            text = {
                Column(
                    Modifier.verticalScroll(rememberScrollState()),
                    verticalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    val ready = copy
                    if (ready != null) {
                        Image(
                            remember(ready) { ready.shown.asImageBitmap() },
                            contentDescription = stringResource(R.string.uia_attachments_private_picture),
                            contentScale = ContentScale.Fit,
                            modifier = Modifier.fillMaxWidth().heightIn(max = 320.dp),
                        )
                    } else if (failed) {
                        Text(stringResource(R.string.uia_attachments_unreadable))
                    } else CircularProgressIndicator(Modifier.size(24.dp))
                    Text(
                        stringResource(
                            R.string.uia_attachments_private_body, selection.request.name, selection.request.coordinator,
                        ),
                    )
                }
            },
            confirmButton = {
                TextButton(enabled = !busy && copy != null, onClick = {
                    val ready = copy
                    if (ready == null || !stillAllowed()) return@TextButton
                    // Without a name, because the title in this library is private too.
                    val item = try {
                        PersonalUiaFileItem(
                            MobilePersonalUiaFile("", ready.image.kind, ready.image.bytes), ready.image.preview,
                            fromLibrary = true,
                        )
                    } catch (_: Exception) {
                        null
                    }
                    val added = item != null && PersonalUiaFileDrafts.share(selection.request, item)
                    if (!added) item?.file?.close()
                    sharedWith = LibraryChatResult(selection.request.name, added)
                    chatShare = null
                }) { Text(stringResource(R.string.uia_attachments_private_confirm)) }
            },
            dismissButton = { TextButton(onClick = { chatShare = null }) { Text(stringResource(R.string.common_cancel)) } },
        )
    }

    assistantDescription?.let { selection ->
        fun stillAllowed() =
            assistantDescription === selection && port.active.value &&
                lifecycle.currentState == Lifecycle.State.RESUMED && snapshot?.revision == selection.revision
        HarwAlertDialog(
            onDismissRequest = { if (!busy) assistantDescription = null },
            properties = DialogProperties(securePolicy = SecureFlagPolicy.Inherit),
            title = { Text(stringResource(R.string.private_library_assistant_picture_description)) },
            text = {
                Text(stringResource(R.string.private_library_assistant_description_consent, selection.entry.name))
            },
            confirmButton = {
                TextButton(
                    enabled = !busy,
                    onClick = {
                        if (!stillAllowed()) return@TextButton
                        perform {
                            try {
                                val saved = port.readSavedDescriptionForAssistant(selection.revision, selection.entry.id)
                                currentCoroutineContext().ensureActive()
                                if (!stillAllowed() || saved.lease !== port.lease || saved.vault != port.boundVault) {
                                    throw PrivateLibraryException(PrivateLibraryIssue.Changed)
                                }
                                if (captionReceiver?.stage(saved) != true) {
                                    throw PrivateLibraryException(PrivateLibraryIssue.AssistantDraftUnavailable)
                                }
                            } finally {
                                if (assistantDescription === selection) assistantDescription = null
                            }
                        }
                    },
                ) { Text(stringResource(R.string.private_library_assistant_stage_description)) }
            },
            dismissButton = {
                TextButton(enabled = !busy, onClick = { assistantDescription = null }) { Text(stringResource(R.string.common_cancel)) }
            },
        )
    }

    imageEdit?.let { selection ->
        fun stillAuthorized(): Boolean =
            imageEdit === selection && lifecycle.currentState == Lifecycle.State.RESUMED &&
                port.active.value && port.lease === selection.lease && port.boundVault == selection.vault

        suspend fun requireExactOrigin() {
            currentCoroutineContext().ensureActive()
            if (!stillAuthorized()) throw PrivateLibraryException(PrivateLibraryIssue.Locked)
            val now = port.snapshot()
            if (!stillAuthorized()) throw PrivateLibraryException(PrivateLibraryIssue.Locked)
            if (now.revision != selection.revision || now.entries.none { it.id == selection.id }) {
                throw PrivateLibraryException(PrivateLibraryIssue.Changed)
            }
        }

        val access = remember(selection) {
            LibraryApiImageEdit(
                label = selection.sourceLabel,
                destination = LibraryImageEditDestination.PrivateDevice,
                readExactJpeg = { accept ->
                    if (!stillAuthorized()) throw PrivateLibraryException(PrivateLibraryIssue.Locked)
                    withContext(Dispatchers.IO) {
                        // Keep this PNG input's cleanup handle across a cancelled Main handoff.
                        // The native read revalidates the lease, profile/key generation, revision and ID.
                        val jpeg = port.preview(selection.revision, selection.id)
                            ?: throw PrivateLibraryException(PrivateLibraryIssue.InvalidPhoto)
                        accept(jpeg)
                    }
                    if (!stillAuthorized()) throw PrivateLibraryException(PrivateLibraryIssue.Locked)
                },
                requireExactOrigin = ::requireExactOrigin,
                saveExactDerivative = { digest, jpeg ->
                    currentCoroutineContext().ensureActive()
                    if (!stillAuthorized()) throw PrivateLibraryException(PrivateLibraryIssue.Locked)
                    // Existing native CAS: a fresh asset in this vault, never a replace or fallback.
                    port.add(selection.revision, libraryDerivativeName(selection.id.nativeValue(), digest), jpeg)
                },
            )
        }
        ApiImageEditDialog(
            isCurrentChat = ::stillAuthorized,
            onClose = {
                val refresh = stillAuthorized()
                imageEdit = null
                if (refresh) perform { synchronize() }
            },
            library = access,
            dialogProperties = DialogProperties(securePolicy = SecureFlagPolicy.Inherit),
        )
    }

    if (photo != null && gallery != null) {
        val revisionMatches = snapshot?.revision == photo.request.revision
        val imageName = stringResource(R.string.library_screen_default_image_name)
        HarwAlertDialog(
            onDismissRequest = { gallery.consume(photo) },
            properties = DialogProperties(securePolicy = if (readScreenshotProtection(context)) SecureFlagPolicy.SecureOn else SecureFlagPolicy.SecureOff),
            title = { Text(stringResource(R.string.library_screen_save_photo_title)) },
            text = {
                Text(if (snapshot == null || revisionMatches) {
                    stringResource(R.string.library_screen_save_photo_info)
                } else stringResource(R.string.library_screen_save_photo_changed))
            },
            confirmButton = {
                TextButton(enabled = !busy && revisionMatches, onClick = {
                    if (port.active.value && gallery.consume(photo)) perform {
                        withContext(Dispatchers.IO) {
                            val jpeg = privateLibraryPhoto(app, photo.uri)
                                ?: throw PrivateLibraryException(PrivateLibraryIssue.InvalidPhoto)
                            try {
                                if (!port.active.value) throw PrivateLibraryException(PrivateLibraryIssue.Locked)
                                port.add(photo.request.revision, imageName, jpeg)
                            } finally { jpeg.fill(0) }
                        }
                        synchronize()
                    }
                }) { Text(stringResource(R.string.vision_dialog_edit_confirm_save_private)) }
            },
            dismissButton = { TextButton(onClick = { gallery.consume(photo) }) { Text(stringResource(R.string.common_cancel)) } },
        )
    }

    caption?.let { request ->
        var model by remember(request) { mutableStateOf<LibraryCaptionModel?>(null) }
        HarwAlertDialog(
            onDismissRequest = { caption = null },
            properties = DialogProperties(securePolicy = if (readScreenshotProtection(context)) SecureFlagPolicy.SecureOn else SecureFlagPolicy.SecureOff),
            title = { Text(stringResource(R.string.library_screen_model_title)) },
            text = {
                Column {
                    if (request.models.isEmpty()) Text(stringResource(R.string.library_screen_no_model))
                    LazyColumn(Modifier.heightIn(max = 280.dp)) {
                        items(request.models) { option ->
                            val label = when (option) {
                                is LibraryCaptionModel.Local -> stringResource(R.string.library_screen_on_device_model, option.choice.modelId)
                                is LibraryCaptionModel.Api -> "${option.choice.routeId} · ${option.choice.modelId}"
                            }
                            TextButton(onClick = { model = option }) {
                                Text(if (model == option) "✓ $label" else label)
                            }
                        }
                    }
                    if (model is LibraryCaptionModel.Api) {
                        Text(stringResource(R.string.library_screen_api_send_warning))
                    }
                    if (request.entry.description is PrivateLibraryDescription.Ready) {
                        Text(stringResource(R.string.library_screen_replaces_description))
                    }
                }
            },
            confirmButton = {
                TextButton(
                    enabled = model != null && !busy && snapshot?.revision == request.revision,
                    onClick = {
                        val selectedModel = model ?: return@TextButton
                        caption = null
                        captionRun = perform {
                            fun requireActiveOrigin() {
                                if (!port.active.value || lifecycle.currentState != Lifecycle.State.RESUMED) {
                                    throw PrivateLibraryException(PrivateLibraryIssue.Locked)
                                }
                                if (snapshot?.revision != request.revision) {
                                    throw PrivateLibraryException(PrivateLibraryIssue.Changed)
                                }
                            }
                            captionActive = request.entry.id
                            try {
                                requireActiveOrigin()
                                val verified = when (selectedModel) {
                                    is LibraryCaptionModel.Local -> port.describeWithLocalModel(
                                        request.revision, request.entry.id, selectedModel.choice,
                                    )
                                    is LibraryCaptionModel.Api -> {
                                        val jpeg = port.preview(request.revision, request.entry.id)
                                            ?: throw PrivateLibraryException(PrivateLibraryIssue.InvalidPhoto)
                                        try {
                                            requireActiveOrigin()
                                            uniffi.harw_mobile_ffi.ProviderStore(app.filesDir.path, AndroidPlatformKeystore(app)).use { store ->
                                                val image = uniffi.harw_mobile_ffi.PromptImage(
                                                    "image/jpeg", Base64.encodeToString(jpeg, Base64.NO_WRAP),
                                                )
                                                val result = store.apiVisionObserve(selectedModel.choice, image)
                                                result.caption?.takeIf {
                                                    result.status == uniffi.harw_mobile_ffi.ApiVisionStatus.CAPTION &&
                                                        it.isNotBlank() && it.toByteArray().size <= 4096
                                                } ?: throw PrivateLibraryException(PrivateLibraryIssue.CaptionIncomplete)
                                            }
                                        } finally { jpeg.fill(0) }
                                    }
                                }
                                currentCoroutineContext().ensureActive()
                                requireActiveOrigin()
                                port.describe(request.revision, request.entry.id, verified)
                                synchronize()
                            } finally { captionActive = null }
                        }
                    },
                ) {
                    Text(
                        if (model is LibraryCaptionModel.Api) stringResource(R.string.library_screen_send_and_describe)
                        else stringResource(R.string.library_screen_describe_locally),
                    )
                }
            },
            dismissButton = { TextButton(onClick = { caption = null }) { Text(stringResource(R.string.common_cancel)) } },
        )
    }

    edit?.let { change ->
        var text by remember(port.lease, change) {
            mutableStateOf(
                if (change.rename) change.entry.name else
                    (change.entry.description as? PrivateLibraryDescription.Ready)?.text.orEmpty(),
            )
        }
        val limit = if (change.rename) 160 else 4096
        HarwAlertDialog(
            onDismissRequest = { edit = null },
            properties = DialogProperties(securePolicy = if (readScreenshotProtection(context)) SecureFlagPolicy.SecureOn else SecureFlagPolicy.SecureOff),
            title = {
                Text(
                    if (change.rename) stringResource(R.string.library_screen_rename_title)
                    else stringResource(R.string.library_screen_edit_description_title),
                )
            },
            text = {
                OutlinedTextField(
                    value = text, onValueChange = { if (it.length <= limit) text = it },
                    singleLine = change.rename,
                    supportingText = if (change.rename) null else ({ Text(stringResource(R.string.library_screen_clear_description_hint)) }),
                )
            },
            confirmButton = {
                TextButton(
                    enabled = !busy && (!change.rename || text.isNotBlank()),
                    onClick = {
                        val entered = text.trim()
                        edit = null
                        perform {
                            if (change.rename) port.rename(change.revision, change.entry.id, entered)
                            else port.describe(change.revision, change.entry.id, entered.takeIf(String::isNotEmpty))
                            synchronize()
                        }
                    },
                ) { Text(stringResource(R.string.common_save)) }
            },
            dismissButton = { TextButton(onClick = { edit = null }) { Text(stringResource(R.string.common_cancel)) } },
        )
    }

    remove?.let { removal ->
        HarwAlertDialog(
            onDismissRequest = { remove = null },
            properties = DialogProperties(securePolicy = if (readScreenshotProtection(context)) SecureFlagPolicy.SecureOn else SecureFlagPolicy.SecureOff),
            title = { Text(stringResource(R.string.library_screen_remove_title)) },
            text = { Text(stringResource(R.string.library_screen_remove_info)) },
            confirmButton = {
                TextButton(
                    enabled = !busy,
                    onClick = {
                        remove = null
                        perform {
                            port.remove(removal.revision, removal.entry.id)
                            synchronize()
                        }
                    },
                ) { Text(stringResource(R.string.models_screen_remove)) }
            },
            dismissButton = { TextButton(onClick = { remove = null }) { Text(stringResource(R.string.common_cancel)) } },
        )
    }
}

@Composable
private fun PrivateLibraryThumbnail(port: PrivateLibraryPort, revision: ULong, id: PrivateLibraryId) {
    val preview by produceState<PreviewTile?>(null, port.lease, revision, id) {
        try {
            value = withContext(Dispatchers.IO) {
                val bytes = port.preview(revision, id) ?: return@withContext null
                try {
                    if (!port.active.value) null
                    else decodePrivateLibraryPreview(bytes, sampleSize = 8)?.let(::PreviewTile)
                } finally {
                    bytes.fill(0)
                }
            }?.takeIf { port.active.value }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            value = null
        }
    }
    preview?.let { item ->
        Image(
            item.bitmap.asImageBitmap(), stringResource(R.string.library_screen_preview_description), Modifier.size(64.dp),
            contentScale = ContentScale.Crop,
        )
    }
}

/** Only for authenticated, in-memory private previews. Callers own and wipe bytes. */
internal fun decodePrivateLibraryPreview(jpeg: ByteArray, sampleSize: Int): Bitmap? {
    if (jpeg.size !in 4..MaxLibraryJpeg) return null
    val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
    BitmapFactory.decodeByteArray(jpeg, 0, jpeg.size, bounds)
    if (bounds.outMimeType != "image/jpeg" || bounds.outWidth !in 1..4096 || bounds.outHeight !in 1..4096) return null
    return BitmapFactory.decodeByteArray(
        jpeg, 0, jpeg.size, BitmapFactory.Options().apply { inSampleSize = sampleSize.coerceAtLeast(1) },
    )
}

private fun Context.findActivity(): Activity? = when (this) {
    is Activity -> this
    is ContextWrapper -> baseContext.takeUnless { it === this }?.findActivity()
    else -> null
}

/** Import image pixels only. No lasting URI permission, EXIF, filename, or original metadata. */
internal fun privateLibraryPhoto(context: Context, uri: Uri): ByteArray? {
    if (uri.scheme != "content") return null
    val raw = try {
        context.contentResolver.openInputStream(uri)?.use { input ->
            val buffer = ByteArray(MaxLibraryPickerBytes + 1)
            var size = 0
            try {
                while (size < buffer.size) {
                    val count = input.read(buffer, size, buffer.size - size)
                    if (count == 0) return null
                    if (count == -1) break
                    size += count
                }
                if (size in 1..MaxLibraryPickerBytes) buffer.copyOf(size) else null
            } finally { buffer.fill(0) }
        }
    } catch (_: Exception) { null } ?: return null
    try {
        val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
        BitmapFactory.decodeByteArray(raw, 0, raw.size, bounds)
        if (bounds.outWidth !in 1..16_384 || bounds.outHeight !in 1..16_384 ||
            bounds.outWidth.toLong() * bounds.outHeight > 64L * 1024 * 1024
        ) return null
        val longEdge = maxOf(bounds.outWidth, bounds.outHeight)
        var sample = 1
        while (longEdge / sample > 1280) sample *= 2
        val bitmap = BitmapFactory.decodeByteArray(raw, 0, raw.size, BitmapFactory.Options().apply { inSampleSize = sample })
            ?: return null
        try {
            for (quality in intArrayOf(84, 72, 62, 50, 40)) {
                val out = SensitiveLibraryJpeg()
                try {
                    if (bitmap.compress(Bitmap.CompressFormat.JPEG, quality, out) && out.size() in 4..MaxLibraryJpeg) {
                        return out.toByteArray()
                    }
                } finally { out.wipe() }
            }
            return null
        } finally { bitmap.recycle() }
    } finally { raw.fill(0) }
}

/** Same-process transient encoder buffer, never written to a file or normal chat cache. */
private class SensitiveLibraryJpeg : ByteArrayOutputStream(512 * 1024) {
    fun wipe() { buf.fill(0); reset() }
}

@Composable
private fun issueText(issue: PrivateLibraryIssue): String = when (issue) {
    PrivateLibraryIssue.Locked -> stringResource(R.string.library_screen_issue_locked)
    PrivateLibraryIssue.Changed -> stringResource(R.string.library_screen_issue_changed)
    PrivateLibraryIssue.Full -> stringResource(R.string.library_screen_issue_full)
    PrivateLibraryIssue.InvalidPhoto -> stringResource(R.string.library_screen_issue_invalid_photo)
    PrivateLibraryIssue.Interrupted -> stringResource(R.string.library_screen_issue_interrupted)
    PrivateLibraryIssue.Unavailable -> stringResource(R.string.library_screen_issue_unavailable)
    PrivateLibraryIssue.LocalModelUnavailable -> stringResource(R.string.library_screen_issue_local_model)
    PrivateLibraryIssue.CaptionIncomplete -> stringResource(R.string.library_screen_issue_caption_incomplete)
    PrivateLibraryIssue.DescriptionMissing -> stringResource(R.string.private_library_assistant_description_missing)
    PrivateLibraryIssue.AssistantDraftUnavailable -> stringResource(R.string.private_library_assistant_draft_unavailable)
}
