package dev.harw.mobile

import android.content.ActivityNotFoundException
import android.content.ContentResolver
import android.content.Context
import android.graphics.Bitmap
import android.graphics.ColorSpace
import android.graphics.ImageDecoder
import android.net.Uri
import android.os.SystemClock
import android.provider.OpenableColumns
import android.text.format.Formatter
import androidx.activity.compose.LocalActivityResultRegistryOwner
import androidx.activity.result.ActivityResultLauncher
import androidx.activity.result.PickVisualMediaRequest
import androidx.activity.result.contract.ActivityResultContract
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.Image
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.AttachFile
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material.icons.outlined.Description
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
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
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import java.io.IOException
import java.io.OutputStream
import java.nio.ByteBuffer
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.filterNotNull
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.MobilePersonalUiaFile
import uniffi.harw_mobile_ffi.MobilePersonalUiaFileKind as Kind
import uniffi.harw_mobile_ffi.MobilePersonalUiaFileMissing as Missing
import uniffi.harw_mobile_ffi.MobilePersonalUiaFileOffer
import uniffi.harw_mobile_ffi.MobilePersonalUiaFileRefusal as Refusal
import uniffi.harw_mobile_ffi.MobilePersonalUiaFileStatus as Status
import uniffi.harw_mobile_ffi.MobilePersonalUiaFileSupport as Support
import uniffi.harw_mobile_ffi.MobilePersonalUiaMessageFile
import uniffi.harw_mobile_ffi.MobilePersonalUiaMessageFiles
import uniffi.harw_mobile_ffi.MobilePersonalUiaSelection
import uniffi.harw_mobile_ffi.MobilePersonalUiaSendProblem
import uniffi.harw_mobile_ffi.personalUiaFileLimits

internal val personalUiaAttachmentsSlot = PersonalUiaSlot(message = { props, row -> PersonalUiaSentFiles(props, row) })

// Both protect the memory of this phone while it decodes a picture.
private const val MaxImagePixels = 100_000_000L
private const val MaxImageEdge = 4096
private const val ViewerEdge = 2048
private const val PreviewEdge = 256
private const val SmallestEdge = 64
private val JpegQualities = listOf(92, 85, 75, 60)

/** What [readPersonalDocument] accepts at most. */
private const val MaxDocumentRead = 8 * 1024 * 1024
private const val FileDraftLifetimeMs = 10 * 60 * 1000L

/** The bytes one file may have on its way to the server. */
internal fun personalUiaFileLimit(): Int =
    personalUiaFileLimits().fileBytes.toLong().coerceAtMost(MaxDocumentRead.toLong()).toInt()

/** One picture encoded again from its pixels alone. The owner wipes [bytes]. */
internal class CleanImage(val bytes: ByteArray, val kind: Kind, val preview: Bitmap)

/** Keeps at most [limit] encoded bytes. Each buffer it used is wiped. */
private class EncodedImage(private val limit: Int) : OutputStream() {
    private var buffer = ByteArray(minOf(limit, 256 * 1024))
    private var count = 0
    private var full = false

    override fun write(byte: Int) = write(byteArrayOf(byte.toByte()), 0, 1)

    override fun write(source: ByteArray, offset: Int, length: Int) {
        if (full || length > limit - count) {
            full = true
            return
        }
        if (count + length > buffer.size) {
            val larger = buffer.copyOf(minOf(limit, maxOf(buffer.size * 2, count + length)))
            buffer.fill(0)
            buffer = larger
        }
        source.copyInto(buffer, count, offset, offset + length)
        count += length
    }

    fun take(): ByteArray? = if (full || count == 0) null else buffer.copyOf(count)

    fun wipe() = buffer.fill(0)
}

/** Applies the orientation of the picture, which BitmapFactory does not. */
private fun decodeBounded(source: ImageDecoder.Source, edge: Int): Bitmap =
    ImageDecoder.decodeBitmap(source) { decoder, info, _ ->
        val width = info.size.width
        val height = info.size.height
        if (width.toLong() * height > MaxImagePixels) throw IOException("picture has too many pixels")
        val longest = maxOf(width, height)
        if (longest > edge) {
            decoder.setTargetSize(
                maxOf(1, (width.toLong() * edge / longest).toInt()),
                maxOf(1, (height.toLong() * edge / longest).toInt()),
            )
        }
        decoder.allocator = ImageDecoder.ALLOCATOR_SOFTWARE
        decoder.setTargetColorSpace(ColorSpace.get(ColorSpace.Named.SRGB))
    }

private fun encode(picture: Bitmap, format: Bitmap.CompressFormat, quality: Int, limit: Int): ByteArray? {
    val output = EncodedImage(limit)
    try {
        return if (picture.compress(format, quality, output)) output.take() else null
    } finally {
        output.wipe()
    }
}

