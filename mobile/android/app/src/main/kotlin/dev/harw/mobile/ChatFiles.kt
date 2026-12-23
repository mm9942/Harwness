package dev.harw.mobile

import android.content.Context
import android.net.Uri
import android.provider.OpenableColumns
import android.util.Log
import androidx.compose.runtime.mutableStateMapOf
import java.io.File
import java.io.IOException
import java.io.InputStream
import java.io.OutputStream
import java.nio.file.Files
import java.nio.file.NoSuchFileException
import java.util.UUID
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.ServerProfile

internal const val MaxChatFiles = 16
internal const val MaxChatFileBytes = 256L * 1024 * 1024

internal data class ChatFileOwner(
    val local: Boolean, val profile: ServerProfile?, val device: String?, val visit: SessionProfileVisit? = null,
) {
    companion object {
        fun of(state: WorkspaceState) = ChatFileOwner(
            // The optional status-only pin does not own chat drafts. Native
            // file operations still receive the complete current profile.
            state.local, state.profile.takeUnless { state.local }?.copy(ownerStatusHub = null),
            state.deviceNodeId, state.profileVisit(),
        )
    }
}

/** New chat drafts have a random, per-window ID until the owner creates the real session. */
internal data class ChatFileSlot(val owner: ChatFileOwner, val id: String, val newChat: Boolean = false)

internal enum class ChatFilePhase { Reading, Ready, Uploading, Uploaded, Failed }

internal data class DraftChatFile(
    val id: String,
    val source: String,
    val name: String,
    val mime: String,
    val size: Long?,
    val generation: Long,
    val localCopy: File? = null,
    val phase: ChatFilePhase = ChatFilePhase.Reading,
    val error: String? = null,
)

internal fun List<DraftChatFile>.readyFor(generation: Long?): Boolean = all {
    it.generation == generation && it.phase == ChatFilePhase.Ready && it.localCopy != null
}

internal class ChatFileNoData : IllegalStateException()
internal class ChatFileTooLarge : IllegalArgumentException()

internal fun copyChatFile(
    input: InputStream, output: OutputStream, limit: Long, checkActive: () -> Unit,
): Long {
    val buffer = ByteArray(64 * 1024)
    var total = 0L
    while (true) {
        checkActive()
        val count = input.read(buffer)
        if (count < 0) return total
        if (count == 0) throw ChatFileNoData()
        total += count
        if (total > limit) throw ChatFileTooLarge()
        output.write(buffer, 0, count)
    }
}

internal fun safeChatFileName(name: String?, fallback: String = "Datei"): String =
    name.orEmpty().substringAfterLast('/').substringAfterLast('\\')
        .filterNot { it.isISOControl() }.trim().takeUnless { it.isEmpty() || it == "." || it == ".." } ?: fallback

/** Cleanup is independent of completed transfers and may be retried before allocating new private files. */
internal class TransferFileCleanup(
    private val reportFailure: () -> Unit = { Log.w("HarwFileCleanup", "Could not remove a private transfer file") },
) {
    private val pending = mutableSetOf<File>()

    @Synchronized
    fun discard(file: File) {
        if (remove(file)) pending.remove(file) else pending.add(file)
    }

    @Synchronized
    fun retry(): Boolean {
        pending.removeAll(::remove)
        return pending.isEmpty()
    }

    private fun remove(file: File): Boolean {
        try {
            Files.delete(file.toPath())
            return true
        } catch (_: NoSuchFileException) {
            return true
        } catch (_: IOException) {
            reportFailure()
        } catch (_: SecurityException) {
            reportFailure()
        }
        return false
    }
}

/** This cache holds ordinary chat attachments only. No selection survives process death. */
internal object ChatFileCache {
    private var directory: File? = null
    private val cleanup = TransferFileCleanup()

    fun discard(file: File) = cleanup.discard(file)

    @Synchronized
    fun temporary(context: Context): File {
        val dir = directory ?: File(context.cacheDir, "chat-file-drafts").also {
            // Both staging and native verified-export temporaries are flat files.
            it.listFiles()?.forEach(cleanup::discard)
            directory = it
        }
        check(cleanup.retry()) { context.harwDisplayContext().getString(R.string.small_screen_file_cleanup_failed) }
        check(dir.isDirectory || dir.mkdirs()) {
            context.harwDisplayContext().getString(R.string.small_screen_file_storage_unavailable)
        }
        return File.createTempFile("chat-", ".part", dir)
    }
}

/** All mutations run on the window's main thread. Reads never retain an Activity. */
internal class ChatFileDrafts(private val scope: CoroutineScope) {
    private val reader = Dispatchers.IO.limitedParallelism(2)
    private val rows = mutableStateMapOf<ChatFileSlot, List<DraftChatFile>>()
    private val reads = mutableMapOf<String, Job>()

    operator fun get(slot: ChatFileSlot): List<DraftChatFile> = rows[slot].orEmpty()

    fun add(context: Context, slot: ChatFileSlot, generation: Long, uris: List<Uri>) {
        require(uris.size <= MaxChatFiles - get(slot).size)
        val fallback = context.harwDisplayContext().getString(R.string.small_screen_file_fallback_name)
        val files = uris.map { uri ->
            DraftChatFile(UUID.randomUUID().toString(), uri.toString(), fallback, "application/octet-stream", null, generation)
        }
        rows[slot] = get(slot) + files
        files.forEach { read(context.applicationContext, slot, it) }
    }