private fun encodePng(picture: Bitmap, limit: Int): ByteArray? {
    var width = picture.width
    var height = picture.height
    while (true) {
        val scaled = if (width == picture.width && height == picture.height) picture
        else Bitmap.createScaledBitmap(picture, width, height, true)
        val bytes = try {
            encode(scaled, Bitmap.CompressFormat.PNG, 100, limit)
        } finally {
            if (scaled !== picture) scaled.recycle()
        }
        if (bytes != null || maxOf(width, height) <= SmallestEdge) return bytes
        width = maxOf(1, width / 2)
        height = maxOf(1, height / 2)
    }
}

/** Always a bitmap of its own, because the large one is recycled. */
private fun previewOf(picture: Bitmap): Bitmap {
    val longest = maxOf(picture.width, picture.height)
    if (longest <= PreviewEdge) return checkNotNull(picture.copy(Bitmap.Config.ARGB_8888, false))
    return Bitmap.createScaledBitmap(
        picture,
        maxOf(1, picture.width * PreviewEdge / longest),
        maxOf(1, picture.height * PreviewEdge / longest),
        true,
    )
}

/**
 * Encodes only the pixels again. A location, other metadata, comments and an appended video do not
 * come along. Null if that fails. The original bytes are never a substitute.
 */
internal fun cleanPersonalUiaImage(source: ImageDecoder.Source, limit: Int): CleanImage? {
    var decoded: Bitmap? = null
    return try {
        val picture = decodeBounded(source, MaxImageEdge)
        decoded = picture
        val preview = previewOf(picture)
        if (picture.hasAlpha()) {
            encodePng(picture, limit)?.let { CleanImage(it, Kind.PNG, preview) }
        } else {
            JpegQualities.firstNotNullOfOrNull { encode(picture, Bitmap.CompressFormat.JPEG, it, limit) }
                ?.let { CleanImage(it, Kind.JPEG, preview) }
        }
    } catch (_: Exception) {
        null
    } catch (_: OutOfMemoryError) {
        null
    } finally {
        decoded?.recycle()
    }
}

/** For the screen only. Null if the bytes are no picture this phone can show. */
internal fun decodePersonalUiaImage(bytes: ByteArray): Bitmap? = try {
    decodeBounded(ImageDecoder.createSource(ByteBuffer.wrap(bytes)), ViewerEdge)
} catch (_: Exception) {
    null
} catch (_: OutOfMemoryError) {
    null
}

/** Why a choice did not become a file of the message. The limits are those of the transfer. */
internal enum class PersonalUiaFileNotice { Unreadable, Unsupported, TooLarge, MessageFull, TooMany, NoPicker }

/** One chosen document, not read yet. */
internal class PersonalUiaFilePick(val uri: Uri)

/** One file of the draft. Its bytes stay in Rust. */
internal class PersonalUiaFileItem(
    val file: MobilePersonalUiaFile,
    val preview: Bitmap?,
    /** A confirmed copy from the private library. */
    val fromLibrary: Boolean,
) {
    val name = file.name()
    val kind = file.kind()
    val bytes = file.size().toLong()
    var confirmed by mutableStateOf(0L)
    var uploading by mutableStateOf(false)
    var problem by mutableStateOf<Int?>(null)
}

private sealed interface FileRead {
    class Ready(val item: PersonalUiaFileItem) : FileRead
    class Refused(val notice: PersonalUiaFileNotice) : FileRead
}

private class FileFacts(val name: String, val size: Long?)

private fun describe(resolver: ContentResolver, uri: Uri): FileFacts {
    val columns = arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE)
    return try {
        resolver.query(uri, columns, null, null, null)?.use { row ->
            if (!row.moveToFirst()) return@use null
            val name = row.getColumnIndex(OpenableColumns.DISPLAY_NAME)
            val size = row.getColumnIndex(OpenableColumns.SIZE)
            FileFacts(
                if (name >= 0) row.getString(name).orEmpty() else "",
                if (size >= 0 && !row.isNull(size)) row.getLong(size) else null,
            )
        }
    } catch (_: Exception) {
        null
    } ?: FileFacts("", null)
}

private fun localFile(name: String, kind: Kind?, bytes: ByteArray, preview: Bitmap?): FileRead = try {
    FileRead.Ready(PersonalUiaFileItem(MobilePersonalUiaFile(name, kind, bytes), preview, fromLibrary = false))
} catch (_: Exception) {
    FileRead.Refused(PersonalUiaFileNotice.Unsupported)
} finally {
    bytes.fill(0)
}

private fun readFilePick(resolver: ContentResolver, app: String, uri: Uri): FileRead {
    val unreadable = FileRead.Refused(PersonalUiaFileNotice.Unreadable)
    if (uri.scheme != "content" || !personalDocumentProviderAllowed(uri.authority, app)) return unreadable
    return try {
        val limit = personalUiaFileLimit()
        val type = resolver.getType(uri)?.lowercase()
        val facts = describe(resolver, uri)
        if (type != "application/pdf" && type?.startsWith("text/") != true) {
            cleanPersonalUiaImage(ImageDecoder.createSource(resolver, uri), limit)?.let {
                return localFile(facts.name, it.kind, it.bytes, it.preview)
            }
            // The original could contain a location, so it never goes on as another type.
            if (type?.startsWith("image/") == true && type != "image/svg+xml") return unreadable
        }
        if (facts.size != null && facts.size > limit) return FileRead.Refused(PersonalUiaFileNotice.TooLarge)
        val bytes = requireNotNull(resolver.openInputStream(uri)).use { readPersonalDocument(it, limit) }
        localFile(facts.name, null, bytes, null)
    } catch (_: PersonalDocumentTooLarge) {
        // The provider gave no size, or a wrong one.
        FileRead.Refused(PersonalUiaFileNotice.TooLarge)
    } catch (_: Exception) {
        unreadable
    } catch (_: OutOfMemoryError) {
        unreadable
    }
}

/** A chat asks for one copy from the private library. It opens and reads nothing there. */
internal class PersonalUiaPrivateRequest(val name: String, val coordinator: String)

/** The unsent files of one assistant and the text written with them. */
internal class PersonalUiaFileDraft(
    private val owner: MobilePersonalUiaSelection,
    val name: String,
    val coordinator: String,
) {
    private var closed = false
    var items by mutableStateOf<List<PersonalUiaFileItem>>(emptyList())
        private set
    var pending by mutableStateOf<List<PersonalUiaFilePick>>(emptyList())
    var text: String? = null
    /** Where [text] was written last. It never returns to the same field. */
    var field: PersonalUiaComposerPermit? = null
    var notice by mutableStateOf<PersonalUiaFileNotice?>(null)
    var sendProblem by mutableStateOf<MobilePersonalUiaSendProblem?>(null)
    var request by mutableStateOf<PersonalUiaPrivateRequest?>(null)

    fun handles(): List<MobilePersonalUiaFile> = items.map { it.file }

    /** A changed model keeps the files, another assistant does not. */
    fun belongsTo(reference: MobilePersonalUiaSelection): Boolean =
        !closed && runCatching { owner.sameInstance(reference) }.getOrDefault(false)

    /** False leaves the file with the caller. */
    fun add(item: PersonalUiaFileItem): Boolean {
        if (closed) return false
        val limits = personalUiaFileLimits()
        val full = when {
            items.size >= limits.files.toLong() -> PersonalUiaFileNotice.TooMany
            items.sumOf { it.bytes } + item.bytes > limits.messageBytes.toLong() -> PersonalUiaFileNotice.MessageFull
            else -> null
        }
        if (full != null) {
            notice = full
            return false
        }
        items = items + item
        sendProblem = null
        return true
    }

    fun remove(item: PersonalUiaFileItem) {
        items = items - item
        notice = null
        sendProblem = null
    }

    /** A definite outcome without a reply. The files stay for a new tap of the owner. */
    fun failed(problem: MobilePersonalUiaSendProblem) {
        if (closed) return
        sendProblem = problem
        items.forEach { if (runCatching { !it.file.uploaded() }.getOrDefault(true)) it.confirmed = 0 }
        if (problem is MobilePersonalUiaSendProblem.FileRefused) {
            problem.index?.let { items.getOrNull(it.toInt()) }?.problem = problem.reason.label()
        }
        PersonalUiaFileDrafts.touch()
    }

    /** The message left, or its outcome is unclear. Nothing of it is sent again. */
    fun sent() = PersonalUiaFileDrafts.clear(this)

    fun close() {
        if (closed) return
        closed = true
        val dropped = items
        items = emptyList()
        pending = emptyList()
        text = null
        field = null
        request = null
        dropped.forEach { it.file.close() }
        owner.close()
    }
}

/**
 * At most one draft in the memory of this process. The Android picker and the private room end the
 * visit, so the draft lives beside it. It ends ten minutes after its last use.
 */
internal object PersonalUiaFileDrafts {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private var stored by mutableStateOf<PersonalUiaFileDraft?>(null)
    private var offering by mutableStateOf<PersonalUiaAccess?>(null)
    private var cameBack by mutableStateOf(false)
    private var awaiting = false
    private var expires = 0L
    private var expiry: Job? = null

    private fun remaining() = expires - SystemClock.elapsedRealtime()

    private fun live(): PersonalUiaFileDraft? = stored?.takeIf { remaining() > 0 }

    /** A live draft came back from a picker or the private room, and no visit has taken it yet. */
    val returning: Boolean get() = cameBack && live() != null

    /** What the private library may answer. */
    val request: PersonalUiaPrivateRequest? get() = live()?.request

    fun returns(reference: MobilePersonalUiaSelection): Boolean = returning && live()?.belongsTo(reference) == true

    /** This visit has its own button for files. */
    fun offers(access: PersonalUiaAccess): Boolean = offering === access