    private fun update(slot: ChatFileSlot, id: String, transform: (DraftChatFile) -> DraftChatFile) {
        val list = rows[slot] ?: return
        if (list.any { it.id == id }) rows[slot] = list.map { if (it.id == id) transform(it) else it }
    }

    private fun read(context: Context, slot: ChatFileSlot, file: DraftChatFile) {
        val job = scope.launch {
            var temp: File? = null
            val localized = context.harwDisplayContext()
            try {
                val resolver = context.contentResolver
                val uri = Uri.parse(file.source)
                require(uri.scheme == "content")
                val (name, declaredSize, mime) = withContext(reader) {
                    val columns = arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE)
                    // Some document providers stream the bytes but expose no metadata columns.
                    val details = try {
                        resolver.query(uri, columns, null, null, null)?.use { c ->
                            if (!c.moveToFirst()) return@use null
                            val nameCol = c.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                            val sizeCol = c.getColumnIndex(OpenableColumns.SIZE)
                            val display = if (nameCol >= 0 && !c.isNull(nameCol)) c.getString(nameCol) else null
                            val size = if (sizeCol >= 0 && !c.isNull(sizeCol)) c.getLong(sizeCol).takeIf { it >= 0 } else null
                            display to size
                        }
                    } catch (_: IllegalArgumentException) {
                        null
                    } catch (_: UnsupportedOperationException) {
                        null
                    }
                    Triple(safeChatFileName(details?.first, localized.getString(R.string.small_screen_file_fallback_name)), details?.second,
                        resolver.getType(uri)?.substringBefore(';')?.trim()?.takeIf { type ->
                            type.length in 1..255 && type.all { it.code in 33..126 }
                        } ?: "application/octet-stream")
                }
                update(slot, file.id) { it.copy(name = name, size = declaredSize, mime = mime) }
                require(name.encodeToByteArray().size <= 255) { localized.getString(R.string.small_screen_file_name_too_long, 255) }
                require(declaredSize == null || declaredSize <= MaxChatFileBytes) {
                    localized.getString(R.string.small_screen_file_max_size, MaxChatFileBytes / (1024 * 1024))
                }
                val size = withContext(reader) {
                    val dest = ChatFileCache.temporary(context)
                    temp = dest
                    val task = currentCoroutineContext()
                    val input = resolver.openInputStream(uri) ?: error(localized.getString(R.string.small_screen_file_unreadable))
                    input.use { source -> dest.outputStream().use { out ->
                        copyChatFile(source, out, MaxChatFileBytes) { task.ensureActive() }
                    } }
                }
                require(declaredSize == null || declaredSize == size) { localized.getString(R.string.small_screen_file_size_changed) }
                if (get(slot).any { it.id == file.id }) {
                    update(slot, file.id) { it.copy(size = size, localCopy = temp, phase = ChatFilePhase.Ready) }
                    temp = null
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (error: Exception) {
                val message = when (error) {
                    is ChatFileTooLarge -> localized.getString(R.string.small_screen_file_over_limit)
                    is ChatFileNoData -> localized.getString(R.string.small_screen_file_no_data)
                    else -> error.localizedMessage
                }
                update(slot, file.id) { it.copy(phase = ChatFilePhase.Failed, error = message) }
            } finally {
                temp?.let(ChatFileCache::discard)
                reads.remove(file.id)
            }
        }
        reads[file.id] = job
    }

    fun retry(context: Context, slot: ChatFileSlot, file: DraftChatFile, generation: Long) {
        if (file !in get(slot) || file.phase == ChatFilePhase.Reading) return
        if (file.localCopy?.isFile == true) {
            update(slot, file.id) { it.copy(generation = generation, phase = ChatFilePhase.Ready, error = null) }
        } else {
            val retry = file.copy(generation = generation, phase = ChatFilePhase.Reading, localCopy = null, error = null)
            update(slot, file.id) { retry }
            read(context.applicationContext, slot, retry)
        }
    }

    fun progress(slot: ChatFileSlot, id: String, phase: ChatFilePhase, error: String? = null) {
        update(slot, id) { it.copy(phase = phase, error = error) }
    }

    fun remove(slot: ChatFileSlot, id: String) {
        val file = get(slot).find { it.id == id } ?: return
        reads.remove(id)?.cancel()
        file.localCopy?.let(ChatFileCache::discard)
        val keep = get(slot).filterNot { it.id == id }
        if (keep.isEmpty()) rows.remove(slot) else rows[slot] = keep
    }

    fun move(source: ChatFileSlot, destination: ChatFileSlot) {
        require(source.newChat && !destination.newChat && source.owner == destination.owner)
        val files = rows.remove(source) ?: return
        check(files.all { it.phase == ChatFilePhase.Ready })
        clear(destination)
        rows[destination] = files
    }

    fun clear(slot: ChatFileSlot) = get(slot).forEach { remove(slot, it.id) }
    fun hasNew(id: String) = rows.keys.any { it.newChat && it.id == id }
    fun clearNew(id: String) = rows.keys.filter { it.newChat && it.id == id }.forEach(::clear)
    fun clearCloud() = rows.keys.filterNot { it.owner.local }.forEach(::clear)
    fun clearAll() = rows.keys.toList().forEach(::clear)
}