    fun offer(access: PersonalUiaAccess, offered: Boolean) {
        if (offered) offering = access else if (offering === access) offering = null
    }

    fun holds(draft: PersonalUiaFileDraft): Boolean = live() === draft

    /** The draft of this assistant. One of another assistant is cleared. */
    fun arrive(access: PersonalUiaAccess): PersonalUiaFileDraft? {
        sweep()
        val draft = stored ?: return null
        val reference = access.reference() ?: return null
        cameBack = false
        if (!reference.use { draft.belongsTo(it) }) {
            clear(draft)
            return null
        }
        touch()
        return draft
    }

    fun begin(access: PersonalUiaAccess, name: String, coordinator: String): PersonalUiaFileDraft? {
        arrive(access)?.let { return it }
        // Still set only while the visit is not current.
        if (stored != null) return null
        val draft = PersonalUiaFileDraft(access.reference() ?: return null, name, coordinator)
        stored = draft
        touch()
        return draft
    }

    fun expectPick(expected: Boolean) {
        awaiting = expected
    }

    /** Also an empty result ends the visit to the picker. A result nobody waits for is dropped. */
    fun finishPick(chosen: List<Uri>) {
        if (!awaiting) return
        awaiting = false
        sweep()
        val draft = stored ?: return
        draft.pending = draft.pending + chosen.map(::PersonalUiaFilePick)
        cameBack = true
        touch()
    }

    /** One confirmed copy for exactly this request. False leaves the file with the caller. */
    fun share(request: PersonalUiaPrivateRequest, item: PersonalUiaFileItem): Boolean {
        sweep()
        val draft = stored?.takeIf { it.request === request } ?: return false
        if (!draft.add(item)) return false
        draft.request = null
        cameBack = true
        touch()
        return true
    }

    fun touch() {
        if (stored == null) return
        expires = SystemClock.elapsedRealtime() + FileDraftLifetimeMs
        if (expiry?.isActive == true) return
        expiry = scope.launch {
            while (remaining() > 0) delay(remaining())
            stored?.let(::clear)
        }
    }

    private fun sweep() {
        if (remaining() <= 0) stored?.let(::clear)
    }

    fun clear(draft: PersonalUiaFileDraft) {
        if (stored === draft) {
            stored = null
            cameBack = false
            expiry?.cancel()
            expiry = null
        }
        draft.close()
    }
}

/** The two system dialogs. They choose the count, this app sets none. */
internal class PersonalUiaFilePickers {
    var photos: ActivityResultLauncher<PickVisualMediaRequest>? = null
    var files: ActivityResultLauncher<Array<String>>? = null

    /** False: this phone has no app for it. */
    fun launch(visual: Boolean): Boolean {
        PersonalUiaFileDrafts.expectPick(true)
        val started = if (visual) {
            start(photos, PickVisualMediaRequest(ActivityResultContracts.PickVisualMedia.ImageOnly))
        } else {
            start(files, arrayOf("image/*", "application/pdf", "text/*"))
        }
        if (!started) PersonalUiaFileDrafts.expectPick(false)
        return started
    }

    private fun <I> start(launcher: ActivityResultLauncher<I>?, input: I): Boolean {
        if (launcher == null) return false
        return try {
            launcher.launch(input)
            true
        } catch (_: ActivityNotFoundException) {
            false
        }
    }
}

/** A result that arrives while the screen is gone waits until the same key is registered again. */
@Composable
private fun <I> rememberFileChoice(
    key: String, contract: ActivityResultContract<I, List<Uri>>,
): ActivityResultLauncher<I>? {
    val registry = checkNotNull(LocalActivityResultRegistryOwner.current).activityResultRegistry
    var launcher by remember(key, registry) { mutableStateOf<ActivityResultLauncher<I>?>(null) }
    DisposableEffect(key, registry) {
        val registered = registry.register(key, contract) { chosen -> PersonalUiaFileDrafts.finishPick(chosen) }
        launcher = registered
        onDispose { registered.unregister() }
    }
    return launcher
}

@Composable
internal fun rememberPersonalUiaFilePickers(): PersonalUiaFilePickers {
    val pickers = remember { PersonalUiaFilePickers() }
    pickers.photos = rememberFileChoice(
        "personal-uia-message-photos", remember { ActivityResultContracts.PickMultipleVisualMedia() },
    )
    pickers.files = rememberFileChoice(
        "personal-uia-message-files", remember { ActivityResultContracts.OpenMultipleDocuments() },
    )
    return pickers
}

/** The files of the message that is being written on one visit. */
internal class PersonalUiaFileBar(
    private val access: PersonalUiaAccess,
    private val name: String,
    val coordinator: String,
    private val pickers: PersonalUiaFilePickers,
    private val app: Context,
    private val scope: CoroutineScope,
    private val current: () -> Boolean,
    private val protect: () -> Unit,
) {
    private var own by mutableStateOf<PersonalUiaFileDraft?>(null)
    private var running: Job? = null

    /** Null until the server has answered. */
    var offer by mutableStateOf<MobilePersonalUiaFileOffer?>(null)
        private set
    var asking by mutableStateOf(false)
        private set
    var busy by mutableStateOf(false)
        private set

    /** The server did not confirm that a removed upload is gone. */
    var leftCopy by mutableStateOf(false)
        private set

    val draft: PersonalUiaFileDraft? get() = own?.takeIf(PersonalUiaFileDrafts::holds)

    /** A choice is still being read. A message must not leave without it. */
    val preparing: Boolean get() = draft?.pending?.isNotEmpty() == true

    fun outgoing(): PersonalUiaFileDraft? = draft?.takeIf { it.items.isNotEmpty() }

    /** Files are never dropped silently, so the message waits until the owner removes them. */
    fun blocked(permit: PersonalUiaComposerPermit): Boolean =
        outgoing() != null && (offer?.status == Status.UNSUPPORTED || !permit.choiceSupported)

    fun sendable(permit: PersonalUiaComposerPermit): Boolean = !busy && !preparing && !blocked(permit)

    fun arrive() {
        PersonalUiaFileDrafts.arrive(access)?.let { own = it }
    }

    /** Files on the visible page are in use. */
    fun keepAlive() {
        if (draft != null && current()) PersonalUiaFileDrafts.touch()
    }

    fun askAgain() {
        scope.launch { ask() }
    }

    /** One question per visit. It names no file. */
    suspend fun ask() {
        if (asking || !current()) return
        if (draft == null) arrive()
        asking = true
        try {
            offer = access.fileOffer()
            PersonalUiaFileDrafts.offer(access, offer?.status == Status.READY)
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            offer = null
        } finally {
            asking = false
        }
    }

    private fun begin(permit: PersonalUiaComposerPermit): PersonalUiaFileDraft? {
        if (busy || !current() || permit.used || permit.invalidated) return null
        val draft = PersonalUiaFileDrafts.begin(access, name, coordinator) ?: return null
        own = draft
        draft.field = permit
        draft.text = permit.draft
        draft.notice = null
        protect()
        return draft
    }

    fun pick(permit: PersonalUiaComposerPermit, visual: Boolean) {
        val draft = begin(permit) ?: return
        if (!pickers.launch(visual)) draft.notice = PersonalUiaFileNotice.NoPicker
    }

    /** The owner opens the private library alone and confirms the copy there. */
    fun askLibrary(permit: PersonalUiaComposerPermit) {
        begin(permit)?.request = PersonalUiaPrivateRequest(name, coordinator)
    }

    /** The text returns once and only to an empty field of a new page. */
    fun restore(permit: PersonalUiaComposerPermit) {
        val draft = draft ?: return
        if (draft.field === permit) return
        draft.field = permit
        val text = draft.text ?: return
        draft.text = null
        if (permit.draft.isEmpty() && !permit.used && !permit.invalidated) permit.draft = text
    }

    /** The text of a message with files outlives the visit together with them. */
    fun keep(permit: PersonalUiaComposerPermit) {
        if (!permit.used) draft?.text = permit.draft
    }

    /** A message without files has left, so its text must not come back. */
    fun leave() {
        if (outgoing() == null) draft?.text = null
    }

    suspend fun read(pick: PersonalUiaFilePick) {
        val draft = draft ?: return
        var read: FileRead? = null
        try {
            // Assigned inside, so a cancelled return cannot lose the file.
            withContext(Dispatchers.IO) { read = readFilePick(app.contentResolver, app.packageName, pick.uri) }
            if (pick !in draft.pending) return
            when (val result = read) {
                is FileRead.Ready -> if (draft.add(result.item)) read = null
                is FileRead.Refused -> draft.notice = result.notice
                null -> draft.notice = PersonalUiaFileNotice.Unreadable
            }
            draft.pending = draft.pending - pick
            PersonalUiaFileDrafts.touch()
        } finally {
            (read as? FileRead.Ready)?.item?.file?.close()
        }
    }

    fun remove(item: PersonalUiaFileItem) {
        val draft = draft ?: return
        if (busy || item !in draft.items) return
        draft.remove(item)
        leftCopy = false
        if (!item.file.uploaded()) {
            item.file.close()
            return
        }
        scope.launch {
            val gone = try {
                access.discardFile(item.file)
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                false
            } finally {
                item.file.close()
            }
            if (!gone) leftCopy = true
        }
    }

    fun cancelUpload() {
        running?.cancel()
    }

    /** True once every file of the message is on the server. Nothing is sent to a provider here. */
    suspend fun upload(): Boolean {
        val draft = outgoing() ?: return false
        if (busy || preparing || !current()) return false
        busy = true
        running = currentCoroutineContext()[Job]
        draft.notice = null
        draft.sendProblem = null
        try {
            for (item in draft.items) if (!upload(item)) return false
            return outgoing() === draft
        } finally {
            running = null
            busy = false
        }
    }

    private suspend fun upload(item: PersonalUiaFileItem): Boolean {
        item.problem = null
        val status = try {
            if (item.file.uploaded()) return true
            item.uploading = true
            val reply = coroutineScope {
                val progress = launch {
                    while (true) {
                        item.confirmed = item.file.confirmedBytes().toLong()
                        delay(250)
                    }
                }
                try {
                    access.uploadFile(item.file)
                } finally {
                    progress.cancel()
                }
            }
            reply?.refusal?.let { item.problem = it.label() }
            reply?.status
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            null
        } finally {
            item.uploading = false
        }
        when (status) {
            Status.READY, Status.REFUSED -> {}
            Status.LOST -> item.problem = R.string.uia_attachments_lost
            Status.UNSUPPORTED -> {
                offer = MobilePersonalUiaFileOffer(Status.UNSUPPORTED, null, null, Support.UNKNOWN, Support.UNKNOWN)
                PersonalUiaFileDrafts.offer(access, false)
            }
            Status.ENDED, null -> item.problem = R.string.uia_attachments_ended
        }
        return status == Status.READY
    }
}

@Composable
internal fun rememberPersonalUiaFileBar(
    access: PersonalUiaAccess,
    name: String,
    coordinator: String,
    pickers: PersonalUiaFilePickers,
    current: () -> Boolean,
    onProtect: () -> Unit,
): PersonalUiaFileBar {
    val app = LocalContext.current.applicationContext
    val scope = rememberCoroutineScope()
    val live by rememberUpdatedState(current)
    val protect by rememberUpdatedState(onProtect)
    val bar = remember(access) {
        PersonalUiaFileBar(access, name, coordinator, pickers, app, scope, { live() }, { protect() })
    }
    LaunchedEffect(bar, PersonalUiaFileDrafts.returning) { bar.arrive() }
    LaunchedEffect(bar) {
        while (true) {
            bar.keepAlive()
            delay(60_000)
        }
    }
    // One after another. A choice left by a pause is read on the next visit.
    LaunchedEffect(bar) {
        snapshotFlow { bar.draft?.pending?.firstOrNull() }.filterNotNull().collect { bar.read(it) }
    }
    DisposableEffect(bar) {
        onDispose { PersonalUiaFileDrafts.offer(access, false) }
    }
    return bar
}

@Composable
private fun Note(text: String, color: Color = Color.Unspecified) {
    Text(
        text,
        color = color,
        style = MaterialTheme.typography.bodySmall,
        modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
    )
}

/** The files above the text field. Only a writable field also offers to add some. */
@Composable
internal fun PersonalUiaFileArea(
    bar: PersonalUiaFileBar, permit: PersonalUiaComposerPermit, writable: Boolean, showPicker: Boolean = true,
) {
    val draft = bar.draft
    val request = draft?.request
    val shown = draft != null &&
        (draft.items.isNotEmpty() || draft.pending.isNotEmpty() || draft.notice != null || request != null)
    if (shown || bar.leftCopy) {
        Column(
            Modifier.fillMaxWidth().heightIn(max = 280.dp).verticalScroll(rememberScrollState()),
            verticalArrangement = Arrangement.spacedBy(6.dp),
        ) {
            draft?.items?.forEach { item -> FileRow(item, enabled = !bar.busy) { bar.remove(item) } }
            if (bar.preparing) Note(stringResource(R.string.uia_attachments_preparing))
            draft?.notice?.let { Note(it.text(), MaterialTheme.colorScheme.error) }
            if (bar.leftCopy) Note(stringResource(R.string.uia_attachments_left_copy))
            if (request != null) {
                Note(stringResource(R.string.uia_attachments_library_request, request.name))
                TextButton(onClick = { draft?.request = null }) { Text(stringResource(R.string.common_cancel)) }
            }
            if (draft != null && draft.items.isNotEmpty()) {
                draft.sendProblem?.let { SendProblem(it) }
                if (bar.blocked(permit)) {
                    Note(stringResource(R.string.uia_attachments_blocked), MaterialTheme.colorScheme.error)
                } else {
                    Destination(bar.offer, bar.coordinator, draft.items.any { it.kind.picture })
                    if (writable && permit.draft.isBlank()) {
                        Note(stringResource(R.string.uia_attachments_message_needed))
                    }
                }
            }
        }
    }
    if (bar.busy) {
        TextButton(onClick = bar::cancelUpload) { Text(stringResource(R.string.uia_attachments_cancel_upload)) }
    } else if (writable && permit.choiceSupported) {
        when (bar.offer?.status) {
            Status.READY -> if (showPicker) AttachMenu(bar, permit)
            Status.LOST -> TextButton(enabled = !bar.asking, onClick = bar::askAgain) {
                Text(stringResource(R.string.uia_attachments_check_again))
            }
            else -> {}
        }
    }
}

@Composable
private fun AttachMenu(bar: PersonalUiaFileBar, permit: PersonalUiaComposerPermit) {
    var open by remember(bar) { mutableStateOf(false) }
    @Composable
    fun Choice(label: Int, choose: () -> Unit) = DropdownMenuItem(
        text = { Text(stringResource(label)) },
        onClick = {
            open = false
            choose()
        },
    )
    Box {
        TextButton(onClick = { open = true }) {
            Icon(Icons.Outlined.AttachFile, contentDescription = null)
            Text(stringResource(R.string.uia_attachments_attach))
        }
        DropdownMenu(expanded = open, onDismissRequest = { open = false }) {
            Choice(R.string.uia_attachments_photos) { bar.pick(permit, visual = true) }
            Choice(R.string.uia_attachments_files) { bar.pick(permit, visual = false) }
            if (BuildConfig.LOCAL_UIA) Choice(R.string.uia_attachments_library) { bar.askLibrary(permit) }
        }
    }
}

@Composable
private fun FileRow(item: PersonalUiaFileItem, enabled: Boolean, onRemove: () -> Unit) {
    val context = LocalContext.current
    val size = Formatter.formatFileSize(context, item.bytes)
    Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        if (item.preview != null) {
            Image(
                remember(item) { item.preview.asImageBitmap() }, contentDescription = null,
                contentScale = ContentScale.Crop, modifier = Modifier.size(48.dp),
            )
        } else {
            Icon(Icons.Outlined.Description, contentDescription = null, Modifier.size(32.dp))
        }
        Column(Modifier.weight(1f)) {
            Text(item.name, style = MaterialTheme.typography.bodyMedium)
            Text("${stringResource(item.kind.label())} · $size", style = MaterialTheme.typography.labelSmall)
            if (item.fromLibrary) {
                Text(stringResource(R.string.uia_attachments_private_copy), style = MaterialTheme.typography.labelSmall)
            }
            if (item.uploading) {
                LinearProgressIndicator(
                    progress = { if (item.bytes > 0) (item.confirmed.toFloat() / item.bytes).coerceIn(0f, 1f) else 0f },
                    modifier = Modifier.fillMaxWidth(),
                )
                Text(
                    stringResource(
                        R.string.uia_attachments_uploading, Formatter.formatFileSize(context, item.confirmed), size,
                    ),
                    style = MaterialTheme.typography.labelSmall,
                )
            }
            item.problem?.let { Note(stringResource(it), MaterialTheme.colorScheme.error) }
        }
        IconButton(enabled = enabled, onClick = onRemove) {
            Icon(Icons.Outlined.Close, contentDescription = stringResource(R.string.uia_attachments_remove, item.name))
        }
    }
}

/** Who receives the files. An unknown answer is said to be unknown and never prevents sending. */
@Composable
private fun Destination(offer: MobilePersonalUiaFileOffer?, coordinator: String, pictures: Boolean) {
    val provider = offer?.provider
    val model = offer?.model
    Note(
        if (provider != null && model != null) {
            stringResource(R.string.uia_attachments_destination, coordinator, provider, model)
        } else stringResource(R.string.uia_attachments_destination_unknown, coordinator),
    )
    if (!pictures) return
    when (offer?.images) {
        Support.SUPPORTED -> {}
        Support.UNSUPPORTED -> Note(
            stringResource(R.string.uia_attachments_images_unsupported), MaterialTheme.colorScheme.error,
        )
        Support.UNKNOWN, null -> Note(stringResource(R.string.uia_attachments_images_unknown))
    }
}

/** A limit of the provider appears in the provider's own words. */
@Composable
private fun SendProblem(problem: MobilePersonalUiaSendProblem) {
    val color = MaterialTheme.colorScheme.error
    when (problem) {
        // A named file shows its reason in its own row.
        is MobilePersonalUiaSendProblem.FileRefused -> if (problem.index == null) {
            Note(stringResource(problem.reason.label()), color)
        }
        is MobilePersonalUiaSendProblem.ProviderRefused -> {
            Note(stringResource(R.string.uia_attachments_provider_refused, problem.provider), color)
            problem.status?.let { Note(stringResource(R.string.uia_attachments_provider_status, it.toInt()), color) }
            problem.message?.let { Note(stringResource(R.string.uia_attachments_provider_message, it), color) }
            Note(stringResource(R.string.uia_attachments_provider_advice))
        }
    }
}

@Composable
private fun PersonalUiaFileNotice.text(): String {
    val context = LocalContext.current
    val limits = remember { personalUiaFileLimits() }
    return when (this) {
        PersonalUiaFileNotice.Unreadable -> stringResource(R.string.uia_attachments_unreadable)
        PersonalUiaFileNotice.Unsupported -> stringResource(R.string.uia_attachments_unsupported)
        PersonalUiaFileNotice.TooLarge -> stringResource(
            R.string.uia_attachments_limit_file, Formatter.formatFileSize(context, limits.fileBytes.toLong()),
        )
        PersonalUiaFileNotice.MessageFull -> stringResource(
            R.string.uia_attachments_limit_message, Formatter.formatFileSize(context, limits.messageBytes.toLong()),
        )
        PersonalUiaFileNotice.TooMany -> stringResource(R.string.uia_attachments_limit_count, limits.files.toInt())
        PersonalUiaFileNotice.NoPicker -> stringResource(R.string.uia_attachments_no_picker)
    }
}

private val Kind.picture: Boolean get() = this == Kind.PNG || this == Kind.JPEG || this == Kind.WEBP

private fun Kind.label(): Int = when (this) {
    Kind.PNG -> R.string.uia_attachments_type_png
    Kind.JPEG -> R.string.uia_attachments_type_jpeg
    Kind.WEBP -> R.string.uia_attachments_type_webp
    Kind.PDF -> R.string.uia_attachments_type_pdf
    Kind.TEXT -> R.string.uia_attachments_type_text
}

private fun Refusal.label(): Int = when (this) {
    Refusal.UNSUPPORTED_MEDIA -> R.string.uia_attachments_refused_media
    Refusal.UNSUPPORTED_BY_MODEL -> R.string.uia_attachments_refused_model
    Refusal.CONTENT_MISMATCH -> R.string.uia_attachments_refused_content
    Refusal.DIGEST_MISMATCH -> R.string.uia_attachments_refused_digest
    Refusal.TOO_LARGE -> R.string.uia_attachments_refused_size
    Refusal.OFFSET_MISMATCH -> R.string.uia_attachments_refused_offset
    Refusal.EXPIRED -> R.string.uia_attachments_refused_expired
    Refusal.UNAVAILABLE -> R.string.uia_attachments_refused_unavailable
    Refusal.STORAGE_FULL -> R.string.uia_attachments_refused_storage
}

/** The files of a sent message. Only an available picture opens, and only on a tap. */
@Composable
private fun PersonalUiaSentFiles(props: PersonalUiaSlotProps, row: PersonalUiaHistoryRow) {
    val files = row.files ?: return
    val listed = remember(files) { files.listed() }
    val more = remember(files) { files.count().toInt() - listed.size }
    var opened by remember(files) { mutableStateOf<Int?>(null) }
    Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
        Text(stringResource(R.string.uia_attachments_sent), style = MaterialTheme.typography.labelMedium)
        listed.forEachIndexed { index, file -> SentFile(file) { if (props.current()) opened = index } }
        if (more > 0) {
            Text(
                pluralStringResource(R.plurals.uia_attachments_more, more, more),
                style = MaterialTheme.typography.labelSmall,
            )
        }
    }
    opened?.let { index ->
        ImageViewerDialog(load = { loadSentImage(props, files, index) }, onClose = { opened = null })
    }
}

@Composable
private fun SentFile(file: MobilePersonalUiaMessageFile, onOpen: () -> Unit) {
    val size = Formatter.formatFileSize(LocalContext.current, file.bytes.toLong())
    Text(file.name, style = MaterialTheme.typography.bodySmall)
    Text("${stringResource(file.kind.label())} · $size", style = MaterialTheme.typography.labelSmall)
    when (file.missing) {
        Missing.REMOVED -> Text(
            stringResource(R.string.uia_attachments_removed), style = MaterialTheme.typography.labelSmall,
        )
        Missing.UNREADABLE -> Text(
            stringResource(R.string.uia_attachments_stored_unreadable), style = MaterialTheme.typography.labelSmall,
        )
        null -> if (file.kind.picture) {
            TextButton(onClick = onOpen) { Text(stringResource(R.string.uia_attachments_open, file.name)) }
        }
    }
}

private suspend fun loadSentImage(
    props: PersonalUiaSlotProps, files: MobilePersonalUiaMessageFiles, index: Int,
): ImageViewerLoad {
    val reply = withContext(Dispatchers.Main.immediate) {
        if (props.current()) props.access.readFile(files, index.toUInt()) else null
    } ?: return ImageViewerLoad.Failed(ImageViewerFailure.Denied)
    try {
        return when {
            reply.missing != null -> ImageViewerLoad.Failed(ImageViewerFailure.Missing)
            reply.status == Status.LOST -> ImageViewerLoad.Failed(ImageViewerFailure.Offline)
            reply.status != Status.READY -> ImageViewerLoad.Failed(ImageViewerFailure.Denied)
            else -> decodePersonalUiaImage(reply.bytes)?.let { ImageViewerLoad.Ready(it) }
                ?: ImageViewerLoad.Failed(ImageViewerFailure.Unreadable)
        }
    } finally {
        reply.bytes.fill(0)
    }
}
